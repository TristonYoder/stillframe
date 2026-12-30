//! Shared API limits: JSON checks, budgets, heavy permits, quotas + retention.

use std::time::{Duration, Instant};

use crate::{
    auth::{Kind, Principal},
    error::{ApiError, ApiResult},
    state::AppState,
};
use axum::http::StatusCode;

/// Longest string per JSON key; names/labels reach every viewer, so short.
fn string_cap(key: Option<&str>) -> usize {
    match key {
        Some(
            "name" | "title" | "label" | "codec" | "mime" | "source_filename" | "format" | "kind"
            | "color" | "timezone" | "org_name",
        ) => 255,
        Some("path" | "endpoint" | "cdn_base_url" | "public_url" | "bucket" | "prefix") => 1024,
        Some("notes") => crate::canvas::MAX_NOTES_CHARS,
        _ => 2048,
    }
}

/// The most elements a list may hold, by its JSON key.
fn array_cap(key: Option<&str>) -> usize {
    match key {
        Some("items") => 2000,
        Some("pages") => 500,
        Some("sections") => 200,
        Some("layers") => 200,
        Some("skip_dates") => 500,
        Some("assignments" | "outputs") => 64,
        Some("parts") => 10_000,
        Some("screen_ids") => 5_000,
        _ => 2000,
    }
}

/// Text in a slide's or template's design may run longer than a name or a setting.
const SOURCE_STRING_CAP: usize = 20_000;

const MAX_DEPTH: usize = 24;
// Slide layers make playlists the largest bodies; the byte limit bounds every other route.
const MAX_JSON_NODES: usize = 1_000_000;

fn too_big(code: &'static str, msg: String, field: Option<&str>, max: usize) -> ApiError {
    ApiError::bad_request(msg)
        .because(code)
        .with("field", field.unwrap_or(""))
        .with("max", max)
}

/// Streaming JSON checks; no tree; rejects first violation + duplicate keys.
struct Check<'a> {
    key: Option<String>,
    /// Inside a `source`.
    design: bool,
    depth: usize,
    nodes: &'a std::cell::Cell<usize>,
    fail: &'a std::cell::RefCell<Option<ApiError>>,
}

impl<'a> Check<'a> {
    fn bad<E: serde::de::Error>(&self, e: ApiError) -> E {
        *self.fail.borrow_mut() = Some(e);
        E::custom("limit")
    }
    fn child(&self, key: Option<String>) -> Check<'a> {
        Check {
            design: self.design || key.as_deref() == Some("source"),
            key,
            depth: self.depth + 1,
            nodes: self.nodes,
            fail: self.fail,
        }
    }
    fn tick<E: serde::de::Error>(&self) -> Result<(), E> {
        self.nodes.set(self.nodes.get() + 1);
        if self.depth > MAX_DEPTH || self.nodes.get() > MAX_JSON_NODES {
            return Err(self.bad(
                ApiError::bad_request(
                    "That request is too large or too complex. Send less at once.",
                )
                .because("too_complex"),
            ));
        }
        Ok(())
    }
}

