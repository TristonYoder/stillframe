//! API keys for control surfaces. A key never exceeds what its creator held when minted.

use std::time::{Duration, Instant};

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use chrono::{DateTime, Duration as Days, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::FromRow;

use crate::{
    access, audit,
    auth::{generate_key, Kind, Principal, SpaceRole},
    error::{ApiError, ApiJson, ApiResult},
    state::AppState,
    util::{clean_name, new_id, now, sha256_hex},
};

/// Default key lifetime. Only org admins can mint keys that never expire.
/// Non-admins can't request expiry more than two years out.
const DEFAULT_LIFETIME_DAYS: i64 = 365;
const MAX_LIFETIME_DAYS: i64 = 730;
/// Active keys one person may hold.
pub const MAX_KEYS_PER_PERSON: i64 = 25;
/// Rows one person's keys may take, expired ones included. Minting past it drops their oldest
/// expired keys, so the list stays bounded however fast someone mints short-lived keys.
pub const MAX_KEY_ROWS_PER_PERSON: i64 = 100;
/// `GET /v1/api-keys` leaves out keys that expired longer ago than this, unless asked.
const LISTED_EXPIRED_HOURS: i64 = 24;

/// Per-person window for wrong-code attempts. `CLAIM_MAX_PER_PERSON` caps attempts.
/// Per-person limits avoid letting one account deny everyone else.
const CLAIM_WINDOW: Duration = Duration::from_secs(15 * 60);
const CLAIM_MAX_PER_PERSON: u32 = 8;

/// Key role: space role in chosen spaces, org admin, or metrics-only `monitor`.
#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum KeyRole {
    Operator,
    Editor,
    Admin,
    Monitor,
}

#[derive(Deserialize)]
pub struct KeyInput {
    name: String,
    /// `operator`, `editor` (default), `admin`, or `monitor`. `monitor` requires org admin.
    role: Option<KeyRole>,
    /// Spaces the key acts in. Absent means every space the creator holds it in.
    /// Org admins with no list get all spaces, including ones made later.
    space_ids: Option<Vec<String>>,
    /// Also pair screens into its spaces. Needs admin of each of them.
    #[serde(default)]
    pairing: bool,
    /// Default: one year from now.
    expires_at: Option<DateTime<Utc>>,
    /// No expiry. Org admins only.
    #[serde(default)]
    never: bool,
}

#[derive(Serialize, FromRow, Clone)]
pub struct ApiKey {
    pub id: String,
    pub name: String,
    pub role: String,
    /// Null: every space.
    #[sqlx(skip)]
    pub space_ids: Option<Vec<String>>,
    #[serde(skip)]
    space_ids_json: Option<String>,
    pub created_by: String,
    pub created_by_name: Option<String>,
    pub created_at: String,
    pub expires_at: Option<String>,
    pub last_used_at: Option<String>,
    /// May pair screens into its spaces, and unpair those it paired.
    pub pairing: bool,
}

const COLUMNS: &str = "id, name, role, pairing, space_ids AS space_ids_json, created_by, created_by_name, created_at, expires_at, last_used_at";

impl ApiKey {
    fn parse(mut self) -> Self {
        self.space_ids = self
            .space_ids_json
            .as_deref()
            .and_then(|j| serde_json::from_str(j).ok());
        self
    }
}

/// Only a signed-in person or bootstrap token mints and manages keys. Keys can't mint keys.
fn require_person(p: &Principal) -> ApiResult<()> {
    if matches!(p.kind, Kind::Device | Kind::ApiKey) {
        Err(ApiError::forbidden())
    } else {
        Ok(())
    }
}

fn iso(t: DateTime<Utc>) -> String {
    crate::util::stamp(t)
}

