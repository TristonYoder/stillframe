//! Spaces' storage: the media folder tree, quota, bucket objects and who may fetch them, and missing media.

use std::collections::{HashMap, HashSet};

use serde_json::json;
use sqlx::FromRow;

use crate::{
    auth::Principal,
    error::{ApiError, ApiResult},
    models::{Media, MEDIA_COLUMNS},
    notices,
    state::AppState,
    util::{new_id, now},
};

#[derive(FromRow, Clone)]
pub struct SpaceRow {
    pub id: String,
    pub name: String,
    pub everyone: bool,
    /// JSON list of sign-in group bindings.
    pub oidc_bindings: String,
    pub quota_bytes: Option<i64>,
    pub position: i64,
    pub created_at: String,
    /// Bucket blobs: a transparent PNG for dark themes and one for light themes.
    pub logo_light_sha256: Option<String>,
    pub logo_dark_sha256: Option<String>,
    /// The space's own guest-remote override; None means the org default applies.
    pub guest_remote_enabled: Option<bool>,
    pub guest_remote_duration_minutes: Option<i64>,
    /// The theme of this space's screens; None means the org's.
    pub theme: Option<String>,
}

pub const SPACE_COLUMNS: &str = "id, name, everyone, oidc_bindings, quota_bytes, position, created_at, logo_light_sha256, logo_dark_sha256, guest_remote_enabled, guest_remote_duration_minutes, theme";

pub fn storage_not_configured() -> ApiError {
    ApiError::unprocessable("storage_not_configured", "no storage is configured")
}

pub async fn space(s: &AppState, id: &str) -> ApiResult<SpaceRow> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {SPACE_COLUMNS} FROM spaces WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(&s.db)
    .await?
    .ok_or_else(ApiError::not_found)
}

/// A new key for one upload or copy of `name` in a space. Random, so two uploads never write the same object.
pub fn new_object_key(space_id: &str, name: &str) -> String {
    format!("spaces/{space_id}/{}/{name}", new_id())
}

/// Bytes a space's files take. Rows sharing an object count once.
pub async fn used_bytes(s: &AppState, space_id: &str) -> ApiResult<i64> {
    let (n,): (Option<i64>,) = sqlx::query_as(
        "SELECT SUM(size) FROM (SELECT MAX(size) AS size FROM media WHERE space_id = ? AND missing_at IS NULL
         GROUP BY object_key)",
    )
    .bind(space_id)
    .fetch_one(&s.db)
    .await?;
    Ok(n.unwrap_or(0))
}

/// Whether the space already holds a file with this object.
pub async fn space_holds_object(s: &AppState, space_id: &str, object_key: &str) -> ApiResult<bool> {
    let (found,): (bool,) = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM media WHERE space_id = ? AND object_key = ? AND missing_at IS NULL)",
    )
    .bind(space_id)
    .bind(object_key)
    .fetch_one(&s.db)
    .await?;
    Ok(found)
}

/// Space left under the quota; None = unlimited.
pub async fn free_bytes(s: &AppState, space: &SpaceRow) -> ApiResult<Option<i64>> {
    Ok(match space.quota_bytes {
        Some(q) => Some((q - used_bytes(s, &space.id).await?).max(0)),
        None => None,
    })
}

pub fn insufficient(free: i64) -> ApiError {
    let mut e = ApiError::new(
        axum::http::StatusCode::INSUFFICIENT_STORAGE,
        "insufficient_storage",
        "not enough space left in this space",
    )
    .with("free_bytes", free);
    e.extra = Some(json!({ "free_bytes": free }));
    e
}

pub async fn ensure_space(s: &AppState, space: &SpaceRow, size: i64) -> ApiResult<()> {
    match free_bytes(s, space).await? {
        Some(free) if free < size => Err(insufficient(free)),
        _ => Ok(()),
    }
}

/// Bytes signed for but not registered yet, other than the single-PUT target `exclude_key` that is being reissued.
pub async fn pending_bytes(
    s: &AppState,
    space_id: &str,
    exclude_key: Option<&str>,
) -> ApiResult<i64> {
    let (n,): (i64,) = sqlx::query_as(
        "SELECT COALESCE((SELECT SUM(size) FROM media_upload_targets WHERE space_id = ?1 AND object_key IS NOT ?2), 0)
              + COALESCE((SELECT SUM(size) FROM media_uploads WHERE space_id = ?1), 0)",
    )
    .bind(space_id)
    .bind(exclude_key)
    .fetch_one(&s.db)
    .await?;
    Ok(n)
}

