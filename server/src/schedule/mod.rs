use std::collections::{HashMap, HashSet};

use chrono::{
    DateTime, Datelike, Duration, LocalResult, NaiveDate, NaiveDateTime, NaiveTime, TimeZone,
    Timelike, Utc,
};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::FromRow;

use crate::{
    auth::Principal,
    error::{ApiError, ApiResult},
    models::{ScreenRow, SCREEN_COLUMNS},
    reach::{Reach, World},
    state::AppState,
};

mod conflicts;
pub use conflicts::*;

pub const TIME_FORMAT: &str = "%H:%M";
pub const TIME_FORMAT_SECONDS: &str = "%H:%M:%S";
pub const DATE_FORMAT: &str = "%Y-%m-%d";
pub const LOCAL_FORMAT: &str = "%Y-%m-%dT%H:%M";
pub const LOCAL_FORMAT_SECONDS: &str = "%Y-%m-%dT%H:%M:%S";
pub const DEVICE_HORIZON: Duration = Duration::hours(48);
pub const MAX_RANGE: Duration = Duration::days(14);
pub const CLEAR_OVERRIDE: &str = "override_set = 0, override_playlist_id = NULL, override_until = NULL, override_set_at = NULL, \
     override_set_by = NULL, override_set_by_name = NULL, override_space_id = NULL, override_group_id = NULL";

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    Weekly,
    Once,
}

/// A stretch of time two items share.
type Span = (DateTime<Utc>, DateTime<Utc>);

#[derive(Serialize, Clone, Debug)]
pub struct Entry {
    pub id: String,
    pub playlist_id: Option<String>,
    /// Response-only; schedule visibility doesn't imply playlist space.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playlist_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub screen_ids: Vec<String>,
    pub group_ids: Vec<String>,
    /// Screens the entry names (itself or through a group) but leaves alone.
    pub skip_screen_ids: Vec<String>,
    pub kind: EntryKind,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub days: Vec<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub starts_on: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ends_on: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub skip_dates: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub starts_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ends_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_by: Option<String>,
    pub needs_resolution: bool,
    pub created_at: String,
    pub updated_at: String,
    /// What the caller may do: `edit` or `view` (filled in for responses).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access: Option<&'static str>,
}

#[derive(FromRow)]
pub struct EntryRow {
    id: String,
    playlist_id: Option<String>,
    title: Option<String>,
    screen_ids: String,
    group_ids: String,
    skip_screen_ids: String,
    kind: String,
    enabled: bool,
    days: String,
    start_time: Option<String>,
    end_time: Option<String>,
    starts_on: Option<String>,
    ends_on: Option<String>,
    skip_dates: String,
    starts_at: Option<String>,
    ends_at: Option<String>,
    created_by: Option<String>,
    needs_resolution: bool,
    created_at: String,
    updated_at: String,
}

pub const ENTRY_COLUMNS: &str = "id, playlist_id, title, screen_ids, group_ids, skip_screen_ids, kind, enabled, days, start_time, end_time, \
     starts_on, ends_on, skip_dates, starts_at, ends_at, created_by, needs_resolution, created_at, updated_at";

impl EntryRow {
    pub fn into_entry(self) -> Entry {
        Entry {
            id: self.id,
            playlist_id: self.playlist_id,
            playlist_name: None,
            title: self.title,
            screen_ids: serde_json::from_str(&self.screen_ids).unwrap_or_default(),
            group_ids: serde_json::from_str(&self.group_ids).unwrap_or_default(),
            skip_screen_ids: serde_json::from_str(&self.skip_screen_ids).unwrap_or_default(),
            kind: if self.kind == "once" {
                EntryKind::Once
            } else {
                EntryKind::Weekly
            },
            enabled: self.enabled,
            days: serde_json::from_str(&self.days).unwrap_or_default(),
            start_time: self.start_time,
            end_time: self.end_time,
            starts_on: self.starts_on,
            ends_on: self.ends_on,
            skip_dates: serde_json::from_str(&self.skip_dates).unwrap_or_default(),
            starts_at: self.starts_at,
            ends_at: self.ends_at,
            created_by: self.created_by,
            needs_resolution: self.needs_resolution,
            created_at: self.created_at,
            updated_at: self.updated_at,
            access: None,
        }
    }
}

