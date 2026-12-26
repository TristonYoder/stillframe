use crate::error::ApiQuery;
use std::collections::{HashMap, HashSet};

use axum::{
    extract::{FromRequestParts, Path, State},
    http::{request::Parts, StatusCode},
    Json,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    access,
    auth::{Principal, SpaceRole},
    canvas,
    error::{ApiError, ApiJson, ApiResult},
    library,
    models::{
        CueMode, ItemKind, Media, Playlist, PlaylistDefaults, PlaylistInput, PlaylistItem,
        PlaylistRow, PlaylistUpdate, Section, SoundtrackCue, MEDIA_COLUMNS, PLAYLIST_COLUMNS,
    },
    schedule, show_dates,
    state::AppState,
    util::{clean_name, new_id, now},
};

#[derive(Serialize, sqlx::FromRow)]
pub struct Summary {
    id: String,
    space_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    folder_id: Option<String>,
    name: String,
    version: i64,
    item_count: i64,
    total_bytes: i64,
    updated_at: String,
    /// First media items, for the mosaic preview.
    #[sqlx(skip)]
    preview_media_ids: Vec<String>,
    #[sqlx(skip)]
    access: &'static str,
    /// Raw items JSON, used to compute preview_media_ids.
    #[serde(skip)]
    items: String,
}

/// Media ids of the first items, for the mosaic preview.
fn preview_media_ids(items_json: &str, valid: &HashSet<String>) -> Vec<String> {
    let Ok(items) = serde_json::from_str::<Vec<serde_json::Value>>(items_json) else {
        return vec![];
    };
    let mut out = Vec::new();
    'items: for item in items {
        let kind = item.get("kind").and_then(|k| k.as_str());
        match kind {
            Some("video") | Some("image") => {
                let Some(id) = item.get("media_id").and_then(|m| m.as_str()) else {
                    continue;
                };
                if valid.contains(id) && !out.iter().any(|x| x == id) {
                    out.push(id.to_owned());
                }
            }
            Some("sequence") => {
                let Some(pages) = item.get("pages").and_then(|p| p.as_array()) else {
                    continue;
                };
                for page in pages {
                    let Some(id) = page.as_str() else { continue };
                    if !valid.contains(id) || out.iter().any(|x| x == id) {
                        continue;
                    }
                    out.push(id.to_owned());
                    if out.len() == 4 {
                        break 'items;
                    }
                }
            }
            _ => {}
        }
        if out.len() == 4 {
            break;
        }
    }
    out
}

/// Existing, not-missing media ids referenced by these playlists.
async fn valid_media(
    db: &sqlx::SqlitePool,
    playlist_ids: &[String],
) -> ApiResult<HashMap<String, HashSet<String>>> {
    if playlist_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let ids = serde_json::to_string(playlist_ids)?;
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT pm.playlist_id, pm.media_id
         FROM playlist_media pm
         JOIN media m ON m.id = pm.media_id
         WHERE m.missing_at IS NULL
           AND pm.playlist_id IN (SELECT value FROM json_each(?1))",
    )
    .bind(ids)
    .fetch_all(db)
    .await?;
    let mut map: HashMap<String, HashSet<String>> = HashMap::new();
    for (pid, mid) in rows {
        map.entry(pid).or_default().insert(mid);
    }
    Ok(map)
}

pub async fn list(
    State(s): State<AppState>,
    p: Principal,
    ApiQuery(q): ApiQuery<super::ListQuery>,
) -> ApiResult<Json<Vec<Summary>>> {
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
    let space_filter_json = space_filter
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    let mut rows: Vec<Summary> = sqlx::query_as(
        "SELECT p.id, p.space_id, p.folder_id, p.name, p.version, json_array_length(p.items) AS item_count,
                COALESCE((SELECT SUM(m.size) FROM playlist_media pm JOIN media m ON m.id = pm.media_id
                          WHERE pm.playlist_id = p.id), 0) AS total_bytes,
                p.updated_at, p.items
         FROM playlists p
         WHERE (?1 IS NULL OR p.space_id = ?1)
           AND (?2 IS NULL OR p.space_id IN (SELECT value FROM json_each(?2)))
         ORDER BY p.name",
    )
    .bind(&q.space_id)
    .bind(&space_filter_json)
    .fetch_all(&s.db)
    .await?;
    rows.retain(|r| access::can_see_space(&p, &r.space_id));

    let ids: Vec<String> = rows.iter().map(|r| r.id.clone()).collect();
    let valid = valid_media(&s.db, &ids).await?;

    for r in &mut rows {
        let empty = HashSet::new();
        let set = valid.get(&r.id).unwrap_or(&empty);
        r.preview_media_ids = preview_media_ids(&r.items, set);
        r.access = access::content_access(&p, &r.space_id).as_str();
    }
    Ok(Json(rows))
}

