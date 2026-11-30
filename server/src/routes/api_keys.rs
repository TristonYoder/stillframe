//! API keys for control surfaces. A key is minted by a signed-in person, directly or by claiming a code that
//! the surface displayed (RFC 8628, see `device_auth`). It never exceeds what its creator held when it was minted.

use std::time::{Duration, Instant};

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use chrono::{DateTime, Duration as Days, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::FromRow;

use crate::{
    audit,
    auth::{generate_key, Kind, Principal, Role},
    error::{ApiError, ApiJson, ApiResult},
    state::AppState,
    util::{new_id, now, sha256_hex},
};

/// A key lasts a year unless told otherwise; only server admins may mint one that never expires, and others
/// may not ask for more than two years.
const DEFAULT_LIFETIME_DAYS: i64 = 365;
const MAX_LIFETIME_DAYS: i64 = 730;
/// Active keys one person may hold.
pub const MAX_KEYS_PER_PERSON: i64 = 25;

/// Wrong codes allowed per person per window. Only signed-in people can guess, so the limit is per person; a
/// global lockout would let one account deny everyone else (and ~200 pending codes in a 34-bit space make a
/// few guesses per account worthless).
const CLAIM_WINDOW: Duration = Duration::from_secs(15 * 60);
const CLAIM_MAX_PER_PERSON: u32 = 8;

/// What a key may be: team roles, server admin, or a `monitor` that can read metrics and nothing else.
#[derive(Deserialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum KeyRole {
    Viewer,
    Editor,
    Admin,
    Monitor,
}

#[derive(Deserialize)]
pub struct KeyInput {
    name: String,
    /// viewer, editor (default), admin or monitor (admin and monitor: server admins only).
    role: Option<KeyRole>,
    /// Teams the key acts for. Absent: every team the creator holds the role in (all teams for a server admin).
    team_ids: Option<Vec<String>>,
    /// Default: one year from now.
    expires_at: Option<DateTime<Utc>>,
    /// No expiry. Server admins only.
    #[serde(default)]
    never: bool,
}

#[derive(Serialize, FromRow, Clone)]
pub struct ApiKey {
    pub id: String,
    pub name: String,
    pub role: String,
    #[sqlx(skip)]
    pub team_ids: Option<Vec<String>>,
    #[serde(skip)]
    team_ids_json: Option<String>,
    pub created_by: String,
    pub created_by_name: Option<String>,
    pub created_at: String,
    pub expires_at: Option<String>,
    pub last_used_at: Option<String>,
}

const COLUMNS: &str = "id, name, role, team_ids AS team_ids_json, created_by, created_by_name, created_at, expires_at, last_used_at";

impl ApiKey {
    fn parse(mut self) -> Self {
        self.team_ids = self
            .team_ids_json
            .as_deref()
            .and_then(|j| serde_json::from_str(j).ok());
        self
    }
}

/// Only a signed-in person (or the bootstrap token) mints and manages keys. A key can't mint more keys.
fn require_person(p: &Principal) -> ApiResult<()> {
    if matches!(p.kind, Kind::Device | Kind::ApiKey) {
        Err(ApiError::forbidden())
    } else {
        Ok(())
    }
}

fn role_name(r: Role) -> &'static str {
    match r {
        Role::Viewer => "viewer",
        Role::Editor => "editor",
        Role::Admin => "admin",
    }
}