/// Ordered so that a higher variant beats a lower one.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Default,
    Weekly,
    Once,
    Override,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Display {
    Playlist,
    Home,
    Blank,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Segment {
    pub starts_at: DateTime<Utc>,
    pub ends_at: DateTime<Utc>,
    pub playlist_id: Option<String>,
    pub source: Source,
    pub display: Display,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_id: Option<String>,
    /// The playlist's space.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub space_id: Option<String>,
    /// Filled in for responses.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playlist_name: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Override {
    pub playlist_id: Option<String>,
    pub until: Option<DateTime<Utc>>,
    pub space_id: Option<String>,
    pub group_id: Option<String>,
}

pub fn parse_time(s: &str) -> Option<NaiveTime> {
    NaiveTime::parse_from_str(s, TIME_FORMAT_SECONDS)
        .ok()
        .or_else(|| NaiveTime::parse_from_str(s, TIME_FORMAT).ok())
}

/// `HH:MM`, or `HH:MM:SS` when the seconds aren't zero.
pub fn format_time(t: NaiveTime) -> String {
    t.format(if t.second() == 0 {
        TIME_FORMAT
    } else {
        TIME_FORMAT_SECONDS
    })
    .to_string()
}

pub fn format_local(dt: NaiveDateTime) -> String {
    dt.format(if dt.second() == 0 {
        LOCAL_FORMAT
    } else {
        LOCAL_FORMAT_SECONDS
    })
    .to_string()
}

/// Years a schedule date may fall in. Far-off years would overflow date arithmetic.
pub const YEARS: std::ops::RangeInclusive<i32> = 2000..=2200;

/// A `YYYY-MM-DD` date in `YEARS`. A stored date outside them reads as no date.
pub fn parse_date(s: &str) -> Option<NaiveDate> {
    NaiveDate::parse_from_str(s, DATE_FORMAT)
        .ok()
        .filter(|d| YEARS.contains(&d.year()))
}

/// A local date and time in `YEARS`.
pub fn parse_local(s: &str) -> Option<NaiveDateTime> {
    NaiveDateTime::parse_from_str(s, LOCAL_FORMAT_SECONDS)
        .ok()
        .or_else(|| NaiveDateTime::parse_from_str(s, LOCAL_FORMAT).ok())
        .filter(|d| YEARS.contains(&d.year()))
}

/// Local time to UTC; DST gap moves forward; repeated time picks first.
pub fn local_to_utc(tz: &Tz, dt: NaiveDateTime) -> DateTime<Utc> {
    let local = match tz.from_local_datetime(&dt) {
        LocalResult::Single(t) | LocalResult::Ambiguous(t, _) => Some(t),
        LocalResult::None => tz
            .from_local_datetime(&(dt + Duration::hours(1)))
            .earliest(),
    };
    local
        .map(|t| t.with_timezone(&Utc))
        .unwrap_or_else(|| Utc.from_utc_datetime(&dt))
}

/// Occurrences of an entry that overlap `[from, to)`.
pub fn occurrences(
    e: &Entry,
    tz: &Tz,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    let mut skips: Vec<NaiveDate> = e.skip_dates.iter().filter_map(|d| parse_date(d)).collect();
    skips.sort();
    occurrences_skipping(e, &skips, tz, from, to)
}

/// `occurrences` with the entry's skipped dates already parsed and sorted.
fn occurrences_skipping(
    e: &Entry,
    skips: &[NaiveDate],
    tz: &Tz,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    if !e.enabled {
        return vec![];
    }
    let overlaps = |s: DateTime<Utc>, t: DateTime<Utc>| s < to && t > from;
    match e.kind {
        EntryKind::Once => {
            let Some((s, t)) = once_span(e, tz) else {
                return vec![];
            };
            if overlaps(s, t) {
                vec![(s, t)]
            } else {
                vec![]
            }
        }
        EntryKind::Weekly => {
            let (Some(st), Some(et)) = (
                e.start_time.as_deref().and_then(parse_time),
                e.end_time.as_deref().and_then(parse_time),
            ) else {
                return vec![];
            };
            let starts_on = e.starts_on.as_deref().and_then(parse_date);
            let ends_on = e.ends_on.as_deref().and_then(parse_date);
            let mut day = from.with_timezone(tz).date_naive() - Duration::days(1);
            let last = to.with_timezone(tz).date_naive();
            let mut out = vec![];
            while day <= last {
                let in_range = starts_on.is_none_or(|d| day >= d)
                    && ends_on.is_none_or(|d| day <= d)
                    && skips.binary_search(&day).is_err();
                if in_range && e.days.contains(&(day.weekday().number_from_monday() as u8)) {
                    let end_day = if et <= st {
                        day + Duration::days(1)
                    } else {
                        day
                    };
                    let s = local_to_utc(tz, day.and_time(st));
                    let t = local_to_utc(tz, end_day.and_time(et));
                    if overlaps(s, t) {
                        out.push((s, t));
                    }
                }
                day += Duration::days(1);
            }
            out
        }
    }
}

struct Candidate<'a> {
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    /// Layer, then screen over group, then newest.
    rank: (Source, Reach, &'a str),
    playlist_id: Option<String>,
    entry_id: Option<String>,
    space_id: Option<String>,
}

/// Resolves the active playlist for each time segment.
pub fn resolve(
    entries: &[(&Entry, Reach)],
    fallback: Option<&str>,
    ovr: Option<&Override>,
    tz: &Tz,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Vec<Segment> {
    if to <= from {
        return vec![];
    }
    let mut cands: Vec<Candidate> = vec![];
    for (e, reach) in entries {
        let tier = match e.kind {
            EntryKind::Once => Source::Once,
            EntryKind::Weekly => Source::Weekly,
        };
        for (s, t) in occurrences(e, tz, from, to) {
            cands.push(Candidate {
                start: s.max(from),
                end: t.min(to),
                rank: (tier, *reach, &e.created_at),
                playlist_id: e.playlist_id.clone(),
                entry_id: Some(e.id.clone()),
                space_id: None,
            });
        }
    }
    if let Some(o) = ovr {
        let end = o.until.unwrap_or(to).min(to);
        if end > from {
            cands.push(Candidate {
                start: from,
                end,
                rank: (Source::Override, Reach::Screen, ""),
                playlist_id: o.playlist_id.clone(),
                entry_id: None,
                space_id: o.space_id.clone(),
            });
        }
    }
    let mut points = vec![from, to];
    for c in &cands {
        points.push(c.start);
        points.push(c.end);
    }
    points.sort();
    points.dedup();

    let mut out: Vec<Segment> = vec![];
    for w in points.windows(2) {
        let (a, b) = (w[0], w[1]);
        let best = cands
            .iter()
            .filter(|c| c.start <= a && c.end >= b)
            .max_by(|x, y| x.rank.cmp(&y.rank));
        let seg = match best {
            Some(c) => Segment {
                starts_at: a,
                ends_at: b,
                playlist_id: c.playlist_id.clone(),
                source: c.rank.0,
                display: if c.playlist_id.is_some() {
                    Display::Playlist
                } else {
                    Display::Blank
                },
                entry_id: c.entry_id.clone(),
                space_id: c.space_id.clone(),
                playlist_name: None,
            },
            None => Segment {
                starts_at: a,
                ends_at: b,
                playlist_id: fallback.map(String::from),
                source: Source::Default,
                display: if fallback.is_some() {
                    Display::Playlist
                } else {
                    Display::Home
                },
                entry_id: None,
                space_id: None,
                playlist_name: None,
            },
        };
        if let Some(last) = out.last_mut() {
            if last.playlist_id == seg.playlist_id
                && last.source == seg.source
                && last.entry_id == seg.entry_id
            {
                last.ends_at = b;
                continue;
            }
        }
        out.push(seg);
    }
    out
}

/// The end of the first segment, unless the first segment runs to the end of the range.
pub fn next_change(segments: &[Segment]) -> Option<DateTime<Utc>> {
    (segments.len() > 1).then(|| segments[0].ends_at)
}

// MARK: Loading

pub fn parse_tz(name: &str) -> Option<Tz> {
    name.parse().ok()
}

pub fn check_timezone(tz: &str) -> ApiResult<()> {
    if parse_tz(tz.trim()).is_none() {
        return Err(ApiError::unprocessable(
            "invalid_timezone",
            "That time zone is not recognized. Pick one from the list.",
        ));
    }
    Ok(())
}

pub async fn all_entries(s: &AppState) -> ApiResult<Vec<Entry>> {
    let rows: Vec<EntryRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ENTRY_COLUMNS} FROM schedule_entries ORDER BY created_at"
    )))
    .fetch_all(&s.db)
    .await?;
    Ok(rows.into_iter().map(EntryRow::into_entry).collect())
}

