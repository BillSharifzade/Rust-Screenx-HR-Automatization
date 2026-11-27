//! Imports candidate applications left on job.koinotinav.tj into the responses
//! board, so HR reviews them next to the Telegram ones.
//!
//! Each application becomes a candidate (matched by email, then phone) plus a
//! response for its vacancy; the AI grading worker picks the response up like
//! any other. Imported application ids are recorded in `koinotinav_applications`
//! and never imported twice, even if HR later deletes the candidate.
//!
//! Once graded, each one is forwarded to 1F as a `new_application` event, the
//! same one the Telegram bot sends. Delivery is recorded and retried.

use std::collections::HashSet;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::error::Result;
use crate::services::cv_history::{self, NewCv};
use crate::services::koinotinav_service::{KoinotinavService, PortalApplication};
use crate::services::onef_service::{
    OneFApplicationPayload, OneFCandidateInfo, OneFService, SOURCE_JOB_SITE,
};

/// `responses.vacancy_id` for a general application not tied to a vacancy.
pub const NO_VACANCY_ID: i64 = 0;
const NO_VACANCY_TITLE: &str = "Без вакансии (анкета с сайта)";
/// Re-read this far behind the newest imported application, so one that was
/// saved on the board with a slightly older timestamp is not missed.
const SINCE_OVERLAP_HOURS: i64 = 24;
/// 1F gets the event with the AI grade; if grading has not finished by then,
/// it is sent without one.
const ONEF_GRADE_WAIT_MINUTES: i64 = 10;
const ONEF_RETRY_MINUTES: i64 = 15;
const ONEF_MAX_ATTEMPTS: i32 = 12;

#[derive(Clone)]
pub struct PortalApplicationService {
    pool: PgPool,
    board: KoinotinavService,
    onef: OneFService,
    webapp_url: String,
}

#[derive(Debug, Default)]
pub struct ForwardReport {
    pub sent: usize,
    pub failed: usize,
}

#[derive(sqlx::FromRow)]
struct PendingForward {
    response_id: Uuid,
    vacancy_id: i64,
    vacancy_title: Option<String>,
    application_created_at: DateTime<Utc>,
    ai_grade: Option<i32>,
    ai_comment: Option<String>,
    candidate_id: Uuid,
    telegram_id: Option<i64>,
    name: String,
    email: String,
    phone: Option<String>,
    dob: Option<NaiveDate>,
    cv_url: Option<String>,
    city: Option<String>,
    about: Option<String>,
}

#[derive(Debug, Default)]
pub struct SyncReport {
    pub fetched: usize,
    pub imported: usize,
    pub failed: usize,
}

