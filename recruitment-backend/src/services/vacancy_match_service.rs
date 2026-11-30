//! The best candidates in the whole base for one 1F vacancy
//! (`POST /api/onef/matching/vacancy`).
//!
//! The vacancy is found by its 1F number: in 1F's own catalogue first (it
//! carries the structured requirements), else on the job site, where the
//! vacancy carries that number as `external_id`. Candidates are compared on
//! their AI profiles (`ai_profile_service`); one without a ready profile
//! cannot be judged and is only counted. Accepted and rejected candidates are
//! never offered. Every score is kept, so a different `top_n` reuses the same
//! ranking until the vacancy or the pool changes.

use chrono::{DateTime, Utc};
use serde_json::{json, Value as JsonValue};
use sha2::{Digest, Sha256};
use sqlx::FromRow;
use uuid::Uuid;

use crate::error::{Error, Result};
use crate::AppState;

/// Candidate statuses never offered for a vacancy.
pub const EXCLUDED_STATUSES: [&str; 3] = ["accepted", "rejected", "blacklisted"];
const BATCH: usize = 20;
const PARALLEL: usize = 4;
/// The newest profiles considered when the base grows large.
const POOL_LIMIT: i64 = 400;
const CACHE_HOURS: i64 = 24;

struct Vacancy {
    title: String,
    text: String,
    site_id: Option<i64>,
}

#[derive(FromRow, Clone)]
struct PoolRow {
    id: Uuid,
    name: String,
    onef_external_id: Option<String>,
    profile: JsonValue,
    updated_at: DateTime<Utc>,
}

pub struct MatchRequest {
    pub vacancy_id_1f: String,
    pub top_n: usize,
    /// `all` or `applicants`.
    pub scope: String,
    pub force: bool,
}

pub async fn match_vacancy(state: &AppState, req: MatchRequest) -> Result<JsonValue> {
    let vacancy = find_vacancy(state, &req.vacancy_id_1f).await?;
    let applicants_of = if req.scope == "applicants" {
        Some(vacancy.site_id.unwrap_or(-1))
    } else {
        None
    };
    let excluded: Vec<String> = EXCLUDED_STATUSES.iter().map(|s| s.to_string()).collect();

    let pool: Vec<PoolRow> = sqlx::query_as(
        "SELECT c.id, c.name, c.onef_external_id, p.profile, p.updated_at FROM candidates c \
         JOIN candidate_ai_profiles p ON p.candidate_id = c.id AND p.cv_url = c.cv_url AND p.status = 'ready' \
         WHERE COALESCE(c.status, 'new') <> ALL($1) \
           AND ($2::bigint IS NULL \
                OR EXISTS (SELECT 1 FROM responses r WHERE r.candidate_id = c.id AND r.vacancy_id = $2) \
                OR EXISTS (SELECT 1 FROM candidate_applications a WHERE a.candidate_id = c.id AND a.vacancy_id = $2)) \
         ORDER BY p.updated_at DESC LIMIT $3",
    )
    .bind(&excluded)
    .bind(applicants_of)
    .bind(POOL_LIMIT)
    .fetch_all(&state.pool)
    .await?;
    let without_profile: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM candidates c \
         LEFT JOIN candidate_ai_profiles p ON p.candidate_id = c.id AND p.cv_url = c.cv_url AND p.status = 'ready' \
         WHERE p.candidate_id IS NULL AND COALESCE(c.status, 'new') <> ALL($1) \
           AND ($2::bigint IS NULL \
                OR EXISTS (SELECT 1 FROM responses r WHERE r.candidate_id = c.id AND r.vacancy_id = $2) \
                OR EXISTS (SELECT 1 FROM candidate_applications a WHERE a.candidate_id = c.id AND a.vacancy_id = $2))",
    )
    .bind(&excluded)
    .bind(applicants_of)
    .fetch_one(&state.pool)
    .await?;

    let fingerprint = {
        let mut h = Sha256::new();
        h.update(vacancy.text.as_bytes());
        let mut ids: Vec<String> = pool.iter().map(|c| format!("{}:{}", c.id, c.updated_at.timestamp())).collect();
        ids.sort();
        h.update(ids.join(",").as_bytes());
        hex::encode(h.finalize())
    };

    let cached: Option<(JsonValue, DateTime<Utc>)> = if req.force {
        None
    } else {
        sqlx::query_as(
            "SELECT result, generated_at FROM vacancy_candidate_matches \
             WHERE vacancy_id_1f = $1 AND scope = $2 AND fingerprint = $3 \
               AND generated_at > NOW() - make_interval(hours => $4)",
        )
        .bind(&req.vacancy_id_1f)
        .bind(&req.scope)
        .bind(&fingerprint)
        .bind(CACHE_HOURS as i32)
        .fetch_optional(&state.pool)
        .await?
    };

    let (ranked, generated_at, from_cache) = match cached {
        Some((result, at)) => (result.as_array().cloned().unwrap_or_default(), at, true),
        None => {
            let ranked = score_pool(state, &vacancy, &pool).await?;
            let now = Utc::now();
            sqlx::query(
                "INSERT INTO vacancy_candidate_matches (vacancy_id_1f, scope, fingerprint, result, generated_at) \
                 VALUES ($1, $2, $3, $4, $5) ON CONFLICT (vacancy_id_1f, scope) DO UPDATE SET \
                 fingerprint = EXCLUDED.fingerprint, result = EXCLUDED.result, generated_at = EXCLUDED.generated_at",
            )
            .bind(&req.vacancy_id_1f)
            .bind(&req.scope)
            .bind(&fingerprint)
            .bind(json!(ranked))
            .bind(now)
            .execute(&state.pool)
            .await?;
            (ranked, now, false)
        }
    };

    Ok(json!({
        "vacancy_id_1f": req.vacancy_id_1f,
        "vacancy_title": vacancy.title,
        "scope": req.scope,
        "generated_at": generated_at,
        "cached": from_cache,
        "pool_size": pool.len(),
        "without_profile": without_profile,
        "excluded_statuses": EXCLUDED_STATUSES,
        "candidates": ranked.into_iter().take(req.top_n).collect::<Vec<_>>(),
    }))
}