/// Schedule entries that may apply to this screen (named directly or via one of its groups).
pub async fn entries_for_screen(
    s: &AppState,
    screen_id: &str,
    group_ids: &[String],
) -> ApiResult<Vec<Entry>> {
    let groups = serde_json::to_string(group_ids)?;
    let rows: Vec<EntryRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ENTRY_COLUMNS} FROM schedule_entries
         WHERE EXISTS (SELECT 1 FROM json_each(screen_ids) WHERE value = ?1)
            OR EXISTS (SELECT 1 FROM json_each(group_ids) WHERE value IN (SELECT value FROM json_each(?2)))
         ORDER BY created_at"
    )))
    .bind(screen_id)
    .bind(groups)
    .fetch_all(&s.db)
    .await?;
    Ok(rows.into_iter().map(EntryRow::into_entry).collect())
}

/// Schedule entries that reference a screen or group in any of these spaces.
pub async fn entries_for_spaces(s: &AppState, spaces: &[String]) -> ApiResult<Vec<Entry>> {
    if spaces.is_empty() {
        return Ok(vec![]);
    }
    let spaces_json = serde_json::to_string(spaces)?;
    let space_groups: Vec<String> = spaces
        .iter()
        .map(|id| format!("{}{}", crate::reach::SPACE_GROUP, id))
        .collect();
    let space_groups_json = serde_json::to_string(&space_groups)?;
    let rows: Vec<EntryRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ENTRY_COLUMNS} FROM schedule_entries
         WHERE EXISTS (
             SELECT 1 FROM json_each(screen_ids) AS sid
             JOIN screen_spaces ss ON ss.screen_id = sid.value
             WHERE ss.space_id IN (SELECT value FROM json_each(?1))
         )
         OR EXISTS (
             SELECT 1 FROM json_each(group_ids) AS gid
             JOIN screen_group_spaces sgs ON sgs.group_id = gid.value
             WHERE sgs.space_id IN (SELECT value FROM json_each(?1))
         )
         OR EXISTS (
             SELECT 1 FROM json_each(group_ids) AS gid
             JOIN screen_group_screens gsc ON gsc.group_id = gid.value
             JOIN screen_spaces ss ON ss.screen_id = gsc.screen_id
             WHERE ss.space_id IN (SELECT value FROM json_each(?1))
         )
         OR EXISTS (
             SELECT 1 FROM json_each(group_ids) WHERE value IN (SELECT value FROM json_each(?2))
         )
         ORDER BY created_at"
    )))
    .bind(&spaces_json)
    .bind(&space_groups_json)
    .fetch_all(&s.db)
    .await?;
    Ok(rows.into_iter().map(EntryRow::into_entry).collect())
}

