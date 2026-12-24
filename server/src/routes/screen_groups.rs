//! Screen groups: targets like screens, with their own background.

use std::collections::{HashMap, HashSet};

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    access, audit,
    auth::{Principal, SpaceRole},
    error::{ApiError, ApiJson, ApiResult},
    models::double_option,
    reach::{self, World, ALL_GROUP, SPACE_GROUP},
    schedule::{self, Resolution},
    state::AppState,
    util::{clean_name, new_id, now},
};

async fn screen_names(s: &AppState) -> ApiResult<HashMap<String, String>> {
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT id, name FROM screens")
        .fetch_all(&s.db)
        .await?;
    Ok(rows.into_iter().collect())
}

fn sorted<'a>(ids: impl IntoIterator<Item = &'a String>) -> Vec<&'a String> {
    let mut ids: Vec<&String> = ids.into_iter().collect();
    ids.sort();
    ids
}

/// Group view. Invisible members expose only id and name.
fn to_json(p: &Principal, w: &World, names: &HashMap<String, String>, id: &str) -> Value {
    let g = &w.groups[id];
    let mut members: Vec<(&str, &String)> = g
        .screens
        .iter()
        .map(|s| (names.get(s).map_or("", String::as_str), s))
        .collect();
    members.sort();
    let mut v = json!({
        "id": id,
        "name": g.name,
        "space_ids": sorted(&g.spaces),
        "screen_ids": sorted(&g.screens),
        "screens": members.iter().map(|(name, id)| json!({ "id": id, "name": name })).collect::<Vec<_>>(),
        "automatic": g.automatic,
        "can_manage": access::can_manage_group(p, g.automatic, &g.spaces),
        "fallback_skip_screen_ids": sorted(g.fallback_skip.iter().filter(|s| g.screens.contains(*s))),
    });
    if let Some(role) = access::group_role(p, w, id) {
        v["role"] = json!(role);
    }
    if let Some(playlist) = &g.fallback {
        v["fallback_playlist_id"] = json!(playlist);
    }
    v
}

async fn presented(s: &AppState, p: &Principal, id: &str) -> ApiResult<Value> {
    let w = World::load(s).await?;
    if !w.groups.contains_key(id) {
        return Err(ApiError::missing(crate::error::missing::GROUP));
    }
    Ok(to_json(p, &w, &screen_names(s).await?, id))
}

pub async fn list(State(s): State<AppState>, p: Principal) -> ApiResult<Json<Vec<Value>>> {
    super::assignments::require_user(&p)?;
    let w = World::load(&s).await?;
    let names = screen_names(&s).await?;
    // Sort `all`, then space groups in space order, then the rest by name.
    let mut ids: Vec<&String> = w
        .groups
        .keys()
        .filter(|id| access::group_role(&p, &w, id).is_some())
        .collect();
    ids.sort_by_key(|id| {
        let space = id.strip_prefix(SPACE_GROUP).and_then(|s| w.spaces.get(s));
        let rank = match space {
            _ if id.as_str() == ALL_GROUP => 0,
            Some(_) => 1,
            None => 2,
        };
        (
            rank,
            space.map_or(0, |s| s.position),
            w.groups[*id].name.to_lowercase(),
            (*id).clone(),
        )
    });
    Ok(Json(
        ids.into_iter()
            .map(|id| to_json(&p, &w, &names, id))
            .collect(),
    ))
}

pub async fn get(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    super::assignments::require_user(&p)?;
    let w = World::load(&s).await?;
    access::require_group(&p, &w, &id, SpaceRole::Operator)?;
    Ok(Json(to_json(&p, &w, &screen_names(&s).await?, &id)))
}

fn dedup(ids: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    ids.into_iter()
        .filter(|id| seen.insert(id.clone()))
        .collect()
}

/// At least one real space. Non-admins must administer every space.
async fn check_group_spaces(s: &AppState, p: &Principal, ids: &[String]) -> ApiResult<Vec<String>> {
    let ids = dedup(ids.to_vec());
    if ids.is_empty() {
        return Err(ApiError::unprocessable(
            "space_required",
            "A group needs at least one space. Add one.",
        ));
    }
    if !p.is_org_admin() {
        for space in &ids {
            access::require_space(p, space, SpaceRole::Admin)?;
        }
    }
    reach::check_spaces(s, &ids).await
}