/// Returns expiry within caller limits, or default. `capped` applies two-year limit to all.
/// `capped` is used when an unauthenticated requester started a device-code request.
fn expiry_for(
    p: &Principal,
    expires_at: Option<DateTime<Utc>>,
    never: bool,
    capped: bool,
) -> ApiResult<Option<String>> {
    if never {
        if !p.is_org_admin() {
            return Err(ApiError::forbidden());
        }
        return Ok(None);
    }
    let now = Utc::now();
    match expires_at {
        None => Ok(Some(iso(now + Days::days(DEFAULT_LIFETIME_DAYS)))),
        Some(e) if e <= now => Err(ApiError::unprocessable(
            "invalid_expiry",
            "The expiry time has passed. Pick a later date.",
        )
        .because("in_the_past")),
        Some(e) if e < now + Days::minutes(5) => Err(ApiError::unprocessable(
            "invalid_expiry",
            "The expiry is too soon. Pick a time at least five minutes away.",
        )
        .because("too_soon")),
        Some(e) if (capped || !p.is_org_admin()) && e > now + Days::days(MAX_LIFETIME_DAYS) => {
            Err(ApiError::unprocessable(
                "invalid_expiry",
                "The expiry is more than two years away. Pick an earlier date.",
            )
            .because("too_far")
            .with("max_days", MAX_LIFETIME_DAYS))
        }
        Some(e) => Ok(Some(iso(e))),
    }
}

/// Approved key request. No key token exists until hand-over.
#[derive(Serialize, Deserialize, Clone)]
pub struct Grant {
    pub name: String,
    pub role: String,
    pub space_ids: Option<Vec<String>>,
    pub expires_at: Option<String>,
    pub created_by: String,
    pub created_by_name: Option<String>,
    pub client_name: Option<String>,
    #[serde(default)]
    pub pairing: bool,
}

/// Validates `p`. `via_claim` applies expiry limits.
/// Claims name currently existing spaces. Admin keys for every space are refused.
async fn plan(
    conn: &mut sqlx::SqliteConnection,
    p: &Principal,
    input: &KeyInput,
    via_claim: bool,
) -> ApiResult<Grant> {
    require_person(p)?;
    let name = clean_name(&input.name)?;
    if name.chars().count() > 80 {
        return Err(
            ApiError::bad_request("That name is too long. Use a shorter one.")
                .because("name_too_long"),
        );
    }
    let expires_at = expiry_for(p, input.expires_at, input.never, via_claim)?;
    let wanted_role = input.role.unwrap_or(KeyRole::Editor);
    // Keys are credentials that outlive sessions. No one gets an unlimited supply.
    let held: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM api_keys WHERE created_by = ? AND (expires_at IS NULL OR expires_at > ?)").bind(&p.subject).bind(now()).fetch_one(&mut *conn).await?;
    if held >= MAX_KEYS_PER_PERSON {
        return Err(ApiError::unprocessable(
            "too_many_keys",
            "You have the most API keys allowed. Revoke one and try again.",
        )
        .with("max", MAX_KEYS_PER_PERSON));
    }
    if input.pairing && wanted_role == KeyRole::Monitor {
        return Err(ApiError::unprocessable(
            "monitor_cannot_pair",
            "A monitor key only reads status. Pick another role to let it pair screens.",
        ));
    }
    let grant = |role: &str, space_ids: Option<Vec<String>>| Grant {
        name: name.clone(),
        role: role.to_string(),
        space_ids,
        expires_at: expires_at.clone(),
        created_by: p.subject.clone(),
        created_by_name: p.display_name.clone(),
        client_name: None,
        pairing: input.pairing,
    };
    if wanted_role == KeyRole::Monitor {
        p.require_admin()?;
        return Ok(grant("monitor", None));
    }
    let role = match wanted_role {
        KeyRole::Operator => SpaceRole::Operator,
        KeyRole::Editor => SpaceRole::Editor,
        _ => SpaceRole::Admin,
    };
    let all_spaces: Vec<String> = sqlx::query_scalar("SELECT id FROM spaces ORDER BY id")
        .fetch_all(&mut *conn)
        .await?;
    let space_ids: Option<Vec<String>> = match &input.space_ids {
        Some(ids) => {
            let mut ids = ids.clone();
            ids.sort();
            ids.dedup();
            if let Some(bad) = ids.iter().find(|s| !all_spaces.contains(s)) {
                return Err(crate::reach::unknown_space(bad));
            }
            if let Some(bad) = access::spaces_not_held(p, role, &ids) {
                return Err(ApiError::unprocessable(
                    "space_not_held",
                    format!("You don't have the {} role in that space. Pick another space or ask an admin.", role.as_str()),
                )
                .with("space", bad));
            }
            Some(ids)
        }
        // An org admin's default key follows every space, including ones made later.
        None if p.is_org_admin() => None,
        None => Some(
            all_spaces
                .iter()
                .filter(|s| p.role_in(s).is_some_and(|r| r >= role))
                .cloned()
                .collect(),
        ),
    };
    // Claims name currently existing spaces. Admin keys for every space are refused.
    let space_ids = match space_ids {
        None if via_claim => Some(all_spaces.clone()),
        other => other,
    };
    if space_ids.as_ref().is_some_and(Vec::is_empty) {
        return Err(ApiError::unprocessable(
            "no_spaces",
            format!(
                "You have no space with the {} role. Ask an admin to add you to one.",
                role.as_str()
            ),
        ));
    }
    // Pairing is an admin's right, so only an admin of every space the key reaches may pass it on.
    if input.pairing {
        let reached = space_ids.as_ref().unwrap_or(&all_spaces);
        if let Some(bad) = access::spaces_not_held(p, SpaceRole::Admin, reached) {
            return Err(ApiError::unprocessable(
                "pairing_needs_admin",
                "Only an admin of a space can let a key pair screens into it.",
            )
            .with("space", bad));
        }
    }
    Ok(grant(role.as_str(), space_ids))
}

