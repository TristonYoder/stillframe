//! Recently Deleted: playlists, files and folders kept for a while so they can be put back.

use serde::Serialize;
use serde_json::{json, Value};
use sqlx::{FromRow, SqliteConnection};

use super::*;
use crate::{
    access, audit,
    auth::SpaceRole,
    models::{PlaylistRow, PLAYLIST_COLUMNS},
    reach::World,
};

/// How long a deleted item can be put back.
pub const RECENTLY_DELETED_DAYS: i64 = 30;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TrashKind {
    Playlist,
    File,
    Folder,
}

impl TrashKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TrashKind::Playlist => "playlist",
            TrashKind::File => "file",
            TrashKind::Folder => "folder",
        }
    }

    fn parse(s: &str) -> TrashKind {
        match s {
            "playlist" => TrashKind::Playlist,
            "folder" => TrashKind::Folder,
            _ => TrashKind::File,
        }
    }
}

#[derive(FromRow, Clone)]
pub struct TrashRow {
    pub id: String,
    pub space_id: String,
    pub kind: String,
    pub name: String,
    pub deleted_at: String,
    pub deleted_by_name: Option<String>,
    pub data: String,
}

const TRASH_COLUMNS: &str = "id, space_id, kind, name, deleted_at, deleted_by_name, data";

#[derive(Serialize)]
pub struct TrashItem {
    pub id: String,
    pub space_id: String,
    pub kind: &'static str,
    pub name: String,
    pub deleted_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deleted_by_name: Option<String>,
    /// When it is removed for good.
    pub purge_at: String,
    /// Storage the deleted files still take.
    pub size: i64,
    pub file_count: i64,
    /// Playlists that use the deleted files.
    pub playlist_count: i64,
    /// Schedule entries that come back with a playlist.
    pub schedule_count: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thumbnail_sha256: Option<String>,
}

pub(super) async fn add_entry(
    conn: &mut SqliteConnection,
    p: &Principal,
    space_id: &str,
    kind: TrashKind,
    name: &str,
) -> ApiResult<String> {
    let id = new_id();
    sqlx::query(
        "INSERT INTO trash (id, space_id, kind, name, deleted_at, deleted_by, deleted_by_name)
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(space_id)
    .bind(kind.as_str())
    .bind(name)
    .bind(now())
    .bind(&p.subject)
    .bind(&p.display_name)
    .execute(conn)
    .await?;
    Ok(id)
}

pub(super) async fn audit_content(
    s: &AppState,
    p: Option<&Principal>,
    action: &str,
    id: &str,
    kind: TrashKind,
    name: &str,
    space_id: &str,
) {
    let detail = json!({ "kind": kind.as_str(), "name": name, "space_id": space_id });
    audit::record(s, p, action, Some(id), detail).await;
}

/// What a folder delete moved to Recently Deleted.
#[derive(Default)]
pub struct TrashedFolder {
    /// The Recently Deleted item; none when the folder held no files.
    entry: Option<String>,
    files: Vec<Trashed>,
    /// Some files were already missing, so there was nothing to keep for them.
    missing: bool,
}

/// Moves the files directly in `folders` to Recently Deleted as one item. Runs in the
/// transaction that removes the folders, under `media_gate`.
pub async fn trash_folder_files(
    conn: &mut SqliteConnection,
    p: &Principal,
    space_id: &str,
    name: &str,
    folders: &[String],
) -> ApiResult<TrashedFolder> {
    let files: Vec<Media> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {MEDIA_COLUMNS} FROM media
         WHERE trash_id IS NULL AND folder_id IN (SELECT value FROM json_each(?))"
    )))
    .bind(serde_json::to_string(folders)?)
    .fetch_all(&mut *conn)
    .await?;
    let mut out = TrashedFolder::default();
    for file in files {
        if file.missing_at.is_some() {
            out.missing = true;
            continue;
        }
        let entry = match &out.entry {
            Some(e) => e.clone(),
            None => add_entry(conn, p, space_id, TrashKind::Folder, name).await?,
        };
        out.files.push(trash_file(conn, file, &entry).await?);
        out.entry = Some(entry);
    }
    Ok(out)
}

