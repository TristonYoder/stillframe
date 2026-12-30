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

mod reconcile;
pub use reconcile::*;
mod trash;
pub use trash::*;

#[derive(FromRow, Clone)]
pub struct SpaceRow {
    pub id: String,
    pub name: String,
    pub everyone: bool,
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

pub const SPACE_COLUMNS: &str = "id, name, everyone, quota_bytes, position, created_at, logo_light_sha256, logo_dark_sha256, guest_remote_enabled, guest_remote_duration_minutes, theme, quality_profile_id";

pub fn storage_not_configured() -> ApiError {
    ApiError::unprocessable(
        "storage_not_configured",
        "File storage is not set up on this server. Ask your server admin to set it up.",
    )
}

pub async fn space(s: &AppState, id: &str) -> ApiResult<SpaceRow> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {SPACE_COLUMNS} FROM spaces WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(&s.db)
    .await?
    .ok_or_else(|| ApiError::missing(crate::error::missing::SPACE))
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
                WHERE space_id = ?1 AND (missing_at IS NULL OR trash_id IS NOT NULL) GROUP BY object_key)), 0)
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
                WHERE missing_at IS NULL OR trash_id IS NOT NULL GROUP BY object_key)), 0)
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
                WHERE missing_at IS NULL OR trash_id IS NOT NULL GROUP BY object_key)), 0)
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
            let mut e = insufficient(free)
                .because("organization")
                .with("size_bytes", size);
            e.message =
                "Your organization is out of storage. Delete some files, then remove them from Recently Deleted.".into();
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
        "This space is out of storage. Empty Recently Deleted or raise its storage limit.",
    )
    .with("free_bytes", free);
    e.details.extra = Some(json!({ "free_bytes": free }));
    e
}

pub async fn ensure_space(s: &AppState, space: &SpaceRow, size: i64) -> ApiResult<()> {
    match free_bytes(s, space).await? {
        Some(free) if free < size => {
            Err(insufficient(free).because("space").with("size_bytes", size))
        }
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
            return Err(insufficient(free).because("space").with("size_bytes", size));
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
                "Another upload is using the space left. Try again after it finishes or is cancelled.".into()
            } else {
                "Your unfinished uploads use half the storage left. Finish or cancel some first.".into()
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
            "That name can't be used. Use a name that isn't empty, doesn't start with a dot and has no / or \\.",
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
        self.folders
            .get(id)
            .ok_or_else(|| ApiError::missing(crate::error::missing::FOLDER))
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
        "SELECT {MEDIA_COLUMNS} FROM media WHERE id = ? AND trash_id IS NULL"
    )))
    .bind(id)
    .fetch_optional(&s.db)
    .await?
    .ok_or_else(|| ApiError::missing(crate::error::missing::FILE))
}

/// Bucket key of `sha` if `p` may read it; hot path, plain queries.
pub async fn blob_readable(s: &AppState, p: &Principal, sha: &str) -> ApiResult<Option<String>> {
    if let Some(screen) = p.guest_screen_id.as_deref() {
        crate::limits::admit_guest_read(s, p)?;
        return guest_blob_readable(s, screen, sha).await;
    }
    // Which media rows the caller may read; ?2 is the device's node id or the person's space ids.
    let (scope, who) = if p.is_device() {
        (
            "m.id IN (
                SELECT pm.media_id FROM playlist_media pm
                JOIN playlists pl ON pl.id = pm.playlist_id
                JOIN media own ON own.id = pm.media_id AND own.space_id = pl.space_id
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
            let scope = "m.id IN (SELECT pm.media_id FROM playlist_media pm
                JOIN playlists pl ON pl.id = pm.playlist_id
                JOIN media own ON own.id = pm.media_id AND own.space_id = pl.space_id
                WHERE pl.id IN (SELECT value FROM json_each(?2)))";
            return blob_in_scope(s, p, sha, scope, &serde_json::to_string(&brought)?).await;
        }
    }
    Ok(None)
}