fn iso(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

/// The expiry to store: the requested one within the caller's limits, or the default.
/// `capped`: apply the two-year limit to everyone (the device-code path, where an unauthenticated requester started
/// the request), not only to non-admins.
fn expiry_for(
    p: &Principal,
    expires_at: Option<DateTime<Utc>>,
    never: bool,
    capped: bool,
) -> ApiResult<Option<String>> {
    if never {
        if !p.server_admin {
            return Err(ApiError::forbidden());
        }
        return Ok(None);
    }
    let now = Utc::now();
    match expires_at {
        None => Ok(Some(iso(now + Days::days(DEFAULT_LIFETIME_DAYS)))),
        Some(e) if e <= now => Err(ApiError::unprocessable(
            "invalid_expiry",
            "expires_at must be in the future",
        )
        .because("in_the_past")),
        Some(e) if e < now + Days::minutes(5) => Err(ApiError::unprocessable(
            "invalid_expiry",
            "expires_at must be at least five minutes away",
        )
        .because("too_soon")),
        Some(e) if (capped || !p.server_admin) && e > now + Days::days(MAX_LIFETIME_DAYS) => Err(
            ApiError::unprocessable("invalid_expiry", "expires_at is more than two years away")
                .because("too_far")
                .with("max_days", MAX_LIFETIME_DAYS),
        ),
        Some(e) => Ok(Some(iso(e))),
    }
}

/// What a person approved: validated against what they hold, stored with a pending device code (or minted at once
/// for a direct create). The key itself is generated only when it is handed over.
#[derive(Serialize, Deserialize, Clone)]
pub struct Grant {
    pub name: String,
    pub role: String,
    pub team_ids: Option<Vec<String>>,
    pub expires_at: Option<String>,
    pub created_by: String,
    pub created_by_name: Option<String>,
    pub client_name: Option<String>,
}

/// Validates the request against what `p` holds.
/// `via_claim`: the request came through a device code. There an approving server admin gets an explicit list of the
/// teams that exist now (not "every team, including later ones") and the expiry limit applies to them too.
async fn plan(s: &AppState, p: &Principal, input: &KeyInput, via_claim: bool) -> ApiResult<Grant> {
    require_person(p)?;
    let name = input.name.trim();
    if name.is_empty() {
        return Err(ApiError::bad_request("name must not be empty").because("name_empty"));
    }
    if name.chars().count() > 80 {
        return Err(ApiError::bad_request("name is too long").because("name_too_long"));
    }
    let expires_at = expiry_for(p, input.expires_at, input.never, via_claim)?;
    let wanted_role = input.role.unwrap_or(KeyRole::Editor);
    // Keys are credentials that outlive sessions: no one gets an unlimited supply.
    let (held,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM api_keys WHERE created_by = ? AND (expires_at IS NULL OR expires_at > ?)").bind(&p.subject).bind(now()).fetch_one(&s.db).await?;
    if held >= MAX_KEYS_PER_PERSON {
        return Err(ApiError::unprocessable(
            "too_many_keys",
            "you already hold the maximum number of API keys, revoke one first",
        )
        .with("max", MAX_KEYS_PER_PERSON));
    }
    if wanted_role == KeyRole::Monitor {
        if !p.server_admin {
            return Err(ApiError::forbidden());
        }
        return Ok(Grant {
            name: name.to_string(),
            role: "monitor".into(),
            team_ids: None,
            expires_at,
            created_by: p.subject.clone(),
            created_by_name: p.display_name.clone(),
            client_name: None,
        });
    }
    let role = match wanted_role {
        KeyRole::Viewer => Role::Viewer,
        KeyRole::Editor => Role::Editor,
        _ => Role::Admin,
    };
    let all_teams: Vec<(String,)> = sqlx::query_as("SELECT id FROM teams ORDER BY id")
        .fetch_all(&s.db)
        .await?;
    let known = |id: &str| all_teams.iter().any(|(t,)| t == id);
    let team_ids: Option<Vec<String>> = if role == Role::Admin {
        if !p.server_admin {
            return Err(ApiError::forbidden());
        }
        None
    } else {
        match &input.team_ids {
            Some(ids) => {
                let mut ids = ids.clone();
                ids.sort();
                ids.dedup();
                if let Some(bad) = ids.iter().find(|t| !known(t)) {
                    return Err(
                        ApiError::unprocessable("invalid_team", "team does not exist")
                            .with("team", bad),
                    );
                }
                if let Some(bad) = ids.iter().find(|t| p.role_in(t).is_none_or(|r| r < role)) {
                    return Err(ApiError::unprocessable(
                        "team_not_held",
                        format!("you do not hold the {} role in that team", role_name(role)),
                    )
                    .with("team", bad));
                }
                Some(ids)
            }
            // A server admin's default key follows every team, including ones made later.
            None if p.server_admin => None,
            None => Some(
                p.memberships
                    .iter()
                    .filter(|m| m.role >= role)
                    .map(|m| m.team_id.clone())
                    .collect(),
            ),
        }
    };
    let team_ids = match team_ids {
        None if via_claim && role != Role::Admin => {
            Some(all_teams.iter().map(|(t,)| t.clone()).collect::<Vec<_>>())
        }
        other => other,
    };
    if role != Role::Admin && team_ids.as_ref().is_some_and(|t| t.is_empty()) {
        return Err(ApiError::unprocessable(
            "no_teams",
            format!("you hold no team with the {} role", role_name(role)),
        ));
    }
    Ok(Grant {
        name: name.to_string(),
        role: role_name(role).to_string(),
        team_ids,
        expires_at,
        created_by: p.subject.clone(),
        created_by_name: p.display_name.clone(),
        client_name: None,
    })
}

/// Inserts the key row for a grant. Only the SHA-256 of the token is stored.
pub async fn insert_key<'e>(
    ex: impl sqlx::Executor<'e, Database = sqlx::Sqlite>,
    id: &str,
    token: &str,
    g: &Grant,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO api_keys (id, name, token_hash, role, team_ids, created_by, created_by_name, created_at, expires_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(id)
    .bind(&g.name)
    .bind(sha256_hex(token.as_bytes()))
    .bind(&g.role)
    .bind(g.team_ids.as_ref().and_then(|t| serde_json::to_string(t).ok()))
    .bind(&g.created_by)
    .bind(&g.created_by_name)
    .bind(now())
    .bind(&g.expires_at)
    .execute(ex)
    .await?;
    Ok(())
}

/// Direct create: validates, mints and returns the key with its token (shown once).
async fn mint(s: &AppState, p: &Principal, input: &KeyInput) -> ApiResult<(ApiKey, String)> {
    // The per-person cap is checked in `plan` and the row inserted below: hold one lock across both.
    reserve(s, "keyops", &p.subject, KEY_OPS_MAX_PER_PERSON)?;
    let _gate = s.key_gate.lock().await;
    let grant = plan(s, p, input, false).await?;
    let id = new_id();
    let token = generate_key();
    insert_key(&s.db, &id, &token, &grant).await?;
    audit::record(s, Some(p), "api_key.created", Some(&id), json!({ "name": grant.name, "role": grant.role, "team_ids": grant.team_ids, "expires_at": grant.expires_at, "via": "direct" })).await;
    Ok((fetch(s, &id).await?, token))
}

async fn fetch(s: &AppState, id: &str) -> ApiResult<ApiKey> {
    let key: Option<ApiKey> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM api_keys WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(&s.db)
    .await?;
    Ok(key.ok_or_else(ApiError::not_found)?.parse())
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

/// Server admins see every key; everyone else sees their own.
pub async fn list(State(s): State<AppState>, p: Principal) -> ApiResult<Json<Vec<ApiKey>>> {
    require_person(&p)?;
    let rows: Vec<ApiKey> = if p.server_admin {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM api_keys ORDER BY created_at DESC, id"
        )))
        .fetch_all(&s.db)
        .await?
    } else {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {COLUMNS} FROM api_keys WHERE created_by = ? ORDER BY created_at DESC, id"
        )))
        .bind(&p.subject)
        .fetch_all(&s.db)
        .await?
    };
    Ok(Json(rows.into_iter().map(ApiKey::parse).collect()))
}

