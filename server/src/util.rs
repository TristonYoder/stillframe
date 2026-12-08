use base64::Engine;
use chrono::{SecondsFormat, Utc};
use sha2::{Digest, Sha256};

use crate::error::{ApiError, ApiResult};

pub fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

pub fn random_token(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::fill(&mut buf[..]);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(buf)
}

pub fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub fn is_sha256(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn check_guest_remote_duration(v: i64) -> ApiResult<()> {
    if !(GUEST_REMOTE_MIN_MINUTES..=GUEST_REMOTE_MAX_MINUTES).contains(&v) {
        return Err(ApiError::unprocessable(
            "invalid_duration",
            "guest_remote_duration_minutes must be between 5 and 43200",
        ));
    }
    Ok(())
}

pub fn check_sha(sha: &str) -> ApiResult<()> {
    if is_sha256(sha) {
        Ok(())
    } else {
        Err(
            ApiError::bad_request("sha256 must be 64 lowercase hex characters")
                .because("sha256_invalid"),
        )
    }
}

pub fn clean_name(name: &str) -> ApiResult<String> {
    let n = name.trim();
    if n.is_empty() {
        return Err(ApiError::bad_request("name must not be empty").because("name_empty"));
    }
    Ok(n.to_string())
}

/// Guest remote links per screen; duration in minutes.
pub const GUEST_REMOTE_MIN_MINUTES: i64 = 5;
pub const GUEST_REMOTE_MAX_MINUTES: i64 = 60 * 24 * 30;

/// Presigned PUT response: method, URL, headers, expiry, `already_present`.
pub fn presigned_put(
    url: String,
    headers: Vec<(String, String)>,
    already_present: bool,
) -> serde_json::Value {
    let headers: serde_json::Map<String, serde_json::Value> = headers
        .into_iter()
        .map(|(k, v)| (k, serde_json::json!(v)))
        .collect();
    let expires = chrono::Utc::now() + chrono::Duration::hours(1);
    serde_json::json!({
        "already_present": already_present, "method": "PUT", "url": url, "headers": headers,
        "expires_at": expires.to_rfc3339_opts(SecondsFormat::Secs, true),
    })
}