/// A guest sees pictures only: thumbnails of what its screen can play, and the logos that screen
/// shows. Never the media itself.
async fn guest_blob_readable(
    s: &AppState,
    screen_id: &str,
    sha: &str,
) -> ApiResult<Option<String>> {
    if !bucket_blob_known(s, sha).await? {
        return Ok(None);
    }
    let w = crate::reach::World::load(s).await?;
    let screen = crate::routes::screens::fetch_row(s, screen_id).await?;
    let groups = w.groups_of(&screen.id);
    let entries = crate::schedule::entries_for_screen(s, &screen.id, &groups).await?;
    let playlists =
        crate::schedule::playable(&w, &screen, &entries, &s.org_tz(), chrono::Utc::now());
    let (found,): (bool,) = sqlx::query_as(
        "SELECT EXISTS (
             SELECT 1 FROM playlist_media pm
             JOIN playlists pl ON pl.id = pm.playlist_id
             JOIN media m ON m.id = pm.media_id AND m.space_id = pl.space_id
             WHERE pl.id IN (SELECT value FROM json_each(?2))
               AND m.missing_at IS NULL AND m.thumbnail_sha256 = ?1)
         OR EXISTS (SELECT 1 FROM settings WHERE key IN ('org_logo_light', 'org_logo_dark', 'org_icon_light', 'org_icon_dark') AND value = ?1)
         OR EXISTS (
             SELECT 1 FROM spaces sp
             WHERE (sp.logo_light_sha256 = ?1 OR sp.logo_dark_sha256 = ?1)
               AND (sp.everyone OR EXISTS (
                   SELECT 1 FROM screen_spaces ss WHERE ss.screen_id = ?3 AND ss.space_id = sp.id)))",
    )
    .bind(sha)
    .bind(serde_json::to_string(&playlists)?)
    .bind(screen_id)
    .fetch_one(&s.db)
    .await?;
    Ok(found.then(|| bucket_blob_key(sha)))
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
    // Floor plans are people-only; logos use `logo_readable`.
    let org_wide = if p.is_device() {
        "0"
    } else {
        "EXISTS (SELECT 1 FROM floor_plans WHERE image_sha256 = ?1)
         OR EXISTS (SELECT 1 FROM settings st, json_each(st.value, '$.logos') l
                    WHERE st.key = 'org_brand' AND l.value ->> '$.sha256' = ?1)"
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
pub(crate) async fn logo_readable(s: &AppState, p: &Principal, sha: &str) -> ApiResult<bool> {
    if !bucket_blob_known(s, sha).await? {
        return Ok(false);
    }
    let org = "EXISTS (SELECT 1 FROM settings WHERE key IN ('org_logo_light', 'org_logo_dark', 'org_icon_light', 'org_icon_dark') AND value = ?1)";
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
        return Err(ApiError::bad_request(format!(
            "The {field} checksum isn't valid. Update the app and try again."
        ))
        .because("sha256_invalid")
        .with("field", field));
    }
    if !bucket_blob_valid(s, sha).await? {
        return Err(ApiError::unprocessable(
            "blob_missing",
            "The logo hasn't finished uploading. Upload it again, then save.",
        )
        .because("logo")
        .with("field", field));
    }
    if bucket_blob_size(s, sha)
        .await?
        .is_some_and(|n| n > LOGO_MAX_BYTES)
    {
        return Err(ApiError::unprocessable(
            "logo_too_large",
            "The logo is over 1 MiB. Pick a smaller image.",
        )
        .with("field", field)
        .with("max_bytes", LOGO_MAX_BYTES));
    }
    Ok(())
}

