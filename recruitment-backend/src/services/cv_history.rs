//! Every CV a candidate uploaded, kept as versions.
//!
//! The most recently uploaded one is the candidate's current CV:
//! `candidates.cv_url` always points at it, so it is the one sent to 1F and
//! the one the AI grades. A job site application without a file leaves the
//! current CV as it is.

use chrono::{DateTime, Utc};
use serde::Serialize;
use sqlx::{FromRow, PgConnection, PgPool};
use uuid::Uuid;

/// Uploaded through the Telegram bot's forms.
pub const FROM_TELEGRAM: &str = "telegram";
/// Attached to an application on job.koinotinav.tj.
pub const FROM_JOB_SITE: &str = "job_site";
/// Attached by HR when entering a candidate in 1F (`POST /api/onef/candidates`).
pub const FROM_ONEF: &str = "onef";

#[derive(Debug, Clone, Serialize, FromRow)]
pub struct CvVersion {
    pub id: i64,
    /// Path under the platform, e.g. `uploads/cv/<uuid>.pdf`.
    pub cv_url: String,
    pub file_name: Option<String>,
    pub source: String,
    pub application_id: Option<i64>,
    pub uploaded_at: DateTime<Utc>,
}

pub struct NewCv<'a> {
    pub cv_url: &'a str,
    /// The name the file had when the candidate uploaded it.
    pub file_name: Option<&'a str>,
    pub source: &'a str,
    pub application_id: Option<i64>,
    /// When the candidate uploaded it. For a job site application, when the
    /// application was made, so one imported late does not count as newer.
    pub uploaded_at: DateTime<Utc>,
}

/// Records a new version and makes the most recently uploaded one current.
/// Returns whether this CV is now the current one; it is not when a newer one
/// was uploaded before it was recorded.
pub async fn add(conn: &mut PgConnection, candidate_id: Uuid, cv: NewCv<'_>) -> sqlx::Result<bool> {
    sqlx::query(
        "INSERT INTO candidate_cvs (candidate_id, cv_url, file_name, source, application_id, uploaded_at) \
         VALUES ($1, $2, $3, $4, $5, $6) \
         ON CONFLICT (candidate_id, cv_url) DO NOTHING",
    )
    .bind(candidate_id)
    .bind(cv.cv_url)
    .bind(cv.file_name.map(str::trim).filter(|n| !n.is_empty()))
    .bind(cv.source)
    .bind(cv.application_id)
    .bind(cv.uploaded_at)
    .execute(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE candidates SET cv_url = newest.cv_url, updated_at = NOW() \
         FROM (SELECT cv_url FROM candidate_cvs WHERE candidate_id = $1 \
               ORDER BY uploaded_at DESC, id DESC LIMIT 1) newest \
         WHERE candidates.id = $1 AND candidates.cv_url IS DISTINCT FROM newest.cv_url",
    )
    .bind(candidate_id)
    .execute(&mut *conn)
    .await?;
    let current: Option<bool> =
        sqlx::query_scalar("SELECT cv_url = $2 FROM candidates WHERE id = $1")
            .bind(candidate_id)
            .bind(cv.cv_url)
            .fetch_optional(&mut *conn)
            .await?
            .flatten();
    Ok(current.unwrap_or(false))
}

/// The candidate's CVs, newest (current) first.
pub async fn list(pool: &PgPool, candidate_id: Uuid) -> sqlx::Result<Vec<CvVersion>> {
    sqlx::query_as(
        "SELECT id, cv_url, file_name, source, application_id, uploaded_at FROM candidate_cvs \
         WHERE candidate_id = $1 ORDER BY uploaded_at DESC, id DESC",
    )
    .bind(candidate_id)
    .fetch_all(pool)
    .await
}