/// Checks the caller can add every screen to a group in these spaces.
fn check_members(p: &Principal, w: &World, spaces: &[String], screens: &[String]) -> ApiResult<()> {
    for screen in screens {
        if access::may_group_screen(p, w, spaces, screen) {
            continue;
        }
        return Err(if access::can_see_screen(p, w, screen) {
            ApiError::forbidden()
                .because("screen_not_yours")
                .with("screen", screen)
        } else {
            ApiError::missing(crate::error::missing::SCREEN).with("screen", screen)
        });
    }
    Ok(())
}

/// Rechecks clashes and refreshes devices and apps after group changes.
async fn notify_screen_groups_changed(s: &AppState, p: &Principal) -> ApiResult<()> {
    schedule::refresh_clashes(s, Some(p)).await?;
    schedule::notify_screens(s).await;
    s.hub
        .broadcast_all(&json!({ "type": "screen_groups_changed" }));
    schedule::broadcast_changed(s);
    Ok(())
}

#[derive(Deserialize)]
pub struct GroupInput {
    name: String,
    space_ids: Vec<String>,
    #[serde(default)]
    screen_ids: Vec<String>,
}

pub async fn create(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<GroupInput>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    // Access as it is now that the body is in, not as it was when the request began.
    let p = crate::auth::refreshed(&s, &p).await?;
    super::assignments::require_user(&p)?;
    if !p.is_org_admin() && !p.memberships.iter().any(|m| m.role == SpaceRole::Admin) {
        return Err(ApiError::forbidden().because("admin_required"));
    }
    let name = clean_name(&input.name)?;
    let spaces = check_group_spaces(&s, &p, &input.space_ids).await?;
    crate::limits::quota(
        &s,
        "SELECT COUNT(*) FROM screen_groups WHERE id != 'all' AND id NOT LIKE 'space:%'",
        crate::limits::MAX_SCREEN_GROUPS,
        "screen groups",
    )
    .await?;
    for space in &spaces {
        crate::limits::quota_for_space(
            &s,
            &p,
            "SELECT COUNT(*) FROM screen_group_spaces WHERE space_id = ?",
            space,
            crate::limits::MAX_SCREEN_GROUPS_PER_SPACE,
            "screen groups",
        )
        .await?;
    }
    let screens = dedup(input.screen_ids);
    let w = World::load(&s).await?;
    check_members(&p, &w, &spaces, &screens)?;
    let id = new_id();
    let mut tx = s.db.begin().await?;
    sqlx::query("INSERT INTO screen_groups (id, name, created_at) VALUES (?, ?, ?)")
        .bind(&id)
        .bind(&name)
        .bind(now())
        .execute(&mut *tx)
        .await?;
    store_members(&mut tx, &id, &spaces, &screens).await?;
    tx.commit().await?;
    audit::record(
        &s,
        Some(&p),
        "screen_group.created",
        Some(&id),
        json!({ "name": name, "space_ids": spaces, "screen_ids": screens }),
    )
    .await;
    notify_screen_groups_changed(&s, &p).await?;
    Ok((StatusCode::CREATED, Json(presented(&s, &p, &id).await?)))
}