/// Stores a small org-level blob the server received itself, counted like any upload.
/// The caller has checked its size and type. Returns its SHA-256.
pub async fn store_org_blob(s: &AppState, p: &Principal, bytes: Vec<u8>) -> ApiResult<String> {
    let sha = crate::util::sha256_hex(&bytes);
    let size = bytes.len() as i64;
    let bucket = s.storage()?;
    let key = bucket_blob_key(&sha);
    let present = bucket.head(&key).await?.is_some_and(|(n, _)| n == size);
    {
        let _gate = s.media_gate.lock().await;
        if !bucket_blob_known(s, &sha).await? {
            ensure_server_room(s, size, None).await?;
            if !present {
                ensure_person_room_in(s, p, None, size, None).await?;
            }
        }
        let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
        crate::routes::blobs::require_fresh_blob_access(&mut tx, s, p, None, size).await?;
        sqlx::query(
            "INSERT INTO bucket_blobs (sha256, space_id, size, created_at, created_by, pending) VALUES (?1, NULL, ?2, ?3, ?4, ?5)
             ON CONFLICT (sha256) DO UPDATE SET size = MAX(size, excluded.size)",
        )
        .bind(&sha)
        .bind(size)
        .bind(crate::util::now())
        .bind(&p.subject)
        .bind(!present)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    }
    if !present {
        bucket.put_checked(&key, &sha, bytes).await?;
    }
    sqlx::query("UPDATE bucket_blobs SET pending = 0 WHERE sha256 = ?")
        .bind(&sha)
        .execute(&s.db)
        .await?;
    Ok(sha)
}

/// Key of a thumbnail, floor plan image or logo.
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

/// The folder at a space's top level where the editor keeps slides' pictures.
pub const RENDER_FOLDER: &str = "Slides";

/// Marks a top-level "Slides" folder as the renders' own, hidden while it holds nothing else.
pub async fn mark_render_folder(s: &AppState, folder_id: &str) -> ApiResult<()> {
    sqlx::query(
        "UPDATE media_folders SET slide_renders = 1
         WHERE id = ? AND parent_id IS NULL AND name = ?2 COLLATE NOCASE",
    )
    .bind(folder_id)
    .bind(RENDER_FOLDER)
    .execute(&s.db)
    .await?;
    Ok(())
}

/// Folders that only hold slides' pictures, or nothing: not shown to anyone.
pub async fn hidden_folders(s: &AppState) -> ApiResult<HashSet<String>> {
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM media_folders f WHERE slide_renders = 1
           AND NOT EXISTS (SELECT 1 FROM media m
               WHERE m.folder_id = f.id AND m.slide_render = 0 AND m.trash_id IS NULL)
           AND NOT EXISTS (SELECT 1 FROM media_folders c WHERE c.parent_id = f.id)
           AND NOT EXISTS (SELECT 1 FROM playlists p WHERE p.folder_id = f.id)
           AND NOT EXISTS (SELECT 1 FROM soundtracks t WHERE t.folder_id = f.id)",
    )
    .fetch_all(&s.db)
    .await?;
    Ok(ids.into_iter().collect())
}

/// Marks slides' pictures in data imported from before they had a mark.
pub async fn tag_slide_renders(conn: &mut sqlx::SqliteConnection) -> sqlx::Result<()> {
    sqlx::raw_sql(include_str!("../../migrations/0058_tag_slide_renders.sql"))
        .execute(conn)
        .await?;
    Ok(())
}

/// A person making a top-level folder by the name of a hidden one gets that one, now in sight.
pub async fn adopt_hidden_folder(
    s: &AppState,
    p: &Principal,
    space_id: &str,
    name: &str,
) -> ApiResult<Option<String>> {
    let hidden = hidden_folders(s).await?;
    let found: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, name FROM media_folders WHERE space_id = ? AND parent_id IS NULL",
    )
    .bind(space_id)
    .fetch_all(&s.db)
    .await?;
    let Some((id, _)) = found
        .into_iter()
        .find(|(id, n)| hidden.contains(id) && n.eq_ignore_ascii_case(name))
    else {
        return Ok(None);
    };
    drop(crate::auth::begin_space_edit(s, p, space_id).await?);
    sqlx::query("UPDATE media_folders SET slide_renders = 0 WHERE id = ?")
        .bind(&id)
        .execute(&s.db)
        .await?;
    notify_media_changed(s, space_id, None);
    Ok(Some(id))
}

