//! OAuth 2.0 Device Authorization Grant (RFC 8628). A person claims a key for the surface.

use axum::{
    extract::State,
    http::{header, request::Parts, StatusCode},
    response::{IntoResponse, Response},
    Form, Json,
};
use chrono::{Duration, SecondsFormat, Utc};
use serde::Deserialize;
use serde_json::json;

use crate::{
    audit,
    auth::{generate_key, SpaceRole},
    error::{ApiError, ApiResult},
    state::AppState,
    util::{new_id, now, random_token, sha256_hex},
};

/// No vowels or look-alikes, as the RFC recommends. Eight letters give about 34 bits.
const ALPHABET: &[u8] = b"BCDFGHJKLMNPQRSTVWXZ";
const LIFETIME_SECS: i64 = 600;
const INTERVAL_SECS: i64 = 5;
/// A flood of unauthenticated requests must not fill the table.
const MAX_PENDING: i64 = 5_000;
/// Codes any address may have waiting, before counting the devices already paired there.
const BASE_ALLOWANCE: i64 = 100;
/// Starts a source regains each second once it has spent its allowance.
const STARTS_PER_SEC: f64 = 10.0;
/// Retry hint when too many codes are waiting; one frees up when claimed or expired.
const WAITING_RETRY_SECS: u64 = 5;
const GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:device_code";

/// Printable, trimmed and short: text a requester supplies for the approver to read.
fn display_text(raw: &str, max: usize) -> Option<String> {
    // Remove invisible or reordering characters and collapse whitespace. Homoglyphs aren't detected.
    let invisible = |c: char| {
        c.is_control()
            || matches!(c,
                '\u{00AD}' | '\u{034F}' | '\u{061C}' | '\u{115F}' | '\u{1160}' | '\u{17B4}' | '\u{17B5}' | '\u{180B}'..='\u{180F}'
                | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{2800}' | '\u{3164}'
                | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}' | '\u{FFA0}' | '\u{FFF9}'..='\u{FFFB}' | '\u{1BCA0}'..='\u{1BCA3}'
                | '\u{1D173}'..='\u{1D17A}' | '\u{E0000}'..='\u{E0FFF}')
    };
    let mut out = String::new();
    let mut last_space = true;
    for c in raw.chars().filter(|c| !invisible(*c) || c.is_whitespace()) {
        if c.is_whitespace() {
            if !last_space {
                out.push(' ');
            }
            last_space = true;
        } else {
            out.push(c);
            last_space = false;
        }
        if out.chars().count() >= max {
            break;
        }
    }
    let t = out.trim().to_string();
    (!t.is_empty()).then_some(t)
}

/// `POST /v1/auth/device_authorization`, no auth. `client_id` is unverified. `scope` is ignored.
pub async fn authorize(
    State(s): State<AppState>,
    parts: Parts,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    let headers = &parts.headers;
    let ip = requester_ip(&s, &parts);
    let allowance = admit_start(&s, ip.as_deref()).await?;
    // Count-then-insert under one lock, so a burst cannot all pass the caps.
    let _gate = s.code_gate.lock().await;
    let form: std::collections::HashMap<String, String> =
        serde_urlencoded::from_bytes(&body[..body.len().min(4096)]).unwrap_or_default();
    let client_name = form.get("client_id").and_then(|c| display_text(c, 64));
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|h| h.to_str().ok())
        .and_then(|u| display_text(u, 200));
    let cutoff = (Utc::now() - Duration::hours(1)).to_rfc3339_opts(SecondsFormat::Millis, true);
    sqlx::query("DELETE FROM device_authorizations WHERE expires_at < ?")
        .bind(cutoff)
        .execute(&s.db)
        .await?;
    let pending: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM device_authorizations WHERE expires_at > ? AND api_key_id IS NULL",
    )
    .bind(now())
    .fetch_one(&s.db)
    .await?;
    if pending >= MAX_PENDING {
        return Err(too_many_waiting(
            "Too many sign-in codes are waiting. Try again in a few seconds.",
        ));
    }
    if let Some(ip) = &ip {
        let others: Vec<String> = sqlx::query_scalar("SELECT requester_ip FROM device_authorizations WHERE requester_ip IS NOT NULL AND expires_at > ? AND api_key_id IS NULL")
            .bind(now())
            .fetch_all(&s.db)
            .await?;
        let mine = others.iter().filter(|o| same_source(o, ip)).count() as i64;
        if mine >= allowance {
            return Err(too_many_waiting(
                "This address has too many sign-in codes waiting. Finish one, or try again in a few seconds.",
            ));
        }
    }
    let user_code = loop {
        let code: String = {
            (0..8)
                .map(|_| ALPHABET[rand::random_range(0..ALPHABET.len())] as char)
                .collect()
        };
        let taken: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM device_authorizations WHERE user_code = ? AND expires_at > ?",
        )
        .bind(&code)
        .bind(now())
        .fetch_one(&s.db)
        .await?;
        if taken == 0 {
            break code;
        }
    };
    let device_code = random_token(32);
    let expires_at = (Utc::now() + Duration::seconds(LIFETIME_SECS))
        .to_rfc3339_opts(SecondsFormat::Millis, true);
    sqlx::query(
        "INSERT INTO device_authorizations (id, device_code_hash, user_code, client_name, user_agent, requester_ip, expires_at, interval_secs, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(new_id())
    .bind(sha256_hex(device_code.as_bytes()))
    .bind(&user_code)
    .bind(&client_name)
    .bind(&user_agent)
    .bind(&ip)
    .bind(&expires_at)
    .bind(INTERVAL_SECS)
    .bind(now())
    .execute(&s.db)
    .await?;
    let display = format!("{}-{}", &user_code[..4], &user_code[4..]);
    let body = json!({
        "device_code": device_code,
        "user_code": display,
        "verification_uri": verification_uri(&s, headers),
        "expires_in": LIFETIME_SECS,
        "interval": INTERVAL_SECS,
    });
    Ok(super::no_store(
        (StatusCode::OK, Json(body)).into_response(),
    ))
}