pub async fn fetch(s: &AppState, id: &str) -> ApiResult<Playlist> {
    let row: Option<PlaylistRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {PLAYLIST_COLUMNS} FROM playlists WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(&s.db)
    .await?;
    let row = row.ok_or_else(|| ApiError::missing(crate::error::missing::PLAYLIST))?;
    let mut playlist = row.into_playlist()?;
    playlist.timezone = s.org_tz().name().to_string();
    Ok(playlist)
}

fn for_caller(p: &Principal, mut pl: Playlist) -> Playlist {
    pl.access = access::content_access(p, &pl.space_id).as_str();
    pl
}

/// A playlist the caller can see. Otherwise `playlist_not_visible`, also for missing playlists.
async fn visible(s: &AppState, p: &Principal, id: &str) -> ApiResult<Playlist> {
    super::assignments::require_user(p)?;
    match fetch(s, id).await {
        Ok(pl) if access::can_see_space(p, &pl.space_id) => Ok(for_caller(p, pl)),
        Ok(_) => Err(access::playlist_not_visible(id)),
        Err(e) if e.status == StatusCode::NOT_FOUND => Err(access::playlist_not_visible(id)),
        Err(e) => Err(e),
    }
}

async fn editable(s: &AppState, p: &Principal, id: &str) -> ApiResult<Playlist> {
    let pl = visible(s, p, id).await?;
    access::require_edit_playlist(p, &pl.space_id, id)?;
    Ok(pl)
}

/// A caller who may edit the playlist in the path. Checked before the body, which can be large,
/// is read.
pub struct PlaylistEditor(Principal);

impl FromRequestParts<AppState> for PlaylistEditor {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, s: &AppState) -> ApiResult<Self> {
        let p = Principal::from_request_parts(parts, s).await?;
        let Path(id) = Path::<String>::from_request_parts(parts, s)
            .await
            .map_err(|_| ApiError::missing(crate::error::missing::PLAYLIST))?;
        editable(s, &p, &id).await?;
        Ok(Self(p))
    }
}

/// As [`PlaylistEditor`], where the space is named in the body: an editor of some space.
pub struct AnyEditor(Principal);

impl FromRequestParts<AppState> for AnyEditor {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, s: &AppState) -> ApiResult<Self> {
        let p = Principal::from_request_parts(parts, s).await?;
        super::assignments::require_user(&p)?;
        let edits = |space: &str| p.role_in(space).is_some_and(|r| r >= SpaceRole::Editor);
        // An organization role reaches every space, whichever id is asked about.
        if !edits("") && !p.memberships.iter().any(|m| edits(&m.space_id)) {
            return Err(ApiError::forbidden());
        }
        Ok(Self(p))
    }
}

