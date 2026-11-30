//! Candidates on 1F's side: `POST /candidates` (one HR entered in 1F from an
//! e-mail), `GET /candidates/{id}` with the AI profile, and
//! `POST /matching/vacancy`.

use axum::{
    extract::{Multipart, Path, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use chrono::NaiveDate;
use serde_json::{json, Value as JsonValue};
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::services::{ai_profile_service, cv_history, vacancy_match_service};
use crate::AppState;

/// `source` of a candidate HR entered in 1F; 1 is the bot, 2 the job site.
pub const SOURCE_ONEF_MANUAL: i16 = 3;

/// `source` as 1F numbers it: stored for candidates entered in 1F, otherwise
/// told apart by where the record came from.
const SOURCE_SQL: &str = "COALESCE(c.source, CASE WHEN c.profile_data->>'source' = 'job.koinotinav.tj' \
                          AND c.telegram_id IS NULL THEN 2 ELSE 1 END)::int";

/// `POST /api/onef/candidates` (multipart): a candidate HR entered in 1F. One
/// already known by 1F's number, e-mail or phone is returned instead of a new
/// one; a file sent with it becomes their current CV. The AI reads the CV
/// into `ai_profile` without anyone asking.
pub async fn create_candidate(State(state): State<AppState>, mut multipart: Multipart) -> Result<impl IntoResponse> {
    let mut fields: std::collections::HashMap<String, String> = Default::default();
    let mut file: Option<(String, bytes::Bytes)> = None;
    while let Some(field) = multipart.next_field().await? {
        let name = field.name().unwrap_or_default().to_string();
        if name == "file" || name == "cv" {
            let filename = field.file_name().unwrap_or("resume.pdf").to_string();
            let data = field.bytes().await?;
            if !data.is_empty() {
                file = Some((filename, data));
            }
        } else {
            fields.insert(name, field.text().await.unwrap_or_default().trim().to_string());
        }
    }
    let get = |k: &str| fields.get(k).map(String::as_str).filter(|v| !v.is_empty());
    let external_id = get("external_id").ok_or_else(|| Error::BadRequest("external_id обязателен".into()))?.to_string();
    let full_name = get("full_name")
        .or_else(|| get("name"))
        .ok_or_else(|| Error::BadRequest("full_name обязателен".into()))?
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let email = get("email").ok_or_else(|| Error::BadRequest("email обязателен".into()))?.to_lowercase();
    if !email.contains('@') {
        return Err(Error::BadRequest("email указан неверно".into()));
    }
    let phone = get("phone").ok_or_else(|| Error::BadRequest("phone обязателен".into()))?.to_string();
    let birth_date = match get("birth_date") {
        Some(d) => Some(
            NaiveDate::parse_from_str(d.get(..10).unwrap_or(d), "%Y-%m-%d")
                .map_err(|_| Error::BadRequest("birth_date — дата YYYY-MM-DD".into()))?,
        ),
        None => None,
    };
    let source: i16 = match get("source") {
        Some(s) => s.parse().map_err(|_| Error::BadRequest("source — число".into()))?,
        None => SOURCE_ONEF_MANUAL,
    };
    let digits: String = phone.chars().filter(char::is_ascii_digit).collect();

    // Saved before the transaction, so a bad file is refused before anything changes.
    let saved_cv = match &file {
        Some((filename, data)) => Some((
            crate::routes::candidate_routes::save_cv_file(filename, data).await?,
            filename.clone(),
        )),
        None => None,
    };

    let mut tx = state.pool.begin().await?;
    let by_number: Option<Uuid> = sqlx::query_scalar("SELECT id FROM candidates WHERE onef_external_id = $1")
        .bind(&external_id)
        .fetch_optional(&mut *tx)
        .await?;
    let existing = match by_number {
        Some(id) => Some(id),
        None => {
            sqlx::query_scalar(
                "SELECT id FROM candidates WHERE lower(email) = $1 \
                 OR (length($2) >= 7 AND regexp_replace(COALESCE(phone, ''), '\\D', '', 'g') = $2) \
                 ORDER BY (lower(email) = $1) DESC, created_at ASC LIMIT 1",
            )
            .bind(&email)
            .bind(&digits)
            .fetch_optional(&mut *tx)
            .await?
        }
    };

    let (candidate_id, created) = match existing {
        Some(id) => {
            sqlx::query(
                "UPDATE candidates SET onef_external_id = COALESCE(onef_external_id, $2), \
                 phone = COALESCE(phone, $3), dob = COALESCE(dob, $4), updated_at = NOW() WHERE id = $1",
            )
            .bind(id)
            .bind(&external_id)
            .bind(&phone)
            .bind(birth_date)
            .execute(&mut *tx)
            .await?;
            (id, false)
        }
        None => {
            let id: Uuid = sqlx::query_scalar(
                "INSERT INTO candidates (name, email, phone, dob, profile_data, status, onef_external_id, source) \
                 VALUES ($1, $2, $3, $4, $5, 'new', $6, $7) RETURNING id",
            )
            .bind(&full_name)
            .bind(&email)
            .bind(&phone)
            .bind(birth_date)
            .bind(json!({ "source": "1f", "onef_external_id": external_id }))
            .bind(&external_id)
            .bind(source)
            .fetch_one(&mut *tx)
            .await?;
            (id, true)
        }
    };

    if let Some((cv_url, filename)) = &saved_cv {
        cv_history::add(
            &mut *tx,
            candidate_id,
            cv_history::NewCv {
                cv_url,
                file_name: Some(filename),
                source: cv_history::FROM_ONEF,
                application_id: None,
                uploaded_at: chrono::Utc::now(),
            },
        )
        .await?;
    }
    tx.commit().await?;

    let cv_url: Option<String> = sqlx::query_scalar("SELECT cv_url FROM candidates WHERE id = $1")
        .bind(candidate_id)
        .fetch_one(&state.pool)
        .await?;
    let analysis = match ai_profile_service::status_of(&state, candidate_id, cv_url.as_deref()).await?.as_str() {
        "processing" => "queued".to_string(),
        other => other.to_string(),
    };
    tracing::info!(
        "1F candidate {} {} as {} (CV {})",
        external_id,
        if created { "created" } else { "matched" },
        candidate_id,
        if saved_cv.is_some() { "updated" } else { "unchanged" }
    );
    Ok((
        if created { StatusCode::CREATED } else { StatusCode::OK },
        Json(json!({ "candidate_id": candidate_id, "created": created, "analysis": analysis })),
    ))
}

/// `GET /api/onef/candidates/{id}`: the candidate, with `ai_profile`.
pub async fn get_candidate(State(state): State<AppState>, Path(id): Path<Uuid>) -> Result<impl IntoResponse> {
    let row: Option<(Uuid, Option<i64>, String, String, Option<String>, Option<String>, Option<NaiveDate>,
                     String, Option<i32>, Option<String>, Option<chrono::DateTime<chrono::Utc>>,
                     Option<String>, i32, Option<JsonValue>)> = sqlx::query_as(&format!(
        "SELECT c.id, c.telegram_id, c.name, c.email, c.phone, c.cv_url, c.dob, c.status, c.ai_rating, \
                c.ai_comment, c.created_at, c.onef_external_id, {}, c.profile_data \
         FROM candidates c WHERE c.id = $1",
        SOURCE_SQL
    ))
    .bind(id)
    .fetch_optional(&state.pool)
    .await?;
    let Some((id, telegram_id, name, email, phone, cv_url, dob, status, ai_rating, ai_comment, created_at,
              external_id, source, profile_data)) = row
    else {
        return Err(Error::NotFound("Candidate not found".into()));
    };
    let ai_profile = ai_profile_service::for_candidate(&state, id, cv_url.as_deref()).await?;
    let base = crate::config::get_config().webapp_url.trim_end_matches('/').to_string();
    let city = profile_data.as_ref().and_then(|p| p.get("city")).cloned().unwrap_or(JsonValue::Null);
    Ok(Json(json!({
        "id": id,
        "external_id": external_id,
        "source": source,
        "telegram_id": telegram_id,
        "name": name,
        "email": email,
        "phone": phone,
        "dob": dob,
        "city": city,
        "cv_url": cv_url,
        "cv_full_url": cv_url.as_ref().map(|u| format!("{}/{}", base, u.trim_start_matches('/'))),
        "status": status,
        "ai_rating": ai_rating,
        "ai_comment": ai_comment,
        "created_at": created_at,
        "ai_profile": ai_profile,
    })))
}

/// `POST /api/onef/matching/vacancy`: the best candidates of the whole base
/// (`scope: all`) or of those who applied (`applicants`) for a 1F vacancy.
pub async fn match_vacancy(State(state): State<AppState>, Json(body): Json<JsonValue>) -> Result<impl IntoResponse> {
    let body = match body {
        JsonValue::Object(mut map) if map.contains_key("requestBody") => {
            map.remove("requestBody").unwrap_or(JsonValue::Null)
        }
        other => other,
    };
    let vacancy_id_1f = crate::routes::onef_tests::id_string(body.get("vacancy_id_1f"))
        .ok_or_else(|| Error::BadRequest("vacancy_id_1f обязателен".into()))?;
    let top_n = body.get("top_n").and_then(JsonValue::as_u64).unwrap_or(5).clamp(1, 50) as usize;
    let scope = match body.get("scope").and_then(JsonValue::as_str).map(str::trim).unwrap_or("all") {
        "all" | "" => "all",
        "applicants" => "applicants",
        other => return Err(Error::BadRequest(format!("scope «{}»: допустимы all и applicants", other))),
    };
    let force = body.get("force").and_then(JsonValue::as_bool).unwrap_or(false);
    let result = vacancy_match_service::match_vacancy(
        &state,
        vacancy_match_service::MatchRequest { vacancy_id_1f, top_n, scope: scope.to_string(), force },
    )
    .await?;
    Ok(Json(result))
}
