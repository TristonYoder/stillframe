use crate::error::ApiQuery;
use std::collections::{BTreeSet, HashMap, HashSet};

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{
    access,
    auth::{Principal, SpaceRole},
    error::{ApiError, ApiJson, ApiResult},
    models::{
        default_placement_width, CommandName, PlacementStyle, Screen, ScreenCommand,
        ScreenMonitoring, ScreenOverride, ScreenOverrideInput, ScreenPatch, ScreenPlacement,
        ScreenRow, ScreenState, ScreenStatus, MAX_PLACEMENT_WIDTH, MIN_PLACEMENT_WIDTH,
        SCREEN_COLUMNS,
    },
    notices::{self, Actor},
    reach::{self, World},
    schedule::{self, Clash, CLEAR_OVERRIDE},
    state::AppState,
    util::{clean_name, now},
};

#[derive(Serialize, Clone, Debug)]
pub struct Warning {
    pub code: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screen_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playlist_id: Option<String>,
}

fn build_screen(
    s: &AppState,
    w: &World,
    p: Option<&Principal>,
    row: ScreenRow,
    outputs: &HashMap<String, Vec<String>>,
    monitors: &HashMap<String, (String, String, Option<String>)>,
) -> Screen {
    let online = row.node_id.as_deref().is_some_and(|n| s.hub.is_online(n));
    let status = if online {
        s.statuses
            .lock()
            .get(&row.id)
            .cloned()
            .unwrap_or_else(|| ScreenStatus::simple(ScreenState::Idle))
    } else {
        ScreenStatus::simple(ScreenState::Offline)
    };
    let override_ = row.override_set.then(|| ScreenOverride {
        playlist_id: row.override_playlist_id.clone(),
        until: row.override_until.clone(),
        set_at: row.override_set_at.clone().unwrap_or_default(),
        set_by: row.override_set_by.clone(),
        set_by_name: row.override_set_by_name.clone(),
        space_id: row.override_space_id.clone(),
        group_id: row.override_group_id.clone(),
    });
    let placement = match (row.placement_plan_id, row.placement_x, row.placement_y) {
        (Some(floor_plan_id), Some(x), Some(y)) => Some(ScreenPlacement {
            floor_plan_id,
            x,
            y,
            width: row.placement_width.unwrap_or_else(default_placement_width),
            style: match row.placement_style.as_deref() {
                Some("icon") => PlacementStyle::Icon,
                _ => PlacementStyle::Preview,
            },
        }),
        _ => None,
    };
    let mut group_ids: Vec<String> = w
        .groups
        .iter()
        .filter(|(id, g)| {
            g.screens.contains(&row.id) && p.is_some_and(|p| access::group_role(p, w, id).is_some())
        })
        .map(|(id, _)| id.clone())
        .collect();
    group_ids.sort();
    let monitoring = monitors
        .get(&row.id)
        .map(|(node_id, job, watched)| ScreenMonitoring {
            online: s.hub.is_online(node_id),
            node_id: node_id.clone(),
            job: job.clone(),
            screen_id: watched
                .clone()
                .filter(|id| p.is_some_and(|p| access::screen_role(p, w, id).is_some())),
        });
    Screen {
        monitoring,
        group_ids,
        space_ids: w.spaces_of(&row.id),
        role: p.and_then(|p| access::screen_role(p, w, &row.id)),
        output_keys: outputs.get(&row.id).cloned().unwrap_or_default(),
        id: row.id,
        name: row.name,
        fallback_playlist_id: row.fallback_playlist_id,
        timezone: row.timezone,
        override_,
        placement,
        node_id: row.node_id,
        online,
        status,
        last_seen_at: row.last_seen_at,
        created_at: row.created_at,
    }
}

/// Screens as `p` sees them. `None` means a device, which holds no role.
pub async fn screens_from_rows(
    s: &AppState,
    w: &World,
    p: Option<&Principal>,
    rows: Vec<ScreenRow>,
) -> ApiResult<Vec<Screen>> {
    let pairs: Vec<(String, String)> = sqlx::query_as(
        "SELECT a.screen_id, a.output_key FROM assignments a JOIN screens s ON s.id = a.screen_id AND s.node_id = a.node_id \
         WHERE a.job = 'program' ORDER BY a.output_key",
    )
    .fetch_all(&s.db)
    .await?;
    let mut outputs: HashMap<String, Vec<String>> = HashMap::new();
    for (screen, key) in pairs {
        outputs.entry(screen).or_default().push(key);
    }
    // Unplayed screens whose single-output device now only watches or controls.
    let repurposed: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT s.id, n.id, a.job, a.screen_id FROM screens s
         JOIN nodes n ON n.id = s.last_node_id AND n.single
         JOIN assignments a ON a.node_id = n.id AND a.job IN ('confidence', 'control')
         WHERE s.node_id IS NULL
           AND NOT EXISTS (SELECT 1 FROM assignments x WHERE x.node_id = n.id AND x.job = 'program')",
    )
    .fetch_all(&s.db)
    .await?;
    let monitors: HashMap<_, _> = repurposed
        .into_iter()
        .map(|(screen, node, job, watched)| (screen, (node, job, watched)))
        .collect();
    Ok(rows
        .into_iter()
        .map(|r| build_screen(s, w, p, r, &outputs, &monitors))
        .collect())
}

pub async fn screen_from_row(
    s: &AppState,
    p: Option<&Principal>,
    row: ScreenRow,
) -> ApiResult<Screen> {
    let w = World::load(s).await?;
    Ok(screens_from_rows(s, &w, p, vec![row]).await?.remove(0))
}