async fn store_members(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    id: &str,
    spaces: &[String],
    screens: &[String],
) -> ApiResult<()> {
    sqlx::query("DELETE FROM screen_group_spaces WHERE group_id = ?")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    sqlx::query("DELETE FROM screen_group_screens WHERE group_id = ?")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    for space in spaces {
        sqlx::query("INSERT INTO screen_group_spaces (group_id, space_id) VALUES (?, ?)")
            .bind(id)
            .bind(space)
            .execute(&mut **tx)
            .await?;
    }
    for screen in screens {
        sqlx::query("INSERT INTO screen_group_screens (group_id, screen_id) VALUES (?, ?)")
            .bind(id)
            .bind(screen)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct GroupPatch {
    name: Option<String>,
    space_ids: Option<Vec<String>>,
    screen_ids: Option<Vec<String>>,
    #[serde(default, deserialize_with = "double_option")]
    fallback_playlist_id: Option<Option<String>>,
    /// How to resolve members another group already gives a background to.
    resolution: Option<Resolution>,
}

/// Managers change name, spaces, and members. Editors change background.
/// Background conflicts need resolution before anything in the request is applied.
pub async fn patch(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<GroupPatch>,
) -> ApiResult<Json<Value>> {
    // Access as it is now that the body is in, not as it was when the request began.
    let p = crate::auth::refreshed(&s, &p).await?;
    super::assignments::require_user(&p)?;
    let gate = s.schedule_gate.lock().await;
    let mut w = World::load(&s).await?;
    access::require_group(&p, &w, &id, SpaceRole::Operator)?;
    let old = w.groups[&id].clone();
    let members = input.name.is_some() || input.space_ids.is_some() || input.screen_ids.is_some();
    if members {
        if old.automatic {
            return Err(ApiError::conflict(
                "automatic_group",
                "This group is built from its spaces, so you can't edit it. Change the spaces instead.",
            ));
        }
        if !access::can_manage_group(&p, old.automatic, &old.spaces) {
            return Err(ApiError::forbidden()
                .because("group_manage_required")
                .with("group", &id));
        }
    }
    if input.fallback_playlist_id.is_some() {
        access::require_group(&p, &w, &id, SpaceRole::Editor)?;
    }
    let name = match &input.name {
        Some(n) => clean_name(n)?,
        None => old.name.clone(),
    };
    let spaces = match &input.space_ids {
        Some(ids) => check_group_spaces(&s, &p, ids).await?,
        None => old.spaces.iter().cloned().collect(),
    };
    let screens = match &input.screen_ids {
        Some(ids) => dedup(ids.clone()),
        None => old.screens.iter().cloned().collect(),
    };
    let added: Vec<String> = screens
        .iter()
        .filter(|sc| !old.screens.contains(*sc))
        .cloned()
        .collect();
    let removed: Vec<String> = sorted(old.screens.iter().filter(|sc| !screens.contains(*sc)))
        .into_iter()
        .cloned()
        .collect();
    let new_spaces = spaces.iter().any(|sp| !old.spaces.contains(sp));
    if members {
        // Adding a space requires permission to give every member to it.
        check_members(&p, &w, &spaces, if new_spaces { &screens } else { &added })?;
    }
    if let Some(g) = w.groups.get_mut(&id) {
        g.name = name.clone();
        g.spaces = spaces.iter().cloned().collect();
        g.screens = screens.iter().cloned().collect();
    }

    // Check background conflicts against members as they will be.
    let mut others: Vec<(String, Vec<String>)> = vec![];
    if let Some(fallback) = &input.fallback_playlist_id {
        if let Some(playlist) = fallback {
            access::require_see_playlist(&p, &w, playlist)?;
            if !access::playlist_on_group(&w, playlist, &id) {
                return Err(access::playlist_not_on_group(&w, playlist, &id));
            }
        }
        if let Some(g) = w.groups.get_mut(&id) {
            g.fallback = fallback.clone();
            g.fallback_skip.clear();
        }
        let mut conflicts =
            schedule::background_conflicts(&w, &id, &schedule::playlist_names(&s).await?);
        schedule::redact_conflicts(&p, &w, &[], &mut conflicts);
        if !conflicts.is_empty() {
            match input.resolution {
                None => return Err(schedule::conflict_error(&conflicts)),
                Some(Resolution::Skip) => {
                    if let Some(g) = w.groups.get_mut(&id) {
                        g.fallback_skip
                            .extend(conflicts.iter().flat_map(|c| c.screen_ids.clone()));
                    }
                }
                Some(Resolution::Replace) => {
                    for c in &conflicts {
                        let Some(other) = &c.group_id else { continue };
                        let og = &w.groups[other];
                        if !access::can_manage_group(&p, og.automatic, &og.spaces) {
                            return Err(schedule::conflict_error(std::slice::from_ref(c)));
                        }
                        let mut skip = og.fallback_skip.clone();
                        skip.extend(c.screen_ids.iter().cloned());
                        others.push((other.clone(), sorted(&skip).into_iter().cloned().collect()));
                    }
                }
            }
        }
    }

    let mut tx = s.db.begin().await?;
    // Automatic groups are stored only for what is set on them.
    sqlx::query("INSERT OR IGNORE INTO screen_groups (id, name, created_at) VALUES (?, ?, ?)")
        .bind(&id)
        .bind(&name)
        .bind(now())
        .execute(&mut *tx)
        .await?;
    if members {
        sqlx::query("UPDATE screen_groups SET name = ? WHERE id = ?")
            .bind(&name)
            .bind(&id)
            .execute(&mut *tx)
            .await?;
        store_members(&mut tx, &id, &spaces, &screens).await?;
        // Overrides made through the group end for screens that left it.
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE screens SET {} WHERE override_group_id = ? AND id IN (SELECT value FROM json_each(?))",
            schedule::CLEAR_OVERRIDE
        )))
        .bind(&id)
        .bind(serde_json::to_string(&removed)?)
        .execute(&mut *tx)
        .await?;
    }
    if input.fallback_playlist_id.is_some() {
        let g = &w.groups[&id];
        sqlx::query(
            "UPDATE screen_groups SET fallback_playlist_id = ?, fallback_skip_screen_ids = ?, fallback_set_at = ? WHERE id = ?",
        )
        .bind(&g.fallback)
        .bind(serde_json::to_string(&sorted(&g.fallback_skip))?)
        .bind(g.fallback.is_some().then(now))
        .bind(&id)
        .execute(&mut *tx)
        .await?;
        for (other, skip) in &others {
            sqlx::query("UPDATE screen_groups SET fallback_skip_screen_ids = ? WHERE id = ?")
                .bind(serde_json::to_string(skip)?)
                .bind(other)
                .execute(&mut *tx)
                .await?;
        }
    }
    tx.commit().await?;
    drop(gate);
    if members {
        audit::record(
            &s,
            Some(&p),
            "screen_group.updated",
            Some(&id),
            json!({ "name": name, "space_ids": spaces, "added": added, "removed": removed }),
        )
        .await;
    }
    notify_screen_groups_changed(&s, &p).await?;
    Ok(Json(presented(&s, &p, &id).await?))
}

