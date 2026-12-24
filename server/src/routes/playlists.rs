use crate::error::ApiQuery;
use std::collections::{HashMap, HashSet};

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    access,
    auth::{Principal, SpaceRole},
    error::{ApiError, ApiJson, ApiResult},
    library::{self, Tree},
    models::{
        CueMode, ItemKind, Media, Playlist, PlaylistDefaults, PlaylistInput, PlaylistItem,
        PlaylistRow, PlaylistUpdate, SoundtrackCue, MEDIA_COLUMNS, PLAYLIST_COLUMNS,
    },
    schedule,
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
    let row = row.ok_or_else(ApiError::not_found)?;
    Ok(row.into_playlist()?)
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

pub async fn get(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<Json<Playlist>> {
    Ok(Json(visible(&s, &p, &id).await?))
}

/// A playlist's folder is one of its space's folders.
async fn check_folder(s: &AppState, space_id: &str, folder: Option<&str>) -> ApiResult<()> {
    let Some(f) = folder else { return Ok(()) };
    let found: Option<String> =
        sqlx::query_scalar("SELECT space_id FROM media_folders WHERE id = ?")
            .bind(f)
            .fetch_optional(&s.db)
            .await?;
    match found {
        Some(space) if space == space_id => Ok(()),
        _ => Err(
            ApiError::unprocessable("invalid_folder", "folder does not exist in the space")
                .because("folder_unknown"),
        ),
    }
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
    let current = editable(&s, &p, &id).await?;
    check_folder(&s, &current.space_id, input.folder_id.as_deref()).await?;
    sqlx::query("UPDATE playlists SET folder_id = ? WHERE id = ?")
        .bind(&input.folder_id)
        .bind(&id)
        .execute(&s.db)
        .await?;
    s.notify_screens_for_playlist(&id, current.version).await;
    Ok(Json(for_caller(&p, fetch(&s, &id).await?)))
}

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
            return Err(bad(invalid("soundtrack cue volume must be within 0..1")
                .because("soundtrack_cue_volume")));
        }
    }
    match cue.mode {
        CueMode::Set => {
            let id = cue.soundtrack_id.ok_or_else(|| {
                bad(invalid("soundtrack cue needs a soundtrack_id")
                    .because("soundtrack_cue_invalid"))
            })?;
            let key = id.to_string();
            match known.get(&key) {
                None => Err(bad(invalid(
                    "soundtrack cue references an unknown soundtrack",
                )
                .because("soundtrack_unknown")
                .with("soundtrack", id))),
                Some(space) if space == space_id => Ok(()),
                Some(_) => Err(bad(invalid(
                    "soundtrack cue references a soundtrack from another space",
                )
                .because("soundtrack_wrong_space")
                .with("soundtrack", id))),
            }
        }
        CueMode::Inherit | CueMode::Off => {
            if cue.soundtrack_id.is_some() || cue.volume.is_some() {
                return Err(bad(invalid(
                    "inherit/off cue must not carry soundtrack_id or volume",
                )
                .because("soundtrack_cue_invalid")));
            }
            Ok(())
        }
    }
}

