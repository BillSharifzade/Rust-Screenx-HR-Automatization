//! The AI's structured reading of each candidate's current CV, shown in 1F's
//! candidate card as `ai_profile` (`GET /api/onef/candidates/{id}`).
//!
//! A worker reads every candidate whose current CV has no profile yet; a new
//! CV makes the old profile stale and it is read again. Months of experience
//! are counted here from the dates the AI read, not taken from the AI.

use chrono::{Datelike, NaiveDate, Utc};
use serde_json::{json, Value as JsonValue};
use sqlx::FromRow;
use uuid::Uuid;

use crate::error::Result;
use crate::AppState;

pub const MAX_ATTEMPTS: i32 = 3;
/// How long one read may hold a candidate before another pass may take it.
const LEASE_MINUTES: i32 = 15;
const BATCH: i64 = 3;

#[derive(FromRow)]
struct Due {
    id: Uuid,
    name: String,
    cv_url: String,
}

/// Reads the profiles that are due. Returns how many were taken.
pub async fn run_due(state: &AppState) -> Result<usize> {
    let due: Vec<Due> = sqlx::query_as(
        "SELECT c.id, c.name, c.cv_url FROM candidates c \
         LEFT JOIN candidate_ai_profiles p ON p.candidate_id = c.id \
         WHERE c.cv_url IS NOT NULL AND btrim(c.cv_url) <> '' \
           AND (p.candidate_id IS NULL OR p.cv_url <> c.cv_url \
                OR (p.status = 'processing' AND (p.retry_after IS NULL OR p.retry_after <= NOW()))) \
         ORDER BY c.updated_at DESC NULLS LAST LIMIT $1",
    )
    .bind(BATCH)
    .fetch_all(&state.pool)
    .await?;

    for c in &due {
        // A new CV starts the count of tries afresh.
        let attempts: i32 = sqlx::query_scalar(
            "INSERT INTO candidate_ai_profiles (candidate_id, cv_url, status, attempts, retry_after, updated_at) \
             VALUES ($1, $2, 'processing', 1, NOW() + make_interval(mins => $3), NOW()) \
             ON CONFLICT (candidate_id) DO UPDATE SET \
                 attempts = CASE WHEN candidate_ai_profiles.cv_url = EXCLUDED.cv_url \
                                 THEN candidate_ai_profiles.attempts + 1 ELSE 1 END, \
                 cv_url = EXCLUDED.cv_url, status = 'processing', error = NULL, \
                 profile = CASE WHEN candidate_ai_profiles.cv_url = EXCLUDED.cv_url \
                                THEN candidate_ai_profiles.profile END, \
                 retry_after = EXCLUDED.retry_after, updated_at = NOW() \
             RETURNING attempts",
        )
        .bind(c.id)
        .bind(&c.cv_url)
        .bind(LEASE_MINUTES)
        .fetch_one(&state.pool)
        .await?;

        let cv_text = crate::routes::candidate_routes::extract_text_from_file(&c.cv_url).await;
        match state.ai_service.extract_ai_profile(&c.name, &cv_text, Some(&c.cv_url)).await {
            Ok(raw) => {
                let profile = normalize(&raw, Utc::now().date_naive());
                sqlx::query(
                    "UPDATE candidate_ai_profiles SET status = 'ready', profile = $3, error = NULL, \
                     retry_after = NULL, updated_at = NOW() WHERE candidate_id = $1 AND cv_url = $2",
                )
                .bind(c.id)
                .bind(&c.cv_url)
                .bind(profile)
                .execute(&state.pool)
                .await?;
                tracing::info!("AI profile of candidate {} is ready", c.id);
            }
            Err(e) => {
                let failed = attempts >= MAX_ATTEMPTS;
                tracing::warn!("AI profile of candidate {} failed (try {}): {:?}", c.id, attempts, e);
                sqlx::query(
                    "UPDATE candidate_ai_profiles SET status = $3, error = $4, \
                     retry_after = NOW() + make_interval(mins => $5), updated_at = NOW() \
                     WHERE candidate_id = $1 AND cv_url = $2",
                )
                .bind(c.id)
                .bind(&c.cv_url)
                .bind(if failed { "failed" } else { "processing" })
                .bind(e.to_string())
                .bind(5 * attempts)
                .execute(&state.pool)
                .await?;
            }
        }
    }
    Ok(due.len())
}