pub async fn all_screens(s: &AppState) -> ApiResult<Vec<ScreenRow>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {SCREEN_COLUMNS} FROM screens ORDER BY name, id"
    )))
    .fetch_all(&s.db)
    .await?)
}

pub fn screen_override(row: &ScreenRow) -> Option<Override> {
    if !row.override_set {
        return None;
    }
    Some(Override {
        playlist_id: row.override_playlist_id.clone(),
        until: row
            .override_until
            .as_deref()
            .and_then(crate::util::parse_stamp),
        space_id: row.override_space_id.clone(),
        group_id: row.override_group_id.clone(),
    })
}

pub fn screen_tz(row: &ScreenRow, org: &Tz) -> Tz {
    row.timezone.as_deref().and_then(parse_tz).unwrap_or(*org)
}

/// Builds the schedule segments for one screen.
/// This includes scheduled entries, the screen background, and the active override.
pub fn screen_segments(
    w: &World,
    row: &ScreenRow,
    entries: &[Entry],
    org: &Tz,
    with_override: bool,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Vec<Segment> {
    let applying: Vec<(&Entry, Reach)> = entries
        .iter()
        .filter_map(|e| w.applies(e, &row.id).map(|r| (e, r)))
        .collect();
    let fallback = w.background(&row.id, row.fallback_playlist_id.as_deref());
    let ovr = if with_override {
        screen_override(row)
    } else {
        None
    }
    .filter(|o| w.override_holds(&row.id, o.playlist_id.as_deref(), o.group_id.as_deref()));
    let mut segments = resolve(
        &applying,
        fallback.as_deref(),
        ovr.as_ref(),
        &screen_tz(row, org),
        from,
        to,
    );
    for seg in &mut segments {
        if let Some(space) = seg
            .playlist_id
            .as_deref()
            .and_then(|p| w.playlist_space.get(p))
        {
            seg.space_id = Some(space.clone());
        }
    }
    segments
}

/// Whether an entry still has an occurrence to come.
pub(crate) fn has_future(e: &Entry, tz: &Tz, now: DateTime<Utc>) -> bool {
    if !e.enabled {
        return false;
    }
    match e.kind {
        EntryKind::Once => once_span(e, tz).is_some_and(|(_, end)| end > now),
        EntryKind::Weekly => {
            let Some(ends_on) = e.ends_on.as_deref().and_then(parse_date) else {
                return true;
            };
            let today = now.with_timezone(tz).date_naive();
            // Far enough off that skipped dates can't cover every week left.
            let spare = 7 * (e.skip_dates.len() as i64 + 2);
            if (ends_on - today).num_days() > spare {
                return true;
            }
            let last = local_to_utc(tz, ends_on.and_time(NaiveTime::MIN)) + Duration::days(3);
            occurrences(e, tz, now, last.max(now))
                .iter()
                .any(|(_, end)| *end > now)
        }
    }
}

/// Group-sourced playlists not already available through the screen's spaces.
pub fn group_playlists(
    w: &World,
    row: &ScreenRow,
    entries: &[Entry],
    org: &Tz,
    now: DateTime<Utc>,
) -> HashSet<String> {
    let tz = screen_tz(row, org);
    let mut out: HashSet<String> = entries
        .iter()
        .filter(|e| w.applies(e, &row.id) == Some(Reach::Group) && has_future(e, &tz, now))
        .filter_map(|e| e.playlist_id.clone())
        .collect();
    if let Some(playlist) = w.background(&row.id, row.fallback_playlist_id.as_deref()) {
        out.insert(playlist);
    }
    if let Some(o) = screen_override(row) {
        if o.until.is_none_or(|u| u > now)
            && w.override_holds(&row.id, o.playlist_id.as_deref(), o.group_id.as_deref())
        {
            out.extend(o.playlist_id);
        }
    }
    out.retain(|p| !crate::access::playlist_available(w, p, &row.id));
    out
}

/// Every playlist a screen is to hold: those of its spaces, and those groups bring.
pub fn playable(
    w: &World,
    row: &ScreenRow,
    entries: &[Entry],
    org: &Tz,
    now: DateTime<Utc>,
) -> Vec<String> {
    let mut ids = w.available_on(&row.id);
    ids.extend(group_playlists(w, row, entries, org, now));
    ids.sort();
    ids
}

/// Group-brought playlists for screens node plays/controls/watches.
pub async fn group_brought(s: &AppState, node_id: &str) -> ApiResult<Vec<String>> {
    let rows: Vec<ScreenRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {SCREEN_COLUMNS} FROM screens WHERE node_id = ?1 OR id IN
            (SELECT screen_id FROM assignments WHERE node_id = ?1 AND job IN ('control', 'confidence'))"
    )))
    .bind(node_id)
    .fetch_all(&s.db)
    .await?;
    let w = World::load(s).await?;
    let entries = all_entries(s).await?;
    let (org, now) = (s.org_tz(), Utc::now());
    let found: HashSet<String> = rows
        .iter()
        .flat_map(|row| group_playlists(&w, row, &entries, &org, now))
        .collect();
    Ok(found.into_iter().collect())
}

