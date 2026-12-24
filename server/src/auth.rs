use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use axum::{extract::FromRequestParts, http::request::Parts};
use jsonwebtoken::{decode, decode_header, jwk::JwkSet, Algorithm, DecodingKey, Validation};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::Digest;
use subtle::ConstantTimeEq;
use tokio::sync::Mutex;

use crate::{
    error::{ApiError, ApiResult},
    models::OidcBinding,
    reach::World,
    state::AppState,
    util::{now, sha256_hex},
};

/// A role in one space, lowest first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SpaceRole {
    Operator,
    Editor,
    Admin,
}

impl SpaceRole {
    pub fn as_str(self) -> &'static str {
        match self {
            SpaceRole::Operator => "operator",
            SpaceRole::Editor => "editor",
            SpaceRole::Admin => "admin",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "operator" => Some(SpaceRole::Operator),
            "editor" => Some(SpaceRole::Editor),
            "admin" => Some(SpaceRole::Admin),
            _ => None,
        }
    }
}

/// A role over the whole org, from sign-in only.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrgRole {
    Editor,
    Admin,
}

#[derive(Clone, Debug, Serialize)]
pub struct Membership {
    pub space_id: String,
    pub space_name: String,
    pub role: SpaceRole,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    User,
    Bootstrap,
    Device,
    ApiKey,
    Guest,
}

/// Every API key token starts with this, so it is never mistaken for a device token or a JWT.
pub const KEY_PREFIX: &str = "sfk_";

/// Guest link token: `sgr_` + 192-bit hex + checksum; hashed at rest.
pub const GUEST_PREFIX: &str = "sgr_";

const TOKEN_BODY_LEN: usize = 48; // 24 random bytes, hex
const TOKEN_CHECK_LEN: usize = 8; // 4 SHA-256 bytes over prefix + body, hex

fn token_checksum(prefix: &str, body: &str) -> String {
    hex::encode(&sha2::Sha256::digest(format!("{prefix}{body}").as_bytes())[..TOKEN_CHECK_LEN / 2])
}

fn generate_token(prefix: &str) -> String {
    let mut raw = [0u8; TOKEN_BODY_LEN / 2];
    rand::fill(&mut raw[..]);
    let body = hex::encode(raw);
    format!("{prefix}{body}{}", token_checksum(prefix, &body))
}

fn token_well_formed(token: &str, prefix: &str) -> bool {
    let Some(rest) = token.strip_prefix(prefix) else {
        return false;
    };
    if rest.len() != TOKEN_BODY_LEN + TOKEN_CHECK_LEN
        || !rest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return false;
    }
    let (body, check) = rest.split_at(TOKEN_BODY_LEN);
    bool::from(
        token_checksum(prefix, body)
            .as_bytes()
            .ct_eq(check.as_bytes()),
    )
}

/// Key: `sfk_` + 192-bit hex + checksum; checksum catches typos/scanners, no secrecy.
pub fn generate_key() -> String {
    generate_token(KEY_PREFIX)
}

/// True when `token` has the key shape and its checksum matches.
pub fn key_well_formed(token: &str) -> bool {
    token_well_formed(token, KEY_PREFIX)
}

pub fn generate_guest_token() -> String {
    generate_token(GUEST_PREFIX)
}

pub fn guest_well_formed(token: &str) -> bool {
    token_well_formed(token, GUEST_PREFIX)
}

/// Whether the key behind a socket still exists and hasn't expired.
pub async fn key_still_valid(state: &AppState, subject: &str) -> bool {
    let Some(id) = subject.strip_prefix("apikey:") else {
        return true;
    };
    let row: Result<Option<(Option<String>,)>, _> =
        sqlx::query_as("SELECT expires_at FROM api_keys WHERE id = ?")
            .bind(id)
            .fetch_optional(&state.db)
            .await;
    match row {
        Ok(Some((exp,))) => exp.is_none_or(|e| e.as_str() > now().as_str()),
        Ok(None) => false,
        Err(_) => true, // a failed read must not drop a live socket
    }
}

#[derive(Clone, Debug)]
pub struct Principal {
    pub kind: Kind,
    pub subject: String,
    pub display_name: Option<String>,
    pub email: Option<String>,
    pub org_role: Option<OrgRole>,
    /// Roles held in particular spaces. An org role adds to these in every space: ask `role_in`.
    pub memberships: Vec<Membership>,
    pub node_id: Option<String>,
    /// A key that may read metrics and nothing else (the `monitor` key role).
    pub monitor: bool,
    /// Token expiry (unix seconds); OIDC sockets end then.
    pub token_exp: Option<i64>,
    /// Token issue time (unix seconds), used to refuse stale grants after access changes.
    pub token_iat: Option<i64>,
    /// API key creator; shares per-person budgets.
    pub owner: Option<String>,
    /// A guest remote link is scoped to this one screen.
    pub guest_screen_id: Option<String>,
    /// The hosting gateway's own identity: subject `SERVICE_SUBJECT` with `SERVICE_GROUP` in the
    /// groups of the token it signed. Only it may set a person's groups.
    pub service: bool,
}

impl Principal {
    pub fn is_org_admin(&self) -> bool {
        self.org_role == Some(OrgRole::Admin)
    }

    /// The role in a space: the highest of what the org role gives and what was granted there.
    pub fn role_in(&self, space_id: &str) -> Option<SpaceRole> {
        let org = match self.org_role {
            Some(OrgRole::Admin) => return Some(SpaceRole::Admin),
            Some(OrgRole::Editor) => Some(SpaceRole::Editor),
            None => None,
        };
        let own = self
            .memberships
            .iter()
            .find(|m| m.space_id == space_id)
            .map(|m| m.role);
        org.max(own)
    }

    pub fn is_editor_anywhere(&self) -> bool {
        self.org_role.is_some() || self.memberships.iter().any(|m| m.role >= SpaceRole::Editor)
    }

    /// Space acted through on screen; highest held role. For activity log.
    pub fn acting_space(&self, w: &World, screen: &str) -> Option<String> {
        self.memberships
            .iter()
            .filter(|m| w.screen_in(screen, &m.space_id))
            .max_by_key(|m| m.role)
            .map(|m| m.space_id.clone())
    }

    pub fn require_monitor(&self) -> ApiResult<()> {
        crate::access::require_monitor(self)
    }

    pub fn require_admin(&self) -> ApiResult<()> {
        crate::access::require_admin(self)
    }

    pub fn is_device(&self) -> bool {
        self.kind == Kind::Device
    }

    pub fn is_key(&self) -> bool {
        self.kind == Kind::ApiKey
    }

    pub fn is_guest(&self) -> bool {
        self.kind == Kind::Guest
    }

    /// Per-person key; API keys use `owner` (creator `sub`), else `subject`.
    pub fn person(&self) -> &str {
        self.owner.as_deref().unwrap_or(&self.subject)
    }
}