/// How long a render nothing uses is kept, so Undo and Recently Deleted still find it.
const RENDER_GRACE_HOURS: i64 = 24;

/// Anything that still names a file: playlists, a slide's design, soundtracks, templates and
/// deleted playlists that can still be restored.
const MEDIA_USED: &str = "(id IN (SELECT media_id FROM playlist_uses)
    OR id IN (SELECT media_id FROM playlist_source_media)
    OR id IN (SELECT media_id FROM soundtrack_media)
    OR id IN (SELECT media_id FROM template_media)
    OR id IN (SELECT j.value FROM trash t, json_each(t.data, '$.media') j)
    OR id IN (SELECT j.value FROM trash t, json_each(t.data, '$.design_media') j))";

/// Deletes slides' pictures that nothing has used for a day: a deleted slide's, and those a
/// later drawing replaced. Only renders, never a file someone added.
pub async fn sweep_renders(s: &AppState, at: chrono::DateTime<chrono::Utc>) -> ApiResult<usize> {
    let _gate = s.media_gate.lock().await;
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE media SET render_unused_at = NULL
         WHERE slide_render = 1 AND render_unused_at IS NOT NULL AND {MEDIA_USED}"
    )))
    .execute(&mut *tx)
    .await?;
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE media SET render_unused_at = ?
         WHERE slide_render = 1 AND render_unused_at IS NULL AND trash_id IS NULL
           AND NOT {MEDIA_USED}"
    )))
    .bind(crate::util::stamp(at))
    .execute(&mut *tx)
    .await?;
    let gone: Vec<(String, String, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "DELETE FROM media WHERE slide_render = 1 AND trash_id IS NULL AND render_unused_at <= ?
           AND NOT {MEDIA_USED}
         RETURNING id, object_key, space_id"
    )))
    .bind(crate::util::stamp(
        at - chrono::Duration::hours(RENDER_GRACE_HOURS),
    ))
    .fetch_all(&mut *tx)
    .await?;
    for (id, _, _) in &gone {
        notices::resolve_media_missing(&mut tx, id).await?;
    }
    tx.commit().await?;
    for (id, key, _) in &gone {
        if let Err(e) = release_object(s, key, id).await {
            tracing::warn!("deleting slide picture {key}: {}", e.message);
        }
    }
    for space in gone.iter().map(|g| &g.2).collect::<HashSet<_>>() {
        notify_media_changed(s, space, None);
    }
    Ok(gone.len())
}

/// Deletes a storage object unless another media row still uses it.
/// The caller must hold `media_gate`.
pub async fn release_object(s: &AppState, object_key: &str, except: &str) -> ApiResult<()> {
    let shared: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM media WHERE object_key = ? AND id != ? AND (missing_at IS NULL OR trash_id IS NOT NULL))",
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

/// Moves a media file to Recently Deleted. Its bytes stay until it is purged; playlists and
/// soundtracks that use it show it as missing.
pub async fn delete_media(s: &AppState, p: &Principal, id: &str) -> ApiResult<()> {
    let gate = s.media_gate.lock().await;
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    let m: Option<Media> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {MEDIA_COLUMNS} FROM media WHERE id = ? AND trash_id IS NULL"
    )))
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let m = m.ok_or_else(|| ApiError::missing(crate::error::missing::FILE))?;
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
    // Already missing: there are no bytes to keep.
    if m.missing_at.is_some() {
        tx.commit().await?;
        drop(gate);
        return sweep_missing(s).await;
    }
    let entry = add_entry(&mut tx, p, &m.space_id, TrashKind::File, &m.name).await?;
    let gone = trash_file(&mut tx, m, &entry).await?;
    tx.commit().await?;
    drop(gate);
    announce_trashed(s, p, &gone).await?;
    let m = &gone.media;
    audit_content(
        s,
        Some(p),
        "content.deleted",
        &entry,
        TrashKind::File,
        &m.name,
        &m.space_id,
    )
    .await;
    Ok(())
}

