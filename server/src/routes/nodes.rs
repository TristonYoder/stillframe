use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};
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
    Ok(
        sqlx::query_scalar("SELECT id FROM screens WHERE node_id = ? ORDER BY name, id")
            .bind(node_id)
            .fetch_all(&s.db)
            .await?,
    )
}

async fn paired_spaces(s: &AppState, node_id: &str) -> ApiResult<Vec<String>> {
    Ok(
        sqlx::query_scalar("SELECT space_id FROM node_spaces WHERE node_id = ? ORDER BY space_id")
            .bind(node_id)
            .fetch_all(&s.db)
            .await?,
    )
}

/// Caller can see the device through a used or watched screen, or a paired space.
pub async fn can_see(s: &AppState, p: &Principal, w: &World, node_id: &str) -> bool {
    if p.is_org_admin() {
        return true;
    }
    let spaces = s.node_spaces(node_id).await;
    access::can_see_node(p, w, [], &spaces)
}

/// A device the caller can see. 404 otherwise.
pub async fn visible(s: &AppState, p: &Principal, node_id: &str) -> ApiResult<NodeRow> {
    super::assignments::require_user(p)?;
    let row = fetch_row(s, node_id).await?;
    if !can_see(s, p, &World::load(s).await?, node_id).await {
        return Err(ApiError::not_found());
    }
    Ok(row)
}

/// Remembers why a token stopped working. Run in-transaction before removing or changing it.
pub async fn tombstone(
    tx: &mut sqlx::SqliteConnection,
    node_id: &str,
    reason: &str,
) -> ApiResult<()> {
    let hash: Option<String> = sqlx::query_scalar("SELECT token_hash FROM nodes WHERE id = ?")
        .bind(node_id)
        .fetch_optional(&mut *tx)
        .await?;
    // Guest links the device made stop with it; they can't outlive its own access.
    sqlx::query(
        "UPDATE guest_links SET revoked_at = ? WHERE created_by = ? AND revoked_at IS NULL",
    )
    .bind(crate::util::now())
    .bind(node_id)
    .execute(&mut *tx)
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
        max_screens: row.max_screens,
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
    max_screens: Option<i64>,
}