/// Records the folders that were removed, so a restore makes those again and no others.
pub async fn record_removed_folders(
    conn: &mut SqliteConnection,
    trashed: &TrashedFolder,
    paths: &[String],
) -> ApiResult<()> {
    if let Some(entry) = &trashed.entry {
        sqlx::query("UPDATE trash SET data = ? WHERE id = ?")
            .bind(json!({ "folders": paths }).to_string())
            .bind(entry)
            .execute(conn)
            .await?;
    }
    Ok(())
}

/// Tells everyone about a committed folder delete.
pub async fn folder_trashed(
    s: &AppState,
    p: &Principal,
    trashed: TrashedFolder,
    folder: &str,
    name: &str,
    space_id: &str,
) -> ApiResult<()> {
    for file in &trashed.files {
        announce_trashed(s, p, file).await?;
    }
    if trashed.missing {
        sweep_missing(s).await?;
    }
    let id = trashed.entry.as_deref().unwrap_or(folder);
    audit_content(
        s,
        Some(p),
        "content.deleted",
        id,
        TrashKind::Folder,
        name,
        space_id,
    )
    .await;
    Ok(())
}

/// Takes a playlist off the server, keeping what is needed to put it back. Run in the delete's
/// transaction, before the playlist row goes.
pub async fn trash_playlist(
    conn: &mut SqliteConnection,
    p: &Principal,
    space_id: &str,
    playlist: &str,
    name: &str,
) -> ApiResult<String> {
    let id = add_entry(conn, p, space_id, TrashKind::Playlist, name).await?;
    sqlx::query(
        "UPDATE trash SET data = (SELECT json_object(
           'playlist', json_object('id', p.id, 'space_id', p.space_id, 'folder_id', p.folder_id,
              'name', p.name, 'version', p.version, 'loop', p.loop, 'defaults', p.defaults,
              'items', p.items, 'sections', p.sections, 'soundtrack', p.soundtrack, 'updated_at', p.updated_at,
              'updated_by', p.updated_by),
           'media', json((SELECT json_group_array(media_id) FROM playlist_uses WHERE playlist_id = p.id)),
           'design_media', json((SELECT json_group_array(media_id) FROM playlist_source_media WHERE playlist_id = p.id)),
           'entries', json((SELECT json_group_array(json_object('id', id, 'title', title,
              'screen_ids', screen_ids, 'group_ids', group_ids, 'skip_screen_ids', skip_screen_ids,
              'kind', kind, 'enabled', enabled, 'days', days, 'start_time', start_time,
              'end_time', end_time, 'starts_on', starts_on, 'ends_on', ends_on,
              'skip_dates', skip_dates, 'starts_at', starts_at, 'ends_at', ends_at,
              'created_at', created_at, 'updated_at', updated_at, 'created_by', created_by))
              FROM schedule_entries WHERE playlist_id = p.id)),
           'screens', json((SELECT json_group_array(id) FROM screens WHERE fallback_playlist_id = p.id)),
           'groups', json((SELECT json_group_array(json_object('id', id,
              'skip', fallback_skip_screen_ids, 'set_at', fallback_set_at))
              FROM screen_groups WHERE fallback_playlist_id = p.id)))
           FROM playlists p WHERE p.id = ?1)
         WHERE id = ?2",
    )
    .bind(playlist)
    .bind(&id)
    .execute(conn)
    .await?;
    Ok(id)
}

async fn entry(s: &AppState, id: &str) -> ApiResult<Option<TrashRow>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {TRASH_COLUMNS} FROM trash WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(&s.db)
    .await?)
}

fn not_in_trash() -> ApiError {
    ApiError::missing(crate::error::missing::DELETED)
}

