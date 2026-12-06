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

use crate::{
    auth::{Kind, Principal},
    error::{ApiError, ApiResult},
    state::AppState,
    util::now,
};
use axum::http::StatusCode;

// ---- body limits --------------------------------------------------------------------------------------------------

/// The longest string a field may hold, by its JSON key. Names and labels reach every viewer, so they are short.
fn string_cap(key: Option<&str>) -> usize {
    match key {
        Some(
            "name" | "title" | "label" | "codec" | "mime" | "source_filename" | "format" | "kind"
            | "color" | "timezone" | "org_name",
        ) => 255,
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
        Some("parts") => 10_000,
        Some("screen_ids") => 5_000,
        _ => 2000,
    }
}

const MAX_DEPTH: usize = 24;
const MAX_JSON_NODES: usize = 200_000;

fn too_big(code: &'static str, msg: String, field: Option<&str>, max: usize) -> ApiError {
    ApiError::bad_request(msg)
        .because(code)
        .with("field", field.unwrap_or(""))
        .with("max", max)
}

/// Validates a JSON body while it is read, without building a tree: a hostile body is refused at its first violation
/// and costs no more memory than its own bytes. Also refuses an object that repeats a key, so a parser further up the
/// line and this one cannot disagree about which value counted.
struct Check<'a> {
    key: Option<String>,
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
                ApiError::bad_request("the request body is too deeply nested or too large")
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
        let cap = string_cap(self.key.as_deref());
        // Bytes bound characters, so only count characters when the byte length could exceed the cap.
        if v.len() > cap && v.chars().count() > cap {
            let k = self.key.as_deref();
            return Err(self.bad(too_big(
                "field_too_long",
                format!("{} is longer than {cap} characters", k.unwrap_or("a value")),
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
                    format!("{} has more than {cap} entries", k.unwrap_or("a list")),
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
                    "a field name is too long".into(),
                    None,
                    256,
                )));
            }
            if !seen.insert(k.clone()) {
                return Err(self.bad(
                    ApiError::bad_request(format!("{k} appears twice")).because("duplicate_field"),
                ));
            }
            map.next_value_seed(self.child(Some(k)))?;
        }
        Ok(())
    }
}

/// Rejects a JSON body with a string, list or nesting beyond the limits above, or a repeated key. Applied to every
/// `ApiJson` body before it is deserialised into its type.
pub fn check_json(bytes: &[u8]) -> ApiResult<()> {
    let (nodes, fail) = (std::cell::Cell::new(0), std::cell::RefCell::new(None));
    let mut de = serde_json::Deserializer::from_slice(bytes);
    let r = serde::de::DeserializeSeed::deserialize(
        Check {
            key: None,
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
    r.map_err(|e| ApiError::bad_request(format!("invalid JSON: {e}")).because("invalid_body"))
}

// ---- budgets ------------------------------------------------------------------------------------------------------

/// The slowest bucket (key operations) takes 15 minutes to refill; nothing idle for less is forgotten.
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
            // Forget buckets idle long enough to be full again.
            // The slowest bucket (key operations) takes 15 minutes to refill, so nothing younger is dropped.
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

fn limited(wait: u64) -> ApiError {
    ApiError::new(StatusCode::TOO_MANY_REQUESTS, "rate_limited", "slow down")
        .with("retry_after_secs", wait)
}

/// Writes (anything but GET, HEAD and OPTIONS) per principal: a paired player is the least trusted and gets the
/// tightest allowance, people and keys a roomier one that still stops a loop from writing thousands of rows a second.
pub fn admit_write(s: &AppState, p: &Principal) -> ApiResult<()> {
    let (rate, burst) = if p.kind == Kind::Device {
        (5.0, 20.0)
    } else {
        (40.0, 200.0)
    };
    s.budgets
        .admit(&format!("w\u{1f}{}", p.subject), rate, burst)
        .map_err(limited)?;
    // A person's keys share one allowance between them, kept apart from the person's own so a key cannot be used to
    // starve its maker.
    if let Some(o) = &p.owner {
        s.budgets
            .admit(&format!("wk\u{1f}{o}"), 40.0, 200.0)
            .map_err(limited)?;
    }
    Ok(())
}

/// A request that writes one row per target costs one extra token per ten targets, so a bulk call is paid for by the
/// rows it makes and not only by being one request.
pub fn charge_rows(s: &AppState, p: &Principal, rows: usize) -> ApiResult<()> {
    for _ in 0..(rows / 10).min(600) {
        admit_write(s, p)?;
    }
    Ok(())
}

/// Opening sockets, per principal: a connect and disconnect loop costs a broadcast to every viewer each time.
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

// ---- expensive requests -------------------------------------------------------------------------------------------

/// Permits for requests that cost a lot by nature (usage reports, timelines, previews): a few at once, the rest are
/// told to come back, instead of every worker being pinned by whoever asks most.
/// Heavy reads run on the same threads as everything else, so leave at least one core free.
pub fn heavy_permits() -> usize {
    std::thread::available_parallelism()
        .map_or(2, |n| n.get().saturating_sub(1))
        .clamp(1, 4)
}

/// One principal may hold only this many heavy permits at once, so a requester with a loop cannot take every permit
/// from everyone else.
pub const HEAVY_PER_PRINCIPAL: usize = 1;

/// Open user sockets one person may hold, across their own sessions and every API key they made. Lowered in tests
/// through `Config::max_user_sockets`.
pub const MAX_USER_SOCKETS: usize = 20;

fn busy() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "busy",
        "the server is busy with other large requests, try again shortly",
    )
}

