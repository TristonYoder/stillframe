use std::collections::HashSet;

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use super::{device::device_node, nodes};
use crate::{
    access,
    assignments::{self, Assignment, AssignmentsInput, Job, Mode},
    auth::{Principal, SpaceRole},
    client_support,
    error::{ApiError, ApiJson, ApiResult},
    models::{CommandName, NodeRow, Output, Screen, ScreenCommand},
    ndi::{self, NewOutput},
    reach::World,
    state::AppState,
};

async fn device_row(s: &AppState, p: &Principal) -> ApiResult<NodeRow> {
    nodes::fetch_row(s, device_node(p)?)
        .await
        .map_err(|_| ApiError::unauthorized())
}

pub(super) fn require_user(p: &Principal) -> ApiResult<()> {
    if p.is_device() {
        Err(ApiError::forbidden())
    } else {
        Ok(())
    }
}

// MARK: Device

pub async fn device_get(State(s): State<AppState>, p: Principal) -> ApiResult<Json<Value>> {
    let node = device_row(&s, &p).await?;
    Ok(Json(assignments::snapshot(&s, &node).await?))
}

/// A change made on the device can only rearrange the screens the node is already assigned to.
pub async fn device_put(
    State(s): State<AppState>,
    p: Principal,
    headers: HeaderMap,
    ApiJson(mut input): ApiJson<AssignmentsInput>,
) -> ApiResult<Json<Value>> {
    let node = device_row(&s, &p).await?;
    if input.base_version == node.assignments_version {
        if !client_support::ndi(&headers) {
            let current = assignments::load(&s, &node.id).await?;
            client_support::keep_ndi(&mut input.assignments, &current);
        }
        let allowed = assignments::assigned_screens(&s, &node.id).await?;
        let foreign = input
            .assignments
            .iter()
            .filter(|a| a.job != Job::Off)
            .filter_map(|a| a.screen_id.as_ref())
            .any(|id| !allowed.contains(id));
        if foreign {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "target_not_assigned",
                "This device can only use screens already given to it. Add new screens in Studio.",
            ));
        }
        let current = assignments::load(&s, &node.id).await?;
        if let Some(raised) = assignments::raised_job(&current, &input.assignments) {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "job_not_allowed",
                "A device can't give itself more control of a screen. Change its jobs in Studio.",
            )
            .because("job_raised")
            .with("screen", raised));
        }
    }
    let by = node.id.clone();
    Ok(Json(
        assignments::replace(&s, node, input, &by, true).await?,
    ))
}

#[derive(Deserialize)]
pub struct ModeInput {
    mode: Mode,
}

pub async fn device_mode(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<ModeInput>,
) -> ApiResult<Json<Value>> {
    let node = device_row(&s, &p).await?;
    let id = node.id.clone();
    assignments::set_mode(&s, node, input.mode, &p, true).await?;
    let fresh = nodes::fetch_row(&s, &id).await?;
    Ok(Json(assignments::snapshot(&s, &fresh).await?))
}

/// `control` sends any command. `confidence` only `next`, `prev`, `blackout`. Guests own one.
pub async fn device_command(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(cmd): ApiJson<ScreenCommand>,
) -> ApiResult<StatusCode> {
    if let Some(gid) = &p.guest_screen_id {
        if gid != &id {
            return Err(ApiError::forbidden());
        }
    } else {
        let node_id = device_node(&p)?;
        if !assignments::targets(&s, node_id, &id, false).await? {
            if !assignments::targets(&s, node_id, &id, true).await? {
                return Err(ApiError::forbidden().because("screen_not_controlled"));
            }
            if !matches!(
                cmd.name,
                CommandName::Next | CommandName::Prev | CommandName::Blackout
            ) {
                return Err(ApiError::new(
                    StatusCode::FORBIDDEN,
                    "forbidden",
                    "A confidence screen can only send next, previous and blackout. Use a control screen for other commands.",
                )
                .because("confidence_command_not_allowed")
                .with("command", cmd.name)
                .with("allowed", ["next", "prev", "blackout"]));
            }
        }
    }
    let row = super::screens::fetch_row(&s, &id).await?;
    super::screens::send_command(&s, &row, &cmd)
}