impl<'de, 'a> serde::de::DeserializeSeed<'de> for Check<'a> {
    type Value = ();
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de, 'a> serde::de::Visitor<'de> for Check<'a> {
    type Value = ();
    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("any JSON value")
    }
    fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<(), E> {
        self.tick()
    }
    fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<(), E> {
        self.tick()
    }
    fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<(), E> {
        self.tick()
    }
    fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<(), E> {
        self.tick()
    }
    fn visit_unit<E: serde::de::Error>(self) -> Result<(), E> {
        self.tick()
    }
    fn visit_none<E: serde::de::Error>(self) -> Result<(), E> {
        self.tick()
    }
    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<(), E> {
        self.tick()?;
        let mut cap = string_cap(self.key.as_deref());
        if self.design {
            cap = cap.max(SOURCE_STRING_CAP);
        }
        // Byte length bound; only count chars when byte len could exceed cap.
        if v.len() > cap && v.chars().count() > cap {
            let k = self.key.as_deref();
            return Err(self.bad(too_big(
                "field_too_long",
                format!(
                    "{} is longer than {cap} characters. Shorten it and try again.",
                    k.unwrap_or("a value")
                ),
                k,
                cap,
            )));
        }
        Ok(())
    }
    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        self.tick()?;
        let cap = array_cap(self.key.as_deref());
        let mut n = 0;
        while seq
            .next_element_seed(self.child(self.key.clone()))?
            .is_some()
        {
            n += 1;
            if n > cap {
                let k = self.key.as_deref();
                return Err(self.bad(too_big(
                    "too_many_items",
                    format!(
                        "{} has more than {cap} entries. Remove some and try again.",
                        k.unwrap_or("a list")
                    ),
                    k,
                    cap,
                )));
            }
        }
        Ok(())
    }
    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        self.tick()?;
        let mut seen = std::collections::HashSet::new();
        while let Some(k) = map.next_key::<String>()? {
            if k.len() > 256 {
                return Err(self.bad(too_big(
                    "field_too_long",
                    "A field name is too long. Update the app and try again.".into(),
                    None,
                    256,
                )));
            }
            if !seen.insert(k.clone()) {
                return Err(self.bad(
                    ApiError::bad_request(format!(
                        "The request lists {k} twice. Remove one and try again."
                    ))
                    .because("duplicate_field"),
                ));
            }
            map.next_value_seed(self.child(Some(k)))?;
        }
        Ok(())
    }
}

/// Reject oversized/deep JSON or repeated keys; applied to every `ApiJson`.
pub fn check_json(bytes: &[u8]) -> ApiResult<()> {
    let (nodes, fail) = (std::cell::Cell::new(0), std::cell::RefCell::new(None));
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let r = serde::de::DeserializeSeed::deserialize(
        Check {
            key: None,
            design: false,
            depth: 0,
            nodes: &nodes,
            fail: &fail,
        },
        &mut de,
    )
    .and_then(|_| de.end());
    if let Some(e) = fail.into_inner() {
        return Err(e);
    }
    r.map_err(|e| {
        ApiError::bad_request(format!(
            "The server couldn't read the request. Update the app and try again. ({e})"
        ))
        .because("invalid_body")
    })
}

/// Slowest bucket takes 15 minutes to refill; idle buckets can be dropped.
const IDLE_BUCKET: Duration = Duration::from_secs(900);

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
            map.retain(|_, (_, at)| at.elapsed() < IDLE_BUCKET);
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

fn rate_limited(message: &str, wait: u64) -> ApiError {
    ApiError::new(StatusCode::TOO_MANY_REQUESTS, "rate_limited", message)
        .with("retry_after_secs", wait)
}

fn limited(wait: u64) -> ApiError {
    rate_limited(
        "Too many changes too quickly. Wait a few seconds and try again.",
        wait,
    )
}

/// Applies write rate limits per principal.
/// Paired players and anonymous guest links are limited most strictly. People and keys are limited
/// to stop runaway loops.
pub fn admit_write(s: &AppState, p: &Principal) -> ApiResult<()> {
    let (rate, burst) = if matches!(p.kind, Kind::Device | Kind::Guest) {
        (5.0, 20.0)
    } else {
        (40.0, 200.0)
    };
    s.budgets
        .admit(&format!("w\u{1f}{}", p.subject), rate, burst)
        .map_err(limited)?;
    // Keys share `wk`; owners have separate `w`; key can't starve maker.
    if let Some(o) = &p.owner {
        s.budgets
            .admit(&format!("wk\u{1f}{o}"), 40.0, 200.0)
            .map_err(limited)?;
    }
    Ok(())
}

/// Bulk writes cost one extra token per ten targets.
pub fn charge_rows(s: &AppState, p: &Principal, rows: usize) -> ApiResult<()> {
    for _ in 0..(rows / 10).min(600) {
        admit_write(s, p)?;
    }
    Ok(())
}