/// Inserts a key row for a grant, first dropping the creator's oldest expired keys past
/// `MAX_KEY_ROWS_PER_PERSON`. Only the token's SHA-256 hash is stored.
pub async fn insert_key(
    ex: &mut sqlx::SqliteConnection,
    id: &str,
    token: &str,
    g: &Grant,
) -> Result<(), sqlx::Error> {
    // Live keys are capped well below the row cap, so expired ones alone make the room.
    sqlx::query(
        "DELETE FROM api_keys WHERE id IN (SELECT id FROM api_keys
           WHERE created_by = ?1 AND expires_at IS NOT NULL AND expires_at <= ?2
           ORDER BY expires_at DESC, id LIMIT -1 OFFSET MAX(0, ?3 - 1 - (SELECT COUNT(*) FROM api_keys
             WHERE created_by = ?1 AND (expires_at IS NULL OR expires_at > ?2))))",
    )
    .bind(&g.created_by)
    .bind(now())
    .bind(MAX_KEY_ROWS_PER_PERSON)
    .execute(&mut *ex)
    .await?;
    sqlx::query(
        "INSERT INTO api_keys (id, name, token_hash, role, space_ids, created_by, created_by_name, created_at, expires_at, pairing) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(&g.name)
    .bind(sha256_hex(token.as_bytes()))
    .bind(&g.role)
    .bind(g.space_ids.as_ref().and_then(|t| serde_json::to_string(t).ok()))
    .bind(&g.created_by)
    .bind(&g.created_by_name)
    .bind(now())
    .bind(&g.expires_at)
    .bind(g.pairing)
    .execute(&mut *ex)
    .await?;
    Ok(())
}

/// Whether a key's rights exceed what `holder` holds: a monitor key or an admin key for every
/// space whose creator is no longer an org admin, a key for every space whose creator has no org
/// role covering it, or a key for listed spaces where the creator lacks its role in one that
/// still exists. A key that grants nothing (an unknown role or unreadable list) never exceeds.
pub(crate) fn exceeds_holder(
    holder: &Principal,
    role: &str,
    space_ids: Option<&str>,
    spaces: &[String],
) -> bool {
    if role == "monitor" {
        return !holder.is_org_admin();
    }
    let Some(role) = SpaceRole::parse(role) else {
        return false;
    };
    match space_ids {
        // Every space, including later ones: only an org role reaches those.
        None => match role {
            SpaceRole::Admin => !holder.is_org_admin(),
            _ => holder.org_role.is_none(),
        },
        Some(json) => {
            let Ok(listed) = serde_json::from_str::<Vec<String>>(json) else {
                return false;
            };
            listed
                .iter()
                .filter(|s| spaces.contains(s))
                .any(|s| holder.role_in(s).is_none_or(|r| r < role))
        }
    }
}