#[derive(FromRow)]
struct Stored {
    cv_url: String,
    status: String,
    profile: Option<JsonValue>,
    updated_at: chrono::DateTime<Utc>,
}

/// `ai_profile` as 1F reads it: `ready`, `processing`, `failed` or
/// `no_resume`, with the profile's fields when ready.
pub async fn for_candidate(state: &AppState, candidate_id: Uuid, cv_url: Option<&str>) -> Result<JsonValue> {
    let Some(cv_url) = cv_url.map(str::trim).filter(|u| !u.is_empty()) else {
        return Ok(empty("no_resume", None));
    };
    let stored: Option<Stored> = sqlx::query_as(
        "SELECT cv_url, status, profile, updated_at FROM candidate_ai_profiles WHERE candidate_id = $1",
    )
    .bind(candidate_id)
    .fetch_optional(&state.pool)
    .await?;
    Ok(match stored {
        Some(s) if s.cv_url == cv_url && s.status == "ready" => {
            let mut p = s.profile.unwrap_or_else(|| json!({}));
            p["status"] = json!("ready");
            p["updated_at"] = json!(s.updated_at);
            p
        }
        Some(s) if s.cv_url == cv_url && s.status == "failed" => empty("failed", Some(s.updated_at)),
        _ => empty("processing", None),
    })
}

/// The status of the profile of the candidate's current CV, for a reply that
/// only needs the word.
pub async fn status_of(state: &AppState, candidate_id: Uuid, cv_url: Option<&str>) -> Result<String> {
    Ok(for_candidate(state, candidate_id, cv_url).await?["status"]
        .as_str()
        .unwrap_or("processing")
        .to_string())
}

fn empty(status: &str, updated_at: Option<chrono::DateTime<Utc>>) -> JsonValue {
    json!({
        "status": status,
        "updated_at": updated_at,
        "main_field": null,
        "total_experience_months": null,
        "experience": [],
        "certificates": [],
        "education": [],
        "languages": [],
        "skills": [],
        "summary": null,
    })
}

/// The AI's answer in the agreed shape, with months counted from the dates.
pub fn normalize(raw: &JsonValue, today: NaiveDate) -> JsonValue {
    let text = |v: Option<&JsonValue>| -> JsonValue {
        match v.and_then(JsonValue::as_str).map(str::trim) {
            Some(s) if !s.is_empty() && !s.eq_ignore_ascii_case("null") => json!(s),
            _ => JsonValue::Null,
        }
    };
    let year = |v: Option<&JsonValue>| -> JsonValue {
        match v {
            Some(JsonValue::Number(n)) => n.as_i64().filter(|y| (1950..=2100).contains(y)).map(|y| json!(y)).unwrap_or(JsonValue::Null),
            Some(JsonValue::String(s)) => s.trim().get(..4).and_then(|y| y.parse::<i64>().ok())
                .filter(|y| (1950..=2100).contains(y)).map(|y| json!(y)).unwrap_or(JsonValue::Null),
            _ => JsonValue::Null,
        }
    };
    let list = |key: &str| raw.get(key).and_then(JsonValue::as_array).cloned().unwrap_or_default();

    let mut periods = Vec::new();
    let experience: Vec<JsonValue> = list("experience")
        .iter()
        .filter(|e| e.is_object())
        .map(|e| {
            let start = month(e.get("start"));
            let end = month(e.get("end"));
            let months = start.map(|s| {
                let until = end.unwrap_or(today);
                months_between(s, until)
            });
            if let Some(s) = start {
                periods.push((s, end.unwrap_or(today)));
            }
            json!({
                "company": text(e.get("company")),
                "position": text(e.get("position")),
                "start": start.map(|d| d.format("%Y-%m").to_string()),
                "end": end.map(|d| d.format("%Y-%m").to_string()),
                "months": months,
                "duties": text(e.get("duties")),
            })
        })
        .collect();
    let total = if periods.is_empty() { None } else { Some(union_months(periods)) };

    json!({
        "main_field": text(raw.get("main_field")),
        "total_experience_months": total,
        "experience": experience,
        "certificates": list("certificates").iter().filter(|c| c.is_object()).map(|c| json!({
            "name": text(c.get("name")), "issuer": text(c.get("issuer")), "year": year(c.get("year")),
        })).filter(|c| !c["name"].is_null()).collect::<Vec<_>>(),
        "education": list("education").iter().filter(|c| c.is_object()).map(|c| json!({
            "institution": text(c.get("institution")), "degree": text(c.get("degree")),
            "field": text(c.get("field")), "year_end": year(c.get("year_end")),
        })).filter(|c| !c["institution"].is_null()).collect::<Vec<_>>(),
        "languages": list("languages").iter().filter(|c| c.is_object()).map(|c| json!({
            "name": text(c.get("name")), "level": text(c.get("level")),
        })).filter(|c| !c["name"].is_null()).collect::<Vec<_>>(),
        "skills": list("skills").iter().filter_map(|s| s.as_str()).map(str::trim)
            .filter(|s| !s.is_empty()).collect::<Vec<_>>(),
        "summary": text(raw.get("summary")),
    })
}

