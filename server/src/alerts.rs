//! Screen offline alerts: outages, in-app notices, and mail queued for the hosting gateway.

use std::{collections::HashMap, time::Duration};

use chrono::{DateTime, Duration as Span, SecondsFormat, Timelike, Utc};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{
    error::ApiResult,
    models::ScreenRow,
    notices,
    reach::{self, World},
    schedule::{self, Display, Entry, Source},
    state::AppState,
    util::new_id,
};

/// How often outages are looked at.
const EVERY: Duration = Duration::from_secs(15);
/// After a start, devices get this long to reconnect before anything counts as offline.
const START_GRACE: Duration = Duration::from_secs(90);
/// A screen back this long has really returned, and its outage closes.
const STEADY_SECS: i64 = 120;
/// A screen back for less than this before dropping again keeps the wait it had.
const BLIP_SECS: i64 = 60;
/// Screens in one queued mail; more are split so the outbox pages stay small.
const LINES_PER_MAIL: usize = 200;
/// Shorter outages that alerted nobody are not kept.
const HISTORY_FLOOR_SECS: i64 = 120;
const HISTORY_DAYS: i64 = 30;
/// Mail nobody collected is dropped after this long.
const OUTBOX_HOURS: i64 = 24;
/// The morning summary goes out from this local hour, until noon.
const SUMMARY_HOUR: u32 = 7;
pub const WAIT_CHOICES: [i64; 4] = [5, 10, 30, 60];

const SETTINGS_KEY: &str = "screen_alerts";
const SUMMARY_KEY: &str = "screen_alerts_summary_day";

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SendTo {
    Admins,
    AdminsAndSpaceAdmins,
    SpaceAdmins,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct Settings {
    pub email: bool,
    pub wait_minutes: i64,
    pub only_scheduled: bool,
    pub send_to: SendTo,
    pub morning_summary: bool,
    /// No alerts for screens without a schedule between these organization times.
    pub quiet_hours: bool,
    pub quiet_from: String,
    pub quiet_to: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            email: true,
            wait_minutes: 10,
            only_scheduled: true,
            send_to: SendTo::Admins,
            morning_summary: false,
            quiet_hours: true,
            quiet_from: "23:00".into(),
            quiet_to: "06:00".into(),
        }
    }
}

pub async fn settings(s: &AppState) -> Result<Settings, sqlx::Error> {
    let stored: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key = ?")
        .bind(SETTINGS_KEY)
        .fetch_optional(&s.db)
        .await?;
    Ok(stored
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or_default())
}

pub async fn save_settings(conn: &mut sqlx::SqliteConnection, v: &Settings) -> ApiResult<()> {
    set(conn, SETTINGS_KEY, &serde_json::to_string(v)?).await?;
    Ok(())
}

async fn set(conn: &mut sqlx::SqliteConnection, key: &str, value: &str) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = ?2")
        .bind(key)
        .bind(value)
        .execute(conn)
        .await?;
    Ok(())
}

/// Email goes out only where a hosting gateway collects it.
pub fn email_available(s: &AppState) -> bool {
    s.cfg.domain_members
}

