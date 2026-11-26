//! Limits that apply across the API, so a new route is bounded by default instead of by someone remembering to bound
//! it. Three mechanisms live here:
//!
//! * `check_json`: every JSON request body is scanned for over-long strings, over-long lists and absurd nesting before
//!   it is deserialised, with limits chosen by field name (see `string_cap` and `array_cap`);
//! * a write budget per principal (a token bucket), so no credential can write at unbounded speed, and a connect budget
//!   for sockets;
//! * a semaphore for the few requests that are expensive by nature, and `quota` for caps on how many rows of a kind
//!   may exist;
//! * `sweep`, the retention rules for append-only tables.

use std::time::{Duration, Instant};

use axum::http::StatusCode;
use serde_json::Value;

use crate::{
    auth::{Kind, Principal},
    error::{ApiError, ApiResult},
    state::AppState,
    util::now,
};

// ---- body limits --------------------------------------------------------------------------------------------------

/// The longest string a field may hold, by its JSON key. Names and labels reach every viewer, so they are short.
fn string_cap(key: Option<&str>) -> usize {
    match key {
        Some("name" | "title" | "label" | "codec" | "mime" | "source_filename" | "format" | "kind" | "color" | "timezone" | "org_name") => 255,
        Some("path" | "endpoint" | "cdn_base_url" | "public_url" | "bucket" | "prefix") => 1024,
        _ => 2048,
    }
}

/// The most elements a list may hold, by its JSON key.
fn array_cap(key: Option<&str>) -> usize {
    match key {
        Some("items") => 2000,
        Some("beds") => 100,
        Some("pages") => 500,
        Some("skip_dates") => 3660,
        Some("oidc_bindings") => 100,
        Some("assignments" | "outputs") => 64,
        _ => 2000,
    }
}

const MAX_DEPTH: usize = 24;
const MAX_JSON_NODES: usize = 200_000;

fn too_big(code: &'static str, msg: String, field: Option<&str>, max: usize) -> ApiError {
    ApiError::bad_request(msg).because(code).with("field", field.unwrap_or("")).with("max", max)
}

