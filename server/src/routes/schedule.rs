use crate::error::ApiQuery;
use std::collections::{BTreeMap, HashMap, HashSet};

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{
    access,
    auth::{Principal, SpaceRole},
    error::{ApiError, ApiJson, ApiResult},
    reach::World,
    schedule::{self, invalid, Clash, Entry, EntryKind, EntryRow, Segment, ENTRY_COLUMNS},
    state::AppState,
    util::{new_id, now},
};

#[derive(Deserialize)]
pub struct EntryInput {
    playlist_id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    /// At least one screen.
    #[serde(default)]
    screen_ids: Vec<String>,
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

#[derive(Deserialize)]
pub struct ListQuery {
    space_id: Option<String>,
}

#[derive(Serialize)]
pub struct ScheduleList {
    timezone: String,
    entries: Vec<Entry>,
}

async fn playlist_names(s: &AppState) -> ApiResult<HashMap<String, String>> {
    let rows: Vec<(String, String)> = sqlx::query_as("SELECT id, name FROM playlists")
        .fetch_all(&s.db)
        .await?;
    Ok(rows.into_iter().collect())
}

/// Adds what responses carry beyond the stored entry.
fn present(p: &Principal, w: &World, names: &HashMap<String, String>, mut e: Entry) -> Entry {
    e.access = Some(if access::can_edit_entry(p, w, &e.screen_ids) {
        "edit"
    } else {
        "view"
    });
    e.playlist_name = e.playlist_id.as_ref().and_then(|id| names.get(id).cloned());
    e
}

async fn presented(s: &AppState, p: &Principal, id: &str) -> ApiResult<Entry> {
    let w = World::load(s).await?;
    Ok(present(
        p,
        &w,
        &playlist_names(s).await?,
        fetch(s, id).await?,
    ))
}

/// Entries naming any screen the caller can see (with `space_id`, any screen of that space).
pub async fn list(
    State(s): State<AppState>,
    p: Principal,
    ApiQuery(q): ApiQuery<ListQuery>,
) -> ApiResult<Json<ScheduleList>> {
    super::assignments::require_user(&p)?;
    if let Some(space) = &q.space_id {
        access::require_space(&p, space, SpaceRole::Operator)?;
    }
    let all = schedule::all_entries(&s).await?;
    let w = World::load(&s).await?;
    let names = playlist_names(&s).await?;
    let entries = all
        .into_iter()
        .filter(|e| access::can_see_entry(&p, &w, &e.screen_ids))
        .filter(|e| {
            q.space_id
                .as_ref()
                .is_none_or(|space| e.screen_ids.iter().any(|sc| w.screen_in(sc, space)))
        })
        .map(|e| present(&p, &w, &names, e))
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
    Ok(row.ok_or_else(ApiError::not_found)?.into_entry())
}

/// The screens named must all be the caller's to schedule, and the playlist available on every one. `kept` is the
/// playlist the entry already has, which stays without the caller having to see it.
fn check_targets(
    p: &Principal,
    w: &World,
    input: &mut EntryInput,
    kept: Option<&str>,
) -> ApiResult<()> {
    let mut seen = HashSet::new();
    input.screen_ids.retain(|id| seen.insert(id.clone()));
    if input.screen_ids.is_empty() {
        return Err(invalid("screen_ids must name at least one screen").because("screens_required"));
    }
    for screen in &input.screen_ids {
        access::require_screen(p, w, screen, SpaceRole::Editor)?;
    }
    if let Some(playlist) = &input.playlist_id {
        let known = w.playlist_space.contains_key(playlist);
        if !known || (kept != Some(playlist) && !access::can_see_playlist(p, w, playlist)) {
            return Err(
                ApiError::unprocessable("invalid_playlist", "playlist does not exist")
                    .because("playlist_unknown"),
            );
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
    }
    Ok(())
}

/// Normalizes the input in place: trims the title, drops fields that don't belong to `kind`.
fn validate(input: &mut EntryInput) -> ApiResult<()> {
    input.title = input
        .title
        .take()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty());
    match input.kind {
        EntryKind::Weekly => {
            input.days.sort();
            input.days.dedup();
            if input.days.is_empty() || input.days.iter().any(|d| !(1..=7).contains(d)) {
                return Err(
                    invalid("days must list weekdays 1 (Monday) to 7").because("days_invalid")
                );
            }
            let (Some(a), Some(b)) = (
                input.start_time.as_deref().and_then(schedule::parse_time),
                input.end_time.as_deref().and_then(schedule::parse_time),
            ) else {
                return Err(invalid("start_time and end_time must be HH:MM or HH:MM:SS")
                    .because("time_invalid"));
            };
            input.start_time = Some(schedule::format_time(a));
            input.end_time = Some(schedule::format_time(b));
            let on = |v: &Option<String>| -> ApiResult<Option<chrono::NaiveDate>> {
                match v {
                    None => Ok(None),
                    Some(d) => schedule::parse_date(d)
                        .map(Some)
                        .ok_or_else(|| invalid("dates must be YYYY-MM-DD").because("date_invalid")),
                }
            };
            for d in &input.skip_dates {
                on(&Some(d.clone()))?;
            }
            input.skip_dates.sort();
            input.skip_dates.dedup();
            if let (Some(a), Some(b)) = (on(&input.starts_on)?, on(&input.ends_on)?) {
                if b < a {
                    return Err(
                        invalid("ends_on must not be before starts_on").because("range_reversed")
                    );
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
                    "starts_at and ends_at must be YYYY-MM-DDTHH:MM or YYYY-MM-DDTHH:MM:SS",
                )
                .because("datetime_invalid"));
            };
            if b <= a {
                return Err(invalid("ends_at must be after starts_at").because("end_before_start"));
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

/// The one-off clashes `cand` would cause, with every other saved entry.
async fn clashes_with(s: &AppState, w: &World, cand: &Entry) -> ApiResult<Vec<Clash>> {
    if cand.kind != EntryKind::Once || !cand.enabled {
        return Ok(vec![]);
    }
    let mut entries: Vec<Entry> = schedule::all_entries(s)
        .await?
        .into_iter()
        .filter(|e| e.id != cand.id)
        .collect();
    entries.push(cand.clone());
    let screens = schedule::all_screens(s).await?;
    Ok(schedule::find_clashes(
        w,
        &screens,
        &entries,
        &s.org_tz(),
        Utc::now(),
        Some(&cand.id),
    ))
}

fn conflict(clashes: Vec<Clash>) -> ApiError {
    let mut e = ApiError::conflict(
        "schedule_conflict",
        "a one-off entry already plays on that screen at that time",
    );
    e.conflicts = Some(json!(clashes));
    e
}

async fn changed(s: &AppState, p: &Principal) -> ApiResult<()> {
    schedule::refresh_clashes(s, Some(p)).await?;
    schedule::notify_screens(s).await;
    schedule::broadcast_changed(s);
    Ok(())
}

/// The per-space cap on entries, for every space whose screens the new entry names.
async fn check_caps(s: &AppState, p: &Principal, w: &World, screens: &[String]) -> ApiResult<()> {
    crate::limits::quota(
        s,
        "SELECT COUNT(*) FROM schedule_entries",
        crate::limits::MAX_SCHEDULE_ENTRIES,
        "schedule entries",
    )
    .await?;
    let mut spaces: Vec<String> = screens.iter().flat_map(|sc| w.spaces_of(sc)).collect();
    spaces.sort();
    spaces.dedup();
    for space in spaces {
        crate::limits::quota_for_space(
            s,
            p,
            "SELECT COUNT(*) FROM schedule_entries e WHERE EXISTS (SELECT 1 FROM json_each(e.screen_ids) j \
             JOIN screen_spaces ss ON ss.screen_id = j.value WHERE ss.space_id = ?)",
            &space,
            s.cfg.max_schedule_entries_per_space,
            "schedule entries",
        )
        .await?;
    }
    Ok(())
}

/// An entry the caller may change.
async fn editable(s: &AppState, p: &Principal, w: &World, id: &str) -> ApiResult<Entry> {
    super::assignments::require_user(p)?;
    let entry = fetch(s, id).await?;
    access::require_edit_entry(p, w, &entry.screen_ids)?;
    Ok(entry)
}

pub async fn create(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(mut input): ApiJson<EntryInput>,
) -> ApiResult<(StatusCode, Json<Entry>)> {
    super::assignments::require_user(&p)?;
    let w = World::load(&s).await?;
    check_targets(&p, &w, &mut input, None)?;
    check_caps(&s, &p, &w, &input.screen_ids).await?;
    validate(&mut input)?;
    let id = new_id();
    let stamp = now();
    let clashes = clashes_with(&s, &w, &candidate(&input, &id, &stamp, None)).await?;
    if !clashes.is_empty() {
        return Err(conflict(clashes));
    }
    sqlx::query(
        "INSERT INTO schedule_entries (id, playlist_id, title, screen_ids, kind, enabled, days, start_time, end_time, \
         starts_on, ends_on, skip_dates, starts_at, ends_at, created_by, created_at, updated_at) \
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&input.playlist_id)
    .bind(&input.title)
    .bind(serde_json::to_string(&input.screen_ids)?)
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
    .execute(&s.db)
    .await?;
    changed(&s, &p).await?;
    Ok((StatusCode::CREATED, Json(presented(&s, &p, &id).await?)))
}

pub async fn update(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(mut input): ApiJson<EntryInput>,
) -> ApiResult<Json<Entry>> {
    let w = World::load(&s).await?;
    let current = editable(&s, &p, &w, &id).await?;
    check_targets(&p, &w, &mut input, current.playlist_id.as_deref())?;
    validate(&mut input)?;
    let clashes = clashes_with(
        &s,
        &w,
        &candidate(&input, &id, &current.created_at, current.created_by.clone()),
    )
    .await?;
    if !clashes.is_empty() {
        return Err(conflict(clashes));
    }
    sqlx::query(
        "UPDATE schedule_entries SET playlist_id = ?, title = ?, screen_ids = ?, kind = ?, enabled = ?, days = ?, \
         start_time = ?, end_time = ?, starts_on = ?, ends_on = ?, skip_dates = ?, starts_at = ?, ends_at = ?, updated_at = ? WHERE id = ?",
    )
    .bind(&input.playlist_id)
    .bind(&input.title)
    .bind(serde_json::to_string(&input.screen_ids)?)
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
    .execute(&s.db)
    .await?;
    changed(&s, &p).await?;
    Ok(Json(presented(&s, &p, &id).await?))
}

#[derive(Deserialize)]
pub struct EntryPatch {
    enabled: Option<bool>,
    /// Dates (YYYY-MM-DD) to add to a weekly entry's `skip_dates`.
    #[serde(default)]
    skip_add: Vec<String>,
    /// Dates to remove from `skip_dates`.
    #[serde(default)]
    skip_remove: Vec<String>,
}

/// Quick toggles for control surfaces: enable or disable an entry, skip or unskip single dates.
pub async fn patch(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<EntryPatch>,
) -> ApiResult<Json<Entry>> {
    let w = World::load(&s).await?;
    let mut entry = editable(&s, &p, &w, &id).await?;
    if let Some(e) = input.enabled {
        entry.enabled = e;
    }
    if !input.skip_add.is_empty() || !input.skip_remove.is_empty() {
        if entry.kind != EntryKind::Weekly {
            return Err(
                invalid("skip dates only apply to weekly entries").because("skip_not_weekly")
            );
        }
        for d in input.skip_add.iter().chain(&input.skip_remove) {
            if schedule::parse_date(d).is_none() {
                return Err(invalid("dates must be YYYY-MM-DD").because("date_invalid"));
            }
        }
        entry.skip_dates.retain(|d| !input.skip_remove.contains(d));
        entry.skip_dates.extend(input.skip_add.iter().cloned());
        entry.skip_dates.sort();
        entry.skip_dates.dedup();
    }
    let clashes = clashes_with(&s, &w, &entry).await?;
    if !clashes.is_empty() {
        return Err(conflict(clashes));
    }
    sqlx::query(
        "UPDATE schedule_entries SET enabled = ?, skip_dates = ?, updated_at = ? WHERE id = ?",
    )
    .bind(entry.enabled)
    .bind(serde_json::to_string(&entry.skip_dates)?)
    .bind(now())
    .bind(&id)
    .execute(&s.db)
    .await?;
    changed(&s, &p).await?;
    Ok(Json(presented(&s, &p, &id).await?))
}

pub async fn delete(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let w = World::load(&s).await?;
    editable(&s, &p, &w, &id).await?;
    sqlx::query("DELETE FROM schedule_entries WHERE id = ?")
        .bind(&id)
        .execute(&s.db)
        .await?;
    crate::notices::resolve_entry(&s, &id).await?;
    changed(&s, &p).await?;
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
    let others: Vec<Entry> = schedule::all_entries(&s)
        .await?
        .into_iter()
        .filter(|e| e.id != id)
        .collect();
    let mut with = others.clone();
    with.push(cand.clone());
    let rows = schedule::all_screens(&s).await?;
    let org = s.org_tz();
    let start = Utc::now();
    // Resolution is CPU-bound and the inputs are owned: keep it off the async workers while the permit is held.
    let out = tokio::task::spawn_blocking(move || {
        let clashes = if cand.kind == EntryKind::Once && cand.enabled {
            schedule::find_clashes(&w, &rows, &with, &org, start, Some(&id))
        } else {
            vec![]
        };
        let mut out = vec![];
        for row in &rows {
            if !w.applies(&cand, &row.id) {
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
    Ok(Json(Preview { screens: out }))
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
        return Err(
            ApiError::bad_request("to must be after from and at most 14 days later")
                .because("timeline_range_invalid"),
        );
    }
    let tz = s.org_tz();
    let w = World::load(&s).await?;
    let entries = schedule::all_entries(&s).await?;
    let rows = schedule::all_screens(&s).await?;
    let names = playlist_names(&s).await?;
    let timezone = tz.name().to_string();
    // Segment resolution is CPU-bound; move the owned snapshot onto a blocking thread.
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