/// Applies connect rate limits per principal.
/// This limits reconnect loops that would otherwise create repeated broadcasts.
pub fn admit_connect(s: &AppState, p: &Principal) -> ApiResult<()> {
    let (rate, burst) = if p.kind == Kind::Device {
        (0.5, 5.0)
    } else {
        (2.0, 10.0)
    };
    s.budgets
        .admit(&format!("c\u{1f}{}", p.subject), rate, burst)
        .map_err(limited)?;
    if let Some(o) = &p.owner {
        s.budgets
            .admit(&format!("ck\u{1f}{o}"), 2.0, 10.0)
            .map_err(limited)?;
    }
    Ok(())
}

/// A guest link's thumbnail reads: enough for a long playlist at once, then a steady trickle.
pub fn admit_guest_read(s: &AppState, p: &Principal) -> ApiResult<()> {
    s.budgets
        .admit(&format!("r\u{1f}{}", p.subject), 5.0, 300.0)
        .map_err(|wait| {
            rate_limited(
                "Too many pictures asked for at once. Wait a few seconds and try again.",
                wait,
            )
        })
}

/// Returns how many heavy requests may run at once.
/// This leaves one core free when possible.
pub fn heavy_permits() -> usize {
    std::thread::available_parallelism()
        .map_or(2, |n| n.get().saturating_sub(1))
        .clamp(1, 4)
}

/// Maximum heavy requests one principal may hold at the same time.
pub const HEAVY_PER_PRINCIPAL: usize = 1;

/// Maximum open sockets per person across sessions and keys. Tests may lower this.
pub const MAX_USER_SOCKETS: usize = 20;

fn busy() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "busy",
        "The server is busy with other large requests. Wait a moment and try again.",
    )
}

/// Returns the heavy-request slots for a principal.
/// API keys use both their own subject and their owner's slot.
fn heavy_slots(p: &Principal) -> Vec<String> {
    let mut slots = vec![format!("h\u{1f}{}", p.subject)];
    if let Some(owner) = &p.owner {
        slots.push(format!("k\u{1f}{owner}"));
    }
    slots
}

type HeavySlots = parking_lot::Mutex<std::collections::HashMap<String, usize>>;

fn release_slots(slots: &HeavySlots, keys: &[String]) {
    let mut map = slots.lock();
    for key in keys {
        match map.get_mut(key) {
            Some(n) if *n > 1 => *n -= 1,
            Some(_) => {
                map.remove(key);
            }
            None => {}
        }
    }
}

/// Holds global permit + slots; `Drop` releases on returns/panics.
pub struct HeavyGuard<'a> {
    _permit: tokio::sync::SemaphorePermit<'a>,
    slots: &'a HeavySlots,
    keys: Vec<String>,
}

impl Drop for HeavyGuard<'_> {
    fn drop(&mut self) {
        release_slots(self.slots, &self.keys);
    }
}

async fn heavy_with<'a>(
    semaphore: &'a tokio::sync::Semaphore,
    slots: &'a HeavySlots,
    p: &Principal,
) -> ApiResult<HeavyGuard<'a>> {
    let keys = heavy_slots(p);
    {
        let mut map = slots.lock();
        if keys
            .iter()
            .any(|k| map.get(k).copied().unwrap_or(0) >= HEAVY_PER_PRINCIPAL)
        {
            return Err(busy().because("per_principal_limit"));
        }
        for key in &keys {
            *map.entry(key.clone()).or_insert(0) += 1;
        }
    }
    let Ok(Ok(permit)) = tokio::time::timeout(Duration::from_secs(3), semaphore.acquire()).await
    else {
        release_slots(slots, &keys);
        return Err(busy());
    };
    Ok(HeavyGuard {
        _permit: permit,
        slots,
        keys,
    })
}

/// Take heavy permit; reject over-limit caller before waiting.
pub async fn heavy<'a>(s: &'a AppState, p: &Principal) -> ApiResult<HeavyGuard<'a>> {
    heavy_with(&s.heavy, &s.heavy_active, p).await
}

pub(crate) fn quota_exceeded(owner: &str, max: i64, what: &str) -> ApiError {
    ApiError::unprocessable(
        "quota_exceeded",
        format!("The limit on {what} for {owner} has been reached. Remove some and try again."),
    )
    .with("what", what)
    .with("max", max)
}

