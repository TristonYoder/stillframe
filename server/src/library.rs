//! Libraries, the media folder tree, who reaches which folder, and missing media.

use std::collections::{HashMap, HashSet};

use serde_json::json;
use sqlx::FromRow;

use crate::{
    auth::Principal,
    error::{ApiError, ApiResult},
    models::{Media, MEDIA_COLUMNS},
    notices,
    reach::World,
    state::AppState,
    storage::{S3Settings, S3},
    util::now,
};

/// The library that always exists.
pub const DEFAULT_LIBRARY: &str = "managed";

#[derive(FromRow, Clone)]
pub struct LibraryRow {
    pub id: String,
    pub name: String,
    /// The library's own S3 settings and secret; both absent when it uses default storage.
    pub s3: Option<String>,
    pub s3_secret: Option<String>,
    pub quota_bytes: Option<i64>,
    pub position: i64,
    pub created_at: String,
}

pub const LIBRARY_COLUMNS: &str = "id, name, s3, s3_secret, quota_bytes, position, created_at";

impl LibraryRow {
    /// Whether this library's storage comes from configuration.
    pub fn uses_default_storage(&self) -> bool {
        self.s3.is_none()
    }

    /// The library's own S3 settings, as stored.
    pub fn own_s3(&self) -> Option<S3Settings> {
        self.s3
            .as_deref()
            .and_then(|t| serde_json::from_str(t).ok())
    }

    /// Settings and secret in effect now; None when the library uses default storage and none is configured.
    pub fn s3_config(&self, s: &AppState) -> Option<(S3Settings, String)> {
        if self.uses_default_storage() {
            s.cfg
                .default_storage
                .as_ref()
                .map(|d| d.for_library(&self.id))
        } else {
            Some((self.own_s3()?, self.s3_secret.clone().unwrap_or_default()))
        }
    }

    /// The library's bucket, if it has one.
    pub fn bucket(&self, s: &AppState) -> ApiResult<Option<S3>> {
        self.s3_config(s)
            .map(|(cfg, secret)| S3::new(&cfg, &secret))
            .transpose()
    }

    /// The library's bucket, or `storage_not_configured`.
    pub fn storage(&self, s: &AppState) -> ApiResult<S3> {
        self.bucket(s)?.ok_or_else(storage_not_configured)
    }
}

pub fn storage_not_configured() -> ApiError {
    ApiError::unprocessable("storage_not_configured", "no storage is configured")
}

pub async fn library(s: &AppState, id: &str) -> ApiResult<LibraryRow> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {LIBRARY_COLUMNS} FROM libraries WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(&s.db)
    .await?
    .ok_or_else(ApiError::not_found)
}

pub async fn used_bytes(s: &AppState, library_id: &str) -> ApiResult<i64> {
    let (n,): (Option<i64>,) =
        sqlx::query_as("SELECT SUM(size) FROM media WHERE library_id = ? AND missing_at IS NULL")
            .bind(library_id)
            .fetch_one(&s.db)
            .await?;
    Ok(n.unwrap_or(0))
}

/// Space left under the quota; None = unlimited.
pub async fn free_bytes(s: &AppState, lib: &LibraryRow) -> ApiResult<Option<i64>> {
    Ok(match lib.quota_bytes {
        Some(q) => Some((q - used_bytes(s, &lib.id).await?).max(0)),
        None => None,
    })
}

pub fn insufficient(free: i64) -> ApiError {
    let mut e = ApiError::new(
        axum::http::StatusCode::INSUFFICIENT_STORAGE,
        "insufficient_storage",
        "not enough space in the library",
    )
    .with("free_bytes", free);
    e.extra = Some(json!({ "free_bytes": free }));
    e
}

pub async fn ensure_space(s: &AppState, lib: &LibraryRow, size: i64) -> ApiResult<()> {
    match free_bytes(s, lib).await? {
        Some(free) if free < size => Err(insufficient(free)),
        _ => Ok(()),
    }
}