pub async fn fetch_row(s: &AppState, id: &str) -> ApiResult<ScreenRow> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {SCREEN_COLUMNS} FROM screens WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(&s.db)
    .await?
    .ok_or_else(|| ApiError::missing(crate::error::missing::SCREEN))
}

pub async fn list(
    State(s): State<AppState>,
    p: Principal,
    ApiQuery(q): ApiQuery<super::ListQuery>,
) -> ApiResult<Json<Vec<Screen>>> {
    super::assignments::require_user(&p)?;
    let w = World::load(&s).await?;
    if let Some(space) = &q.space_id {
        access::require_space(&p, space, SpaceRole::Operator)?;
    }
    let rows: Vec<ScreenRow> = schedule::all_screens(&s)
        .await?
        .into_iter()
        .filter(|r| access::can_see_screen(&p, &w, &r.id))
        .filter(|r| {
            q.space_id
                .as_ref()
                .is_none_or(|space| w.screen_in(&r.id, space))
        })
        .collect();
    Ok(Json(screens_from_rows(&s, &w, Some(&p), rows).await?))
}

/// The screen and a snapshot, for a caller holding at least `min` on it.
async fn held(
    s: &AppState,
    p: &Principal,
    id: &str,
    min: SpaceRole,
) -> ApiResult<(ScreenRow, World)> {
    super::assignments::require_user(p)?;
    let w = World::load(s).await?;
    let row = fetch_row(s, id).await?;
    access::require_screen(p, &w, id, min)?;
    Ok((row, w))
}

pub async fn get(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<Json<Screen>> {
    let (row, w) = held(&s, &p, &id, SpaceRole::Operator).await?;
    Ok(Json(
        screens_from_rows(&s, &w, Some(&p), vec![row])
            .await?
            .remove(0),
    ))
}

/// Checks playlist visibility and availability on `screen` or `group`. Returns its version.
async fn check_playlist(
    s: &AppState,
    w: &World,
    p: &Principal,
    screen: &str,
    playlist: Option<&str>,
    group: Option<&str>,
) -> ApiResult<i64> {
    let Some(pid) = playlist else { return Ok(0) };
    // Devices and guest links are held to the screen's own playlists below.
    if !p.is_device() && !p.is_guest() {
        access::require_see_playlist(p, w, pid)?;
    }
    let version = sqlx::query_scalar::<_, i64>("SELECT version FROM playlists WHERE id = ?")
        .bind(pid)
        .fetch_optional(&s.db)
        .await?
        .ok_or_else(|| access::playlist_unavailable(w, pid, screen, "playlist_unknown"))?;
    if !w.override_holds(screen, Some(pid), group) {
        return Err(access::playlist_unavailable(
            w,
            pid,
            screen,
            "not_on_screen",
        ));
    }
    Ok(version)
}

pub async fn patch(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(patch): ApiJson<ScreenPatch>,
) -> ApiResult<Json<Screen>> {
    // Access as it is now that the body is in, not as it was when the request began.
    let p = crate::auth::refreshed(&s, &p).await?;
    let (row, w) = held(&s, &p, &id, SpaceRole::Editor).await?;
    // Arranging floor plans is org-admin only. Everyone else can look.
    if patch.placement.is_some() {
        p.require_admin()?;
    }
    let actor = Actor::of(&p, &w, &id);
    let name = match &patch.name {
        Some(n) => Some(clean_name(n)?),
        None => None,
    };
    let timezone = match &patch.timezone {
        Some(t) => {
            if let Some(tz) = t {
                schedule::check_timezone(tz)?;
            }
            Some(t.as_ref().map(|t| t.trim().to_string()))
        }
        None => None,
    };
    let mut version = 0;
    if let Some(fallback) = &patch.fallback_playlist_id {
        version = check_playlist(&s, &w, &p, &id, fallback.as_deref(), None).await?;
    }
    if let Some(Some(pl)) = &patch.placement {
        if !(0.0..=1.0).contains(&pl.x) || !(0.0..=1.0).contains(&pl.y) {
            return Err(ApiError::bad_request(
                "That spot is off the floor plan. Place the screen on the plan.",
            )
            .because("placement_invalid"));
        }
        if !(MIN_PLACEMENT_WIDTH..=MAX_PLACEMENT_WIDTH).contains(&pl.width) {
            return Err(ApiError::bad_request(
                "That screen size is out of range. Make it smaller or larger.",
            )
            .because("placement_invalid"));
        }
        let found: Option<String> = sqlx::query_scalar("SELECT id FROM floor_plans WHERE id = ?")
            .bind(&pl.floor_plan_id)
            .fetch_optional(&s.db)
            .await?;
        if found.is_none() {
            return Err(ApiError::unprocessable(
                "invalid_floor_plan",
                "That floor plan doesn't exist. Refresh and pick another.",
            ));
        }
    }

    if let Some(n) = &name {
        sqlx::query("UPDATE screens SET name = ? WHERE id = ?")
            .bind(n)
            .bind(&id)
            .execute(&s.db)
            .await?;
        notices::log(&s, &id, "renamed", &actor, json!({ "name": n })).await;
    }
    if let Some(placement) = &patch.placement {
        let pl = placement.as_ref();
        sqlx::query("UPDATE screens SET placement_plan_id = ?, placement_x = ?, placement_y = ?, placement_width = ?, placement_style = ? WHERE id = ?")
            .bind(pl.map(|p| &p.floor_plan_id))
            .bind(pl.map(|p| p.x))
            .bind(pl.map(|p| p.y))
            .bind(pl.map(|p| p.width))
            .bind(pl.map(|p| p.style.as_str()))
            .bind(&id)
            .execute(&s.db)
            .await?;
        notices::log(&s, &id, "placed", &actor, json!({ "placement": pl })).await;
    }
    if let Some(fallback) = &patch.fallback_playlist_id {
        sqlx::query("UPDATE screens SET fallback_playlist_id = ? WHERE id = ?")
            .bind(fallback)
            .bind(&id)
            .execute(&s.db)
            .await?;
        notices::log(
            &s,
            &id,
            "fallback",
            &actor,
            json!({ "playlist_id": fallback }),
        )
        .await;
    }
    if let Some(tz) = &timezone {
        sqlx::query("UPDATE screens SET timezone = ? WHERE id = ?")
            .bind(tz)
            .bind(&id)
            .execute(&s.db)
            .await?;
        notices::log(&s, &id, "timezone", &actor, json!({ "timezone": tz })).await;
        schedule::refresh_clashes(&s, Some(&p)).await?;
    }
    if patch.fallback_playlist_id.is_some() || timezone.is_some() || name.is_some() {
        notify_screen_changed(&s, &row, version).await;
    } else {
        broadcast_screen_updated(&s, &id).await;
    }
    Ok(Json(
        screen_from_row(&s, Some(&p), fetch_row(&s, &id).await?).await?,
    ))
}

/// Warnings for a screen whose fallback or override is no longer available.
pub fn availability_warnings(w: &World, row: &ScreenRow) -> Vec<Warning> {
    let mut out = vec![];
    if let Some(pl) = row
        .fallback_playlist_id
        .as_deref()
        .filter(|p| !access::playlist_available(w, p, &row.id))
    {
        out.push(Warning {
            code: "fallback_unavailable",
            message: format!(
                "{}: the fallback playlist is gone, so the home menu shows. Pick a new fallback.",
                row.name
            ),
            screen_id: Some(row.id.clone()),
            playlist_id: Some(pl.to_string()),
        });
    }
    if let Some(pl) = row.override_playlist_id.as_deref().filter(|p| {
        row.override_set && !w.override_holds(&row.id, Some(p), row.override_group_id.as_deref())
    }) {
        out.push(Warning {
            code: "override_unavailable",
            message: format!(
                "{}: the override playlist is gone and is skipped. Pick another playlist.",
                row.name
            ),
            screen_id: Some(row.id.clone()),
            playlist_id: Some(pl.to_string()),
        });
    }
    out
}

#[derive(Deserialize)]
pub struct SpaceIds {
    space_ids: Vec<String>,
}

/// Stores explicit spaces. `everyone` spaces are implicit and already hold every screen.
/// The screen leaves custom groups it was in through a space it no longer belongs to, so that
/// space's people can't keep reaching it through the group. Returns how many groups it left.
pub async fn set_spaces(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    screen_id: &str,
    space_ids: &[String],
) -> ApiResult<u64> {
    let before: Vec<String> =
        sqlx::query_scalar("SELECT space_id FROM screen_spaces WHERE screen_id = ?")
            .bind(screen_id)
            .fetch_all(&mut **tx)
            .await?;
    sqlx::query("DELETE FROM screen_spaces WHERE screen_id = ?")
        .bind(screen_id)
        .execute(&mut **tx)
        .await?;
    for space in space_ids {
        sqlx::query(
            "INSERT INTO screen_spaces (screen_id, space_id) SELECT ?, id FROM spaces WHERE id = ? AND NOT everyone",
        )
        .bind(screen_id)
        .bind(space)
        .execute(&mut **tx)
        .await?;
    }
    // Groups with one of the spaces the screen left and none it is still in.
    let left = sqlx::query(
        "DELETE FROM screen_group_screens WHERE screen_id = ?1 AND group_id IN (
             SELECT group_id FROM screen_group_spaces GROUP BY group_id
             HAVING SUM(space_id IN (SELECT value FROM json_each(?2))) > 0
                AND SUM(space_id IN (SELECT space_id FROM screen_spaces WHERE screen_id = ?1)
                        OR space_id IN (SELECT id FROM spaces WHERE everyone)) = 0)",
    )
    .bind(screen_id)
    .bind(serde_json::to_string(&before)?)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    Ok(left)
}