/// Screen status for reconnecting monitors. Callers can read only screens they can watch.
pub async fn device_screen_status(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    if let Some(gid) = &p.guest_screen_id {
        if gid != &id {
            return Err(ApiError::missing(crate::error::missing::SCREEN));
        }
    } else {
        let node_id = device_node(&p)?;
        let row_check = super::screens::fetch_row(&s, &id).await?;
        if row_check.node_id.as_deref() != Some(node_id)
            && !assignments::targets(&s, node_id, &id, true).await?
        {
            return Err(ApiError::missing(crate::error::missing::SCREEN));
        }
    }
    let row = super::screens::fetch_row(&s, &id).await?;
    let online = row.node_id.as_deref().is_some_and(|n| s.hub.is_online(n));
    let mut body = serde_json::json!({ "screen_id": row.id, "name": row.name, "online": online });
    if let Some(t) = &row.last_seen_at {
        body["last_seen_at"] = serde_json::json!(t);
    }
    if online {
        if let Some(status) = s.statuses.lock().get(&row.id) {
            body["status"] = serde_json::to_value(status)?;
        }
    }
    Ok(Json(body))
}

// MARK: Editor

pub async fn node_get(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let node = nodes::visible(&s, &p, &id).await?;
    Ok(Json(assignments::snapshot(&s, &node).await?))
}

/// Each changed output needs editor on all affected screens. Outputs touching none are admin only.
pub(super) fn check_changes(
    p: &Principal,
    w: &World,
    old: &[Assignment],
    new: &[Assignment],
) -> ApiResult<()> {
    for (_, screens) in assignments::changes(old, new) {
        if screens.is_empty() {
            p.require_admin()?;
        }
        for screen in &screens {
            if w.screen_spaces.contains_key(screen) {
                access::require_screen(p, w, screen, SpaceRole::Editor)?;
            }
        }
    }
    Ok(())
}

pub async fn node_put(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    headers: HeaderMap,
    ApiJson(mut input): ApiJson<AssignmentsInput>,
) -> ApiResult<Json<Value>> {
    // Access as it is now that the body is in, not as it was when the request began.
    let p = crate::auth::refreshed(&s, &p).await?;
    let node = nodes::visible(&s, &p, &id).await?;
    let w = World::load(&s).await?;
    let node_spaces = s.node_spaces(&node.id).await;
    if !can_manage_node(&p, &node_spaces) {
        return Err(ApiError::forbidden()
            .because("node_manage_required")
            .with("node", &node.id));
    }
    if input.base_version == node.assignments_version {
        let current = assignments::load(&s, &node.id).await?;
        if !client_support::ndi(&headers) {
            client_support::keep_ndi(&mut input.assignments, &current);
        }
        // `current` has its defaults filled in; leaving them out is not a change.
        assignments::normalize_audio(&mut input.assignments);
        check_changes(&p, &w, &current, &input.assignments)?;
    }
    let by = p.subject.clone();
    Ok(Json(
        assignments::replace(&s, node, input, &by, false).await?,
    ))
}

#[derive(Deserialize)]
pub struct MoveInput {
    node_id: String,
    output_key: String,
}

/// Whether the caller may change what this device does.
pub(super) fn can_manage_node(p: &Principal, node_spaces: &[String]) -> bool {
    p.is_org_admin()
        || node_spaces
            .iter()
            .any(|s| p.role_in(s).is_some_and(|r| r >= SpaceRole::Editor))
}