fn stamp(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn parse(t: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(t).ok().map(|t| t.to_utc())
}

/// "8:42 AM", with the date when it isn't today.
fn clock(t: DateTime<Utc>, now: DateTime<Utc>, tz: Tz) -> String {
    let local = t.with_timezone(&tz);
    if local.date_naive() == now.with_timezone(&tz).date_naive() {
        local.format("%-I:%M %p").to_string()
    } else {
        local.format("%b %-d, %-I:%M %p").to_string()
    }
}

/// The next 7:00 in `tz`; what "until tomorrow" means.
pub fn until_tomorrow(now: DateTime<Utc>, tz: Tz) -> DateTime<Utc> {
    let tomorrow = now.with_timezone(&tz).date_naive() + Span::days(1);
    tomorrow
        .and_hms_opt(SUMMARY_HOUR, 0, 0)
        .and_then(|t| t.and_local_timezone(tz).earliest())
        .map_or(now + Span::hours(24), |t| t.to_utc())
}

/// What a screen should be showing at one moment.
#[derive(Clone, Default)]
pub struct Playing {
    pub playlist_id: Option<String>,
    /// When that stops, if the schedule says.
    pub until: Option<DateTime<Utc>>,
}

/// `None` when nothing is meant to be on. A screen with schedule items counts only inside
/// them; one without counts whenever it has a playlist.
pub fn should_play(
    w: &World,
    row: &ScreenRow,
    entries: &[Entry],
    org: &Tz,
    at: DateTime<Utc>,
) -> Option<Playing> {
    let horizon = at + Span::hours(36);
    let segments = schedule::screen_segments(w, row, entries, org, true, at, horizon);
    let current = segments.first()?;
    if current.display != Display::Playlist || current.playlist_id.is_none() {
        return None;
    }
    let tz = schedule::screen_tz(row, org);
    if current.source == Source::Default && has_schedule(w, row, entries, &tz, at) {
        return None;
    }
    Some(Playing {
        playlist_id: current.playlist_id.clone(),
        until: (current.source != Source::Default && current.ends_at < horizon)
            .then_some(current.ends_at),
    })
}

/// Whether an item for this screen is running or still to come.
fn has_schedule(w: &World, row: &ScreenRow, entries: &[Entry], tz: &Tz, at: DateTime<Utc>) -> bool {
    entries
        .iter()
        .any(|e| w.applies(e, &row.id).is_some() && schedule::has_future(e, tz, at))
}

fn is_quiet(cfg: &Settings, at: DateTime<Utc>, tz: Tz) -> bool {
    let (Some(from), Some(to)) = (
        schedule::parse_time(&cfg.quiet_from),
        schedule::parse_time(&cfg.quiet_to),
    ) else {
        return false;
    };
    let t = at.with_timezone(&tz).time();
    if from <= to {
        from <= t && t < to
    } else {
        t >= from || t < to
    }
}

/// Set when an outage at `at` is worth an alert, with what the screen is missing. A scheduled
/// screen follows its schedule; the rest are left alone in quiet hours.
fn alertable(
    cfg: &Settings,
    w: &World,
    row: &ScreenRow,
    entries: &[Entry],
    org: &Tz,
    at: DateTime<Utc>,
) -> Option<Playing> {
    let tz = schedule::screen_tz(row, org);
    let by_schedule = cfg.only_scheduled && has_schedule(w, row, entries, &tz, at);
    if !by_schedule && cfg.quiet_hours && is_quiet(cfg, at, *org) {
        return None;
    }
    let playing = should_play(w, row, entries, org, at);
    if cfg.only_scheduled {
        playing
    } else {
        Some(playing.unwrap_or_default())
    }
}

#[derive(sqlx::FromRow, Clone)]
struct Outage {
    id: String,
    screen_id: String,
    started_at: String,
    back_since: Option<String>,
    due_from: Option<String>,
    alerted_at: Option<String>,
}

const OUTAGE_COLUMNS: &str = "id, screen_id, started_at, back_since, due_from, alerted_at";

pub async fn run(s: AppState) {
    let mut shutdown = s.shutdown.subscribe();
    let started = Utc::now();
    let mut wait = START_GRACE;
    loop {
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = shutdown.changed() => return,
        }
        wait = EVERY;
        if let Err(e) = tick(&s, Utc::now(), started).await {
            tracing::warn!("screen alert tick failed: {e:?}");
        }
    }
}

