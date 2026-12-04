//! OAuth 2.0 Device Authorization Grant (RFC 8628) for control surfaces. The surface asks for a code, shows it,
//! and polls the token endpoint; a signed-in person claims the code with `POST /v1/api-keys/claim`, which mints
//! the key the surface then receives (once). Errors on these two endpoints use the RFC's `{error, error_description}`.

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
    auth::generate_key,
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
/// ...and one address may hold only a few of those slots, so a single source cannot take them all.
const MAX_PENDING_PER_IP: i64 = 10;
const GRANT_TYPE: &str = "urn:ietf:params:oauth:grant-type:device_code";

/// Printable, trimmed and short: text a requester supplies for the approver to read.
fn display_text(raw: &str, max: usize) -> Option<String> {
    // Characters that are invisible or can reorder or hide text, in any script: controls, format characters (bidi
    // overrides and isolates, zero-width characters, joiners, variation selectors, annotation and interlinear marks,
    // tag characters), and fillers. Real whitespace of every width is turned into one plain space and collapsed, so a
    // label cannot be padded with wide spaces. (Look-alike letters from other scripts are not detected.)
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

/// `POST /v1/auth/device_authorization` (no auth). RFC 8628 section 3.1 sends form fields `client_id` and
/// `scope`. Control surfaces have no client registry, so `client_id` is only a label shown (as unverified text) to
/// the person who approves the code, next to the User-Agent; `scope` is ignored.
pub async fn authorize(
    State(s): State<AppState>,
    parts: Parts,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    let headers = &parts.headers;
    let ip = requester_ip(&s, &parts);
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
    let (pending,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM device_authorizations WHERE expires_at > ? AND api_key_id IS NULL",
    )
    .bind(now())
    .fetch_one(&s.db)
    .await?;
    if pending >= MAX_PENDING {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_requests",
            "too many sign-in codes are waiting, try again shortly",
        ));
    }
    if let Some(ip) = &ip {
        let others: Vec<(String,)> = sqlx::query_as("SELECT requester_ip FROM device_authorizations WHERE requester_ip IS NOT NULL AND expires_at > ? AND api_key_id IS NULL")
            .bind(now())
            .fetch_all(&s.db)
            .await?;
        let mine = others.iter().filter(|(o,)| same_source(o, ip)).count() as i64;
        if mine >= MAX_PENDING_PER_IP {
            return Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_requests",
                "this address has too many sign-in codes waiting",
            ));
        }
    }
    let user_code = loop {
        let code: String = {
            (0..8)
                .map(|_| ALPHABET[rand::random_range(0..ALPHABET.len())] as char)
                .collect()
        };
        let (taken,): (i64,) = sqlx::query_as(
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
    Ok(no_store((StatusCode::OK, Json(body)).into_response()))
}

/// The requester's address: the connection's peer, or (only when configured to trust the proxy in front) the last
/// `X-Forwarded-For` hop. None on a unix socket without a trusted header.
pub fn requester_ip(s: &AppState, parts: &Parts) -> Option<String> {
    if s.cfg.trust_forwarded_for {
        // A proxy may append its own header line or extend the existing one: either way the closest proxy's entry is the
        // last element of the last line. (The first line is whatever the client sent.)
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
            // A proxy that appends `ip:port` or a name: fall back to the peer address, and say so once.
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

/// Do two addresses count as one source? IPv4 by address, IPv6 by /64 (a client typically owns a whole /64).
pub fn same_source(a: &str, b: &str) -> bool {
    use std::net::{IpAddr, Ipv6Addr};
    let prefix = |ip: Ipv6Addr| ip.segments()[..4].to_vec();
    // Compare canonical forms: an IPv4-mapped IPv6 address is the IPv4 address, not a member of one shared /64.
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
    // Only http and https: this string is shown to people and may be rendered as a link.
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
    no_store(
        (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": error, "error_description": description })),
        )
            .into_response(),
    )
}

fn no_store(mut r: Response) -> Response {
    r.headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    r.headers_mut()
        .insert(header::PRAGMA, "no-cache".parse().unwrap());
    r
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

/// `POST /v1/auth/token` with `grant_type=urn:ietf:params:oauth:grant-type:device_code` (form-encoded, no auth).
pub async fn token(State(s): State<AppState>, Form(form): Form<TokenForm>) -> ApiResult<Response> {
    if form.grant_type != GRANT_TYPE {
        return Ok(oauth_error(
            "unsupported_grant_type",
            "only the device_code grant is supported",
        ));
    }
    let Some(code) = form.device_code.filter(|c| !c.is_empty()) else {
        return Ok(oauth_error("invalid_request", "device_code is required"));
    };
    let row: Option<Row> = sqlx::query_as(
        "SELECT id, expires_at, interval_secs, last_polled_at, grant_json, api_key_id FROM device_authorizations WHERE device_code_hash = ?",
    )
    .bind(sha256_hex(code.as_bytes()))
    .fetch_optional(&s.db)
    .await?;
    let Some(row) = row else {
        return Ok(oauth_error("invalid_grant", "unknown device_code"));
    };

    // Handed over already: the code is spent (RFC 8628 section 3.5 leaves this to the server).
    if row.api_key_id.is_some() {
        return Ok(oauth_error(
            "invalid_grant",
            "the key was already collected",
        ));
    }
    if row.expires_at.as_str() <= now().as_str() {
        return Ok(oauth_error(
            "expired_token",
            "the code expired, request a new one",
        ));
    }
    // Polling faster than `interval` is told to slow down, and the interval grows by 5 s each time (RFC 8628 section 3.5).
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

    // Approved: mint the key now. Marking the row first (in one transaction with the insert) makes the hand-over
    // happen at most once even if two polls race; the token exists only in this response.
    let key_id = new_id();
    let token = generate_key();
    // The per-person cap is checked again here (keys are minted now, not when approved, so approvals made in
    // parallel must not add up to more than the cap) and the insert happens under the same lock.
    let _gate = s.key_gate.lock().await;
    // Minting counts as a key operation of the approver too (it is the second half of approving).
    if s.budgets
        .admit(&format!("km\u{1f}{}", grant.created_by), 60.0 / 900.0, 60.0)
        .is_err()
    {
        return Ok(oauth_error(
            "access_denied",
            "the person who approved this has made too many keys recently",
        ));
    }
    let (held,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM api_keys WHERE created_by = ? AND (expires_at IS NULL OR expires_at > ?)").bind(&grant.created_by).bind(now()).fetch_one(&s.db).await?;
    if held >= super::api_keys::MAX_KEYS_PER_PERSON {
        return Ok(oauth_error(
            "access_denied",
            "the person who approved this holds too many API keys",
        ));
    }
    let mut tx = s.db.begin().await?;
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
            "the key was already collected",
        ));
    }
    super::api_keys::insert_key(&mut *tx, &key_id, &token, &grant).await?;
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
    Ok(no_store(
        (
            StatusCode::OK,
            Json(json!({ "access_token": token, "token_type": "Bearer", "key_id": key_id })),
        )
            .into_response(),
    ))
}
