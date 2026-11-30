//! Tests written in 1F and the attempts 1F enters: `POST /tests/import`,
//! `GET /tests/{id}` (also as SurveyJS), `GET /tests/{id}/pdf` and
//! `POST /attempts/external`.

use axum::{
    extract::{Path, Query, State},
    http::{header, StatusCode},
    response::IntoResponse,
    Json,
};
use chrono::{DateTime, Utc};
use rust_decimal::prelude::{FromPrimitive, ToPrimitive};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{json, Value as JsonValue};
use sqlx::FromRow;
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::services::survey;
use crate::AppState;

pub const SOURCE_ONEF: &str = "onef";

/// A body sent bare or wrapped in `requestBody`.
fn unwrap_body(body: JsonValue) -> JsonValue {
    match body {
        JsonValue::Object(mut map) if map.contains_key("requestBody") => {
            map.remove("requestBody").unwrap_or(JsonValue::Null)
        }
        other => other,
    }
}

/// A 1F number, sent as a string or a number.
pub fn id_string(v: Option<&JsonValue>) -> Option<String> {
    match v? {
        JsonValue::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        JsonValue::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

#[derive(Debug, Deserialize)]
struct ImportTest {
    external_id: Option<JsonValue>,
    title: Option<String>,
    #[serde(rename = "type", default)]
    kind: Option<String>,
    duration_min: Option<i32>,
    pass_score: Option<f64>,
    attempts: Option<i32>,
    shuffle_questions: Option<bool>,
    shuffle_options: Option<bool>,
    version: Option<i32>,
    description: Option<String>,
    instructions: Option<String>,
    survey: Option<JsonValue>,
}

#[derive(FromRow)]
struct StoredTest {
    id: Uuid,
    version: i32,
}

/// `POST /api/onef/tests/import`: store a test written in 1F, or a newer
/// version of one. The same version again changes nothing.
pub async fn import_test(State(state): State<AppState>, Json(body): Json<JsonValue>) -> Result<impl IntoResponse> {
    let req: ImportTest = serde_json::from_value(unwrap_body(body))
        .map_err(|e| Error::BadRequest(format!("Неверное тело запроса: {}", e)))?;
    let external_id = id_string(req.external_id.as_ref())
        .ok_or_else(|| Error::BadRequest("external_id обязателен".into()))?;
    let title = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| Error::BadRequest("title обязателен".into()))?
        .to_string();
    let survey_json = req.survey.clone().ok_or_else(|| Error::BadRequest("survey обязателен".into()))?;
    let version = req.version.unwrap_or(1);
    if version < 1 {
        return Err(Error::BadRequest("version должна быть ≥ 1".into()));
    }
    let is_presentation = match req.kind.as_deref().map(str::trim).unwrap_or("test") {
        "test" | "" => false,
        "presentation" => true,
        other => return Err(Error::BadRequest(format!("type «{}»: допустимы test и presentation", other))),
    };
    let pass_score = req.pass_score.unwrap_or(70.0);
    if !(0.0..=100.0).contains(&pass_score) {
        return Err(Error::BadRequest("pass_score — процент от 0 до 100".into()));
    }
    let duration = req.duration_min.unwrap_or(if is_presentation { 0 } else { 60 }).max(0);

    let (questions, themes) = if is_presentation {
        let themes = survey::presentation_themes(&survey_json);
        if themes.is_empty() {
            return Err(Error::BadRequest("В задании на презентацию нет ни одной темы".into()));
        }
        (json!([]), Some(json!(themes)))
    } else {
        (json!(survey::questions_from_survey(&survey_json).map_err(Error::BadRequest)?), None)
    };
    let test_type = if is_presentation { "presentation" } else { "question_based" };
    let passing = Decimal::from_f64(pass_score).map(|d| d.round_dp(2)).unwrap_or_default();
    let description = req
        .description
        .clone()
        .or_else(|| survey_json.get("description").and_then(JsonValue::as_str).map(str::to_string));

    let mut tx = state.pool.begin().await?;
    let existing: Option<StoredTest> = sqlx::query_as(
        "SELECT id, version FROM tests WHERE source = $1 AND external_id = $2 FOR UPDATE",
    )
    .bind(SOURCE_ONEF)
    .bind(&external_id)
    .fetch_optional(&mut *tx)
    .await?;

    let (test_id, created, status) = match existing {
        Some(t) if version == t.version => {
            tx.commit().await?;
            return Ok((
                StatusCode::OK,
                Json(json!({
                    "test_id": t.id, "external_id": external_id, "version": t.version,
                    "created": false, "updated": false,
                })),
            ));
        }
        Some(t) if version < t.version => {
            return Err(Error::Conflict(format!(
                "Версия {} старше той, что уже есть ({})",
                version, t.version
            )));
        }
        Some(t) => {
            sqlx::query(
                "UPDATE tests SET title = $2, description = $3, instructions = $4, questions = $5, \
                 duration_minutes = $6, passing_score = $7, max_attempts = $8, shuffle_questions = $9, \
                 shuffle_options = $10, test_type = $11, presentation_themes = $12, survey = $13, \
                 version = $14, is_active = TRUE, updated_at = NOW() WHERE id = $1",
            )
            .bind(t.id)
            .bind(&title)
            .bind(&description)
            .bind(&req.instructions)
            .bind(&questions)
            .bind(duration)
            .bind(passing)
            .bind(req.attempts.unwrap_or(1))
            .bind(req.shuffle_questions.unwrap_or(false))
            .bind(req.shuffle_options.unwrap_or(false))
            .bind(test_type)
            .bind(&themes)
            .bind(&survey_json)
            .bind(version)
            .execute(&mut *tx)
            .await?;
            (t.id, false, StatusCode::OK)
        }
        None => {
            let id: Uuid = sqlx::query_scalar(
                "INSERT INTO tests (external_id, title, description, instructions, questions, duration_minutes, \
                 passing_score, max_attempts, shuffle_questions, shuffle_options, show_results_immediately, \
                 is_active, test_type, presentation_themes, source, version, survey) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, FALSE, TRUE, $11, $12, $13, $14, $15) \
                 RETURNING id",
            )
            .bind(&external_id)
            .bind(&title)
            .bind(&description)
            .bind(&req.instructions)
            .bind(&questions)
            .bind(duration)
            .bind(passing)
            .bind(req.attempts.unwrap_or(1))
            .bind(req.shuffle_questions.unwrap_or(false))
            .bind(req.shuffle_options.unwrap_or(false))
            .bind(test_type)
            .bind(&themes)
            .bind(SOURCE_ONEF)
            .bind(version)
            .bind(&survey_json)
            .fetch_one(&mut *tx)
            .await?;
            (id, true, StatusCode::CREATED)
        }
    };
    sqlx::query(
        "INSERT INTO test_versions (test_id, version, questions, survey, passing_score) VALUES ($1, $2, $3, $4, $5) \
         ON CONFLICT (test_id, version) DO UPDATE SET questions = EXCLUDED.questions, survey = EXCLUDED.survey, \
         passing_score = EXCLUDED.passing_score",
    )
    .bind(test_id)
    .bind(version)
    .bind(&questions)
    .bind(&survey_json)
    .bind(passing)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;

    tracing::info!(
        "1F test {} v{} {} as {}",
        external_id,
        version,
        if created { "imported" } else { "updated" },
        test_id
    );
    Ok((
        status,
        Json(json!({
            "test_id": test_id, "external_id": external_id, "version": version,
            "created": created, "updated": !created,
        })),
    ))
}

#[derive(FromRow)]
struct TestRow {
    id: Uuid,
    external_id: Option<String>,
    title: String,
    description: Option<String>,
    instructions: Option<String>,
    questions: JsonValue,
    duration_minutes: i32,
    passing_score: Decimal,
    max_attempts: Option<i32>,
    shuffle_questions: Option<bool>,
    shuffle_options: Option<bool>,
    is_active: Option<bool>,
    test_type: Option<String>,
    presentation_themes: Option<JsonValue>,
    source: Option<String>,
    version: i32,
    survey: Option<JsonValue>,
}

/// A test by its platform id or, for a test imported from 1F, its 1F number.
async fn find_test(state: &AppState, id: &str) -> Result<TestRow> {
    const COLUMNS: &str = "id, external_id, title, description, instructions, questions, duration_minutes, \
        passing_score, max_attempts, shuffle_questions, shuffle_options, is_active, test_type, \
        presentation_themes, source, version, survey";
    let row: Option<TestRow> = match Uuid::parse_str(id.trim()) {
        Ok(uuid) => sqlx::query_as(&format!("SELECT {} FROM tests WHERE id = $1", COLUMNS))
            .bind(uuid)
            .fetch_optional(&state.pool)
            .await?,
        Err(_) => sqlx::query_as(&format!("SELECT {} FROM tests WHERE source = $1 AND external_id = $2", COLUMNS))
            .bind(SOURCE_ONEF)
            .bind(id.trim())
            .fetch_optional(&state.pool)
            .await?,
    };
    row.ok_or_else(|| Error::NotFound(format!("Теста {} нет", id)))
}

#[derive(Debug, Deserialize)]
pub struct TestFormat {
    format: Option<String>,
}

/// `GET /api/onef/tests/{id}`: the test with its questions, or with
/// `?format=surveyjs` in the shape `POST /tests/import` takes, right answers
/// and points included.
pub async fn get_test(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Query(q): Query<TestFormat>,
) -> Result<impl IntoResponse> {
    let t = find_test(&state, &id).await?;
    let pass_score = t.passing_score.to_f64().unwrap_or(0.0);
    let kind = if t.test_type.as_deref() == Some("presentation") { "presentation" } else { "test" };
    let from_onef = t.source.as_deref() == Some(SOURCE_ONEF);
    match q.format.as_deref().map(str::trim) {
        Some("surveyjs") => {
            let survey_json = match (&t.survey, kind) {
                (Some(s), _) if from_onef => s.clone(),
                (_, "presentation") => json!({ "pages": [{ "name": "page1", "elements":
                    t.presentation_themes.as_ref().and_then(JsonValue::as_array).into_iter().flatten()
                        .enumerate()
                        .map(|(i, theme)| json!({ "type": "comment", "name": format!("theme{}", i + 1), "title": theme }))
                        .collect::<Vec<_>>() }] }),
                _ => survey::survey_from_questions(&t.questions),
            };
            Ok(Json(json!({
                "test_id": t.id,
                "external_id": if from_onef { t.external_id.clone() } else { Some(t.id.to_string()) },
                "title": t.title,
                "type": kind,
                "duration_min": t.duration_minutes,
                "pass_score": pass_score,
                "attempts": t.max_attempts.unwrap_or(1),
                "shuffle_questions": t.shuffle_questions.unwrap_or(false),
                "shuffle_options": t.shuffle_options.unwrap_or(false),
                "version": t.version,
                "description": t.description,
                "survey": survey_json,
            })))
        }
        None | Some("") | Some("json") => Ok(Json(json!({
            "test_id": t.id,
            "external_id": t.external_id,
            "source": if from_onef { "onef" } else { "hrm" },
            "title": t.title,
            "description": t.description,
            "instructions": t.instructions,
            "type": kind,
            "duration_min": t.duration_minutes,
            "pass_score": pass_score,
            "attempts": t.max_attempts.unwrap_or(1),
            "shuffle_questions": t.shuffle_questions.unwrap_or(false),
            "shuffle_options": t.shuffle_options.unwrap_or(false),
            "is_active": t.is_active.unwrap_or(true),
            "version": t.version,
            "questions": t.questions,
            "presentation_themes": t.presentation_themes,
        }))),
        Some(other) => Err(Error::BadRequest(format!("format «{}»: допустим surveyjs", other))),
    }
}

/// `GET /api/onef/tests/{id}/pdf`: the paper version, without answers.
pub async fn get_test_pdf(State(state): State<AppState>, Path(id): Path<String>) -> Result<impl IntoResponse> {
    let t = find_test(&state, &id).await?;
    let questions: Vec<JsonValue> = if t.test_type.as_deref() == Some("presentation") {
        t.presentation_themes
            .as_ref()
            .and_then(JsonValue::as_array)
            .into_iter()
            .flatten()
            .map(|theme| json!({ "type": "short_answer", "question": theme }))
            .collect()
    } else {
        t.questions.as_array().cloned().unwrap_or_default()
    };
    let pdf = crate::services::pdf_service::PdfService::generate_answer_sheet_pdf(
        &t.title,
        t.instructions.as_deref(),
        t.duration_minutes,
        &questions,
    )?;
    let filename = format!("test-{}.pdf", t.external_id.clone().unwrap_or_else(|| t.id.to_string()));
    Ok((
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/pdf".to_string()),
            (header::CONTENT_DISPOSITION, format!("attachment; filename=\"{}\"", filename)),
        ],
        pdf,
    ))
}

