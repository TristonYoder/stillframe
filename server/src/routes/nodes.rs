use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::Deserialize;
use serde_json::json;

use crate::{
    access,
    assignments::Mode,
    auth::Principal,
    error::{ApiError, ApiJson, ApiQuery, ApiResult},
    models::{Node, NodeRow, Output, ScreenRow, NODE_COLUMNS, SCREEN_COLUMNS},
    reach::World,
    state::AppState,
};

pub async fn fetch_row(s: &AppState, id: &str) -> ApiResult<NodeRow> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {NODE_COLUMNS} FROM nodes WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(&s.db)
    .await?
    .ok_or_else(ApiError::not_found)
}

pub fn outputs_of(row: &NodeRow) -> Vec<Output> {
    serde_json::from_str(&row.outputs).unwrap_or_default()
}

pub async fn screen_ids(s: &AppState, node_id: &str) -> ApiResult<Vec<String>> {
    let rows: Vec<(String,)> =
        sqlx::query_as("SELECT id FROM screens WHERE node_id = ? ORDER BY name, id")
            .bind(node_id)
            .fetch_all(&s.db)
            .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

async fn paired_spaces(s: &AppState, node_id: &str) -> ApiResult<Vec<String>> {
    let rows: Vec<(String,)> =
        sqlx::query_as("SELECT space_id FROM node_spaces WHERE node_id = ? ORDER BY space_id")
            .bind(node_id)
            .fetch_all(&s.db)
            .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// Whether the caller can see the device: through a screen it plays, controls or watches, or a space it was paired
/// into.
pub async fn can_see(s: &AppState, p: &Principal, w: &World, node_id: &str) -> bool {
    if p.is_org_admin() {
        return true;
    }
    let spaces = s.node_spaces(node_id).await;
    access::can_see_node(p, w, [], &spaces)
}

/// A device the caller can see; 404 otherwise.
pub async fn visible(s: &AppState, p: &Principal, node_id: &str) -> ApiResult<NodeRow> {
    super::assignments::require_user(p)?;
    let row = fetch_row(s, node_id).await?;
    if !can_see(s, p, &World::load(s).await?, node_id).await {
        return Err(ApiError::not_found());
    }
    Ok(row)
}

/// Remembers why a node's token stops working, so the device can be told on its next call. Run before the node row
/// goes (or its token changes), in the same transaction.
pub async fn tombstone(
    tx: &mut sqlx::SqliteConnection,
    node_id: &str,
    reason: &str,
) -> ApiResult<()> {
    let hash: Option<String> = sqlx::query_scalar("SELECT token_hash FROM nodes WHERE id = ?")
        .bind(node_id)
        .fetch_optional(&mut *tx)
        .await?;
    // A device that never collected its token has nothing to be told.
    if let Some(h) = hash.filter(|h| !h.starts_with("pending:")) {
        sqlx::query("INSERT OR REPLACE INTO revoked_tokens (token_hash, reason, created_at) VALUES (?, ?, ?)")
            .bind(h)
            .bind(reason)
            .bind(crate::util::now())
            .execute(&mut *tx)
            .await?;
    }
    let cutoff = (chrono::Utc::now() - chrono::Duration::days(90))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    sqlx::query("DELETE FROM revoked_tokens WHERE created_at < ?")
        .bind(cutoff)
        .execute(&mut *tx)
        .await?;
    Ok(())
}

pub async fn to_node(s: &AppState, row: NodeRow) -> ApiResult<Node> {
    let paired_by: Option<String> = sqlx::query_scalar(
        "SELECT COALESCE(u.display_name, u.email) FROM nodes n JOIN users u ON u.subject = n.created_by WHERE n.id = ?",
    )
    .bind(&row.id)
    .fetch_optional(&s.db)
    .await?
    .flatten();
    let screen_ids = screen_ids(s, &row.id).await?;
    let space_ids = paired_spaces(s, &row.id).await?;
    let outputs = outputs_of(&row);
    let capabilities = crate::assignments::capabilities_of(&row);
    Ok(Node {
        online: s.hub.is_online(&row.id),
        status: s.node_statuses.lock().get(&row.id).cloned(),
        id: row.id,
        name: row.name,
        model: row.model,
        os_version: row.os_version,
        app_version: row.app_version,
        outputs,
        screen_ids,
        space_ids,
        mode: row.mode,
        assignments_version: row.assignments_version,
        applied_assignments_version: row.applied_assignments_version,
        capabilities,
        last_seen_at: row.last_seen_at,
        created_at: row.created_at,
        paired_by,
    })
}

pub async fn list(State(s): State<AppState>, p: Principal) -> ApiResult<Json<Vec<Node>>> {
    super::assignments::require_user(&p)?;
    let rows: Vec<NodeRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {NODE_COLUMNS} FROM nodes ORDER BY name"
    )))
    .fetch_all(&s.db)
    .await?;
    let w = World::load(&s).await?;
    let mut out = vec![];
    for row in rows {
        if can_see(&s, &p, &w, &row.id).await {
            out.push(to_node(&s, row).await?);
        }
    }
    Ok(Json(out))
}