/// Makes `output_key` on `node_id` the screen's only program output. Old outputs go off.
pub async fn move_screen(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<MoveInput>,
) -> ApiResult<Json<Screen>> {
    require_user(&p)?;
    let w = World::load(&s).await?;
    let screen = super::screens::fetch_row(&s, &id).await?;
    access::require_screen(&p, &w, &id, SpaceRole::Editor)?;
    let target = nodes::visible(&s, &p, &input.node_id).await.map_err(|_| {
        ApiError::unprocessable(
            "unknown_node",
            "That device no longer exists. Refresh and pick another.",
        )
    })?;
    let target_spaces = s.node_spaces(&target.id).await;
    if !can_manage_node(&p, &target_spaces) {
        return Err(ApiError::forbidden()
            .because("node_manage_required")
            .with("node", &target.id));
    }
    if Mode::parse(&target.mode) != Mode::Player {
        return Err(ApiError::unprocessable(
            "job_not_allowed_in_mode",
            "This kind of device can't play screens. Pick a player device.",
        )
        .because("screens_need_player"));
    }
    let outputs: Vec<Output> = nodes::outputs_of(&target);
    if !outputs.iter().any(|o| o.key == input.output_key) {
        return Err(ApiError::unprocessable(
            "unknown_output",
            "The device doesn't have that output. Refresh and pick another.",
        ));
    }
    let old_node_id = screen.node_id.clone();
    let mut target_set = assignments::load(&s, &target.id).await?;
    let is_program =
        |a: &Assignment| a.job == Job::Program && a.screen_id.as_deref() == Some(id.as_str());
    if old_node_id.as_deref() == Some(target.id.as_str())
        && target_set
            .iter()
            .filter(|a| is_program(a))
            .map(|a| a.output_key.as_str())
            .eq([input.output_key.as_str()])
    {
        return Ok(Json(
            super::screens::screen_from_row(&s, Some(&p), screen).await?,
        ));
    }
    let displaced_id = target_set
        .iter()
        .find(|a| a.output_key == input.output_key && a.job != Job::Off)
        .and_then(|a| a.screen_id.clone());
    if let Some(displaced) = &displaced_id {
        if displaced != &id
            && access::screen_role(&p, &w, displaced).is_none_or(|r| r < SpaceRole::Editor)
        {
            return Err(ApiError::forbidden());
        }
    }

    let by = p.subject.clone();
    // Unplaced screens start empty. They can't inherit displaced outputs.
    let mut settings = assignments::AssignmentSettings::default();
    let mut take = |set: &mut Vec<Assignment>| {
        let mut picked: Option<assignments::AssignmentSettings> = None;
        for a in set.iter_mut().filter(|a| is_program(a)) {
            let st = std::mem::take(&mut a.settings);
            let audio = st.audio.as_ref().is_some_and(|x| x.enabled);
            if picked.is_none() || audio {
                picked = Some(st);
            }
            let key = a.output_key.clone();
            *a = Assignment::off(&key);
        }
        if let Some(st) = picked {
            settings = st;
        }
    };
    let mut old_node: Option<(NodeRow, Vec<Assignment>)> = None;
    match &old_node_id {
        Some(old) if *old == target.id => take(&mut target_set),
        Some(old) => {
            let row = nodes::fetch_row(&s, old).await?;
            let mut set = assignments::load(&s, old).await?;
            take(&mut set);
            old_node = Some((row, set));
        }
        None => {}
    }
    // An NDI output's name, groups and format belong to it, not to the screen moving onto or off it.
    let ndi_move = crate::ndi::is_key(&input.output_key)
        || settings.ndi_name.is_some()
        || settings.ndi_groups.is_some();
    if ndi_move {
        settings.format = None;
        settings.ndi_name = None;
        settings.ndi_groups = None;
    }
    let new = Assignment {
        output_key: input.output_key.clone(),
        job: Job::Program,
        screen_id: Some(id.clone()),
        mirror_of: None,
        settings,
        updated_by: None,
        updated_at: None,
    };
    match target_set
        .iter_mut()
        .find(|a| a.output_key == input.output_key)
    {
        Some(a) => *a = new,
        None => target_set.push(new),
    }
    let releasing: HashSet<&str> = if old_node.is_some() {
        HashSet::from([id.as_str()])
    } else {
        HashSet::new()
    };
    let ignore_old: Vec<&str> = old_node.iter().map(|(row, _)| row.id.as_str()).collect();
    assignments::validate_move(&s, &target, &target_set, &ignore_old, &releasing).await?;
    if let Some((row, set)) = &old_node {
        assignments::validate(&s, row, set).await?;
    }

    let target_version = target.assignments_version;
    let old_version = old_node
        .as_ref()
        .map(|(row, _)| (row.id.clone(), row.assignments_version));
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    crate::auth::require_fresh_key_conn(&mut tx, &p).await?;
    if p.kind == crate::auth::Kind::User {
        crate::auth::require_fresh_user_conn(&mut tx, &p).await?;
    }
    let moved_spaces = w.spaces_of(&id);
    crate::auth::require_fresh_any_space_role_conn(
        &mut tx,
        &s,
        &p,
        &moved_spaces,
        SpaceRole::Editor,
    )
    .await?;
    crate::auth::require_fresh_any_space_role_conn(
        &mut tx,
        &s,
        &p,
        &target_spaces,
        SpaceRole::Editor,
    )
    .await?;
    if let Some(displaced) = &displaced_id {
        if displaced != &id {
            let spaces = w.spaces_of(displaced);
            crate::auth::require_fresh_any_space_role_conn(
                &mut tx,
                &s,
                &p,
                &spaces,
                SpaceRole::Editor,
            )
            .await?;
        }
    }
    let fresh: Option<Option<String>> =
        sqlx::query_scalar("SELECT node_id FROM screens WHERE id = ?")
            .bind(&id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(fresh) = fresh else {
        drop(tx);
        return Err(ApiError::missing(crate::error::missing::SCREEN));
    };
    if fresh != old_node_id {
        drop(tx);
        return Err(stale(&s, &target).await);
    }
    let current: i64 = sqlx::query_scalar("SELECT assignments_version FROM nodes WHERE id = ?")
        .bind(&target.id)
        .fetch_one(&mut *tx)
        .await?;
    if current != target_version {
        drop(tx);
        return Err(stale(&s, &target).await);
    }
    if let Some((old_id, old_ver)) = &old_version {
        let current: i64 = sqlx::query_scalar("SELECT assignments_version FROM nodes WHERE id = ?")
            .bind(old_id)
            .fetch_one(&mut *tx)
            .await?;
        if current != *old_ver {
            drop(tx);
            return Err(stale(&s, &target).await);
        }
    }
    let old_applied = if let Some((row, set)) = &old_node {
        match assignments::apply_set(&mut tx, row, set, &by, false).await {
            Err(e) if e.code == "version_conflict" => {
                drop(tx);
                return Err(stale(&s, &target).await);
            }
            other => Some(other?),
        }
    } else {
        None
    };
    let applied = match assignments::apply_set(&mut tx, &target, &target_set, &by, false).await {
        Err(e) if e.code == "version_conflict" => {
            drop(tx);
            return Err(stale(&s, &target).await);
        }
        other => other?,
    };
    tx.commit().await?;
    if let (Some((row, _)), Some(a)) = (&old_node, &old_applied) {
        assignments::announce(&s, row, a).await;
    }
    assignments::announce(&s, &target, &applied).await;
    Ok(Json(
        super::screens::screen_from_row(&s, Some(&p), super::screens::fetch_row(&s, &id).await?)
            .await?,
    ))
}

// MARK: NDI outputs

async fn add_ndi(
    s: &AppState,
    node: NodeRow,
    input: NewOutput,
    updated_by: &str,
    by_device: bool,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let key = match (&input.key, by_device) {
        (Some(key), true) => key.clone(),
        _ => format!("{}{}", ndi::KEY_PREFIX, crate::util::new_id()),
    };
    let added = input.checked(key.clone())?;
    let mut wanted = ndi::parse(&node.wanted_outputs);
    // A device that lost the answer asks again.
    if !wanted.iter().any(|w| w.key == key) {
        let max = assignments::capabilities_of(&node).map_or(0, |c| c.max_ndi_outputs);
        if max == 0 {
            return Err(ApiError::unprocessable(
                "invalid_outputs",
                "This device can't run NDI outputs. Update its app, or pick a Mac.",
            )
            .because("ndi_unsupported"));
        }
        // An app that reports the most it can sets no limit of its own.
        if (max < NO_NDI_LIMIT && wanted.len() as i64 >= max)
            || nodes::outputs_of(&node).len() >= super::device::MAX_OUTPUTS
        {
            return Err(ApiError::unprocessable(
                "invalid_outputs",
                "This device has all the NDI outputs it can run. Remove one first.",
            )
            .because("ndi_output_limit")
            .with("max", max));
        }
        if wanted
            .iter()
            .any(|w| w.ndi_name.eq_ignore_ascii_case(&added.ndi_name))
        {
            return Err(ApiError::unprocessable(
                "invalid_outputs",
                "This device already has an NDI output with that name. Pick another.",
            )
            .because("ndi_name_taken"));
        }
        wanted.push(added);
        let set = assignments::load(s, &node.id).await?;
        set_wanted(s, &node, &wanted, &set, updated_by, by_device).await?;
    }
    let fresh = nodes::fetch_row(s, &node.id).await?;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "key": key, "assignments": assignments::snapshot(s, &fresh).await? })),
    ))
}