#[derive(Clone)]
pub struct DeviceInfo {
    pub node_id: String,
}

fn guest_path_allowed(method: &axum::http::Method, path: &str) -> bool {
    match (method.as_str(), path) {
        ("GET", "/v1/device/manifest") => true,
        ("GET", "/v1/device/playlists") => true,
        ("PUT", "/v1/device/playlist") => true,
        ("POST", "/v1/guest-link/extend") => true,
        ("DELETE", "/v1/guest-link") => true,
        ("POST", p) if p.starts_with("/v1/device/screens/") && p.ends_with("/command") => true,
        ("GET", p) if p.starts_with("/v1/device/screens/") && p.ends_with("/status") => true,
        _ => false,
    }
}

impl<S> FromRequestParts<S> for Principal
where
    S: Send + Sync,
    AppState: axum::extract::FromRef<S>,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, ApiError> {
        let state = AppState::from_ref(state);
        let p = principal_from_parts(&state, parts).await?;
        if !p.is_device() && p.kind != Kind::Guest {
            check_organization(&state, parts)?;
        } else if let (Some(node), Some(ip)) = (
            &p.node_id,
            crate::routes::device_auth::requester_ip(&state, parts),
        ) {
            // Last device address; hint for same-network checks.
            let _ =
                sqlx::query("UPDATE nodes SET last_ip = ?1 WHERE id = ?2 AND last_ip IS NOT ?1")
                    .bind(ip)
                    .bind(node)
                    .execute(&state.db)
                    .await;
        }
        Ok(p)
    }
}

/// Principal for unscoped calls; `X-Organization` not checked.
pub struct Unscoped(pub Principal);

impl<S> FromRequestParts<S> for Unscoped
where
    S: Send + Sync,
    AppState: axum::extract::FromRef<S>,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, ApiError> {
        let state = AppState::from_ref(state);
        principal_from_parts(&state, parts).await.map(Unscoped)
    }
}

pub const ORGANIZATION_HEADER: &str = "x-organization";

async fn principal_from_parts(state: &AppState, parts: &Parts) -> Result<Principal, ApiError> {
    let token = bearer(parts)
        .or_else(|| query_token(parts))
        .ok_or_else(ApiError::unauthorized)?;
    let p = authenticate(state, &token).await?;
    // Guest links reach only their screen-scoped routes, whichever extractor asks.
    if p.is_guest() && !guest_path_allowed(&parts.method, parts.uri.path()) {
        return Err(ApiError::forbidden().because("guest_not_allowed"));
    }
    // Monitor keys read metrics + `/v1/me`, nothing else.
    if p.monitor && !matches!(parts.uri.path(), "/v1/metrics" | "/v1/me") {
        return Err(ApiError::forbidden());
    }
    // Every write draws on caller budget; no unbounded writes. The gateway pushing every
    // member's groups at its start is budgeted by the gateway, not here.
    if !matches!(
        parts.method,
        axum::http::Method::GET | axum::http::Method::HEAD | axum::http::Method::OPTIONS
    ) && !(p.service && is_access_route(parts))
    {
        crate::limits::admit_write(state, &p)?;
    }
    Ok(p)
}

/// A present `X-Organization` header must name this server's org; absent is accepted.
fn check_organization(state: &AppState, parts: &Parts) -> Result<(), ApiError> {
    match parts.headers.get(ORGANIZATION_HEADER) {
        None => Ok(()),
        Some(v) if v.to_str().is_ok_and(|v| v.trim() == state.org_id()) => Ok(()),
        Some(_) => Err(ApiError::organization_not_found()),
    }
}

use axum::extract::FromRef;

fn bearer(parts: &Parts) -> Option<String> {
    let value = parts
        .headers
        .get(axum::http::header::AUTHORIZATION)?
        .to_str()
        .ok()?;
    let (scheme, token) = value.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| token.trim().to_string())
}

/// `?token=` for header-less clients/blobs/WS; ignored elsewhere to avoid logs/referrers.
fn query_token_allowed(parts: &Parts) -> bool {
    let path = parts.uri.path();
    path == "/v1/ws"
        || (matches!(
            parts.method,
            axum::http::Method::GET | axum::http::Method::HEAD
        ) && path.starts_with("/v1/blobs/"))
}

fn query_token(parts: &Parts) -> Option<String> {
    if !query_token_allowed(parts) {
        return None;
    }
    parts
        .uri
        .query()?
        .split('&')
        .find_map(|kv| kv.strip_prefix("token="))
        .map(|s| s.to_string())
}

/// Subject of the bootstrap token, recorded as the creator of what it makes.
const BOOTSTRAP_SUBJECT: &str = "bootstrap";

/// The hosting gateway signs its own calls with this subject and `SERVICE_GROUP`.
pub const SERVICE_SUBJECT: &str = "stillframe-gateway";
pub const SERVICE_GROUP: &str = "org-admin";

/// The route only the hosting gateway calls: `PUT /v1/users/{subject}/access`.
fn is_access_route(parts: &Parts) -> bool {
    parts.method == axum::http::Method::PUT
        && parts
            .uri
            .path()
            .strip_prefix("/v1/users/")
            .and_then(|rest| rest.strip_suffix("/access"))
            .is_some_and(|subject| !subject.is_empty() && !subject.contains('/'))
}

fn bootstrap_principal() -> Principal {
    Principal {
        kind: Kind::Bootstrap,
        subject: BOOTSTRAP_SUBJECT.into(),
        display_name: Some("Server Admin".into()),
        email: None,
        org_role: Some(OrgRole::Admin),
        memberships: vec![],
        node_id: None,
        monitor: false,
        token_exp: None,
        token_iat: None,
        owner: None,
        guest_screen_id: None,
        service: false,
    }
}