/// One pass at `now`; `boot` is when the server started. All state is in the database, so a
/// restart neither repeats nor loses an alert.
pub async fn tick(s: &AppState, now: DateTime<Utc>, boot: DateTime<Utc>) -> ApiResult<()> {
    let cfg = settings(s).await?;
    let w = World::load(s).await?;
    let entries = schedule::all_entries(s).await?;
    let screens = schedule::all_screens(s).await?;
    let org = s.org_tz();
    let open: Vec<Outage> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {OUTAGE_COLUMNS} FROM screen_outages WHERE ended_at IS NULL"
    )))
    .fetch_all(&s.db)
    .await?;
    let mut open: HashMap<String, Outage> =
        open.into_iter().map(|o| (o.screen_id.clone(), o)).collect();
    sqlx::query("DELETE FROM alert_mutes WHERE until <= ?")
        .bind(stamp(now))
        .execute(&s.db)
        .await?;
    let muted: HashMap<String, String> = sqlx::query_as("SELECT screen_id, until FROM alert_mutes")
        .fetch_all(&s.db)
        .await?
        .into_iter()
        .collect();

    let heard: HashMap<String, String> =
        sqlx::query_as("SELECT id, last_heard_at FROM screens WHERE last_heard_at IS NOT NULL")
            .fetch_all(&s.db)
            .await?
            .into_iter()
            .collect();

    let wait = Span::minutes(cfg.wait_minutes);
    let mut waiting: Vec<(&ScreenRow, Outage, DateTime<Utc>, Playing)> = vec![];
    let mut returned = vec![];
    let mut closed = vec![];
    for row in &screens {
        let outage = open.remove(&row.id);
        let tz = schedule::screen_tz(row, &org);
        let Some(node) = row.node_id.as_deref() else {
            // Unpaired on purpose: nothing to report back.
            if let Some(o) = outage {
                close(&mut *s.db.acquire().await?, &o, now).await?;
            }
            continue;
        };
        if s.hub.is_online(node) {
            let Some(o) = outage else { continue };
            match o.back_since.as_deref().and_then(parse) {
                None => {
                    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
                    sqlx::query("UPDATE screen_outages SET back_since = ? WHERE id = ?")
                        .bind(stamp(now))
                        .bind(&o.id)
                        .execute(&mut *tx)
                        .await?;
                    resolve_notices(&mut tx, &row.id, now).await?;
                    tx.commit().await?;
                }
                // A drop before this is the same outage.
                Some(since) if now - since >= Span::seconds(STEADY_SECS) => {
                    let mut line = None;
                    if o.alerted_at.is_some() && !muted.contains_key(&row.id) {
                        let started = parse(&o.started_at).unwrap_or(since);
                        line = Some(json!({
                            "outage_id": o.id,
                            "screen_id": row.id,
                            "name": row.name,
                            "space_admins": space_admins(s, &row.id).await?,
                            "back": clock(since, now, tz),
                            "minutes": (since - started).num_minutes(),
                        }));
                    }
                    closed.push(row.id.clone());
                    returned.push((o, since, line));
                }
                Some(_) => {}
            }
            continue;
        }
        let mut o = match outage {
            Some(mut o) => {
                if let Some(back) = o.back_since.take() {
                    let since = parse(&back).unwrap_or(now);
                    if now - since >= Span::seconds(BLIP_SECS) {
                        o.due_from = None;
                    }
                    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
                    sqlx::query(
                        "UPDATE screen_outages SET back_since = NULL, due_from = ? WHERE id = ?",
                    )
                    .bind(&o.due_from)
                    .bind(&o.id)
                    .execute(&mut *tx)
                    .await?;
                    // The same outage again, so its notices come back.
                    sqlx::query(
                        "UPDATE notices SET resolved_at = NULL
                         WHERE kind = 'screen_offline' AND screen_id = ? AND resolved_at = ?",
                    )
                    .bind(&row.id)
                    .bind(&back)
                    .execute(&mut *tx)
                    .await?;
                    tx.commit().await?;
                }
                o
            }
            None => {
                // Never connected is not an outage.
                let seen = heard.get(&row.id).or(row.last_seen_at.as_ref());
                let Some(seen) = seen.and_then(|t| parse(t)) else {
                    continue;
                };
                let started = seen.max(boot).min(now);
                let due = alertable(&cfg, &w, row, &entries, &org, started)
                    .is_some()
                    .then(|| stamp(started));
                let o = Outage {
                    id: new_id(),
                    screen_id: row.id.clone(),
                    started_at: stamp(started),
                    back_since: None,
                    due_from: due,
                    alerted_at: None,
                };
                sqlx::query("INSERT INTO screen_outages (id, screen_id, started_at, due_from) VALUES (?, ?, ?, ?)")
                    .bind(&o.id)
                    .bind(&o.screen_id)
                    .bind(&o.started_at)
                    .bind(&o.due_from)
                    .execute(&s.db)
                    .await?;
                o
            }
        };
        if o.alerted_at.is_some() {
            continue;
        }
        let playing = alertable(&cfg, &w, row, &entries, &org, now);
        // The wait runs from when it was first both offline and worth an alert.
        let due = match (&o.due_from, &playing) {
            (Some(d), Some(_)) => Some(d.clone()),
            (None, Some(_)) => Some(stamp(now)),
            (_, None) => None,
        };
        if due != o.due_from {
            sqlx::query("UPDATE screen_outages SET due_from = ? WHERE id = ?")
                .bind(&due)
                .bind(&o.id)
                .execute(&s.db)
                .await?;
            o.due_from = due;
        }
        let Some(due) = o.due_from.as_deref().and_then(parse) else {
            continue;
        };
        if !muted.contains_key(&row.id) {
            waiting.push((row, o, due, playing.unwrap_or_default()));
        }
    }

    // One alert for everything that went together: once any has waited long enough, those
    // past half the wait join it.
    if waiting.iter().any(|x| now - x.2 >= wait) {
        waiting.retain(|x| now - x.2 >= wait / 2);
        alert(s, &cfg, &w, waiting, now).await?;
    }
    // Closed and reported together, so a failure here is tried again whole.
    if !returned.is_empty() {
        let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
        let mut lines = vec![];
        for (o, since, line) in returned {
            close(&mut tx, &o, since).await?;
            lines.extend(line);
        }
        if cfg.email {
            queue(s, &mut tx, "back", &cfg, &lines, now).await?;
        }
        tx.commit().await?;
        for id in closed {
            crate::routes::screens::broadcast_screen_updated(s, &id).await;
        }
    }
    if cfg.morning_summary {
        summary(s, &cfg, &screens, now).await?;
    }
    // A deleted or unpaired screen has no open outage, so its notices are done.
    sqlx::query(
        "UPDATE notices SET resolved_at = ? WHERE kind = 'screen_offline' AND resolved_at IS NULL
           AND NOT EXISTS (SELECT 1 FROM screen_outages o
                           WHERE o.screen_id = notices.screen_id AND o.ended_at IS NULL)",
    )
    .bind(stamp(now))
    .execute(&s.db)
    .await?;
    sqlx::query("DELETE FROM screen_outages WHERE ended_at < ?")
        .bind(stamp(now - Span::days(HISTORY_DAYS)))
        .execute(&s.db)
        .await?;
    sqlx::query("DELETE FROM alert_outbox WHERE created_at < ?")
        .bind(stamp(now - Span::hours(OUTBOX_HOURS)))
        .execute(&s.db)
        .await?;
    Ok(())
}

