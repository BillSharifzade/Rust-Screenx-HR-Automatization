//! Checks a submitted attempt and tells 1F the result.
//!
//! Every attempt, taken in Telegram or entered in 1F from the office or from
//! paper, goes through the same check once submitted (`check_status =
//! 'pending'`): choice questions are scored, the AI scores the open answers
//! and writes a short analysis, and the result goes to 1F as
//! `postTestStatus`. If the AI cannot be reached the check is retried; after
//! [`MAX_CHECK_ATTEMPTS`] the attempt is finished without it, its open answers
//! left for HR (`needs_review`).

use chrono::{DateTime, Utc};
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use rust_decimal::Decimal;
use serde_json::{json, Value as JsonValue};
use sqlx::FromRow;
use uuid::Uuid;

use crate::error::Result;
use crate::services::test_grading;
use crate::AppState;

/// How long one check may hold an attempt before another pass may take it.
const LEASE_MINUTES: i32 = 5;
pub const MAX_CHECK_ATTEMPTS: i32 = 3;
const BATCH: i64 = 5;

#[derive(FromRow)]
struct CheckRow {
    status: String,
    questions_snapshot: JsonValue,
    answers: Option<JsonValue>,
    test_id: Uuid,
    test_version: Option<i32>,
    check_attempts: i32,
    title: String,
    questions: JsonValue,
    passing_score: Decimal,
}

/// Checks the attempts that are due. Returns how many were taken.
pub async fn run_due(state: &AppState) -> Result<usize> {
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE test_attempts SET check_after = NOW() + make_interval(mins => $1) \
         WHERE id IN (SELECT id FROM test_attempts \
                      WHERE check_status = 'pending' AND (check_after IS NULL OR check_after <= NOW()) \
                      ORDER BY completed_at NULLS LAST LIMIT $2 FOR UPDATE SKIP LOCKED) \
         RETURNING id",
    )
    .bind(LEASE_MINUTES)
    .bind(BATCH)
    .fetch_all(&state.pool)
    .await?;
    for id in &ids {
        if let Err(e) = check(state, *id).await {
            tracing::warn!("Check of attempt {} failed: {:?}", id, e);
        }
    }
    Ok(ids.len())
}