pub async fn put_spaces(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<SpaceIds>,
) -> ApiResult<Json<Value>> {
    // Access as it is now that the body is in, not as it was when the request began.
    let p = crate::auth::refreshed(&s, &p).await?;
    super::assignments::require_user(&p)?;
    let w = World::load(&s).await?;
    access::require_screen(&p, &w, &id, SpaceRole::Operator)?;
    p.require_admin()?;
    let row = fetch_row(&s, &id).await?;
    let spaces = reach::check_spaces(&s, &input.space_ids).await?;
    let before = reach::screen_space_ids(&s, &id).await?;
    let mut tx = s.db.begin().await?;
    let left_groups = set_spaces(&mut tx, &id, &spaces).await?;
    // Single-screen devices follow this screen. Screens made later start in its current spaces.
    if let Some(node) = &row.node_id {
        sqlx::query(
            "DELETE FROM node_spaces WHERE node_id = ? AND EXISTS (SELECT 1 FROM nodes WHERE id = node_id AND single)",
        )
        .bind(node)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "INSERT OR IGNORE INTO node_spaces (node_id, space_id) SELECT n.id, ss.space_id FROM nodes n
             JOIN screen_spaces ss ON ss.screen_id = ? WHERE n.id = ? AND n.single",
        )
        .bind(&id)
        .bind(node)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    let w = World::load(&s).await?;
    let warnings = availability_warnings(&w, &row);
    let clashes = schedule::refresh_clashes(&s, Some(&p)).await?;
    notices::sync_spaceless(&s, &id).await?;
    notices::log(
        &s,
        &id,
        "spaces",
        &Actor::of(&p, &w, &id),
        json!({ "space_ids": w.spaces_of(&id) }),
    )
    .await;
    s.hub.broadcast_spaces(
        &before,
        &json!({ "type": "screen_updated", "screen_id": id }),
    );
    notify_screen_changed(&s, &row, 0).await;
    schedule::broadcast_changed(&s);
    if left_groups > 0 {
        schedule::notify_screens(&s).await;
        s.hub
            .broadcast_all(&json!({ "type": "screen_groups_changed" }));
    }
    let screen = screens_from_rows(&s, &w, Some(&p), vec![fetch_row(&s, &id).await?])
        .await?
        .remove(0);
    Ok(Json(
        json!({ "screen": screen, "clashes": clashes, "warnings": warnings }),
    ))
}

