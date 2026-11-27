//! Mirrors vacancies created directly on job.koinotinav.tj into 1F.
//!
//! HR is meant to create vacancies in 1F, which publishes them through
//! `/api/onef/vacancies/external` with its own number as `external_id`. One
//! created in the site admin instead has no 1F number, so 1F knows nothing about
//! it. Each such published vacancy is sent once to 1F's `siteVacancy` action;
//! 1F opens a draft (or finds the task it already has) and answers with the task
//! number, which is then written to the site vacancy as its `external_id`. From
//! then on the vacancy counts as linked and is left alone.
//!
//! Sending is idempotent on 1F's side (`site_vacancy_id`), and every attempt is
//! recorded in `site_vacancies_onef`.

use std::collections::HashMap;

use chrono::{DateTime, Duration, Utc};
use serde::Serialize;
use sqlx::PgPool;

use crate::error::Result;
use crate::services::koinotinav_service::{KoinotinavService, SiteVacancy, VacancyFields};
use crate::services::onef_service::{OneFService, OneFSiteVacancy, SiteVacancyReply};

/// A failed vacancy is tried again after this long.
const RETRY_MINUTES: i64 = 30;
/// Then given up on: a day of retries.
const MAX_ATTEMPTS: i32 = 48;
/// After this many failures in a row 1F is taken to be down for this pass.
const MAX_CONSECUTIVE_ERRORS: usize = 3;
/// The `external_id` the platform makes up when 1F publishes without a number
/// (`routes::external_vacancy`). Such a vacancy has no 1F task either.
const OWN_KEY_PREFIX: &str = "screenx-";

#[derive(Debug, Default, Serialize)]
pub struct SiteVacancyReport {
    /// Published vacancies on the site.
    pub checked: usize,
    /// Of those, without a 1F number.
    pub unlinked: usize,
    /// 1F opened a draft.
    pub created: usize,
    /// 1F already had a task.
    pub existed: usize,
    /// The site vacancy got its 1F number.
    pub linked: usize,
    pub failed: usize,
    /// Why the pass stopped early, if it did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stopped: Option<String>,
}

#[derive(Debug, Clone, Serialize, sqlx::FromRow)]
pub struct SiteVacancyRow {
    pub site_vacancy_id: i64,
    pub title: String,
    pub onef_task_id: Option<i64>,
    pub onef_status: Option<String>,
    pub sent_at: Option<DateTime<Utc>>,
    pub attempts: i32,
    pub linked_at: Option<DateTime<Utc>>,
    pub link_attempts: i32,
    pub last_attempt_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
    pub first_seen_at: DateTime<Utc>,
}

#[derive(Clone)]
pub struct SiteVacancySync {
    pool: PgPool,
    board: KoinotinavService,
    onef: OneFService,
}

impl SiteVacancySync {
    pub fn new(pool: PgPool, board: KoinotinavService, onef: OneFService) -> Self {
        Self { pool, board, onef }
    }

    pub fn is_enabled(&self) -> bool {
        self.onef.site_vacancy_enabled()
    }

    pub fn target_url(&self) -> Option<&str> {
        self.onef.site_vacancy_url()
    }

    /// Every site vacancy ever sent, newest first.
    pub async fn list(&self) -> Result<Vec<SiteVacancyRow>> {
        Ok(sqlx::query_as::<_, SiteVacancyRow>(
            "SELECT * FROM site_vacancies_onef ORDER BY first_seen_at DESC, site_vacancy_id DESC",
        )
        .fetch_all(&self.pool)
        .await?)
    }