#[derive(Debug, Deserialize)]
struct ExternalAttempt {
    external_attempt_id: Option<JsonValue>,
    candidate_id: Option<String>,
    test_id: Option<JsonValue>,
    test_version: Option<i32>,
    vacancy_id_1f: Option<JsonValue>,
    hiring_task_id_1f: Option<JsonValue>,
    channel: Option<String>,
    started_at: Option<String>,
    completed_at: Option<String>,
    #[serde(default)]
    answers: Vec<JsonValue>,
}

fn parse_time(v: Option<&str>, field: &str) -> Result<Option<DateTime<Utc>>> {
    match v.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(s) => DateTime::parse_from_rfc3339(s)
            .map(|d| Some(d.with_timezone(&Utc)))
            .map_err(|_| Error::BadRequest(format!("{}: нужно время ISO 8601 с часовым поясом", field))),
    }
}

/// What 1F sees of an attempt's check: `checking` until the AI is done.
fn reported_status(check_status: Option<&str>, status: &str) -> String {
    match check_status {
        Some("pending") => "checking".to_string(),
        _ => status.to_string(),
    }
}

/// `POST /api/onef/attempts/external`: answers of a test taken in 1F, at the
/// office or on paper. Checked like a Telegram attempt, in the background;
/// the result comes to 1F as `postTestStatus`. The same
/// `external_attempt_id` again returns the same attempt.
pub async fn create_external_attempt(
    State(state): State<AppState>,
    Json(body): Json<JsonValue>,
) -> Result<impl IntoResponse> {
    let req: ExternalAttempt = serde_json::from_value(unwrap_body(body))
        .map_err(|e| Error::BadRequest(format!("Неверное тело запроса: {}", e)))?;
    let external_attempt_id = id_string(req.external_attempt_id.as_ref())
        .ok_or_else(|| Error::BadRequest("external_attempt_id обязателен".into()))?;

    if let Some((id, check, status)) = sqlx::query_as::<_, (Uuid, Option<String>, String)>(
        "SELECT id, check_status, status FROM test_attempts WHERE external_attempt_id = $1",
    )
    .bind(&external_attempt_id)
    .fetch_optional(&state.pool)
    .await?
    {
        return Ok((
            StatusCode::ACCEPTED,
            Json(json!({ "attempt_id": id, "status": reported_status(check.as_deref(), &status), "created": false })),
        ));
    }

    let channel = match req.channel.as_deref().map(str::trim) {
        Some("office") => "office",
        Some("paper") => "paper",
        Some(other) => return Err(Error::BadRequest(format!("channel «{}»: допустимы office и paper", other))),
        None => return Err(Error::BadRequest("channel обязателен: office или paper".into())),
    };
    let candidate_id = req
        .candidate_id
        .as_deref()
        .and_then(|s| Uuid::parse_str(s.trim()).ok())
        .ok_or_else(|| Error::BadRequest("candidate_id — UUID кандидата в HRM".into()))?;
    let candidate = state
        .candidate_service
        .get_candidate(candidate_id)
        .await?
        .ok_or_else(|| Error::NotFound(format!("Кандидата {} нет", candidate_id)))?;
    let test_ref = id_string(req.test_id.as_ref()).ok_or_else(|| Error::BadRequest("test_id обязателен".into()))?;
    let test = find_test(&state, &test_ref).await?;
    if test.test_type.as_deref() == Some("presentation") {
        return Err(Error::BadRequest("Ответы на презентацию так не принимаются".into()));
    }

    // Checked against the version the candidate took.
    let (version, questions) = match req.test_version {
        Some(v) if v != test.version => {
            let q: Option<JsonValue> = sqlx::query_scalar(
                "SELECT questions FROM test_versions WHERE test_id = $1 AND version = $2",
            )
            .bind(test.id)
            .bind(v)
            .fetch_optional(&state.pool)
            .await?;
            (v, q.ok_or_else(|| Error::BadRequest(format!("У теста нет версии {}", v)))?)
        }
        _ => (test.version, test.questions.clone()),
    };
    let question_list = questions.as_array().cloned().unwrap_or_default();
    let answers = survey::answers_by_name(&question_list, &req.answers).map_err(Error::BadRequest)?;

    let completed_at = parse_time(req.completed_at.as_deref(), "completed_at")?.unwrap_or_else(Utc::now);
    let started_at = parse_time(req.started_at.as_deref(), "started_at")?;
    let spent = started_at.map(|s| (completed_at - s).num_seconds().max(0) as i32);
    let metadata = json!({
        "source": "onef",
        "candidate_id": candidate_id,
        "channel": channel,
        "vacancy_id_1f": id_string(req.vacancy_id_1f.as_ref()),
        "hiring_task_id_1f": id_string(req.hiring_task_id_1f.as_ref()),
    });
    let candidate_external_id = sqlx::query_scalar::<_, Option<String>>(
        "SELECT onef_external_id FROM candidates WHERE id = $1",
    )
    .bind(candidate_id)
    .fetch_one(&state.pool)
    .await?
    .or_else(|| candidate.telegram_id.map(|t| t.to_string()));

    let inserted: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO test_attempts (test_id, candidate_external_id, candidate_name, candidate_email, \
             candidate_telegram_id, candidate_phone, access_token, expires_at, questions_snapshot, answers, \
             started_at, completed_at, time_spent_seconds, status, metadata, external_attempt_id, channel, \
             test_version, check_status, check_after) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $8, $12, 'completed', $13, $14, $15, $16, 'pending', NOW()) \
         ON CONFLICT (external_attempt_id) WHERE external_attempt_id IS NOT NULL DO NOTHING \
         RETURNING id",
    )
    .bind(test.id)
    .bind(&candidate_external_id)
    .bind(&candidate.name)
    .bind(&candidate.email)
    .bind(candidate.telegram_id)
    .bind(&candidate.phone)
    .bind(crate::utils::token::generate_access_token(32))
    .bind(completed_at)
    .bind(&questions)
    .bind(json!(answers))
    .bind(started_at)
    .bind(spent)
    .bind(&metadata)
    .bind(&external_attempt_id)
    .bind(channel)
    .bind(version)
    .fetch_optional(&state.pool)
    .await?;

    let (attempt_id, created) = match inserted {
        Some(id) => (id, true),
        // Sent twice at once: the other request stored it.
        None => (
            sqlx::query_scalar("SELECT id FROM test_attempts WHERE external_attempt_id = $1")
                .bind(&external_attempt_id)
                .fetch_one(&state.pool)
                .await?,
            false,
        ),
    };
    tracing::info!(
        "1F attempt {} ({}) for candidate {} on test {} v{} stored as {}",
        external_attempt_id,
        channel,
        candidate_id,
        test.id,
        version,
        attempt_id
    );
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "attempt_id": attempt_id, "status": "checking", "created": created })),
    ))
}