#[derive(Deserialize)]
pub struct EventsQuery {
    limit: Option<i64>,
}

#[derive(Serialize, sqlx::FromRow)]
struct EventRow {
    id: String,
    screen_id: String,
    kind: String,
    user_sub: Option<String>,
    user_name: Option<String>,
    space_id: Option<String>,
    detail: String,
    created_at: String,
}

/// The latest screen report and up to a week of hourly ones.
pub async fn report(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    held(&s, &p, &id, SpaceRole::Operator).await?;
    let history: Vec<Value> = crate::reports::history(&s, &id, crate::reports::HISTORY)
        .await?
        .into_iter()
        .map(|(at, r)| {
            let mut v = json!(r);
            v["reported_at"] = json!(at);
            v
        })
        .collect();
    Ok(Json(
        json!({ "latest": history.first(), "history": history }),
    ))
}

pub async fn events(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiQuery(q): ApiQuery<EventsQuery>,
) -> ApiResult<Json<Vec<Value>>> {
    held(&s, &p, &id, SpaceRole::Operator).await?;
    let rows: Vec<EventRow> = sqlx::query_as(
        "SELECT id, screen_id, kind, user_sub, user_name, space_id, detail, created_at FROM screen_events WHERE screen_id = ? \
         ORDER BY created_at DESC, rowid DESC LIMIT ?",
    )
    .bind(&id)
    .bind(q.limit.unwrap_or(100).clamp(1, 500))
    .fetch_all(&s.db)
    .await?;
    Ok(Json(
        rows.into_iter()
            .map(|r| {
                let mut v = json!({ "id": r.id, "screen_id": r.screen_id, "kind": r.kind, "created_at": r.created_at });
                v["detail"] = serde_json::from_str(&r.detail).unwrap_or_else(|_| json!({}));
                for (k, val) in [("user_sub", r.user_sub), ("user_name", r.user_name), ("space_id", r.space_id)] {
                    if let Some(val) = val {
                        v[k] = json!(val);
                    }
                }
                v
            })
            .collect(),
    ))
}

/// Sets an override after caller checks. `p` may be a device. `group` is the accessing group.
pub async fn set_override_row(
    s: &AppState,
    w: &World,
    p: &Principal,
    row: &ScreenRow,
    playlist: Option<&str>,
    until: Option<chrono::DateTime<chrono::Utc>>,
    group: Option<&str>,
) -> ApiResult<()> {
    let version = check_playlist(s, w, p, &row.id, playlist, group).await?;
    if until.is_some_and(|u| u <= chrono::Utc::now()) {
        return Err(ApiError::unprocessable(
            "invalid_override",
            "The end time has passed. Pick a later time.",
        ));
    }
    let actor = Actor::of(p, w, &row.id);
    // Use the playlist's space, or the space the person acts through.
    let space = match playlist {
        Some(pl) => w.playlist_space.get(pl).cloned(),
        None => actor.space_id.clone(),
    };
    let until = until.map(crate::util::stamp);
    sqlx::query(
        "UPDATE screens SET override_set = 1, override_playlist_id = ?, override_until = ?, override_set_at = ?, \
         override_set_by = ?, override_set_by_name = ?, override_space_id = ?, override_group_id = ? WHERE id = ?",
    )
    .bind(playlist)
    .bind(&until)
    .bind(now())
    .bind(&actor.sub)
    .bind(&actor.name)
    .bind(&space)
    .bind(group)
    .bind(&row.id)
    .execute(&s.db)
    .await?;
    notices::log(
        s,
        &row.id,
        "override",
        &actor,
        json!({ "playlist_id": playlist, "until": until }),
    )
    .await;
    notify_screen_changed(s, row, version).await;
    Ok(())
}

pub async fn clear_override_row(
    s: &AppState,
    w: &World,
    p: &Principal,
    row: &ScreenRow,
) -> ApiResult<()> {
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE screens SET {CLEAR_OVERRIDE} WHERE id = ?"
    )))
    .bind(&row.id)
    .execute(&s.db)
    .await?;
    notices::log(
        s,
        &row.id,
        "override_cleared",
        &Actor::of(p, w, &row.id),
        json!({}),
    )
    .await;
    notify_screen_changed(s, row, 0).await;
    Ok(())
}

pub async fn notify_screen_changed(s: &AppState, row: &ScreenRow, version: i64) {
    s.notify_manifest(row.node_id.as_deref(), &row.id, version);
    s.schedule_wake.notify_one();
    broadcast_screen_updated(s, &row.id).await;
}

/// Override expiry: explicit `until`, or the schedule's next change when `next_change`.
async fn override_until(
    s: &AppState,
    row: &ScreenRow,
    until: Option<chrono::DateTime<chrono::Utc>>,
    next_change: bool,
) -> ApiResult<Option<chrono::DateTime<chrono::Utc>>> {
    Ok(match (until, next_change) {
        (Some(u), _) => Some(u),
        (None, true) => {
            schedule::next_change(&schedule::base_timeline(s, row, chrono::Utc::now()).await?)
        }
        (None, false) => None,
    })
}