async fn resolve_notices(
    conn: &mut sqlx::SqliteConnection,
    screen_id: &str,
    at: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE notices SET resolved_at = ? WHERE kind = 'screen_offline' AND screen_id = ? AND resolved_at IS NULL")
        .bind(stamp(at))
        .bind(screen_id)
        .execute(conn)
        .await?;
    Ok(())
}

async fn close(
    conn: &mut sqlx::SqliteConnection,
    o: &Outage,
    at: DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    let short = parse(&o.started_at).is_some_and(|t| (at - t).num_seconds() < HISTORY_FLOOR_SECS);
    let sql = if short && o.alerted_at.is_none() {
        "DELETE FROM screen_outages WHERE id = ?2 AND ?1 != ''"
    } else {
        "UPDATE screen_outages SET ended_at = ?1, back_since = NULL WHERE id = ?2"
    };
    sqlx::query(sql)
        .bind(stamp(at))
        .bind(&o.id)
        .execute(&mut *conn)
        .await?;
    resolve_notices(conn, &o.screen_id, at).await
}

async fn space_admins(s: &AppState, screen: &str) -> ApiResult<Vec<String>> {
    let spaces = reach::screen_space_ids(s, screen).await?;
    Ok(sqlx::query_scalar(
        "SELECT DISTINCT subject FROM space_members WHERE role = 'admin'
           AND space_id IN (SELECT value FROM json_each(?)) ORDER BY subject",
    )
    .bind(serde_json::to_string(&spaces)?)
    .fetch_all(&s.db)
    .await?)
}

/// Whether the person's stored sign-in groups make them an org admin.
async fn is_admin(s: &AppState, subject: &str) -> ApiResult<bool> {
    let groups: Option<Option<String>> =
        sqlx::query_scalar("SELECT idp_groups FROM users WHERE subject = ?")
            .bind(subject)
            .fetch_optional(&s.db)
            .await?;
    let groups: Vec<String> = groups
        .flatten()
        .and_then(|g| serde_json::from_str(&g).ok())
        .unwrap_or_default();
    Ok(groups.iter().any(|g| s.cfg.oidc_admin_groups.contains(g)))
}

pub(crate) async fn playlist_name(s: &AppState, id: Option<&str>) -> ApiResult<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT name FROM playlists WHERE id = ?")
            .bind(id)
            .fetch_optional(&s.db)
            .await?,
    )
}