/// Bytes signed for but not registered yet, other than a single-PUT target at `exclude_path` that is being reissued.
pub async fn pending_bytes(
    s: &AppState,
    library_id: &str,
    exclude_path: Option<&str>,
) -> ApiResult<i64> {
    let (n,): (Option<i64>,) = match exclude_path {
        Some(path) => sqlx::query_as(
            "SELECT COALESCE((SELECT SUM(size) FROM media_upload_targets WHERE library_id = ? AND path != ?), 0)
                  + COALESCE((SELECT SUM(size) FROM media_uploads WHERE library_id = ?), 0)",
        )
        .bind(library_id)
        .bind(path)
        .bind(library_id)
        .fetch_one(&s.db)
        .await?,
        None => sqlx::query_as(
            "SELECT COALESCE((SELECT SUM(size) FROM media_upload_targets WHERE library_id = ?), 0)
                  + COALESCE((SELECT SUM(size) FROM media_uploads WHERE library_id = ?), 0)",
        )
        .bind(library_id)
        .bind(library_id)
        .fetch_one(&s.db)
        .await?,
    };
    Ok(n.unwrap_or(0))
}

/// Space left for a new upload, after used bytes and outstanding signed uploads.
pub async fn ensure_space_for_upload(
    s: &AppState,
    lib: &LibraryRow,
    size: i64,
    exclude_path: Option<&str>,
) -> ApiResult<()> {
    match lib.quota_bytes {
        Some(q) => {
            let used = used_bytes(s, &lib.id).await?;
            let pending = pending_bytes(s, &lib.id, exclude_path).await?;
            let free = (q - used - pending).max(0);
            if free < size {
                Err(insufficient(free))
            } else {
                Ok(())
            }
        }
        None => Ok(()),
    }
}

/// File and folder names: one path component, not hidden, no separators.
pub fn check_name(name: &str) -> ApiResult<String> {
    let n = name.trim();
    if n.is_empty() || n.len() > 255 || n.starts_with('.') || n.contains(['/', '\\', '\0']) {
        return Err(ApiError::bad_request(
            "names can't be empty, start with a dot, or contain / or \\",
        )
        .because("name_invalid"));
    }
    Ok(n.to_string())
}

#[derive(FromRow, Clone)]
pub struct FolderRow {
    pub id: String,
    pub library_id: String,
    pub parent_id: Option<String>,
    pub name: String,
    pub created_at: String,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Access {
    None,
    View,
    Edit,
}

impl Access {
    pub fn as_str(self) -> &'static str {
        match self {
            Access::None => "none",
            Access::View => "view",
            Access::Edit => "edit",
        }
    }
}

/// A snapshot of every folder and of which teams each library lists. A team reaches a folder when its library lists it.
#[derive(Default)]
pub struct Tree {
    pub folders: HashMap<String, FolderRow>,
    pub library_teams: HashMap<String, HashSet<String>>,
}

impl Tree {
    pub async fn load(s: &AppState) -> ApiResult<Tree> {
        let mut t = Tree::default();
        let rows: Vec<FolderRow> =
            sqlx::query_as("SELECT id, library_id, parent_id, name, created_at FROM media_folders")
                .fetch_all(&s.db)
                .await?;
        t.folders = rows.into_iter().map(|f| (f.id.clone(), f)).collect();
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT library_id, team_id FROM library_teams")
                .fetch_all(&s.db)
                .await?;
        for (lib, team) in rows {
            t.library_teams.entry(lib).or_default().insert(team);
        }
        Ok(t)
    }

    pub fn get(&self, id: &str) -> ApiResult<&FolderRow> {
        self.folders.get(id).ok_or_else(ApiError::not_found)
    }

    /// Ancestors, nearest first (not including `id`).
    pub fn ancestors(&self, id: &str) -> Vec<&FolderRow> {
        let mut out = vec![];
        let mut cur = self.folders.get(id).and_then(|f| f.parent_id.as_deref());
        while let Some(pid) = cur {
            let Some(f) = self.folders.get(pid) else {
                break;
            };
            if out.len() > 256 {
                break;
            }
            out.push(f);
            cur = f.parent_id.as_deref();
        }
        out
    }

    pub fn path(&self, id: &str) -> String {
        let Some(f) = self.folders.get(id) else {
            return String::new();
        };
        let mut parts: Vec<&str> = self.ancestors(id).iter().map(|a| a.name.as_str()).collect();
        parts.reverse();
        parts.push(&f.name);
        parts.join("/")
    }