/// An item the caller may restore or remove: whoever could have deleted it.
async fn editable_entry(s: &AppState, p: &Principal, id: &str) -> ApiResult<TrashRow> {
    let row = entry(s, id).await?.ok_or_else(not_in_trash)?;
    match p.role_in(&row.space_id) {
        None => Err(not_in_trash()),
        Some(_) => {
            crate::access::require_space(p, &row.space_id, SpaceRole::Editor)?;
            Ok(row)
        }
    }
}

/// What is in Recently Deleted, newest first, in the spaces the caller can edit.
pub async fn list_trash(
    s: &AppState,
    p: &Principal,
    space_id: Option<&str>,
) -> ApiResult<Vec<TrashItem>> {
    type Extra = (i64, i64, i64, i64, Option<String>);
    let rows: Vec<TrashRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {TRASH_COLUMNS} FROM trash WHERE (?1 IS NULL OR space_id = ?1)
         ORDER BY deleted_at DESC, rowid DESC"
    )))
    .bind(space_id)
    .fetch_all(&s.db)
    .await?;
    let mut out = vec![];
    for r in rows {
        if p.role_in(&r.space_id)
            .is_none_or(|role| role < SpaceRole::Editor)
        {
            continue;
        }
        let kind = TrashKind::parse(&r.kind);
        let (file_count, size, playlist_count, schedule_count, thumbnail): Extra = sqlx::query_as(
            "SELECT
               (SELECT COUNT(*) FROM media WHERE trash_id = ?1),
               (SELECT COALESCE(SUM(size), 0) FROM media WHERE trash_id = ?1),
               (SELECT COUNT(DISTINCT pm.playlist_id) FROM playlist_uses pm
                  JOIN media m ON m.id = pm.media_id WHERE m.trash_id = ?1),
               (SELECT COALESCE(json_array_length(data, '$.entries'), 0) FROM trash WHERE id = ?1),
               (SELECT thumbnail_sha256 FROM media WHERE thumbnail_sha256 IS NOT NULL
                  AND (trash_id = ?1 OR id IN (SELECT j.value FROM trash t,
                       json_each(t.data, '$.media') j WHERE t.id = ?1))
                  ORDER BY path LIMIT 1)",
        )
        .bind(&r.id)
        .fetch_one(&s.db)
        .await?;
        out.push(TrashItem {
            purge_at: purge_at(&r.deleted_at),
            id: r.id,
            space_id: r.space_id,
            kind: kind.as_str(),
            name: r.name,
            deleted_at: r.deleted_at,
            deleted_by_name: r.deleted_by_name,
            size,
            file_count,
            playlist_count,
            schedule_count,
            thumbnail_sha256: thumbnail,
        });
    }
    Ok(out)
}

fn purge_at(deleted_at: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(deleted_at)
        .map(|t| {
            (t + chrono::Duration::days(RECENTLY_DELETED_DAYS))
                .to_utc()
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        })
        .unwrap_or_default()
}

/// Links a playlist restore left out because they no longer fit.
#[derive(Serialize, Default)]
pub struct Restored {
    /// Schedule entries that lost a screen or group, or came back not at all.
    pub dropped_schedules: i64,
    /// Screens and groups that no longer get the playlist as background.
    pub dropped_backgrounds: i64,
}

/// Puts an item back.
pub async fn restore_trash(s: &AppState, p: &Principal, id: &str) -> ApiResult<Restored> {
    let row = editable_entry(s, p, id).await?;
    let kind = TrashKind::parse(&row.kind);
    let restored = match kind {
        TrashKind::Playlist => restore_playlist(s, p, &row).await?,
        TrashKind::File | TrashKind::Folder => {
            restore_files(s, p, &row).await?;
            Restored::default()
        }
    };
    audit_content(
        s,
        Some(p),
        "content.restored",
        id,
        kind,
        &row.name,
        &row.space_id,
    )
    .await;
    Ok(restored)
}