/// A key the caller may manage: a server admin's any, otherwise their own (404 for the rest).
async fn manageable(s: &AppState, p: &Principal, id: &str) -> ApiResult<ApiKey> {
    require_person(p)?;
    let key = fetch(s, id).await?;
    if !p.server_admin && key.created_by != p.subject {
        return Err(ApiError::not_found());
    }
    Ok(key)
}

/// Revokes a key. Its open sockets close at once and its next request is refused.
pub async fn delete(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let key = manageable(&s, &p, &id).await?;
    reserve(&s, "keyops", &p.subject, KEY_OPS_MAX_PER_PERSON)?;
    sqlx::query("DELETE FROM api_keys WHERE id = ?")
        .bind(&id)
        .execute(&s.db)
        .await?;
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

/// Does `p` currently hold at least the key's role on every team the key covers? Server admins always do; admin and
/// monitor keys can only be renewed by a server admin.
fn still_holds(p: &Principal, key: &ApiKey) -> bool {
    if p.server_admin {
        return true;
    }
    let need = match key.role.as_str() {
        "editor" => Role::Editor,
        "viewer" => Role::Viewer,
        _ => return false,
    };
    match &key.team_ids {
        Some(teams) => teams
            .iter()
            .all(|t| p.role_in(t).is_some_and(|r| r >= need)),
        None => false,
    }
}

#[derive(Deserialize, Default)]
pub struct RenewInput {
    expires_at: Option<DateTime<Utc>>,
    #[serde(default)]
    never: bool,
}

/// Sets a new expiry (default: a year from now) without changing the token.
pub async fn renew(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    body: axum::body::Bytes,
) -> ApiResult<Json<ApiKey>> {
    let input: RenewInput = if body.iter().all(|b| b.is_ascii_whitespace()) {
        RenewInput::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| ApiError::bad_request(e.to_string()).because("invalid_body"))?
    };
    let key = manageable(&s, &p, &id).await?;
    reserve(&s, "keyops", &p.subject, KEY_OPS_MAX_PER_PERSON)?;
    // Renewing is exercising the key's rights again: whoever does it must still hold them. Otherwise a person
    // removed from a team could keep their key alive forever.
    if !still_holds(&p, &key) {
        return Err(ApiError::forbidden().because("rights_lost"));
    }
    let expires_at = expiry_for(&p, input.expires_at, input.never, false)?;
    sqlx::query("UPDATE api_keys SET expires_at = ? WHERE id = ?")
        .bind(&expires_at)
        .bind(&id)
        .execute(&s.db)
        .await?;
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
    /// What the surface displays (`user_code` of RFC 8628). Case, dashes and spaces don't matter.
    user_code: String,
    #[serde(flatten)]
    key: KeyInput,
}

pub fn normalize_code(code: &str) -> String {
    code.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect()
}