/// Id, space and last editor of a playlist or soundtrack.
type User = (String, String, Option<String>);

/// A file just moved to Recently Deleted, and who has to hear about it once that commits.
pub(crate) struct Trashed {
    media: Media,
    playlists: Vec<User>,
    soundtracks: Vec<User>,
}

pub(crate) async fn trash_file(
    conn: &mut sqlx::SqliteConnection,
    media: Media,
    entry: &str,
) -> ApiResult<Trashed> {
    let playlists: Vec<User> = sqlx::query_as(
        "SELECT pl.id, pl.space_id, pl.updated_by FROM playlist_uses pm JOIN playlists pl ON pl.id = pm.playlist_id WHERE pm.media_id = ?",
    )
    .bind(&media.id)
    .fetch_all(&mut *conn)
    .await?;
    let soundtracks: Vec<User> = sqlx::query_as(
        "SELECT st.id, st.space_id, st.updated_by FROM soundtrack_media sm JOIN soundtracks st ON st.id = sm.soundtrack_id WHERE sm.media_id = ?",
    )
    .bind(&media.id)
    .fetch_all(&mut *conn)
    .await?;
    sqlx::query(
        "UPDATE media SET missing_at = ?, trash_id = ?, trash_folder_id = folder_id, folder_id = NULL WHERE id = ?",
    )
    .bind(now())
    .bind(entry)
    .bind(&media.id)
    .execute(&mut *conn)
    .await?;
    Ok(Trashed {
        media,
        playlists,
        soundtracks,
    })
}