/// The folder at `path` in the space, made again where it is gone.
async fn folder_at(conn: &mut SqliteConnection, space_id: &str, path: &str) -> ApiResult<String> {
    let mut parent: Option<String> = None;
    for name in path.split('/').filter(|n| !n.is_empty()) {
        let found: Option<String> = sqlx::query_scalar(
            "SELECT id FROM media_folders WHERE space_id = ? AND parent_id IS ? AND name = ? COLLATE NOCASE",
        )
        .bind(space_id)
        .bind(&parent)
        .bind(name)
        .fetch_optional(&mut *conn)
        .await?;
        parent = Some(match found {
            Some(id) => id,
            None => {
                let id = new_id();
                sqlx::query("INSERT INTO media_folders (id, space_id, parent_id, name, created_at) VALUES (?, ?, ?, ?, ?)")
                    .bind(&id)
                    .bind(space_id)
                    .bind(&parent)
                    .bind(name)
                    .bind(now())
                    .execute(&mut *conn)
                    .await?;
                id
            }
        });
    }
    parent.ok_or_else(not_in_trash)
}

async fn folder_path(conn: &mut SqliteConnection, id: &str) -> ApiResult<String> {
    let path: Option<String> = sqlx::query_scalar(
        "WITH RECURSIVE up(id, parent_id, name, depth) AS (
             SELECT id, parent_id, name, 0 FROM media_folders WHERE id = ?
             UNION ALL SELECT f.id, f.parent_id, f.name, up.depth + 1 FROM media_folders f
                 JOIN up ON f.id = up.parent_id WHERE up.depth < 64)
         SELECT group_concat(name, '/' ORDER BY depth DESC) FROM up",
    )
    .bind(id)
    .fetch_one(conn)
    .await?;
    Ok(path.unwrap_or_default())
}

/// `name`, or `name` with a number before its extension, if the folder already holds that name.
async fn free_name(conn: &mut SqliteConnection, folder: &str, name: &str) -> ApiResult<String> {
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, format!(".{ext}")),
        _ => (name, String::new()),
    };
    let mut candidate = name.to_string();
    let mut n = 1;
    loop {
        let taken: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM media WHERE folder_id = ? AND name = ? COLLATE NOCASE)",
        )
        .bind(folder)
        .bind(&candidate)
        .fetch_one(&mut *conn)
        .await?;
        if !taken {
            return Ok(candidate);
        }
        n += 1;
        let suffix = format!(" {n}{ext}");
        let mut cut = stem.len().min(255usize.saturating_sub(suffix.len()));
        while !stem.is_char_boundary(cut) {
            cut -= 1;
        }
        candidate = format!("{}{suffix}", &stem[..cut]);
    }
}

async fn restore_files(s: &AppState, p: &Principal, row: &TrashRow) -> ApiResult<()> {
    let gate = s.media_gate.lock().await;
    let mut tx = crate::auth::begin_space_edit(s, p, &row.space_id).await?;
    let data: Value = serde_json::from_str(&row.data)?;
    // Empty subfolders come back too.
    for path in data["folders"].as_array().into_iter().flatten() {
        if let Some(path) = path.as_str() {
            folder_at(&mut tx, &row.space_id, path).await?;
        }
    }
    let files: Vec<(String, String, String, Option<String>)> = sqlx::query_as(
        "SELECT id, name, path, (SELECT f.id FROM media_folders f
              WHERE f.id = media.trash_folder_id AND f.space_id = media.space_id)
         FROM media WHERE trash_id = ? ORDER BY path",
    )
    .bind(&row.id)
    .fetch_all(&mut *tx)
    .await?;
    for (id, name, path, folder) in &files {
        let folder = match folder {
            Some(f) => f.clone(),
            None => {
                let dir = path.rsplit_once('/').map(|(d, _)| d);
                // A file always lives in a folder.
                folder_at(&mut tx, &row.space_id, dir.unwrap_or("Restored")).await?
            }
        };
        let name = free_name(&mut tx, &folder, name).await?;
        let path = format!("{}/{name}", folder_path(&mut tx, &folder).await?);
        sqlx::query(
            "UPDATE media SET folder_id = ?, name = ?, path = ?, missing_at = NULL,
                 trash_id = NULL, trash_folder_id = NULL WHERE id = ?",
        )
        .bind(&folder)
        .bind(&name)
        .bind(&path)
        .bind(id)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE notices SET resolved_at = ? WHERE kind = 'media_missing' AND media_id = ? AND resolved_at IS NULL")
            .bind(now())
            .bind(id)
            .execute(&mut *tx)
            .await?;
    }
    remove_entry(&mut tx, &row.id).await?;
    tx.commit().await?;
    drop(gate);
    for (id, ..) in &files {
        bump_playlists_using(s, id).await?;
        bump_soundtracks_using(s, id).await?;
    }
    notify_media_changed(s, &row.space_id, None);
    crate::schedule::notify_screens(s).await;
    Ok(())
}

