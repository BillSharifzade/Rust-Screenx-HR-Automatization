//! Every `/api/onef/*` method answers only to 1F's key.
//!
//! 1F sends the same `X-OneF-Key` it gave us for its own `siteVacancy` action
//! (`ONEF_API_KEY`). `ONEF_INBOUND_KEY`, when set, is accepted instead, so the
//! two directions can be split later without a code change. With no key
//! configured every call is refused: the API is never left open by accident.

use axum::{
    extract::Request,
    http::StatusCode,
    middleware::Next,
    response::{IntoResponse, Json, Response},
};
use serde_json::json;

pub const HEADER: &str = "x-onef-key";
const PREFIX: &str = "/api/onef/";

/// The key 1F must send, if one is configured.
pub fn configured_key() -> Option<String> {
    ["ONEF_INBOUND_KEY", "ONEF_API_KEY"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .map(|k| k.trim().to_string())
        .find(|k| !k.is_empty())
}

pub async fn require_onef_key(req: Request, next: Next) -> Response {
    if !req.uri().path().starts_with(PREFIX) {
        return next.run(req).await;
    }
    let Some(expected) = configured_key() else {
        return refuse("The 1F key is not configured on the server");
    };
    let given = req
        .headers()
        .get(HEADER)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("");
    if given.is_empty() {
        return refuse("X-OneF-Key header is required");
    }
    if !constant_time_eq(given.as_bytes(), expected.as_bytes()) {
        return refuse("X-OneF-Key is not valid");
    }
    next.run(req).await
}

fn refuse(message: &str) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": message, "detail": message })),
    )
        .into_response()
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_compare_whole() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
        assert!(!constant_time_eq(b"", b"a"));
    }
}