/// The screens (with their nodes) that hold a playlist.
pub async fn screens_playing(
    s: &AppState,
    playlist: &str,
) -> ApiResult<Vec<(String, Option<String>)>> {
    let w = World::load(s).await?;
    let entries = all_entries(s).await?;
    let (org, now) = (s.org_tz(), Utc::now());
    Ok(all_screens(s)
        .await?
        .into_iter()
        .filter(|row| {
            crate::access::playlist_available(&w, playlist, &row.id)
                || group_playlists(&w, row, &entries, &org, now).contains(playlist)
        })
        .map(|row| (row.id, row.node_id))
        .collect())
}

/// Schedule without the override for the next 14 days.
pub async fn base_timeline(
    s: &AppState,
    row: &ScreenRow,
    now: DateTime<Utc>,
) -> ApiResult<Vec<Segment>> {
    let w = World::load(s).await?;
    let entries = all_entries(s).await?;
    Ok(screen_segments(
        &w,
        row,
        &entries,
        &s.org_tz(),
        false,
        now,
        now + MAX_RANGE,
    ))
}

/// Every device refetches (with If-None-Match, so unchanged manifests cost a 304).
pub async fn notify_screens(s: &AppState) {
    let ids: Vec<(String, Option<String>)> = sqlx::query_as("SELECT id, node_id FROM screens")
        .fetch_all(&s.db)
        .await
        .unwrap_or_default();
    for (id, node_id) in ids {
        s.notify_manifest(node_id.as_deref(), &id, 0);
    }
    s.schedule_wake.notify_one();
}

/// Re-resolves every schedule (after an org timezone change): devices refetch, user sockets reload.
pub async fn notify_all(s: &AppState) {
    notify_screens(s).await;
    broadcast_changed(s);
}

pub fn broadcast_changed(s: &AppState) {
    s.hub.broadcast_all(&json!({ "type": "schedule_changed" }));
}

pub fn invalid(message: &str) -> ApiError {
    ApiError::unprocessable("invalid_schedule", message)
}

// MARK: Boundary pushes

/// Pushes `manifest_changed` when a screen's active playlist changes and clears expired overrides.
pub async fn run(s: AppState) {
    let mut shutdown = s.shutdown.subscribe();
    let mut active: HashMap<String, Option<(Option<String>, Display)>> = HashMap::new();
    loop {
        let now = Utc::now();
        let mut next = now + Duration::seconds(60);
        if let Err(e) = tick(&s, now, &mut active, &mut next).await {
            tracing::warn!("schedule tick failed: {e:?}");
        }
        let wait =
            (next - Utc::now()).to_std().unwrap_or_default() + std::time::Duration::from_millis(50);
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = s.schedule_wake.notified() => {}
            _ = shutdown.changed() => return,
        }
    }
}