fn walk(v: &Value, key: Option<&str>, depth: usize, nodes: &mut usize) -> ApiResult<()> {
    *nodes += 1;
    if depth > MAX_DEPTH || *nodes > MAX_JSON_NODES {
        return Err(ApiError::bad_request("the request body is too deeply nested or too large").because("too_complex"));
    }
    match v {
        Value::String(s) => {
            let cap = string_cap(key);
            // Bytes bound characters, so only count characters when the byte length could exceed the cap.
            if s.len() > cap && s.chars().count() > cap {
                return Err(too_big("field_too_long", format!("{} is longer than {cap} characters", key.unwrap_or("a value")), key, cap));
            }
        }
        Value::Array(a) => {
            let cap = array_cap(key);
            if a.len() > cap {
                return Err(too_big("too_many_items", format!("{} has more than {cap} entries", key.unwrap_or("a list")), key, cap));
            }
            for x in a {
                walk(x, key, depth + 1, nodes)?;
            }
        }
        Value::Object(m) => {
            for (k, x) in m {
                if k.len() > 256 {
                    return Err(too_big("field_too_long", "a field name is too long".into(), None, 256));
                }
                walk(x, Some(k), depth + 1, nodes)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Rejects a JSON body with a string, list or nesting beyond the limits above. Applied to every `ApiJson` body.
pub fn check_json(v: &Value) -> ApiResult<()> {
    walk(v, None, 0, &mut 0)
}

// ---- budgets ------------------------------------------------------------------------------------------------------

/// A token bucket per key. `admit` takes one token or says how many seconds until one is available.
#[derive(Default)]
pub struct Budgets {
    map: parking_lot::Mutex<std::collections::HashMap<String, (f64, Instant)>>,
}

impl Budgets {
    /// Forget every bucket (tests that drive many writes in a row).
    pub fn clear(&self) {
        self.map.lock().clear();
    }

    pub fn admit(&self, key: &str, rate: f64, burst: f64) -> Result<(), u64> {
        let mut map = self.map.lock();
        if map.len() > 20_000 {
            // Forget buckets that have been idle long enough to be full again.
            map.retain(|_, (tokens, at)| *tokens < burst || at.elapsed() < Duration::from_secs(600));
        }
        let now = Instant::now();
        let e = map.entry(key.to_string()).or_insert((burst, now));
        e.0 = (e.0 + now.duration_since(e.1).as_secs_f64() * rate).min(burst);
        e.1 = now;
        if e.0 >= 1.0 {
            e.0 -= 1.0;
            Ok(())
        } else {
            Err(((1.0 - e.0) / rate).ceil().max(1.0) as u64)
        }
    }
}

fn limited(wait: u64) -> ApiError {
    ApiError::new(StatusCode::TOO_MANY_REQUESTS, "rate_limited", "slow down").with("retry_after_secs", wait)
}

/// Writes (anything but GET, HEAD and OPTIONS) per principal: a paired player is the least trusted and gets the
/// tightest allowance, people and keys a roomier one that still stops a loop from writing thousands of rows a second.
pub fn admit_write(s: &AppState, p: &Principal) -> ApiResult<()> {
    let (rate, burst) = if p.kind == Kind::Device { (5.0, 20.0) } else { (40.0, 200.0) };
    s.budgets.admit(&format!("w\u{1f}{}", p.subject), rate, burst).map_err(limited)
}

/// Opening sockets, per principal: a connect and disconnect loop costs a broadcast to every viewer each time.
pub fn admit_connect(s: &AppState, p: &Principal) -> ApiResult<()> {
    let (rate, burst) = if p.kind == Kind::Device { (0.5, 5.0) } else { (2.0, 10.0) };
    s.budgets.admit(&format!("c\u{1f}{}", p.subject), rate, burst).map_err(limited)
}

// ---- expensive requests -------------------------------------------------------------------------------------------

/// Permits for requests that cost a lot by nature (usage reports, timelines, previews): a few at once, the rest are
/// told to come back, instead of every worker being pinned by whoever asks most.
pub const HEAVY_PERMITS: usize = 4;

pub async fn heavy(s: &AppState) -> ApiResult<tokio::sync::SemaphorePermit<'_>> {
    match tokio::time::timeout(Duration::from_secs(3), s.heavy.acquire()).await {
        Ok(Ok(permit)) => Ok(permit),
        _ => Err(ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "busy", "the server is busy with other large requests, try again shortly")),
    }
}

// ---- caps on how many rows exist ---------------------------------------------------------------------------------

/// Fails with 422 `quota_exceeded` when `count_sql` (a `SELECT COUNT(*)`) already reaches `max`.
pub async fn quota(s: &AppState, count_sql: &'static str, max: i64, what: &'static str) -> ApiResult<()> {
    let (n,): (i64,) = sqlx::query_as(count_sql).fetch_one(&s.db).await?;
    if n >= max {
        return Err(ApiError::unprocessable("quota_exceeded", format!("this server already holds the maximum number of {what}")).with("what", what).with("max", max));
    }
    Ok(())
}

pub const MAX_NODES: i64 = 1000;
pub const MAX_SCREENS: i64 = 5000;
pub const MAX_PLAYLISTS: i64 = 5000;
pub const MAX_PLAYLIST_FOLDERS: i64 = 2000;
pub const MAX_MEDIA_FOLDERS: i64 = 5000;
pub const MAX_SCHEDULE_ENTRIES: i64 = 5000;
pub const MAX_TAGS: i64 = 1000;
pub const MAX_TEAMS: i64 = 500;
pub const MAX_MEDIA: i64 = 200_000;

// ---- retention ---------------------------------------------------------------------------------------------------

const EVENTS_PER_SCREEN: i64 = 500;
const EVENT_DAYS: i64 = 90;
const NOTICE_DAYS: i64 = 30;
const NOTICES_PER_PERSON: i64 = 200;
const EXPIRED_KEY_DAYS: i64 = 30;

fn days_ago(d: i64) -> String {
    (chrono::Utc::now() - chrono::Duration::days(d)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Retention for every table that only grows: activity events, notices, expired keys, the audit log.
pub async fn sweep(s: &AppState) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM screen_events WHERE created_at < ?").bind(days_ago(EVENT_DAYS)).execute(&s.db).await?;
    sqlx::query(
        "DELETE FROM screen_events WHERE rowid IN (SELECT rowid FROM (SELECT rowid, ROW_NUMBER() OVER (PARTITION BY screen_id ORDER BY created_at DESC, rowid DESC) AS rn FROM screen_events) WHERE rn > ?)",
    )
    .bind(EVENTS_PER_SCREEN)
    .execute(&s.db)
    .await?;
    sqlx::query("DELETE FROM notices WHERE (resolved_at IS NOT NULL OR dismissed_at IS NOT NULL) AND created_at < ?").bind(days_ago(NOTICE_DAYS)).execute(&s.db).await?;
    sqlx::query(
        "DELETE FROM notices WHERE rowid IN (SELECT rowid FROM (SELECT rowid, ROW_NUMBER() OVER (PARTITION BY COALESCE(user_sub, '*') ORDER BY created_at DESC, rowid DESC) AS rn FROM notices) WHERE rn > ?)",
    )
    .bind(NOTICES_PER_PERSON)
    .execute(&s.db)
    .await?;
    sqlx::query("DELETE FROM api_keys WHERE expires_at IS NOT NULL AND expires_at < ?").bind(days_ago(EXPIRED_KEY_DAYS)).execute(&s.db).await?;
    crate::audit::prune(s).await
}

/// Runs `sweep` an hour after start and hourly after that.
pub async fn run(s: AppState) {
    loop {
        tokio::time::sleep(Duration::from_secs(3600)).await;
        if let Err(e) = sweep(&s).await {
            tracing::warn!("retention sweep failed: {e}");
        }
    }
}

/// Seconds since the epoch of `now()`, for tests of retention.
pub fn _now() -> String {
    now()
}