async fn find_vacancy(state: &AppState, vacancy_id_1f: &str) -> Result<Vacancy> {
    if let Ok(n) = vacancy_id_1f.parse::<i64>() {
        if let Some(v) = state.onef_vacancy_service.get(n).await? {
            let site_id = v.external_vacancy_id.as_deref().and_then(|s| s.trim().parse().ok());
            return Ok(Vacancy {
                title: v.name.clone(),
                text: crate::services::ai_service::render_vacancies(std::slice::from_ref(&v)),
                site_id,
            });
        }
    }
    let board = &state.koinotinav_service;
    if let Some(found) = board.find_vacancy_by_external_id(vacancy_id_1f).await? {
        if let Some(v) = board.fetch_site_vacancy(found.id).await? {
            let description: String = strip_tags(v.description_html.as_deref().unwrap_or("")).chars().take(5000).collect();
            let title = strip_tags(v.title.as_deref().unwrap_or(&found.title));
            let text = format!(
                "name: {}\ncompany: {}\nspecialty: {}\ncity: {}\ndescription: {}",
                title,
                v.company.as_ref().and_then(|c| c.name.clone()).unwrap_or_else(|| "-".into()),
                v.category.as_ref().and_then(|c| c.name.clone()).unwrap_or_else(|| "-".into()),
                v.city.clone().unwrap_or_else(|| "-".into()),
                description
            );
            return Ok(Vacancy { title, text, site_id: Some(v.id) });
        }
    }
    Err(Error::NotFound(format!(
        "Вакансии 1Ф {} нет ни в каталоге 1Ф, ни на сайте (external_id)",
        vacancy_id_1f
    )))
}

/// Every candidate in the pool with the AI's score, best first.
async fn score_pool(state: &AppState, vacancy: &Vacancy, pool: &[PoolRow]) -> Result<Vec<JsonValue>> {
    let mut scores: std::collections::HashMap<Uuid, (i64, String)> = std::collections::HashMap::new();
    let batches: Vec<Vec<PoolRow>> = pool.chunks(BATCH).map(|c| c.to_vec()).collect();
    for group in batches.chunks(PARALLEL) {
        let mut set = tokio::task::JoinSet::new();
        for batch in group.iter().cloned() {
            let ai = state.ai_service.clone();
            let text = vacancy.text.clone();
            set.spawn(async move {
                let profiles: Vec<JsonValue> = batch.iter().map(compact).collect();
                ai.rank_candidates_for_vacancy(&text, &json!(profiles)).await
            });
        }
        while let Some(joined) = set.join_next().await {
            let result = joined.map_err(|e| Error::Internal(format!("ranking task: {}", e)))??;
            for s in result.get("scores").and_then(JsonValue::as_array).into_iter().flatten() {
                let Some(id) = s.get("candidate_id").and_then(JsonValue::as_str).and_then(|i| Uuid::parse_str(i).ok())
                else {
                    continue;
                };
                let score = s.get("score").and_then(JsonValue::as_f64).unwrap_or(0.0).round().clamp(0.0, 100.0) as i64;
                let reasons = s.get("reasons").and_then(JsonValue::as_str).unwrap_or("").trim().to_string();
                scores.insert(id, (score, reasons));
            }
        }
    }
    let mut ranked: Vec<JsonValue> = pool
        .iter()
        .filter_map(|c| {
            scores.get(&c.id).map(|(score, reasons)| {
                json!({
                    "candidate_id": c.id,
                    "external_id": c.onef_external_id,
                    "full_name": c.name,
                    "score": score,
                    "reasons": reasons,
                })
            })
        })
        .collect();
    ranked.sort_by(|a, b| b["score"].as_i64().cmp(&a["score"].as_i64()));
    Ok(ranked)
}

/// What the AI needs of a profile to compare candidates, kept short.
fn compact(c: &PoolRow) -> JsonValue {
    let p = &c.profile;
    let cut = |v: &JsonValue, n: usize| -> JsonValue {
        v.as_str().map(|s| json!(s.chars().take(n).collect::<String>())).unwrap_or(JsonValue::Null)
    };
    let experience: Vec<JsonValue> = p["experience"]
        .as_array()
        .into_iter()
        .flatten()
        .take(6)
        .map(|e| json!({
            "position": e["position"], "company": e["company"], "months": e["months"],
            "duties": cut(&e["duties"], 160),
        }))
        .collect();
    json!({
        "candidate_id": c.id,
        "main_field": p["main_field"],
        "total_experience_months": p["total_experience_months"],
        "experience": experience,
        "education": p["education"],
        "certificates": p["certificates"].as_array().into_iter().flatten().take(8)
            .map(|x| x["name"].clone()).collect::<Vec<_>>(),
        "languages": p["languages"],
        "skills": p["skills"].as_array().into_iter().flatten().take(15).cloned().collect::<Vec<_>>(),
        "summary": cut(&p["summary"], 500),
    })
}

fn strip_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut inside = false;
    for ch in input.chars() {
        match ch {
            '<' => inside = true,
            '>' => {
                inside = false;
                out.push(' ');
            }
            _ if !inside => out.push(ch),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}