/// Stores the wanted list and sends it through the pending-then-applied flow. A screen on a
/// removed output is left unplaced, with its schedule.
async fn set_wanted(
    s: &AppState,
    node: &NodeRow,
    wanted: &[ndi::WantedOutput],
    set: &[Assignment],
    updated_by: &str,
    by_device: bool,
) -> ApiResult<()> {
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    let (version, outputs): (i64, String) =
        sqlx::query_as("SELECT assignments_version, outputs FROM nodes WHERE id = ?")
            .bind(&node.id)
            .fetch_one(&mut *tx)
            .await?;
    if version != node.assignments_version {
        drop(tx);
        return Err(stale(s, node).await);
    }
    let mut outputs: Vec<Output> = serde_json::from_str(&outputs).unwrap_or_default();
    ndi::reconcile_outputs(&mut outputs, wanted);
    sqlx::query("UPDATE nodes SET wanted_outputs = ?, outputs = ? WHERE id = ?")
        .bind(serde_json::to_string(wanted)?)
        .bind(serde_json::to_string(&outputs)?)
        .bind(&node.id)
        .execute(&mut *tx)
        .await?;
    // A device's own change is applied, unless an earlier one is still waiting for it.
    let applied = by_device && node.applied_assignments_version == node.assignments_version;
    let applied = assignments::apply_set(&mut tx, node, set, updated_by, applied).await?;
    tx.commit().await?;
    assignments::announce(s, node, &applied).await;
    Ok(())
}