/// Removes the entry, failing if someone else already restored or removed it.
async fn remove_entry(conn: &mut SqliteConnection, id: &str) -> ApiResult<()> {
    let gone = sqlx::query("DELETE FROM trash WHERE id = ?")
        .bind(id)
        .execute(conn)
        .await?
        .rows_affected();
    (gone == 1).then_some(()).ok_or_else(not_in_trash)
}

/// The screens and groups a restore may link to again: still in the playlist's space, and ones
/// the caller may schedule.
fn linkable(p: &Principal, w: &World, space: &str) -> (Vec<String>, Vec<String>) {
    let screens = w
        .screen_spaces
        .keys()
        .filter(|id| {
            w.screen_in(id, space) && access::require_screen(p, w, id, SpaceRole::Editor).is_ok()
        })
        .cloned()
        .collect();
    let groups = w
        .groups
        .iter()
        .filter(|(id, g)| {
            g.spaces.contains(space) && access::require_group(p, w, id, SpaceRole::Editor).is_ok()
        })
        .map(|(id, _)| id.clone())
        .collect();
    (screens, groups)
}

async fn restore_playlist(s: &AppState, p: &Principal, row: &TrashRow) -> ApiResult<Restored> {
    // Holds screen, group and space membership still between the check and the write.
    let schedule_gate = s.schedule_gate.lock().await;
    let (screens, groups) = linkable(p, &World::load(s).await?, &row.space_id);
    let screens = serde_json::to_string(&screens)?;
    let groups = serde_json::to_string(&groups)?;
    let gate = s.media_gate.lock().await;
    let mut tx = crate::auth::begin_space_edit(s, p, &row.space_id).await?;
    let data: Value = serde_json::from_str(&row.data)?;
    let playlist = data["playlist"]["id"]
        .as_str()
        .ok_or_else(not_in_trash)?
        .to_owned();
    sqlx::query(
        "INSERT INTO playlists (id, space_id, folder_id, name, version, loop, defaults, items, sections, soundtrack, updated_at, updated_by)
         SELECT data ->> '$.playlist.id', space_id,
                (SELECT id FROM media_folders WHERE id = data ->> '$.playlist.folder_id'),
                data ->> '$.playlist.name', (data ->> '$.playlist.version') + 1, data ->> '$.playlist.loop',
                data ->> '$.playlist.defaults', data ->> '$.playlist.items',
                COALESCE(data ->> '$.playlist.sections', '[]'), data ->> '$.playlist.soundtrack',
                data ->> '$.playlist.updated_at', data ->> '$.playlist.updated_by'
         FROM trash WHERE id = ?",
    )
    .bind(&row.id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO playlist_media (playlist_id, media_id)
         SELECT ?1, j.value FROM trash t, json_each(t.data, '$.media') j
         WHERE t.id = ?2 AND j.value IN (SELECT id FROM media)
           AND j.value NOT IN (SELECT value FROM json_each(t.data, '$.design_media'))",
    )
    .bind(&playlist)
    .bind(&row.id)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO playlist_source_media (playlist_id, media_id)
         SELECT ?1, j.value FROM trash t, json_each(t.data, '$.design_media') j
         WHERE t.id = ?2 AND j.value IN (SELECT id FROM media)",
    )
    .bind(&playlist)
    .bind(&row.id)
    .execute(&mut *tx)
    .await?;
    drop_dead_cues(&mut tx, &playlist).await?;
    let dropped_schedules: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM trash t, json_each(t.data, '$.entries') e WHERE t.id = ?1
           AND (EXISTS (SELECT 1 FROM json_each(e.value ->> '$.screen_ids')
                   WHERE value NOT IN (SELECT value FROM json_each(?2)))
             OR EXISTS (SELECT 1 FROM json_each(e.value ->> '$.group_ids')
                   WHERE value NOT IN (SELECT value FROM json_each(?3))))",
    )
    .bind(&row.id)
    .bind(&screens)
    .bind(&groups)
    .fetch_one(&mut *tx)
    .await?;
    let dropped_backgrounds: i64 = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM trash t, json_each(t.data, '$.screens') j
                   WHERE t.id = ?1 AND j.value NOT IN (SELECT value FROM json_each(?2)))
              + (SELECT COUNT(*) FROM trash t, json_each(t.data, '$.groups') j
                   WHERE t.id = ?1 AND j.value ->> '$.id' NOT IN (SELECT value FROM json_each(?3)))",
    )
    .bind(&row.id)
    .bind(&screens)
    .bind(&groups)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(
        "WITH e AS (SELECT j.value AS v FROM trash t, json_each(t.data, '$.entries') j WHERE t.id = ?2),
         kept AS (SELECT v,
             (SELECT json_group_array(value) FROM json_each(v ->> '$.screen_ids')
                WHERE value IN (SELECT value FROM json_each(?3))) AS screen_ids,
             (SELECT json_group_array(value) FROM json_each(v ->> '$.group_ids')
                WHERE value IN (SELECT value FROM json_each(?4))) AS group_ids
             FROM e)
         INSERT INTO schedule_entries (id, playlist_id, title, screen_ids, group_ids, skip_screen_ids,
             kind, enabled, days, start_time, end_time, starts_on, ends_on, skip_dates, starts_at,
             ends_at, created_at, updated_at, created_by)
         SELECT v ->> '$.id', ?1, v ->> '$.title', screen_ids, group_ids, v ->> '$.skip_screen_ids',
             v ->> '$.kind', v ->> '$.enabled', v ->> '$.days', v ->> '$.start_time',
             v ->> '$.end_time', v ->> '$.starts_on', v ->> '$.ends_on', v ->> '$.skip_dates',
             v ->> '$.starts_at', v ->> '$.ends_at', v ->> '$.created_at', v ->> '$.updated_at',
             v ->> '$.created_by'
         FROM kept WHERE json_array_length(screen_ids) > 0 OR json_array_length(group_ids) > 0",
    )
    .bind(&playlist)
    .bind(&row.id)
    .bind(&screens)
    .bind(&groups)
    .execute(&mut *tx)
    .await?;
    // Backgrounds, where nothing else took its place.
    sqlx::query(
        "UPDATE screens SET fallback_playlist_id = ?1 WHERE fallback_playlist_id IS NULL
           AND id IN (SELECT j.value FROM trash t, json_each(t.data, '$.screens') j WHERE t.id = ?2)
           AND id IN (SELECT value FROM json_each(?3))",
    )
    .bind(&playlist)
    .bind(&row.id)
    .bind(&screens)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE screen_groups SET fallback_playlist_id = ?1,
             fallback_skip_screen_ids = g.value ->> '$.skip', fallback_set_at = g.value ->> '$.set_at'
         FROM (SELECT j.value FROM trash t, json_each(t.data, '$.groups') j WHERE t.id = ?2) AS g
         WHERE screen_groups.id = g.value ->> '$.id' AND screen_groups.fallback_playlist_id IS NULL
           AND screen_groups.id IN (SELECT value FROM json_each(?3))",
    )
    .bind(&playlist)
    .bind(&row.id)
    .bind(&groups)
    .execute(&mut *tx)
    .await?;
    remove_entry(&mut tx, &row.id).await?;
    tx.commit().await?;
    drop(gate);
    drop(schedule_gate);
    crate::schedule::refresh_clashes(s, Some(p)).await?;
    crate::schedule::notify_screens(s).await;
    crate::schedule::broadcast_changed(s);
    Ok(Restored {
        dropped_schedules,
        dropped_backgrounds,
    })
}