impl PortalApplicationService {
    pub fn new(pool: PgPool, board: KoinotinavService, onef: OneFService, webapp_url: String) -> Self {
        Self {
            pool,
            board,
            onef,
            webapp_url: webapp_url.trim_end_matches('/').to_string(),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.board.has_api_key()
    }

    /// Sends graded, not yet delivered applications to 1F, oldest first.
    /// `cv_url` is the candidate's current CV: the one uploaded last, through
    /// the bot or with any application (see `cv_history`).
    ///
    /// Every application goes out, whether or not 1F has linked its vacancy:
    /// 1F takes those too, general applications (`vacancy_id` 0) included.
    /// Holding them until the vacancy appeared in `onef_vacancies` kept 53 of 55
    /// from ever reaching 1F, since only a handful of vacancies are linked there.
    pub async fn forward_to_onef(&self) -> Result<ForwardReport> {
        let mut report = ForwardReport::default();
        if !self.onef.is_enabled() {
            return Ok(report);
        }
        let mut pending: Vec<PendingForward> = sqlx::query_as(
            "SELECT DISTINCT ON (k.response_id) \
                k.response_id, k.vacancy_id, r.vacancy_title, k.application_created_at, \
                r.ai_grade, r.ai_comment, c.id AS candidate_id, c.telegram_id, c.name, c.email, \
                c.phone, c.dob, c.cv_url, \
                COALESCE(k.city, c.profile_data->>'city') AS city, \
                COALESCE(k.about, c.profile_data->>'about') AS about \
             FROM koinotinav_applications k \
             JOIN responses r ON r.id = k.response_id \
             JOIN candidates c ON c.id = r.candidate_id \
             WHERE k.onef_sent_at IS NULL \
               AND k.onef_attempts < $1 \
               AND (k.onef_last_attempt_at IS NULL \
                    OR k.onef_last_attempt_at < NOW() - make_interval(mins => $2)) \
               AND k.form_saved \
               AND (r.ai_graded_at IS NOT NULL \
                    OR k.imported_at < NOW() - make_interval(mins => $3)) \
             ORDER BY k.response_id, k.application_created_at",
        )
        .bind(ONEF_MAX_ATTEMPTS)
        .bind(ONEF_RETRY_MINUTES as i32)
        .bind(ONEF_GRADE_WAIT_MINUTES as i32)
        .fetch_all(&self.pool)
        .await?;
        pending.sort_by_key(|p| p.application_created_at);

        for p in pending {
            let response_id = p.response_id;
            let outcome = self.onef.deliver_application(self.onef_payload(p)).await;
            let error = outcome.as_ref().err().cloned();
            sqlx::query(
                "UPDATE koinotinav_applications SET \
                    onef_sent_at = CASE WHEN $2::text IS NULL THEN NOW() END, \
                    onef_attempts = onef_attempts + 1, \
                    onef_last_attempt_at = NOW(), \
                    onef_last_error = $2 \
                 WHERE response_id = $1 AND onef_sent_at IS NULL",
            )
            .bind(response_id)
            .bind(&error)
            .execute(&self.pool)
            .await?;
            match error {
                None => report.sent += 1,
                Some(e) => {
                    report.failed += 1;
                    tracing::warn!("Response {} not delivered to 1F: {}", response_id, e);
                }
            }
        }
        Ok(report)
    }

    fn onef_payload(&self, p: PendingForward) -> OneFApplicationPayload {
        let fullname = p.name.trim().to_string();
        let (first, last) = match fullname.split_once(' ') {
            Some((first, rest)) => (first.to_string(), rest.trim().to_string()),
            None => (fullname.clone(), String::new()),
        };
        OneFApplicationPayload {
            event_type: "new_application".into(),
            vacancy_id: p.vacancy_id,
            vacancy_name: p
                .vacancy_title
                .unwrap_or_else(|| format!("Vacancy #{}", p.vacancy_id)),
            candidate: OneFCandidateInfo {
                id: p.candidate_id.to_string(),
                telegram_id: p.telegram_id,
                fullname,
                name: first,
                surname: last,
                email: p.email,
                phone: p.phone,
                dob: p.dob.map(|d| d.format("%Y-%m-%d").to_string()),
                cv_url: p.cv_url.map(|path| format!("{}/{}", self.webapp_url, path.trim_start_matches('/'))),
                ai_rating: p.ai_grade,
                // Without a grade the comment is only "AI grading unavailable";
                // the Telegram flow sends nothing in that case either.
                ai_comment: p.ai_grade.and(p.ai_comment),
                city: p.city.filter(|s| !s.trim().is_empty()),
                about: p.about.filter(|s| !s.trim().is_empty()),
            },
            // Same shape as the Telegram flow's `Utc::now().to_rfc3339()`
            // ("…:10.075543123+00:00"). 1F's script cannot parse whole seconds
            // ("…:10+00:00"): "Can not parse string 1793776090 to date with time".
            applied_at: p
                .application_created_at
                .to_rfc3339_opts(chrono::SecondsFormat::Nanos, false),
            source: Some(SOURCE_JOB_SITE),
        }
    }

    /// Fills in the form fields of applications imported before they were kept
    /// per application. Reads the board's whole application list once; a no-op
    /// afterwards. An application the board no longer has keeps what the
    /// candidate's profile holds.
    async fn backfill_forms(&self) -> Result<()> {
        let missing: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM koinotinav_applications WHERE NOT form_saved",
        )
        .fetch_one(&self.pool)
        .await?;
        if missing == 0 {
            return Ok(());
        }
        let applications = self.board.fetch_applications(None).await?;
        let mut tx = self.pool.begin().await?;
        for app in &applications {
            sqlx::query(
                "UPDATE koinotinav_applications SET city = $2, about = $3, form_saved = TRUE \
                 WHERE application_id = $1 AND NOT form_saved",
            )
            .bind(app.id)
            .bind(clean(&app.city))
            .bind(clean_text(&app.about))
            .execute(&mut *tx)
            .await?;
        }
        let gone = sqlx::query(
            "UPDATE koinotinav_applications k SET \
                city = c.profile_data->>'city', about = c.profile_data->>'about', form_saved = TRUE \
             FROM candidates c WHERE c.id = k.candidate_id AND NOT k.form_saved",
        )
        .execute(&mut *tx)
        .await?
        .rows_affected();
        sqlx::query("UPDATE koinotinav_applications SET form_saved = TRUE WHERE NOT form_saved")
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        tracing::info!(
            "Job board application forms backfilled: {} missing, {} not on the board any more",
            missing,
            gone
        );
        Ok(())
    }