pub async fn set_override(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<ScreenOverrideInput>,
) -> ApiResult<Json<Screen>> {
    // Access as it is now that the body is in, not as it was when the request began.
    let p = crate::auth::refreshed(&s, &p).await?;
    let (row, w) = held(&s, &p, &id, SpaceRole::Operator).await?;
    let until = override_until(&s, &row, input.until, input.until_next_change).await?;
    set_override_row(&s, &w, &p, &row, input.playlist_id.as_deref(), until, None).await?;
    Ok(Json(
        screen_from_row(&s, Some(&p), fetch_row(&s, &id).await?).await?,
    ))
}

pub async fn clear_override(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<Json<Screen>> {
    // Access as it is now that the body is in, not as it was when the request began.
    let p = crate::auth::refreshed(&s, &p).await?;
    let (row, w) = held(&s, &p, &id, SpaceRole::Operator).await?;
    clear_override_row(&s, &w, &p, &row).await?;
    Ok(Json(
        screen_from_row(&s, Some(&p), fetch_row(&s, &id).await?).await?,
    ))
}

#[derive(Deserialize)]
pub struct BulkOverride {
    #[serde(default)]
    screen_ids: Vec<String>,
    /// Every screen of these spaces that the caller operates.
    #[serde(default)]
    space_ids: Vec<String>,
    /// Every current member of these groups. Needs operator on the group, not on each screen.
    #[serde(default)]
    group_ids: Vec<String>,
    playlist_id: Option<String>,
    until: Option<chrono::DateTime<chrono::Utc>>,
    /// End each override at its own next schedule change. `until`, if set, takes priority.
    #[serde(default)]
    until_next_change: bool,
    #[serde(default)]
    clear: bool,
    /// Every screen the caller operates.
    #[serde(default)]
    all: bool,
}

/// One target screen and the group used to reach it, if not directly.
struct Target {
    screen: String,
    group: Option<String>,
}

/// `ids` without repeats, in the order first named.
fn unique(ids: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    ids.iter().filter(|id| seen.insert(*id)).cloned().collect()
}

/// Collects operable screens by id, space, group, or `all`. `playlist` can use a group.
fn bulk_targets(
    p: &Principal,
    w: &World,
    screen_ids: &[String],
    space_ids: &[String],
    group_ids: &[String],
    all: bool,
    playlist: Option<&str>,
) -> ApiResult<Vec<Target>> {
    let mut direct: Vec<String> = vec![];
    for id in screen_ids {
        access::require_screen(p, w, id, SpaceRole::Operator)?;
        if !direct.contains(id) {
            direct.push(id.clone());
        }
    }
    let spaces: HashSet<&String> = space_ids.iter().collect();
    let mut matched: Vec<&String> = w
        .screen_spaces
        .iter()
        .filter(|(id, held)| {
            (all || held.iter().any(|x| spaces.contains(x))) && access::can_see_screen(p, w, id)
        })
        .map(|(id, _)| id)
        .collect();
    matched.sort();
    for id in matched {
        if !direct.contains(id) {
            direct.push(id.clone());
        }
    }
    // A repeated group would multiply every step below.
    let group_ids = &unique(group_ids);
    for group in group_ids {
        access::require_group(p, w, group, SpaceRole::Operator)?;
    }
    // The first named group holding the screen, preferring one that has the playlist.
    let through = |screen: &str| {
        let holding = || group_ids.iter().filter(|g| w.in_group(screen, g));
        playlist
            .and_then(|pl| holding().find(|g| access::playlist_on_group(w, pl, g)))
            .or_else(|| holding().next())
            .cloned()
    };
    let mut targets: Vec<Target> = direct
        .into_iter()
        .map(|screen| {
            let group = playlist
                .filter(|pl| !access::playlist_available(w, pl, &screen))
                .and_then(|_| through(&screen));
            Target { screen, group }
        })
        .collect();
    let members: BTreeSet<&String> = group_ids
        .iter()
        .filter_map(|g| w.groups.get(g))
        .flat_map(|g| &g.screens)
        .collect();
    let named: HashSet<String> = targets.iter().map(|t| t.screen.clone()).collect();
    for screen in members {
        if !named.contains(screen) {
            targets.push(Target {
                screen: screen.clone(),
                group: through(screen),
            });
        }
    }
    if targets.is_empty() {
        return Err(ApiError::unprocessable(
            "no_screens",
            "None of the screens you can operate match. Pick other screens or ask an admin.",
        ));
    }
    Ok(targets)
}

pub async fn bulk_override(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<BulkOverride>,
) -> ApiResult<Json<Value>> {
    // Access as it is now that the body is in, not as it was when the request began.
    let p = crate::auth::refreshed(&s, &p).await?;
    super::assignments::require_user(&p)?;
    let w = World::load(&s).await?;
    let playlist = input.playlist_id.as_deref().filter(|_| !input.clear);
    let targets = bulk_targets(
        &p,
        &w,
        &input.screen_ids,
        &input.space_ids,
        &input.group_ids,
        input.all,
        playlist,
    )?;
    crate::limits::charge_rows(&s, &p, targets.len())?;
    if let Some(pl) = playlist {
        access::require_see_playlist(&p, &w, pl)?;
    }
    let mut warnings = vec![];
    let mut done = vec![];
    let mut applied = vec![];
    for Target { screen: id, group } in targets {
        let row = fetch_row(&s, &id).await?;
        if input.clear {
            clear_override_row(&s, &w, &p, &row).await?;
        } else if playlist.is_some_and(|pl| !w.override_holds(&id, Some(pl), group.as_deref())) {
            warnings.push(Warning {
                code: "override_unavailable",
                message: format!(
                    "{}: that playlist can't play on this screen. Pick another.",
                    row.name
                ),
                screen_id: Some(id.clone()),
                playlist_id: input.playlist_id.clone(),
            });
            continue;
        } else {
            let until = override_until(&s, &row, input.until, input.until_next_change).await?;
            set_override_row(&s, &w, &p, &row, playlist, until, group.as_deref()).await?;
        }
        applied.push(id.clone());
        // Screens reached through groups need not be visible. Return only their ids.
        if access::can_see_screen(&p, &w, &id) {
            done.push(fetch_row(&s, &id).await?);
        }
    }
    let screens = screens_from_rows(&s, &w, Some(&p), done).await?;
    Ok(Json(
        json!({ "screens": screens, "screen_ids": applied, "warnings": warnings }),
    ))
}

/// Builds `screen_offline`. `screen_id` is always set. `last_seen_at` appears when known.
pub async fn offline_message(s: &AppState, screen_id: &str) -> serde_json::Value {
    let seen: Option<(Option<String>,)> =
        sqlx::query_as("SELECT last_seen_at FROM screens WHERE id = ?")
            .bind(screen_id)
            .fetch_optional(&s.db)
            .await
            .ok()
            .flatten();
    offline_message_at(screen_id, seen.and_then(|(t,)| t))
}

fn offline_message_at(screen_id: &str, last_seen_at: Option<String>) -> serde_json::Value {
    let mut msg = json!({ "type": "screen_offline", "screen_id": screen_id });
    if let Some(t) = last_seen_at {
        msg["last_seen_at"] = json!(t);
    }
    msg
}

pub async fn broadcast_screen_updated(s: &AppState, screen_id: &str) {
    s.broadcast_screen(
        screen_id,
        &json!({ "type": "screen_updated", "screen_id": screen_id }),
    )
    .await;
}

pub async fn node_updated(s: &AppState, node_id: &str) {
    s.broadcast_node(
        node_id,
        &json!({ "type": "node_updated", "node_id": node_id }),
    )
    .await;
}

/// Result of deleting screens, shared by screen and node deletion.
#[derive(Default)]
pub struct DeletedScreens {
    /// Node unpaired by deletion. Its token and socket are already gone.
    pub removed_node: Option<String>,
}

pub(super) fn require_player(node: &crate::models::NodeRow) -> ApiResult<()> {
    if crate::assignments::Mode::parse(&node.mode) != crate::assignments::Mode::Player {
        return Err(ApiError::unprocessable(
            "job_not_allowed_in_mode",
            "This kind of device can't own screens. Pick a player device.",
        )
        .because("screens_need_player"));
    }
    Ok(())
}

/// Room for one more screen on this node and in the organization. Run it in the inserting tx.
/// Counting screens ever created means releasing or recreating can't get around the node's cap.
pub(super) async fn check_screen_room(
    conn: &mut sqlx::SqliteConnection,
    node_id: &str,
) -> ApiResult<()> {
    let made: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM screens WHERE created_by_node = ? OR node_id = ?")
            .bind(node_id)
            .bind(node_id)
            .fetch_one(&mut *conn)
            .await?;
    let max_screens: i64 = sqlx::query_scalar("SELECT max_screens FROM nodes WHERE id = ?")
        .bind(node_id)
        .fetch_one(&mut *conn)
        .await?;
    if made >= max_screens {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "screen_limit",
            "This device has the most screens it can. Remove one first.",
        )
        .because("screen_limit")
        .with("max", max_screens));
    }
    if made >= super::device::MAX_OUTPUTS as i64 {
        return Err(ApiError::unprocessable(
            "too_many_screens",
            "This device has the most screens it can. Remove one first.",
        )
        .with("max", super::device::MAX_OUTPUTS));
    }
    let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM screens")
        .fetch_one(&mut *conn)
        .await?;
    if total >= crate::limits::MAX_SCREENS {
        return Err(ApiError::unprocessable(
            "too_many_screens",
            "Your organization has the most screens allowed. Remove one first.",
        ));
    }
    Ok(())
}