pub async fn get(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<Json<Node>> {
    let row = visible(&s, &p, &id).await?;
    Ok(Json(to_node(&s, row).await?))
}

#[derive(Deserialize)]
pub struct NodePatch {
    name: Option<String>,
    mode: Option<Mode>,
}

/// Node edits that touch no screen are admin only.
pub async fn patch(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<NodePatch>,
) -> ApiResult<Json<Node>> {
    p.require_admin()?;
    let row = fetch_row(&s, &id).await?;
    if let Some(name) = &input.name {
        if name.trim().is_empty() {
            return Err(ApiError::bad_request("name must not be empty").because("name_empty"));
        }
        sqlx::query("UPDATE nodes SET name = ? WHERE id = ?")
            .bind(name.trim())
            .bind(&id)
            .execute(&s.db)
            .await?;
    }
    if let Some(mode) = input.mode.filter(|m| *m != Mode::parse(&row.mode)) {
        let by = p.subject.clone();
        crate::assignments::set_mode(&s, row, mode, &by, false).await?;
    } else {
        s.broadcast_node(&id, &json!({ "type": "node_updated", "node_id": id }))
            .await;
    }
    Ok(Json(to_node(&s, fetch_row(&s, &id).await?).await?))
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ScreensMode {
    #[default]
    Keep,
    Delete,
}

impl ScreensMode {
    fn as_str(&self) -> &'static str {
        match self {
            ScreensMode::Keep => "keep",
            ScreensMode::Delete => "delete",
        }
    }
}

#[derive(Deserialize, Default, Clone, Copy)]
#[serde(rename_all = "snake_case")]
pub enum UnpairReason {
    #[default]
    Removed,
    Disconnected,
}

impl UnpairReason {
    fn as_str(self) -> &'static str {
        match self {
            UnpairReason::Removed => "removed",
            UnpairReason::Disconnected => "disconnected",
        }
    }
}

#[derive(Deserialize, Default)]
pub struct DeleteQuery {
    #[serde(default)]
    screens: ScreensMode,
    /// What the device is told: `removed` (the default) or `disconnected` (Studio's Disconnect).
    #[serde(default)]
    reason: UnpairReason,
}