/// Fail 422 `quota_exceeded` when `count_sql` count reaches `max`.
pub async fn quota(
    s: &AppState,
    count_sql: &'static str,
    max: i64,
    what: &'static str,
) -> ApiResult<()> {
    let (n,): (i64,) = sqlx::query_as(count_sql).fetch_one(&s.db).await?;
    if n >= max {
        return Err(quota_exceeded("this server", max, what));
    }
    Ok(())
}

pub const MAX_NODES: i64 = 1000;
pub const MAX_SCREENS: i64 = 5000;
pub const MAX_PLAYLISTS: i64 = 5000;
pub const MAX_PLAYLIST_FOLDERS: i64 = 2000;
pub const MAX_MEDIA_FOLDERS: i64 = 5000;
pub const MAX_SCHEDULE_ENTRIES: i64 = 5000;
pub const MAX_SPACES: i64 = 500;
pub const MAX_INVITES_PER_SPACE: i64 = 500;
pub const MAX_SCREEN_GROUPS: i64 = 1000;
pub const MAX_SCREEN_GROUPS_PER_SPACE: i64 = 200;
pub const MAX_MEDIA: i64 = 200_000;

// Finer caps; busy space/person can't fill global cap.
pub const MAX_PLAYLISTS_PER_SPACE: i64 = 500;
pub const MAX_PLAYLIST_FOLDERS_PER_SPACE: i64 = 200;
pub const MAX_MEDIA_FOLDERS_PER_SPACE: i64 = 500;
pub const MAX_SCHEDULE_ENTRIES_PER_SPACE: i64 = 500;
pub const MAX_MEDIA_PER_PERSON: i64 = 20_000;
pub const MAX_NODES_PER_PERSON: i64 = 200;

async fn scoped_quota(
    s: &AppState,
    count_sql: &'static str,
    key: &str,
    max: i64,
    what: &'static str,
    owner: &'static str,
) -> ApiResult<()> {
    let (n,): (i64,) = sqlx::query_as(count_sql).bind(key).fetch_one(&s.db).await?;
    if n >= max {
        return Err(quota_exceeded(owner, max, what));
    }
    Ok(())
}

/// Applies a per-space quota for non-admin users.
/// Organization admins skip the per-space cap.
pub async fn quota_for_space(
    s: &AppState,
    p: &Principal,
    count_sql: &'static str,
    space_id: &str,
    max: i64,
    what: &'static str,
) -> ApiResult<()> {
    if p.is_org_admin() {
        return Ok(());
    }
    scoped_quota(s, count_sql, space_id, max, what, "this space").await
}

/// Applies a per-person quota. API keys count against their owner.
pub async fn quota_for_person(
    s: &AppState,
    p: &Principal,
    count_sql: &'static str,
    max: i64,
    what: &'static str,
) -> ApiResult<()> {
    scoped_quota(
        s,
        count_sql,
        p.owner.as_deref().unwrap_or(&p.subject),
        max,
        what,
        "you",
    )
    .await
}

const EVENTS_PER_SCREEN: i64 = 500;
const EVENT_DAYS: i64 = 90;
const NOTICE_DAYS: i64 = 30;
const NOTICES_PER_PERSON: i64 = 200;
const EXPIRED_KEY_DAYS: i64 = 30;

/// Number of rows deleted per batch to keep database locks short.
const SWEEP_BATCH: i64 = 2000;
const SWEEP_INTERVAL: Duration = Duration::from_secs(600);

pub(crate) fn days_ago(d: i64) -> String {
    crate::util::stamp(chrono::Utc::now() - chrono::Duration::days(d))
}

/// Deletes rows in batches and yields between batches.
/// The query is rebuilt each time because `execute` consumes its arguments.
pub(crate) async fn delete_batches<'q>(
    db: &sqlx::SqlitePool,
    mut query: impl FnMut(i64) -> sqlx::query::Query<'q, sqlx::Sqlite, sqlx::sqlite::SqliteArguments>,
) -> Result<u64, sqlx::Error> {
    let mut deleted = 0;
    loop {
        let n = query(SWEEP_BATCH).execute(db).await?.rows_affected();
        deleted += n;
        if n < SWEEP_BATCH as u64 {
            return Ok(deleted);
        }
        tokio::task::yield_now().await;
    }
}