/// Deletes screens with `DELETE /v1/screens/{id}` rules. `remove_node` also unpairs a node.
pub async fn delete_rows(
    s: &AppState,
    p: &Principal,
    rows: Vec<ScreenRow>,
    remove_node: Option<&str>,
) -> ApiResult<DeletedScreens> {
    delete_rows_because(s, p, rows, remove_node, "removed").await
}

/// Like `delete_rows`, but sends `reason`, `removed` or `disconnected`, to an unpaired device.
pub async fn delete_rows_because(
    s: &AppState,
    p: &Principal,
    rows: Vec<ScreenRow>,
    remove_node: Option<&str>,
    reason: &'static str,
) -> ApiResult<DeletedScreens> {
    // Read reach and ownership while screens still exist.
    let mut deleted: Vec<(String, Option<String>, Vec<String>)> = vec![];
    let seen: HashMap<String, Option<String>> = rows
        .iter()
        .map(|r| (r.id.clone(), r.last_seen_at.clone()))
        .collect();
    for row in &rows {
        deleted.push((
            row.id.clone(),
            row.node_id.clone(),
            reach::screen_space_ids(s, &row.id).await?,
        ));
    }

    // Record audiences for every device involved.
    let mut audiences: HashMap<String, Vec<String>> = HashMap::new();
    let involved: Vec<String> = sqlx::query_scalar(
        "SELECT node_id FROM assignments WHERE screen_id IN (SELECT value FROM json_each(?1))
         UNION SELECT node_id FROM screens WHERE node_id IS NOT NULL AND id IN (SELECT value FROM json_each(?1))
         UNION SELECT ?2 WHERE ?2 IS NOT NULL",
    )
    .bind(serde_json::to_string(&rows.iter().map(|r| &r.id).collect::<Vec<_>>())?)
    .bind(remove_node)
    .fetch_all(&s.db)
    .await?;
    for node_id in involved {
        let spaces = s.node_spaces(&node_id).await;
        audiences.insert(node_id, spaces);
    }

    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    let mut node_ids: Vec<String> = vec![];
    for row in &rows {
        let pointing: Vec<String> =
            sqlx::query_scalar("SELECT DISTINCT node_id FROM assignments WHERE screen_id = ?")
                .bind(&row.id)
                .fetch_all(&mut *tx)
                .await?;
        for node_id in pointing {
            if !node_ids.iter().any(|n| n == &node_id) {
                node_ids.push(node_id);
            }
        }
        if let Some(owner) = &row.node_id {
            if !node_ids.iter().any(|n| n == owner) {
                node_ids.push(owner.clone());
            }
        }
        // Turn jobs off and clear targets first. `ON DELETE SET NULL` can't leave a live job.
        sqlx::query("UPDATE assignments SET job = 'off', screen_id = NULL, settings = '{}' WHERE screen_id = ?")
            .bind(&row.id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM screens WHERE id = ?")
            .bind(&row.id)
            .execute(&mut *tx)
            .await?;
    }
    if let Some(node_id) = remove_node {
        // No job of a deleted node may survive, including control jobs on other screens.
        sqlx::query("DELETE FROM assignments WHERE node_id = ?")
            .bind(node_id)
            .execute(&mut *tx)
            .await?;
        if !node_ids.iter().any(|n| n == node_id) {
            node_ids.push(node_id.to_string());
        }
    }

    let mut versions = Vec::new();
    let mut removed_node = None;
    for node_id in &node_ids {
        let exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM nodes WHERE id = ?")
            .bind(node_id)
            .fetch_optional(&mut *tx)
            .await?;
        if exists.is_none() {
            continue;
        }
        let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM screens WHERE node_id = ?")
            .bind(node_id)
            .fetch_one(&mut *tx)
            .await?;
        // `nodes.single` is pairing kind, not screen count. Unpair only when nothing remains.
        let owned = rows
            .iter()
            .any(|r| r.node_id.as_deref() == Some(node_id.as_str()));
        if remove_node == Some(node_id.as_str()) || (owned && remaining == 0) {
            super::nodes::tombstone(&mut tx, node_id, reason).await?;
            sqlx::query("DELETE FROM nodes WHERE id = ?")
                .bind(node_id)
                .execute(&mut *tx)
                .await?;
            removed_node = Some(node_id.clone());
            continue;
        }
        crate::assignments::sync_reported_outputs(&mut tx, node_id).await?;
        let version: i64 = sqlx::query_scalar(
            "UPDATE nodes SET assignments_version = assignments_version + 1 WHERE id = ? RETURNING assignments_version",
        )
        .bind(node_id)
        .fetch_one(&mut *tx)
        .await?;
        versions.push((node_id.clone(), version));
    }
    // Remove deleted screens and entries left with no screen or group.
    let ids = serde_json::to_string(&rows.iter().map(|r| &r.id).collect::<Vec<_>>())?;
    sqlx::query(
        "UPDATE schedule_entries SET screen_ids = (SELECT json_group_array(value) FROM json_each(screen_ids)
             WHERE value NOT IN (SELECT value FROM json_each(?1)))
         WHERE EXISTS (SELECT 1 FROM json_each(screen_ids) WHERE value IN (SELECT value FROM json_each(?1)))",
    )
    .bind(&ids)
    .execute(&mut *tx)
    .await?;
    for (table, column) in [
        ("schedule_entries", "skip_screen_ids"),
        ("screen_groups", "fallback_skip_screen_ids"),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE {table} SET {column} = (SELECT json_group_array(value) FROM json_each({column})
                 WHERE value NOT IN (SELECT value FROM json_each(?1)))
             WHERE EXISTS (SELECT 1 FROM json_each({column}) WHERE value IN (SELECT value FROM json_each(?1)))"
        )))
        .bind(&ids)
        .execute(&mut *tx)
        .await?;
    }
    let emptied: Vec<String> = sqlx::query_scalar(
        "DELETE FROM schedule_entries WHERE json_array_length(screen_ids) = 0 AND json_array_length(group_ids) = 0 RETURNING id",
    )
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    for entry in &emptied {
        notices::resolve_entry(s, entry).await?;
    }

    for (screen_id, owner, spaces) in &deleted {
        s.statuses.lock().remove(screen_id);
        let offline = offline_message_at(screen_id, seen.get(screen_id).cloned().flatten());
        s.hub.broadcast_spaces(spaces, &offline);
        s.hub
            .send_subscribers(screen_id, owner.as_deref(), &offline);
    }
    if let Some(node_id) = &removed_node {
        s.forget_device_tokens(node_id);
        s.node_statuses.lock().remove(node_id);
        s.hub
            .send_node(node_id, &json!({ "type": "unpaired", "reason": reason }));
        s.hub.close_node(node_id);
        if remove_node.is_some() {
            // Explicit node deletion refreshes Studio. Incidental unpairing stays socket-only.
            s.hub.broadcast_spaces(
                audiences.get(node_id).map_or(&[][..], Vec::as_slice),
                &json!({ "type": "node_updated", "node_id": node_id }),
            );
        }
    }
    for (node_id, version) in &versions {
        s.hub.send_node(
            node_id,
            &json!({ "type": "assignments_changed", "version": version }),
        );
        s.hub.broadcast_spaces(
            audiences.get(node_id).map_or(&[][..], Vec::as_slice),
            &json!({ "type": "node_updated", "node_id": node_id }),
        );
        crate::assignments::refresh_subscriptions(s, node_id).await;
    }
    let screen_ids: Vec<String> = deleted.into_iter().map(|(id, _, _)| id).collect();
    for id in &screen_ids {
        notices::sync_spaceless(s, id).await?;
    }
    let _: Vec<Clash> = schedule::refresh_clashes(s, Some(p)).await?;
    Ok(DeletedScreens { removed_node })
}

