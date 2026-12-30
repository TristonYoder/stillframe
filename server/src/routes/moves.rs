//! Moving an organization to another server: the people to invite, the screen ids that changed,
//! offers that tell players to move, and the player a hosting gateway adopts for one.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    assignments::{self, Assignment, CapabilitiesInput, Mode},
    auth::Principal,
    error::{ApiError, ApiJson, ApiResult},
    models::{NodeRow, Output},
    ndi::WantedOutput,
    state::AppState,
    util::{new_id, now, random_token, sha256_hex},
};

const MAX_MOVES: usize = 1000;

/// Org admins signed in as themselves; API keys don't move people or players.
async fn admin(s: &AppState, p: &Principal) -> ApiResult<Principal> {
    if p.is_key() || p.is_device() {
        return Err(ApiError::forbidden().because("admin_required"));
    }
    let p = crate::auth::refreshed(s, p).await?;
    p.require_admin()?;
    Ok(p)
}

pub async fn people(State(s): State<AppState>, p: Principal) -> ApiResult<Json<Value>> {
    admin(&s, &p).await?;
    let rows: Vec<(String, Option<String>, Option<String>, String)> =
        sqlx::query_as("SELECT email, name, org_role, spaces FROM imported_people ORDER BY email")
            .fetch_all(&s.db)
            .await?;
    let names: std::collections::HashMap<String, String> =
        sqlx::query_as::<_, (String, String)>("SELECT id, name FROM spaces")
            .fetch_all(&s.db)
            .await?
            .into_iter()
            .collect();
    let people: Vec<Value> = rows
        .into_iter()
        .map(|(email, name, org_role, spaces)| {
            let spaces: Vec<Value> = serde_json::from_str::<Vec<Value>>(&spaces)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|v| {
                    let id = v["space_id"].as_str()?;
                    let name = names.get(id)?;
                    Some(json!({ "space_id": id, "space_name": name, "role": v["role"] }))
                })
                .collect();
            json!({ "email": email, "name": name, "org_role": org_role, "spaces": spaces })
        })
        .collect();
    Ok(Json(json!({ "people": people })))
}

