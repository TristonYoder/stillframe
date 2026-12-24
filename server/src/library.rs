//! Spaces' storage: media tree, quota, bucket objects, read access + missing media.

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
    /// Explicit quality profile; None means the default profile applies.
    pub quality_profile_id: Option<String>,
}

pub const SPACE_COLUMNS: &str = "id, name, everyone, oidc_bindings, quota_bytes, position, created_at, logo_light_sha256, logo_dark_sha256, guest_remote_enabled, guest_remote_duration_minutes, theme, quality_profile_id";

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

/// New random key for one upload/copy; two uploads never share an object.
pub fn new_object_key(space_id: &str, name: &str) -> String {
    format!("spaces/{space_id}/{}/{name}", new_id())
}

/// Bytes a space's files and bucket blobs (thumbnails sent into its folders) take. Rows sharing
/// an object count once.
pub async fn used_bytes(s: &AppState, space_id: &str) -> ApiResult<i64> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COALESCE((SELECT SUM(size) FROM (SELECT MAX(size) AS size FROM media
                WHERE space_id = ?1 AND missing_at IS NULL GROUP BY object_key)), 0)
              + COALESCE((SELECT SUM(size) FROM bucket_blobs WHERE space_id = ?1), 0)",
    )
    .bind(space_id)
    .fetch_one(&s.db)
    .await?;
    Ok(n)
}

/// Bytes stored and signed across every space; a shared object counts once.
pub async fn server_used_bytes(s: &AppState, exclude_key: Option<&str>) -> ApiResult<i64> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COALESCE((SELECT SUM(size) FROM (SELECT MAX(size) AS size FROM media
                WHERE missing_at IS NULL GROUP BY object_key)), 0)
              + COALESCE((SELECT SUM(size) FROM media_upload_targets
                WHERE object_key IS NOT NULL AND object_key IS NOT ?1), 0)
              + COALESCE((SELECT SUM(size) FROM media_uploads), 0)
              + COALESCE((SELECT SUM(size) FROM bucket_blobs), 0)",
    )
    .bind(exclude_key)
    .fetch_one(&s.db)
    .await?;
    Ok(n)
}

/// Bytes stored across every space, without uploads still being signed or finished.
async fn server_stored_bytes(s: &AppState) -> ApiResult<i64> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COALESCE((SELECT SUM(size) FROM (SELECT MAX(size) AS size FROM media
                WHERE missing_at IS NULL GROUP BY object_key)), 0)
              + COALESCE((SELECT SUM(size) FROM bucket_blobs), 0)",
    )
    .fetch_one(&s.db)
    .await?;
    Ok(n)
}

/// Room for `size` new bytes under the server-wide cap, if one is set.
pub async fn ensure_server_room(
    s: &AppState,
    size: i64,
    exclude_key: Option<&str>,
) -> ApiResult<()> {
    if let Some(max) = s.cfg.max_storage_bytes {
        let free = (max - server_used_bytes(s, exclude_key).await?).max(0);
        if free < size {
            let mut e = insufficient(free).because("organization");
            e.message = "not enough storage left for this organization".into();
            return Err(e);
        }
    }
    Ok(())
}

/// Whether the space already holds a file with this object.
pub async fn space_holds_object(s: &AppState, space_id: &str, object_key: &str) -> ApiResult<bool> {
    let found: bool = sqlx::query_scalar(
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
    e.details.extra = Some(json!({ "free_bytes": free }));
    e
}

pub async fn ensure_space(s: &AppState, space: &SpaceRow, size: i64) -> ApiResult<()> {
    match free_bytes(s, space).await? {
        Some(free) if free < size => Err(insufficient(free).because("space")),
        _ => Ok(()),
    }
}

/// Bytes signed but not registered, except reissued single-PUT `exclude_key`.
pub async fn pending_bytes(
    s: &AppState,
    space_id: &str,
    exclude_key: Option<&str>,
) -> ApiResult<i64> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COALESCE((SELECT SUM(size) FROM media_upload_targets WHERE space_id = ?1 AND object_key IS NOT ?2), 0)
              + COALESCE((SELECT SUM(size) FROM media_uploads WHERE space_id = ?1), 0)",
    )
    .bind(space_id)
    .bind(exclude_key)
    .fetch_one(&s.db)
    .await?;
    Ok(n)
}

/// Room under the space's quota for `size` new bytes, after used bytes and outstanding signed
/// uploads.
pub async fn ensure_space_room(
    s: &AppState,
    space: &SpaceRow,
    size: i64,
    exclude_key: Option<&str>,
) -> ApiResult<()> {
    if let Some(q) = space.quota_bytes {
        let used = used_bytes(s, &space.id).await?;
        let pending = pending_bytes(s, &space.id, exclude_key).await?;
        let free = (q - used - pending).max(0);
        if free < size {
            return Err(insufficient(free).because("space"));
        }
    }
    Ok(())
}

