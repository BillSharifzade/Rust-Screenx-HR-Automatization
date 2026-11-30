use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::{info, warn, error};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OneFRequestWrapper {
    #[serde(rename = "requestBody")]
    pub request_body: OneFApplicationPayload,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OneFApplicationPayload {
    pub event_type: String,
    pub vacancy_id: i64,
    pub vacancy_name: String,
    pub candidate: OneFCandidateInfo,
    pub applied_at: String,
    /// Where the application came from, as a number: see `SOURCE_*`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OneFGradePayload {
    pub candidate_id: uuid::Uuid,
    pub grade: i32,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OneFCandidateInfo {
    pub id: String,
    /// `null` for candidates who applied on job.koinotinav.tj and never used the bot.
    pub telegram_id: Option<i64>,
    pub fullname: String,
    pub name: String,
    pub surname: String,
    pub email: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phone: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dob: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cv_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ai_rating: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ai_comment: Option<String>,
    /// The city the candidate gave: in the bot's registration form, or in the
    /// job site form. Left out when they gave none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub city: Option<String>,
    /// What the candidate wrote about themselves in the job site form.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OneFWebhookResponse {
    pub success: bool,
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct OneFTestStatusEventData {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<uuid::Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_score: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_score: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub percentage: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub passed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub presentation_link: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub presentation_file_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OneFTestStatusPayload {
    pub candidate_id: uuid::Uuid,
    pub test_id: uuid::Uuid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vacancy_id: Option<i64>,
    pub test_status: String,
    pub event_date: String,
    pub event_data: OneFTestStatusEventData,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OneFCandidateStatusPayload {
    pub event_type: String,
    pub candidate_id: uuid::Uuid,
    pub status: String,
    pub updated_at: String,
}

/// `source` of a `new_application`. 1F stores the number, so a new source
/// needs no change on their side: append the next number here, never reuse one.
/// Applied through the Telegram bot.
pub const SOURCE_TELEGRAM: i32 = 1;
/// Applied on job.koinotinav.tj, imported from its API.
pub const SOURCE_JOB_SITE: i32 = 2;

/// A vacancy created directly on job.koinotinav.tj, sent so 1F opens a draft
/// for it (`POST /action/siteVacancy`). Every key is always sent; unknown values
/// go as `null`. 1F requires `site_vacancy_id` and `title`.
#[derive(Debug, Clone, Serialize)]
pub struct OneFSiteVacancy {
    pub site_vacancy_id: i64,
    pub title: String,
    /// Description HTML, as shown on the site.
    pub content: Option<String>,
    /// Company and direction names as on the site; HR picks them in 1F when
    /// they do not match 1F's directory.
    pub company: Option<String>,
    pub direction: Option<String>,
    pub city: Option<String>,
    pub url: Option<String>,
    /// UTC, `YYYY-MM-DDTHH:MM:SSZ`.
    pub created_at: Option<String>,
    pub created_by_email: Option<String>,
}

/// 1F's answer to `siteVacancy`. It is always HTTP 200; the outcome is in `status`.
#[derive(Debug, Clone, PartialEq)]
pub enum SiteVacancyReply {
    /// A draft was created for it.
    Created(i64),
    /// 1F already has a task for this `site_vacancy_id`.
    Exists(i64),
    /// `status: "error"`: missing fields, a wrong key, or a failure in 1F.
    Refused(String),
}

impl SiteVacancyReply {
    /// The key was missing or wrong: every other vacancy would fail the same way.
    pub fn is_unauthorized(&self) -> bool {
        matches!(self, Self::Refused(e) if {
            let e = e.to_lowercase();
            e.contains("unauthorized") || e.contains("forbidden") || e.contains("ключ")
        })
    }
}

/// Reads a `siteVacancy` answer body.
pub fn parse_site_vacancy_reply(body: &str) -> Result<SiteVacancyReply, String> {
    let excerpt = || body.chars().take(300).collect::<String>();
    let v: serde_json::Value =
        serde_json::from_str(body).map_err(|_| format!("not JSON: {}", excerpt()))?;
    let task_id = || {
        let id = v.get("onef_task_id")?;
        id.as_i64().or_else(|| id.as_str()?.trim().parse().ok())
    };
    match v.get("status").and_then(|s| s.as_str()) {
        Some("created") => task_id()
            .map(SiteVacancyReply::Created)
            .ok_or_else(|| format!("\"created\" without onef_task_id: {}", excerpt())),
        Some("exists") => task_id()
            .map(SiteVacancyReply::Exists)
            .ok_or_else(|| format!("\"exists\" without onef_task_id: {}", excerpt())),
        Some("error") => Ok(SiteVacancyReply::Refused(
            v.get("error")
                .and_then(|e| e.as_str())
                .map(str::to_string)
                .unwrap_or_else(excerpt),
        )),
        _ => Err(format!("unexpected answer: {}", excerpt())),
    }
}

const PATH_CANDIDATE_RESPONSE: &str = "/action/candidateResponse";
const PATH_SITE_VACANCY: &str = "/action/siteVacancy";
const PATH_POST_TEST_STATUS: &str = "/action/postTestStatus";
const PATH_RECEIVE_MESSAGE: &str = "/action/receivemessage";

#[derive(Clone)]
pub struct OneFService {
    client: Client,
    base_urls: Vec<String>,
    /// Where `siteVacancy` goes: `ONEF_SITE_VACANCY_URL`, else the first base URL.
    site_vacancy_url: Option<String>,
    /// Sent as `X-OneF-Key` (`ONEF_API_KEY`). Without it nothing is sent to `siteVacancy`.
    api_key: Option<String>,
}

impl OneFService {
    pub fn new(base_urls: Vec<String>) -> Self {
        let client = Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .expect("Failed to create HTTP client for 1F service");

        if base_urls.is_empty() {
            info!("1F integration disabled (no ONEF_BASE_URLS / ONEF_WEBHOOK_URL configured)");
        } else {
            for url in &base_urls {
                info!("1F integration enabled, base URL: {}", url);
            }
        }

        let env = |name: &str| {
            std::env::var(name)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        let site_vacancy_url = env("ONEF_SITE_VACANCY_URL")
            .or_else(|| base_urls.first().map(|base| format!("{}{}", base, PATH_SITE_VACANCY)));
        let api_key = env("ONEF_API_KEY");

        Self { client, base_urls, site_vacancy_url, api_key }
    }

    pub fn is_enabled(&self) -> bool {
        !self.base_urls.is_empty()
    }

    /// Where `siteVacancy` would be sent, if anywhere.
    pub fn site_vacancy_url(&self) -> Option<&str> {
        self.site_vacancy_url.as_deref()
    }

    /// Site vacancies are mirrored to 1F only with both a URL and a key.
    pub fn site_vacancy_enabled(&self) -> bool {
        self.site_vacancy_url.is_some() && self.api_key.is_some()
    }

    /// Asks 1F to open a draft for a vacancy created on the site. `Err` is a
    /// transport failure or an answer that is not the agreed shape.
    pub async fn push_site_vacancy(&self, vacancy: &OneFSiteVacancy) -> Result<SiteVacancyReply, String> {
        let (Some(url), Some(key)) = (&self.site_vacancy_url, &self.api_key) else {
            return Err("siteVacancy is not configured (ONEF_API_KEY)".into());
        };
        let resp = self
            .client
            .post(url)
            .header("X-OneF-Key", key)
            .json(vacancy)
            .send()
            .await
            .map_err(|e| format!("{} failed: {}", url, e))?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            let excerpt: String = body.chars().take(300).collect();
            return Err(format!("{} returned {}: {}", url, status, excerpt));
        }
        parse_site_vacancy_reply(&body).map_err(|e| format!("{}: {}", url, e))
    }

    pub async fn notify_application(
        &self,
        vacancy_id: i64,
        vacancy_name: String,
        candidate_id: uuid::Uuid,
        telegram_id: i64,
        name: String,
        email: String,
        phone: Option<String>,
        dob: Option<chrono::NaiveDate>,
        cv_url: Option<String>,
        ai_rating: Option<i32>,
        ai_comment: Option<String>,
        city: Option<String>,
    ) -> Result<(), String> {
        if self.base_urls.is_empty() {
            return Ok(());
        }

        let fullname = name.trim().to_string();
        let name_parts: Vec<&str> = fullname.split_whitespace().collect();
        let (first_name, last_name) = match name_parts.len() {
            0 => ("".to_string(), "".to_string()),
            1 => (name_parts[0].to_string(), "".to_string()),
            _ => {
                let first = name_parts[0].to_string();
                let rest = name_parts[1..].join(" ");
                (first, rest)
            }
        };

        let full_cv_url = cv_url.map(|path| {
            let config = crate::config::get_config();
            format!("{}/{}", config.webapp_url, path)
        });

        let payload = OneFApplicationPayload {
            event_type: "new_application".to_string(),
            vacancy_id,
            vacancy_name,
            candidate: OneFCandidateInfo {
                id: candidate_id.to_string(),
                telegram_id: Some(telegram_id),
                fullname,
                name: first_name,
                surname: last_name,
                email,
                phone,
                dob: dob.map(|d| d.format("%Y-%m-%d").to_string()),
                cv_url: full_cv_url,
                ai_rating,
                ai_comment,
                city: city.filter(|c| !c.trim().is_empty()),
                about: None,
            },
            applied_at: chrono::Utc::now().to_rfc3339(),
            source: Some(SOURCE_TELEGRAM),
        };

        let wrapper = OneFRequestWrapper {
            request_body: payload,
        };

        info!(
            "Sending application to 1F: candidate {} applied for vacancy {} → {} target(s)",
            candidate_id, vacancy_id, self.base_urls.len()
        );

        let urls: Vec<String> = self.base_urls.iter()
            .map(|base| format!("{}{}", base, PATH_CANDIDATE_RESPONSE))
            .collect();

        let body = serde_json::to_value(&wrapper)
            .map_err(|e| format!("Serialization error: {}", e))?;

        self.fan_out_post(&urls, &body, "new_application").await;
        Ok(())
    }

    /// Sends a `new_application` event and reports whether 1F took it: at least
    /// one target answered 2xx without `"success": false`. Unlike the other
    /// notifications the caller retries on failure, so the outcome matters.
    pub async fn deliver_application(&self, payload: OneFApplicationPayload) -> Result<(), String> {
        if self.base_urls.is_empty() {
            return Err("1F integration is disabled".into());
        }
        let body = serde_json::to_value(OneFRequestWrapper { request_body: payload })
            .map_err(|e| format!("Serialization error: {}", e))?;
        let mut delivered = false;
        let mut errors = Vec::new();
        for base in &self.base_urls {
            let url = format!("{}{}", base, PATH_CANDIDATE_RESPONSE);
            match self.client.post(&url).json(&body).send().await {
                Ok(resp) => {
                    let status = resp.status();
                    let text = resp.text().await.unwrap_or_default();
                    let refused = serde_json::from_str::<serde_json::Value>(&text)
                        .ok()
                        .and_then(|v| v.get("success").and_then(|s| s.as_bool()))
                        == Some(false);
                    if status.is_success() && !refused {
                        info!("1F new_application → {} returned {}", url, status);
                        delivered = true;
                    } else {
                        let excerpt: String = text.chars().take(300).collect();
                        warn!("1F new_application → {} returned {}: {}", url, status, excerpt);
                        errors.push(format!("{} returned {}: {}", url, status, excerpt));
                    }
                }
                Err(e) => {
                    error!("1F new_application → {} failed: {}", url, e);
                    errors.push(format!("{} failed: {}", url, e));
                }
            }
        }
        if delivered {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    pub async fn notify_grade(
        &self,
        candidate_id: uuid::Uuid,
        grade: i32,
        vacancy_id: i64,
    ) -> Result<(), String> {
        if self.base_urls.is_empty() {
            return Ok(());
        }

        let payload = json!({
            "event_type": "grade_shared",
            "candidate_id": candidate_id,
            "vacancy_id": vacancy_id,
            "grade": grade,
            "shared_at": chrono::Utc::now().to_rfc3339(),
        });

        let wrapper = json!({
            "requestBody": payload
        });

        info!(
            "Sharing grade to 1F: candidate {} grade {} → {} target(s)",
            candidate_id, grade, self.base_urls.len()
        );

        let urls: Vec<String> = self.base_urls.iter()
            .map(|base| format!("{}{}", base, PATH_CANDIDATE_RESPONSE))
            .collect();

        self.fan_out_post(&urls, &wrapper, "grade_shared").await;
        Ok(())
    }

    pub async fn notify_new_message(
        &self,
        candidate_id: uuid::Uuid,
        telegram_id: i64,
        text: &str,
        vacancy_id: i64,
    ) -> Result<(), String> {
        if self.base_urls.is_empty() {
            return Ok(());
        }

        let urls: Vec<String> = self.base_urls.iter()
            .map(|base| format!("{}{}", base, PATH_RECEIVE_MESSAGE))
            .collect();

        let payload = json!({
            "event_type": "new_message",
            "candidate_id": candidate_id,
            "vacancy_id": vacancy_id,
            "telegram_id": telegram_id,
            "text": text,
            "received_at": chrono::Utc::now().to_rfc3339(),
        });

        let wrapper = json!({
            "requestBody": payload
        });

        info!(
            "Forwarding new message from candidate {} into 1F → {} target(s)",
            candidate_id, urls.len()
        );

        self.fan_out_post(&urls, &wrapper, "new_message").await;
        Ok(())
    }

    pub async fn notify_test_status(
        &self,
        payload: OneFTestStatusPayload,
    ) -> Result<(), String> {
        if self.base_urls.is_empty() {
            return Ok(());
        }

        let urls: Vec<String> = self.base_urls.iter()
            .map(|base| format!("{}{}", base, PATH_POST_TEST_STATUS))
            .collect();

        let wrapper = json!({
            "requestBody": payload
        });

        info!(
            "Pushing test status update to 1F: candidate {} status {} → {} target(s)",
            payload.candidate_id, payload.test_status, urls.len()
        );

        self.fan_out_post(&urls, &wrapper, "test_status").await;
        Ok(())
    }

    /// Sends a ready `postTestStatus` body (see `attempt_check_service::test_event`).
    pub async fn notify_test_event(&self, body: serde_json::Value) {
        if self.base_urls.is_empty() {
            return;
        }
        let urls: Vec<String> = self.base_urls.iter()
            .map(|base| format!("{}{}", base, PATH_POST_TEST_STATUS))
            .collect();
        info!(
            "Pushing test result to 1F: attempt {} status {} → {} target(s)",
            body["attempt_id"], body["status"], urls.len()
        );
        self.fan_out_post(&urls, &json!({ "requestBody": body }), "test_status").await;
    }

    pub async fn notify_candidate_status(
        &self,
        candidate_id: uuid::Uuid,
        status: String,
        vacancy_id: i64,
    ) -> Result<(), String> {
        if self.base_urls.is_empty() {
            return Ok(());
        }

        let payload = json!({
            "event_type": "candidate_status_changed",
            "candidate_id": candidate_id,
            "vacancy_id": vacancy_id,
            "status": status,
            "updated_at": chrono::Utc::now().to_rfc3339(),
        });

        let wrapper = json!({
            "requestBody": payload
        });

        info!(
            "Pushing candidate status update to 1F: candidate {} status {} for vacancy {} → {} target(s)",
            candidate_id, status, vacancy_id, self.base_urls.len()
        );

        let urls: Vec<String> = self.base_urls.iter()
            .map(|base| format!("{}{}", base, PATH_CANDIDATE_RESPONSE))
            .collect();

        self.fan_out_post(&urls, &wrapper, "candidate_status_changed").await;
        Ok(())
    }

    async fn fan_out_post(
        &self,
        urls: &[String],
        body: &serde_json::Value,
        event_label: &str,
    ) {
        if urls.is_empty() {
            return;
        }

        if urls.len() == 1 {
            self.post_single(&urls[0], body, event_label).await;
            return;
        }

        let mut handles = Vec::with_capacity(urls.len());
        for url in urls {
            let client = self.client.clone();
            let url = url.clone();
            let body = body.clone();
            let label = event_label.to_string();
            handles.push(tokio::spawn(async move {
                Self::post_with_client(&client, &url, &body, &label).await;
            }));
        }

        for handle in handles {
            let _ = handle.await;
        }
    }

    async fn post_single(
        &self,
        url: &str,
        body: &serde_json::Value,
        event_label: &str,
    ) {
        Self::post_with_client(&self.client, url, body, event_label).await;
    }

    async fn post_with_client(
        client: &Client,
        url: &str,
        body: &serde_json::Value,
        event_label: &str,
    ) {
        match client.post(url).json(body).send().await {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    info!("1F {} → {} returned {}", event_label, url, status);
                } else {
                    let resp_body = resp.text().await.unwrap_or_default();
                    warn!(
                        "1F {} → {} returned {}: {}",
                        event_label, url, status, resp_body
                    );
                }
            }
            Err(e) => {
                error!("1F {} → {} failed: {}", event_label, url, e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(telegram_id: Option<i64>, source: i32) -> serde_json::Value {
        serde_json::to_value(OneFRequestWrapper {
            request_body: OneFApplicationPayload {
                event_type: "new_application".into(),
                vacancy_id: 78,
                vacancy_name: "Офис-менеджер".into(),
                candidate: OneFCandidateInfo {
                    id: uuid::Uuid::nil().to_string(),
                    telegram_id,
                    fullname: "Иван Петров".into(),
                    name: "Иван".into(),
                    surname: "Петров".into(),
                    email: "a@b.tj".into(),
                    phone: None,
                    dob: None,
                    cv_url: None,
                    ai_rating: None,
                    ai_comment: None,
                    city: None,
                    about: None,
                },
                applied_at: "2026-11-04T07:08:10.000000000+00:00".into(),
                source: Some(source),
            },
        })
        .unwrap()
    }

    #[test]
    fn site_vacancy_replies_are_read_by_status() {
        assert_eq!(
            parse_site_vacancy_reply(r#"{"status": "created", "onef_task_id": 150321}"#),
            Ok(SiteVacancyReply::Created(150321))
        );
        assert_eq!(
            parse_site_vacancy_reply(r#"{"status": "exists", "onef_task_id": "149271"}"#),
            Ok(SiteVacancyReply::Exists(149271))
        );
        let refused = parse_site_vacancy_reply(r#"{"error":"unauthorized","status":"error"}"#).unwrap();
        assert_eq!(refused, SiteVacancyReply::Refused("unauthorized".into()));
        assert!(refused.is_unauthorized());
        assert!(!SiteVacancyReply::Refused("title is required".into()).is_unauthorized());
        assert!(parse_site_vacancy_reply(r#"{"status": "created"}"#).is_err());
        assert!(parse_site_vacancy_reply("<html>502</html>").is_err());
        assert!(parse_site_vacancy_reply(r#"{"ok": true}"#).is_err());
    }

    #[test]
    fn site_vacancy_sends_every_key() {
        let body = serde_json::to_value(OneFSiteVacancy {
            site_vacancy_id: 104,
            title: "Бухгалтер".into(),
            content: None,
            company: Some("КОИНОТИ НАВ".into()),
            direction: None,
            city: None,
            url: None,
            created_at: Some("2026-11-27T09:15:00Z".into()),
            created_by_email: None,
        })
        .unwrap();
        let keys: Vec<&str> = body.as_object().unwrap().keys().map(String::as_str).collect();
        for key in ["site_vacancy_id", "title", "content", "company", "direction", "city", "url", "created_at", "created_by_email"] {
            assert!(keys.contains(&key), "{} missing", key);
        }
        assert!(body["created_by_email"].is_null());
    }

    #[test]
    fn every_application_says_where_it_came_from() {
        let bot = payload(Some(123456789), SOURCE_TELEGRAM);
        assert_eq!(bot["requestBody"]["source"], 1);
        assert_eq!(bot["requestBody"]["candidate"]["telegram_id"], 123456789);
        // No city given: the key is left out rather than sent empty.
        assert!(bot["requestBody"]["candidate"].get("city").is_none());
        assert!(bot["requestBody"]["candidate"].get("about").is_none());

        let site = payload(None, SOURCE_JOB_SITE);
        assert_eq!(site["requestBody"]["source"], 2);
        // Sent as an explicit null, not dropped: 1F's script reads the key.
        assert!(site["requestBody"]["candidate"]["telegram_id"].is_null());
        assert!(site["requestBody"]["candidate"].as_object().unwrap().contains_key("telegram_id"));
    }
}
