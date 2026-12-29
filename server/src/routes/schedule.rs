use crate::error::ApiQuery;
use std::collections::{BTreeMap, HashMap, HashSet};

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::{
    access,
    auth::{Principal, SpaceRole},
    error::{ApiError, ApiJson, ApiResult},
    reach::World,
    schedule::{
        self, invalid, playlist_names, Clash, Conflict, Entry, EntryKind, EntryRow, Resolution,
        Segment, ENTRY_COLUMNS,
    },
    state::AppState,
    util::{new_id, now},
};

#[derive(Deserialize)]
pub struct EntryInput {
    playlist_id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    /// At least one screen or group across `screen_ids` and `group_ids`.
    #[serde(default)]
    screen_ids: Vec<String>,
    #[serde(default)]
    group_ids: Vec<String>,
    /// Screens reached through a target that this entry leaves alone.
    #[serde(default)]
    skip_screen_ids: Vec<String>,
    /// How to handle existing entries on affected screens.
    resolution: Option<Resolution>,
    kind: EntryKind,
    #[serde(default = "yes")]
    enabled: bool,
    #[serde(default)]
    days: Vec<u8>,
    start_time: Option<String>,
    end_time: Option<String>,
    starts_on: Option<String>,
    ends_on: Option<String>,
    #[serde(default)]
    skip_dates: Vec<String>,
    starts_at: Option<String>,
    ends_at: Option<String>,
}

fn yes() -> bool {
    true
}

#[derive(Serialize)]
pub struct ScheduleList {
    timezone: String,
    entries: Vec<Entry>,
}

/// Adds response-only fields to a stored entry.
fn entry_for_caller(
    p: &Principal,
    w: &World,
    names: &HashMap<String, String>,
    mut e: Entry,
) -> Entry {
    e.access = Some(
        if access::can_edit_entry(p, w, &e.screen_ids, &e.group_ids) {
            "edit"
        } else {
            "view"
        },
    );
    e.playlist_name = e
        .playlist_id
        .as_ref()
        .filter(|id| access::can_see_playlist(p, w, id))
        .and_then(|id| names.get(id).cloned());
    e
}

async fn fetch_entry_for_caller(s: &AppState, p: &Principal, id: &str) -> ApiResult<Entry> {
    let w = World::load(s).await?;
    Ok(entry_for_caller(
        p,
        &w,
        &playlist_names(s).await?,
        fetch(s, id).await?,
    ))
}

/// Visible entries. `space_id` limits to entries in that space.
pub async fn list(
    State(s): State<AppState>,
    p: Principal,
    ApiQuery(q): ApiQuery<super::ListQuery>,
) -> ApiResult<Json<ScheduleList>> {
    super::assignments::require_user(&p)?;
    let _heavy = crate::limits::heavy(&s, &p).await?;
    if let Some(space) = &q.space_id {
        access::require_space(&p, space, SpaceRole::Operator)?;
    }
    let space_filter = if q.space_id.is_some() {
        None
    } else {
        access::visible_space_ids(&p)
    };
    let all = if let Some(space_id) = &q.space_id {
        schedule::entries_for_spaces(&s, std::slice::from_ref(space_id)).await?
    } else if let Some(spaces) = &space_filter {
        schedule::entries_for_spaces(&s, spaces).await?
    } else {
        schedule::all_entries(&s).await?
    };
    let w = World::load(&s).await?;
    let names = playlist_names(&s).await?;
    let in_space = |e: &Entry, space: &str| {
        w.named_screens(e).iter().any(|sc| w.screen_in(sc, space))
            || e.group_ids
                .iter()
                .any(|g| w.groups.get(g).is_some_and(|g| g.spaces.contains(space)))
    };
    let entries = all
        .into_iter()
        .filter(|e| access::can_see_entry(&p, &w, &e.screen_ids, &e.group_ids))
        .filter(|e| q.space_id.as_ref().is_none_or(|space| in_space(e, space)))
        .map(|e| entry_for_caller(&p, &w, &names, e))
        .collect();
    Ok(Json(ScheduleList {
        timezone: s.org_tz().name().to_string(),
        entries,
    }))
}

async fn fetch(s: &AppState, id: &str) -> ApiResult<Entry> {
    let row: Option<EntryRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ENTRY_COLUMNS} FROM schedule_entries WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(&s.db)
    .await?;
    Ok(row
        .ok_or_else(|| ApiError::missing(crate::error::missing::ENTRY))?
        .into_entry())
}