/// Validates, mints, and returns the key with its token. The token is shown once.
async fn mint(s: &AppState, p: &Principal, input: &KeyInput) -> ApiResult<(ApiKey, String)> {
    // Hold `key_gate` across `plan` and insert. `plan` checks the per-person cap.
    reserve(s, "keyops", &p.subject, KEY_OPS_MAX_PER_PERSON)?;
    let _gate = s.key_gate.lock().await;
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    crate::auth::require_fresh_user_conn(&mut tx, p).await?;
    crate::auth::require_fresh_key_conn(&mut tx, p).await?;
    let grant = plan(&mut tx, p, input, false).await?;
    if input.never {
        crate::auth::require_fresh_org_admin_conn(&mut tx, s, p).await?;
    }
    // Recompute caller's effective role from DB before granting.
    match (grant.role.as_str(), &grant.space_ids) {
        (r, Some(ids)) if r == "admin" || r == "editor" || r == "operator" => {
            let min = crate::auth::SpaceRole::parse(r).unwrap_or(crate::auth::SpaceRole::Admin);
            for sid in ids {
                crate::auth::require_fresh_space_role_conn(&mut tx, s, p, sid, min).await?;
            }
        }
        (r, None) if r == "admin" || r == "monitor" => {
            crate::auth::require_fresh_org_admin_conn(&mut tx, s, p).await?;
        }
        _ => {
            if p.is_org_admin() {
                crate::auth::require_fresh_org_admin_conn(&mut tx, s, p).await?;
            }
        }
    }
    let id = new_id();
    let token = generate_key();
    insert_key(&mut tx, &id, &token, &grant).await?;
    tx.commit().await?;
    audit::record(s, Some(p), "api_key.created", Some(&id), json!({ "name": grant.name, "role": grant.role, "space_ids": grant.space_ids, "pairing": grant.pairing, "expires_at": grant.expires_at, "via": "direct" })).await;
    Ok((fetch(s, &id).await?, token))
}

async fn fetch(s: &AppState, id: &str) -> ApiResult<ApiKey> {
    let key: Option<ApiKey> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM api_keys WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(&s.db)
    .await?;
    Ok(key
        .ok_or_else(|| ApiError::missing(crate::error::missing::KEY))?
        .parse())
}

pub async fn create(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<KeyInput>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let (key, token) = mint(&s, &p, &input).await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "key": key, "token": token })),
    ))
}

#[derive(Deserialize, Default)]
pub struct ListQuery {
    /// Also list keys that expired more than a day ago (kept for 30 days).
    #[serde(default)]
    include_expired: bool,
}

/// Org admins see every key. Everyone else sees their own. Keys that expired more than a day ago
/// are left out unless `include_expired=true`.
pub async fn list(
    State(s): State<AppState>,
    p: Principal,
    crate::error::ApiQuery(q): crate::error::ApiQuery<ListQuery>,
) -> ApiResult<Json<Vec<ApiKey>>> {
    require_person(&p)?;
    let since = crate::util::stamp(Utc::now() - Days::hours(LISTED_EXPIRED_HOURS));
    let rows: Vec<ApiKey> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM api_keys WHERE (?1 OR created_by = ?2)
           AND (?3 OR expires_at IS NULL OR expires_at > ?4)
         ORDER BY created_at DESC, id"
    )))
    .bind(p.is_org_admin())
    .bind(&p.subject)
    .bind(q.include_expired)
    .bind(since)
    .fetch_all(&s.db)
    .await?;
    Ok(Json(rows.into_iter().map(ApiKey::parse).collect()))
}

/// Key the caller may manage. Org admins can manage any. Others only their own.
async fn manageable(s: &AppState, p: &Principal, id: &str) -> ApiResult<ApiKey> {
    require_person(p)?;
    let key = fetch(s, id).await?;
    if !p.is_org_admin() && key.created_by != p.subject {
        return Err(ApiError::missing(crate::error::missing::KEY));
    }
    Ok(key)
}