/// Retention for append-only tables: events, notices, expired keys + audit.
pub async fn sweep(s: &AppState) -> Result<(), sqlx::Error> {
    let cutoff = days_ago(EVENT_DAYS);
    delete_batches(&s.db, |limit| {
        sqlx::query("DELETE FROM screen_events WHERE rowid IN (SELECT rowid FROM screen_events WHERE created_at < ? LIMIT ?)")
            .bind(cutoff.clone())
            .bind(limit)
    })
    .await?;
    delete_batches(&s.db, |limit| {
        sqlx::query(
            "DELETE FROM screen_events WHERE rowid IN (SELECT rowid FROM (SELECT rowid, ROW_NUMBER() OVER (PARTITION BY screen_id ORDER BY created_at DESC, rowid DESC) AS rn FROM screen_events) WHERE rn > ? LIMIT ?)",
        )
        .bind(EVENTS_PER_SCREEN)
        .bind(limit)
    })
    .await?;
    let cutoff = days_ago(NOTICE_DAYS);
    delete_batches(&s.db, |limit| {
        sqlx::query("DELETE FROM notices WHERE rowid IN (SELECT rowid FROM notices WHERE (resolved_at IS NOT NULL OR dismissed_at IS NOT NULL) AND created_at < ? LIMIT ?)")
            .bind(cutoff.clone())
            .bind(limit)
    })
    .await?;
    delete_batches(&s.db, |limit| {
        sqlx::query(
            "DELETE FROM notices WHERE rowid IN (SELECT rowid FROM (SELECT rowid, ROW_NUMBER() OVER (PARTITION BY COALESCE(user_sub, '*') ORDER BY created_at DESC, rowid DESC) AS rn FROM notices) WHERE rn > ? LIMIT ?)",
        )
        .bind(NOTICES_PER_PERSON)
        .bind(limit)
    })
    .await?;
    let cutoff = days_ago(EXPIRED_KEY_DAYS);
    delete_batches(&s.db, |limit| {
        sqlx::query("DELETE FROM api_keys WHERE rowid IN (SELECT rowid FROM api_keys WHERE expires_at IS NOT NULL AND expires_at < ? LIMIT ?)")
            .bind(cutoff.clone())
            .bind(limit)
    })
    .await?;
    crate::audit::prune(s).await
}