/// Room for a new upload, after used bytes and outstanding signed uploads.
pub async fn ensure_space_for_upload(
    s: &AppState,
    space: &SpaceRow,
    size: i64,
    exclude_key: Option<&str>,
) -> ApiResult<()> {
    match space.quota_bytes {
        Some(q) => {
            let used = used_bytes(s, &space.id).await?;
            let pending = pending_bytes(s, &space.id, exclude_key).await?;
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
    pub space_id: String,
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

/// A snapshot of every media folder.
#[derive(Default)]
pub struct Tree {
    pub folders: HashMap<String, FolderRow>,
}

impl Tree {
    pub async fn load(s: &AppState) -> ApiResult<Tree> {
        let rows: Vec<FolderRow> =
            sqlx::query_as("SELECT id, space_id, parent_id, name, created_at FROM media_folders")
                .fetch_all(&s.db)
                .await?;
        Ok(Tree {
            folders: rows.into_iter().map(|f| (f.id.clone(), f)).collect(),
        })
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

/// The bucket key of `sha`, if `p` may fetch those bytes. Written as plain queries because it runs on every file
/// request.
///
/// People and keys: the file or thumbnail of media in spaces they have a role in, any floor plan image, the org
/// picture, and every logo (the org's and any space's). Devices (logos too: the org's, and those of the spaces of a
/// screen whose manifest they may read; nothing else that is not media): the file or thumbnail of media in a playlist available (`access::playlist_available`) on a
/// screen whose manifest they may read (their own, or one they hold a control or confidence job on), or one a
/// group is bringing to such a screen (`schedule::group_playlists`).
pub async fn blob_readable(s: &AppState, p: &Principal, sha: &str) -> ApiResult<Option<String>> {
    // Which media rows the caller may read; ?2 is the device's node id or the person's space ids.
    let (scope, who) = if p.is_device() {
        (
            "m.id IN (
                SELECT pm.media_id FROM playlist_media pm
                JOIN playlists pl ON pl.id = pm.playlist_id
                JOIN spaces sp ON sp.id = pl.space_id
                JOIN screens sc ON sp.everyone
                    OR EXISTS (SELECT 1 FROM screen_spaces ss WHERE ss.screen_id = sc.id AND ss.space_id = sp.id)
                WHERE sc.id IN (
                    SELECT id FROM screens WHERE node_id = ?2
                    UNION ALL SELECT screen_id FROM assignments WHERE node_id = ?2 AND job IN ('control', 'confidence')))",
            p.node_id.clone().unwrap_or_default(),
        )
    } else if p.org_role.is_some() {
        ("?2 IS NOT NULL", String::new())
    } else {
        let spaces: Vec<&str> = p.memberships.iter().map(|m| m.space_id.as_str()).collect();
        (
            "m.space_id IN (SELECT value FROM json_each(?2))",
            serde_json::to_string(&spaces)?,
        )
    };
    if let Some(key) = blob_in_scope(s, p, sha, scope, &who).await? {
        return Ok(Some(key));
    }
    if logo_readable(s, p, sha).await? {
        return Ok(Some(bucket_blob_key(sha)));
    }
    // What only a group brings is worked out when the quick answer is no.
    if let Some(node) = p.node_id.as_deref().filter(|_| p.is_device()) {
        let brought = crate::schedule::group_brought(s, node).await?;
        if !brought.is_empty() {
            let scope = "m.id IN (SELECT media_id FROM playlist_media WHERE playlist_id IN (SELECT value FROM json_each(?2)))";
            return blob_in_scope(s, p, sha, scope, &serde_json::to_string(&brought)?).await;
        }
    }
    Ok(None)
}

/// The key of `sha` among the media rows `scope` admits (`?2` is bound to `who`).
async fn blob_in_scope(
    s: &AppState,
    p: &Principal,
    sha: &str,
    scope: &str,
    who: &str,
) -> ApiResult<Option<String>> {
    // The oldest readable row, so the answer is stable and never another space's upload claiming the same hash.
    let file: Option<(String,)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT m.object_key FROM media m WHERE m.sha256 = ?1 AND m.missing_at IS NULL AND {scope}
         ORDER BY m.created_at, m.rowid LIMIT 1"
    )))
    .bind(sha)
    .bind(who)
    .fetch_optional(&s.db)
    .await?;
    if let Some((key,)) = file {
        return Ok(Some(key));
    }
    if !bucket_blob_known(s, sha).await? {
        return Ok(None);
    }
    // Floor plans and the org picture are for people, not for devices (logos are read in `logo_readable`).
    let org_wide = if p.is_device() {
        "0"
    } else {
        "EXISTS (SELECT 1 FROM floor_plans WHERE image_sha256 = ?1)
         OR EXISTS (SELECT 1 FROM settings WHERE key = 'org_image' AND value = ?1)"
    };
    let (found,): (bool,) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {org_wide} OR EXISTS (SELECT 1 FROM media m WHERE m.thumbnail_sha256 = ?1 AND {scope})"
    )))
    .bind(sha)
    .bind(who)
    .fetch_one(&s.db)
    .await?;
    Ok((found || p.is_org_admin()).then(|| bucket_blob_key(sha)))
}

