//! OAuth 2.0 Device Authorization Grant (RFC 8628) for control surfaces. The surface asks for a code, shows it,
//! and polls the token endpoint; a signed-in person claims the code with `POST /v1/api-keys/claim`, which mints
//! the key the surface then receives (once). Errors on these two endpoints use the RFC's `{error, error_description}`.

use axum::{
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Form, Json,
};
use chrono::{Duration, SecondsFormat, Utc};
use rand::Rng;
use serde::Deserialize;
use serde_json::json;

use crate::{
    error::{ApiError, ApiResult},
    state::AppState,
    util::{new_id, now, random_token, sha256_hex},
};

/// No vowels or lookalikes, as the RFC recommends for codes people type (20 letters, 8 of them: ~34 bits,
/// and wrong guesses are limited per person).
const ALPHABET: &[u8] = b"BCDFGHJKLMNPQRSTVWXZ";
const LIFETIME_SECS: i64 = 600;
const INTERVAL_SECS: i64 = 5;
/// A flood of unauthenticated requests must not fill the table.
const MAX_PENDING: i64 = 200;
const GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:device_code";

/// `POST /v1/auth/device_authorization` (no auth). RFC 8628 §3.1 sends form fields `client_id` and `scope`;
/// control surfaces have no client registry, so the body is ignored.
pub async fn authorize(State(s): State<AppState>, headers: HeaderMap) -> ApiResult<Response> {
    let cutoff = (Utc::now() - Duration::hours(1)).to_rfc3339_opts(SecondsFormat::Millis, true);
    sqlx::query("DELETE FROM device_authorizations WHERE expires_at < ?").bind(cutoff).execute(&s.db).await?;
    let (pending,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM device_authorizations WHERE expires_at > ? AND api_key_id IS NULL")
        .bind(now())
        .fetch_one(&s.db)
        .await?;
    if pending >= MAX_PENDING {
        return Err(ApiError::new(StatusCode::TOO_MANY_REQUESTS, "too_many_requests", "too many sign-in codes are waiting, try again shortly"));
    }
    let user_code = loop {
        let code: String = {
            let mut rng = rand::thread_rng();
            (0..8).map(|_| ALPHABET[rng.gen_range(0..ALPHABET.len())] as char).collect()
        };
        let (taken,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM device_authorizations WHERE user_code = ? AND expires_at > ?")
            .bind(&code)
            .bind(now())
            .fetch_one(&s.db)
            .await?;
        if taken == 0 {
            break code;
        }
    };
    let device_code = random_token(32);
    let expires_at = (Utc::now() + Duration::seconds(LIFETIME_SECS)).to_rfc3339_opts(SecondsFormat::Millis, true);
    sqlx::query("INSERT INTO device_authorizations (id, device_code_hash, user_code, expires_at, interval_secs, created_at) VALUES (?, ?, ?, ?, ?, ?)")
        .bind(new_id())
        .bind(sha256_hex(device_code.as_bytes()))
        .bind(&user_code)
        .bind(&expires_at)
        .bind(INTERVAL_SECS)
        .bind(now())
        .execute(&s.db)
        .await?;
    let display = format!("{}-{}", &user_code[..4], &user_code[4..]);
    let body = json!({
        "device_code": device_code,
        "user_code": display,
        "verification_uri": verification_uri(&s, &headers),
        "expires_in": LIFETIME_SECS,
        "interval": INTERVAL_SECS,
    });
    Ok(no_store((StatusCode::OK, Json(body)).into_response()))
}

/// Where a person enters the code: the public URL if configured, else the host the request came to.
fn verification_uri(s: &AppState, headers: &HeaderMap) -> String {
    if let Some(u) = &s.cfg.public_url {
        return u.clone();
    }
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("localhost");
    let scheme = headers.get("x-forwarded-proto").and_then(|h| h.to_str().ok()).unwrap_or("http");
    format!("{scheme}://{host}")
}

#[derive(Deserialize)]
pub struct TokenForm {
    grant_type: String,
    device_code: Option<String>,
}

/// An RFC 6749 §5.2 error.
fn oauth_error(error: &'static str, description: &'static str) -> Response {
    no_store((StatusCode::BAD_REQUEST, Json(json!({ "error": error, "error_description": description }))).into_response())
}

fn no_store(mut r: Response) -> Response {
    r.headers_mut().insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    r.headers_mut().insert(header::PRAGMA, "no-cache".parse().unwrap());
    r
}

#[derive(sqlx::FromRow)]
struct Row {
    id: String,
    expires_at: String,
    interval_secs: i64,
    last_polled_at: Option<String>,
    api_key_id: Option<String>,
    api_key_token: Option<String>,
}

/// `POST /v1/auth/token` with `grant_type=urn:ietf:params:oauth:grant-type:device_code` (form-encoded, no auth).
pub async fn token(State(s): State<AppState>, Form(form): Form<TokenForm>) -> ApiResult<Response> {
    if form.grant_type != GRANT_TYPE {
        return Ok(oauth_error("unsupported_grant_type", "only the device_code grant is supported"));
    }
    let Some(code) = form.device_code.filter(|c| !c.is_empty()) else {
        return Ok(oauth_error("invalid_request", "device_code is required"));
    };
    let row: Option<Row> = sqlx::query_as(
        "SELECT id, expires_at, interval_secs, last_polled_at, api_key_id, api_key_token FROM device_authorizations WHERE device_code_hash = ?",
    )
    .bind(sha256_hex(code.as_bytes()))
    .fetch_optional(&s.db)
    .await?;
    let Some(row) = row else { return Ok(oauth_error("invalid_grant", "unknown device_code")) };

    if row.api_key_id.is_some() {
        // Deliver once: clear the token as we hand it over. A second poll is an invalid grant.
        let taken = sqlx::query("UPDATE device_authorizations SET api_key_token = NULL WHERE id = ? AND api_key_token IS NOT NULL")
            .bind(&row.id)
            .execute(&s.db)
            .await?
            .rows_affected();
        return Ok(match (taken, row.api_key_token) {
            (1.., Some(token)) => no_store((StatusCode::OK, Json(json!({ "access_token": token, "token_type": "Bearer", "key_id": row.api_key_id }))).into_response()),
            _ => oauth_error("invalid_grant", "the key was already collected"),
        });
    }
    if row.expires_at.as_str() <= now().as_str() {
        return Ok(oauth_error("expired_token", "the code expired, request a new one"));
    }
    // Polling faster than `interval` is told to slow down, and the interval grows by 5 s each time (RFC 8628 §3.5).
    let too_fast = row
        .last_polled_at
        .as_deref()
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .is_some_and(|t| (Utc::now() - t.with_timezone(&Utc)).num_milliseconds() < row.interval_secs * 1000 - 500);
    if too_fast {
        sqlx::query("UPDATE device_authorizations SET interval_secs = interval_secs + 5, last_polled_at = ? WHERE id = ?").bind(now()).bind(&row.id).execute(&s.db).await?;
        return Ok(oauth_error("slow_down", "poll less often"));
    }
    sqlx::query("UPDATE device_authorizations SET last_polled_at = ? WHERE id = ?").bind(now()).bind(&row.id).execute(&s.db).await?;
    Ok(oauth_error("authorization_pending", "waiting for a person to claim the code"))
}