/// Notices, version bumps and pushes for a trashed file.
pub(crate) async fn announce_trashed(s: &AppState, p: &Principal, t: &Trashed) -> ApiResult<()> {
    let m = &t.media;
    let playlist_ids: Vec<&String> = t.playlists.iter().map(|u| &u.0).collect();
    let mut subs: Vec<&str> = t
        .playlists
        .iter()
        .chain(t.soundtracks.iter())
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
    for (pl, space, _) in &t.playlists {
        bump_playlist(s, pl, space).await?;
    }
    for (st, _, _) in &t.soundtracks {
        bump_soundtrack(s, st).await?;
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
        "DELETE FROM media WHERE missing_at IS NOT NULL AND trash_id IS NULL
           AND id NOT IN (SELECT media_id FROM playlist_uses)
           AND id NOT IN (SELECT j.value FROM trash t, json_each(t.data, '$.media') j WHERE t.kind = 'playlist')
           AND id NOT IN (SELECT media_id FROM soundtrack_media)
           AND id NOT IN (SELECT media_id FROM template_media)
         RETURNING id, thumbnail_sha256",
    )
    .fetch_all(&s.db)
    .await?;
    for (id, thumb) in gone {
        notices::resolve_media_missing(&mut *s.db.acquire().await?, &id).await?;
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

/// How many of a playlist's items and section backdrops show or name any of `ids`.
fn uses(items: &str, sections: &str, ids: &HashSet<String>) -> i64 {
    let count = |json: &str| {
        serde_json::from_str::<Vec<serde_json::Value>>(json)
            .unwrap_or_default()
            .iter()
            .filter(|v| {
                let mut named = HashSet::new();
                crate::canvas::ids_in(v, &mut named);
                named.iter().any(|id| ids.contains(id))
            })
            .count() as i64
    };
    count(items) + count(sections)
}

/// Playlists, soundtracks and templates using any of `media_ids`, for the delete confirmation.
pub async fn usage(
    s: &AppState,
    p: &Principal,
    media_ids: &[String],
) -> ApiResult<serde_json::Value> {
    let wanted = serde_json::to_string(media_ids)?;
    type Row = (String, String, String, String, String, String);
    let rows: Vec<Row> = sqlx::query_as(
        "SELECT pl.id, pl.name, pl.space_id, sp.name, pl.items, pl.sections FROM playlists pl
         JOIN spaces sp ON sp.id = pl.space_id
         WHERE pl.id IN (SELECT playlist_id FROM playlist_uses
                         WHERE media_id IN (SELECT value FROM json_each(?)))",
    )
    .bind(&wanted)
    .fetch_all(&s.db)
    .await?;
    // A playlist in Recently Deleted still holds its files: putting it back needs them.
    let deleted_rows: Vec<Row> = sqlx::query_as(
        "SELECT t.data ->> '$.playlist.id', t.name, t.space_id, sp.name,
                t.data ->> '$.playlist.items', COALESCE(t.data ->> '$.playlist.sections', '[]')
         FROM trash t JOIN spaces sp ON sp.id = t.space_id
         WHERE t.kind = 'playlist' AND EXISTS (SELECT 1 FROM json_each(t.data, '$.media') j
             WHERE j.value IN (SELECT value FROM json_each(?)))",
    )
    .bind(&wanted)
    .fetch_all(&s.db)
    .await?;
    let ids: HashSet<String> = media_ids.iter().cloned().collect();
    let st_rows: Vec<(String, String, String, String, String)> = sqlx::query_as(
        "SELECT st.id, st.name, st.space_id, sp.name, sm.media_id FROM soundtrack_media sm
         JOIN soundtracks st ON st.id = sm.soundtrack_id JOIN spaces sp ON sp.id = st.space_id
         WHERE sm.media_id IN (SELECT value FROM json_each(?))",
    )
    .bind(&wanted)
    .fetch_all(&s.db)
    .await?;
    let template_rows: Vec<(String, String, String, String, String)> = sqlx::query_as(
        "SELECT t.id, t.name, t.space_id, sp.name, tm.media_id FROM template_media tm
         JOIN templates t ON t.id = tm.template_id JOIN spaces sp ON sp.id = t.space_id
         WHERE tm.media_id IN (SELECT value FROM json_each(?))",
    )
    .bind(&wanted)
    .fetch_all(&s.db)
    .await?;
    let count = media_ids.len();
    let named = |rows: Vec<(String, String, String, String, String)>| -> Vec<serde_json::Value> {
        rows.into_iter()
            .map(|(id, name, space, space_name, mid)| {
                json!({ "id": id, "name": name, "space_id": space, "space_name": space_name, "media_id": mid,
                        "member": p.role_in(&space).is_some() })
            })
            .collect()
    };
    let soundtracks = named(st_rows);
    let templates = named(template_rows);
    let rows: Vec<(Row, bool, bool)> = rows
        .into_iter()
        .map(|r| (r, false))
        .chain(deleted_rows.into_iter().map(|r| (r, true)))
        .map(|(r, deleted)| {
            let member = p.role_in(&r.2).is_some();
            (r, member, deleted)
        })
        .collect();
    // CPU-bound parsing on owned rows; run on blocking thread.
    tokio::task::spawn_blocking(move || {
        let mut list: Vec<serde_json::Value> = rows
            .into_iter()
            .map(|((id, name, space, space_name, items, sections), member, deleted)| {
                let items = uses(&items, &sections, &ids);
                json!({ "id": id, "name": name, "space_id": space, "space_name": space_name, "items": items, "member": member,
                        "deleted": deleted })
            })
            .collect();
        list.sort_by(|a, b| {
            (a["space_name"].as_str(), a["name"].as_str()).cmp(&(b["space_name"].as_str(), b["name"].as_str()))
        });
        json!({ "media_count": count, "playlists": list, "soundtracks": soundtracks, "templates": templates })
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