/// Node edits that touch no screen are admin only. `max_screens` is a device-wide cap,
/// so it requires org admin or admin of every space the device is paired into, rechecked
/// inside the write transaction.
pub async fn patch(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<NodePatch>,
) -> ApiResult<Json<Node>> {
    let row = fetch_row(&s, &id).await?;
    let wants_other = input.name.is_some() || input.mode.is_some();
    if wants_other || input.max_screens.is_none() {
        p.require_admin()?;
    }
    if let Some(max) = input.max_screens {
        if !(0..=64).contains(&max) {
            return Err(
                ApiError::bad_request("max_screens must be between 0 and 64")
                    .because("max_screens_invalid"),
            );
        }
        let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
        let spaces = crate::reach::without_everyone(
            &s,
            &sqlx::query_scalar::<_, String>(
                "SELECT space_id FROM node_spaces WHERE node_id = ? ORDER BY space_id",
            )
            .bind(&id)
            .fetch_all(&mut *tx)
            .await?,
        )
        .await?;
        if spaces.is_empty() {
            crate::auth::require_fresh_org_admin_conn(&mut tx, &s, &p).await?;
        } else {
            for sid in &spaces {
                crate::auth::require_fresh_space_role_conn(
                    &mut tx,
                    &s,
                    &p,
                    sid,
                    crate::auth::SpaceRole::Admin,
                )
                .await?;
            }
            if p.kind == crate::auth::Kind::User {
                crate::auth::require_fresh_user_conn(&mut tx, &p).await?;
            }
        }
        sqlx::query("UPDATE nodes SET max_screens = ? WHERE id = ?")
            .bind(max)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
    }
    if let Some(raw) = &input.name {
        let name = crate::util::clean_name(raw)?;
        let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
        crate::auth::require_fresh_org_admin_conn(&mut tx, &s, &p).await?;
        sqlx::query("UPDATE nodes SET name = ? WHERE id = ?")
            .bind(name)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
    }
    if let Some(mode) = input.mode.filter(|m| *m != Mode::parse(&row.mode)) {
        crate::assignments::set_mode(&s, row, mode, &p, false).await?;
    } else {
        super::screens::node_updated(&s, &id).await;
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
    /// What the device is told: `removed` (default) or `disconnected`.
    #[serde(default)]
    reason: UnpairReason,
}

/// Deletes a device. Screens can remain unplaced or be deleted.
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
    // Deleting screens needs what `DELETE /v1/screens/{id}` needs.
    if !keep && !rows.is_empty() {
        p.require_admin()?;
    }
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

    // Skip this when screen deletion already unpaired the node for `screens` `delete`.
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
            crate::routes::screens::broadcast_screen_updated(&s, screen_id).await;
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

/// `DELETE /v1/device`. Screens stay unplaced. Token stops working as `disconnected`.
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
        crate::routes::screens::broadcast_screen_updated(&s, screen_id).await;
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

#[derive(Deserialize, Default)]
pub struct OutputsQuery {
    #[serde(default)]
    unassigned: bool,
}

#[derive(Serialize)]
pub struct NodeOutput {
    pub key: String,
    pub kind: crate::models::OutputKind,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_device: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supported_formats: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assignment: Option<crate::assignments::Assignment>,
}

/// Studio-facing list of a device's outputs and their assignment state.
pub async fn list_outputs(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiQuery(q): ApiQuery<OutputsQuery>,
) -> ApiResult<Json<Vec<NodeOutput>>> {
    let row = visible(&s, &p, &id).await?;
    let assignments = crate::assignments::load(&s, &id).await?;
    let outputs = outputs_of(&row);
    let mut out = vec![];
    for o in outputs {
        let a = assignments.iter().find(|a| a.output_key == o.key).cloned();
        let is_unassigned = a
            .as_ref()
            .is_none_or(|a| a.job == crate::assignments::Job::Off);
        if q.unassigned && !is_unassigned {
            continue;
        }
        out.push(NodeOutput {
            key: o.key,
            kind: o.kind,
            name: o.name,
            format: o.format,
            audio_device: o.audio_device,
            supported_formats: o.supported_formats,
            assignment: a,
        });
    }
    Ok(Json(out))
}

#[derive(Deserialize)]
pub struct AssignOutputInput {
    pub action: String,
    pub name: Option<String>,
    #[serde(default)]
    pub space_ids: Option<Vec<String>>,
    pub screen_id: Option<String>,
    pub mirror_of: Option<String>,
}

/// Assigns one output: `new_screen`, `mirror`, `confidence`, or `off`.
pub async fn assign_output(
    State(s): State<AppState>,
    p: Principal,
    Path((id, output_key)): Path<(String, String)>,
    ApiJson(input): ApiJson<AssignOutputInput>,
) -> ApiResult<(StatusCode, Json<serde_json::Value>)> {
    // Access as it is now that the body is in, not as it was when the request began.
    let p = crate::auth::refreshed(&s, &p).await?;
    super::assignments::require_user(&p)?;
    let node = visible(&s, &p, &id).await?;
    let outputs = outputs_of(&node);
    if !outputs.iter().any(|o| o.key == output_key) {
        return Err(ApiError::unprocessable(
            "unknown_output",
            "output_key is not in the node's reported outputs",
        ));
    }
    let w = World::load(&s).await?;
    let current = crate::assignments::load(&s, &id).await?;
    let existing = current.iter().find(|a| a.output_key == output_key).cloned();

    match input.action.as_str() {
        "off" | "confidence" | "mirror" => {
            let mut set = current.clone();
            let new_a = match input.action.as_str() {
                "off" => crate::assignments::Assignment::off(&output_key),
                "confidence" => {
                    let sid = input.screen_id.as_deref().ok_or_else(|| {
                        ApiError::unprocessable(
                            "screen_required",
                            "screen_id is required for confidence",
                        )
                    })?;
                    super::screens::fetch_row(&s, sid).await?;
                    crate::assignments::Assignment {
                        output_key: output_key.clone(),
                        job: crate::assignments::Job::Confidence,
                        screen_id: Some(sid.to_string()),
                        mirror_of: None,
                        settings: existing
                            .as_ref()
                            .map(|e| e.settings.clone())
                            .unwrap_or_default(),
                        updated_by: None,
                        updated_at: None,
                    }
                }
                "mirror" => {
                    let target = input
                        .mirror_of
                        .as_deref()
                        .or(input.screen_id.as_deref())
                        .ok_or_else(|| {
                            ApiError::unprocessable(
                                "screen_required",
                                "mirror_of is required for a mirror",
                            )
                        })?;
                    let screen = super::screens::fetch_row(&s, target).await?;
                    if screen.node_id.as_deref() != Some(id.as_str()) {
                        return Err(ApiError::unprocessable(
                            "screen_must_be_local",
                            "a mirror can only show a screen played by this node",
                        ));
                    }
                    crate::assignments::Assignment {
                        output_key: output_key.clone(),
                        job: crate::assignments::Job::Mirror,
                        screen_id: Some(target.to_string()),
                        mirror_of: Some(target.to_string()),
                        settings: existing
                            .as_ref()
                            .map(|e| e.settings.clone())
                            .unwrap_or_default(),
                        updated_by: None,
                        updated_at: None,
                    }
                }
                _ => unreachable!(),
            };
            if let Some(slot) = set.iter_mut().find(|x| x.output_key == output_key) {
                *slot = new_a;
            } else {
                set.push(new_a);
            }
            // Permission check like `node_put`. Each changed output needs editor on affected screens.
            super::assignments::check_changes(&p, &w, &current, &set)?;
            let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
            crate::auth::require_fresh_key_conn(&mut tx, &p).await?;
            if p.kind == crate::auth::Kind::User {
                crate::auth::require_fresh_user_conn(&mut tx, &p).await?;
            }
            tx.commit().await?;
            let version = node.assignments_version;
            let body = crate::assignments::replace(
                &s,
                node,
                crate::assignments::AssignmentsInput {
                    base_version: version,
                    assignments: set,
                },
                &p.subject,
                false,
            )
            .await?;
            Ok((StatusCode::OK, Json(body)))
        }
        "new_screen" => {
            let name = input
                .name
                .as_deref()
                .map(str::trim)
                .filter(|n| !n.is_empty())
                .ok_or_else(|| ApiError::bad_request("name is required for a new screen"))?;
            if name.chars().count() > crate::models::MAX_DEVICE_TEXT {
                return Err(ApiError::bad_request("name is too long").because("name_too_long"));
            }
            // Like deleting the device: an org admin, or an admin of every space it is in.
            let audience = s.node_spaces(&id).await;
            access::require_device_admin(
                &p,
                &crate::reach::without_everyone(&s, &audience).await?,
            )?;
            // The output's current job goes, so changing it needs what any assignment change needs.
            let mut after = current.clone();
            let placeholder = crate::assignments::Assignment {
                output_key: output_key.clone(),
                job: crate::assignments::Job::Program,
                screen_id: None,
                mirror_of: None,
                settings: Default::default(),
                updated_by: None,
                updated_at: None,
            };
            match after.iter_mut().find(|a| a.output_key == output_key) {
                Some(slot) => *slot = placeholder,
                None => after.push(placeholder),
            }
            if existing
                .as_ref()
                .is_some_and(|a| a.job != crate::assignments::Job::Off)
            {
                super::assignments::check_changes(&p, &w, &current, &after)?;
            }
            let mut space_ids = input.space_ids.clone().unwrap_or_default();
            space_ids.sort();
            space_ids.dedup();
            if space_ids.is_empty() {
                space_ids = sqlx::query_scalar(
                    "SELECT space_id FROM node_spaces WHERE node_id = ? ORDER BY space_id",
                )
                .bind(&id)
                .fetch_all(&s.db)
                .await?;
            }
            if space_ids.is_empty() {
                p.require_admin()?;
            } else if !p.is_org_admin() {
                for sp in &space_ids {
                    access::require_space(&p, sp, crate::auth::SpaceRole::Admin)?;
                }
            }
            for sp in &space_ids {
                let exists: Option<String> =
                    sqlx::query_scalar("SELECT id FROM spaces WHERE id = ?")
                        .bind(sp)
                        .fetch_optional(&s.db)
                        .await?;
                if exists.is_none() {
                    return Err(ApiError::unprocessable(
                        "unknown_space",
                        "space does not exist",
                    ));
                }
            }
            if crate::assignments::Mode::parse(&node.mode) != crate::assignments::Mode::Player {
                return Err(ApiError::unprocessable(
                    "job_not_allowed_in_mode",
                    "only player devices own screens",
                )
                .because("screens_need_player"));
            }
            if existing
                .as_ref()
                .is_some_and(|a| a.job == crate::assignments::Job::Program && a.screen_id.is_some())
            {
                return Err(ApiError::conflict(
                    "output_has_screen",
                    "that output already has a screen",
                ));
            }

            let screen_id = crate::util::new_id();
            let stamp = crate::util::now();
            let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
            crate::auth::require_fresh_key_conn(&mut tx, &p).await?;
            let audience_now = crate::reach::without_everyone(
                &s,
                &sqlx::query_scalar::<_, String>(
                    "SELECT space_id FROM node_spaces WHERE node_id = ? ORDER BY space_id",
                )
                .bind(&id)
                .fetch_all(&mut *tx)
                .await?,
            )
            .await?;
            if audience_now.is_empty() {
                crate::auth::require_fresh_org_admin_conn(&mut tx, &s, &p).await?;
            } else {
                for sid in &audience_now {
                    crate::auth::require_fresh_space_role_conn(
                        &mut tx,
                        &s,
                        &p,
                        sid,
                        crate::auth::SpaceRole::Admin,
                    )
                    .await?;
                }
            }
            if space_ids.is_empty() {
                crate::auth::require_fresh_org_admin_conn(&mut tx, &s, &p).await?;
            } else {
                for sp in &space_ids {
                    crate::auth::require_fresh_space_role_conn(
                        &mut tx,
                        &s,
                        &p,
                        sp,
                        crate::auth::SpaceRole::Admin,
                    )
                    .await?;
                }
            }
            if p.kind == crate::auth::Kind::User {
                crate::auth::require_fresh_user_conn(&mut tx, &p).await?;
            }
            let made: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM screens WHERE created_by_node = ? OR node_id = ?",
            )
            .bind(&id)
            .bind(&id)
            .fetch_one(&mut *tx)
            .await?;
            let max_screens: i64 = sqlx::query_scalar("SELECT max_screens FROM nodes WHERE id = ?")
                .bind(&id)
                .fetch_one(&mut *tx)
                .await?;
            if made >= max_screens {
                return Err(ApiError::new(
                    StatusCode::CONFLICT,
                    "screen_limit",
                    "this device already has the maximum number of screens",
                )
                .because("screen_limit")
                .with("max", max_screens));
            }
            if made >= 64 {
                return Err(ApiError::unprocessable(
                    "too_many_screens",
                    "this device already has the maximum number of screens",
                )
                .with("max", 64));
            }
            let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM screens")
                .fetch_one(&mut *tx)
                .await?;
            if total >= crate::limits::MAX_SCREENS {
                return Err(ApiError::unprocessable(
                    "too_many_screens",
                    "this organization already has the maximum number of screens",
                ));
            }
            let taken: Option<i64> = sqlx::query_scalar(
                "SELECT 1 FROM assignments WHERE node_id = ? AND output_key = ? AND job = 'program' AND screen_id IS NOT NULL",
            )
            .bind(&id).bind(&output_key).fetch_optional(&mut *tx).await?;
            if taken.is_some() {
                return Err(ApiError::conflict(
                    "output_has_screen",
                    "that output already has a screen",
                ));
            }
            sqlx::query("INSERT INTO screens (id, name, node_id, created_by_node, created_at) VALUES (?, ?, ?, ?, ?)")
                .bind(&screen_id).bind(name).bind(&id).bind(&id).bind(&stamp).execute(&mut *tx).await?;
            for sp in &space_ids {
                let everyone: Option<i64> =
                    sqlx::query_scalar("SELECT everyone FROM spaces WHERE id = ?")
                        .bind(sp)
                        .fetch_optional(&mut *tx)
                        .await?;
                if everyone.is_some_and(|e| e == 1) {
                    continue;
                }
                sqlx::query(
                    "INSERT OR IGNORE INTO screen_spaces (screen_id, space_id) VALUES (?, ?)",
                )
                .bind(&screen_id)
                .bind(sp)
                .execute(&mut *tx)
                .await?;
            }
            let settings = existing
                .as_ref()
                .map(|e| serde_json::to_string(&e.settings).unwrap_or_else(|_| "{}".into()))
                .unwrap_or_else(|| "{}".into());
            sqlx::query(
                "INSERT INTO assignments (node_id, output_key, job, screen_id, settings, updated_by, updated_at) VALUES (?1, ?2, 'program', ?3, ?4, ?5, ?6) \
                 ON CONFLICT (node_id, output_key) DO UPDATE SET job = 'program', screen_id = ?3, updated_by = ?5, updated_at = ?6",
            )
            .bind(&id).bind(&output_key).bind(&screen_id).bind(&settings).bind(&p.subject).bind(&stamp).execute(&mut *tx).await?;
            let mut out = outputs_of(&node);
            if let Some(o) = out.iter_mut().find(|o| o.key == output_key) {
                o.role = crate::models::OutputRole::Program;
                o.screen_id = Some(screen_id.clone());
            }
            let version: i64 = sqlx::query_scalar(
                "UPDATE nodes SET outputs = ?, assignments_version = assignments_version + 1, applied_assignments_version = assignments_version + 1 WHERE id = ? RETURNING assignments_version",
            )
            .bind(serde_json::to_string(&out)?)
            .bind(&id).fetch_one(&mut *tx).await?;
            tx.commit().await?;
            let actor = crate::notices::Actor::of(&p, &w, &screen_id);
            crate::notices::log(
                &s,
                &screen_id,
                "created",
                &actor,
                json!({ "name": name, "node_id": id, "output_key": output_key }),
            )
            .await;
            crate::notices::sync_spaceless(&s, &screen_id).await?;
            crate::schedule::refresh_clashes(&s, None).await?;
            super::screens::broadcast_screen_updated(&s, &screen_id).await;
            super::screens::node_updated(&s, &id).await;
            s.hub.send_node(
                &id,
                &json!({ "type": "assignments_changed", "version": version }),
            );
            crate::assignments::refresh_subscriptions(&s, &id).await;
            s.notify_manifest(Some(&id), &screen_id, 0);

            let row = super::screens::fetch_row(&s, &screen_id).await?;
            let screen = super::screens::screen_from_row(&s, Some(&p), row).await?;
            Ok((
                StatusCode::CREATED,
                Json(
                    json!({ "screen": screen, "assignments": crate::assignments::snapshot(&s, &fetch_row(&s, &id).await?).await? }),
                ),
            ))
        }
        other => {
            Err(ApiError::bad_request(format!("unknown action {other}")).because("unknown_action"))
        }
    }
}