/// Removes cues for soundtracks deleted since, and records the ones left.
async fn drop_dead_cues(conn: &mut SqliteConnection, playlist: &str) -> ApiResult<()> {
    let row: PlaylistRow = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {PLAYLIST_COLUMNS} FROM playlists WHERE id = ?"
    )))
    .bind(playlist)
    .fetch_one(&mut *conn)
    .await?;
    let mut pl = row.into_playlist()?;
    let live: HashSet<String> = sqlx::query_scalar("SELECT id FROM soundtracks")
        .fetch_all(&mut *conn)
        .await?
        .into_iter()
        .collect();
    let mut used = HashSet::new();
    let mut keep = |cue: &mut Option<crate::models::SoundtrackCue>| {
        if let Some(id) = cue.as_ref().and_then(|c| c.soundtrack_id) {
            if live.contains(&id.to_string()) {
                used.insert(id.to_string());
            } else {
                *cue = None;
            }
        }
    };
    keep(&mut pl.soundtrack);
    pl.items.iter_mut().for_each(|i| keep(&mut i.soundtrack));
    let soundtrack = pl
        .soundtrack
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    sqlx::query("UPDATE playlists SET items = ?, soundtrack = ? WHERE id = ?")
        .bind(serde_json::to_string(&pl.items)?)
        .bind(soundtrack)
        .bind(playlist)
        .execute(&mut *conn)
        .await?;
    for id in used {
        sqlx::query("INSERT INTO playlist_soundtracks (playlist_id, soundtrack_id) VALUES (?, ?)")
            .bind(playlist)
            .bind(id)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// Removes an item for good: its bytes go, and playlists still naming a file keep it as missing.
async fn purge_entry(s: &AppState, row: &TrashRow) -> ApiResult<()> {
    {
        let _gate = s.media_gate.lock().await;
        let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
        let files: Vec<(String, String)> =
            sqlx::query_as("SELECT id, object_key FROM media WHERE trash_id = ?")
                .bind(&row.id)
                .fetch_all(&mut *tx)
                .await?;
        sqlx::query(
            "UPDATE media SET trash_id = NULL, trash_folder_id = NULL, missing_at = ? WHERE trash_id = ?",
        )
        .bind(now())
        .bind(&row.id)
        .execute(&mut *tx)
        .await?;
        remove_entry(&mut tx, &row.id).await?;
        tx.commit().await?;
        for (id, key) in files {
            // A failed delete stays tombstoned, and the sweep tries again.
            if let Err(e) = release_object(s, &key, &id).await {
                tracing::warn!("deleting purged object {key}: {}", e.message);
            }
        }
    }
    sweep_missing(s).await
}

/// Delete Now.
pub async fn purge_trash(s: &AppState, p: &Principal, id: &str) -> ApiResult<()> {
    let row = editable_entry(s, p, id).await?;
    drop(crate::auth::begin_space_edit(s, p, &row.space_id).await?);
    purge_entry(s, &row).await?;
    let kind = TrashKind::parse(&row.kind);
    audit_content(
        s,
        Some(p),
        "content.purged",
        id,
        kind,
        &row.name,
        &row.space_id,
    )
    .await;
    Ok(())
}

/// Removes each item; one that fails is logged and left for the next try.
async fn purge_rows(s: &AppState, p: Option<&Principal>, rows: Vec<TrashRow>) {
    for row in rows {
        if let Err(e) = purge_entry(s, &row).await {
            tracing::warn!("purging Recently Deleted item {}: {}", row.id, e.message);
            continue;
        }
        let kind = TrashKind::parse(&row.kind);
        audit_content(
            s,
            p,
            "content.purged",
            &row.id,
            kind,
            &row.name,
            &row.space_id,
        )
        .await;
    }
}

/// A space's Recently Deleted, removed with the space; release it after the commit.
pub struct DroppedTrash {
    rows: Vec<TrashRow>,
    /// Object key, file id and thumbnail of each file whose record went.
    files: Vec<(String, String, Option<String>)>,
}

/// Runs in the transaction that removes the space, so a delete that fails keeps everything.
/// The space holds no playlists or soundtracks by then.
pub async fn drop_space_trash(
    conn: &mut SqliteConnection,
    space_id: &str,
) -> ApiResult<DroppedTrash> {
    let rows: Vec<TrashRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {TRASH_COLUMNS} FROM trash WHERE space_id = ?"
    )))
    .bind(space_id)
    .fetch_all(&mut *conn)
    .await?;
    let files = sqlx::query_as(
        "DELETE FROM media WHERE space_id = ? AND (trash_id IS NOT NULL OR missing_at IS NOT NULL)
           AND id NOT IN (SELECT media_id FROM playlist_uses)
           AND id NOT IN (SELECT media_id FROM soundtrack_media)
           AND id NOT IN (SELECT media_id FROM template_media)
         RETURNING object_key, id, thumbnail_sha256",
    )
    .bind(space_id)
    .fetch_all(&mut *conn)
    .await?;
    let at = crate::util::now();
    for (_, id, _) in &files {
        sqlx::query(
            "UPDATE notices SET resolved_at = ?
             WHERE kind = 'media_missing' AND media_id = ? AND resolved_at IS NULL",
        )
        .bind(&at)
        .bind(id)
        .execute(&mut *conn)
        .await?;
    }
    sqlx::query("DELETE FROM trash WHERE space_id = ?")
        .bind(space_id)
        .execute(conn)
        .await?;
    Ok(DroppedTrash { rows, files })
}