pub async fn get(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<Json<Playlist>> {
    Ok(Json(visible(&s, &p, &id).await?))
}

#[derive(Deserialize)]
pub struct PlaylistPatch {
    folder_id: Option<String>,
}

pub async fn patch(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<PlaylistPatch>,
) -> ApiResult<Json<Playlist>> {
    // Access as it is now that the body is in, not as it was when the request began.
    let p = crate::auth::refreshed(&s, &p).await?;
    let current = editable(&s, &p, &id).await?;
    super::check_item_folder(&s, &current.space_id, input.folder_id.as_deref()).await?;
    sqlx::query("UPDATE playlists SET folder_id = ? WHERE id = ?")
        .bind(&input.folder_id)
        .bind(&id)
        .execute(&s.db)
        .await?;
    s.notify_screens_for_playlist(&id, current.version).await;
    Ok(Json(for_caller(&p, fetch(&s, &id).await?)))
}

const MAX_ITEMS: usize = 1000;
const MAX_DURATION_MS: u64 = 24 * 60 * 60 * 1000;

fn invalid(msg: impl Into<String>) -> ApiError {
    ApiError::unprocessable("invalid_playlist", msg)
}

/// Checks a cue against the playlist's space.
fn check_cue(
    space_id: &str,
    cue: &SoundtrackCue,
    known: &HashMap<String, String>,
    item: Option<usize>,
) -> ApiResult<()> {
    let bad = |e: ApiError| {
        if let Some(i) = item {
            e.with("item", i)
        } else {
            e
        }
    };
    if let Some(v) = cue.volume {
        if !(0.0..=1.0).contains(&v) {
            return Err(bad(invalid(
                "Cue volume must be between 0 and 1. Change it and save.",
            )
            .because("soundtrack_cue_volume")));
        }
    }
    match cue.mode {
        CueMode::Set => {
            let id = cue.soundtrack_id.ok_or_else(|| {
                bad(invalid("A soundtrack cue needs a soundtrack. Choose one.")
                    .because("soundtrack_cue_invalid"))
            })?;
            let key = id.to_string();
            match known.get(&key) {
                None => Err(bad(invalid(
                    "A cue uses a soundtrack that doesn't exist. Pick another.",
                )
                .because("soundtrack_unknown")
                .with("soundtrack", id))),
                Some(space) if space == space_id => Ok(()),
                Some(_) => Err(bad(invalid(
                    "A cue uses a soundtrack from another space. Pick one from this space.",
                )
                .because("soundtrack_wrong_space")
                .with("soundtrack", id))),
            }
        }
        CueMode::Inherit | CueMode::Off => {
            if cue.soundtrack_id.is_some() || cue.volume.is_some() {
                return Err(bad(invalid(
                    "An inherit or off cue can't set a soundtrack or volume. Remove them and save.",
                )
                .because("soundtrack_cue_invalid")));
            }
            Ok(())
        }
    }
}

/// A playlist as sent, to be checked.
struct Draft<'a> {
    space_id: &'a str,
    /// Media the playlist already holds.
    existing: &'a HashSet<String>,
    /// Its items as stored.
    stored: &'a [PlaylistItem],
    defaults: &'a PlaylistDefaults,
    items: &'a mut [PlaylistItem],
    sections: &'a [Section],
    soundtrack: &'a Option<SoundtrackCue>,
}

/// The files a playlist holds: those it plays, and those only its designs name.
struct Held {
    played: HashSet<String>,
    designed: HashSet<String>,
}