/// Checks items and cues in `space_id`. `existing` is media the playlist already holds.
async fn validate(
    s: &AppState,
    space_id: &str,
    existing: &HashSet<String>,
    defaults: &PlaylistDefaults,
    items: &mut [PlaylistItem],
    soundtrack: &Option<SoundtrackCue>,
) -> ApiResult<()> {
    let rows: Vec<(String, String, String, bool)> =
        sqlx::query_as("SELECT id, kind, space_id, missing_at IS NOT NULL FROM media")
            .fetch_all(&s.db)
            .await?;
    let media: HashMap<String, String> = rows
        .into_iter()
        .filter(|(id, _, space, missing)| {
            let held = existing.contains(id);
            access::media_usable(space_id, space, held) && (held || !missing)
        })
        .map(|(id, kind, _, _)| (id, kind))
        .collect();
    let check = |id: &Uuid, kind: &str| -> ApiResult<()> {
        let key = id.to_string();
        match media.get(&key) {
            None => Err(access::media_not_addable(&key, space_id)),
            Some(k) if k == kind => Ok(()),
            Some(k) => Err(invalid(format!("media {id} is {k}, expected {kind}"))
                .because("media_kind")
                .with("media", id)
                .with("kind", k)
                .with("expected", kind)),
        }
    };

    if defaults.transition.duration_ms > 10000 {
        return Err(
            invalid("transition duration_ms must be <= 10000").because("transition_too_long")
        );
    }
    let mut ids: HashSet<Uuid> = HashSet::new();
    for (i, item) in items.iter_mut().enumerate() {
        let id = *item.id.get_or_insert_with(Uuid::new_v4);
        if !ids.insert(id) {
            return Err(invalid(format!("duplicate item id {id}"))
                .because("item_repeated")
                .with("item_id", id));
        }
        match item.kind {
            ItemKind::Video | ItemKind::Image => {
                let m = item.media_id.as_ref().ok_or_else(|| {
                    invalid(format!("item {i} requires media_id"))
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
                    return Err(invalid(format!("item {i} must not have pages"))
                        .because("item_has_pages")
                        .with("item", i));
                }
            }
            ItemKind::Sequence => {
                let pages = item.pages.as_ref().filter(|p| !p.is_empty());
                let pages = pages.ok_or_else(|| {
                    invalid(format!("item {i} requires pages"))
                        .because("item_needs_pages")
                        .with("item", i)
                })?;
                for m in pages {
                    check(m, "image")?;
                }
            }
        }
        if item.volume.is_some_and(|v| !(0.0..=1.0).contains(&v)) {
            return Err(invalid(format!("item {i} volume must be within 0..1"))
                .because("item_volume")
                .with("item", i));
        }
        if item
            .transition
            .as_ref()
            .is_some_and(|t| t.duration_ms > 10000)
        {
            return Err(
                invalid(format!("item {i} transition duration_ms must be <= 10000"))
                    .because("item_transition_too_long")
                    .with("item", i),
            );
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
    Ok(())
}

fn referenced_media(items: &[PlaylistItem]) -> HashSet<String> {
    let mut set = HashSet::new();
    for item in items {
        set.extend(item.media_id.iter().map(|m| m.to_string()));
        set.extend(item.pages.iter().flatten().map(|m| m.to_string()));
    }
    set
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

/// Checks room for one more playlist in the space.
async fn check_caps(s: &AppState, p: &Principal, space_id: &str) -> ApiResult<()> {
    crate::limits::quota(
        s,
        "SELECT COUNT(*) FROM playlists",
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
    soundtrack: &'a Option<SoundtrackCue>,
}

async fn insert(s: &AppState, p: &Principal, n: NewPlaylist<'_>) -> ApiResult<String> {
    let id = new_id();
    let mut tx = s.db.begin().await?;
    let soundtrack = match n.soundtrack {
        Some(c) => Some(serde_json::to_string(c)?),
        None => None,
    };
    sqlx::query(
        "INSERT INTO playlists (id, space_id, folder_id, name, version, loop, defaults, items, soundtrack, updated_at, updated_by)
         VALUES (?, ?, ?, ?, 1, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(n.space_id)
    .bind(n.folder_id)
    .bind(n.name)
    .bind(n.looping)
    .bind(serde_json::to_string(n.defaults)?)
    .bind(serde_json::to_string(n.items)?)
    .bind(soundtrack)
    .bind(now())
    .bind(&p.subject)
    .execute(&mut *tx)
    .await?;
    for m in referenced_media(n.items) {
        sqlx::query("INSERT INTO playlist_media (playlist_id, media_id) VALUES (?, ?)")
            .bind(&id)
            .bind(m)
            .execute(&mut *tx)
            .await?;
    }
    sync_soundtrack_refs(&mut tx, &id, n.soundtrack, n.items).await?;
    tx.commit().await?;
    Ok(id)
}

pub async fn create(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(mut input): ApiJson<PlaylistInput>,
) -> ApiResult<(StatusCode, Json<Playlist>)> {
    super::assignments::require_user(&p)?;
    access::require_space(&p, &input.space_id, SpaceRole::Editor)?;
    library::space(&s, &input.space_id).await?;
    check_caps(&s, &p, &input.space_id).await?;
    let name = clean_name(&input.name)?;
    let defaults = input
        .defaults
        .take()
        .unwrap_or_else(PlaylistDefaults::for_new_playlist);
    check_folder(&s, &input.space_id, input.folder_id.as_deref()).await?;
    // Hold `media_gate` so media can't change space between check and save.
    let gate = s.media_gate.lock().await;
    validate(
        &s,
        &input.space_id,
        &HashSet::new(),
        &defaults,
        &mut input.items,
        &input.soundtrack,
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
            soundtrack: &input.soundtrack,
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

#[derive(Deserialize)]
pub struct CopyInput {
    space_id: String,
    folder_id: Option<String>,
    /// Copy name. Source name is used when left out.
    name: Option<String>,
}

/// A folder name made from a playlist's name.
fn folder_name(name: &str) -> String {
    let mut n: String = name
        .replace(['/', '\\', '\0'], "-")
        .trim()
        .trim_start_matches('.')
        .to_string();
    let mut cut = n.len().min(200);
    while !n.is_char_boundary(cut) {
        cut -= 1;
    }
    n.truncate(cut);
    if library::check_name(&n).is_err() {
        return "Copied".into();
    }
    n.trim().to_string()
}

/// Top-level media folder with this name, created if it isn't there.
async fn landing_folder(s: &AppState, space_id: &str, name: &str) -> ApiResult<String> {
    let found: Option<String> = sqlx::query_scalar(
        "SELECT id FROM media_folders WHERE space_id = ? AND parent_id IS NULL AND name = ? COLLATE NOCASE",
    )
    .bind(space_id)
    .bind(name)
    .fetch_optional(&s.db)
    .await?;
    if let Some(id) = found {
        return Ok(id);
    }
    crate::limits::quota(
        s,
        "SELECT COUNT(*) FROM media_folders",
        crate::limits::MAX_MEDIA_FOLDERS,
        "media folders",
    )
    .await?;
    let id = new_id();
    sqlx::query("INSERT INTO media_folders (id, space_id, name, created_at) VALUES (?, ?, ?, ?)")
        .bind(&id)
        .bind(space_id)
        .bind(name)
        .bind(now())
        .execute(&s.db)
        .await?;
    Ok(id)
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
    ApiJson(input): ApiJson<CopyInput>,
) -> ApiResult<(StatusCode, Json<Playlist>)> {
    visible(&s, &p, &id).await?;
    access::require_space(&p, &input.space_id, SpaceRole::Editor)?;
    let space = library::space(&s, &input.space_id).await?;
    check_caps(&s, &p, &space.id).await?;
    check_folder(&s, &space.id, input.folder_id.as_deref()).await?;
    let name = match &input.name {
        Some(n) => Some(clean_name(n)?),
        None => None,
    };
    let gate = s.media_gate.lock().await;
    let mut source = visible(&s, &p, &id).await?;
    let used: Vec<Media> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {MEDIA_COLUMNS} FROM media WHERE id IN (SELECT media_id FROM playlist_media WHERE playlist_id = ?)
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
    super::device::prune_missing(&mut source, &missing);
    if let Some(name) = name {
        source.name = name;
    }

    // Map old media ids to copy ids. Check everything that can fail before writing.
    let mut map: HashMap<String, String> = HashMap::new();
    let mut to_copy: Vec<&Media> = vec![];
    let mut new_bytes: HashMap<&str, i64> = HashMap::new();
    for m in used.iter().filter(|m| m.missing_at.is_none()) {
        // Access to a playlist doesn't grant access to files from another space.
        if !access::can_see_space(&p, &m.space_id) {
            return Err(access::media_not_addable(&m.id, &space.id));
        }
        let held: Option<String> = sqlx::query_scalar(
            "SELECT id FROM media WHERE space_id = ? AND object_key = ? AND missing_at IS NULL
             ORDER BY id != ?, created_at LIMIT 1",
        )
        .bind(&space.id)
        .bind(&m.object_key)
        .bind(&m.id)
        .fetch_optional(&s.db)
        .await?;
        match held {
            Some(held) => {
                map.insert(m.id.clone(), held);
            }
            None => {
                new_bytes.insert(&m.object_key, m.size);
                to_copy.push(m);
            }
        }
    }
    if !to_copy.is_empty() {
        library::ensure_space(&s, &space, new_bytes.values().sum()).await?;
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media")
            .fetch_one(&s.db)
            .await?;
        let mine: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media WHERE created_by = ?")
            .bind(p.person())
            .fetch_one(&s.db)
            .await?;
        let adding = to_copy.len() as i64;
        let over = [
            (count, crate::limits::MAX_MEDIA),
            (mine, s.cfg.max_media_per_person),
        ]
        .into_iter()
        .find(|(held, max)| held + adding > *max);
        if let Some((_, max)) = over {
            return Err(ApiError::unprocessable(
                "quota_exceeded",
                "the copy would make too many media files",
            )
            .with("what", "media files")
            .with("max", max));
        }
        crate::limits::charge_rows(&s, &p, to_copy.len())?;
        let folder = landing_folder(&s, &space.id, &folder_name(&source.name)).await?;
        let tree = Tree::load(&s).await?;
        let path = tree.path(&folder);
        // Rows that share an object share the copy too.
        let mut by_key: HashMap<&str, String> = HashMap::new();
        for m in to_copy {
            let new = match by_key.get(m.object_key.as_str()) {
                Some(new) => new.clone(),
                None => super::media::copy_row(&s, &p, m, &space.id, &folder, &path).await?,
            };
            by_key.insert(&m.object_key, new.clone());
            map.insert(m.id.clone(), new);
        }
        library::notify_media_changed(&s, &space.id, Some(&folder));
    }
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
            soundtrack: &source.soundtrack,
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
    p: Principal,
    Path(id): Path<String>,
    ApiJson(mut input): ApiJson<PlaylistUpdate>,
) -> ApiResult<Json<Playlist>> {
    let current = editable(&s, &p, &id).await?;
    let conflict = |cur: &Playlist| -> ApiError {
        let mut e = ApiError::conflict(
            "version_conflict",
            "playlist was modified; base_version is stale",
        )
        .because("playlist");
        e.current = serde_json::to_value(cur).ok();
        e
    };
    if input.base_version != current.version {
        return Err(conflict(&current));
    }
    let name = clean_name(&input.name)?;
    let gate = s.media_gate.lock().await;
    let existing: HashSet<String> =
        sqlx::query_scalar("SELECT media_id FROM playlist_media WHERE playlist_id = ?")
            .bind(&id)
            .fetch_all(&s.db)
            .await?
            .into_iter()
            .collect();
    validate(
        &s,
        &current.space_id,
        &existing,
        &input.defaults,
        &mut input.items,
        &input.soundtrack,
    )
    .await?;

    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    crate::auth::require_fresh_key_conn(&mut tx, &p).await?;
    crate::auth::require_fresh_space_role_conn(
        &mut tx,
        &s,
        &p,
        &current.space_id,
        SpaceRole::Editor,
    )
    .await?;
    if p.kind == crate::auth::Kind::User {
        crate::auth::require_fresh_user_conn(&mut tx, &p).await?;
    }
    let soundtrack = match &input.soundtrack {
        Some(c) => Some(serde_json::to_string(c)?),
        None => None,
    };
    let res = sqlx::query(
        "UPDATE playlists SET name = ?, loop = ?, defaults = ?, items = ?, soundtrack = ?, version = version + 1,
            updated_at = ?, updated_by = ? WHERE id = ? AND version = ?",
    )
    .bind(&name)
    .bind(input.looping)
    .bind(serde_json::to_string(&input.defaults)?)
    .bind(serde_json::to_string(&input.items)?)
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
    sqlx::query("DELETE FROM playlist_media WHERE playlist_id = ?")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    for m in referenced_media(&input.items) {
        sqlx::query("INSERT INTO playlist_media (playlist_id, media_id) VALUES (?, ?)")
            .bind(&id)
            .bind(m)
            .execute(&mut *tx)
            .await?;
    }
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
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    crate::auth::require_fresh_key_conn(&mut tx, &p).await?;
    crate::auth::require_fresh_space_role_conn(
        &mut tx,
        &s,
        &p,
        &current.space_id,
        SpaceRole::Editor,
    )
    .await?;
    if p.kind == crate::auth::Kind::User {
        crate::auth::require_fresh_user_conn(&mut tx, &p).await?;
    }
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE screens SET {} WHERE override_playlist_id = ?",
        schedule::CLEAR_OVERRIDE
    )))
    .bind(&id)
    .execute(&mut *tx)
    .await?;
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
    Ok(StatusCode::NO_CONTENT)
}