async fn remove_ndi(
    s: &AppState,
    node: &NodeRow,
    key: &str,
    current: Vec<Assignment>,
    updated_by: &str,
    by_device: bool,
) -> ApiResult<Json<Value>> {
    let mut wanted = ndi::parse(&node.wanted_outputs);
    if wanted.iter().any(|w| w.key == key) {
        wanted.retain(|w| w.key != key);
        let set: Vec<Assignment> = current
            .into_iter()
            .filter(|a| a.output_key != key)
            .collect();
        set_wanted(s, node, &wanted, &set, updated_by, by_device).await?;
    }
    let fresh = nodes::fetch_row(s, &node.id).await?;
    Ok(Json(assignments::snapshot(s, &fresh).await?))
}

pub async fn device_add_ndi(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<NewOutput>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let node = device_row(&s, &p).await?;
    let by = node.id.clone();
    add_ndi(&s, node, input, &by, true).await
}

pub async fn device_remove_ndi(
    State(s): State<AppState>,
    p: Principal,
    Path(key): Path<String>,
) -> ApiResult<Json<Value>> {
    let node = device_row(&s, &p).await?;
    let current = assignments::load(&s, &node.id).await?;
    let by = node.id.clone();
    remove_ndi(&s, &node, &key, current, &by, true).await
}

/// A device the caller can see and change.
async fn managed(s: &AppState, p: &Principal, id: &str) -> ApiResult<NodeRow> {
    let node = nodes::visible(s, p, id).await?;
    if !can_manage_node(p, &s.node_spaces(&node.id).await) {
        return Err(ApiError::forbidden()
            .because("node_manage_required")
            .with("node", &node.id));
    }
    Ok(node)
}

pub async fn node_add_ndi(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<NewOutput>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    // Access as it is now that the body is in, not as it was when the request began.
    let p = crate::auth::refreshed(&s, &p).await?;
    let node = managed(&s, &p, &id).await?;
    add_ndi(&s, node, input, &p.subject, false).await
}

pub async fn node_remove_ndi(
    State(s): State<AppState>,
    p: Principal,
    Path((id, key)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    let node = managed(&s, &p, &id).await?;
    let current = assignments::load(&s, &id).await?;
    // Taking its job away needs what any change to that job needs.
    let after: Vec<Assignment> = current
        .iter()
        .filter(|a| a.output_key != key)
        .cloned()
        .collect();
    check_changes(&p, &World::load(&s).await?, &current, &after)?;
    remove_ndi(&s, &node, &key, current, &p.subject, false).await
}

/// Asks an online device to zero its late and dropped counts; it reports again at once.
pub async fn node_reset_counters(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    managed(&s, &p, &id).await?;
    if !s.hub.send_node(&id, &json!({ "type": "reset_counters" })) {
        return Err(ApiError::conflict(
            "device_offline",
            "This device is offline. Try again when it's back.",
        )
        .because("device_offline"));
    }
    Ok(StatusCode::NO_CONTENT)
}

/// `max_ndi_outputs` at or above this is "no limit"; older apps report their own.
const NO_NDI_LIMIT: i64 = 16;

async fn stale(s: &AppState, target: &NodeRow) -> ApiError {
    match assignments::snapshot(s, target).await {
        Ok(body) => assignments::version_conflict(body),
        Err(e) => e,
    }
}