    /// `id` and every folder under it.
    pub fn subtree(&self, id: &str) -> Vec<String> {
        let mut out = vec![id.to_string()];
        let mut i = 0;
        while i < out.len() {
            let cur = out[i].clone();
            out.extend(
                self.folders
                    .values()
                    .filter(|f| f.parent_id.as_deref() == Some(&cur))
                    .map(|f| f.id.clone()),
            );
            i += 1;
        }
        out
    }

    /// Teams a library lists.
    pub fn teams_of_library(&self, library: &str) -> HashSet<String> {
        self.library_teams.get(library).cloned().unwrap_or_default()
    }
}

pub async fn fetch_media(s: &AppState, id: &str) -> ApiResult<Media> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {MEDIA_COLUMNS} FROM media WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(&s.db)
    .await?
    .ok_or_else(ApiError::not_found)
}

/// Media ids used by playlists of the given teams.
pub async fn used_by_teams(s: &AppState, teams: &[String]) -> ApiResult<HashSet<String>> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT DISTINCT pm.media_id FROM playlist_media pm JOIN playlists pl ON pl.id = pm.playlist_id
         WHERE pl.id IN (SELECT playlist_id FROM playlist_teams WHERE team_id IN (SELECT value FROM json_each(?)))",
    )
    .bind(serde_json::to_string(teams)?)
    .fetch_all(&s.db)
    .await?;
    Ok(rows.into_iter().map(|(m,)| m).collect())
}

/// What `p` may do with `m`, or None if it's not visible to them.
pub async fn media_access(
    s: &AppState,
    p: &Principal,
    w: &World,
    tree: &Tree,
    m: &Media,
) -> ApiResult<Option<&'static str>> {
    if let Some(f) = &m.folder_id {
        match crate::access::folder_access(p, w, tree, f) {
            Access::Edit => return Ok(Some("edit")),
            Access::View => return Ok(Some("view")),
            Access::None => {}
        }
    }
    if p.server_admin {
        return Ok(Some(if m.missing_at.is_some() {
            "playlist"
        } else {
            "edit"
        }));
    }
    let teams: Vec<String> = p.memberships.iter().map(|m| m.team_id.clone()).collect();
    Ok(used_by_teams(s, &teams)
        .await?
        .contains(&m.id)
        .then_some("playlist"))
}

/// Whether `p` may fetch the bytes of `sha`. Written as one query because it runs on every file request.
///
/// People and keys: the file or thumbnail of media `media_access` gives them anything on, or any floor plan
/// image. Devices: the file or thumbnail of media in a playlist available (`access::playlist_available`) on a
/// screen whose manifest they may read: their own, or one they hold a control or confidence job on.
pub async fn blob_readable(s: &AppState, p: &Principal, sha: &str) -> ApiResult<bool> {
    if p.server_admin {
        return Ok(true);
    }
    // One index lookup per column, rather than an OR across both.
    const MEDIA_WITH_SHA: &str = "SELECT id FROM media WHERE sha256 = ?1
         UNION ALL SELECT id FROM media WHERE thumbnail_sha256 = ?1";
    let (sql, who) = if p.is_device() {
        let sql = format!(
            "SELECT EXISTS (
                SELECT 1 FROM playlist_media pm
                JOIN playlist_content_groups pg ON pg.playlist_id = pm.playlist_id
                JOIN screen_content_groups sg ON sg.content_group_id = pg.content_group_id
                WHERE pm.media_id IN ({MEDIA_WITH_SHA})
                  AND sg.screen_id IN (
                    SELECT id FROM screens WHERE node_id = ?2
                    UNION ALL SELECT screen_id FROM assignments WHERE node_id = ?2 AND job IN ('control', 'confidence')))"
        );
        (sql, p.node_id.clone().unwrap_or_default())
    } else {
        // The two EXISTS under `media` are `folder_access` (the library lists a team) and `used_by_teams`.
        let sql = format!(
            "SELECT EXISTS (SELECT 1 FROM floor_plans WHERE image_sha256 = ?1)
             OR EXISTS (SELECT 1 FROM settings WHERE key = 'org_image' AND value = ?1)
             OR EXISTS (
                SELECT 1 FROM media m WHERE m.id IN ({MEDIA_WITH_SHA}) AND (
                    EXISTS (SELECT 1 FROM media_folders f JOIN library_teams lt ON lt.library_id = f.library_id
                            WHERE f.id = m.folder_id AND lt.team_id IN (SELECT value FROM json_each(?2)))
                    OR EXISTS (SELECT 1 FROM playlist_media pm JOIN playlist_teams pt ON pt.playlist_id = pm.playlist_id
                               WHERE pm.media_id = m.id AND pt.team_id IN (SELECT value FROM json_each(?2)))))"
        );
        let teams: Vec<&str> = p.memberships.iter().map(|m| m.team_id.as_str()).collect();
        (sql, serde_json::to_string(&teams)?)
    };
    let (found,): (bool,) = sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(sha)
        .bind(who)
        .fetch_one(&s.db)
        .await?;
    Ok(found)
}