/// Peer address, or last `X-Forwarded-For` hop when trusted. Returns `None` on unix sockets.
pub fn requester_ip(s: &AppState, parts: &Parts) -> Option<String> {
    if s.cfg.trust_forwarded_for {
        // The last element of the last line is closest. Earlier entries may come from the client.
        if let Some(last) = parts
            .headers
            .get_all("x-forwarded-for")
            .iter()
            .next_back()
            .and_then(|h| h.to_str().ok())
            .and_then(|v| v.rsplit(',').next())
        {
            if let Ok(ip) = last.trim().parse::<std::net::IpAddr>() {
                return Some(ip.to_canonical().to_string());
            }
            // If `X-Forwarded-For` doesn't end in a plain IP, use peer and warn once.
            static WARNED: std::sync::atomic::AtomicBool =
                std::sync::atomic::AtomicBool::new(false);
            if !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                tracing::warn!("trust_forwarded_for is on but X-Forwarded-For does not end in a plain IP address; using the connection's address");
            }
        }
    }
    parts
        .extensions
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()
        .map(|c| c.0.ip().to_canonical().to_string())
}

fn too_many(message: &str, retry_after_secs: u64) -> ApiError {
    ApiError::new(StatusCode::TOO_MANY_REQUESTS, "too_many_requests", message)
        .with("retry_after_secs", retry_after_secs)
}

/// The 429 for a start refused because codes are still waiting.
pub(super) fn too_many_waiting(message: &str) -> ApiError {
    too_many(message, WAITING_RETRY_SECS)
}

/// Codes one source may have waiting: 100, plus one for each device already paired there.
async fn source_allowance(db: &sqlx::SqlitePool, ip: &str) -> sqlx::Result<i64> {
    let seen: Vec<String> =
        sqlx::query_scalar("SELECT last_ip FROM nodes WHERE last_ip IS NOT NULL")
            .fetch_all(db)
            .await?;
    let here = seen.iter().filter(|o| same_source(o, ip)).count() as i64;
    Ok(BASE_ALLOWANCE + here)
}

/// Charges a pairing or sign-in start to its source's budget and returns the source's allowance.
/// The allowance is also the burst. Requests with no known address share one budget.
pub(super) async fn admit_start(s: &AppState, ip: Option<&str>) -> ApiResult<i64> {
    let allowance = match ip {
        Some(ip) => source_allowance(&s.db, ip).await?,
        None => BASE_ALLOWANCE,
    };
    s.budgets
        .admit(
            &super::claim::source_key("start", ip),
            STARTS_PER_SEC,
            allowance as f64,
        )
        .map_err(|wait| {
            too_many(
                "This address is sending requests too fast. Wait a few seconds and try again.",
                wait,
            )
        })?;
    Ok(allowance)
}