/// Room for a new upload, after used bytes and outstanding signed uploads.
pub async fn ensure_space_for_upload(
    s: &AppState,
    space: &SpaceRow,
    size: i64,
    exclude_key: Option<&str>,
) -> ApiResult<()> {
    ensure_space_room(s, space, size, exclude_key).await?;
    // Copies and moves reuse stored objects, so only new uploads count against the server cap.
    ensure_server_room(s, size, exclude_key).await
}

/// Most uploads one person may have signed and not yet registered or finished.
pub const MAX_OPEN_UPLOADS_PER_PERSON: i64 = 20;

/// Rows made by `p` or by API keys of the same person: `?1` is the subject, `?2` the person.
const MADE_BY_PERSON: &str = "(created_by = ?1 OR created_by = ?2
    OR created_by IN (SELECT 'apikey:' || id FROM api_keys WHERE created_by = ?2))";

/// No one can block everyone else's uploads with reservations they never finish: one person's
/// unfinished uploads and blob reservations (from them or their keys) may hold at most half of
/// what is left, in the space and under the server cap, and there may be at most
/// `MAX_OPEN_UPLOADS_PER_PERSON` unfinished uploads. Someone holding nothing yet may always start
/// one upload that fits in what is left. Org admins, who see the whole org's storage, aren't held
/// to it. Call under the media gate.
pub async fn ensure_person_room(
    s: &AppState,
    p: &Principal,
    space: &SpaceRow,
    size: i64,
    exclude_key: Option<&str>,
) -> ApiResult<()> {
    ensure_person_room_in(s, p, Some(space), size, exclude_key).await
}

/// `ensure_person_room` for a reservation that may belong to no space (a floor plan or logo).
pub async fn ensure_person_room_in(
    s: &AppState,
    p: &Principal,
    space: Option<&SpaceRow>,
    size: i64,
    exclude_key: Option<&str>,
) -> ApiResult<()> {
    if p.is_org_admin() {
        return Ok(());
    }
    let (uploads, in_space, everywhere): (i64, i64, i64) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "WITH open(space_id, size, upload) AS (
             SELECT space_id, size, 1 FROM media_upload_targets WHERE {MADE_BY_PERSON} AND object_key IS NOT ?3
             UNION ALL SELECT space_id, size, 1 FROM media_uploads WHERE {MADE_BY_PERSON}
             UNION ALL SELECT space_id, size, 0 FROM bucket_blobs WHERE pending = 1 AND {MADE_BY_PERSON})
         SELECT COALESCE(SUM(upload), 0), COALESCE(SUM(CASE WHEN space_id = ?4 THEN size END), 0), COALESCE(SUM(size), 0) FROM open"
    )))
    .bind(&p.subject)
    .bind(p.person())
    .bind(exclude_key)
    .bind(space.map(|s| s.id.as_str()))
    .fetch_one(&s.db)
    .await?;
    if uploads >= MAX_OPEN_UPLOADS_PER_PERSON {
        return Err(crate::limits::quota_exceeded(
            "you",
            MAX_OPEN_UPLOADS_PER_PERSON,
            "unfinished uploads",
        ));
    }
    let over = |left: i64, held: i64, others_hold: bool| {
        let left = left.max(0);
        // A person may take all remaining space only when nobody else holds a reservation.
        let allowed = if held > 0 || others_hold {
            (left / 2 - held).max(0)
        } else {
            left
        };
        (allowed < size).then(|| {
            let mut e = insufficient(allowed).because("unfinished_uploads");
            e.message = if others_hold && held == 0 {
                "another upload already holds space; try again after it finishes or is cancelled".into()
            } else {
                "your unfinished uploads already hold half of the storage left; finish or cancel some first".into()
            };
            e
        })
    };
    let (others_in_space, others_everywhere): (bool, bool) = if let Some(space) = space {
        let (os, oe): (bool, bool) = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT
                EXISTS (SELECT 1 FROM media_upload_targets WHERE space_id = ?3 AND NOT COALESCE(({MADE_BY_PERSON}), 0) AND object_key IS NOT ?4
                    UNION ALL SELECT 1 FROM media_uploads WHERE space_id = ?3 AND NOT COALESCE(({MADE_BY_PERSON}), 0)
                    UNION ALL SELECT 1 FROM bucket_blobs WHERE pending = 1 AND space_id = ?3 AND NOT COALESCE(({MADE_BY_PERSON}), 0)),
                EXISTS (SELECT 1 FROM media_upload_targets WHERE NOT COALESCE(({MADE_BY_PERSON}), 0) AND object_key IS NOT ?4
                    UNION ALL SELECT 1 FROM media_uploads WHERE NOT COALESCE(({MADE_BY_PERSON}), 0)
                    UNION ALL SELECT 1 FROM bucket_blobs WHERE pending = 1 AND NOT COALESCE(({MADE_BY_PERSON}), 0))"
        )))
        .bind(&p.subject)
        .bind(p.person())
        .bind(&space.id)
        .bind(exclude_key)
        .fetch_one(&s.db)
        .await?;
        (os, oe)
    } else {
        let oe: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT EXISTS (SELECT 1 FROM media_upload_targets WHERE NOT COALESCE(({MADE_BY_PERSON}), 0) AND object_key IS NOT ?3
                UNION ALL SELECT 1 FROM media_uploads WHERE NOT COALESCE(({MADE_BY_PERSON}), 0)
                UNION ALL SELECT 1 FROM bucket_blobs WHERE pending = 1 AND NOT COALESCE(({MADE_BY_PERSON}), 0))"
        )))
        .bind(&p.subject)
        .bind(p.person())
        .bind(exclude_key)
        .fetch_one(&s.db)
        .await?;
        (false, oe)
    };
    if let Some(space) = space {
        if let Some(q) = space.quota_bytes {
            if let Some(e) = over(
                q - used_bytes(s, &space.id).await?,
                in_space,
                others_in_space,
            ) {
                return Err(e);
            }
        }
    }
    if let Some(max) = s.cfg.max_storage_bytes {
        if let Some(e) = over(
            max - server_stored_bytes(s).await?,
            everywhere,
            others_everywhere,
        ) {
            return Err(e);
        }
    }
    Ok(())
}