/// Checks items, sections and cues. Returns every file the playlist uses.
async fn validate(s: &AppState, draft: Draft<'_>) -> ApiResult<Held> {
    let Draft {
        space_id,
        existing,
        stored,
        defaults,
        items,
        sections,
        soundtrack,
    } = draft;
    let rows: Vec<canvas::FileInfo> = sqlx::query_as(canvas::FILE_INFO).fetch_all(&s.db).await?;
    let media: HashMap<String, canvas::FileInfo> = rows
        .into_iter()
        .filter(|m| {
            let held = existing.contains(&m.id);
            access::media_usable(space_id, &m.space_id, held) && (held || !m.missing)
        })
        .map(|m| (m.id.clone(), m))
        .collect();
    let check = |id: &Uuid, kind: &str| -> ApiResult<()> {
        let key = id.to_string();
        match media.get(&key).map(|m| m.kind.as_str()) {
            None => Err(access::media_not_addable(&key, space_id)),
            Some(k) if k == kind => Ok(()),
            Some(k) => Err(invalid(format!(
                "Media {id} is {k}, but this needs {kind}. Pick a matching file."
            ))
            .because("media_kind")
            .with("media", id)
            .with("kind", k)
            .with("expected", kind)),
        }
    };
    canvas::check_sections(sections)?;
    for backdrop in sections.iter().filter_map(|s| s.backdrop.as_ref()) {
        check(&backdrop.media_id, "video")?;
    }
    let section_ids: HashSet<Uuid> = sections.iter().map(|s| s.id).collect();
    let before: HashMap<Uuid, &PlaylistItem> = stored
        .iter()
        .filter_map(|item| Some((item.id?, item)))
        .collect();

    if defaults.transition.duration_ms > 10000 {
        return Err(
            invalid("Transitions can be 10 seconds at most. Shorten it and save.")
                .because("transition_too_long"),
        );
    }
    if items.len() > MAX_ITEMS {
        return Err(invalid(format!(
            "A playlist can have {MAX_ITEMS} items at most. Remove some and save."
        ))
        .because("too_many_items")
        .with("max", MAX_ITEMS));
    }
    let too_long = |ms: u64| {
        (ms > MAX_DURATION_MS).then(|| {
            invalid("An item can show for 24 hours at most. Shorten it and save.")
                .because("duration_too_long")
                .with("max_ms", MAX_DURATION_MS)
        })
    };
    if let Some(e) = too_long(defaults.image_duration_ms) {
        return Err(e);
    }
    let mut ids: HashSet<Uuid> = HashSet::new();
    for (i, item) in items.iter_mut().enumerate() {
        let id = *item.id.get_or_insert_with(Uuid::new_v4);
        if !ids.insert(id) {
            return Err(
                invalid(format!("Item {id} appears twice. Remove one and save."))
                    .because("item_repeated")
                    .with("item_id", id),
            );
        }
        match item.kind {
            ItemKind::Video | ItemKind::Image => {
                let m = item.media_id.as_ref().ok_or_else(|| {
                    invalid(format!("Item {i} needs a file. Pick one."))
                        .because("item_needs_media")
                        .with("item", i)
                })?;
                check(
                    m,
                    if item.kind == ItemKind::Video {
                        "video"
                    } else {
                        "image"
                    },
                )?;
                if item.pages.is_some() {
                    return Err(invalid(format!(
                        "Item {i} can't have pages. Remove them and save."
                    ))
                    .because("item_has_pages")
                    .with("item", i));
                }
            }
            ItemKind::Sequence => {
                if item.media_id.is_some() {
                    return Err(invalid(format!(
                        "Item {i} can't have a file of its own. Remove it and save."
                    ))
                    .because("item_has_media")
                    .with("item", i));
                }
                let pages = item.pages.as_ref().filter(|p| !p.is_empty());
                let pages = pages.ok_or_else(|| {
                    invalid(format!("Item {i} needs pages. Add at least one."))
                        .because("item_needs_pages")
                        .with("item", i)
                })?;
                for m in pages {
                    check(m, "image")?;
                }
            }
        }
        canvas::check_item(
            i,
            item,
            before.get(&id).copied(),
            &section_ids,
            &media,
            check,
        )?;
        if let Some(e) = item.duration_ms.and_then(too_long) {
            return Err(e.with("item", i));
        }
        check_show_dates(item).map_err(|e| e.with("item", i))?;
        if item.volume.is_some_and(|v| !(0.0..=1.0).contains(&v)) {
            return Err(invalid(format!(
                "Item {i} volume must be between 0 and 1. Change it and save."
            ))
            .because("item_volume")
            .with("item", i));
        }
        if item
            .transition
            .as_ref()
            .is_some_and(|t| t.duration_ms > 10000)
        {
            return Err(invalid(format!(
                "Item {i} transition can be 10 seconds at most. Shorten it and save."
            ))
            .because("item_transition_too_long")
            .with("item", i));
        }
    }

    let cue_rows: Vec<(String, String)> = sqlx::query_as("SELECT id, space_id FROM soundtracks")
        .fetch_all(&s.db)
        .await?;
    let known: HashMap<String, String> = cue_rows.into_iter().collect();
    if let Some(c) = soundtrack {
        check_cue(space_id, c, &known, None)?;
    }
    for (i, item) in items.iter().enumerate() {
        if let Some(c) = &item.soundtrack {
            check_cue(space_id, c, &known, Some(i))?;
        }
    }
    check_size(items, sections)?;
    check_overlays(s, items, stored, &media).await?;
    let played = used_files(items, sections);
    let designed = source_files(items)
        .into_iter()
        .filter(|id| media.contains_key(id) && !played.contains(id))
        .collect();
    Ok(Held { played, designed })
}

fn overlays(items: &[PlaylistItem]) -> impl Iterator<Item = Uuid> + '_ {
    items
        .iter()
        .filter_map(|i| i.slide()?.overlay.as_ref())
        .flat_map(super::super::models::Overlay::ids)
}