/// Same source? IPv4 by address, IPv6 by /64.
pub fn same_source(a: &str, b: &str) -> bool {
    use std::net::{IpAddr, Ipv6Addr};
    let prefix = |ip: Ipv6Addr| ip.segments()[..4].to_vec();
    // Canonicalize addresses. IPv4-mapped IPv6 counts as IPv4, not a shared /64.
    match (
        a.parse::<IpAddr>().map(|i| i.to_canonical()),
        b.parse::<IpAddr>().map(|i| i.to_canonical()),
    ) {
        (Ok(IpAddr::V6(x)), Ok(IpAddr::V6(y))) => prefix(x) == prefix(y),
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

/// Where a person enters the code: the public URL if configured, else the host the request came to.
fn verification_uri(s: &AppState, headers: &axum::http::HeaderMap) -> String {
    if let Some(u) = &s.cfg.public_url {
        return u.clone();
    }
    let host = headers
        .get(header::HOST)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("localhost");
    // Only http and https are used because this string may be rendered as a link.
    let scheme = match headers
        .get("x-forwarded-proto")
        .and_then(|h| h.to_str().ok())
    {
        Some("https") => "https",
        _ => "http",
    };
    let host: String = host
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'))
        .collect();
    format!("{scheme}://{host}")
}

#[derive(Deserialize)]
pub struct TokenForm {
    grant_type: String,
    device_code: Option<String>,
}

/// An RFC 6749 §5.2 error.
fn oauth_error(error: &'static str, description: &'static str) -> Response {
    super::no_store(
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": error, "error_description": description })),
        )
            .into_response(),
    )
}

#[derive(sqlx::FromRow)]
struct Row {
    id: String,
    expires_at: String,
    interval_secs: i64,
    last_polled_at: Option<String>,
    grant_json: Option<String>,
    api_key_id: Option<String>,
}

/// `POST /v1/auth/token`, form-encoded, no auth. `grant_type` selects device_code.
pub async fn token(State(s): State<AppState>, Form(form): Form<TokenForm>) -> ApiResult<Response> {
    if form.grant_type != GRANT_TYPE {
        return Ok(oauth_error(
            "unsupported_grant_type",
            "This sign-in method is not supported. Use the device code sign-in.",
        ));
    }
    let Some(code) = form.device_code.filter(|c| !c.is_empty()) else {
        return Ok(oauth_error(
            "invalid_request",
            "The sign-in request is missing its code. Start sign-in again.",
        ));
    };
    let row: Option<Row> = sqlx::query_as(
        "SELECT id, expires_at, interval_secs, last_polled_at, grant_json, api_key_id FROM device_authorizations WHERE device_code_hash = ?",
    )
    .bind(sha256_hex(code.as_bytes()))
    .fetch_optional(&s.db)
    .await?;
    let Some(row) = row else {
        return Ok(oauth_error(
            "invalid_grant",
            "That sign-in code isn't valid. Start sign-in again.",
        ));
    };

    // Handed over already. The code is spent.
    if row.api_key_id.is_some() {
        return Ok(oauth_error(
            "invalid_grant",
            "This sign-in was already used. Start sign-in again.",
        ));
    }
    if row.expires_at.as_str() <= now().as_str() {
        return Ok(oauth_error(
            "expired_token",
            "The code expired. Start sign-in again to get a new one.",
        ));
    }
    // Polling too fast returns `slow_down`. The interval grows by 5 seconds.
    let too_fast = row
        .last_polled_at
        .as_deref()
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .is_some_and(|t| {
            (Utc::now() - t.with_timezone(&Utc)).num_milliseconds() < row.interval_secs * 1000 - 500
        });
    if too_fast {
        sqlx::query("UPDATE device_authorizations SET interval_secs = interval_secs + 5, last_polled_at = ? WHERE id = ?").bind(now()).bind(&row.id).execute(&s.db).await?;
        return Ok(oauth_error("slow_down", "poll less often"));
    }
    sqlx::query("UPDATE device_authorizations SET last_polled_at = ? WHERE id = ?")
        .bind(now())
        .bind(&row.id)
        .execute(&s.db)
        .await?;

    let Some(grant) = row
        .grant_json
        .as_deref()
        .and_then(|j| serde_json::from_str::<super::api_keys::Grant>(j).ok())
    else {
        return Ok(oauth_error(
            "authorization_pending",
            "waiting for a person to claim the code",
        ));
    };

    // The approver must still hold the role in every space of the grant when the key is made.
    if !approver_still_holds(&s, &grant).await? {
        sqlx::query("DELETE FROM device_authorizations WHERE id = ? AND api_key_id IS NULL")
            .bind(&row.id)
            .execute(&s.db)
            .await?;
        audit::record_as(
            &s,
            Some(&grant.created_by),
            grant.created_by_name.as_deref(),
            "api_key.claim_failed",
            Some(&row.id),
            json!({ "reason": "approver_rights_lost" }),
        )
        .await;
        return Ok(oauth_error(
            "access_denied",
            "the person who approved this no longer holds that role",
        ));
    }

    // Marking and insertion in one transaction hand over the key at most once.
    // The token exists only in this response.
    let key_id = new_id();
    let token = generate_key();
    // Re-check the per-person cap under `key_gate`. Parallel approvals can't exceed it.
    let _gate = s.key_gate.lock().await;
    // Minting counts as a key operation for the approver too.
    if s.budgets
        .admit(&format!("km\u{1f}{}", grant.created_by), 60.0 / 900.0, 60.0)
        .is_err()
    {
        return Ok(oauth_error(
            "access_denied",
            "the person who approved this has made too many keys recently",
        ));
    }
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    let (at, approved_at): (Option<i64>, Option<String>) = sqlx::query_as(
        "SELECT u.idp_groups_at, d.approved_at FROM device_authorizations d
         LEFT JOIN users u ON u.subject = ?1 WHERE d.id = ?2",
    )
    .bind(&grant.created_by)
    .bind(&row.id)
    .fetch_optional(&mut *tx)
    .await?
    .unwrap_or((None, None));
    let stale = at.is_some_and(|at| {
        approved_at
            .as_deref()
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .is_none_or(|a| a.timestamp() < at)
    });
    if stale {
        // An access push landed after this grant was approved; don't mint a key from a stale grant.
        sqlx::query("DELETE FROM device_authorizations WHERE id = ? AND api_key_id IS NULL")
            .bind(&row.id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        audit::record_as(
            &s,
            Some(&grant.created_by),
            grant.created_by_name.as_deref(),
            "api_key.claim_failed",
            Some(&row.id),
            json!({ "reason": "approver_access_changed" }),
        )
        .await;
        return Ok(oauth_error(
            "access_denied",
            "the person who approved this must approve again after their access changed",
        ));
    }
    let held: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM api_keys WHERE created_by = ? AND (expires_at IS NULL OR expires_at > ?)").bind(&grant.created_by).bind(now()).fetch_one(&mut *tx).await?;
    if held >= super::api_keys::MAX_KEYS_PER_PERSON {
        return Ok(oauth_error(
            "access_denied",
            "the person who approved this holds too many API keys",
        ));
    }
    let marked = sqlx::query(
        "UPDATE device_authorizations SET api_key_id = ? WHERE id = ? AND api_key_id IS NULL",
    )
    .bind(&key_id)
    .bind(&row.id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if marked == 0 {
        return Ok(oauth_error(
            "invalid_grant",
            "This sign-in was already used. Start sign-in again.",
        ));
    }
    super::api_keys::insert_key(&mut tx, &key_id, &token, &grant).await?;
    tx.commit().await?;
    audit::record_as(
        &s,
        Some(&grant.created_by),
        grant.created_by_name.as_deref(),
        "api_key.created",
        Some(&key_id),
        json!({ "name": grant.name, "role": grant.role, "space_ids": grant.space_ids, "expires_at": grant.expires_at, "via": "claim", "client_name": grant.client_name }),
    )
    .await;
    Ok(super::no_store(
        (
            StatusCode::OK,
            Json(json!({ "access_token": token, "token_type": "Bearer", "key_id": key_id })),
        )
            .into_response(),
    ))
}

/// Whether the person who approved `grant` still holds its role in each of its spaces.
async fn approver_still_holds(s: &AppState, grant: &super::api_keys::Grant) -> ApiResult<bool> {
    let Some(approver) = crate::auth::last_known_roles(s, &grant.created_by).await? else {
        return Ok(false);
    };
    Ok(grant_held_by(&approver, grant))
}

/// Whether `holder` holds the grant's role in each of its spaces.
pub(crate) fn grant_held_by(
    holder: &crate::auth::Principal,
    grant: &super::api_keys::Grant,
) -> bool {
    let (Some(role), Some(spaces)) = (SpaceRole::parse(&grant.role), &grant.space_ids) else {
        // Approvals are always for a space role in listed spaces.
        return false;
    };
    crate::access::spaces_not_held(holder, role, spaces).is_none()
}

/// Drops approved device codes whose key hasn't been collected yet, when their approver loses
/// rights. The device's next poll is told the code is unknown.
pub async fn drop_uncollected_grants(s: &AppState, subject: &str) -> ApiResult<u64> {
    Ok(sqlx::query(
        "DELETE FROM device_authorizations WHERE api_key_id IS NULL AND grant_json IS NOT NULL
           AND json_extract(grant_json, '$.created_by') = ?",
    )
    .bind(subject)
    .execute(&s.db)
    .await?
    .rows_affected())
}