/// File/folder names: one component, not hidden, no separators.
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

    /// `id` and every folder under it. Each folder appears once, even if the tree has a cycle.
    pub fn subtree(&self, id: &str) -> Vec<String> {
        let mut out = vec![id.to_string()];
        let mut seen: HashSet<String> = HashSet::from([id.to_string()]);
        let mut i = 0;
        while i < out.len() {
            let cur = out[i].clone();
            for f in self.folders.values() {
                if f.parent_id.as_deref() == Some(&cur) && seen.insert(f.id.clone()) {
                    out.push(f.id.clone());
                }
            }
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

/// Bucket key of `sha` if `p` may read it; hot path, plain queries.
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
    // Check group-brought content only when quick answer is no.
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
    // Oldest readable row; stable, never another space's same-hash upload. A file whose hash S3
    // checked comes first, then a bucket blob, and a multipart upload's unchecked claim only
    // last, so a planted file can't shadow a real file or blob.
    let file = |verified: bool| {
        sqlx::query_scalar::<_, String>(sqlx::AssertSqlSafe(format!(
            "SELECT m.object_key FROM media m WHERE m.sha256 = ?1 AND m.missing_at IS NULL
               AND m.sha_verified = ?3 AND {scope}
             ORDER BY m.created_at, m.rowid LIMIT 1"
        )))
        .bind(sha)
        .bind(who)
        .bind(verified)
        .fetch_optional(&s.db)
    };
    if let Some(key) = file(true).await? {
        return Ok(Some(key));
    }
    if let Some(key) = readable_bucket_blob(s, p, sha, scope, who).await? {
        return Ok(Some(key));
    }
    Ok(file(false).await?)
}

/// The bucket blob `sha`, if `p` may read it through `scope`.
async fn readable_bucket_blob(
    s: &AppState,
    p: &Principal,
    sha: &str,
    scope: &str,
    who: &str,
) -> ApiResult<Option<String>> {
    if !bucket_blob_known(s, sha).await? {
        return Ok(None);
    }
    // Floor plans + org picture are people-only; logos use `logo_readable`.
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

/// Whether `p` may read `sha` as a logo; devices only read relevant org/space logos.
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

/// Maximum logo file size in bytes. Clients validate PNG format and dimensions.
pub const LOGO_MAX_BYTES: i64 = 1024 * 1024;

/// Logo must exist + be small; transparent PNG + <=4096px checked client-side.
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
    Ok(
        sqlx::query_scalar("SELECT size FROM bucket_blobs WHERE sha256 = ?")
            .bind(sha)
            .fetch_optional(&s.db)
            .await?,
    )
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
    match s.storage()?.head(&bucket_blob_key(sha)).await? {
        // The object's own hash proves its bytes; correct a size someone claimed wrongly.
        Some((actual, Some(found))) if found == sha => {
            sqlx::query("UPDATE bucket_blobs SET size = ?, pending = 0 WHERE sha256 = ?")
                .bind(actual)
                .bind(sha)
                .execute(&s.db)
                .await?;
            Ok(true)
        }
        Some((actual, None)) if actual == size => {
            sqlx::query("UPDATE bucket_blobs SET pending = 0 WHERE sha256 = ?")
                .bind(sha)
                .execute(&s.db)
                .await?;
            Ok(true)
        }
        _ => Ok(false),
    }
}

/// Deletes a bucket blob object and its database row.
/// If object deletion fails, the row is kept for a later retry.
async fn delete_bucket_blob(s: &AppState, sha: &str) -> ApiResult<()> {
    let key = bucket_blob_key(sha);
    // A URL signed for this blob may still work; the tombstone deletes what a replay leaves.
    remember_deleted(s, &key).await?;
    let result = async { s.storage()?.delete(&key).await }.await;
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

/// How long after a delete a presigned PUT for the key may still work, with an hour's room for
/// clock skew and a slow upload that began just before the URL expired.
fn tombstone_ttl() -> chrono::Duration {
    chrono::Duration::from_std(crate::storage::PRESIGN_TTL).unwrap_or_default()
        + chrono::Duration::hours(1)
}

/// Records that `object_key` was deleted while a URL signed for it may still be live.
pub async fn remember_deleted(s: &AppState, object_key: &str) -> ApiResult<()> {
    let expires =
        (chrono::Utc::now() + tombstone_ttl()).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    sqlx::query(
        "INSERT INTO object_tombstones (object_key, expires_at) VALUES (?, ?)
         ON CONFLICT (object_key) DO UPDATE SET expires_at = MAX(expires_at, excluded.expires_at)",
    )
    .bind(object_key)
    .bind(expires)
    .execute(&s.db)
    .await?;
    Ok(())
}

/// Deletes an object now and again once every URL signed for it has expired.
pub async fn delete_object(s: &AppState, object_key: &str) -> ApiResult<()> {
    remember_deleted(s, object_key).await?;
    s.storage()?.delete(object_key).await
}

/// Deletes tombstoned keys whose signed URLs have expired, unless a row owns the key again.
pub async fn sweep_tombstones_once(s: &AppState) {
    let due: Vec<String> =
        match sqlx::query_scalar("SELECT object_key FROM object_tombstones WHERE expires_at < ?")
            .bind(now())
            .fetch_all(&s.db)
            .await
        {
            Ok(rows) => rows,
            Err(_) => return,
        };
    for key in due {
        let _gate = s.media_gate.lock().await;
        let blob = key
            .strip_prefix(".stillframe/blobs/")
            .unwrap_or_default()
            .to_string();
        let owned: bool = match sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM media WHERE object_key = ?1 AND missing_at IS NULL)
                 OR EXISTS (SELECT 1 FROM media_upload_targets WHERE object_key = ?1)
                 OR EXISTS (SELECT 1 FROM media_uploads WHERE object_key = ?1)
                 OR EXISTS (SELECT 1 FROM bucket_blobs WHERE sha256 = ?2)",
        )
        .bind(&key)
        .bind(&blob)
        .fetch_one(&s.db)
        .await
        {
            Ok(v) => v,
            Err(_) => continue,
        };
        if !owned {
            let Ok(b) = s.storage() else { continue };
            if let Err(e) = b.delete(&key).await {
                tracing::warn!("deleting tombstoned object {key}: {}", e.message);
                continue;
            }
        }
        let _ = sqlx::query("DELETE FROM object_tombstones WHERE object_key = ?")
            .bind(&key)
            .execute(&s.db)
            .await;
    }
}