/// Key of a thumbnail or floor plan image inside a library's bucket.
pub fn bucket_blob_key(sha: &str) -> String {
    format!(".stillframe/blobs/{sha}")
}

/// The bucket-blob rows for `sha`, oldest first.
pub async fn bucket_blob_rows(s: &AppState, sha: &str) -> ApiResult<Vec<(String, i64)>> {
    Ok(sqlx::query_as(
        "SELECT library_id, size FROM bucket_blobs WHERE sha256 = ? ORDER BY created_at, library_id",
    )
    .bind(sha)
    .fetch_all(&s.db)
    .await?)
}

/// Whether a bucket-blob row has its object in the bucket at the recorded size.
pub async fn bucket_blob_valid(s: &AppState, sha: &str) -> ApiResult<bool> {
    for (lib_id, size) in bucket_blob_rows(s, sha).await? {
        let Ok(lib) = library(s, &lib_id).await else {
            continue;
        };
        let Some(b) = lib.bucket(s)? else {
            continue;
        };
        if b.head(&bucket_blob_key(sha))
            .await?
            .is_some_and(|(actual, _)| actual == size)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

async fn forget_bucket_blob(s: &AppState, sha: &str, library_id: &str) -> ApiResult<()> {
    sqlx::query("DELETE FROM bucket_blobs WHERE sha256 = ? AND library_id = ?")
        .bind(sha)
        .bind(library_id)
        .execute(&s.db)
        .await?;
    Ok(())
}

/// Deletes the bucket object and row for every library holding `sha`.
async fn delete_bucket_blobs(s: &AppState, sha: &str) -> ApiResult<()> {
    for (lib_id, _) in bucket_blob_rows(s, sha).await? {
        let key = bucket_blob_key(sha);
        let result = async { library(s, &lib_id).await?.storage(s)?.delete(&key).await }.await;
        if let Err(e) = result {
            tracing::warn!("deleting bucket blob {sha} from {lib_id}: {}", e.message);
            continue;
        }
        forget_bucket_blob(s, sha, &lib_id).await?;
    }
    Ok(())
}

/// Deletes a thumbnail, floor plan image or org picture once nothing refers to its sha any more.
pub async fn gc_blob(s: &AppState, sha: &str) -> ApiResult<()> {
    let (n,): (i64,) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM media WHERE thumbnail_sha256 = ?1)
              + (SELECT COUNT(*) FROM floor_plans WHERE image_sha256 = ?1)
              + (SELECT COUNT(*) FROM settings WHERE key = 'org_image' AND value = ?1)",
    )
    .bind(sha)
    .fetch_one(&s.db)
    .await?;
    if n == 0 {
        delete_bucket_blobs(s, sha).await?;
    }
    Ok(())
}