async fn alert(
    s: &AppState,
    cfg: &Settings,
    w: &World,
    waiting: Vec<(&ScreenRow, Outage, DateTime<Utc>, Playing)>,
    now: DateTime<Utc>,
) -> ApiResult<()> {
    let org = s.org_tz();
    let mut lines = vec![];
    let mut alerted = vec![];
    for (row, o, _, playing) in waiting {
        let tz = schedule::screen_tz(row, &org);
        let started = parse(&o.started_at).unwrap_or(now);
        let playlist = playlist_name(s, playing.playlist_id.as_deref()).await?;
        let admins = space_admins(s, &row.id).await?;
        let spaces: Vec<&str> = w
            .spaces_of(&row.id)
            .iter()
            .filter_map(|id| w.spaces.get(id))
            .filter(|space| !space.everyone)
            .map(|space| space.name.as_str())
            .collect();
        let detail = json!({
            "screen_name": row.name,
            "since": o.started_at,
            "playlist_name": playlist,
        });
        // `None` is every organization admin.
        let mut to: Vec<Option<String>> = vec![None];
        if cfg.send_to != SendTo::Admins {
            for sub in &admins {
                if !is_admin(s, sub).await? {
                    to.push(Some(sub.clone()));
                }
            }
        }
        lines.push(json!({
            "outage_id": o.id,
            "screen_id": row.id,
            "name": row.name,
            "spaces": spaces,
            "space_admins": admins,
            "since": clock(started, now, tz),
            "minutes": (now - started).num_minutes(),
            "playlist": playlist,
            "until": playing.until.map(|t| clock(t, now, tz)),
        }));
        alerted.push((o.id, row.id.clone(), to, detail));
    }

    // The alert, its notices and its mail land together or not at all.
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    let mut posted = vec![];
    for (outage, screen, to, detail) in alerted {
        sqlx::query("UPDATE screen_outages SET alerted_at = ? WHERE id = ?")
            .bind(stamp(now))
            .bind(&outage)
            .execute(&mut *tx)
            .await?;
        for sub in to {
            let id = notices::insert(
                &mut tx,
                sub.as_deref(),
                "screen_offline",
                Some(&screen),
                None,
                detail.clone(),
            )
            .await?;
            posted.push((sub, id));
        }
    }
    if cfg.email {
        queue(s, &mut tx, "offline", cfg, &lines, now).await?;
    }
    tx.commit().await?;
    for (sub, id) in posted {
        notices::emit(s, sub.as_deref(), &id).await?;
    }
    Ok(())
}

async fn queue(
    s: &AppState,
    conn: &mut sqlx::SqliteConnection,
    kind: &str,
    cfg: &Settings,
    screens: &[Value],
    now: DateTime<Utc>,
) -> ApiResult<()> {
    if !email_available(s) {
        return Ok(());
    }
    for part in screens.chunks(LINES_PER_MAIL) {
        let payload = json!({ "send_to": cfg.send_to, "screens": part });
        sqlx::query("INSERT INTO alert_outbox (id, kind, payload, created_at) VALUES (?, ?, ?, ?)")
            .bind(new_id())
            .bind(kind)
            .bind(payload.to_string())
            .bind(stamp(now))
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// Once a day from 7:00 organization time: what is still wrong.
async fn summary(
    s: &AppState,
    cfg: &Settings,
    screens: &[ScreenRow],
    now: DateTime<Utc>,
) -> ApiResult<()> {
    let org = s.org_tz();
    let local = now.with_timezone(&org);
    if !(SUMMARY_HOUR..12).contains(&local.hour()) {
        return Ok(());
    }
    let day = local.date_naive().to_string();
    let last: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key = ?")
        .bind(SUMMARY_KEY)
        .fetch_optional(&s.db)
        .await?;
    if last.as_deref() == Some(day.as_str()) {
        return Ok(());
    }
    let open: Vec<Outage> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {OUTAGE_COLUMNS} FROM screen_outages o WHERE ended_at IS NULL AND back_since IS NULL
           AND alerted_at IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM alert_mutes m WHERE m.screen_id = o.screen_id)
         ORDER BY started_at"
    )))
    .fetch_all(&s.db)
    .await?;
    let mut lines = vec![];
    for o in open {
        let Some(row) = screens.iter().find(|r| r.id == o.screen_id) else {
            continue;
        };
        let tz = schedule::screen_tz(row, &org);
        lines.push(json!({
            "screen_id": row.id,
            "name": row.name,
            "space_admins": space_admins(s, &row.id).await?,
            "since": clock(parse(&o.started_at).unwrap_or(now), now, tz),
        }));
    }
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    set(&mut tx, SUMMARY_KEY, &day).await?;
    queue(s, &mut tx, "summary", cfg, &lines, now).await?;
    tx.commit().await?;
    Ok(())
}