pub async fn delete(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    p.require_admin()?;
    let row = fetch_row(&s, &id).await?;
    delete_rows(&s, &p, vec![row], None).await?;
    schedule::broadcast_changed(&s);
    Ok(StatusCode::NO_CONTENT)
}

pub async fn command(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(cmd): ApiJson<ScreenCommand>,
) -> ApiResult<StatusCode> {
    // Access as it is now that the body is in, not as it was when the request began.
    let p = crate::auth::refreshed(&s, &p).await?;
    let (row, w) = held(&s, &p, &id, SpaceRole::Operator).await?;
    let status = send_command(&s, &row, &cmd)?;
    notices::log(
        &s,
        &id,
        "command",
        &Actor::of(&p, &w, &id),
        json!({ "command": cmd }),
    )
    .await;
    Ok(status)
}

/// Validates a command and delivers it to the node that plays the screen.
pub fn send_command(s: &AppState, row: &ScreenRow, cmd: &ScreenCommand) -> ApiResult<StatusCode> {
    if matches!(cmd.name, CommandName::Jump) && cmd.item_index.is_none_or(|i| i < 0) {
        return Err(
            ApiError::bad_request("Jump needs an item number of 0 or more. Pick an item.")
                .because("item_index_invalid"),
        );
    }
    if cmd.step_index.is_some_and(|i| i < 0) {
        return Err(
            ApiError::bad_request("The page number must be 0 or more. Pick a page.")
                .because("step_index_invalid"),
        );
    }
    if cmd.on.is_some() && !matches!(cmd.name, CommandName::Blackout) {
        return Err(ApiError::bad_request(
            "Only blackout takes an on or off value. Remove it and try again.",
        )
        .because("on_invalid"));
    }
    if cmd.release.is_some() && !matches!(cmd.name, CommandName::Jump) {
        return Err(ApiError::bad_request(
            "Only jump takes a release value. Remove it and try again.",
        )
        .because("release_invalid"));
    }
    let offline = || {
        ApiError::conflict(
            "screen_offline",
            "That screen is offline. Check that its device is on and connected.",
        )
    };
    let online = row.node_id.as_deref().is_some_and(|n| s.hub.is_online(n));
    if !online {
        return Err(offline());
    }
    // The player toggles blackout. Skip sending an explicit state that already matches.
    if let (CommandName::Blackout, Some(want)) = (cmd.name, cmd.on) {
        let now_on = s
            .statuses
            .lock()
            .get(&row.id)
            .and_then(|st| st.blackout)
            .unwrap_or(false);
        if now_on == want {
            // Nothing to send, so repeat the status: the sender sees the screen already there.
            let (s, id) = (s.clone(), row.id.clone());
            let node = row.node_id.clone();
            tokio::spawn(async move { super::ws::repeat_status(&s, &id, node.as_deref()).await });
            return Ok(StatusCode::ACCEPTED);
        }
    }
    let wire = ScreenCommand {
        on: None,
        ..cmd.clone()
    };
    let delivered = row.node_id.as_deref().is_some_and(|n| {
        s.hub.send_node(
            n,
            &json!({ "type": "command", "screen_id": row.id, "command": wire }),
        )
    });
    if !delivered {
        return Err(offline());
    }
    Ok(StatusCode::ACCEPTED)
}