/// Whether `p` may read `sha` because it is a logo. People read any logo. A device reads the org's, and the logos of
/// the spaces of the screens it plays, or holds a control or confidence job on (the screens whose manifest it may
/// read): a space's logo is not for a device that plays in no such space.
async fn logo_readable(s: &AppState, p: &Principal, sha: &str) -> ApiResult<bool> {
    if !bucket_blob_known(s, sha).await? {
        return Ok(false);
    }
    let org = "EXISTS (SELECT 1 FROM settings WHERE key IN ('org_logo_light', 'org_logo_dark') AND value = ?1)";
    let (found,): (bool,) = if p.is_device() {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "WITH mine(id) AS (
                 SELECT id FROM screens WHERE node_id = ?2
                 UNION SELECT screen_id FROM assignments
                     WHERE node_id = ?2 AND job IN ('control', 'confidence') AND screen_id IS NOT NULL)
             SELECT {org} OR EXISTS (
                 SELECT 1 FROM spaces sp
                 WHERE (sp.logo_light_sha256 = ?1 OR sp.logo_dark_sha256 = ?1)
                   AND ((sp.everyone AND EXISTS (SELECT 1 FROM mine))
                        OR EXISTS (SELECT 1 FROM screen_spaces ss JOIN mine ON mine.id = ss.screen_id WHERE ss.space_id = sp.id)))"
        )))
        .bind(sha)
        .bind(p.node_id.clone().unwrap_or_default())
        .fetch_one(&s.db)
        .await?
    } else {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {org} OR EXISTS (SELECT 1 FROM spaces WHERE logo_light_sha256 = ?1 OR logo_dark_sha256 = ?1)"
        )))
        .bind(sha)
        .fetch_one(&s.db)
        .await?
    };
    Ok(found)
}

/// Largest logo file a space or the org may set, in bytes. Clients check that it is a PNG of at most 4096 px.
pub const LOGO_MAX_BYTES: i64 = 1024 * 1024;

/// A logo must be a bucket blob that is really in the bucket, and small. The server cannot look inside the file, so
/// the format (transparent PNG) and the pixel size (at most 512) are the uploading client's to check.
pub async fn check_logo(s: &AppState, sha: &str, field: &'static str) -> ApiResult<()> {
    if !crate::util::is_sha256(sha) {
        return Err(
            ApiError::bad_request(format!("{field} must be 64 lowercase hex characters"))
                .because("sha256_invalid")
                .with("field", field),
        );
    }
    if !bucket_blob_valid(s, sha).await? {
        return Err(
            ApiError::unprocessable("blob_missing", "upload the logo blob first")
                .because("logo")
                .with("field", field),
        );
    }
    if bucket_blob_size(s, sha)
        .await?
        .is_some_and(|n| n > LOGO_MAX_BYTES)
    {
        return Err(
            ApiError::unprocessable("logo_too_large", "a logo is limited to 1 MiB")
                .with("field", field)
                .with("max_bytes", LOGO_MAX_BYTES),
        );
    }
    Ok(())
}

/// Key of a thumbnail, floor plan image, org picture or logo.
pub fn bucket_blob_key(sha: &str) -> String {
    format!(".stillframe/blobs/{sha}")
}

async fn bucket_blob_size(s: &AppState, sha: &str) -> ApiResult<Option<i64>> {
    let row: Option<(i64,)> = sqlx::query_as("SELECT size FROM bucket_blobs WHERE sha256 = ?")
        .bind(sha)
        .fetch_optional(&s.db)
        .await?;
    Ok(row.map(|(n,)| n))
}