    pub async fn sync(&self) -> Result<SyncReport> {
        if let Err(e) = self.backfill_forms().await {
            tracing::warn!("Job board application forms not backfilled: {}", e);
        }
        let newest: Option<DateTime<Utc>> =
            sqlx::query_scalar("SELECT MAX(application_created_at) FROM koinotinav_applications")
                .fetch_one(&self.pool)
                .await?;
        let since = newest.map(|t| t - Duration::hours(SINCE_OVERLAP_HOURS));
        let mut applications = self.board.fetch_applications(since).await?;

        let ids: Vec<i64> = applications.iter().map(|a| a.id).collect();
        let known: HashSet<i64> = sqlx::query_scalar(
            "SELECT application_id FROM koinotinav_applications WHERE application_id = ANY($1)",
        )
        .bind(&ids)
        .fetch_all(&self.pool)
        .await?
        .into_iter()
        .collect();

        let mut report = SyncReport {
            fetched: applications.len(),
            ..Default::default()
        };
        applications.retain(|a| !known.contains(&a.id));
        applications.sort_by_key(|a| (received_at(a), a.id));
        for app in &applications {
            match self.import(app).await {
                Ok(()) => report.imported += 1,
                Err(e) => {
                    report.failed += 1;
                    tracing::warn!("Job board application {} not imported: {}", app.id, e);
                }
            }
        }
        Ok(report)
    }

    async fn import(&self, app: &PortalApplication) -> Result<()> {
        let name = clean(&app.name).unwrap_or_else(|| format!("Кандидат с сайта #{}", app.id));
        // `candidates.email` is required and unique.
        let email = clean(&app.email)
            .map(|e| e.to_lowercase())
            .unwrap_or_else(|| format!("job-koinotinav-{}@no-email.invalid", app.id));
        let phone = clean(&app.phone);
        let dob = app
            .birthdate
            .as_deref()
            .and_then(|d| NaiveDate::parse_from_str(d.get(..10).unwrap_or(d), "%Y-%m-%d").ok());
        let city = clean(&app.city);
        let about = clean_text(&app.about);
        let received = received_at(app);
        let (vacancy_id, vacancy_title) = match &app.vacancy {
            Some(v) => (v.id, clean(&v.title)),
            None => (NO_VACANCY_ID, Some(NO_VACANCY_TITLE.to_string())),
        };

        // Fetched before the transaction: if the database step fails, the
        // application stays unrecorded and the next run tries again.
        let cv_url = match &app.resume {
            Some(resume) => self.store_resume(app.id, resume.name.as_deref()).await,
            None => None,
        };

        let mut tx = self.pool.begin().await?;
        let existing: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM candidates \
             WHERE lower(email) = $1 OR ($2::text IS NOT NULL AND phone = $2) \
             ORDER BY (lower(email) = $1) DESC, created_at ASC LIMIT 1",
        )
        .bind(&email)
        .bind(&phone)
        .fetch_optional(&mut *tx)
        .await?;

        let candidate_id = match existing {
            Some(id) => {
                // The city and "about" sent with this application are the most
                // recent ones. Its CV is added as a version below.
                sqlx::query(
                    "UPDATE candidates SET \
                     phone = COALESCE(phone, $2), dob = COALESCE(dob, $3), \
                     vacancy_id = CASE WHEN $4 > 0 THEN $4 ELSE vacancy_id END, \
                     profile_data = COALESCE(profile_data, '{}'::jsonb) \
                         || jsonb_strip_nulls(jsonb_build_object('city', $5::text, 'about', $6::text)), \
                     updated_at = NOW() WHERE id = $1",
                )
                .bind(id)
                .bind(&phone)
                .bind(dob)
                .bind(vacancy_id)
                .bind(&city)
                .bind(&about)
                .execute(&mut *tx)
                .await?;
                id
            }
            None => {
                let profile = json!({
                    "source": "job.koinotinav.tj",
                    "portal_application_id": app.id,
                    "form": app.source,
                    "city": city,
                    "about": about,
                    "locale": app.locale,
                    "consent": app.consent,
                });
                sqlx::query_scalar(
                    "INSERT INTO candidates (name, email, phone, cv_url, dob, vacancy_id, profile_data, status, created_at) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, 'new', $8) RETURNING id",
                )
                .bind(&name)
                .bind(&email)
                .bind(&phone)
                .bind(&cv_url)
                .bind(dob)
                .bind((vacancy_id > 0).then_some(vacancy_id))
                .bind(profile)
                .bind(received)
                .fetch_one(&mut *tx)
                .await?
            }
        };