pub async fn screens(State(s): State<AppState>, p: Principal) -> ApiResult<Json<Value>> {
    admin(&s, &p).await?;
    let rows: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT i.source_id, s.id, s.name, s.node_id FROM imported_screens i
         JOIN screens s ON s.id = i.screen_id ORDER BY s.name",
    )
    .fetch_all(&s.db)
    .await?;
    let screens: Vec<Value> = rows
        .into_iter()
        .map(|(source_id, screen_id, name, node)| {
            json!({ "source_id": source_id, "screen_id": screen_id, "name": name,
                    "has_device": node.is_some() })
        })
        .collect();
    Ok(Json(json!({ "screens": screens })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Offer {
    node_id: String,
    grant: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Offers {
    moves: Vec<Offer>,
    expires_at: Option<DateTime<Utc>>,
}

fn grant_ok(grant: &str) -> bool {
    (32..=200).contains(&grant.len())
        && grant
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

type MoveRow = (
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
);

fn expired(expires_at: Option<&str>) -> bool {
    expires_at.is_some_and(|e| e < now().as_str())
}

async fn listed(s: &AppState) -> ApiResult<Json<Value>> {
    let rows: Vec<MoveRow> = sqlx::query_as(
        "SELECT node_id, name, state, error, expires_at, updated_at FROM node_moves ORDER BY name",
    )
    .fetch_all(&s.db)
    .await?;
    let moves: Vec<Value> = rows
        .into_iter()
        .map(|(node_id, name, state, error, expires_at, updated_at)| {
            let waiting = matches!(state.as_str(), "offered" | "seen");
            let state = if waiting && expired(expires_at.as_deref()) {
                "expired".to_string()
            } else {
                state
            };
            json!({ "online": s.hub.is_online(&node_id), "node_id": node_id, "name": name,
                    "state": state, "error": error, "expires_at": expires_at,
                    "updated_at": updated_at })
        })
        .collect();
    Ok(Json(json!({ "moves": moves })))
}

pub async fn list(State(s): State<AppState>, p: Principal) -> ApiResult<Json<Value>> {
    admin(&s, &p).await?;
    listed(&s).await
}

/// Hands players their grants. The player alone decides where it goes: its built-in hosted server.
pub async fn offer(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<Offers>,
) -> ApiResult<Json<Value>> {
    let p = admin(&s, &p).await?;
    if input.moves.len() > MAX_MOVES || !input.moves.iter().all(|m| grant_ok(&m.grant)) {
        return Err(
            ApiError::bad_request("That move isn't valid. Start it again from Studio.")
                .because("move_invalid"),
        );
    }
    let expires = input.expires_at.map(crate::util::stamp);
    let mut tx = crate::auth::begin_org_admin(&s, &p).await?;
    for m in &input.moves {
        let name: Option<String> = sqlx::query_scalar("SELECT name FROM nodes WHERE id = ?")
            .bind(&m.node_id)
            .fetch_optional(&mut *tx)
            .await?;
        let name = name.ok_or_else(|| ApiError::missing(crate::error::missing::DEVICE))?;
        sqlx::query(
            "INSERT OR REPLACE INTO node_moves (node_id, name, move_grant, state, expires_at, updated_at)
             VALUES (?, ?, ?, 'offered', ?, ?)",
        )
        .bind(&m.node_id)
        .bind(name)
        .bind(&m.grant)
        .bind(&expires)
        .bind(now())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    for m in &input.moves {
        s.hub
            .send_node(&m.node_id, &json!({ "type": "move_offered" }));
    }
    let ids: Vec<&str> = input.moves.iter().map(|m| m.node_id.as_str()).collect();
    crate::audit::record(
        &s,
        Some(&p),
        "move.offered",
        None,
        json!({ "node_ids": ids }),
    )
    .await;
    listed(&s).await
}

/// Cancels a move that hasn't happened, or clears a finished one.
pub async fn cancel(
    State(s): State<AppState>,
    p: Principal,
    Path(node_id): Path<String>,
) -> ApiResult<StatusCode> {
    let p = admin(&s, &p).await?;
    let mut tx = crate::auth::begin_org_admin(&s, &p).await?;
    sqlx::query("DELETE FROM node_moves WHERE node_id = ?")
        .bind(&node_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    crate::audit::record(&s, Some(&p), "move.cancelled", Some(&node_id), json!({})).await;
    Ok(StatusCode::NO_CONTENT)
}

fn device(p: &Principal) -> ApiResult<String> {
    p.node_id
        .clone()
        .filter(|_| p.is_device())
        .ok_or_else(ApiError::forbidden)
}

/// What the player asks for on connecting: 204 when there is nothing to do.
pub async fn device_get(State(s): State<AppState>, p: Principal) -> ApiResult<Response> {
    let id = device(&p)?;
    let row: Option<(Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT move_grant, expires_at FROM node_moves WHERE node_id = ? AND state IN ('offered', 'seen')",
    )
    .bind(&id)
    .fetch_optional(&s.db)
    .await?;
    let Some((Some(grant), expires_at)) = row else {
        return Ok(StatusCode::NO_CONTENT.into_response());
    };
    if expired(expires_at.as_deref()) {
        return Ok(StatusCode::NO_CONTENT.into_response());
    }
    sqlx::query("UPDATE node_moves SET state = 'seen', updated_at = ? WHERE node_id = ?")
        .bind(now())
        .bind(&id)
        .execute(&s.db)
        .await?;
    Ok(super::no_store(
        Json(json!({ "grant": grant })).into_response(),
    ))
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Moved,
    Failed,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    state: Outcome,
    error: Option<String>,
}

/// The player's answer. Once it has moved, its pairing here ends.
pub async fn device_report(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<Report>,
) -> ApiResult<StatusCode> {
    let id = device(&p)?;
    let (state, error) = match input.state {
        Outcome::Moved => ("moved", None),
        Outcome::Failed => (
            "failed",
            input.error.map(|e| e.chars().take(200).collect::<String>()),
        ),
    };
    let known = sqlx::query(
        "UPDATE node_moves SET state = ?, error = ?, move_grant = NULL, updated_at = ?
         WHERE node_id = ? AND state IN ('offered', 'seen')",
    )
    .bind(state)
    .bind(error)
    .bind(now())
    .bind(&id)
    .execute(&s.db)
    .await?;
    if known.rows_affected() == 0 || state == "failed" {
        return Ok(StatusCode::NO_CONTENT);
    }
    super::nodes::device_disconnect(State(s), p).await
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Single,
    Node,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Adopt {
    name: String,
    model: Option<String>,
    kind: Kind,
    #[serde(default)]
    mode: Mode,
    outputs: Vec<Output>,
    #[serde(default)]
    capabilities: Option<CapabilitiesInput>,
    #[serde(default)]
    wanted_outputs: Vec<WantedOutput>,
    assignments: Vec<Assignment>,
    /// The admin who made the grant.
    created_by: String,
    /// The player an earlier try made, whose answer never arrived.
    replaces_node_id: Option<String>,
}

fn not_adoptable() -> ApiError {
    ApiError::unprocessable("invalid_move", "That screen setup can't be moved.")
        .because("move_invalid")
}

/// `POST /v1/players/adopt`: a player the hosting gateway let in with a move grant. It takes only
/// screens without a device, so a grant can never push another player off a screen.
pub async fn adopt(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<Adopt>,
) -> ApiResult<Response> {
    if !p.service {
        return Err(ApiError::forbidden().because("service_only"));
    }
    if input.outputs.len() > 64 || input.assignments.len() > 64 || input.wanted_outputs.len() > 16 {
        return Err(not_adoptable());
    }
    let name = crate::util::clean_name(&input.name).map_err(|_| not_adoptable())?;
    if let Some(old) = &input.replaces_node_id {
        remove(&s, old).await?;
    }
    crate::limits::quota(
        &s,
        "SELECT COUNT(*) FROM nodes",
        crate::limits::MAX_NODES,
        "devices",
    )
    .await?;
    let single = matches!(input.kind, Kind::Single);
    let capabilities = match input.capabilities {
        Some(c) => Some(serde_json::to_string(&assignments::checked_capabilities(
            c,
        )?)?),
        None => None,
    };
    let node_id = new_id();
    let token = random_token(32);
    let created = now();
    let node = NodeRow {
        id: node_id.clone(),
        name: name.clone(),
        model: input.model.map(|m| m.chars().take(100).collect()),
        os_version: None,
        app_version: None,
        outputs: serde_json::to_string(&input.outputs)?,
        single,
        created_at: created.clone(),
        last_seen_at: None,
        mode: input.mode.as_str().into(),
        assignments_version: 0,
        applied_assignments_version: 0,
        capabilities,
        max_screens: input.outputs.len().max(1) as i64,
        wanted_outputs: serde_json::to_string(&input.wanted_outputs)?,
    };
    assignments::validate(&s, &node, &input.assignments).await?;
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query(
        "INSERT INTO nodes (id, name, model, token_hash, outputs, single, mode, capabilities, wanted_outputs,
         created_at, created_by) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&node.id)
    .bind(&node.name)
    .bind(&node.model)
    .bind(sha256_hex(token.as_bytes()))
    .bind(&node.outputs)
    .bind(single)
    .bind(&node.mode)
    .bind(&node.capabilities)
    .bind(&node.wanted_outputs)
    .bind(&created)
    .bind(&input.created_by)
    .execute(&mut *tx)
    .await?;
    let applied = assignments::apply_set(&mut tx, &node, &input.assignments, "move", true).await?;
    sqlx::query(
        "INSERT OR IGNORE INTO node_spaces (node_id, space_id) SELECT ?, ss.space_id FROM screen_spaces ss
         JOIN screens sc ON sc.id = ss.screen_id JOIN spaces sp ON sp.id = ss.space_id
         WHERE sc.node_id = ? AND NOT sp.everyone",
    )
    .bind(&node_id)
    .bind(&node_id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    assignments::announce(&s, &node, &applied).await;
    super::screens::node_updated(&s, &node_id).await;
    crate::schedule::refresh_clashes(&s, None).await?;
    crate::audit::record(
        &s,
        Some(&p),
        "move.player_adopted",
        Some(&node_id),
        json!({ "name": name }),
    )
    .await;
    let screen: Option<(String, String)> =
        sqlx::query_as("SELECT id, name FROM screens WHERE node_id = ? ORDER BY name LIMIT 1")
            .bind(&node_id)
            .fetch_optional(&s.db)
            .await?;
    let mut spaces = match &screen {
        Some((id, _)) => crate::reach::screen_space_ids(&s, id).await?,
        None => s.node_spaces(&node_id).await,
    };
    spaces.sort();
    let mut body = json!({
        "status": "claimed",
        "node_id": node_id,
        "node_name": name,
        "org_name": s.org_name(),
        "space_ids": spaces,
        "theme": super::device::theme_for(&s, &spaces).await?,
        "logos": super::device::logos_json(&s, &spaces).await?,
        "device_token": token,
    });
    if let Some((id, screen_name)) = screen {
        body["screen_id"] = json!(id);
        body["screen_name"] = json!(screen_name);
    }
    Ok(super::no_store(
        (StatusCode::CREATED, Json(body)).into_response(),
    ))
}

/// Drops an adopted player that never collected its place.
async fn remove(s: &AppState, node_id: &str) -> ApiResult<()> {
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    super::nodes::tombstone(&mut tx, node_id, "replaced").await?;
    sqlx::query("DELETE FROM assignments WHERE node_id = ?")
        .bind(node_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE screens SET node_id = NULL WHERE node_id = ?")
        .bind(node_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM nodes WHERE id = ?")
        .bind(node_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    s.forget_device_tokens(node_id);
    s.hub.close_node(node_id);
    Ok(())
}