/// Deletes the bytes and records the purge.
pub async fn release_dropped_trash(s: &AppState, p: &Principal, dropped: DroppedTrash) {
    {
        let _gate = s.media_gate.lock().await;
        for (key, id, _) in &dropped.files {
            if let Err(e) = release_object(s, key, id).await {
                tracing::warn!("deleting purged object {key}: {}", e.message);
            }
        }
    }
    for thumb in dropped.files.iter().filter_map(|f| f.2.as_deref()) {
        if let Err(e) = remove_unreferenced_bucket_blob(s, thumb).await {
            tracing::warn!("deleting purged thumbnail: {}", e.message);
        }
    }
    for row in dropped.rows {
        let kind = TrashKind::parse(&row.kind);
        audit_content(
            s,
            Some(p),
            "content.purged",
            &row.id,
            kind,
            &row.name,
            &row.space_id,
        )
        .await;
    }
}

/// Removes what has been in Recently Deleted for `RECENTLY_DELETED_DAYS`.
pub async fn purge_expired_trash(s: &AppState, at: chrono::DateTime<chrono::Utc>) {
    let cutoff = (at - chrono::Duration::days(RECENTLY_DELETED_DAYS))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let rows = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {TRASH_COLUMNS} FROM trash WHERE deleted_at <= ?"
    )))
    .bind(cutoff)
    .fetch_all(&s.db)
    .await;
    match rows {
        Ok(rows) => purge_rows(s, None, rows).await,
        Err(e) => tracing::warn!("purging Recently Deleted: {e}"),
    }
}