async fn check(state: &AppState, id: Uuid) -> Result<()> {
    let row: CheckRow = sqlx::query_as(
        "SELECT a.status, a.questions_snapshot, a.answers, a.test_id, a.test_version, a.check_attempts, \
                t.title, t.questions, t.passing_score \
         FROM test_attempts a JOIN tests t ON t.id = a.test_id WHERE a.id = $1",
    )
    .bind(id)
    .fetch_one(&state.pool)
    .await?;

    // Checked against the questions the candidate saw, not today's version.
    let questions: Vec<JsonValue> = row
        .questions_snapshot
        .as_array()
        .or_else(|| row.questions.as_array())
        .cloned()
        .unwrap_or_default();
    let passing = match row.test_version {
        Some(v) => sqlx::query_scalar::<_, Decimal>(
            "SELECT passing_score FROM test_versions WHERE test_id = $1 AND version = $2",
        )
        .bind(row.test_id)
        .bind(v)
        .fetch_optional(&state.pool)
        .await?
        .unwrap_or(row.passing_score),
        None => row.passing_score,
    };
    let answers: Vec<JsonValue> = row
        .answers
        .as_ref()
        .and_then(JsonValue::as_array)
        .cloned()
        .unwrap_or_default();
    let mut graded = test_grading::grade(&questions, &answers);

    let items: Vec<JsonValue> = graded
        .answers
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let q = questions.get(i);
            json!({
                "question_id": a["question_id"],
                "question": a["question_text"],
                "type": a["type"],
                "options": q.and_then(|q| q.get("options")).cloned().unwrap_or(JsonValue::Null),
                "answer": a["candidate_answer"],
                "correct_answer": a["correct_answer"],
                "is_correct": a["is_correct"],
                "max_points": a["max_points"],
                "grade": graded.for_ai.contains(&i),
            })
        })
        .collect();

    let (analysis, check_status) = match state.ai_service.check_test_attempt(&row.title, &json!(items)).await {
        Ok(result) => {
            for o in result.get("open").and_then(JsonValue::as_array).into_iter().flatten() {
                let qid = o.get("question_id").and_then(JsonValue::as_i64);
                if let Some(&i) = graded
                    .for_ai
                    .iter()
                    .find(|&&i| graded.answers[i]["question_id"].as_i64() == qid)
                {
                    let points = o.get("points").and_then(JsonValue::as_f64).unwrap_or(0.0);
                    test_grading::apply_ai_points(
                        &mut graded.answers[i],
                        points,
                        o.get("comment").and_then(JsonValue::as_str),
                    );
                }
            }
            let analysis = result
                .get("analysis")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|a| !a.is_empty())
                .map(str::to_string);
            (analysis, "done")
        }
        Err(e) => {
            let attempts = row.check_attempts + 1;
            if attempts < MAX_CHECK_ATTEMPTS {
                tracing::warn!("AI check of attempt {} failed (try {}), retrying: {:?}", id, attempts, e);
                sqlx::query(
                    "UPDATE test_attempts SET check_attempts = $2, check_error = $3, \
                     check_after = NOW() + make_interval(mins => $4) WHERE id = $1",
                )
                .bind(id)
                .bind(attempts)
                .bind(e.to_string())
                .bind(2 * attempts)
                .execute(&state.pool)
                .await?;
                return Ok(());
            }
            tracing::error!("AI check of attempt {} gave up after {} tries: {:?}", id, attempts, e);
            sqlx::query("UPDATE test_attempts SET check_error = $2 WHERE id = $1")
                .bind(id)
                .bind(e.to_string())
                .execute(&state.pool)
                .await?;
            (None, "failed")
        }
    };

    let (earned, max) = test_grading::totals(&graded.answers);
    let percentage = if max > 0.0 { earned / max * 100.0 } else { 0.0 };
    let passed = percentage >= passing.to_f64().unwrap_or(0.0);
    let still_for_hr = graded.answers.iter().any(|a| a["needs_review"].as_bool() == Some(true));
    let status = match (row.status.as_str(), still_for_hr) {
        ("completed", true) => "needs_review".to_string(),
        ("needs_review", false) => "completed".to_string(),
        (other, _) => other.to_string(),
    };
    let dec = |v: f64| Decimal::from_f64(v).map(|d| d.round_dp(2)).unwrap_or_default();

    sqlx::query(
        "UPDATE test_attempts SET graded_answers = $2, score = $3, max_score = $4, percentage = $5, \
         passed = $6, analysis = $7, status = $8, check_status = $9, check_attempts = check_attempts + 1, \
         checked_at = NOW(), check_after = NULL WHERE id = $1",
    )
    .bind(id)
    .bind(json!(graded.answers))
    .bind(dec(earned))
    .bind(dec(max))
    .bind(dec(percentage))
    .bind(passed)
    .bind(&analysis)
    .bind(&status)
    .bind(check_status)
    .execute(&state.pool)
    .await?;
    tracing::info!(
        "Attempt {} checked: {}/{} ({:.1}%), passed {}, status {}",
        id,
        earned,
        max,
        percentage,
        passed,
        status
    );

    notify(state, id).await;
    Ok(())
}

#[derive(FromRow)]
struct EventRow {
    id: Uuid,
    test_id: Uuid,
    status: String,
    score: Option<Decimal>,
    max_score: Option<Decimal>,
    percentage: Option<Decimal>,
    passed: Option<bool>,
    graded_answers: Option<JsonValue>,
    analysis: Option<String>,
    external_attempt_id: Option<String>,
    channel: String,
    test_version: Option<i32>,
    check_status: Option<String>,
    metadata: Option<JsonValue>,
    candidate_email: String,
    started_at: Option<DateTime<Utc>>,
    completed_at: Option<DateTime<Utc>>,
    test_external_id: Option<String>,
    test_source: Option<String>,
}

/// Sends the attempt's current state to 1F (`postTestStatus`). Failures are
/// logged: 1F's side of a test result is never worth failing a candidate's
/// request over.
pub async fn notify(state: &AppState, attempt_id: Uuid) {
    match test_event(state, attempt_id).await {
        Ok(Some(body)) => state.onef_service.notify_test_event(body).await,
        Ok(None) => tracing::warn!("Attempt {}: no candidate to report to 1F", attempt_id),
        Err(e) => tracing::warn!("Attempt {}: result event not built: {:?}", attempt_id, e),
    }
}