    /// One pass: sends each unlinked published vacancy that is due, and links
    /// the ones 1F answered for.
    pub async fn run(&self) -> Result<SiteVacancyReport> {
        let mut report = SiteVacancyReport::default();
        if !self.is_enabled() {
            report.stopped = Some("ONEF_API_KEY is not set".into());
            return Ok(report);
        }
        let vacancies = self.board.fetch_site_vacancies().await?;
        report.checked = vacancies.len();

        let ids: Vec<i64> = vacancies.iter().map(|v| v.id).collect();
        let rows: HashMap<i64, SiteVacancyRow> = sqlx::query_as::<_, SiteVacancyRow>(
            "SELECT * FROM site_vacancies_onef WHERE site_vacancy_id = ANY($1)",
        )
        .bind(&ids)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .map(|r| (r.site_vacancy_id, r))
        .collect();

        let now = Utc::now();
        let mut consecutive_errors = 0;
        for v in &vacancies {
            let row = rows.get(&v.id);
            if is_linked(v.external_id.as_deref()) {
                if row.is_some_and(|r| r.linked_at.is_none()) {
                    // Linked on the site some other way (HR, or 1F publishing it).
                    sqlx::query(
                        "UPDATE site_vacancies_onef SET linked_at = NOW() WHERE site_vacancy_id = $1",
                    )
                    .bind(v.id)
                    .execute(&self.pool)
                    .await?;
                }
                continue;
            }
            report.unlinked += 1;

            let due = |attempts: i32| {
                attempts < MAX_ATTEMPTS
                    && row
                        .and_then(|r| r.last_attempt_at)
                        .is_none_or(|t| now - t >= Duration::minutes(RETRY_MINUTES))
            };

            // 1F already answered; only the site still lacks the number.
            if let Some(r) = row.filter(|r| r.onef_task_id.is_some()) {
                if due(r.link_attempts) {
                    self.link(v.id, r.onef_task_id.unwrap_or_default(), &mut report).await?;
                }
                continue;
            }
            if !due(row.map_or(0, |r| r.attempts)) {
                continue;
            }

            let Some(payload) = to_onef(v) else {
                self.record_error(v, "the site vacancy has no title, which 1F requires", true)
                    .await?;
                report.failed += 1;
                continue;
            };
            match self.onef.push_site_vacancy(&payload).await {
                Ok(reply @ (SiteVacancyReply::Created(_) | SiteVacancyReply::Exists(_))) => {
                    consecutive_errors = 0;
                    let (task_id, status) = match reply {
                        SiteVacancyReply::Created(id) => {
                            report.created += 1;
                            (id, "created")
                        }
                        SiteVacancyReply::Exists(id) => {
                            report.existed += 1;
                            (id, "exists")
                        }
                        SiteVacancyReply::Refused(_) => unreachable!(),
                    };
                    tracing::info!("1F answered \"{}\" for site vacancy {}: task {}", status, v.id, task_id);
                    self.record_sent(v.id, &payload.title, task_id, status).await?;
                    self.link(v.id, task_id, &mut report).await?;
                }
                Ok(reply) if reply.is_unauthorized() => {
                    let SiteVacancyReply::Refused(e) = reply else { unreachable!() };
                    // Not counted against the vacancy: the key is at fault, not it.
                    self.record_error(v, &format!("1F refused the key: {}", e), false).await?;
                    report.failed += 1;
                    report.stopped = Some(format!("1F refused the key: {}", e));
                    break;
                }
                Ok(SiteVacancyReply::Refused(e)) => {
                    consecutive_errors = 0;
                    self.record_error(v, &format!("1F: {}", e), true).await?;
                    report.failed += 1;
                    tracing::warn!("1F did not create a draft for site vacancy {}: {}", v.id, e);
                }
                Err(e) => {
                    self.record_error(v, &e, true).await?;
                    report.failed += 1;
                    tracing::warn!("Site vacancy {} not sent to 1F: {}", v.id, e);
                    consecutive_errors += 1;
                    if consecutive_errors >= MAX_CONSECUTIVE_ERRORS {
                        report.stopped = Some(e);
                        break;
                    }
                }
            }
        }
        Ok(report)
    }