/// A principal's slots: its own subject, plus (for an API key) its owner, so all keys of one person share that cap.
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

/// Holds a global permit and the caller's slot(s). Dropping it releases them, including on early returns and panics.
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
    let permit = match tokio::time::timeout(Duration::from_secs(3), semaphore.acquire()).await {
        Ok(Ok(permit)) => permit,
        _ => {
            release_slots(slots, &keys);
            return Err(busy());
        }
    };
    Ok(HeavyGuard {
        _permit: permit,
        slots,
        keys,
    })
}

/// Takes a heavy permit for `p`, refusing a principal that already has one before waiting on the global semaphore.
pub async fn heavy<'a>(s: &'a AppState, p: &Principal) -> ApiResult<HeavyGuard<'a>> {
    heavy_with(&s.heavy, &s.heavy_active, p).await
}

// ---- caps on how many rows exist ---------------------------------------------------------------------------------

/// Fails with 422 `quota_exceeded` when `count_sql` (a `SELECT COUNT(*)`) already reaches `max`.
pub async fn quota(
    s: &AppState,
    count_sql: &'static str,
    max: i64,
    what: &'static str,
) -> ApiResult<()> {
    let (n,): (i64,) = sqlx::query_as(count_sql).fetch_one(&s.db).await?;
    if n >= max {
        return Err(ApiError::unprocessable(
            "quota_exceeded",
            format!("this server already holds the maximum number of {what}"),
        )
        .with("what", what)
        .with("max", max));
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

// Finer caps alongside the global backstops: a busy space or one person must not fill a global cap for everyone.
pub const MAX_PLAYLISTS_PER_SPACE: i64 = 500;
pub const MAX_PLAYLIST_FOLDERS_PER_SPACE: i64 = 200;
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
        return Err(ApiError::unprocessable(
            "quota_exceeded",
            format!("{owner} already holds the maximum number of {what}"),
        )
        .with("what", what)
        .with("max", max));
    }
    Ok(())
}

/// Per-space cap, checked in addition to the global `quota`. An org admin is subject only to the global backstop.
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

/// Per-person cap on rows the person created or claimed. Applies to org admins too. A key's rows belong to its
/// owner, so making another key does not give someone else's allowance.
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

// ---- retention ---------------------------------------------------------------------------------------------------

const EVENTS_PER_SCREEN: i64 = 500;
const EVENT_DAYS: i64 = 90;
const NOTICE_DAYS: i64 = 30;
const NOTICES_PER_PERSON: i64 = 200;
const EXPIRED_KEY_DAYS: i64 = 30;

/// Rows removed per statement: small enough that a sweep never holds SQLite's write lock for a long time.
const SWEEP_BATCH: i64 = 2000;
const SWEEP_INTERVAL: Duration = Duration::from_secs(600);

fn days_ago(d: i64) -> String {
    (chrono::Utc::now() - chrono::Duration::days(d))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Runs one bounded delete until fewer than a batch's worth of rows are left, yielding between batches so writers
/// can get the lock. The query is rebuilt each time because `execute` consumes its arguments.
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

/// Retention for every table that only grows: activity events, notices, expired keys, the audit log.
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

/// Runs `sweep` ten minutes after start and every ten minutes after that.
pub async fn run(s: AppState) {
    loop {
        tokio::time::sleep(SWEEP_INTERVAL).await;
        if let Err(e) = sweep(&s).await {
            tracing::warn!("retention sweep failed: {e}");
        }
    }
}

/// Seconds since the epoch of `now()`, for tests of retention.
pub fn _now() -> String {
    now()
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
    }

    #[test]
    fn idle_buckets_are_forgotten() {
        let b = Budgets::default();
        for i in 0..20_100 {
            let _ = b.admit(&format!("k{i}"), 1000.0, 1.0);
        }
        for (_, (_, at)) in b.map.lock().iter_mut() {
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
            token_exp: None,
            owner: owner.map(str::to_string),
            guest_screen_id: None,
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