fn dedup(ids: &mut Vec<String>) {
    let mut seen = HashSet::new();
    ids.retain(|id| seen.insert(id.clone()));
}

/// Checks scheduling rights and playlist availability. `kept` permits existing invisible playlist.
fn check_targets(
    p: &Principal,
    w: &World,
    input: &mut EntryInput,
    kept: Option<&str>,
) -> ApiResult<()> {
    dedup(&mut input.screen_ids);
    dedup(&mut input.group_ids);
    dedup(&mut input.skip_screen_ids);
    input
        .skip_screen_ids
        .retain(|id| w.screen_spaces.contains_key(id));
    if input.screen_ids.is_empty() && input.group_ids.is_empty() {
        return Err(invalid("Pick at least one screen or group.").because("targets_required"));
    }
    for screen in &input.screen_ids {
        access::require_screen(p, w, screen, SpaceRole::Editor)?;
    }
    for group in &input.group_ids {
        access::require_group(p, w, group, SpaceRole::Editor)?;
    }
    if let Some(playlist) = &input.playlist_id {
        let known = w.playlist_space.contains_key(playlist);
        if !known || (kept != Some(playlist) && !access::can_see_playlist(p, w, playlist)) {
            return Err(ApiError::unprocessable(
                "invalid_playlist",
                "That playlist doesn't exist or was deleted. Pick another.",
            )
            .because("playlist_unknown"));
        }
        if let Some(screen) = input
            .screen_ids
            .iter()
            .find(|sc| !access::playlist_available(w, playlist, sc))
        {
            return Err(access::playlist_unavailable(
                w,
                playlist,
                screen,
                "not_on_screen",
            ));
        }
        if let Some(group) = input
            .group_ids
            .iter()
            .find(|g| !access::playlist_on_group(w, playlist, g))
        {
            return Err(access::playlist_not_on_group(w, playlist, group));
        }
    }
    Ok(())
}

const MAX_TITLE: usize = 200;

/// Normalizes input in place. Trims the title. Drops fields not used by `kind`.
fn validate(input: &mut EntryInput) -> ApiResult<()> {
    input.title = input
        .title
        .take()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    if input
        .title
        .as_ref()
        .is_some_and(|t| t.chars().count() > MAX_TITLE)
    {
        return Err(
            invalid("That title is too long. Use 200 characters or fewer.")
                .because("title_too_long")
                .with("max", MAX_TITLE),
        );
    }
    match input.kind {
        EntryKind::Weekly => {
            input.days.sort();
            input.days.dedup();
            if input.days.is_empty() || input.days.iter().any(|d| !(1..=7).contains(d)) {
                return Err(
                    invalid("Pick weekdays from 1 (Monday) to 7 (Sunday).").because("days_invalid")
                );
            }
            let (Some(a), Some(b)) = (
                input.start_time.as_deref().and_then(schedule::parse_time),
                input.end_time.as_deref().and_then(schedule::parse_time),
            ) else {
                return Err(
                    invalid("Times must look like HH:MM. Check the start and end times.")
                        .because("time_invalid"),
                );
            };
            input.start_time = Some(schedule::format_time(a));
            input.end_time = Some(schedule::format_time(b));
            let on = |v: &Option<String>| -> ApiResult<Option<chrono::NaiveDate>> {
                match v {
                    None => Ok(None),
                    Some(d) => schedule::parse_date(d).map(Some).ok_or_else(|| {
                        invalid(
                            "Dates must look like YYYY-MM-DD, between 2000 and 2200. Check them.",
                        )
                        .because("date_invalid")
                    }),
                }
            };
            for d in &input.skip_dates {
                on(&Some(d.clone()))?;
            }
            input.skip_dates.sort();
            input.skip_dates.dedup();
            check_skip_count(&input.skip_dates)?;
            if let (Some(a), Some(b)) = (on(&input.starts_on)?, on(&input.ends_on)?) {
                if b < a {
                    return Err(invalid(
                        "The end date is before the start date. Pick a later end date.",
                    )
                    .because("range_reversed"));
                }
            }
            input.starts_at = None;
            input.ends_at = None;
        }
        EntryKind::Once => {
            let (Some(a), Some(b)) = (
                input.starts_at.as_deref().and_then(schedule::parse_local),
                input.ends_at.as_deref().and_then(schedule::parse_local),
            ) else {
                return Err(invalid(
                    "Start and end must look like YYYY-MM-DDTHH:MM, between 2000 and 2200. Check them.",
                )
                .because("datetime_invalid"));
            };
            if b <= a {
                return Err(invalid("The end is before the start. Pick a later end.")
                    .because("end_before_start"));
            }
            input.starts_at = Some(schedule::format_local(a));
            input.ends_at = Some(schedule::format_local(b));
            input.days.clear();
            input.start_time = None;
            input.end_time = None;
            input.starts_on = None;
            input.ends_on = None;
            input.skip_dates.clear();
        }
    }
    Ok(())
}

