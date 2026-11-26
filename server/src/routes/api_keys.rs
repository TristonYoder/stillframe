//! API keys for control surfaces. A key is minted by a signed-in person, directly or by claiming a code that
//! the surface displayed (like pairing a device). It never exceeds what its creator held when it was minted.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::FromRow;

use crate::{
    auth::{Kind, Principal, Role, KEY_PREFIX},
    error::{ApiError, ApiJson, ApiResult},
    state::AppState,
    util::{new_id, now, random_token, sha256_hex},
};

#[derive(Deserialize)]
pub struct KeyInput {
    name: String,
    /// viewer, editor (default) or admin (server admins only).
    role: Option<Role>,
    /// Teams the key acts for. Absent: every team the creator holds the role in (all teams for a server admin).
    team_ids: Option<Vec<String>>,
    expires_at: Option<DateTime<Utc>>,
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
        self.team_ids = self.team_ids_json.as_deref().and_then(|j| serde_json::from_str(j).ok());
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

/// Validates the request against what `p` holds and inserts the key. Returns the key and its token (shown once).
async fn mint(s: &AppState, p: &Principal, input: &KeyInput) -> ApiResult<(ApiKey, String)> {
    require_person(p)?;
    let name = input.name.trim();
    if name.is_empty() {
        return Err(ApiError::bad_request("name must not be empty").because("name_empty"));
    }
    if input.expires_at.is_some_and(|e| e <= Utc::now()) {
        return Err(ApiError::unprocessable("invalid_expiry", "expires_at must be in the future"));
    }
    let role = input.role.unwrap_or(Role::Editor);
    let all_teams: Vec<(String,)> = sqlx::query_as("SELECT id FROM teams ORDER BY id").fetch_all(&s.db).await?;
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
                    return Err(ApiError::unprocessable("invalid_team", "team does not exist").with("team", bad));
                }
                if let Some(bad) = ids.iter().find(|t| p.role_in(t).is_none_or(|r| r < role)) {
                    return Err(ApiError::unprocessable("team_not_held", format!("you do not hold the {} role in that team", role_name(role))).with("team", bad));
                }
                Some(ids)
            }
            // A server admin's default key follows every team, including ones made later.
            None if p.server_admin => None,
            None => Some(p.memberships.iter().filter(|m| m.role >= role).map(|m| m.team_id.clone()).collect()),
        }
    };
    if role != Role::Admin && team_ids.as_ref().is_some_and(|t| t.is_empty()) {
        return Err(ApiError::unprocessable("no_teams", format!("you hold no team with the {} role", role_name(role))));
    }
    let id = new_id();
    let token = format!("{KEY_PREFIX}{}", random_token(32));
    sqlx::query(
        "INSERT INTO api_keys (id, name, token_hash, role, team_ids, created_by, created_by_name, created_at, expires_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(name)
    .bind(sha256_hex(token.as_bytes()))
    .bind(role_name(role))
    .bind(team_ids.as_ref().map(serde_json::to_string).transpose()?)
    .bind(&p.subject)
    .bind(&p.display_name)
    .bind(now())
    .bind(input.expires_at.map(|e| e.to_rfc3339_opts(SecondsFormat::Millis, true)))
    .execute(&s.db)
    .await?;
    Ok((fetch(s, &id).await?, token))
}

async fn fetch(s: &AppState, id: &str) -> ApiResult<ApiKey> {
    let key: Option<ApiKey> = sqlx::query_as(&format!("SELECT {COLUMNS} FROM api_keys WHERE id = ?")).bind(id).fetch_optional(&s.db).await?;
    Ok(key.ok_or_else(ApiError::not_found)?.parse())
}

pub async fn create(State(s): State<AppState>, p: Principal, ApiJson(input): ApiJson<KeyInput>) -> ApiResult<(StatusCode, Json<Value>)> {
    let (key, token) = mint(&s, &p, &input).await?;
    Ok((StatusCode::CREATED, Json(json!({ "key": key, "token": token }))))
}

/// Server admins see every key; everyone else sees their own.
pub async fn list(State(s): State<AppState>, p: Principal) -> ApiResult<Json<Vec<ApiKey>>> {
    require_person(&p)?;
    let rows: Vec<ApiKey> = if p.server_admin {
        sqlx::query_as(&format!("SELECT {COLUMNS} FROM api_keys ORDER BY created_at DESC, id")).fetch_all(&s.db).await?
    } else {
        sqlx::query_as(&format!("SELECT {COLUMNS} FROM api_keys WHERE created_by = ? ORDER BY created_at DESC, id"))
            .bind(&p.subject)
            .fetch_all(&s.db)
            .await?
    };
    Ok(Json(rows.into_iter().map(ApiKey::parse).collect()))
}

/// A server admin revokes any key; others revoke their own. Takes effect on the key's next request.
pub async fn delete(State(s): State<AppState>, p: Principal, Path(id): Path<String>) -> ApiResult<StatusCode> {
    require_person(&p)?;
    let key = fetch(&s, &id).await?;
    if !p.server_admin && key.created_by != p.subject {
        return Err(ApiError::not_found());
    }
    sqlx::query("DELETE FROM api_keys WHERE id = ?").bind(&id).execute(&s.db).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct ClaimInput {
    code: String,
    #[serde(flatten)]
    key: KeyInput,
}

/// Claims the code a control surface is displaying. The surface collects the key by polling `/v1/pairing/{id}`.
pub async fn claim(State(s): State<AppState>, p: Principal, ApiJson(input): ApiJson<ClaimInput>) -> ApiResult<(StatusCode, Json<Value>)> {
    require_person(&p)?;
    let code = input.code.trim().to_uppercase();
    let pairing: Option<(String,)> = sqlx::query_as(
        "SELECT id FROM pairings WHERE code = ? AND kind = 'control' AND expires_at > ? AND api_key_id IS NULL ORDER BY created_at DESC LIMIT 1",
    )
    .bind(&code)
    .bind(now())
    .fetch_optional(&s.db)
    .await?;
    let (pairing_id,) = pairing.ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "pairing_not_found", "unknown or expired code"))?;
    let (key, token) = mint(&s, &p, &input.key).await?;
    let res = sqlx::query("UPDATE pairings SET api_key_id = ?, api_key_token = ? WHERE id = ? AND api_key_id IS NULL")
        .bind(&key.id)
        .bind(&token)
        .bind(&pairing_id)
        .execute(&s.db)
        .await?;
    if res.rows_affected() == 0 {
        sqlx::query("DELETE FROM api_keys WHERE id = ?").bind(&key.id).execute(&s.db).await?;
        return Err(ApiError::new(StatusCode::NOT_FOUND, "pairing_not_found", "unknown or expired code"));
    }
    Ok((StatusCode::CREATED, Json(json!({ "key": key }))))
}
