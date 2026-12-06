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

const KEY_BODY_LEN: usize = 48; // 24 random bytes, hex
const KEY_CHECK_LEN: usize = 8; // 4 bytes of SHA-256 over prefix + body, hex

/// A new key: `sfk_` + 192 random bits (hex) + an 8 hex checksum. The checksum lets a typo or a scanner's false
/// positive be refused (and recognised by secret scanners) without a database lookup; it adds no secrecy.
pub fn generate_key() -> String {
    let mut raw = [0u8; KEY_BODY_LEN / 2];
    rand::fill(&mut raw[..]);
    let body = hex::encode(raw);
    format!("{KEY_PREFIX}{body}{}", key_checksum(&body))
}

fn key_checksum(body: &str) -> String {
    hex::encode(
        &sha2::Sha256::digest(format!("{KEY_PREFIX}{body}").as_bytes())[..KEY_CHECK_LEN / 2],
    )
}

/// True when `token` has the key shape and its checksum matches.
pub fn key_well_formed(token: &str) -> bool {
    let Some(rest) = token.strip_prefix(KEY_PREFIX) else {
        return false;
    };
    if rest.len() != KEY_BODY_LEN + KEY_CHECK_LEN
        || !rest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return false;
    }
    let (body, check) = rest.split_at(KEY_BODY_LEN);
    bool::from(key_checksum(body).as_bytes().ct_eq(check.as_bytes()))
}

/// A guest remote link token: `sgr_` + 192 random bits (hex) + an 8 hex checksum. Hashed at rest.
pub const GUEST_PREFIX: &str = "sgr_";
const GUEST_BODY_LEN: usize = 48;
const GUEST_CHECK_LEN: usize = 8;

pub fn generate_guest_token() -> String {
    let mut raw = [0u8; GUEST_BODY_LEN / 2];
    rand::fill(&mut raw[..]);
    let body = hex::encode(raw);
    format!("{GUEST_PREFIX}{body}{}", guest_checksum(&body))
}

fn guest_checksum(body: &str) -> String {
    hex::encode(
        &sha2::Sha256::digest(format!("{GUEST_PREFIX}{body}").as_bytes())[..GUEST_CHECK_LEN / 2],
    )
}

pub fn guest_well_formed(token: &str) -> bool {
    let Some(rest) = token.strip_prefix(GUEST_PREFIX) else {
        return false;
    };
    if rest.len() != GUEST_BODY_LEN + GUEST_CHECK_LEN
        || !rest
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return false;
    }
    let (body, check) = rest.split_at(GUEST_BODY_LEN);
    bool::from(guest_checksum(body).as_bytes().ct_eq(check.as_bytes()))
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
    /// When the token this principal was built from expires (unix seconds), for OIDC users: their open sockets end then.
    pub token_exp: Option<i64>,
    /// For an API key, the person who made it: budgets are shared with them so many keys are not many allowances.
    pub owner: Option<String>,
    /// A guest remote link is scoped to this one screen.
    pub guest_screen_id: Option<String>,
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

    /// The space someone acts through on a screen (for the activity log): the one they hold the most in.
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

    /// The identity a per-person limit counts. A key's `owner` is the subject of the person who made it
    /// (`api_keys.created_by`, verbatim from their OIDC `sub`), so the key and that person's own sessions share one
    /// allowance. Everyone else is counted by their own subject.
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
            // The address the device last called from: only a hint, for telling whether a new TV is on the same network.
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