/// The most skip dates one weekly entry may keep.
pub const MAX_SKIP_DATES: usize = 500;

fn check_skip_count(dates: &[String]) -> ApiResult<()> {
    if dates.len() > MAX_SKIP_DATES {
        return Err(
            invalid("A weekly entry can skip 500 dates at most. Remove some.")
                .because("too_many_skip_dates")
                .with("max", MAX_SKIP_DATES),
        );
    }
    Ok(())
}

fn kind_name(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::Weekly => "weekly",
        EntryKind::Once => "once",
    }
}

/// The entry as it would be saved, for clash checks and previews.
fn candidate(input: &EntryInput, id: &str, created_at: &str, created_by: Option<String>) -> Entry {
    Entry {
        id: id.to_string(),
        playlist_id: input.playlist_id.clone(),
        playlist_name: None,
        title: input.title.clone(),
        screen_ids: input.screen_ids.clone(),
        group_ids: input.group_ids.clone(),
        skip_screen_ids: input.skip_screen_ids.clone(),
        kind: input.kind,
        enabled: input.enabled,
        days: input.days.clone(),
        start_time: input.start_time.clone(),
        end_time: input.end_time.clone(),
        starts_on: input.starts_on.clone(),
        ends_on: input.ends_on.clone(),
        skip_dates: input.skip_dates.clone(),
        starts_at: input.starts_at.clone(),
        ends_at: input.ends_at.clone(),
        created_by,
        needs_resolution: false,
        created_at: created_at.to_string(),
        updated_at: created_at.to_string(),
        access: None,
    }
}

/// Returns conflicts that saving `cand` would encounter, named only as far as `p` can see.
async fn conflicts_with(
    s: &AppState,
    p: &Principal,
    w: &World,
    cand: &Entry,
) -> ApiResult<Vec<Conflict>> {
    if !cand.enabled {
        return Ok(vec![]);
    }
    let entries = schedule::all_entries(s).await?;
    let screens = schedule::all_screens(s).await?;
    let names = playlist_names(s).await?;
    let org = s.org_tz();
    let (world, cand) = (World::load(s).await?, cand.clone());
    // CPU-bound, so off the async workers.
    let (mut out, entries) = tokio::task::spawn_blocking(move || {
        let out =
            schedule::entry_conflicts(&world, &screens, &entries, &cand, &names, &org, Utc::now());
        (out, entries)
    })
    .await
    .map_err(ApiError::internal)?;
    schedule::redact_conflicts(p, w, &entries, &mut out);
    Ok(out)
}

/// An older entry changed when a newer one takes some screens.
struct Replaced {
    entry: Entry,
    gone: bool,
}