/// Reads each overlay the playlist didn't have before: a file that was fine stays fine.
async fn check_overlays(
    s: &AppState,
    items: &[PlaylistItem],
    stored: &[PlaylistItem],
    media: &HashMap<String, canvas::FileInfo>,
) -> ApiResult<()> {
    let mut seen: HashSet<Uuid> = overlays(stored).collect();
    for id in overlays(items) {
        if let Some(file) = media.get(&id.to_string()).filter(|_| seen.insert(id)) {
            canvas::check_overlay(s, file).await?;
        }
    }
    Ok(())
}

fn check_size(items: &[PlaylistItem], sections: &[Section]) -> ApiResult<()> {
    let size = serde_json::to_vec(items)?.len() + serde_json::to_vec(sections)?.len();
    if size > canvas::MAX_PLAYLIST_BYTES {
        return Err(
            invalid("This playlist's designs are too large. Split it into two playlists.")
                .because("playlist_too_large")
                .with("max_bytes", canvas::MAX_PLAYLIST_BYTES),
        );
    }
    Ok(())
}

/// The files items and backdrops show.
fn used_files(items: &[PlaylistItem], sections: &[Section]) -> HashSet<String> {
    let backdrops = sections
        .iter()
        .filter_map(|s| s.backdrop.as_ref())
        .map(|b| b.media_id);
    items
        .iter()
        .flat_map(canvas::item_files)
        .chain(backdrops)
        .map(|id| id.to_string())
        .collect()
}

/// Ids the editor's sources name; those that are files count as used.
fn source_files(items: &[PlaylistItem]) -> HashSet<String> {
    let mut out = HashSet::new();
    for source in items.iter().filter_map(|i| i.slide()?.source.as_ref()) {
        canvas::ids_in(source, &mut out);
    }
    out
}

/// Show dates are well formed and leave some time to show.
fn check_show_dates(item: &PlaylistItem) -> ApiResult<()> {
    let bad = || {
        invalid("An item's show dates are wrong. The end must be after the start.")
            .because("item_show_dates")
    };
    let read = |v: Option<&str>| v.map(|v| show_dates::parse(v).ok_or_else(bad)).transpose();
    match (read(item.show_from())?, read(item.show_until())?) {
        (Some(from), Some(until)) if until <= from => Err(bad()),
        _ => Ok(()),
    }
}

fn referenced_soundtracks(
    soundtrack: &Option<SoundtrackCue>,
    items: &[PlaylistItem],
) -> HashSet<String> {
    let mut set = HashSet::new();
    let one = |c: &SoundtrackCue| c.soundtrack_id.map(|id| id.to_string());
    set.extend(soundtrack.as_ref().and_then(one));
    set.extend(
        items
            .iter()
            .filter_map(|i| i.soundtrack.as_ref())
            .filter_map(one),
    );
    set
}

async fn sync_soundtrack_refs(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    playlist_id: &str,
    soundtrack: &Option<SoundtrackCue>,
    items: &[PlaylistItem],
) -> ApiResult<()> {
    sqlx::query("DELETE FROM playlist_soundtracks WHERE playlist_id = ?")
        .bind(playlist_id)
        .execute(&mut **tx)
        .await?;
    for id in referenced_soundtracks(soundtrack, items) {
        sqlx::query("INSERT INTO playlist_soundtracks (playlist_id, soundtrack_id) VALUES (?, ?)")
            .bind(playlist_id)
            .bind(id)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}

async fn hold(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    playlist_id: &str,
    held: &Held,
) -> ApiResult<()> {
    for (sql, files) in [
        (
            "INSERT INTO playlist_media (playlist_id, media_id) VALUES (?, ?)",
            &held.played,
        ),
        (
            "INSERT INTO playlist_source_media (playlist_id, media_id) VALUES (?, ?)",
            &held.designed,
        ),
    ] {
        for m in files {
            sqlx::query(sql)
                .bind(playlist_id)
                .bind(m)
                .execute(&mut **tx)
                .await?;
        }
    }
    Ok(())
}

/// Checks room for one more playlist in the space.
async fn check_caps(s: &AppState, p: &Principal, space_id: &str) -> ApiResult<()> {
    crate::limits::quota(
        s,
        "SELECT (SELECT COUNT(*) FROM playlists) + (SELECT COUNT(*) FROM trash WHERE kind = 'playlist')",
        crate::limits::MAX_PLAYLISTS,
        "playlists",
    )
    .await?;
    crate::limits::quota_for_space(
        s,
        p,
        "SELECT COUNT(*) FROM playlists WHERE space_id = ?",
        space_id,
        s.cfg.max_playlists_per_space,
        "playlists",
    )
    .await
}

struct NewPlaylist<'a> {
    space_id: &'a str,
    folder_id: Option<&'a str>,
    name: &'a str,
    looping: bool,
    defaults: &'a PlaylistDefaults,
    items: &'a [PlaylistItem],
    sections: &'a [Section],
    soundtrack: &'a Option<SoundtrackCue>,
    held: &'a Held,
}