/// Runs the retention sweep every ten minutes after an initial ten minute delay.
pub async fn run(s: AppState) {
    loop {
        tokio::time::sleep(SWEEP_INTERVAL).await;
        if let Err(e) = sweep(&s).await {
            tracing::warn!("retention sweep failed: {e}");
        }
        if let Err(e) = crate::library::sweep_renders(&s, chrono::Utc::now()).await {
            tracing::warn!("removing unused slide pictures failed: {}", e.message);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn deletion_is_batched_and_stops_on_a_short_batch() {
        let db = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::query("CREATE TABLE t (id INTEGER PRIMARY KEY)")
            .execute(&db)
            .await
            .unwrap();
        for _ in 0..4500 {
            sqlx::query("INSERT INTO t DEFAULT VALUES")
                .execute(&db)
                .await
                .unwrap();
        }
        let calls = AtomicUsize::new(0);
        let deleted = delete_batches(&db, |limit| {
            calls.fetch_add(1, Ordering::Relaxed);
            sqlx::query("DELETE FROM t WHERE rowid IN (SELECT rowid FROM t LIMIT ?)").bind(limit)
        })
        .await
        .unwrap();
        assert_eq!(
            calls.load(Ordering::Relaxed),
            3,
            "2000 + 2000 + 500, then stop"
        );
        assert_eq!(deleted, 4500);
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM t")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(left, 0);
    }

    #[test]
    fn sweep_interval_is_ten_minutes() {
        assert_eq!(SWEEP_INTERVAL, Duration::from_secs(600));
    }

    #[test]
    fn bodies_are_checked_without_a_tree_and_repeated_keys_are_refused() {
        assert!(check_json(br#"{"name":"ok","items":[1,2,3]}"#).is_ok());
        let reason = |b: &[u8]| check_json(b).unwrap_err().reason.map(String::from);
        assert_eq!(
            reason(br#"{"role":"viewer","role":"monitor"}"#).as_deref(),
            Some("duplicate_field")
        );
        assert_eq!(
            reason(format!(r#"{{"name":"{}"}}"#, "x".repeat(300)).as_bytes()).as_deref(),
            Some("field_too_long")
        );
        let long = format!("[{}]", vec!["0"; 2001].join(","));
        assert_eq!(reason(long.as_bytes()).as_deref(), Some("too_many_items"));
        assert_eq!(
            reason("[".repeat(100).as_bytes()).as_deref(),
            Some("too_complex")
        );
        assert_eq!(reason(b"{not json").as_deref(), Some("invalid_body"));
        let text = |key: &str, n: usize| {
            format!(
                r#"{{"{key}":{{"layers":[{{"text":"{}"}}]}}}}"#,
                "x".repeat(n)
            )
        };
        assert!(check_json(text("source", 20_000).as_bytes()).is_ok());
        for long in [text("source", 20_001), text("other", 2049)] {
            assert_eq!(reason(long.as_bytes()).as_deref(), Some("field_too_long"));
        }
    }

    #[test]
    fn idle_buckets_are_forgotten() {
        let b = Budgets::default();
        for i in 0..20_100 {
            let _ = b.admit(&format!("k{i}"), 1000.0, 1.0);
        }
        for (_, at) in b.map.lock().values_mut() {
            *at = Instant::now() - IDLE_BUCKET - Duration::from_secs(1);
        }
        let _ = b.admit("again", 1000.0, 1.0);
        assert!(
            b.map.lock().len() < 5,
            "idle buckets are dropped once they would be full again"
        );
    }

    fn principal(subject: &str, owner: Option<&str>) -> Principal {
        Principal {
            kind: if owner.is_some() {
                Kind::ApiKey
            } else {
                Kind::User
            },
            subject: subject.into(),
            display_name: None,
            email: None,
            org_role: None,
            memberships: vec![],
            node_id: None,
            monitor: false,
            monitor_metrics: false,
            token_exp: None,
            token_iat: None,
            owner: owner.map(str::to_string),
            guest_screen_id: None,
            service: false,
        }
    }

    #[tokio::test]
    async fn a_principal_holds_one_heavy_permit_and_the_slot_is_released_on_drop() {
        let semaphore = tokio::sync::Semaphore::new(4);
        let slots = HeavySlots::default();
        let alice = principal("alice", None);
        let held = heavy_with(&semaphore, &slots, &alice).await.unwrap();
        let busy = heavy_with(&semaphore, &slots, &alice).await.err().unwrap();
        assert_eq!(busy.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(busy.code, "busy");
        assert_eq!(busy.reason, Some("per_principal_limit"));
        // Another principal still gets a permit out of the same global pool.
        let other = heavy_with(&semaphore, &slots, &principal("bob", None))
            .await
            .unwrap();
        drop(held);
        assert!(
            !slots.lock().contains_key(&heavy_slots(&alice)[0]),
            "alice's slot is gone while bob still holds his"
        );
        let again = heavy_with(&semaphore, &slots, &alice).await.unwrap();
        drop(other);
        drop(again);
        assert!(slots.lock().is_empty());
    }

    #[tokio::test]
    async fn api_keys_of_one_owner_share_the_heavy_slot() {
        let semaphore = tokio::sync::Semaphore::new(4);
        let slots = HeavySlots::default();
        let held = heavy_with(&semaphore, &slots, &principal("apikey:one", Some("alice")))
            .await
            .unwrap();
        let busy = heavy_with(&semaphore, &slots, &principal("apikey:two", Some("alice")))
            .await
            .err()
            .unwrap();
        assert_eq!(busy.reason, Some("per_principal_limit"));
        let other = heavy_with(&semaphore, &slots, &principal("apikey:three", Some("bob")))
            .await
            .unwrap();
        drop(held);
        let again = heavy_with(&semaphore, &slots, &principal("apikey:two", Some("alice")))
            .await
            .unwrap();
        drop(other);
        drop(again);
        assert!(slots.lock().is_empty());
    }
}