/// Applies `resolution`: refusal, skipping screens, or taking screens from older entries.
/// Only conflicting screens change. Older entries' other screens stay.
async fn resolve_conflicts(
    s: &AppState,
    p: &Principal,
    w: &World,
    cand: &mut Entry,
    resolution: Option<Resolution>,
) -> ApiResult<Vec<Replaced>> {
    let conflicts = conflicts_with(s, p, w, cand).await?;
    if conflicts.is_empty() {
        return Ok(vec![]);
    }
    match resolution {
        None => Err(schedule::conflict_error(&conflicts)),
        Some(Resolution::Skip) => {
            cand.skip_screen_ids
                .extend(conflicts.into_iter().flat_map(|c| c.screen_ids));
            cand.skip_screen_ids.sort();
            cand.skip_screen_ids.dedup();
            if cand.group_ids.is_empty()
                && cand
                    .screen_ids
                    .iter()
                    .all(|sc| cand.skip_screen_ids.contains(sc))
            {
                return Err(invalid("Every screen is already taken then, so nothing would be left. Pick other screens or times.")
                    .because("nothing_left"));
            }
            Ok(vec![])
        }
        Some(Resolution::Replace) => {
            let all = schedule::all_entries(s).await?;
            let mut out = vec![];
            for c in conflicts {
                let Some(mut entry) = all
                    .iter()
                    .find(|e| Some(&e.id) == c.entry_id.as_ref())
                    .cloned()
                else {
                    continue;
                };
                // Taking screens from another entry requires edit rights on the replaced entry;
                // otherwise answer 409.
                if !access::can_edit_entry(p, w, &entry.screen_ids, &entry.group_ids) {
                    return Err(schedule::conflict_error(&[c]));
                }
                for screen in &c.screen_ids {
                    entry.screen_ids.retain(|id| id != screen);
                    if entry.group_ids.iter().any(|g| w.in_group(screen, g))
                        && !entry.skip_screen_ids.contains(screen)
                    {
                        entry.skip_screen_ids.push(screen.clone());
                    }
                }
                // Delete when no screens or groups can reach anywhere `cand` doesn't cover.
                let gone = entry.screen_ids.is_empty()
                    && entry.group_ids.iter().all(|g| cand.group_ids.contains(g))
                    && w.named_screens(&entry)
                        .iter()
                        .all(|sc| w.applies(&entry, sc).is_none());
                out.push(Replaced { entry, gone });
            }
            Ok(out)
        }
    }
}

async fn apply_replaced(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    replaced: &[Replaced],
) -> ApiResult<()> {
    for r in replaced {
        if r.gone {
            sqlx::query("DELETE FROM schedule_entries WHERE id = ?")
                .bind(&r.entry.id)
                .execute(&mut **tx)
                .await?;
        } else {
            sqlx::query(
                "UPDATE schedule_entries SET screen_ids = ?, skip_screen_ids = ?, updated_at = ? WHERE id = ?",
            )
            .bind(serde_json::to_string(&r.entry.screen_ids)?)
            .bind(serde_json::to_string(&r.entry.skip_screen_ids)?)
            .bind(now())
            .bind(&r.entry.id)
            .execute(&mut **tx)
            .await?;
        }
    }
    Ok(())
}

async fn resolve_gone(s: &AppState, replaced: &[Replaced]) -> ApiResult<()> {
    for r in replaced.iter().filter(|r| r.gone) {
        crate::notices::resolve_entry(s, &r.entry.id).await?;
    }
    Ok(())
}

async fn notify_schedule_changed(s: &AppState, p: &Principal) -> ApiResult<()> {
    schedule::refresh_clashes(s, Some(p)).await?;
    schedule::notify_screens(s).await;
    schedule::broadcast_changed(s);
    Ok(())
}

/// Checks per-space entry caps for every space touched by this entry.
async fn check_caps(
    s: &AppState,
    p: &Principal,
    w: &World,
    screens: &[String],
    groups: &[String],
) -> ApiResult<()> {
    crate::limits::quota(
        s,
        "SELECT COUNT(*) FROM schedule_entries",
        crate::limits::MAX_SCHEDULE_ENTRIES,
        "schedule entries",
    )
    .await?;
    let mut spaces: Vec<String> = screens.iter().flat_map(|sc| w.spaces_of(sc)).collect();
    spaces.extend(
        groups
            .iter()
            .filter(|g| g.as_str() != crate::reach::ALL_GROUP)
            .filter_map(|g| w.groups.get(g))
            .flat_map(|g| g.spaces.iter().cloned()),
    );
    spaces.sort();
    spaces.dedup();
    for space in spaces {
        crate::limits::quota_for_space(
            s,
            p,
            "SELECT COUNT(*) FROM schedule_entries e WHERE
                EXISTS (SELECT 1 FROM json_each(e.screen_ids) j JOIN screen_spaces ss ON ss.screen_id = j.value
                        WHERE ss.space_id = ?1)
                OR EXISTS (SELECT 1 FROM json_each(e.group_ids) j WHERE j.value = 'space:' || ?1
                        OR EXISTS (SELECT 1 FROM screen_group_spaces gs WHERE gs.group_id = j.value AND gs.space_id = ?1))",
            &space,
            s.cfg.max_schedule_entries_per_space,
            "schedule entries",
        )
        .await?;
    }
    Ok(())
}