/// Bucket listing pages one reconciliation reads under each prefix, at most.
const RECONCILE_MAX_PAGES: usize = 100;
const RECONCILE_PAGE: usize = 1000;
/// A run stops, moving nothing, when it finds more candidates than this...
const RECONCILE_MAX_CANDIDATES: usize = 50;
/// ...or more than this percentage of the objects it listed.
const RECONCILE_MAX_PERCENT: usize = 5;
/// A file kept as missing (deleted while a playlist or soundtrack still names it) had its object
/// deleted then. For this long its key still counts as owned, in case that delete raced an upload.
const MISSING_OWNS_DAYS: i64 = 30;
/// Quarantined objects are deleted after this long.
pub const TRASH_DAYS: i64 = 14;
/// CopyObject's limit: larger unowned objects are left for a person to remove.
const COPY_MAX_BYTES: u64 = 5 * 1024 * 1024 * 1024;

/// Under the storage prefix: which server and which state of its database last reconciled it.
pub const OWNER_MARKER: &str = ".stillframe/owner.json";
/// Under the storage prefix: where reconciliation moves objects nothing owns.
pub const TRASH_PREFIX: &str = ".stillframe/trash/";
/// The prefixes reconciliation compares with the database.
const RECONCILED_PREFIXES: [&str; 2] = ["spaces/", ".stillframe/blobs/"];