/// The `postTestStatus` body. The fields 1F asked for on 2026-11-28 come
/// first; the older ones (`test_status`, `event_data`, …) stay for what 1F
/// already reads.
pub async fn test_event(state: &AppState, attempt_id: Uuid) -> Result<Option<JsonValue>> {
    let a: EventRow = sqlx::query_as(
        "SELECT a.id, a.test_id, a.status, a.score, a.max_score, a.percentage, a.passed, a.graded_answers, \
                a.analysis, a.external_attempt_id, a.channel, a.test_version, a.check_status, a.metadata, \
                a.candidate_email, a.started_at, a.completed_at, \
                t.external_id AS test_external_id, t.source AS test_source \
         FROM test_attempts a JOIN tests t ON t.id = a.test_id WHERE a.id = $1",
    )
    .bind(attempt_id)
    .fetch_one(&state.pool)
    .await?;

    let meta = a.metadata.clone().unwrap_or(JsonValue::Null);
    let meta_str = |key: &str| -> Option<String> {
        match meta.get(key) {
            Some(JsonValue::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
            Some(JsonValue::Number(n)) => Some(n.to_string()),
            _ => None,
        }
    };

    let candidate_id: Option<Uuid> = match meta_str("candidate_id").and_then(|s| Uuid::parse_str(&s).ok()) {
        Some(id) => Some(id),
        None => sqlx::query_scalar("SELECT id FROM candidates WHERE lower(email) = lower($1) LIMIT 1")
            .bind(&a.candidate_email)
            .fetch_optional(&state.pool)
            .await?,
    };
    let Some(candidate_id) = candidate_id else {
        return Ok(None);
    };

    // The job site vacancy number, as `vacancy_id` has always carried.
    let mut vacancy_id = meta.get("vacancy_id").and_then(JsonValue::as_i64);
    if vacancy_id.is_none() {
        vacancy_id = sqlx::query_scalar(
            "SELECT COALESCE((SELECT vacancy_id FROM candidate_applications WHERE candidate_id = $1 \
                              ORDER BY created_at DESC LIMIT 1), vacancy_id) FROM candidates WHERE id = $1",
        )
        .bind(candidate_id)
        .fetch_optional(&state.pool)
        .await?
        .flatten();
    }

    let checked = matches!(a.check_status.as_deref(), Some("done") | Some("failed"));
    let num = |d: Option<Decimal>| if checked { d.and_then(|d| d.to_f64()) } else { None };
    let questions: Vec<JsonValue> = if checked {
        a.graded_answers
            .as_ref()
            .and_then(JsonValue::as_array)
            .into_iter()
            .flatten()
            .map(|g| {
                json!({
                    "name": g.get("name").cloned().unwrap_or_else(|| json!(format!(
                        "q{}", g.get("question_id").and_then(JsonValue::as_i64).unwrap_or(0)))),
                    "correct": g.get("is_correct").cloned().unwrap_or(JsonValue::Null),
                    "points": g.get("points_earned").cloned().unwrap_or(json!(0)),
                    "max_points": g.get("max_points").cloned().unwrap_or(json!(0)),
                })
            })
            .collect()
    } else {
        Vec::new()
    };

    let config = crate::config::get_config();
    let result_path = format!("uploads/results/{}.txt", a.id);
    let result_url = tokio::fs::metadata(&result_path)
        .await
        .ok()
        .map(|_| format!("{}/{}", config.webapp_url.trim_end_matches('/'), result_path));
    let (score, max_score, percent) = (num(a.score), num(a.max_score), num(a.percentage));
    let passed = if checked { a.passed } else { None };

    Ok(Some(json!({
        "event": "test_status_changed",
        "event_type": "test_status_changed",
        "attempt_id": a.id,
        "external_attempt_id": a.external_attempt_id,
        "hiring_task_id_1f": meta_str("hiring_task_id_1f"),
        "vacancy_id_1f": meta_str("vacancy_id_1f"),
        "candidate_id": candidate_id,
        "test_id": a.test_id,
        "test_external_id": if a.test_source.as_deref() == Some("onef") { a.test_external_id.clone() } else { None },
        "test_version": a.test_version,
        "channel": a.channel,
        "status": a.status,
        "score": score,
        "max_score": max_score,
        "percent": percent.map(|p| (p * 10.0).round() / 10.0),
        "passed": passed,
        "analysis": a.analysis,
        "questions": questions,
        "started_at": a.started_at,
        "completed_at": a.completed_at,
        "vacancy_id": vacancy_id,
        "test_status": a.status,
        "event_date": Utc::now().to_rfc3339(),
        "event_data": {
            "attempt_id": a.id,
            "user_score": score,
            "max_score": max_score,
            "percentage": percent,
            "passed": passed,
            "result_url": result_url,
        },
    })))
}