/// Fresh access checks for an entry's targets inside its write transaction.
async fn require_fresh_targets(
    tx: &mut sqlx::SqliteConnection,
    s: &AppState,
    p: &Principal,
    w: &World,
    screen_ids: &[String],
    group_ids: &[String],
) -> ApiResult<()> {
    crate::auth::require_fresh_key_conn(tx, p).await?;
    if p.kind == crate::auth::Kind::User {
        crate::auth::require_fresh_user_conn(tx, p).await?;
    }
    if p.kind == crate::auth::Kind::Bootstrap {
        return Ok(());
    }
    if p.is_org_admin() {
        match crate::auth::require_fresh_org_admin_conn(tx, s, p).await {
            Ok(()) => return Ok(()),
            Err(e) if e.reason == Some("access_changed") => {}
            Err(e) => return Err(e),
        }
    }
    if screen_ids.is_empty() && group_ids.is_empty() {
        return Err(ApiError::access_changed());
    }
    for screen in screen_ids {
        let Some(spaces) = w.screen_spaces.get(screen) else {
            return Err(ApiError::access_changed());
        };
        let mut spaces: Vec<String> = spaces.iter().cloned().collect();
        spaces.sort();
        crate::auth::require_fresh_any_space_role_conn(tx, s, p, &spaces, SpaceRole::Editor)
            .await?;
    }
    for group in group_ids {
        let Some(g) = w.groups.get(group) else {
            return Err(ApiError::access_changed());
        };
        if group == crate::reach::ALL_GROUP {
            crate::auth::require_fresh_org_editor_conn(tx, s, p).await?;
            continue;
        }
        let mut spaces: Vec<String> = g.spaces.iter().cloned().collect();
        spaces.sort();
        crate::auth::require_fresh_any_space_role_conn(tx, s, p, &spaces, SpaceRole::Editor)
            .await?;
    }
    Ok(())
}

async fn editable(s: &AppState, p: &Principal, w: &World, id: &str) -> ApiResult<Entry> {
    super::assignments::require_user(p)?;
    let entry = fetch(s, id).await?;
    access::require_edit_entry(p, w, &entry.screen_ids, &entry.group_ids)?;
    Ok(entry)
}