/// Revokes a key. Open sockets close at once. The next request is refused.
pub async fn delete(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let key = manageable(&s, &p, &id).await?;
    reserve(&s, "keyops", &p.subject, KEY_OPS_MAX_PER_PERSON)?;
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    crate::auth::require_fresh_key_conn(&mut tx, &p).await?;
    if p.kind == crate::auth::Kind::User {
        crate::auth::require_fresh_user_conn(&mut tx, &p).await?;
    }
    if p.is_org_admin() {
        match crate::auth::require_fresh_org_admin_conn(&mut tx, &s, &p).await {
            Ok(()) => {}
            Err(e) if e.reason == Some("access_changed") && key.created_by == p.subject => {}
            Err(e) => return Err(e),
        }
    }
    sqlx::query("DELETE FROM api_keys WHERE id = ?")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    s.hub.close_subject(&format!("apikey:{id}"));
    s.touched.lock().remove(&format!("apikey:{id}"));
    audit::record(
        &s,
        Some(&p),
        "api_key.revoked",
        Some(&id),
        json!({ "name": key.name, "created_by": key.created_by }),
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

/// Whether `p` still holds the key's role everywhere it applies. Org admins always do.
/// Keys for every space and monitor keys can only be renewed by org admins.
fn still_holds(p: &Principal, key: &ApiKey) -> bool {
    if p.is_org_admin() {
        return true;
    }
    let (Some(need), Some(spaces)) = (SpaceRole::parse(&key.role), &key.space_ids) else {
        return false;
    };
    access::spaces_not_held(p, need, spaces).is_none()
}

#[derive(Deserialize, Default)]
pub struct RenewInput {
    expires_at: Option<DateTime<Utc>>,
    #[serde(default)]
    never: bool,
}

/// Sets a new expiry, defaulting to one year from now, without changing the token.
pub async fn renew(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> ApiResult<Json<ApiKey>> {
    let input: RenewInput = if body.iter().all(u8::is_ascii_whitespace) {
        RenewInput::default()
    } else {
        serde_json::from_slice(&body).map_err(|e| {
            ApiError::bad_request(format!(
                "The server couldn't read the request. Try again. ({e})"
            ))
            .because("invalid_body")
        })?
    };
    let key = manageable(&s, &p, &id).await?;
    reserve(&s, "keyops", &p.subject, KEY_OPS_MAX_PER_PERSON)?;
    // Renewal re-checks rights. Users removed from a space can't keep keys alive.
    if !still_holds(&p, &key) {
        return Err(ApiError::forbidden().because("rights_lost"));
    }
    let expires_at = expiry_for(&p, input.expires_at, input.never, false)?;
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    crate::auth::require_fresh_key_conn(&mut tx, &p).await?;
    if input.never || p.is_org_admin() {
        crate::auth::require_fresh_org_admin_conn(&mut tx, &s, &p).await?;
    } else if p.kind == crate::auth::Kind::User {
        crate::auth::require_fresh_user_conn(&mut tx, &p).await?;
    }
    sqlx::query("UPDATE api_keys SET expires_at = ? WHERE id = ?")
        .bind(&expires_at)
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    audit::record(
        &s,
        Some(&p),
        "api_key.renewed",
        Some(&id),
        json!({ "name": key.name, "was": key.expires_at, "expires_at": expires_at }),
    )
    .await;
    Ok(Json(fetch(&s, &id).await?))
}

#[derive(Deserialize)]
pub struct ClaimInput {
    /// What the surface displays (`user_code` of RFC 8628). Case, dashes, and spaces don't matter.
    user_code: String,
    #[serde(flatten)]
    key: KeyInput,
}

pub fn normalize_code(code: &str) -> String {
    code.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// Takes one attempt. Correct guesses are returned with `release_attempt`.
/// Checks and counts under one lock. Concurrent attempts can't bypass it.
pub(super) fn reserve_attempt(s: &AppState, kind: &str, person: &str) -> ApiResult<()> {
    reserve(s, kind, person, CLAIM_MAX_PER_PERSON)
}

/// Per-person preview rate limit. Previewing can't write audit logs or hammer the database.
const PREVIEW_MAX_PER_PERSON: u32 = 30;

/// Creating, renewing, and revoking keys each write audit rows. Per-person rate limit.
const KEY_OPS_MAX_PER_PERSON: u32 = 60;

/// Budget keys separate kind and subject with a separator kinds can't contain.
fn budget_key(kind: &str, subject: &str) -> String {
    format!("{kind}\u{1f}{subject}")
}

pub(super) fn reserve(s: &AppState, kind: &str, person: &str, max: u32) -> ApiResult<()> {
    let mut map = s.claim_failures.lock();
    map.retain(|_, (_, since)| since.elapsed() <= CLAIM_WINDOW);
    let e = map
        .entry(budget_key(kind, person))
        .or_insert((0, Instant::now()));
    if e.0 >= max {
        let wait = CLAIM_WINDOW.saturating_sub(e.1.elapsed()).as_secs() + 1;
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_attempts",
            "Too many wrong codes. Wait a few minutes and try again.",
        )
        .with("retry_after_secs", wait));
    }
    e.0 += 1;
    if e.0 == max {
        tracing::warn!(target: "audit", person, "code guessing lockout: too many attempts");
    }
    Ok(())
}

pub(super) fn release_attempt(s: &AppState, kind: &str, person: &str) {
    if let Some(e) = s.claim_failures.lock().get_mut(&budget_key(kind, person)) {
        e.0 = e.0.saturating_sub(1);
    }
}

#[derive(sqlx::FromRow)]
struct Pending {
    id: String,
    client_name: Option<String>,
    user_agent: Option<String>,
    requester_ip: Option<String>,
    created_at: String,
    expires_at: String,
}

/// Finds an unclaimed, unexpired request for a code. A miss counts against the person.
async fn find_pending(s: &AppState, p: &Principal, user_code: &str) -> ApiResult<Pending> {
    reserve_attempt(s, "guess", &p.subject)?;
    let code = normalize_code(user_code);
    let pending: Option<Pending> = sqlx::query_as(
        "SELECT id, client_name, user_agent, requester_ip, created_at, expires_at FROM device_authorizations \
         WHERE user_code = ? AND expires_at > ? AND grant_json IS NULL ORDER BY created_at DESC LIMIT 1",
    )
    .bind(&code)
    .bind(now())
    .fetch_optional(&s.db)
    .await?;
    match pending {
        Some(found) => {
            release_attempt(s, "guess", &p.subject);
            Ok(found)
        }
        None => {
            audit::record(
                s,
                Some(p),
                "api_key.claim_failed",
                None,
                json!({ "reason": "unknown_or_expired_code" }),
            )
            .await;
            Err(ApiError::new(
                StatusCode::NOT_FOUND,
                "pairing_not_found",
                "That code isn't valid or has expired. Get a new code and try again.",
            ))
        }
    }
}

#[derive(Deserialize)]
pub struct PreviewQuery {
    user_code: String,
}

/// Requester info helps confirm the device. Client fields are unverified.
/// A wrong code counts as a failed attempt.
pub async fn claim_preview(
    State(s): State<AppState>,
    p: Principal,
    crate::error::ApiQuery(q): crate::error::ApiQuery<PreviewQuery>,
) -> ApiResult<Json<Value>> {
    require_person(&p)?;
    reserve(&s, "preview", &p.subject, PREVIEW_MAX_PER_PERSON)?;
    let pending = find_pending(&s, &p, &q.user_code).await?;
    // Logged once per code. Probing can't write the audit log without limit.
    audit::record_once(
        &s,
        &p,
        "api_key.previewed",
        &pending.id,
        json!({ "client_name": pending.client_name, "requester_ip": pending.requester_ip }),
    )
    .await;
    Ok(Json(json!({
        "client_name": pending.client_name,
        "user_agent": pending.user_agent,
        "requester_ip": pending.requester_ip,
        "requested_at": pending.created_at,
        "expires_at": pending.expires_at,
    })))
}

/// Records approval. No token is stored. The surface polls to claim it.
/// The key is minted at that poll. The approver never sees it.
pub async fn claim(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<ClaimInput>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_person(&p)?;
    // Admin, monitor, and never-expiring keys require direct, authenticated creation.
    if input.key.never || matches!(input.key.role, Some(KeyRole::Admin | KeyRole::Monitor)) {
        return Err(ApiError::unprocessable(
            "not_via_code",
            "A device code can't create that kind of key. Create it in Studio instead.",
        )
        .because("direct_create_only"));
    }
    // Approving a code creates a key. It uses the creation budget and isn't refunded.
    reserve(&s, "keyops", &p.subject, KEY_OPS_MAX_PER_PERSON)?;
    let pending = find_pending(&s, &p, &input.user_code).await?;
    // The connection goes back to the pool before the write below takes one.
    let mut grant = plan(&mut *s.db.acquire().await?, &p, &input.key, true).await?;
    grant.client_name = pending.client_name.clone();
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    crate::auth::require_fresh_user_conn(&mut tx, &p).await?;
    crate::auth::require_fresh_key_conn(&mut tx, &p).await?;
    match (grant.role.as_str(), &grant.space_ids) {
        (r, Some(ids)) if r == "admin" || r == "editor" || r == "operator" => {
            let min = crate::auth::SpaceRole::parse(r).unwrap_or(crate::auth::SpaceRole::Admin);
            for sid in ids {
                crate::auth::require_fresh_space_role_conn(&mut tx, &s, &p, sid, min).await?;
            }
        }
        (r, None) if r == "admin" || r == "monitor" => {
            crate::auth::require_fresh_org_admin_conn(&mut tx, &s, &p).await?;
        }
        _ => {
            if p.is_org_admin() {
                crate::auth::require_fresh_org_admin_conn(&mut tx, &s, &p).await?;
            }
        }
    }
    let res = sqlx::query("UPDATE device_authorizations SET grant_json = ?, approved_at = ? WHERE id = ? AND grant_json IS NULL")
        .bind(serde_json::to_string(&grant)?)
        .bind(now())
        .bind(&pending.id)
        .execute(&mut *tx)
        .await?;
    if res.rows_affected() == 0 {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "pairing_not_found",
            "That code isn't valid or has expired. Get a new code and try again.",
        ));
    }
    tx.commit().await?;
    audit::record(&s, Some(&p), "api_key.approved", Some(&pending.id), json!({ "name": grant.name, "role": grant.role, "space_ids": grant.space_ids, "expires_at": grant.expires_at, "client_name": grant.client_name, "requester_ip": pending.requester_ip })).await;
    Ok((
        StatusCode::CREATED,
        Json(
            json!({ "grant": { "name": grant.name, "role": grant.role, "space_ids": grant.space_ids, "expires_at": grant.expires_at, "client_name": grant.client_name } }),
        ),
    ))
}