/// Removes a group as a target. Returns entries deleted for having no targets left.
pub async fn drop_group(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    id: &str,
) -> ApiResult<Vec<String>> {
    sqlx::query(
        "UPDATE schedule_entries SET group_ids = (SELECT json_group_array(value) FROM json_each(group_ids) WHERE value != ?1)
         WHERE EXISTS (SELECT 1 FROM json_each(group_ids) WHERE value = ?1)",
    )
    .bind(id)
    .execute(&mut **tx)
    .await?;
    let emptied: Vec<String> = sqlx::query_scalar(
        "DELETE FROM schedule_entries WHERE json_array_length(screen_ids) = 0 AND json_array_length(group_ids) = 0 RETURNING id",
    )
    .fetch_all(&mut **tx)
    .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE screens SET {} WHERE override_group_id = ?",
        schedule::CLEAR_OVERRIDE
    )))
    .bind(id)
    .execute(&mut **tx)
    .await?;
    sqlx::query("DELETE FROM screen_groups WHERE id = ?")
        .bind(id)
        .execute(&mut **tx)
        .await?;
    Ok(emptied)
}

pub async fn delete(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    super::assignments::require_user(&p)?;
    let gate = s.schedule_gate.lock().await;
    let w = World::load(&s).await?;
    access::require_group(&p, &w, &id, SpaceRole::Operator)?;
    let g = &w.groups[&id];
    if g.automatic {
        return Err(ApiError::conflict(
            "automatic_group",
            "This group is built from its spaces, so you can't remove it. Change the spaces instead.",
        ));
    }
    if !access::can_manage_group(&p, g.automatic, &g.spaces) {
        return Err(ApiError::forbidden()
            .because("group_manage_required")
            .with("group", &id));
    }
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    crate::auth::require_fresh_key_conn(&mut tx, &p).await?;
    if p.kind == crate::auth::Kind::User {
        crate::auth::require_fresh_user_conn(&mut tx, &p).await?;
    }
    let mut fresh_manage = false;
    if p.is_org_admin() {
        match crate::auth::require_fresh_org_admin_conn(&mut tx, &s, &p).await {
            Ok(()) => fresh_manage = true,
            Err(e) if e.reason == Some("access_changed") => {}
            Err(e) => return Err(e),
        }
    }
    if !fresh_manage {
        if g.spaces.is_empty() {
            return Err(ApiError::access_changed());
        }
        for sid in &g.spaces {
            crate::auth::require_fresh_space_role_conn(&mut tx, &s, &p, sid, SpaceRole::Admin)
                .await?;
        }
    }
    let emptied = drop_group(&mut tx, &id).await?;
    tx.commit().await?;
    drop(gate);
    for entry in &emptied {
        crate::notices::resolve_entry(&s, entry).await?;
    }
    audit::record(
        &s,
        Some(&p),
        "screen_group.deleted",
        Some(&id),
        json!({ "name": g.name, "entry_ids": emptied }),
    )
    .await;
    notify_screen_groups_changed(&s, &p).await?;
    Ok(StatusCode::NO_CONTENT)
}