pub async fn create(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(mut input): ApiJson<EntryInput>,
) -> ApiResult<(StatusCode, Json<Entry>)> {
    super::assignments::require_user(&p)?;
    // Hold `schedule_gate` from conflict checks through writes. Prevents double-booking.
    let gate = s.schedule_gate.lock().await;
    let w = World::load(&s).await?;
    check_targets(&p, &w, &mut input, None)?;
    check_caps(&s, &p, &w, &input.screen_ids, &input.group_ids).await?;
    validate(&mut input)?;
    let id = new_id();
    let stamp = now();
    let mut cand = candidate(&input, &id, &stamp, Some(p.subject.clone()));
    let replaced = resolve_conflicts(&s, &p, &w, &mut cand, input.resolution).await?;
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    require_fresh_targets(&mut tx, &s, &p, &w, &cand.screen_ids, &cand.group_ids).await?;
    apply_replaced(&mut tx, &replaced).await?;
    sqlx::query(
        "INSERT INTO schedule_entries (id, playlist_id, title, screen_ids, group_ids, skip_screen_ids, kind, enabled, days, \
         start_time, end_time, starts_on, ends_on, skip_dates, starts_at, ends_at, created_by, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&input.playlist_id)
    .bind(&input.title)
    .bind(serde_json::to_string(&cand.screen_ids)?)
    .bind(serde_json::to_string(&cand.group_ids)?)
    .bind(serde_json::to_string(&cand.skip_screen_ids)?)
    .bind(kind_name(input.kind))
    .bind(input.enabled)
    .bind(serde_json::to_string(&input.days)?)
    .bind(&input.start_time)
    .bind(&input.end_time)
    .bind(&input.starts_on)
    .bind(&input.ends_on)
    .bind(serde_json::to_string(&input.skip_dates)?)
    .bind(&input.starts_at)
    .bind(&input.ends_at)
    .bind(&p.subject)
    .bind(&stamp)
    .bind(&stamp)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    drop(gate);
    resolve_gone(&s, &replaced).await?;
    notify_schedule_changed(&s, &p).await?;
    Ok((
        StatusCode::CREATED,
        Json(fetch_entry_for_caller(&s, &p, &id).await?),
    ))
}

pub async fn update(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(mut input): ApiJson<EntryInput>,
) -> ApiResult<Json<Entry>> {
    let gate = s.schedule_gate.lock().await;
    let w = World::load(&s).await?;
    let current = editable(&s, &p, &w, &id).await?;
    check_targets(&p, &w, &mut input, current.playlist_id.as_deref())?;
    validate(&mut input)?;
    let mut cand = candidate(&input, &id, &current.created_at, current.created_by.clone());
    let replaced = resolve_conflicts(&s, &p, &w, &mut cand, input.resolution).await?;
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    require_fresh_targets(&mut tx, &s, &p, &w, &current.screen_ids, &current.group_ids).await?;
    require_fresh_targets(&mut tx, &s, &p, &w, &cand.screen_ids, &cand.group_ids).await?;
    apply_replaced(&mut tx, &replaced).await?;
    sqlx::query(
        "UPDATE schedule_entries SET playlist_id = ?, title = ?, screen_ids = ?, group_ids = ?, skip_screen_ids = ?, \
         kind = ?, enabled = ?, days = ?, start_time = ?, end_time = ?, starts_on = ?, ends_on = ?, skip_dates = ?, \
         starts_at = ?, ends_at = ?, updated_at = ? WHERE id = ?",
    )
    .bind(&input.playlist_id)
    .bind(&input.title)
    .bind(serde_json::to_string(&cand.screen_ids)?)
    .bind(serde_json::to_string(&cand.group_ids)?)
    .bind(serde_json::to_string(&cand.skip_screen_ids)?)
    .bind(kind_name(input.kind))
    .bind(input.enabled)
    .bind(serde_json::to_string(&input.days)?)
    .bind(&input.start_time)
    .bind(&input.end_time)
    .bind(&input.starts_on)
    .bind(&input.ends_on)
    .bind(serde_json::to_string(&input.skip_dates)?)
    .bind(&input.starts_at)
    .bind(&input.ends_at)
    .bind(now())
    .bind(&id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    drop(gate);
    resolve_gone(&s, &replaced).await?;
    notify_schedule_changed(&s, &p).await?;
    Ok(Json(fetch_entry_for_caller(&s, &p, &id).await?))
}

#[derive(Deserialize)]
pub struct EntryPatch {
    enabled: Option<bool>,
    /// Dates (YYYY-MM-DD) to add to a weekly entry's `skip_dates`.
    #[serde(default)]
    skip_add: Vec<String>,
    /// Dates (YYYY-MM-DD) to remove from `skip_dates`.
    #[serde(default)]
    skip_remove: Vec<String>,
    resolution: Option<Resolution>,
}

/// Enable or disable an entry. Skip or unskip individual dates.
pub async fn patch(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<EntryPatch>,
) -> ApiResult<Json<Entry>> {
    let gate = s.schedule_gate.lock().await;
    let w = World::load(&s).await?;
    let mut entry = editable(&s, &p, &w, &id).await?;
    // Only enabling or unskipping can make this entry need a new slot.
    let widens = (!entry.enabled && input.enabled == Some(true)) || !input.skip_remove.is_empty();
    if let Some(e) = input.enabled {
        entry.enabled = e;
    }
    if !input.skip_add.is_empty() || !input.skip_remove.is_empty() {
        if entry.kind != EntryKind::Weekly {
            return Err(invalid(
                "Only weekly entries can skip dates. Make it weekly or remove the dates.",
            )
            .because("skip_not_weekly"));
        }
        for d in input.skip_add.iter().chain(&input.skip_remove) {
            if schedule::parse_date(d).is_none() {
                return Err(invalid(
                    "Dates must look like YYYY-MM-DD, between 2000 and 2200. Check them.",
                )
                .because("date_invalid"));
            }
        }
        entry.skip_dates.retain(|d| !input.skip_remove.contains(d));
        entry.skip_dates.extend(input.skip_add.iter().cloned());
        entry.skip_dates.sort();
        entry.skip_dates.dedup();
        check_skip_count(&entry.skip_dates)?;
    }
    let replaced = if widens {
        resolve_conflicts(&s, &p, &w, &mut entry, input.resolution).await?
    } else {
        vec![]
    };
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    require_fresh_targets(&mut tx, &s, &p, &w, &entry.screen_ids, &entry.group_ids).await?;
    apply_replaced(&mut tx, &replaced).await?;
    sqlx::query(
        "UPDATE schedule_entries SET enabled = ?, skip_dates = ?, skip_screen_ids = ?, updated_at = ? WHERE id = ?",
    )
    .bind(entry.enabled)
    .bind(serde_json::to_string(&entry.skip_dates)?)
    .bind(serde_json::to_string(&entry.skip_screen_ids)?)
    .bind(now())
    .bind(&id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    drop(gate);
    resolve_gone(&s, &replaced).await?;
    notify_schedule_changed(&s, &p).await?;
    Ok(Json(fetch_entry_for_caller(&s, &p, &id).await?))
}

pub async fn delete(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let w = World::load(&s).await?;
    let entry = editable(&s, &p, &w, &id).await?;
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    require_fresh_targets(&mut tx, &s, &p, &w, &entry.screen_ids, &entry.group_ids).await?;
    sqlx::query("DELETE FROM schedule_entries WHERE id = ?")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    crate::notices::resolve_entry(&s, &id).await?;
    notify_schedule_changed(&s, &p).await?;
    Ok(StatusCode::NO_CONTENT)
}

// MARK: Preview

#[derive(Deserialize)]
pub struct PreviewInput {
    #[serde(flatten)]
    entry: EntryInput,
    entry_id: Option<String>,
}

#[derive(Serialize)]
struct Range {
    starts_at: DateTime<Utc>,
    ends_at: DateTime<Utc>,
}

#[derive(Serialize)]
struct EntryRanges {
    entry_id: String,
    ranges: Vec<Range>,
}

#[derive(Serialize)]
struct ScreenPreview {
    screen_id: String,
    wins: Vec<Range>,
    covered_by: Vec<EntryRanges>,
    covers: Vec<EntryRanges>,
    clashes: Vec<Clash>,
}

#[derive(Serialize)]
pub struct Preview {
    screens: Vec<ScreenPreview>,
    /// What saving would be refused for without a resolution.
    conflicts: Vec<Conflict>,
}

fn grouped(map: BTreeMap<String, Vec<Range>>) -> Vec<EntryRanges> {
    map.into_iter()
        .map(|(entry_id, ranges)| EntryRanges { entry_id, ranges })
        .collect()
}

pub async fn preview(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<PreviewInput>,
) -> ApiResult<Json<Preview>> {
    let _heavy = crate::limits::heavy(&s, &p).await?;
    let PreviewInput {
        entry: mut input,
        entry_id,
    } = input;
    super::assignments::require_user(&p)?;
    let w = World::load(&s).await?;
    let existing = match &entry_id {
        Some(id) => Some(editable(&s, &p, &w, id).await?),
        None => None,
    };
    check_targets(
        &p,
        &w,
        &mut input,
        existing.as_ref().and_then(|e| e.playlist_id.as_deref()),
    )?;
    validate(&mut input)?;
    let id = entry_id.clone().unwrap_or_else(|| "preview".to_string());
    let created = existing
        .as_ref()
        .map(|e| e.created_at.clone())
        .unwrap_or_else(now);
    let cand = candidate(&input, &id, &created, existing.and_then(|e| e.created_by));
    let conflicts = conflicts_with(&s, &p, &w, &cand).await?;
    let others: Vec<Entry> = schedule::all_entries(&s)
        .await?
        .into_iter()
        .filter(|e| e.id != id)
        .collect();
    let mut with = others.clone();
    with.push(cand.clone());
    let rows = schedule::all_screens(&s).await?;
    // Screens reached through groups aren't previewed unless the caller can see them.
    let visible: HashSet<String> = rows
        .iter()
        .filter(|r| access::can_see_screen(&p, &w, &r.id))
        .map(|r| r.id.clone())
        .collect();
    let org = s.org_tz();
    let start = Utc::now();
    // Run CPU-bound resolution on a blocking thread while holding the permit.
    let out = tokio::task::spawn_blocking(move || {
        let clashes = if cand.enabled {
            let budget = schedule::CLASH_BUDGET;
            schedule::find_clashes(&w, &rows, &with, &org, start, Some(&id), budget).0
        } else {
            vec![]
        };
        let mut out = vec![];
        for row in &rows {
            if !visible.contains(&row.id) || w.applies(&cand, &row.id).is_none() {
                continue;
            }
            let tz = schedule::screen_tz(row, &org);
            let (from, to) = match cand.kind {
                EntryKind::Weekly => (start, start + schedule::MAX_RANGE),
                EntryKind::Once => {
                    let occ = schedule::occurrences(
                        &cand,
                        &tz,
                        chrono::DateTime::<Utc>::MIN_UTC,
                        chrono::DateTime::<Utc>::MAX_UTC,
                    );
                    match occ.first() {
                        Some((a, b)) => (*a, (*b).min(*a + schedule::MAX_RANGE)),
                        None => continue,
                    }
                }
            };
            let after = schedule::screen_segments(&w, row, &with, &org, false, from, to);
            let before = schedule::screen_segments(&w, row, &others, &org, false, from, to);
            let occ = schedule::occurrences(&cand, &tz, from, to);
            let mut wins = vec![];
            let mut covered: BTreeMap<String, Vec<Range>> = BTreeMap::new();
            let mut covers: BTreeMap<String, Vec<Range>> = BTreeMap::new();
            for (a, b) in &occ {
                for seg in after.iter().filter(|g| g.starts_at < *b && g.ends_at > *a) {
                    let r = Range {
                        starts_at: seg.starts_at.max(*a),
                        ends_at: seg.ends_at.min(*b),
                    };
                    match &seg.entry_id {
                        Some(e) if *e == id => {
                            for old in before.iter().filter(|o| {
                                o.entry_id.is_some()
                                    && o.starts_at < r.ends_at
                                    && o.ends_at > r.starts_at
                            }) {
                                let key = old.entry_id.clone().unwrap_or_default();
                                covers.entry(key).or_default().push(Range {
                                    starts_at: old.starts_at.max(r.starts_at),
                                    ends_at: old.ends_at.min(r.ends_at),
                                });
                            }
                            wins.push(r);
                        }
                        Some(e) => {
                            covered.entry(e.clone()).or_default().push(r);
                        }
                        None => {}
                    }
                }
            }
            out.push(ScreenPreview {
                screen_id: row.id.clone(),
                wins,
                covered_by: grouped(covered),
                covers: grouped(covers),
                clashes: clashes
                    .iter()
                    .filter(|c| c.screen_id == row.id)
                    .cloned()
                    .collect(),
            });
        }
        out
    })
    .await
    .map_err(ApiError::internal)?;
    Ok(Json(Preview {
        screens: out,
        conflicts,
    }))
}

// MARK: Timeline

#[derive(Deserialize)]
pub struct TimelineQuery {
    space_id: Option<String>,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
}

#[derive(Serialize)]
pub struct ScreenTimeline {
    screen_id: String,
    segments: Vec<Segment>,
}

#[derive(Serialize)]
pub struct Timeline {
    timezone: String,
    screens: Vec<ScreenTimeline>,
}

pub async fn timeline(
    State(s): State<AppState>,
    p: Principal,
    ApiQuery(q): ApiQuery<TimelineQuery>,
) -> ApiResult<Json<Timeline>> {
    let _heavy = crate::limits::heavy(&s, &p).await?;
    super::assignments::require_user(&p)?;
    if let Some(space) = &q.space_id {
        access::require_space(&p, space, SpaceRole::Operator)?;
    }
    if q.to <= q.from || q.to - q.from > schedule::MAX_RANGE {
        return Err(ApiError::bad_request(
            "Pick a date range that ends after it starts and spans 14 days or less.",
        )
        .because("timeline_range_invalid"));
    }
    let tz = s.org_tz();
    let w = World::load(&s).await?;
    let entries = schedule::all_entries(&s).await?;
    let rows = schedule::all_screens(&s).await?;
    let names = playlist_names(&s).await?;
    let timezone = tz.name().to_string();
    // Run CPU-bound segment resolution on a blocking thread with an owned snapshot.
    let screens = tokio::task::spawn_blocking(move || {
        rows.iter()
            .filter(|row| access::can_see_screen(&p, &w, &row.id))
            .filter(|row| {
                q.space_id
                    .as_ref()
                    .is_none_or(|space| w.screen_in(&row.id, space))
            })
            .map(|row| {
                let mut segments =
                    schedule::screen_segments(&w, row, &entries, &tz, true, q.from, q.to);
                for seg in &mut segments {
                    seg.playlist_name = seg
                        .playlist_id
                        .as_ref()
                        .filter(|id| access::can_see_playlist(&p, &w, id))
                        .and_then(|id| names.get(id).cloned());
                }
                ScreenTimeline {
                    screen_id: row.id.clone(),
                    segments,
                }
            })
            .collect()
    })
    .await
    .map_err(ApiError::internal)?;
    Ok(Json(Timeline { timezone, screens }))
}