/// A principal for calls that are not scoped to one org (`/v1/me/organizations` and friends):
/// `X-Organization` is not checked.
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
    // A guest remote link reaches only the screen-scoped routes it was made for, whichever extractor asks.
    if p.is_guest() && !guest_path_allowed(&parts.method, parts.uri.path()) {
        return Err(ApiError::forbidden().because("guest_not_allowed"));
    }
    // A monitor key reads metrics and nothing else, whatever a handler would otherwise let any signed-in caller do.
    if p.monitor && !matches!(parts.uri.path(), "/v1/metrics" | "/v1/me") {
        return Err(ApiError::forbidden());
    }
    // Every write draws on its principal's budget, so no credential can write at unbounded speed.
    if !matches!(
        parts.method,
        axum::http::Method::GET | axum::http::Method::HEAD | axum::http::Method::OPTIONS
    ) {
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

/// `?token=` exists for clients that cannot set headers: a media player fetching a blob, and a WebSocket upgrade.
/// Anywhere else a token in a URL would only leak into proxy logs and referrers, so it is ignored there.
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

pub async fn authenticate(state: &AppState, token: &str) -> Result<Principal, ApiError> {
    if let Some(boot) = &state.bootstrap {
        if bool::from(boot.as_bytes().ct_eq(token.as_bytes())) {
            return Ok(Principal {
                kind: Kind::Bootstrap,
                subject: "bootstrap".into(),
                display_name: Some("Server Admin".into()),
                email: None,
                org_role: Some(OrgRole::Admin),
                memberships: vec![],
                node_id: None,
                monitor: false,
                token_exp: None,
                owner: None,
                guest_screen_id: None,
            });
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
            owner: None,
            guest_screen_id: None,
        });
    }

    if token.matches('.').count() != 2 {
        // A device token that was revoked says why, so a TV that was offline at the time can show the right notice.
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

/// The principal for an API key: its role on its spaces, at the key's own pace (no identity provider involved).
async fn key_principal(state: &AppState, hash: &str) -> Result<Principal, ApiError> {
    #[allow(clippy::type_complexity)]
    let row: Option<(String, String, String, Option<String>, Option<String>, String)> =
        sqlx::query_as("SELECT id, name, role, space_ids, expires_at, created_by FROM api_keys WHERE token_hash = ?").bind(hash).fetch_optional(&state.db).await?;
    let (id, name, role, space_ids, expires_at, owner) = row.ok_or_else(ApiError::unauthorized)?;
    if expires_at.is_some_and(|e| e.as_str() <= now().as_str()) {
        return Err(ApiError::unauthorized());
    }
    let monitor = role == "monitor";
    let role = SpaceRole::parse(&role);
    let subject = format!("apikey:{id}");
    // An admin key for every space is an org admin.
    let org_role =
        (role == Some(SpaceRole::Admin) && space_ids.is_none()).then_some(OrgRole::Admin);
    let mut memberships = vec![];
    if let (Some(role), None) = (role, org_role) {
        // NULL means every space. A value that is present but unreadable must not widen into "every space": it means none.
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
            .map(|(space_id, space_name)| Membership {
                space_id,
                space_name,
                role,
            })
            .collect();
    }
    let due = {
        let mut touched = state.touched.lock();
        let due = touched
            .get(&subject)
            .is_none_or(|t| t.elapsed() > Duration::from_secs(60));
        if due {
            touched.insert(subject.clone(), Instant::now());
        }
        due
    };
    if due {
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
        owner: Some(owner),
        guest_screen_id: None,
    })
}

async fn guest_principal(state: &AppState, hash: &str) -> Result<Principal, ApiError> {
    let row: Option<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT id, screen_id, expires_at, revoked_at FROM guest_links WHERE token_hash = ?",
    )
    .bind(hash)
    .fetch_optional(&state.db)
    .await?;
    let (id, screen_id, expires_at, revoked_at) = row.ok_or_else(ApiError::unauthorized)?;
    if revoked_at.is_some() || expires_at.as_str() <= now().as_str() {
        return Err(ApiError::unauthorized());
    }
    let subject = format!("guest:{id}");
    let due = {
        let mut touched = state.touched.lock();
        let due = touched
            .get(&subject)
            .is_none_or(|t| t.elapsed() > Duration::from_secs(60));
        if due {
            touched.insert(subject.clone(), Instant::now());
        }
        due
    };
    if due {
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
        owner: None,
        guest_screen_id: Some(screen_id),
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
    let idp_groups: Vec<String> = match claims.get(&oidc.groups_claim) {
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect(),
        Some(Value::String(s)) => vec![s.clone()],
        _ => vec![],
    };
    let org_role = if idp_groups.iter().any(|g| oidc.admin_groups.contains(g)) {
        Some(OrgRole::Admin)
    } else if idp_groups.iter().any(|g| oidc.editor_groups.contains(g)) {
        Some(OrgRole::Editor)
    } else {
        None
    };

    // An invitation counts only for an address the provider says it has verified.
    if claims["email_verified"].as_bool() == Some(true) {
        if let Some(email) = &email {
            claim_invites(state, &subject, email).await?;
        }
    }
    let memberships = memberships_of(state, &subject, &idp_groups).await?;

    let due = {
        let mut touched = state.touched.lock();
        let due = touched
            .get(&subject)
            .is_none_or(|t| t.elapsed() > Duration::from_secs(60));
        if due {
            touched.insert(subject.clone(), Instant::now());
        }
        due
    };
    if due {
        let res = sqlx::query(
            "INSERT INTO users (subject, display_name, email, last_seen_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(subject) DO UPDATE SET display_name = ?2, email = ?3, last_seen_at = ?4",
        )
        .bind(&subject)
        .bind(&display_name)
        .bind(&email)
        .bind(now())
        .execute(&state.db)
        .await;
        if let Err(e) = res {
            tracing::warn!("user upsert failed: {e}");
        }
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
        // A NumericDate may be fractional (RFC 7519): floor it, so a socket still ends at the token's expiry.
        token_exp: claims["exp"]
            .as_i64()
            .or_else(|| claims["exp"].as_f64().map(|f| f.floor() as i64)),
        owner: None,
        guest_screen_id: None,
    })
}

/// Turns every invitation for this address into membership. The higher of the two roles wins.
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
    let invites: Vec<(String, String)> =
        sqlx::query_as("DELETE FROM space_invites WHERE email = ? RETURNING space_id, role")
            .bind(&email)
            .fetch_all(&mut *tx)
            .await?;
    for (space_id, role) in invites {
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

/// A person's space roles: sign-in group bindings and membership (the highest wins), then the Everyone rule.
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

pub struct Oidc {
    pub issuer: String,
    pub client_id: Option<String>,
    /// What `aud` must contain: `audience`, else `client_id`. Never absent: the server refuses to start without one.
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
    /// Fails when neither `audience` nor `client_id` is given: without one, any token the issuer signed for some
    /// other application would be accepted here.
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

    /// GET with a size cap: discovery and key documents are small, and a misbehaving endpoint must not make us buffer more.
    async fn get_limited(&self, url: &str) -> anyhow::Result<Vec<u8>> {
        let bytes = self
            .http
            .get(url)
            .send()
            .await?
            .error_for_status()?
            .bytes()
            .await?;
        anyhow::ensure!(
            bytes.len() <= 1 << 20,
            "response from {url} is larger than 1 MiB"
        );
        Ok(bytes.to_vec())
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

    /// The signing key for `kid`. A miss refreshes the key set, at most once a minute, with a single fetch in
    /// flight; the cache lock is never held across the network call.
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
                // An empty key set (a bad answer, not a real rotation) must not lock everyone out: keep what we had.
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