        // The file sent with this application is a new version of the
        // candidate's CV, and the current one unless a newer one was uploaded.
        // Without a file, the candidate's current CV stays.
        let mut new_current_cv = false;
        if let Some(ref url) = cv_url {
            new_current_cv = cv_history::add(
                &mut *tx,
                candidate_id,
                NewCv {
                    cv_url: url,
                    file_name: app.resume.as_ref().and_then(|r| r.name.as_deref()),
                    source: cv_history::FROM_JOB_SITE,
                    application_id: Some(app.id),
                    uploaded_at: received,
                },
            )
            .await?;
        }

        if vacancy_id > 0 {
            sqlx::query(
                "INSERT INTO candidate_applications (candidate_id, vacancy_id, created_at) \
                 VALUES ($1, $2, $3) ON CONFLICT (candidate_id, vacancy_id) DO NOTHING",
            )
            .bind(candidate_id)
            .bind(vacancy_id)
            .bind(received)
            .execute(&mut *tx)
            .await?;
        }

        // A repeat application to the same vacancy keeps the existing card and
        // its stage; HR sees it once. One whose CV became the current one is
        // graded again on it, so the grade sent to 1F matches the CV sent.
        let response_id: Uuid = sqlx::query_scalar(
            "INSERT INTO responses (candidate_id, vacancy_id, vacancy_title, responded_at) \
             VALUES ($1, $2, $3, $4) \
             ON CONFLICT (candidate_id, vacancy_id) \
             DO UPDATE SET vacancy_title = COALESCE(responses.vacancy_title, EXCLUDED.vacancy_title), \
                 ai_graded_at = CASE WHEN $5 THEN NULL ELSE responses.ai_graded_at END \
             RETURNING id",
        )
        .bind(candidate_id)
        .bind(vacancy_id)
        .bind(&vacancy_title)
        .bind(received)
        .bind(new_current_cv)
        .fetch_one(&mut *tx)
        .await?;

        sqlx::query(
            "INSERT INTO koinotinav_applications \
             (application_id, candidate_id, response_id, vacancy_id, application_created_at, \
              city, about, form_saved) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, TRUE)",
        )
        .bind(app.id)
        .bind(candidate_id)
        .bind(response_id)
        .bind(vacancy_id)
        .bind(received)
        .bind(&city)
        .bind(&about)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;

        tracing::info!(
            "Imported job board application {} for vacancy {} as response {}",
            app.id,
            vacancy_id,
            response_id
        );
        Ok(())
    }

    /// Saves the resume next to the Telegram CVs. A file that cannot be fetched
    /// or is of a type we do not accept is skipped; the application is still imported.
    async fn store_resume(&self, application_id: i64, file_name: Option<&str>) -> Option<String> {
        let file_name = file_name.filter(|n| !n.trim().is_empty()).unwrap_or("resume.pdf");
        let bytes = match self.board.fetch_resume(application_id).await {
            Ok(Some(bytes)) if !bytes.is_empty() => bytes,
            Ok(_) => return None,
            Err(e) => {
                tracing::warn!("Resume of job board application {} not fetched: {}", application_id, e);
                return None;
            }
        };
        match crate::routes::candidate_routes::save_cv_file(file_name, &bytes).await {
            Ok(path) => Some(path),
            Err(e) => {
                tracing::warn!("Resume of job board application {} not saved: {}", application_id, e);
                None
            }
        }
    }
}

fn clean(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|s| !s.is_empty())
}

/// Like `clean`, but keeps the line breaks of free text.
fn clean_text(value: &Option<String>) -> Option<String> {
    value.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string)
}

fn received_at(app: &PortalApplication) -> DateTime<Utc> {
    app.created_at
        .as_deref()
        .and_then(|d| DateTime::parse_from_rfc3339(d).ok())
        .map(|d| d.with_timezone(&Utc))
        .unwrap_or_else(Utc::now)
}