pub async fn authenticate(state: &AppState, token: &str) -> Result<Principal, ApiError> {
    if let Some(boot) = &state.bootstrap {
        if bool::from(boot.as_bytes().ct_eq(token.as_bytes())) {
            return Ok(bootstrap_principal());
        }
    }

    let hash = sha256_hex(token.as_bytes());
    if token.starts_with(GUEST_PREFIX) {
        if !guest_well_formed(token) {
            return Err(ApiError::unauthorized());
        }
        return guest_principal(state, &hash).await;
    }
    if token.starts_with(KEY_PREFIX) {
        if !key_well_formed(token) {
            return Err(ApiError::unauthorized());
        }
        return key_principal(state, &hash).await;
    }
    let cached = state.devices.lock().get(&hash).cloned();
    let device = match cached {
        Some(d) => Some(d),
        None => {
            let row: Option<(String,)> =
                sqlx::query_as("SELECT id FROM nodes WHERE token_hash = ?")
                    .bind(&hash)
                    .fetch_optional(&state.db)
                    .await?;
            row.map(|(node_id,)| {
                let d = DeviceInfo { node_id };
                state.devices.lock().insert(hash.clone(), d.clone());
                d
            })
        }
    };
    if let Some(d) = device {
        return Ok(Principal {
            kind: Kind::Device,
            subject: d.node_id.clone(),
            display_name: None,
            email: None,
            org_role: None,
            memberships: vec![],
            node_id: Some(d.node_id),
            monitor: false,
            token_exp: None,
            token_iat: None,
            owner: None,
            guest_screen_id: None,
            service: false,
        });
    }

    if token.matches('.').count() != 2 {
        // Revoked device token returns reason for TV notice.
        let gone: Option<(String,)> =
            sqlx::query_as("SELECT reason FROM revoked_tokens WHERE token_hash = ?")
                .bind(&hash)
                .fetch_optional(&state.db)
                .await?;
        if let Some((reason,)) = gone {
            return Err(ApiError::unauthorized()
                .because("device_unpaired")
                .with("reason", reason));
        }
    }
    if let Some(oidc) = &state.oidc {
        if token.matches('.').count() == 2 {
            let claims = oidc.validate(token).await?;
            return user_principal(state, oidc, &claims).await;
        }
    }
    Err(ApiError::unauthorized())
}

/// True at most once a minute per key; marks key as touched.
fn claim_touch(state: &AppState, key: &str) -> bool {
    let mut touched = state.touched.lock();
    let due = touched
        .get(key)
        .is_none_or(|t| t.elapsed() > Duration::from_secs(60));
    if due {
        touched.insert(key.to_string(), Instant::now());
    }
    due
}

/// API key principal; space roles only; no identity provider.
async fn key_principal(state: &AppState, hash: &str) -> Result<Principal, ApiError> {
    #[allow(clippy::type_complexity)]
    let row: Option<(String, String, String, Option<String>, Option<String>, String)> =
        sqlx::query_as("SELECT id, name, role, space_ids, expires_at, created_by FROM api_keys WHERE token_hash = ?").bind(hash).fetch_optional(&state.db).await?;
    let (id, name, role, space_ids, expires_at, owner) = row.ok_or_else(ApiError::unauthorized)?;
    if expires_at.is_some_and(|e| e.as_str() <= now().as_str()) {
        return Err(ApiError::unauthorized());
    }
    // A key never holds more than its creator does now, as far as this server knows. With
    // `UNKNOWN_GROUPS=trust`, a creator whose groups it has never seen is trusted.
    let creator = last_known_roles(state, &owner).await?;
    let creator_admin = creator.as_ref().is_none_or(|c| c.is_org_admin());
    let monitor = role == "monitor" && creator_admin;
    let role = SpaceRole::parse(&role);
    let subject = format!("apikey:{id}");
    // An admin key for every space is an org admin, while its creator is one.
    let org_role = (role == Some(SpaceRole::Admin) && space_ids.is_none() && creator_admin)
        .then_some(OrgRole::Admin);
    let mut memberships = vec![];
    if let (Some(role), None) = (role, org_role) {
        // NULL = every space; unreadable value = none, never widen.
        let wanted: Option<Vec<String>> = space_ids
            .as_deref()
            .map(|j| serde_json::from_str(j).unwrap_or_default());
        let spaces: Vec<(String, String)> =
            sqlx::query_as("SELECT id, name FROM spaces ORDER BY position, name")
                .fetch_all(&state.db)
                .await?;
        memberships = spaces
            .into_iter()
            .filter(|(sid, _)| wanted.as_ref().is_none_or(|w| w.contains(sid)))
            .filter_map(|(space_id, space_name)| {
                // Capped at the creator's role there; a space they left drops out.
                let role = match &creator {
                    Some(c) => c.role_in(&space_id)?.min(role),
                    None => role,
                };
                Some(Membership {
                    space_id,
                    space_name,
                    role,
                })
            })
            .collect();
    }
    if claim_touch(state, &subject) {
        let _ = sqlx::query("UPDATE api_keys SET last_used_at = ? WHERE id = ?")
            .bind(now())
            .bind(&id)
            .execute(&state.db)
            .await;
    }
    Ok(Principal {
        kind: Kind::ApiKey,
        subject,
        display_name: Some(format!("{name} (API key)")),
        email: None,
        org_role,
        memberships,
        node_id: None,
        monitor,
        token_exp: None,
        token_iat: None,
        owner: Some(owner),
        guest_screen_id: None,
        service: false,
    })
}

async fn guest_principal(state: &AppState, hash: &str) -> Result<Principal, ApiError> {
    #[allow(clippy::type_complexity)]
    let row: Option<(String, String, String, Option<String>, String, String)> = sqlx::query_as(
        "SELECT id, screen_id, expires_at, revoked_at, created_at, created_by FROM guest_links WHERE token_hash = ?",
    )
    .bind(hash)
    .fetch_optional(&state.db)
    .await?;
    let (id, screen_id, expires_at, revoked_at, created_at, created_by) =
        row.ok_or_else(ApiError::unauthorized)?;
    if revoked_at.is_some() || expires_at.as_str() <= now().as_str() {
        return Err(ApiError::unauthorized());
    }
    // A link older than the maximum lifetime stops, whatever its expiry says.
    if crate::routes::guest_links::lifetime_end(&created_at)
        .is_none_or(|end| end <= chrono::Utc::now())
    {
        return Err(ApiError::unauthorized());
    }
    // Turning guest remote off stops links already handed out.
    let (enabled, _) =
        crate::routes::guest_links::effective_enabled_duration(state, &screen_id).await?;
    if !enabled {
        return Err(ApiError::unauthorized().because("guest_remote_disabled"));
    }
    // A link is worth what the device that made it holds: it stops once that device no longer
    // plays or controls the screen.
    let (holds,): (bool,) = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM screens WHERE id = ?1 AND node_id = ?2)
             OR EXISTS (SELECT 1 FROM assignments WHERE screen_id = ?1 AND node_id = ?2 AND job = 'control')",
    )
    .bind(&screen_id)
    .bind(&created_by)
    .fetch_one(&state.db)
    .await?;
    if !holds {
        return Err(ApiError::unauthorized().because("screen_not_controlled"));
    }
    let subject = format!("guest:{id}");
    if claim_touch(state, &subject) {
        let _ = sqlx::query("UPDATE guest_links SET last_used_at = ? WHERE id = ?")
            .bind(now())
            .bind(&id)
            .execute(&state.db)
            .await;
    }
    Ok(Principal {
        kind: Kind::Guest,
        subject,
        display_name: Some("Guest remote".into()),
        email: None,
        org_role: None,
        memberships: vec![],
        node_id: None,
        monitor: false,
        token_exp: None,
        token_iat: None,
        owner: None,
        guest_screen_id: Some(screen_id),
        service: false,
    })
}