async fn insert(s: &AppState, p: &Principal, n: NewPlaylist<'_>) -> ApiResult<String> {
    let id = new_id();
    let mut tx = s.db.begin().await?;
    let soundtrack = match n.soundtrack {
        Some(c) => Some(serde_json::to_string(c)?),
        None => None,
    };
    sqlx::query(
        "INSERT INTO playlists (id, space_id, folder_id, name, version, loop, defaults, items, sections, soundtrack, updated_at, updated_by)
         VALUES (?, ?, ?, ?, 1, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(n.space_id)
    .bind(n.folder_id)
    .bind(n.name)
    .bind(n.looping)
    .bind(serde_json::to_string(n.defaults)?)
    .bind(serde_json::to_string(n.items)?)
    .bind(serde_json::to_string(n.sections)?)
    .bind(soundtrack)
    .bind(now())
    .bind(&p.subject)
    .execute(&mut *tx)
    .await?;
    hold(&mut tx, &id, n.held).await?;
    sync_soundtrack_refs(&mut tx, &id, n.soundtrack, n.items).await?;
    tx.commit().await?;
    Ok(id)
}

pub async fn create(
    State(s): State<AppState>,
    AnyEditor(p): AnyEditor,
    ApiJson(mut input): ApiJson<PlaylistInput>,
) -> ApiResult<(StatusCode, Json<Playlist>)> {
    // Access as it is now that the body is in, not as it was when the request began.
    let p = crate::auth::refreshed(&s, &p).await?;
    super::assignments::require_user(&p)?;
    access::require_space(&p, &input.space_id, SpaceRole::Editor)?;
    library::space(&s, &input.space_id).await?;
    check_caps(&s, &p, &input.space_id).await?;
    let name = clean_name(&input.name)?;
    let defaults = input
        .defaults
        .take()
        .unwrap_or_else(PlaylistDefaults::for_new_playlist);
    super::check_item_folder(&s, &input.space_id, input.folder_id.as_deref()).await?;
    // Hold `media_gate` so media can't change space between check and save.
    let gate = s.media_gate.lock().await;
    let held = validate(
        &s,
        Draft {
            space_id: &input.space_id,
            existing: &HashSet::new(),
            stored: &[],
            defaults: &defaults,
            items: &mut input.items,
            sections: &input.sections,
            soundtrack: &input.soundtrack,
        },
    )
    .await?;
    let id = insert(
        &s,
        &p,
        NewPlaylist {
            space_id: &input.space_id,
            folder_id: input.folder_id.as_deref(),
            name: &name,
            looping: input.looping.unwrap_or(true),
            defaults: &defaults,
            items: &input.items,
            sections: &input.sections,
            soundtrack: &input.soundtrack,
            held: &held,
        },
    )
    .await?;
    drop(gate);
    schedule::notify_screens(&s).await;
    Ok((
        StatusCode::CREATED,
        Json(for_caller(&p, fetch(&s, &id).await?)),
    ))
}

/// Gives copied items new ids so they can't be confused with source.
fn renumber(pl: &mut Playlist) {
    for item in &mut pl.items {
        item.id = Some(Uuid::new_v4());
    }
}

/// Copies a playlist and its available media, reusing held objects. Schedules stay with source.
pub async fn copy(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<super::CopyInput>,
) -> ApiResult<(StatusCode, Json<Playlist>)> {
    // Access as it is now that the body is in, not as it was when the request began.
    let p = crate::auth::refreshed(&s, &p).await?;
    visible(&s, &p, &id).await?;
    access::require_space(&p, &input.space_id, SpaceRole::Editor)?;
    let space = library::space(&s, &input.space_id).await?;
    check_caps(&s, &p, &space.id).await?;
    super::check_item_folder(&s, &space.id, input.folder_id.as_deref()).await?;
    let name = match &input.name {
        Some(n) => Some(clean_name(n)?),
        None => None,
    };
    let gate = s.media_gate.lock().await;
    let mut source = visible(&s, &p, &id).await?;
    let used: Vec<Media> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {MEDIA_COLUMNS} FROM media WHERE id IN (SELECT media_id FROM playlist_uses WHERE playlist_id = ?)
         ORDER BY path"
    )))
    .bind(&id)
    .fetch_all(&s.db)
    .await?;
    let missing: HashSet<String> = used
        .iter()
        .filter(|m| m.missing_at.is_some())
        .map(|m| m.id.clone())
        .collect();
    canvas::prune_missing(&mut source, &missing);
    if let Some(name) = name {
        source.name = name;
    }

    let map = super::media::copy_into_space(&s, &p, &used, &space, &source.name).await?;
    let swap = |id: &mut Uuid| {
        if let Some(new) = map
            .get(&id.to_string())
            .and_then(|n| Uuid::parse_str(n).ok())
        {
            *id = new;
        }
    };
    for item in &mut source.items {
        item.media_id.iter_mut().for_each(swap);
        item.pages.iter_mut().flatten().for_each(swap);
        if let Some(slide) = item.slide_mut() {
            if let Some(o) = slide.overlay.as_mut() {
                o.uhd.iter_mut().for_each(swap);
                o.hd.iter_mut().for_each(swap);
            }
            slide.video.iter_mut().for_each(swap);
            if let Some(source) = slide.source.as_mut() {
                canvas::swap_ids(source, &map);
            }
        }
    }
    for backdrop in source
        .sections
        .iter_mut()
        .filter_map(|s| s.backdrop.as_mut())
    {
        swap(&mut backdrop.media_id);
    }
    if source.space_id != space.id {
        let mut st_map: HashMap<String, String> = HashMap::new();
        let ids = referenced_soundtracks(&source.soundtrack, &source.items);
        for sid in ids {
            let copied =
                super::soundtracks::copy_for_playlist(&s, &p, &sid, &space.id, &mut st_map).await?;
            st_map.insert(sid, copied);
        }
        let rewrite = |cue: &mut Option<SoundtrackCue>| {
            if let Some(c) = cue {
                if let Some(id) = c.soundtrack_id.as_mut() {
                    if let Some(new) = st_map
                        .get(&id.to_string())
                        .and_then(|n| Uuid::parse_str(n).ok())
                    {
                        *id = new;
                    }
                }
            }
        };
        rewrite(&mut source.soundtrack);
        for item in &mut source.items {
            rewrite(&mut item.soundtrack);
        }
    }
    renumber(&mut source);
    let played = used_files(&source.items, &source.sections);
    let named: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM media WHERE space_id = ? AND missing_at IS NULL
           AND id IN (SELECT value FROM json_each(?))",
    )
    .bind(&space.id)
    .bind(serde_json::to_string(&source_files(&source.items))?)
    .fetch_all(&s.db)
    .await?;
    let held = Held {
        designed: named
            .into_iter()
            .filter(|id| !played.contains(id))
            .collect(),
        played,
    };
    let new = insert(
        &s,
        &p,
        NewPlaylist {
            space_id: &space.id,
            folder_id: input.folder_id.as_deref(),
            name: &source.name,
            looping: source.looping,
            defaults: &source.defaults,
            items: &source.items,
            sections: &source.sections,
            soundtrack: &source.soundtrack,
            held: &held,
        },
    )
    .await?;
    drop(gate);
    schedule::notify_screens(&s).await;
    Ok((
        StatusCode::CREATED,
        Json(for_caller(&p, fetch(&s, &new).await?)),
    ))
}