/// Removes bucket-blob rows older than 24 hours that no thumbnail or floor plan refers to.
pub async fn sweep_bucket_blobs_once(s: &AppState) {
    let cutoff = (chrono::Utc::now() - chrono::Duration::hours(24))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let stale: Vec<(String, String)> = match sqlx::query_as(
        "SELECT b.sha256, b.library_id FROM bucket_blobs b
         WHERE b.created_at < ?
           AND NOT EXISTS (SELECT 1 FROM media m WHERE m.thumbnail_sha256 = b.sha256)
           AND NOT EXISTS (SELECT 1 FROM floor_plans f WHERE f.image_sha256 = b.sha256)
           AND NOT EXISTS (SELECT 1 FROM settings WHERE key = 'org_image' AND value = b.sha256)",
    )
    .bind(&cutoff)
    .fetch_all(&s.db)
    .await
    {
        Ok(rows) => rows,
        Err(_) => return,
    };
    for (sha, lib_id) in stale {
        let key = bucket_blob_key(&sha);
        let result = async { library(s, &lib_id).await?.storage(s)?.delete(&key).await }.await;
        if let Err(e) = result {
            tracing::warn!(
                "deleting stale bucket blob {sha} from {lib_id}: {}",
                e.message
            );
            continue;
        }
        let _ = forget_bucket_blob(s, &sha, &lib_id).await;
    }
}

/// Removes a file's bytes and then its record, or marks it missing when playlists use it.
pub async fn delete_media(s: &AppState, p: &Principal, m: &Media) -> ApiResult<()> {
    if m.missing_at.is_none() {
        let lib = library(s, &m.library_id).await?;
        lib.storage(s)?.delete(&m.path).await?;
    }
    let users: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT pl.id, pl.home_team_id, pl.updated_by FROM playlist_media pm JOIN playlists pl ON pl.id = pm.playlist_id WHERE pm.media_id = ?",
    )
    .bind(&m.id)
    .fetch_all(&s.db)
    .await?;
    if users.is_empty() {
        sqlx::query("DELETE FROM media WHERE id = ?")
            .bind(&m.id)
            .execute(&s.db)
            .await?;
        if let Some(t) = &m.thumbnail_sha256 {
            gc_blob(s, t).await?;
        }
    } else if m.missing_at.is_none() {
        sqlx::query("UPDATE media SET missing_at = ?, folder_id = NULL WHERE id = ?")
            .bind(now())
            .bind(&m.id)
            .execute(&s.db)
            .await?;
        let playlist_ids: Vec<&String> = users.iter().map(|u| &u.0).collect();
        let mut subs: Vec<&str> = users
            .iter()
            .filter_map(|u| u.2.as_deref())
            .filter(|u| *u != p.subject)
            .collect();
        subs.sort();
        subs.dedup();
        for sub in subs {
            notices::create_media(
                s,
                sub,
                &m.id,
                json!({
                    "media_id": m.id, "name": m.name, "path": m.path, "playlist_ids": playlist_ids,
                    "deleted_by": p.display_name.clone().unwrap_or_else(|| p.subject.clone()),
                }),
            )
            .await?;
        }
        for (pl, team, _) in &users {
            let (version,): (i64,) = sqlx::query_as(
                "UPDATE playlists SET version = version + 1 WHERE id = ? RETURNING version",
            )
            .bind(pl)
            .fetch_one(&s.db)
            .await?;
            s.notify_screens_for_playlist(pl, version).await;
            s.hub.broadcast_team(
                team,
                &json!({ "type": "schedule_changed", "team_id": team }),
            );
        }
    }
    Ok(())
}

/// Bumps every playlist using `media_id` so screens refetch their manifests.
pub async fn bump_playlists_using(s: &AppState, media_id: &str) -> ApiResult<()> {
    let users: Vec<(String,)> = sqlx::query_as(
        "SELECT DISTINCT pm.playlist_id FROM playlist_media pm WHERE pm.media_id = ?",
    )
    .bind(media_id)
    .fetch_all(&s.db)
    .await?;
    for (pl,) in &users {
        let (version,): (i64,) = sqlx::query_as(
            "UPDATE playlists SET version = version + 1 WHERE id = ? RETURNING version",
        )
        .bind(pl)
        .fetch_one(&s.db)
        .await?;
        s.notify_screens_for_playlist(pl, version).await;
        let teams: Vec<(String,)> =
            sqlx::query_as("SELECT team_id FROM playlist_teams WHERE playlist_id = ?")
                .bind(pl)
                .fetch_all(&s.db)
                .await?;
        for (team,) in &teams {
            s.hub.broadcast_team(
                team,
                &json!({ "type": "schedule_changed", "team_id": team }),
            );
        }
    }
    Ok(())
}