async fn user_principal(
    state: &AppState,
    oidc: &Oidc,
    claims: &Value,
) -> Result<Principal, ApiError> {
    let subject = claims["sub"]
        .as_str()
        .ok_or_else(ApiError::unauthorized)?
        .to_string();
    let display_name = claims["name"]
        .as_str()
        .or_else(|| claims["preferred_username"].as_str())
        .map(String::from);
    let email = claims["email"].as_str().map(String::from);
    let mut token_groups: Vec<String> = match claims.get(&oidc.groups_claim) {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect(),
        Some(Value::String(s)) => vec![s.clone()],
        _ => vec![],
    };
    token_groups.sort();
    token_groups.dedup();
    let service = subject == SERVICE_SUBJECT && token_groups.iter().any(|g| g == SERVICE_GROUP);

    // The groups are kept, so keys, invites and approvals made by this person can be held to
    // what they hold now. Newer information wins: a token issued before the stored groups were
    // written (by a later token, or by the gateway through `PUT /v1/users/{subject}/access`)
    // neither overwrites them nor acts with its own groups. A token without `iat` counts as issued
    // now; a future `iat` counts as now.
    let now_secs = chrono::Utc::now().timestamp();
    let issued = claims["iat"]
        .as_i64()
        .or_else(|| claims["iat"].as_f64().map(|f| f.floor() as i64))
        .map_or(now_secs, |iat| iat.min(now_secs));
    let stored: Option<(Option<String>, Option<i64>)> =
        sqlx::query_as("SELECT idp_groups, idp_groups_at FROM users WHERE subject = ?")
            .bind(&subject)
            .fetch_optional(&state.db)
            .await?;
    let token_json = serde_json::to_string(&token_groups)?;
    let (idp_groups, write_groups) = match &stored {
        Some((Some(json), Some(at))) if issued < *at => {
            (serde_json::from_str(json).unwrap_or_default(), false)
        }
        Some((Some(json), _)) => {
            let same = serde_json::from_str::<Vec<String>>(json).is_ok_and(|g| g == token_groups);
            (token_groups, !same)
        }
        _ => (token_groups, true),
    };
    let org_role = oidc.org_role_for(&idp_groups);

    // An invitation counts only for an address the provider says it has verified.
    if claims["email_verified"].as_bool() == Some(true) {
        if let Some(email) = &email {
            claim_invites(state, &subject, email).await?;
        }
    }
    let memberships = memberships_of(state, &subject, &idp_groups).await?;

    // A change of groups is written at once; the rest of the row at most once a minute.
    let res = if write_groups {
        claim_touch(state, &subject);
        sqlx::query(
            "INSERT INTO users (subject, display_name, email, last_seen_at, idp_groups, idp_groups_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(subject) DO UPDATE SET display_name = ?2, email = ?3, last_seen_at = ?4, idp_groups = ?5, idp_groups_at = ?6
             WHERE users.idp_groups_at IS NULL OR users.idp_groups_at <= ?6",
        )
        .bind(&subject)
        .bind(&display_name)
        .bind(&email)
        .bind(now())
        .bind(&token_json)
        .bind(issued)
        .execute(&state.db)
        .await
        .map(|_| ())
    } else if claim_touch(state, &subject) {
        sqlx::query(
            "UPDATE users SET display_name = ?2, email = ?3, last_seen_at = ?4 WHERE subject = ?1",
        )
        .bind(&subject)
        .bind(&display_name)
        .bind(&email)
        .bind(now())
        .execute(&state.db)
        .await
        .map(|_| ())
    } else {
        Ok(())
    };
    if let Err(e) = res {
        tracing::warn!("user upsert failed: {e}");
    }

    Ok(Principal {
        kind: Kind::User,
        subject,
        display_name,
        email,
        org_role,
        memberships,
        node_id: None,
        monitor: false,
        // RFC 7519 NumericDate may be fractional; floor for expiry.
        token_exp: claims["exp"]
            .as_i64()
            .or_else(|| claims["exp"].as_f64().map(|f| f.floor() as i64)),
        token_iat: Some(issued),
        owner: None,
        guest_screen_id: None,
        service,
    })
}