/// `"YYYY-MM"` (or `"YYYY"`) as the first day of that month.
fn month(v: Option<&JsonValue>) -> Option<NaiveDate> {
    let s = v?.as_str()?.trim();
    let year: i32 = s.get(..4)?.parse().ok()?;
    let m: u32 = s.get(5..7).and_then(|m| m.parse().ok()).unwrap_or(1);
    NaiveDate::from_ymd_opt(year, m.clamp(1, 12), 1)
}

/// Whole months from `start` to `end`, the month worked in counted: Mar–Mar is 1.
fn months_between(start: NaiveDate, end: NaiveDate) -> i64 {
    let n = (end.year() - start.year()) as i64 * 12 + end.month() as i64 - start.month() as i64 + 1;
    n.max(0)
}

/// Months of experience, overlapping jobs counted once.
fn union_months(mut periods: Vec<(NaiveDate, NaiveDate)>) -> i64 {
    periods.retain(|(s, e)| e >= s);
    periods.sort();
    let mut total = 0;
    let mut current: Option<(NaiveDate, NaiveDate)> = None;
    for (s, e) in periods {
        current = match current {
            Some((cs, ce)) if s <= ce => Some((cs, ce.max(e))),
            Some((cs, ce)) => {
                total += months_between(cs, ce);
                Some((s, e))
            }
            None => Some((s, e)),
        };
    }
    if let Some((cs, ce)) = current {
        total += months_between(cs, ce);
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn months_come_from_the_dates_with_overlaps_counted_once() {
        let raw = json!({
            "main_field": "Продажи",
            "experience": [
                {"company": "А", "position": "Менеджер", "start": "2021-03", "end": null, "duties": "Продажи"},
                {"company": "Б", "position": "Продавец", "start": "2019-01", "end": "2021-06"},
                {"company": "В", "start": null, "end": null}
            ],
            "certificates": [{"name": "1С", "issuer": null, "year": "2023"}, {"name": ""}],
            "skills": ["Excel", " "],
            "summary": "Кратко"
        });
        let p = normalize(&raw, NaiveDate::from_ymd_opt(2026, 11, 30).unwrap());
        assert_eq!(p["experience"][0]["months"], 69); // 2021-03 .. 2026-11
        assert_eq!(p["experience"][0]["end"], JsonValue::Null);
        assert_eq!(p["experience"][1]["months"], 30);
        assert_eq!(p["experience"][2]["months"], JsonValue::Null);
        // 2019-01 .. 2026-11, the overlap counted once.
        assert_eq!(p["total_experience_months"], 95);
        assert_eq!(p["certificates"], json!([{"name": "1С", "issuer": null, "year": 2023}]));
        assert_eq!(p["skills"], json!(["Excel"]));
        assert_eq!(p["education"], json!([]));
    }

    #[test]
    fn no_dates_no_total() {
        let p = normalize(&json!({"experience": []}), NaiveDate::from_ymd_opt(2026, 1, 1).unwrap());
        assert_eq!(p["total_experience_months"], JsonValue::Null);
        assert_eq!(p["summary"], JsonValue::Null);
    }
}