/// Drops missing files no playlist uses any more, and resolves their notices.
pub async fn sweep_missing(s: &AppState) -> ApiResult<()> {
    let gone: Vec<(String, Option<String>)> = sqlx::query_as(
        "DELETE FROM media WHERE missing_at IS NOT NULL AND id NOT IN (SELECT media_id FROM playlist_media)
         RETURNING id, thumbnail_sha256",
    )
    .fetch_all(&s.db)
    .await?;
    for (id, thumb) in gone {
        sqlx::query("UPDATE notices SET resolved_at = ? WHERE kind = 'media_missing' AND media_id = ? AND resolved_at IS NULL")
            .bind(now())
            .bind(&id)
            .execute(&s.db)
            .await?;
        if let Some(t) = thumb {
            gc_blob(s, &t).await?;
        }
    }
    Ok(())
}

pub fn changed(s: &AppState, folder_id: Option<&str>) {
    let mut msg = json!({ "type": "media_changed" });
    if let Some(f) = folder_id {
        msg["folder_id"] = json!(f);
    }
    s.hub.broadcast_all(&msg);
}

/// Playlists using any of `media_ids`, for the delete confirmation.
pub async fn usage(
    s: &AppState,
    p: &Principal,
    media_ids: &[String],
) -> ApiResult<serde_json::Value> {
    let rows: Vec<(String, String, String, String, String)> = sqlx::query_as(
        "SELECT pl.id, pl.name, pl.home_team_id, t.name, pm.media_id FROM playlist_media pm
         JOIN playlists pl ON pl.id = pm.playlist_id JOIN teams t ON t.id = pl.home_team_id
         WHERE pm.media_id IN (SELECT value FROM json_each(?))",
    )
    .bind(serde_json::to_string(media_ids)?)
    .fetch_all(&s.db)
    .await?;
    let ids: HashSet<String> = media_ids.iter().cloned().collect();
    let mut by_playlist: HashMap<String, (String, String, String, i64)> = HashMap::new();
    let mut items_json: HashMap<String, String> = HashMap::new();
    for (id, name, team, team_name, _) in &rows {
        by_playlist
            .entry(id.clone())
            .or_insert((name.clone(), team.clone(), team_name.clone(), 0));
        if !items_json.contains_key(id) {
            let (items, beds): (String, String) =
                sqlx::query_as("SELECT items, beds FROM playlists WHERE id = ?")
                    .bind(id)
                    .fetch_one(&s.db)
                    .await?;
            items_json.insert(id.clone(), format!("{items}\n{beds}"));
        }
    }
    let members: HashMap<String, bool> = by_playlist
        .iter()
        .map(|(id, (_, team, _, _))| (id.clone(), p.can_view(team)))
        .collect();
    let count = media_ids.len();
    // Counting tokens in every playlist body is CPU-bound; the rows are owned, so run it on a blocking thread.
    Ok(tokio::task::spawn_blocking(move || {
        for (id, entry) in by_playlist.iter_mut() {
            let text = &items_json[id];
            // One pass over the text: every UUID-shaped token that is one of the media ids counts once. (Counting each id's
            // occurrences separately is O(media x text), and one request could burn many seconds of CPU.)
            entry.3 = text.split(|c: char| !(c.is_ascii_hexdigit() || c == '-')).filter(|t| t.len() == 36 && ids.contains(*t)).count() as i64;
        }
        let mut list: Vec<serde_json::Value> = by_playlist
            .into_iter()
            .map(|(id, (name, team, team_name, items))| {
                json!({ "id": id, "name": name, "team_id": team, "team_name": team_name, "items": items, "member": members[&id] })
            })
            .collect();
        list.sort_by(|a, b| {
            (a["team_name"].as_str(), a["name"].as_str()).cmp(&(b["team_name"].as_str(), b["name"].as_str()))
        });
        json!({ "media_count": count, "playlists": list })
    })
    .await
    .map_err(ApiError::internal)?)
}