/// What one reconciliation did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reconciled {
    /// No storage is configured, or listing or the marker failed: nothing changed.
    Failed,
    /// The prefix had no ownership marker. One was written; nothing else happened.
    MarkerWritten,
    /// The marker names another server, or another state of this database (a restored copy):
    /// nothing changed, and nothing will until a person removes the marker.
    MarkerMismatch,
    /// Too many objects looked unowned: nothing changed.
    TooMany { candidates: usize, listed: usize },
    /// `quarantined` objects moved to the trash; `purged` trash objects deleted.
    Done { quarantined: usize, purged: usize },
}

#[derive(serde::Serialize, serde::Deserialize, PartialEq, Eq, Debug)]
struct OwnerMarker {
    server_id: String,
    epoch: i64,
}

/// An object key as compared with the database: percent-decoded (when that gives UTF-8) and in
/// Unicode NFC, so a store that encodes or normalises listed keys doesn't make files look unowned.
pub fn normalize_key(key: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    let bytes = key.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    let decoded = String::from_utf8(out).unwrap_or_else(|_| key.to_string());
    decoded.nfc().collect()
}

async fn reconcile_epoch(s: &AppState) -> ApiResult<i64> {
    sqlx::query("INSERT INTO settings (key, value) VALUES ('reconcile_epoch', '1') ON CONFLICT (key) DO NOTHING")
        .execute(&s.db)
        .await?;
    let v: String = sqlx::query_scalar("SELECT value FROM settings WHERE key = 'reconcile_epoch'")
        .fetch_one(&s.db)
        .await?;
    Ok(v.parse().unwrap_or(1))
}

fn marker_bytes(s: &AppState, epoch: i64) -> Vec<u8> {
    serde_json::to_vec(&OwnerMarker {
        server_id: s.server_id.clone(),
        epoch,
    })
    .unwrap_or_default()
}

/// Keys the database owns, normalised. A missing file owns its key for `MISSING_OWNS_DAYS`.
async fn owned_keys(s: &AppState) -> ApiResult<HashSet<String>> {
    let missing_since = crate::limits::days_ago(MISSING_OWNS_DAYS);
    let keys: Vec<String> = sqlx::query_scalar(
        "SELECT object_key FROM media WHERE missing_at IS NULL OR missing_at > ?1
         UNION SELECT object_key FROM media_upload_targets WHERE object_key IS NOT NULL
         UNION SELECT object_key FROM media_uploads
         UNION SELECT object_key FROM object_tombstones
         UNION SELECT '.stillframe/blobs/' || sha256 FROM bucket_blobs",
    )
    .bind(&missing_since)
    .fetch_all(&s.db)
    .await?;
    Ok(keys.iter().map(|k| normalize_key(k)).collect())
}

/// Whether the database owns exactly this key now. Call under the media gate.
async fn owns_exactly(s: &AppState, key: &str) -> ApiResult<bool> {
    let blob = key
        .strip_prefix(".stillframe/blobs/")
        .unwrap_or_default()
        .to_string();
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM media WHERE object_key = ?1 AND (missing_at IS NULL OR missing_at > ?3))
             OR EXISTS (SELECT 1 FROM media_upload_targets WHERE object_key = ?1)
             OR EXISTS (SELECT 1 FROM media_uploads WHERE object_key = ?1)
             OR EXISTS (SELECT 1 FROM object_tombstones WHERE object_key = ?1)
             OR EXISTS (SELECT 1 FROM bucket_blobs WHERE sha256 = ?2)",
    )
    .bind(key)
    .bind(&blob)
    .bind(crate::limits::days_ago(MISSING_OWNS_DAYS))
    .fetch_one(&s.db)
    .await?)
}

/// The time of the newest row that names an object, or of the newest audit entry. A restored
/// database is older than what was uploaded after its restore point, so nothing newer is touched.
async fn newest_row(s: &AppState) -> ApiResult<Option<chrono::DateTime<chrono::Utc>>> {
    let newest: Option<String> = sqlx::query_scalar(
        "SELECT MAX(t) FROM (
             SELECT MAX(created_at) AS t FROM media
             UNION ALL SELECT MAX(created_at) FROM media_upload_targets
             UNION ALL SELECT MAX(created_at) FROM media_uploads
             UNION ALL SELECT MAX(created_at) FROM bucket_blobs
             UNION ALL SELECT MAX(at) FROM audit_log)",
    )
    .fetch_one(&s.db)
    .await?;
    Ok(newest
        .as_deref()
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .map(|t| t.with_timezone(&chrono::Utc)))
}

fn modified_before(modified: Option<&str>, cutoff: chrono::DateTime<chrono::Utc>) -> bool {
    // An object whose age isn't known is left alone.
    modified
        .and_then(|m| chrono::DateTime::parse_from_rfc3339(m).ok())
        .is_some_and(|m| m < cutoff)
}