#[derive(Deserialize)]
pub struct BulkCommand {
    #[serde(default)]
    screen_ids: Vec<String>,
    #[serde(default)]
    space_ids: Vec<String>,
    #[serde(default)]
    group_ids: Vec<String>,
    /// Every screen the caller operates.
    #[serde(default)]
    all: bool,
    command: ScreenCommand,
}

/// Sends one command to screens by id, space, group, or `all`. Offline screens are reported.
pub async fn bulk_command(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<BulkCommand>,
) -> ApiResult<Json<Value>> {
    // Access as it is now that the body is in, not as it was when the request began.
    let p = crate::auth::refreshed(&s, &p).await?;
    super::assignments::require_user(&p)?;
    let w = World::load(&s).await?;
    let targets = bulk_targets(
        &p,
        &w,
        &input.screen_ids,
        &input.space_ids,
        &input.group_ids,
        input.all,
        None,
    )?;
    crate::limits::charge_rows(&s, &p, targets.len())?;
    let mut delivered = vec![];
    let mut offline = vec![];
    for Target { screen: id, .. } in targets {
        let row = fetch_row(&s, &id).await?;
        match send_command(&s, &row, &input.command) {
            Ok(_) => {
                notices::log(
                    &s,
                    &id,
                    "command",
                    &Actor::of(&p, &w, &id),
                    json!({ "command": input.command }),
                )
                .await;
                delivered.push(id);
            }
            Err(e) if e.code == "screen_offline" => offline.push(id),
            Err(e) => return Err(e),
        }
    }
    Ok(Json(json!({ "delivered": delivered, "offline": offline })))
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_repeated_group_is_counted_once() {
        let ids: Vec<String> = ["b", "a", "b", "b", "a"].map(String::from).into();
        assert_eq!(super::unique(&ids), ["b", "a"]);
    }
}