/// Org admin deletion of a device. `screens=keep` leaves its screens unplaced; `screens=delete`
/// deletes them through the same code path as `DELETE /v1/screens/{id}`.
pub async fn delete(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiQuery(q): ApiQuery<DeleteQuery>,
) -> ApiResult<StatusCode> {
    fetch_row(&s, &id).await?;
    // An org admin, or an admin of every space the device's screens are in.
    let audience = s.node_spaces(&id).await;
    access::require_device_admin(&p, &crate::reach::without_everyone(&s, &audience).await?)?;
    let reason = q.reason.as_str();
    let rows: Vec<ScreenRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {SCREEN_COLUMNS} FROM screens WHERE node_id = ?"
    )))
    .bind(&id)
    .fetch_all(&s.db)
    .await?;
    let screen_ids: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
    let keep = matches!(q.screens, ScreensMode::Keep);
    let removed_by_helper = if keep {
        let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
        tombstone(&mut tx, &id, reason).await?;
        sqlx::query("DELETE FROM assignments WHERE node_id = ?")
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE screens SET node_id = NULL WHERE node_id = ?")
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM nodes WHERE id = ?")
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        false
    } else {
        crate::routes::screens::delete_rows_because(&s, &p, rows, Some(&id), reason)
            .await?
            .removed_node
            .is_some()
    };

    // The screen-deletion helper has already done this when it unpairs the node as part of `screens=delete`.
    if !removed_by_helper {
        s.forget_device_tokens(&id);
        s.node_statuses.lock().remove(&id);
        s.hub
            .send_node(&id, &json!({ "type": "unpaired", "reason": reason }));
        s.hub.close_node(&id);
        s.hub.broadcast_spaces(
            &audience,
            &json!({ "type": "node_updated", "node_id": &id }),
        );
    }
    if keep {
        for screen_id in &screen_ids {
            s.statuses.lock().remove(screen_id);
            let offline = crate::routes::screens::offline_message(&s, screen_id).await;
            s.broadcast_screen(screen_id, &offline).await;
            s.hub.send_subscribers(screen_id, Some(&id), &offline);
            s.broadcast_screen(
                screen_id,
                &json!({ "type": "screen_updated", "screen_id": screen_id }),
            )
            .await;
        }
    }
    let (action, kind) = match q.reason {
        UnpairReason::Removed => ("node.deleted", None),
        UnpairReason::Disconnected => ("node.disconnected", Some("device_disconnected")),
    };
    crate::audit::record(
        &s,
        Some(&p),
        action,
        Some(&id),
        json!({ "screens": q.screens.as_str(), "screen_ids": screen_ids, "by": "studio" }),
    )
    .await;
    // The screens that stay say so in their own Activity list.
    if let (Some(kind), true) = (kind, keep) {
        let w = World::load(&s).await?;
        for screen_id in &screen_ids {
            crate::notices::log(
                &s,
                screen_id,
                kind,
                &crate::notices::Actor::of(&p, &w, screen_id),
                json!({ "node_id": id, "by": "studio" }),
            )
            .await;
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /v1/device`: the device drops itself (the TV's Screen Options). Its screens stay as No device; the token
/// stops working and is remembered as `disconnected`. A device can only detach, never delete a screen.
pub async fn device_disconnect(State(s): State<AppState>, p: Principal) -> ApiResult<StatusCode> {
    let Some(id) = p.node_id.clone().filter(|_| p.is_device()) else {
        return Err(ApiError::forbidden());
    };
    let row = fetch_row(&s, &id).await?;
    let audience = s.node_spaces(&id).await;
    let screen_ids = screen_ids(&s, &id).await?;
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    tombstone(&mut tx, &id, "disconnected").await?;
    sqlx::query("DELETE FROM assignments WHERE node_id = ?")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE screens SET node_id = NULL WHERE node_id = ?")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM nodes WHERE id = ?")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    s.forget_device_tokens(&id);
    s.node_statuses.lock().remove(&id);
    s.hub.close_node(&id);
    s.hub.broadcast_spaces(
        &audience,
        &json!({ "type": "node_updated", "node_id": &id }),
    );
    let actor = crate::notices::Actor {
        sub: id.clone(),
        name: Some(row.name.clone()),
        space_id: None,
    };
    for screen_id in &screen_ids {
        s.statuses.lock().remove(screen_id);
        let offline = crate::routes::screens::offline_message(&s, screen_id).await;
        s.broadcast_screen(screen_id, &offline).await;
        s.broadcast_screen(
            screen_id,
            &json!({ "type": "screen_updated", "screen_id": screen_id }),
        )
        .await;
        crate::notices::log(
            &s,
            screen_id,
            "device_disconnected",
            &actor,
            json!({ "node_id": id, "by": "device" }),
        )
        .await;
    }
    crate::audit::record_as(
        &s,
        Some(&id),
        Some(&row.name),
        "node.disconnected",
        Some(&id),
        json!({ "screens": "keep", "screen_ids": screen_ids, "by": "device" }),
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}