/// Every object under `prefix`, at most `RECONCILE_MAX_PAGES` pages.
async fn list_all(b: &crate::storage::S3, prefix: &str) -> ApiResult<Vec<crate::storage::Listed>> {
    let mut all = vec![];
    let mut token: Option<String> = None;
    for _ in 0..RECONCILE_MAX_PAGES {
        let (objects, next) = b
            .list_page(prefix, token.as_deref(), RECONCILE_PAGE)
            .await?;
        all.extend(objects);
        // A store that hands back the same token again would loop forever.
        match next {
            Some(n) if token.as_deref() != Some(n.as_str()) => token = Some(n),
            _ => break,
        }
    }
    Ok(all)
}

/// Compares this server's own key prefixes with the database and quarantines what nothing owns
/// (no file, blob, upload, upload target or tombstone): it catches what a lost race left behind,
/// such as a slow signed PUT that landed after its tombstone was swept. Off unless
/// `<SLUG>_RECONCILE_BUCKET` is set. Guards, in order:
///
/// - An ownership marker (`OWNER_MARKER`) holds this server's id and its database epoch. With no
///   marker, the run writes one and stops. A marker for another server, or another epoch (the
///   database was restored from a copy older than the last run), stops every run until a person
///   removes it. Each completed run moves the epoch on.
/// - Only objects last written a day before `now`, and before the newest database row, count.
/// - More than `RECONCILE_MAX_CANDIDATES` candidates, or more than `RECONCILE_MAX_PERCENT` of the
///   objects listed, stops the run.
/// - Keys are compared after percent-decoding and NFC, and checked again exactly before moving.
/// - Nothing is deleted outright: a candidate is copied under `TRASH_PREFIX` and then removed,
///   and trash older than `TRASH_DAYS` is deleted by a later run.
pub async fn reconcile_bucket_once(s: &AppState, now: chrono::DateTime<chrono::Utc>) -> Reconciled {
    match reconcile(s, now).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("bucket reconciliation: {}", e.message);
            Reconciled::Failed
        }
    }
}

async fn reconcile(s: &AppState, now: chrono::DateTime<chrono::Utc>) -> ApiResult<Reconciled> {
    let b = s.storage()?;
    let epoch = reconcile_epoch(s).await?;
    let Some(found) = b.get_small(OWNER_MARKER, 64 * 1024).await? else {
        b.put_small(OWNER_MARKER, marker_bytes(s, epoch), "application/json")
            .await?;
        tracing::info!("bucket reconciliation: wrote the ownership marker; the next run compares");
        return Ok(Reconciled::MarkerWritten);
    };
    let ours = OwnerMarker {
        server_id: s.server_id.clone(),
        epoch,
    };
    if serde_json::from_slice::<OwnerMarker>(&found).ok().as_ref() != Some(&ours) {
        tracing::error!(
            "bucket reconciliation refused: {OWNER_MARKER} names another server or another state of this database (a restore, or a second server on the same prefix). Nothing was removed. If this database is the current one and alone on this prefix, delete {OWNER_MARKER}"
        );
        return Ok(Reconciled::MarkerMismatch);
    }

    // Trash past its time goes first; it is ours whatever the database says now.
    let trash_cutoff = now - chrono::Duration::days(TRASH_DAYS);
    let mut purged = 0;
    for o in list_all(&b, TRASH_PREFIX).await? {
        if modified_before(o.modified.as_deref(), trash_cutoff) {
            match b.delete(&o.path).await {
                Ok(()) => purged += 1,
                Err(e) => tracing::warn!("deleting trashed object {}: {}", o.path, e.message),
            }
        }
    }

    let Some(newest) = newest_row(s).await? else {
        // An empty database owns nothing it could compare: never treat the bucket as garbage.
        return Ok(Reconciled::Done {
            quarantined: 0,
            purged,
        });
    };
    let cutoff = (now - chrono::Duration::days(1)).min(newest);
    let owned = owned_keys(s).await?;
    let is_owned = |key: &str| {
        owned.contains(&normalize_key(key))
            || owned.contains(&normalize_key(&key.replace('+', " ")))
    };
    let mut listed = 0;
    let mut candidates = vec![];
    for prefix in RECONCILED_PREFIXES {
        let objects = list_all(&b, prefix).await?;
        listed += objects.len();
        candidates.extend(
            objects
                .into_iter()
                .filter(|o| modified_before(o.modified.as_deref(), cutoff) && !is_owned(&o.path)),
        );
    }
    if candidates.len() > RECONCILE_MAX_CANDIDATES
        || candidates.len() * 100 > listed * RECONCILE_MAX_PERCENT
    {
        tracing::warn!(
            "bucket reconciliation stopped: {} of {listed} objects look unowned, more than {RECONCILE_MAX_CANDIDATES} or {RECONCILE_MAX_PERCENT}%. Nothing was moved; check that this database is current and that no other server uses this prefix",
            candidates.len()
        );
        return Ok(Reconciled::TooMany {
            candidates: candidates.len(),
            listed,
        });
    }

    let mut quarantined = 0;
    for o in candidates {
        if o.size.is_none_or(|n| n > COPY_MAX_BYTES) {
            tracing::warn!(
                "unowned object {} is too large to quarantine; left in place",
                o.path
            );
            continue;
        }
        let _gate = s.media_gate.lock().await;
        if owns_exactly(s, &o.path).await? {
            continue;
        }
        let trash = format!("{TRASH_PREFIX}{}", o.path);
        // A key the store doesn't hold under this exact name fails to copy, and stays.
        if let Err(e) = b.copy(&o.path, &trash).await {
            tracing::warn!("quarantining unowned object {}: {}", o.path, e.message);
            continue;
        }
        match b.delete(&o.path).await {
            Ok(()) => {
                tracing::info!("quarantined unowned object {} to {trash}", o.path);
                quarantined += 1;
            }
            Err(e) => tracing::warn!("removing quarantined object {}: {}", o.path, e.message),
        }
    }

    // The marker moves first: if the database write then fails, runs stop rather than trust it.
    b.put_small(OWNER_MARKER, marker_bytes(s, epoch + 1), "application/json")
        .await?;
    sqlx::query("UPDATE settings SET value = ? WHERE key = 'reconcile_epoch'")
        .bind((epoch + 1).to_string())
        .execute(&s.db)
        .await?;
    Ok(Reconciled::Done {
        quarantined,
        purged,
    })
}