    async fn record_sent(&self, site_id: i64, title: &str, task_id: i64, status: &str) -> Result<()> {
        sqlx::query(
            "INSERT INTO site_vacancies_onef \
                (site_vacancy_id, title, onef_task_id, onef_status, sent_at, attempts, last_attempt_at) \
             VALUES ($1, $2, $3, $4, NOW(), 1, NOW()) \
             ON CONFLICT (site_vacancy_id) DO UPDATE SET \
                title = EXCLUDED.title, \
                onef_task_id = EXCLUDED.onef_task_id, \
                onef_status = EXCLUDED.onef_status, \
                sent_at = NOW(), \
                attempts = site_vacancies_onef.attempts + 1, \
                last_attempt_at = NOW(), \
                last_error = NULL",
        )
        .bind(site_id)
        .bind(title)
        .bind(task_id)
        .bind(status)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Writes the 1F task number to the site vacancy.
    async fn link(&self, site_id: i64, task_id: i64, report: &mut SiteVacancyReport) -> Result<()> {
        let fields = VacancyFields {
            external_id: Some(task_id.to_string()),
            ..Default::default()
        };
        let error = match self.board.update_vacancy(site_id, &fields).await {
            Ok(Some(_)) => None,
            Ok(None) => Some("the site no longer has this vacancy".to_string()),
            Err(e) => Some(format!("site: {}", e)),
        };
        sqlx::query(
            "UPDATE site_vacancies_onef SET \
                linked_at = CASE WHEN $2::text IS NULL THEN NOW() END, \
                link_attempts = link_attempts + 1, \
                last_attempt_at = NOW(), \
                last_error = $2 \
             WHERE site_vacancy_id = $1",
        )
        .bind(site_id)
        .bind(&error)
        .execute(&self.pool)
        .await?;
        match error {
            None => {
                report.linked += 1;
                tracing::info!("Site vacancy {} linked to 1F task {}", site_id, task_id);
            }
            Some(e) => {
                report.failed += 1;
                tracing::warn!("Site vacancy {} not linked to 1F task {}: {}", site_id, task_id, e);
            }
        }
        Ok(())
    }

    /// `counts: false` (a refused key) leaves the vacancy's retry clock alone, so
    /// it goes out on the first pass after the key is fixed.
    async fn record_error(&self, v: &SiteVacancy, error: &str, counts: bool) -> Result<()> {
        sqlx::query(
            "INSERT INTO site_vacancies_onef (site_vacancy_id, title, attempts, last_attempt_at, last_error) \
             VALUES ($1, $2, $3, CASE WHEN $3 > 0 THEN NOW() END, $4) \
             ON CONFLICT (site_vacancy_id) DO UPDATE SET \
                title = EXCLUDED.title, \
                attempts = site_vacancies_onef.attempts + EXCLUDED.attempts, \
                last_attempt_at = COALESCE(EXCLUDED.last_attempt_at, site_vacancies_onef.last_attempt_at), \
                last_error = EXCLUDED.last_error",
        )
        .bind(v.id)
        .bind(v.title.as_deref().unwrap_or("").trim())
        .bind(counts as i32)
        .bind(error)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

/// Linked means the site vacancy carries a 1F number.
fn is_linked(external_id: Option<&str>) -> bool {
    match external_id.map(str::trim) {
        None | Some("") => false,
        Some(id) => !id.starts_with(OWN_KEY_PREFIX),
    }
}

fn non_empty(value: Option<&str>) -> Option<String> {
    value.map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

/// The `siteVacancy` body; `None` without a title, which 1F requires.
fn to_onef(v: &SiteVacancy) -> Option<OneFSiteVacancy> {
    let title = non_empty(v.title.as_deref())?;
    let created_at = [v.created_at.as_deref(), v.published_at.as_deref()]
        .into_iter()
        .flatten()
        .find_map(|d| DateTime::parse_from_rfc3339(d).ok())
        .map(|d| d.with_timezone(&Utc).format("%Y-%m-%dT%H:%M:%SZ").to_string());
    Some(OneFSiteVacancy {
        site_vacancy_id: v.id,
        title,
        content: non_empty(v.description_html.as_deref()),
        company: non_empty(v.company.as_ref().and_then(|c| c.name.as_deref())),
        direction: non_empty(v.category.as_ref().and_then(|c| c.name.as_deref())),
        city: non_empty(v.city.as_deref()),
        url: non_empty(v.url.as_deref()),
        created_at,
        created_by_email: non_empty(v.created_by_email.as_deref())
            .or_else(|| non_empty(v.created_by.as_ref().and_then(|a| a.email.as_deref()))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site_vacancy(json: serde_json::Value) -> SiteVacancy {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn only_a_1f_number_counts_as_linked() {
        assert!(!is_linked(None));
        assert!(!is_linked(Some("  ")));
        assert!(!is_linked(Some("screenx-3f2a")));
        assert!(is_linked(Some("149271")));
        assert!(is_linked(Some("1f-10234")));
    }

    #[test]
    fn a_board_vacancy_becomes_the_agreed_body() {
        let v = site_vacancy(serde_json::json!({
            "id": 104, "title": " Бухгалтер ", "description_html": "<p>Учёт</p>",
            "city": "Душанбе", "company": {"id": 8, "name": "КОИНОТИ НАВ"},
            "category": {"id": 3, "name": "Финансы и бухгалтерия"},
            "url": "https://job.koinotinav.tj/vacancies/104", "external_id": null,
            "status": "published", "created_at": "2026-11-27T14:15:00+05:00"
        }));
        let body = serde_json::to_value(to_onef(&v).unwrap()).unwrap();
        assert_eq!(body["site_vacancy_id"], 104);
        assert_eq!(body["title"], "Бухгалтер");
        assert_eq!(body["company"], "КОИНОТИ НАВ");
        assert_eq!(body["direction"], "Финансы и бухгалтерия");
        assert_eq!(body["created_at"], "2026-11-27T09:15:00Z");
        assert!(body["created_by_email"].is_null());

        let with_author = site_vacancy(serde_json::json!({
            "id": 105, "title": "Юрист", "created_by": {"email": "hr@koinotinav.tj"}
        }));
        assert_eq!(to_onef(&with_author).unwrap().created_by_email.as_deref(), Some("hr@koinotinav.tj"));

        assert!(to_onef(&site_vacancy(serde_json::json!({"id": 106, "title": "  "}))).is_none());
    }
}