/// Turn invitations for address into membership; higher role wins.
async fn claim_invites(state: &AppState, subject: &str, email: &str) -> Result<(), ApiError> {
    let email = email.trim().to_lowercase();
    let (waiting,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM space_invites WHERE email = ?")
        .bind(&email)
        .fetch_one(&state.db)
        .await?;
    if waiting == 0 {
        return Ok(());
    }
    let mut tx = state.db.begin_with("BEGIN IMMEDIATE").await?;
    let invites: Vec<(String, String, String)> = sqlx::query_as(
        "DELETE FROM space_invites WHERE email = ? RETURNING space_id, role, created_by",
    )
    .bind(&email)
    .fetch_all(&mut *tx)
    .await?;
    for (space_id, role, inviter) in invites {
        // An invitation is worth what its sender may still grant: admin of that space. One whose
        // sender's groups this server has never seen stands, unless `UNKNOWN_GROUPS=empty`.
        let sender = last_known_roles(state, &inviter).await?;
        if sender.is_some_and(|p| p.role_in(&space_id).is_none_or(|r| r < SpaceRole::Admin)) {
            tracing::info!(target: "audit", space_id, inviter, "invitation dropped: its sender no longer administers the space");
            continue;
        }
        let held: Option<(String,)> =
            sqlx::query_as("SELECT role FROM space_members WHERE space_id = ? AND subject = ?")
                .bind(&space_id)
                .bind(subject)
                .fetch_optional(&mut *tx)
                .await?;
        let best = held
            .and_then(|(r,)| SpaceRole::parse(&r))
            .max(SpaceRole::parse(&role));
        let Some(best) = best else { continue };
        sqlx::query(
            "INSERT INTO space_members (space_id, subject, role, created_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (space_id, subject) DO UPDATE SET role = ?3",
        )
        .bind(&space_id)
        .bind(subject)
        .bind(best.as_str())
        .bind(now())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Space roles: sign-in + membership (highest wins), then Everyone.
async fn memberships_of(
    state: &AppState,
    subject: &str,
    idp_groups: &[String],
) -> Result<Vec<Membership>, ApiError> {
    let spaces: Vec<(String, String, bool, String, Option<String>)> = sqlx::query_as(
        "SELECT s.id, s.name, s.everyone, s.oidc_bindings, m.role FROM spaces s
         LEFT JOIN space_members m ON m.space_id = s.id AND m.subject = ?
         ORDER BY s.position, s.name",
    )
    .bind(subject)
    .fetch_all(&state.db)
    .await?;
    let granted: Vec<(String, String, bool, Option<SpaceRole>)> = spaces
        .into_iter()
        .map(|(id, name, everyone, bindings, member)| {
            let bindings: Vec<OidcBinding> = serde_json::from_str(&bindings).unwrap_or_default();
            let bound = bindings
                .iter()
                .filter(|b| idp_groups.contains(&b.claim_value))
                .map(|b| b.role)
                .max();
            let role = bound.max(member.as_deref().and_then(SpaceRole::parse));
            (id, name, everyone, role)
        })
        .collect();
    // Anyone with a role somewhere has their highest one in an Everyone space, up to editor.
    let shared = granted
        .iter()
        .filter_map(|(.., role)| *role)
        .max()
        .map(|r| r.min(SpaceRole::Editor));
    Ok(granted
        .into_iter()
        .filter_map(|(space_id, space_name, everyone, role)| {
            let role = if everyone { role.max(shared) } else { role };
            role.map(|role| Membership {
                space_id,
                space_name,
                role,
            })
        })
        .collect())
}

/// What this server last saw of a person's roles: the sign-in groups of their latest request (or
/// the latest the hosting gateway pushed) and their space memberships now. None when it has never
/// seen their groups (they haven't signed in since groups were kept), unless `UNKNOWN_GROUPS` is
/// `empty`: then they hold what no groups give. The bootstrap token is an org admin.
pub async fn last_known_roles(state: &AppState, subject: &str) -> ApiResult<Option<Principal>> {
    if subject == BOOTSTRAP_SUBJECT {
        return Ok(Some(bootstrap_principal()));
    }
    let stored: Option<Option<String>> =
        sqlx::query_scalar("SELECT idp_groups FROM users WHERE subject = ?")
            .bind(subject)
            .fetch_optional(&state.db)
            .await?;
    let groups: Vec<String> = match stored {
        Some(Some(groups)) => serde_json::from_str(&groups).unwrap_or_default(),
        _ if state.cfg.unknown_groups == crate::config::UnknownGroups::Empty => vec![],
        _ => return Ok(None),
    };
    Ok(Some(roles_for_groups(state, subject, &groups).await?))
}

/// The roles `groups` and `subject`'s space memberships give, as a principal.
pub async fn roles_for_groups(
    state: &AppState,
    subject: &str,
    groups: &[String],
) -> ApiResult<Principal> {
    let org_role = state.oidc.as_ref().and_then(|o| o.org_role_for(groups));
    let memberships = memberships_of(state, subject, groups).await?;
    Ok(Principal {
        kind: Kind::User,
        subject: subject.to_string(),
        display_name: None,
        email: None,
        org_role,
        memberships,
        node_id: None,
        monitor: false,
        token_exp: None,
        token_iat: None,
        owner: None,
        guest_screen_id: None,
        service: false,
    })
}

/// Days a key may be trusted on its creator's unknown groups before the startup warning names it.
const UNKNOWN_CREATOR_WARN_DAYS: i64 = 30;

/// Live keys older than 30 days whose creator's sign-in groups this server has never seen:
/// `(id, name, created_by)`. With `UNKNOWN_GROUPS=trust` they keep the rights they were made with.
pub async fn keys_with_unknown_creators(
    state: &AppState,
) -> ApiResult<Vec<(String, String, String)>> {
    Ok(sqlx::query_as(
        "SELECT k.id, k.name, k.created_by FROM api_keys k
         WHERE k.created_at < ?1 AND (k.expires_at IS NULL OR k.expires_at > ?2) AND k.created_by != ?3
           AND NOT EXISTS (SELECT 1 FROM users u WHERE u.subject = k.created_by AND u.idp_groups IS NOT NULL)
         ORDER BY k.created_at, k.id",
    )
    .bind(crate::limits::days_ago(UNKNOWN_CREATOR_WARN_DAYS))
    .bind(now())
    .bind(BOOTSTRAP_SUBJECT)
    .fetch_all(&state.db)
    .await?)
}

/// At startup with `UNKNOWN_GROUPS=trust`, names the keys `keys_with_unknown_creators` finds.
pub async fn warn_unknown_creators(state: &AppState) {
    if state.cfg.unknown_groups != crate::config::UnknownGroups::Trust || state.oidc.is_none() {
        return;
    }
    let keys = match keys_with_unknown_creators(state).await {
        Ok(k) => k,
        Err(e) => {
            tracing::warn!("listing keys with unknown creators: {}", e.message);
            return;
        }
    };
    if keys.is_empty() {
        return;
    }
    let shown: Vec<String> = keys
        .iter()
        .take(50)
        .map(|(id, name, by)| format!("{id} ({name:?}, made by {by})"))
        .collect();
    tracing::warn!(
        "{} API key(s) older than {UNKNOWN_CREATOR_WARN_DAYS} days act with the rights they were made with, because their creator hasn't signed in since sign-in groups were kept: {}{}. Revoke the ones you don't recognise, or set {}_UNKNOWN_GROUPS=empty to hold them to their creator's space memberships only",
        keys.len(),
        shown.join(", "),
        if keys.len() > shown.len() { ", ..." } else { "" },
        crate::BRAND_SLUG.to_uppercase(),
    );
}

/// Whether `subject` still holds at least `role` in `space`, as far as this server knows.
/// Someone whose groups it has never seen does not.
pub async fn may_still_grant(
    state: &AppState,
    subject: &str,
    space: &str,
    role: SpaceRole,
) -> ApiResult<bool> {
    Ok(last_known_roles(state, subject)
        .await?
        .is_some_and(|p| p.role_in(space).is_some_and(|r| r >= role)))
}

/// The caller as they are now. The principal is resolved from the token before the request
/// body arrives, and a body can be held back while the person loses access, so write routes
/// call this once the body is in, then run their usual checks on the result. Users get their
/// org role and space memberships re-read; API keys must still exist and be unchanged.
pub async fn refreshed(state: &AppState, p: &Principal) -> ApiResult<Principal> {
    let mut conn = state.db.acquire().await?;
    require_fresh_key_conn(&mut conn, p).await?;
    if p.kind != Kind::User {
        return Ok(p.clone());
    }
    require_fresh_user_conn(&mut conn, p).await?;
    let Some(current) = last_known_roles_conn(&mut conn, state, &p.subject).await? else {
        return Err(ApiError::forbidden().because("access_changed"));
    };
    Ok(Principal {
        org_role: current.org_role,
        memberships: current.memberships,
        ..p.clone()
    })
}

/// Refuses a stale user token when the gateway has pushed newer access for this person.
/// This closes the in-flight grant window: a request parsed before removal must not write after.
pub async fn require_fresh_user_conn(
    conn: &mut sqlx::SqliteConnection,
    p: &Principal,
) -> ApiResult<()> {
    if p.kind != Kind::User {
        return Ok(());
    }
    let Some(iat) = p.token_iat else {
        return Ok(());
    };
    let at: Option<i64> = sqlx::query_scalar("SELECT idp_groups_at FROM users WHERE subject = ?")
        .bind(&p.subject)
        .fetch_optional(&mut *conn)
        .await?;
    if at.is_some_and(|at| iat < at) {
        return Err(ApiError::forbidden().because("access_changed"));
    }
    Ok(())
}

/// For API-key principals, the key row must still exist (and not be expired) inside the granting tx.
pub async fn require_fresh_key_conn(
    conn: &mut sqlx::SqliteConnection,
    p: &Principal,
) -> ApiResult<()> {
    let Some(id) = p.subject.strip_prefix("apikey:") else {
        return Ok(());
    };
    let row: Option<(Option<String>,)> =
        sqlx::query_as("SELECT expires_at FROM api_keys WHERE id = ?")
            .bind(id)
            .fetch_optional(&mut *conn)
            .await?;
    match row {
        Some((exp,)) if exp.as_deref().is_none_or(|e| e > now().as_str()) => Ok(()),
        _ => Err(ApiError::forbidden().because("access_changed")),
    }
}

async fn memberships_of_conn(
    conn: &mut sqlx::SqliteConnection,
    subject: &str,
    idp_groups: &[String],
) -> Result<Vec<Membership>, ApiError> {
    let spaces: Vec<(String, String, bool, String, Option<String>)> = sqlx::query_as(
        "SELECT s.id, s.name, s.everyone, s.oidc_bindings, m.role FROM spaces s
         LEFT JOIN space_members m ON m.space_id = s.id AND m.subject = ?
         ORDER BY s.position, s.name",
    )
    .bind(subject)
    .fetch_all(&mut *conn)
    .await?;
    let granted: Vec<(String, String, bool, Option<SpaceRole>)> = spaces
        .into_iter()
        .map(|(id, name, everyone, bindings, member)| {
            let bindings: Vec<OidcBinding> = serde_json::from_str(&bindings).unwrap_or_default();
            let bound = bindings
                .iter()
                .filter(|b| idp_groups.contains(&b.claim_value))
                .map(|b| b.role)
                .max();
            let role = bound.max(member.as_deref().and_then(SpaceRole::parse));
            (id, name, everyone, role)
        })
        .collect();
    let shared = granted
        .iter()
        .filter_map(|(.., role)| *role)
        .max()
        .map(|r| r.min(SpaceRole::Editor));
    Ok(granted
        .into_iter()
        .filter_map(|(space_id, space_name, everyone, role)| {
            let role = if everyone { role.max(shared) } else { role };
            role.map(|role| Membership {
                space_id,
                space_name,
                role,
            })
        })
        .collect())
}

async fn roles_for_groups_conn(
    conn: &mut sqlx::SqliteConnection,
    state: &AppState,
    subject: &str,
    groups: &[String],
) -> ApiResult<Principal> {
    let org_role = state.oidc.as_ref().and_then(|o| o.org_role_for(groups));
    let memberships = memberships_of_conn(conn, subject, groups).await?;
    Ok(Principal {
        kind: Kind::User,
        subject: subject.to_string(),
        display_name: None,
        email: None,
        org_role,
        memberships,
        node_id: None,
        monitor: false,
        token_exp: None,
        token_iat: None,
        owner: None,
        guest_screen_id: None,
        service: false,
    })
}

pub async fn last_known_roles_conn(
    conn: &mut sqlx::SqliteConnection,
    state: &AppState,
    subject: &str,
) -> ApiResult<Option<Principal>> {
    if subject == BOOTSTRAP_SUBJECT {
        return Ok(Some(bootstrap_principal()));
    }
    let stored: Option<Option<String>> =
        sqlx::query_scalar("SELECT idp_groups FROM users WHERE subject = ?")
            .bind(subject)
            .fetch_optional(&mut *conn)
            .await?;
    let groups: Vec<String> = match stored {
        Some(Some(groups)) => serde_json::from_str(&groups).unwrap_or_default(),
        _ if state.cfg.unknown_groups == crate::config::UnknownGroups::Empty => vec![],
        _ => return Ok(None),
    };
    Ok(Some(
        roles_for_groups_conn(conn, state, subject, &groups).await?,
    ))
}

/// Recompute the caller's effective role in `space` from the DB inside a granting tx.
/// API keys must still exist. Users are checked against stored idp groups + space_members rows.
pub async fn require_fresh_space_role_conn(
    conn: &mut sqlx::SqliteConnection,
    state: &AppState,
    p: &Principal,
    space_id: &str,
    min: SpaceRole,
) -> ApiResult<()> {
    require_fresh_key_conn(conn, p).await?;
    match p.kind {
        Kind::Bootstrap => Ok(()),
        Kind::ApiKey => {
            let Some(key_id) = p.subject.strip_prefix("apikey:") else {
                return Err(ApiError::forbidden().because("access_changed"));
            };
            let row: Option<(String, Option<String>, String)> =
                sqlx::query_as("SELECT role, space_ids, created_by FROM api_keys WHERE id = ?")
                    .bind(key_id)
                    .fetch_optional(&mut *conn)
                    .await?;
            let Some((role, space_ids, created_by)) = row else {
                return Err(ApiError::forbidden().because("access_changed"));
            };
            if role == "monitor" {
                return Err(ApiError::forbidden().because("access_changed"));
            }
            let role = SpaceRole::parse(&role)
                .ok_or_else(|| ApiError::forbidden().because("access_changed"))?;
            let creator = last_known_roles_conn(&mut *conn, state, &created_by).await?;
            let creator_admin = creator.as_ref().is_none_or(|c| c.is_org_admin());
            let wanted: Option<Vec<String>> = space_ids
                .as_deref()
                .map(|j| serde_json::from_str(j).unwrap_or_default());
            let effective = if role == SpaceRole::Admin && wanted.is_none() && creator_admin {
                Some(SpaceRole::Admin)
            } else if wanted
                .as_ref()
                .is_some_and(|w| !w.iter().any(|s| s == space_id))
            {
                None
            } else {
                let creator_role = match &creator {
                    Some(c) => c.role_in(space_id),
                    None => Some(role),
                };
                creator_role.map(|r| r.min(role))
            };
            if effective.is_some_and(|r| r >= min) {
                Ok(())
            } else {
                Err(ApiError::forbidden().because("access_changed"))
            }
        }
        Kind::User => {
            require_fresh_user_conn(conn, p).await?;
            let Some(current) = last_known_roles_conn(conn, state, &p.subject).await? else {
                return Err(ApiError::forbidden().because("access_changed"));
            };
            if current.role_in(space_id).is_some_and(|r| r >= min) {
                Ok(())
            } else {
                Err(ApiError::forbidden().because("access_changed"))
            }
        }
        Kind::Device | Kind::Guest => Err(ApiError::forbidden().because("access_changed")),
    }
}

pub async fn require_fresh_org_admin_conn(
    conn: &mut sqlx::SqliteConnection,
    state: &AppState,
    p: &Principal,
) -> ApiResult<()> {
    require_fresh_key_conn(conn, p).await?;
    match p.kind {
        Kind::Bootstrap => Ok(()),
        Kind::ApiKey => {
            let Some(key_id) = p.subject.strip_prefix("apikey:") else {
                return Err(ApiError::forbidden().because("access_changed"));
            };
            let row: Option<(String, Option<String>, String)> =
                sqlx::query_as("SELECT role, space_ids, created_by FROM api_keys WHERE id = ?")
                    .bind(key_id)
                    .fetch_optional(&mut *conn)
                    .await?;
            let Some((role, space_ids, created_by)) = row else {
                return Err(ApiError::forbidden().because("access_changed"));
            };
            let creator = last_known_roles_conn(&mut *conn, state, &created_by).await?;
            let creator_admin = creator.as_ref().is_none_or(|c| c.is_org_admin());
            let ok = role == "admin" && space_ids.is_none() && creator_admin;
            if ok {
                Ok(())
            } else {
                Err(ApiError::forbidden().because("access_changed"))
            }
        }
        Kind::User => {
            require_fresh_user_conn(conn, p).await?;
            let Some(current) = last_known_roles_conn(conn, state, &p.subject).await? else {
                return Err(ApiError::forbidden().because("access_changed"));
            };
            if current.is_org_admin() {
                Ok(())
            } else {
                Err(ApiError::forbidden().because("access_changed"))
            }
        }
        Kind::Device | Kind::Guest => Err(ApiError::forbidden().because("access_changed")),
    }
}

/// Recomputes whether the caller still has an organization role (editor or admin) inside a tx.
pub async fn require_fresh_org_editor_conn(
    conn: &mut sqlx::SqliteConnection,
    state: &AppState,
    p: &Principal,
) -> ApiResult<()> {
    require_fresh_key_conn(conn, p).await?;
    match p.kind {
        Kind::Bootstrap => Ok(()),
        Kind::ApiKey => require_fresh_org_admin_conn(conn, state, p).await,
        Kind::User => {
            require_fresh_user_conn(conn, p).await?;
            let Some(current) = last_known_roles_conn(conn, state, &p.subject).await? else {
                return Err(ApiError::forbidden().because("access_changed"));
            };
            if current.org_role.is_some() {
                Ok(())
            } else {
                Err(ApiError::forbidden().because("access_changed"))
            }
        }
        Kind::Device | Kind::Guest => Err(ApiError::forbidden().because("access_changed")),
    }
}

/// Recomputes the caller's effective role in any of `spaces` inside a granting tx.
/// An empty list only succeeds for an org admin. Returns `access_changed` when none hold `min`.
pub async fn require_fresh_any_space_role_conn(
    conn: &mut sqlx::SqliteConnection,
    state: &AppState,
    p: &Principal,
    spaces: &[String],
    min: SpaceRole,
) -> ApiResult<()> {
    require_fresh_key_conn(&mut *conn, p).await?;
    if p.kind == Kind::User {
        require_fresh_user_conn(&mut *conn, p).await?;
    }
    if spaces.is_empty() {
        return require_fresh_org_admin_conn(&mut *conn, state, p).await;
    }
    for space_id in spaces {
        match require_fresh_space_role_conn(&mut *conn, state, p, space_id, min).await {
            Ok(()) => return Ok(()),
            Err(e) if e.reason == Some("access_changed") => {}
            Err(e) => return Err(e),
        }
    }
    Err(ApiError::forbidden().because("access_changed"))
}

pub async fn require_fresh_pair_conn(
    conn: &mut sqlx::SqliteConnection,
    state: &AppState,
    p: &Principal,
    space_ids: Option<&[String]>,
) -> ApiResult<()> {
    require_fresh_key_conn(conn, p).await?;
    match p.kind {
        Kind::Bootstrap => Ok(()),
        Kind::ApiKey => {
            let Some(key_id) = p.subject.strip_prefix("apikey:") else {
                return Err(ApiError::forbidden().because("access_changed"));
            };
            let row: Option<(String, Option<String>, String)> =
                sqlx::query_as("SELECT role, space_ids, created_by FROM api_keys WHERE id = ?")
                    .bind(key_id)
                    .fetch_optional(&mut *conn)
                    .await?;
            let Some((role, key_space_ids, created_by)) = row else {
                return Err(ApiError::forbidden().because("access_changed"));
            };
            if role == "monitor" {
                return Err(ApiError::forbidden().because("access_changed"));
            }
            let role = SpaceRole::parse(&role)
                .ok_or_else(|| ApiError::forbidden().because("access_changed"))?;
            let creator = last_known_roles_conn(&mut *conn, state, &created_by).await?;
            let creator_admin = creator.as_ref().is_none_or(|c| c.is_org_admin());
            let wanted: Option<Vec<String>> = key_space_ids
                .as_deref()
                .map(|j| serde_json::from_str(j).unwrap_or_default());
            let can_pair_some = if role == SpaceRole::Admin && wanted.is_none() && creator_admin {
                true
            } else {
                let spaces: Vec<(String,)> = sqlx::query_as("SELECT id FROM spaces")
                    .fetch_all(&mut *conn)
                    .await?;
                let mut any = false;
                for (sid,) in spaces {
                    if wanted
                        .as_ref()
                        .is_some_and(|w| !w.iter().any(|s| s == &sid))
                    {
                        continue;
                    }
                    let creator_role = match &creator {
                        Some(c) => c.role_in(&sid),
                        None => Some(role),
                    };
                    if creator_role
                        .map(|r| r.min(role))
                        .is_some_and(|r| r >= SpaceRole::Admin)
                    {
                        any = true;
                        break;
                    }
                }
                any
            };
            if !can_pair_some {
                return Err(ApiError::forbidden().because("access_changed"));
            }
            if let Some(targets) = space_ids {
                for sid in targets {
                    let ok = if role == SpaceRole::Admin && wanted.is_none() && creator_admin {
                        true
                    } else if wanted.as_ref().is_some_and(|w| !w.iter().any(|s| s == sid)) {
                        false
                    } else {
                        let creator_role = match &creator {
                            Some(c) => c.role_in(sid),
                            None => Some(role),
                        };
                        creator_role
                            .map(|r| r.min(role))
                            .is_some_and(|r| r >= SpaceRole::Admin)
                    };
                    if !ok {
                        return Err(ApiError::forbidden().because("access_changed"));
                    }
                }
            }
            Ok(())
        }
        Kind::User => {
            require_fresh_user_conn(conn, p).await?;
            let Some(current) = last_known_roles_conn(conn, state, &p.subject).await? else {
                return Err(ApiError::forbidden().because("access_changed"));
            };
            let can_pair = current.is_org_admin()
                || current
                    .memberships
                    .iter()
                    .any(|m| m.role >= SpaceRole::Admin);
            if !can_pair {
                return Err(ApiError::forbidden().because("access_changed"));
            }
            if let Some(targets) = space_ids {
                if !current.is_org_admin() {
                    for sid in targets {
                        if !current.role_in(sid).is_some_and(|r| r >= SpaceRole::Admin) {
                            return Err(ApiError::forbidden().because("access_changed"));
                        }
                    }
                }
            }
            Ok(())
        }
        Kind::Device | Kind::Guest => Err(ApiError::forbidden().because("access_changed")),
    }
}

pub struct Oidc {
    pub issuer: String,
    pub client_id: Option<String>,
    /// `aud` target: `audience`, else `client_id`; required.
    expected_aud: String,
    pub groups_claim: String,
    pub admin_groups: Vec<String>,
    pub editor_groups: Vec<String>,
    http: reqwest::Client,
    cache: parking_lot::Mutex<KeyCache>,
    /// One JWKS fetch at a time. Validations that hit the key cache never wait on it.
    refresh_gate: Mutex<()>,
}

#[derive(Default)]
struct KeyCache {
    jwks_uri: Option<String>,
    keys: HashMap<String, DecodingKey>,
    fetched: Option<Instant>,
}

impl Oidc {
    /// Require `audience` or `client_id`; otherwise other apps' tokens are accepted.
    pub fn new(
        issuer: String,
        client_id: Option<String>,
        audience: Option<String>,
        groups_claim: String,
        admin_groups: Vec<String>,
        editor_groups: Vec<String>,
    ) -> anyhow::Result<Self> {
        let expected_aud = audience
            .clone()
            .or_else(|| client_id.clone())
            .filter(|a| !a.trim().is_empty())
            .ok_or_else(|| anyhow::anyhow!("OIDC is configured without an audience or client id: set oidc_audience or oidc_client_id so tokens meant for other applications are refused"))?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .user_agent(format!("{}-server", crate::BRAND_SLUG))
            .build()
            .expect("http client");
        Ok(Self {
            issuer,
            client_id,
            expected_aud,
            groups_claim,
            admin_groups,
            editor_groups,
            http,
            cache: Default::default(),
            refresh_gate: Mutex::new(()),
        })
    }

    /// The org role these sign-in groups give, if any.
    pub fn org_role_for(&self, groups: &[String]) -> Option<OrgRole> {
        if groups.iter().any(|g| self.admin_groups.contains(g)) {
            Some(OrgRole::Admin)
        } else if groups.iter().any(|g| self.editor_groups.contains(g)) {
            Some(OrgRole::Editor)
        } else {
            None
        }
    }

    /// GET with size cap; discovery/keys are small; don't buffer unbounded.
    async fn get_limited(&self, url: &str) -> anyhow::Result<Vec<u8>> {
        const MAX: usize = 1 << 20;
        let mut resp = self.http.get(url).send().await?.error_for_status()?;
        anyhow::ensure!(
            resp.content_length().is_none_or(|n| n <= MAX as u64),
            "response from {url} is larger than 1 MiB"
        );
        // Read in chunks and stop at the cap, rather than buffering whatever arrives first.
        let mut out = Vec::new();
        while let Some(chunk) = resp.chunk().await? {
            anyhow::ensure!(
                out.len() + chunk.len() <= MAX,
                "response from {url} is larger than 1 MiB"
            );
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }

    async fn fetch_keys(
        &self,
        known_uri: Option<String>,
    ) -> anyhow::Result<(Option<String>, Vec<(String, DecodingKey)>)> {
        let uri = match known_uri {
            Some(u) => u,
            None => {
                let url = format!(
                    "{}/.well-known/openid-configuration",
                    self.issuer.trim_end_matches('/')
                );
                let doc: Value = serde_json::from_slice(&self.get_limited(&url).await?)?;
                if let Some(iss) = doc["issuer"].as_str() {
                    anyhow::ensure!(
                        iss.trim_end_matches('/') == self.issuer.trim_end_matches('/'),
                        "the discovery document names a different issuer"
                    );
                }
                match doc["jwks_uri"].as_str() {
                    Some(u) => u.to_string(),
                    None => return Ok((None, vec![])),
                }
            }
        };
        let set: JwkSet = serde_json::from_slice(&self.get_limited(&uri).await?)?;
        let keys = set
            .keys
            .iter()
            .filter_map(|jwk| {
                DecodingKey::from_jwk(jwk)
                    .ok()
                    .map(|k| (jwk.common.key_id.clone().unwrap_or_default(), k))
            })
            .collect();
        Ok((Some(uri), keys))
    }

    fn lookup(&self, kid: Option<&str>) -> Option<DecodingKey> {
        let c = self.cache.lock();
        match kid {
            Some(k) => c.keys.get(k).cloned(),
            None if c.keys.len() == 1 => c.keys.values().next().cloned(),
            None => None,
        }
    }

    /// Fetch `kid`; refresh once/min; single fetch; no lock across network.
    async fn key_for(&self, kid: Option<&str>) -> Option<DecodingKey> {
        if let Some(k) = self.lookup(kid) {
            return Some(k);
        }
        let _gate = self.refresh_gate.lock().await;
        // Another request may have refreshed while we waited.
        if let Some(k) = self.lookup(kid) {
            return Some(k);
        }
        let uri = {
            let mut c = self.cache.lock();
            if c.fetched
                .is_some_and(|t| t.elapsed() < Duration::from_secs(60))
            {
                return None;
            }
            c.fetched = Some(Instant::now());
            c.jwks_uri.clone()
        };
        match self.fetch_keys(uri).await {
            Ok((uri, keys)) => {
                let mut c = self.cache.lock();
                // Empty key set isn't rotation; keep old keys.
                if uri.is_some() && !keys.is_empty() {
                    c.jwks_uri = uri;
                    c.keys = keys.into_iter().collect();
                }
            }
            Err(e) => tracing::warn!("jwks fetch failed: {e}"),
        }
        self.lookup(kid)
    }

    pub async fn validate(&self, token: &str) -> Result<Value, ApiError> {
        let header = decode_header(token).map_err(|_| ApiError::unauthorized())?;
        if !matches!(
            header.alg,
            Algorithm::RS256
                | Algorithm::RS384
                | Algorithm::RS512
                | Algorithm::PS256
                | Algorithm::PS384
                | Algorithm::PS512
                | Algorithm::ES256
                | Algorithm::ES384
                | Algorithm::EdDSA
        ) {
            return Err(ApiError::unauthorized());
        }
        let key = self
            .key_for(header.kid.as_deref())
            .await
            .ok_or_else(ApiError::unauthorized)?;
        let mut v = Validation::new(header.alg);
        v.set_issuer(&[&self.issuer]);
        v.set_audience(&[&self.expected_aud]);
        v.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        v.validate_nbf = true;
        decode::<Value>(token, &key, &v)
            .map(|d| d.claims)
            .map_err(|e| {
                tracing::debug!("jwt rejected: {e}");
                ApiError::unauthorized()
            })
    }
}