async fn bucket_blob_known(s: &AppState, sha: &str) -> ApiResult<bool> {
    Ok(bucket_blob_size(s, sha).await?.is_some())
}

/// Whether a bucket-blob row has its object in the bucket at the recorded size.
pub async fn bucket_blob_valid(s: &AppState, sha: &str) -> ApiResult<bool> {
    let Some(size) = bucket_blob_size(s, sha).await? else {
        return Ok(false);
    };
    if s.cfg.default_storage.is_none() {
        return Ok(false);
    }
    Ok(s.storage()?
        .head(&bucket_blob_key(sha))
        .await?
        .is_some_and(|(actual, _)| actual == size))
}

/// Deletes the object and row of a bucket blob. A failure keeps the row for a later try.
async fn delete_bucket_blob(s: &AppState, sha: &str) -> ApiResult<()> {
    let result = async { s.storage()?.delete(&bucket_blob_key(sha)).await }.await;
    if let Err(e) = result {
        tracing::warn!("deleting bucket blob {sha}: {}", e.message);
        return Ok(());
    }
    sqlx::query("DELETE FROM bucket_blobs WHERE sha256 = ?")
        .bind(sha)
        .execute(&s.db)
        .await?;
    Ok(())
}

/// Deletes a thumbnail, floor plan image, org picture or logo once nothing refers to its sha any more.
pub async fn gc_blob(s: &AppState, sha: &str) -> ApiResult<()> {
    let (n,): (i64,) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM media WHERE thumbnail_sha256 = ?1)
              + (SELECT COUNT(*) FROM floor_plans WHERE image_sha256 = ?1)
              + (SELECT COUNT(*) FROM settings WHERE key IN ('org_image', 'org_logo_light', 'org_logo_dark') AND value = ?1)
              + (SELECT COUNT(*) FROM spaces WHERE logo_light_sha256 = ?1 OR logo_dark_sha256 = ?1)",
    )
    .bind(sha)
    .fetch_one(&s.db)
    .await?;
    if n == 0 && bucket_blob_known(s, sha).await? {
        delete_bucket_blob(s, sha).await?;
    }
    Ok(())
}

/// Removes bucket-blob rows older than 24 hours that nothing refers to.
pub async fn sweep_bucket_blobs_once(s: &AppState) {
    let cutoff = (chrono::Utc::now() - chrono::Duration::hours(24))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let stale: Vec<(String,)> = match sqlx::query_as(
        "SELECT b.sha256 FROM bucket_blobs b
         WHERE b.created_at < ?
           AND NOT EXISTS (SELECT 1 FROM media m WHERE m.thumbnail_sha256 = b.sha256)
           AND NOT EXISTS (SELECT 1 FROM floor_plans f WHERE f.image_sha256 = b.sha256)
           AND NOT EXISTS (SELECT 1 FROM settings WHERE key IN ('org_image', 'org_logo_light', 'org_logo_dark') AND value = b.sha256)
           AND NOT EXISTS (SELECT 1 FROM spaces sp WHERE sp.logo_light_sha256 = b.sha256 OR sp.logo_dark_sha256 = b.sha256)",
    )
    .bind(&cutoff)
    .fetch_all(&s.db)
    .await
    {
        Ok(rows) => rows,
        Err(_) => return,
    };
    for (sha,) in stale {
        let _ = delete_bucket_blob(s, &sha).await;
    }
}

/// Deletes a media object unless a file other than `except` still uses it. Call with `media_gate` held.
pub async fn release_object(s: &AppState, object_key: &str, except: &str) -> ApiResult<()> {
    let (shared,): (bool,) = sqlx::query_as(
        "SELECT EXISTS (SELECT 1 FROM media WHERE object_key = ? AND id != ? AND missing_at IS NULL)",
    )
    .bind(object_key)
    .bind(except)
    .fetch_one(&s.db)
    .await?;
    if !shared {
        s.storage()?.delete(object_key).await?;
    }
    Ok(())
}