#[derive(Deserialize)]
pub struct AuditQuery {
    limit: Option<i64>,
    action: Option<String>,
}

/// Org admins read the audit log, newest first.
pub async fn audit_log(
    State(s): State<AppState>,
    p: Principal,
    crate::error::ApiQuery(q): crate::error::ApiQuery<AuditQuery>,
) -> ApiResult<Json<Vec<Value>>> {
    p.require_admin()?;
    let mut conn = s.db.acquire().await?;
    crate::auth::require_fresh_org_admin_conn(&mut conn, &s, &p).await?;
    #[derive(FromRow)]
    struct Row {
        id: String,
        at: String,
        actor: Option<String>,
        actor_name: Option<String>,
        action: String,
        target: Option<String>,
        detail: String,
    }
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT id, at, actor, actor_name, action, target, detail FROM audit_log WHERE (?1 IS NULL OR action = ?1) ORDER BY at DESC, rowid DESC LIMIT ?2",
    )
    .bind(&q.action)
    .bind(q.limit.unwrap_or(100).clamp(1, 1000))
    .fetch_all(&mut *conn)
    .await?;
    Ok(Json(
        rows.into_iter()
            .map(|r| json!({ "id": r.id, "at": r.at, "actor": r.actor, "actor_name": r.actor_name, "action": r.action, "target": r.target, "detail": serde_json::from_str::<Value>(&r.detail).unwrap_or_else(|_| json!({})) }))
            .collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::budget_key;

    #[test]
    fn budgets_of_different_kinds_never_share_a_key() {
        // A subject that imitates another kind's key spends nothing of anyone else's.
        assert_ne!(
            budget_key("guess", "pairing\u{1f}u-lobby"),
            budget_key("pairing", "u-lobby")
        );
        assert_ne!(
            budget_key("guess", "preview:u-view"),
            budget_key("preview", "u-view")
        );
        assert_eq!(budget_key("guess", "u1"), budget_key("guess", "u1"));
    }
}