pub async fn update(
    State(s): State<AppState>,
    PlaylistEditor(p): PlaylistEditor,
    Path(id): Path<String>,
    ApiJson(mut input): ApiJson<PlaylistUpdate>,
) -> ApiResult<Json<Playlist>> {
    let current = editable(&s, &p, &id).await?;
    let conflict = |cur: &Playlist| -> ApiError {
        let mut e = ApiError::conflict(
            "version_conflict",
            "Someone else changed this playlist. Reload and make your change again.",
        )
        .because("playlist");
        e.details.current = serde_json::to_value(cur).ok();
        e
    };
    if input.base_version != current.version {
        return Err(conflict(&current));
    }
    let name = clean_name(&input.name)?;
    let sections = input
        .sections
        .take()
        .unwrap_or_else(|| current.sections.clone());
    canvas::keep_fields(&mut input.items, &sections, &current.items);
    let gate = s.media_gate.lock().await;
    let existing: HashSet<String> =
        sqlx::query_scalar("SELECT media_id FROM playlist_uses WHERE playlist_id = ?")
            .bind(&id)
            .fetch_all(&s.db)
            .await?
            .into_iter()
            .collect();
    let held = validate(
        &s,
        Draft {
            space_id: &current.space_id,
            existing: &existing,
            stored: &current.items,
            defaults: &input.defaults,
            items: &mut input.items,
            sections: &sections,
            soundtrack: &input.soundtrack,
        },
    )
    .await?;

    let mut tx = crate::auth::begin_space_edit(&s, &p, &current.space_id).await?;
    let soundtrack = match &input.soundtrack {
        Some(c) => Some(serde_json::to_string(c)?),
        None => None,
    };
    let res = sqlx::query(
        "UPDATE playlists SET name = ?, loop = ?, defaults = ?, items = ?, sections = ?, soundtrack = ?, version = version + 1,
            updated_at = ?, updated_by = ? WHERE id = ? AND version = ?",
    )
    .bind(&name)
    .bind(input.looping)
    .bind(serde_json::to_string(&input.defaults)?)
    .bind(serde_json::to_string(&input.items)?)
    .bind(serde_json::to_string(&sections)?)
    .bind(soundtrack)
    .bind(now())
    .bind(&p.subject)
    .bind(&id)
    .bind(input.base_version)
    .execute(&mut *tx)
    .await?;
    if res.rows_affected() == 0 {
        drop(tx);
        return Err(conflict(&for_caller(&p, fetch(&s, &id).await?)));
    }
    for sql in [
        "DELETE FROM playlist_media WHERE playlist_id = ?",
        "DELETE FROM playlist_source_media WHERE playlist_id = ?",
    ] {
        sqlx::query(sql).bind(&id).execute(&mut *tx).await?;
    }
    hold(&mut tx, &id, &held).await?;
    sync_soundtrack_refs(&mut tx, &id, &input.soundtrack, &input.items).await?;
    tx.commit().await?;
    drop(gate);
    library::sweep_missing(&s).await?;
    let updated = for_caller(&p, fetch(&s, &id).await?);
    s.notify_screens_for_playlist(&updated.id, updated.version)
        .await;
    Ok(Json(updated))
}

pub async fn delete(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let current = editable(&s, &p, &id).await?;
    let affected = schedule::screens_playing(&s, &id).await?;
    let mut tx = crate::auth::begin_space_edit(&s, &p, &current.space_id).await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE screens SET {} WHERE override_playlist_id = ?",
        schedule::CLEAR_OVERRIDE
    )))
    .bind(&id)
    .execute(&mut *tx)
    .await?;
    let entry = library::trash_playlist(&mut tx, &p, &current.space_id, &id, &current.name).await?;
    sqlx::query("DELETE FROM playlists WHERE id = ?")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    library::sweep_missing(&s).await?;
    schedule::refresh_clashes(&s, Some(&p)).await?;
    schedule::notify_screens(&s).await;
    schedule::broadcast_changed(&s);
    for (screen, _) in affected {
        super::screens::broadcast_screen_updated(&s, &screen).await;
    }
    let detail = serde_json::json!({ "kind": "playlist", "name": current.name, "space_id": current.space_id });
    crate::audit::record(&s, Some(&p), "content.deleted", Some(&entry), detail).await;
    Ok(StatusCode::NO_CONTENT)
}