/// Removes a bucket blob when no record references it anymore.
pub async fn remove_unreferenced_bucket_blob(s: &AppState, sha: &str) -> ApiResult<()> {
    let n: i64 = sqlx::query_scalar(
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

/// Remove unreferenced bucket blobs older than 24 hours.
pub async fn sweep_bucket_blobs_once(s: &AppState) {
    let cutoff = crate::limits::days_ago(1);
    let stale: Vec<String> = match sqlx::query_scalar(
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
    for sha in stale {
        let _ = delete_bucket_blob(s, &sha).await;
    }
}

/// Deletes a storage object unless another media row still uses it.
/// The caller must hold `media_gate`.
pub async fn release_object(s: &AppState, object_key: &str, except: &str) -> ApiResult<()> {
    let shared: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM media WHERE object_key = ? AND id != ? AND missing_at IS NULL)",
    )
    .bind(object_key)
    .bind(except)
    .fetch_one(&s.db)
    .await?;
    if !shared {
        delete_object(s, object_key).await?;
    }
    Ok(())
}

/// Deletes a media file's bytes and record when possible.
/// If playlists or soundtracks still use the file, the record is marked missing instead.
pub async fn delete_media(s: &AppState, p: &Principal, id: &str) -> ApiResult<()> {
    let gate = s.media_gate.lock().await;
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    let m: Option<Media> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {MEDIA_COLUMNS} FROM media WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let m = m.ok_or_else(ApiError::not_found)?;
    crate::auth::require_fresh_key_conn(&mut tx, p).await?;
    crate::auth::require_fresh_space_role_conn(
        &mut tx,
        s,
        p,
        &m.space_id,
        crate::auth::SpaceRole::Editor,
    )
    .await?;
    if p.kind == crate::auth::Kind::User {
        crate::auth::require_fresh_user_conn(&mut tx, p).await?;
    }
    let users: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT pl.id, pl.space_id, pl.updated_by FROM playlist_media pm JOIN playlists pl ON pl.id = pm.playlist_id WHERE pm.media_id = ?",
    )
    .bind(&m.id)
    .fetch_all(&mut *tx)
    .await?;
    let st_users: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT st.id, st.space_id, st.updated_by FROM soundtrack_media sm JOIN soundtracks st ON st.id = sm.soundtrack_id WHERE sm.media_id = ?",
    )
    .bind(&m.id)
    .fetch_all(&mut *tx)
    .await?;
    let delete_row = users.is_empty() && st_users.is_empty();
    if delete_row {
        sqlx::query("DELETE FROM media WHERE id = ?")
            .bind(&m.id)
            .execute(&mut *tx)
            .await?;
    } else if m.missing_at.is_none() {
        sqlx::query("UPDATE media SET missing_at = ?, folder_id = NULL WHERE id = ?")
            .bind(now())
            .bind(&m.id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    if m.missing_at.is_none() {
        release_object(s, &m.object_key, &m.id).await?;
    }
    if delete_row {
        drop(gate);
        if let Some(t) = &m.thumbnail_sha256 {
            remove_unreferenced_bucket_blob(s, t).await?;
        }
    } else if m.missing_at.is_none() {
        drop(gate);
        let playlist_ids: Vec<&String> = users.iter().map(|u| &u.0).collect();
        let mut subs: Vec<&str> = users
            .iter()
            .chain(st_users.iter())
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
            bump_playlist(s, pl, space).await?;
        }
        for (st, _, _) in &st_users {
            bump_soundtrack(s, st).await?;
        }
    }
    Ok(())
}

