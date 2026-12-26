use base64::Engine;
use chrono::{DateTime, SecondsFormat, Utc};
use sha2::{Digest, Sha256};

use crate::error::{ApiError, ApiResult};

pub fn now() -> String {
    stamp(Utc::now())
}

/// The form every stored time takes, so times compare as text.
pub fn stamp(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn parse_stamp(t: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(t).ok().map(|t| t.to_utc())
}

/// A `SELECT COUNT(*)` for a report; 0 if it can't be read.
pub async fn count(db: &sqlx::SqlitePool, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql).fetch_one(db).await.unwrap_or(0)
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
            "Guest remote time must be 5 minutes to 30 days. Change it and save.",
        ));
    }
    Ok(())
}

pub fn check_sha(sha: &str) -> ApiResult<()> {
    if is_sha256(sha) {
        Ok(())
    } else {
        Err(
            ApiError::bad_request("The file checksum isn't valid. Update the app and try again.")
                .because("sha256_invalid"),
        )
    }
}

pub fn clean_name(name: &str) -> ApiResult<String> {
    let n = name.trim();
    if n.is_empty() {
        return Err(ApiError::bad_request("Enter a name.").because("name_empty"));
    }
    Ok(n.to_string())
}

/// Guest remote links per screen; duration in minutes.
pub const GUEST_REMOTE_MIN_MINUTES: i64 = 5;
pub const GUEST_REMOTE_MAX_MINUTES: i64 = 60 * 24 * 30;

/// Builds the JSON response for a presigned PUT upload.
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