/// Takes one guess from this person's budget, before the lookup. Check and count happen under one lock, so a burst
/// of concurrent guesses cannot all pass the check before the first failure is recorded. A guess that turns out to
/// be right is given back with `release_attempt`; wrong ones stay counted.
pub(super) fn reserve_attempt(s: &AppState, kind: &str, person: &str) -> ApiResult<()> {
    reserve(s, kind, person, CLAIM_MAX_PER_PERSON)
}

/// Previews are cheaper than guesses (a right code is the common case) but not free: a person may look at a code at
/// most this often, so previewing cannot be used to write the audit log or hammer the database.
const PREVIEW_MAX_PER_PERSON: u32 = 30;

/// Creating, renewing and revoking keys each write an audit row: one person may do this only so often.
const KEY_OPS_MAX_PER_PERSON: u32 = 60;

/// Budgets live in one map, keyed by kind and subject with a separator that cannot appear in a kind, so a person
/// whose subject looks like another kind's key can never spend someone else's budget.
fn budget_key(kind: &str, subject: &str) -> String {
    format!("{kind}\u{1f}{subject}")
}

fn reserve(s: &AppState, kind: &str, person: &str, max: u32) -> ApiResult<()> {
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
            "too many wrong codes, wait before trying again",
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

/// The unclaimed, unexpired request for a code the person typed. A miss counts against them.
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
                "unknown or expired code",
            ))
        }
    }
}

#[derive(Deserialize)]
pub struct PreviewQuery {
    user_code: String,
}

/// What is asking for a key, so the approver can confirm it is the device in front of them (RFC 8628 section 5.4).
/// `client_name` and `user_agent` are whatever the requester sent: show them as unverified. A wrong code counts
/// as a failed attempt, like a claim.
pub async fn claim_preview(
    State(s): State<AppState>,
    p: Principal,
    crate::error::ApiQuery(q): crate::error::ApiQuery<PreviewQuery>,
) -> ApiResult<Json<Value>> {
    require_person(&p)?;
    reserve(&s, "preview", &p.subject, PREVIEW_MAX_PER_PERSON)?;
    let pending = find_pending(&s, &p, &q.user_code).await?;
    // A probing approver shows up in the log, once per code (so it cannot be made to write without limit).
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

/// Approves the code a control surface is displaying. This only records what the person approved; the surface
/// collects the key by polling the token endpoint with its `device_code`, and the key is minted then, so no
/// usable token is stored. The approver never sees the token.
pub async fn claim(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<ClaimInput>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    require_person(&p)?;
    // An unauthenticated requester chose the label and the code, and the approver sees only text: this path never
    // hands out the strongest credentials. Server-admin keys and keys that never expire are made with the direct,
    // authenticated create call.
    if input.key.never || matches!(input.key.role, Some(KeyRole::Admin | KeyRole::Monitor)) {
        return Err(ApiError::unprocessable("not_via_code", "admin, monitor and never-expiring keys are created directly, not through a device code").because("direct_create_only"));
    }
    // Approving a code is making a key: it draws on the same budget as creating one, and is never refunded.
    reserve(&s, "keyops", &p.subject, KEY_OPS_MAX_PER_PERSON)?;
    let pending = find_pending(&s, &p, &input.user_code).await?;
    let mut grant = plan(&s, &p, &input.key, true).await?;
    grant.client_name = pending.client_name.clone();
    let res = sqlx::query("UPDATE device_authorizations SET grant_json = ?, approved_at = ? WHERE id = ? AND grant_json IS NULL")
        .bind(serde_json::to_string(&grant)?)
        .bind(now())
        .bind(&pending.id)
        .execute(&s.db)
        .await?;
    if res.rows_affected() == 0 {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "pairing_not_found",
            "unknown or expired code",
        ));
    }
    audit::record(&s, Some(&p), "api_key.approved", Some(&pending.id), json!({ "name": grant.name, "role": grant.role, "team_ids": grant.team_ids, "expires_at": grant.expires_at, "client_name": grant.client_name, "requester_ip": pending.requester_ip })).await;
    Ok((
        StatusCode::CREATED,
        Json(
            json!({ "grant": { "name": grant.name, "role": grant.role, "team_ids": grant.team_ids, "expires_at": grant.expires_at, "client_name": grant.client_name } }),
        ),
    ))
}

#[derive(Deserialize)]
pub struct AuditQuery {
    limit: Option<i64>,
    action: Option<String>,
}

/// Server admins read the audit log, newest first.
pub async fn audit_log(
    State(s): State<AppState>,
    p: Principal,
    crate::error::ApiQuery(q): crate::error::ApiQuery<AuditQuery>,
) -> ApiResult<Json<Vec<Value>>> {
    p.require_admin()?;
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
    .fetch_all(&s.db)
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