/// Removes a file's bytes (unless a copy shares them) and then its record, or marks it missing when playlists use it.
pub async fn delete_media(s: &AppState, p: &Principal, id: &str) -> ApiResult<()> {
    let gate = s.media_gate.lock().await;
    let m = fetch_media(s, id).await?;
    if m.missing_at.is_none() {
        release_object(s, &m.object_key, &m.id).await?;
    }
    let users: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT pl.id, pl.space_id, pl.updated_by FROM playlist_media pm JOIN playlists pl ON pl.id = pm.playlist_id WHERE pm.media_id = ?",
    )
    .bind(&m.id)
    .fetch_all(&s.db)
    .await?;
    if users.is_empty() {
        sqlx::query("DELETE FROM media WHERE id = ?")
            .bind(&m.id)
            .execute(&s.db)
            .await?;
        drop(gate);
        if let Some(t) = &m.thumbnail_sha256 {
            gc_blob(s, t).await?;
        }
    } else if m.missing_at.is_none() {
        sqlx::query("UPDATE media SET missing_at = ?, folder_id = NULL WHERE id = ?")
            .bind(now())
            .bind(&m.id)
            .execute(&s.db)
            .await?;
        drop(gate);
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
        for (pl, space, _) in &users {
            let (version,): (i64,) = sqlx::query_as(
                "UPDATE playlists SET version = version + 1 WHERE id = ? RETURNING version",
            )
            .bind(pl)
            .fetch_one(&s.db)
            .await?;
            s.notify_screens_for_playlist(pl, version).await;
            s.hub.broadcast_space(
                space,
                &json!({ "type": "schedule_changed", "space_id": space }),
            );
        }
    }
    Ok(())
}

/// Bumps every playlist using `media_id` so screens refetch their manifests.
pub async fn bump_playlists_using(s: &AppState, media_id: &str) -> ApiResult<()> {
    let users: Vec<(String, String)> = sqlx::query_as(
        "SELECT DISTINCT pl.id, pl.space_id FROM playlist_media pm JOIN playlists pl ON pl.id = pm.playlist_id
         WHERE pm.media_id = ?",
    )
    .bind(media_id)
    .fetch_all(&s.db)
    .await?;
    for (pl, space) in &users {
        let (version,): (i64,) = sqlx::query_as(
            "UPDATE playlists SET version = version + 1 WHERE id = ? RETURNING version",
        )
        .bind(pl)
        .fetch_one(&s.db)
        .await?;
        s.notify_screens_for_playlist(pl, version).await;
        s.hub.broadcast_space(
            space,
            &json!({ "type": "schedule_changed", "space_id": space }),
        );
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

/// Tells the space's people that its files or folders changed.
pub fn changed(s: &AppState, space_id: &str, folder_id: Option<&str>) {
    let mut msg = json!({ "type": "media_changed", "space_id": space_id });
    if let Some(f) = folder_id {
        msg["folder_id"] = json!(f);
    }
    s.hub.broadcast_space(space_id, &msg);
}

/// Playlists using any of `media_ids`, for the delete confirmation.
pub async fn usage(
    s: &AppState,
    p: &Principal,
    media_ids: &[String],
) -> ApiResult<serde_json::Value> {
    let rows: Vec<(String, String, String, String, String)> = sqlx::query_as(
        "SELECT pl.id, pl.name, pl.space_id, sp.name, pm.media_id FROM playlist_media pm
         JOIN playlists pl ON pl.id = pm.playlist_id JOIN spaces sp ON sp.id = pl.space_id
         WHERE pm.media_id IN (SELECT value FROM json_each(?))",
    )
    .bind(serde_json::to_string(media_ids)?)
    .fetch_all(&s.db)
    .await?;
    let ids: HashSet<String> = media_ids.iter().cloned().collect();
    let mut by_playlist: HashMap<String, (String, String, String, i64)> = HashMap::new();
    let mut items_json: HashMap<String, String> = HashMap::new();
    for (id, name, space, space_name, _) in &rows {
        by_playlist.entry(id.clone()).or_insert((
            name.clone(),
            space.clone(),
            space_name.clone(),
            0,
        ));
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
        .map(|(id, (_, space, _, _))| (id.clone(), p.role_in(space).is_some()))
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
            .map(|(id, (name, space, space_name, items))| {
                json!({ "id": id, "name": name, "space_id": space, "space_name": space_name, "items": items, "member": members[&id] })
            })
            .collect();
        list.sort_by(|a, b| {
            (a["space_name"].as_str(), a["name"].as_str()).cmp(&(b["space_name"].as_str(), b["name"].as_str()))
        });
        json!({ "media_count": count, "playlists": list })
    })
    .await
    .map_err(ApiError::internal)?)
}