/// Bump one playlist's version and tell its screens + space.
async fn bump_playlist(s: &AppState, playlist: &str, space: &str) -> Result<(), sqlx::Error> {
    let (version,): (i64,) =
        sqlx::query_as("UPDATE playlists SET version = version + 1 WHERE id = ? RETURNING version")
            .bind(playlist)
            .fetch_one(&s.db)
            .await?;
    s.notify_screens_for_playlist(playlist, version).await;
    s.hub.broadcast_space(
        space,
        &json!({ "type": "schedule_changed", "space_id": space }),
    );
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
        bump_playlist(s, pl, space).await?;
    }
    Ok(())
}

/// Bumps every soundtrack using `media_id`.
pub async fn bump_soundtracks_using(s: &AppState, media_id: &str) -> ApiResult<()> {
    let users: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT soundtrack_id FROM soundtrack_media WHERE media_id = ?",
    )
    .bind(media_id)
    .fetch_all(&s.db)
    .await?;
    for st in &users {
        bump_soundtrack(s, st).await?;
    }
    Ok(())
}

async fn bump_soundtrack(s: &AppState, soundtrack: &str) -> Result<(), sqlx::Error> {
    let (version, space): (i64, String) = sqlx::query_as(
        "UPDATE soundtracks SET version = version + 1 WHERE id = ? RETURNING version, space_id",
    )
    .bind(soundtrack)
    .fetch_one(&s.db)
    .await?;
    crate::schedule::notify_screens(s).await;
    s.hub.broadcast_space(
        &space,
        &json!({ "type": "manifest_changed", "version": version }),
    );
    Ok(())
}

/// Drops missing files no playlist or soundtrack uses any more, and resolves their notices.
pub async fn sweep_missing(s: &AppState) -> ApiResult<()> {
    let gone: Vec<(String, Option<String>)> = sqlx::query_as(
        "DELETE FROM media WHERE missing_at IS NOT NULL
           AND id NOT IN (SELECT media_id FROM playlist_media)
           AND id NOT IN (SELECT media_id FROM soundtrack_media)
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
            remove_unreferenced_bucket_blob(s, &t).await?;
        }
    }
    Ok(())
}

/// Notifies people in the space that its files or folders changed.
pub fn notify_media_changed(s: &AppState, space_id: &str, folder_id: Option<&str>) {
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
            let items: String = sqlx::query_scalar("SELECT items FROM playlists WHERE id = ?")
                .bind(id)
                .fetch_one(&s.db)
                .await?;
            items_json.insert(id.clone(), items);
        }
    }
    let members: HashMap<String, bool> = by_playlist
        .iter()
        .map(|(id, (_, space, _, _))| (id.clone(), p.role_in(space).is_some()))
        .collect();
    let st_rows: Vec<(String, String, String, String, String)> = sqlx::query_as(
        "SELECT st.id, st.name, st.space_id, sp.name, sm.media_id FROM soundtrack_media sm
         JOIN soundtracks st ON st.id = sm.soundtrack_id JOIN spaces sp ON sp.id = st.space_id
         WHERE sm.media_id IN (SELECT value FROM json_each(?))",
    )
    .bind(serde_json::to_string(media_ids)?)
    .fetch_all(&s.db)
    .await?;
    let count = media_ids.len();
    let soundtracks: Vec<serde_json::Value> = st_rows
        .into_iter()
        .map(|(id, name, space, space_name, mid)| {
            json!({ "id": id, "name": name, "space_id": space, "space_name": space_name, "media_id": mid,
                    "member": p.role_in(&space).is_some() })
        })
        .collect();
    // CPU-bound token counting on owned rows; run on blocking thread.
    tokio::task::spawn_blocking(move || {
        for (id, entry) in by_playlist.iter_mut() {
            let text = &items_json[id];
            // One pass; count matching UUIDs once; per-id scans are O(media x text).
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
        json!({ "media_count": count, "playlists": list, "soundtracks": soundtracks })
    })
    .await
    .map_err(ApiError::internal)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(id: &str, parent: Option<&str>) -> (String, FolderRow) {
        (
            id.into(),
            FolderRow {
                id: id.into(),
                space_id: "s".into(),
                parent_id: parent.map(String::from),
                name: id.into(),
                created_at: String::new(),
            },
        )
    }

    #[test]
    fn a_folder_cycle_ends_the_subtree_walk() {
        let tree = Tree {
            folders: [
                folder("a", Some("c")),
                folder("b", Some("a")),
                folder("c", Some("b")),
                folder("d", Some("b")),
            ]
            .into_iter()
            .collect(),
        };
        let mut sub = tree.subtree("a");
        sub.sort();
        assert_eq!(sub, ["a", "b", "c", "d"]);
    }
}