async fn tick(
    s: &AppState,
    now: DateTime<Utc>,
    active: &mut HashMap<String, Option<(Option<String>, Display)>>,
    next: &mut DateTime<Utc>,
) -> ApiResult<()> {
    let stamp = crate::util::stamp(now);
    let expired: Vec<String> =
        sqlx::query_scalar("SELECT id FROM screens WHERE override_set = 1 AND override_until IS NOT NULL AND override_until <= ?")
            .bind(&stamp)
            .fetch_all(&s.db)
            .await?;
    for id in &expired {
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "UPDATE screens SET {CLEAR_OVERRIDE} WHERE id = ?"
        )))
        .bind(id)
        .execute(&s.db)
        .await?;
        s.broadcast_screen(id, &json!({ "type": "screen_updated", "screen_id": id }))
            .await;
    }

    // A guest's choice never outlasts their link, however the link stopped working.
    if let Err(e) = crate::routes::guest_links::end_dead_guest_overrides(s).await {
        tracing::warn!("ending guest overrides: {}", e.message);
    }

    let w = World::load(s).await?;
    let rows = all_screens(s).await?;
    let entries = all_entries(s).await?;
    let org = s.org_tz();
    for row in &rows {
        let segs = screen_segments(&w, row, &entries, &org, true, now, now + DEVICE_HORIZON);
        let current = segs.first().map(|g| (g.playlist_id.clone(), g.display));
        if let Some(previous) = active.insert(row.id.clone(), current.clone()) {
            if previous != current {
                s.notify_manifest(row.node_id.as_deref(), &row.id, 0);
                s.broadcast_screen(
                    &row.id,
                    &json!({ "type": "screen_updated", "screen_id": row.id }),
                )
                .await;
            }
        }
        if let Some(change) = next_change(&segs) {
            *next = (*next).min(change);
        }
    }
    active.retain(|id, _| rows.iter().any(|r| &r.id == id));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, kind: EntryKind, playlist: &str) -> Entry {
        Entry {
            id: id.into(),
            playlist_id: Some(playlist.into()),
            playlist_name: None,
            title: None,
            screen_ids: vec![],
            group_ids: vec![],
            skip_screen_ids: vec![],
            kind,
            enabled: true,
            days: vec![],
            start_time: None,
            end_time: None,
            starts_on: None,
            ends_on: None,
            skip_dates: vec![],
            starts_at: None,
            ends_at: None,
            created_by: None,
            needs_resolution: false,
            created_at: format!("2026-01-01T00:00:00.000Z{id}"),
            updated_at: String::new(),
            access: None,
        }
    }

    fn weekly(id: &str, playlist: &str, days: &[u8], start: &str, end: &str) -> Entry {
        let mut e = entry(id, EntryKind::Weekly, playlist);
        e.days = days.to_vec();
        e.start_time = Some(start.into());
        e.end_time = Some(end.into());
        e
    }

    fn once(id: &str, playlist: &str, start: &str, end: &str) -> Entry {
        let mut e = entry(id, EntryKind::Once, playlist);
        e.starts_at = Some(start.into());
        e.ends_at = Some(end.into());
        e
    }

    fn at<'a>(es: &[&'a Entry]) -> Vec<(&'a Entry, Reach)> {
        es.iter().map(|e| (*e, Reach::Screen)).collect()
    }

    fn utc(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().to_utc()
    }

    fn summary(segs: &[Segment]) -> Vec<(String, String, Option<String>)> {
        segs.iter()
            .map(|g| {
                (
                    g.starts_at.format("%a %H:%M").to_string(),
                    g.ends_at.format("%a %H:%M").to_string(),
                    g.playlist_id.clone(),
                )
            })
            .collect()
    }

    /// Studio and the Remote compute these too; `weeklyTimesAcrossDaylightSaving` has the same table.
    #[test]
    fn weekly_times_across_dst() {
        let tz: Tz = "America/Chicago".parse().unwrap();
        for (start, end, day, after, from, to) in [
            (
                "09:00",
                "10:00",
                7,
                "2027-03-01",
                "2027-03-07T15:00:00Z",
                "2027-03-07T16:00:00Z",
            ),
            (
                "09:00",
                "10:00",
                7,
                "2027-03-08",
                "2027-03-14T14:00:00Z",
                "2027-03-14T15:00:00Z",
            ),
            (
                "02:30",
                "04:00",
                7,
                "2027-03-08",
                "2027-03-14T08:30:00Z",
                "2027-03-14T09:00:00Z",
            ),
            (
                "23:00",
                "02:30",
                6,
                "2027-03-08",
                "2027-03-14T05:00:00Z",
                "2027-03-14T08:30:00Z",
            ),
            (
                "01:30",
                "02:30",
                7,
                "2027-11-01",
                "2027-11-07T06:30:00Z",
                "2027-11-07T08:30:00Z",
            ),
        ] {
            let e = weekly("1", "p", &[day], start, end);
            let after = utc(&format!("{after}T00:00:00Z"));
            let first = occurrences(&e, &tz, after, after + Duration::days(7))
                .into_iter()
                .find(|(s, _)| *s >= after);
            assert_eq!(first, Some((utc(from), utc(to))), "{start}-{end}");
        }
    }

    #[test]
    fn weekly_with_default_and_event() {
        // 2026-11-20 is a Friday.
        let breakfast = weekly("1", "breakfast", &[1, 2, 3, 4, 5], "07:00", "10:30");
        let dinner = weekly("2", "dinner", &[1, 2, 3, 4, 5], "17:00", "22:00");
        let launch = once("3", "launch", "2026-11-20T18:00", "2026-11-20T23:00");
        let segs = resolve(
            &at(&[&breakfast, &dinner, &launch]),
            Some("house"),
            None,
            &Tz::UTC,
            utc("2026-11-20T06:00:00Z"),
            utc("2026-11-21T00:00:00Z"),
        );
        let s = |a: &str, b: &str, p: &str| (a.to_string(), b.to_string(), Some(p.to_string()));
        assert_eq!(
            summary(&segs),
            vec![
                s("Fri 06:00", "Fri 07:00", "house"),
                s("Fri 07:00", "Fri 10:30", "breakfast"),
                s("Fri 10:30", "Fri 17:00", "house"),
                s("Fri 17:00", "Fri 18:00", "dinner"),
                s("Fri 18:00", "Fri 23:00", "launch"),
                s("Fri 23:00", "Sat 00:00", "house"),
            ]
        );
        assert_eq!(segs[4].source, Source::Once);
        assert_eq!(next_change(&segs), Some(utc("2026-11-20T07:00:00Z")));
    }

    #[test]
    fn seconds_parse_resolve_and_format() {
        assert_eq!(parse_time("09:30"), NaiveTime::from_hms_opt(9, 30, 0));
        assert_eq!(parse_time("09:30:15"), NaiveTime::from_hms_opt(9, 30, 15));
        assert_eq!(format_time(parse_time("09:30:00").unwrap()), "09:30");
        assert_eq!(format_time(parse_time("09:30:15").unwrap()), "09:30:15");
        assert_eq!(
            format_local(parse_local("2026-11-20T18:00:00").unwrap()),
            "2026-11-20T18:00"
        );
        assert_eq!(
            format_local(parse_local("2026-11-20T18:00:05").unwrap()),
            "2026-11-20T18:00:05"
        );
        let cue = weekly("1", "cue", &[5], "09:30:15", "09:31:45");
        let segs = resolve(
            &at(&[&cue]),
            None,
            None,
            &Tz::UTC,
            utc("2026-11-20T09:00:00Z"),
            utc("2026-11-20T10:00:00Z"),
        );
        assert_eq!(segs[1].starts_at, utc("2026-11-20T09:30:15Z"));
        assert_eq!(segs[1].ends_at, utc("2026-11-20T09:31:45Z"));
        let launch = once("2", "launch", "2026-11-20T09:40:30", "2026-11-20T09:41");
        let segs = resolve(
            &at(&[&launch]),
            None,
            None,
            &Tz::UTC,
            utc("2026-11-20T09:00:00Z"),
            utc("2026-11-20T10:00:00Z"),
        );
        assert_eq!(segs[1].starts_at, utc("2026-11-20T09:40:30Z"));
    }

    #[test]
    fn overnight_and_weekday_filter() {
        let late = weekly("1", "late", &[6], "22:00", "02:00");
        let segs = resolve(
            &at(&[&late]),
            None,
            None,
            &Tz::UTC,
            utc("2026-11-21T20:00:00Z"),
            utc("2026-11-22T04:00:00Z"),
        );
        assert_eq!(segs.len(), 3);
        assert_eq!(segs[1].playlist_id.as_deref(), Some("late"));
        assert_eq!(segs[1].ends_at, utc("2026-11-22T02:00:00Z"));
        assert_eq!(segs[0].playlist_id, None);
    }

    #[test]
    fn the_newest_entry_wins_within_a_layer() {
        let all_day = weekly("2", "all_day", &[1, 2, 3, 4, 5, 6, 7], "00:00", "00:00");
        let older = weekly("1", "older", &[1, 2, 3, 4, 5, 6, 7], "09:00", "10:00");
        let newer = weekly("3", "newer", &[1, 2, 3, 4, 5, 6, 7], "09:30", "11:00");
        let segs = resolve(
            &at(&[&newer, &older, &all_day]),
            None,
            None,
            &Tz::UTC,
            utc("2026-11-18T08:00:00Z"),
            utc("2026-11-18T12:00:00Z"),
        );
        let names: Vec<_> = segs
            .iter()
            .map(|g| g.playlist_id.clone().unwrap())
            .collect();
        assert_eq!(names, vec!["all_day", "newer", "all_day"]);
    }

    #[test]
    fn override_wins_until_expiry() {
        let lunch = weekly("1", "lunch", &[3], "11:00", "14:00");
        let o = Override {
            playlist_id: Some("manual".into()),
            until: Some(utc("2026-11-18T12:00:00Z")),
            space_id: None,
            group_id: None,
        };
        let segs = resolve(
            &at(&[&lunch]),
            Some("house"),
            Some(&o),
            &Tz::UTC,
            utc("2026-11-18T10:00:00Z"),
            utc("2026-11-18T15:00:00Z"),
        );
        let names: Vec<_> = segs
            .iter()
            .map(|g| (g.source, g.playlist_id.clone().unwrap()))
            .collect();
        assert_eq!(
            names,
            vec![
                (Source::Override, "manual".into()),
                (Source::Weekly, "lunch".into()),
                (Source::Default, "house".into())
            ]
        );
    }

    #[test]
    fn date_bounds_and_timezone() {
        let tz: Tz = "America/New_York".parse().unwrap();
        let mut e = weekly("1", "holiday", &[1, 2, 3, 4, 5, 6, 7], "09:00", "17:00");
        e.starts_on = Some("2026-11-20".into());
        e.ends_on = Some("2026-11-21".into());
        let segs = resolve(
            &at(&[&e]),
            None,
            None,
            &tz,
            utc("2026-11-19T00:00:00Z"),
            utc("2026-11-23T00:00:00Z"),
        );
        let on: Vec<_> = segs
            .iter()
            .filter(|g| g.playlist_id.is_some())
            .map(|g| g.starts_at)
            .collect();
        assert_eq!(
            on,
            vec![utc("2026-11-20T14:00:00Z"), utc("2026-11-21T14:00:00Z")]
        );
    }

    #[test]
    fn skip_dates_drop_one_occurrence() {
        let mut e = weekly("1", "breakfast", &[1, 2, 3, 4, 5, 6, 7], "07:00", "11:00");
        e.skip_dates = vec!["2026-11-19".into()];
        let segs = resolve(
            &at(&[&e]),
            None,
            None,
            &Tz::UTC,
            utc("2026-11-18T00:00:00Z"),
            utc("2026-11-21T00:00:00Z"),
        );
        let on: Vec<_> = segs
            .iter()
            .filter(|g| g.playlist_id.is_some())
            .map(|g| g.starts_at)
            .collect();
        assert_eq!(
            on,
            vec![utc("2026-11-18T07:00:00Z"), utc("2026-11-20T07:00:00Z")]
        );
    }

    #[test]
    fn home_shows_without_a_fallback() {
        let later = weekly("1", "later", &[3], "10:00", "12:00");
        let segs = resolve(
            &at(&[&later]),
            None,
            None,
            &Tz::UTC,
            utc("2026-11-18T08:00:00Z"),
            utc("2026-11-18T13:00:00Z"),
        );
        let got: Vec<_> = segs
            .iter()
            .map(|g| (g.display, g.playlist_id.clone()))
            .collect();
        assert_eq!(
            got,
            vec![
                (Display::Home, None),
                (Display::Playlist, Some("later".into())),
                (Display::Home, None),
            ]
        );
    }

    #[test]
    fn entries_apply_only_to_named_screens_in_a_space_where_the_playlist_is_available() {
        let mut w = World::default();
        w.add_screen("front", ["lobby"]);
        w.add_screen("back", ["kitchen"]);
        w.add_screen("none", []);
        w.playlist_space.insert("p".into(), "lobby".into());
        let mut e = entry("1", EntryKind::Weekly, "p");
        e.screen_ids = vec!["front".into(), "back".into(), "none".into()];
        assert_eq!(w.applies(&e, "front"), Some(Reach::Screen));
        assert_eq!(w.applies(&e, "back"), None, "playlist not available");
        e.playlist_id = None;
        assert!(
            w.applies(&e, "back").is_some(),
            "a blank entry needs no playlist"
        );
        assert!(
            w.applies(&e, "none").is_none(),
            "a screen in no space plays nothing"
        );
        e.screen_ids = vec!["front".into()];
        assert!(w.applies(&e, "back").is_none(), "not named");
    }

    #[test]
    fn naming_the_screen_beats_naming_a_group_whatever_the_age() {
        let direct = weekly("1", "direct", &[3], "09:00", "11:00");
        let group = weekly("2", "group", &[3], "10:00", "12:00");
        let segs = resolve(
            &[(&direct, Reach::Screen), (&group, Reach::Group)],
            None,
            None,
            &Tz::UTC,
            utc("2026-11-18T09:00:00Z"),
            utc("2026-11-18T12:00:00Z"),
        );
        let names: Vec<_> = segs
            .iter()
            .map(|g| g.playlist_id.clone().unwrap())
            .collect();
        assert_eq!(names, vec!["direct", "group"]);
    }

    #[test]
    fn weekly_overlaps_are_found_however_far_off() {
        let now = utc("2026-11-18T00:00:00Z");
        let all = [1, 2, 3, 4, 5, 6, 7];
        let a = weekly("1", "a", &all, "09:00", "11:00");
        let mut b = weekly("2", "b", &all, "10:00", "12:00");
        assert!(overlap(&a, &b, &Tz::UTC, now).is_some());
        b.starts_on = Some("2031-03-01".into());
        assert_eq!(
            overlap(&a, &b, &Tz::UTC, now),
            Some((utc("2031-03-01T10:00:00Z"), utc("2031-03-01T11:00:00Z")))
        );
        let mut ended = a.clone();
        ended.ends_on = Some("2030-01-01".into());
        assert_eq!(overlap(&ended, &b, &Tz::UTC, now), None);
        // Every day of the first weeks skipped: the next one still meets.
        let mut skipping = a.clone();
        skipping.skip_dates = (1..=20).map(|d| format!("2031-03-{d:02}")).collect();
        assert_eq!(
            overlap(&skipping, &b, &Tz::UTC, now).unwrap().0,
            utc("2031-03-21T10:00:00Z")
        );
        // A far-off stored date is no date: no overflow, and the overlap is still found.
        assert_eq!(parse_date("+262142-12-31"), None);
        assert_eq!(parse_date("2201-01-01"), None);
        assert!(parse_date("2200-12-31").is_some());
        assert_eq!(parse_local("+262142-12-31T09:00"), None);
        let mut far = a.clone();
        far.skip_dates = vec!["+262142-12-31".into(), "2200-12-31".into()];
        assert!(overlap(&far, &b, &Tz::UTC, now).is_some());
        // Back to back is not a clash; running past midnight is.
        let next = weekly("3", "c", &all, "11:00", "12:00");
        assert_eq!(overlap(&a, &next, &Tz::UTC, now), None);
        let night = weekly("4", "d", &[6], "23:00", "02:00");
        let early = weekly("5", "e", &[7], "01:00", "03:00");
        assert!(overlap(&night, &early, &Tz::UTC, now).is_some());
        let mut last_night = night.clone();
        last_night.ends_on = Some("2026-11-21".into());
        let mut from_sunday = early.clone();
        from_sunday.starts_on = Some("2026-11-22".into());
        assert!(overlap(&last_night, &from_sunday, &Tz::UTC, now).is_some());
        // Layers don't clash with each other.
        let one = once("6", "f", "2026-11-18T09:00", "2026-11-18T10:00");
        assert_eq!(overlap(&a, &one, &Tz::UTC, now), None);
    }

    #[test]
    fn dst_gap_moves_forward() {
        let tz: Tz = "America/New_York".parse().unwrap();
        let t = local_to_utc(&tz, parse_local("2026-03-08T02:30").unwrap());
        assert_eq!(t, utc("2026-03-08T07:30:00Z"));
    }
}
