use crate::error::ApiQuery;

use std::collections::HashMap;

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    access,
    auth::{Principal, SpaceRole},
    canvas,
    error::{ApiError, ApiJson, ApiResult},
    library::{self, Access, SpaceRow, Tree},
    models::{Media, MediaInput, MediaPatch, MEDIA_COLUMNS},
    state::AppState,
    storage::{S3, S3_MAX_OBJECT},
    util::{check_sha, new_id, now},
};

mod uploads;
pub use uploads::*;

#[derive(Deserialize)]
pub struct ListQuery {
    folder_id: Option<String>,
    space_id: Option<String>,
    kind: Option<String>,
    source_sha256: Option<String>,
    source_fingerprint: Option<String>,
    /// Slides' own pictures, which only an editor drawing them needs.
    include_renders: Option<bool>,
    limit: Option<i64>,
    offset: Option<i64>,
}

pub async fn list(
    State(s): State<AppState>,
    p: Principal,
    ApiQuery(q): ApiQuery<ListQuery>,
) -> ApiResult<Json<Vec<Media>>> {
    super::assignments::require_user(&p)?;
    let _heavy = crate::limits::heavy(&s, &p).await?;
    if let Some(h) = &q.source_sha256 {
        check_sha(h)?;
    }
    if let Some(h) = &q.source_fingerprint {
        check_sha(h)?;
    }
    if let Some(space) = &q.space_id {
        access::require_space(&p, space, SpaceRole::Operator)?;
    }
    if let Some(f) = &q.folder_id {
        let tree = Tree::load(&s).await?;
        tree.get(f)?;
        access::require_folder(&p, &tree, f, Access::View)?;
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
    let limit = q.limit.unwrap_or(20_000).clamp(1, 20_000);
    let offset = q.offset.unwrap_or(0).max(0);
    let rows: Vec<Media> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {MEDIA_COLUMNS} FROM media
         WHERE trash_id IS NULL
           AND (?1 IS NULL OR folder_id = ?1)
           AND (?2 IS NULL OR kind = ?2)
           AND (?3 IS NULL OR source_sha256 = ?3)
           AND (?4 IS NULL OR space_id = ?4)
           AND (?5 IS NULL OR source_fingerprint = ?5)
           AND (?6 IS NULL OR space_id IN (SELECT value FROM json_each(?6)))
           AND (?9 OR slide_render = 0)
         ORDER BY path COLLATE NOCASE
         LIMIT ?7 OFFSET ?8"
    )))
    .bind(&q.folder_id)
    .bind(&q.kind)
    .bind(&q.source_sha256)
    .bind(&q.space_id)
    .bind(&q.source_fingerprint)
    .bind(&space_filter_json)
    .bind(limit)
    .bind(offset)
    .bind(q.include_renders.unwrap_or(false))
    .fetch_all(&s.db)
    .await?;
    Ok(Json(
        rows.into_iter()
            .filter_map(|m| {
                let a = access::media_access(&p, &m.space_id, m.missing_at.is_some())?;
                Some(m.with_access(a))
            })
            .collect(),
    ))
}

async fn visible(s: &AppState, p: &Principal, id: &str) -> ApiResult<(Media, &'static str)> {
    super::assignments::require_user(p)?;
    let m = library::fetch_media(s, id).await?;
    let access = access::media_access(p, &m.space_id, m.missing_at.is_some())
        .ok_or_else(|| ApiError::missing(crate::error::missing::FILE))?;
    Ok((m, access))
}

pub async fn get(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<Json<Media>> {
    let (m, access) = visible(&s, &p, &id).await?;
    Ok(Json(m.with_access(access)))
}

pub async fn usage(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let _heavy = crate::limits::heavy(&s, &p).await?;
    let (m, _) = visible(&s, &p, &id).await?;
    Ok(Json(library::usage(&s, &p, &[m.id]).await?))
}

fn file_name_taken() -> ApiError {
    ApiError::conflict(
        "name_taken",
        "That folder already has a file with that name. Use a different name.",
    )
    .because("file")
}

fn file_deleted() -> ApiError {
    ApiError::unprocessable(
        "media_missing",
        "That file was deleted. Refresh and pick another.",
    )
}

fn mime_missing() -> ApiError {
    ApiError::bad_request("The file type is missing. Try uploading the file again.")
        .because("mime_required")
}

async fn name_free(
    s: &AppState,
    folder_id: &str,
    name: &str,
    except: Option<&str>,
) -> ApiResult<()> {
    let taken: Option<String> =
        sqlx::query_scalar("SELECT id FROM media WHERE folder_id = ? AND name = ? COLLATE NOCASE AND id != COALESCE(?, '')")
            .bind(folder_id)
            .bind(name)
            .bind(except)
            .fetch_optional(&s.db)
            .await?;
    match taken {
        Some(_) => Err(file_name_taken()),
        None => Ok(()),
    }
}

/// Space, cleaned name, and display path for a file in a writable folder.
async fn target(
    s: &AppState,
    p: &Principal,
    folder_id: &str,
    name: &str,
) -> ApiResult<(SpaceRow, String, String)> {
    super::assignments::require_user(p)?;
    let name = library::check_name(name)?;
    let tree = Tree::load(s).await?;
    let folder = tree.get(folder_id)?;
    access::require_folder(p, &tree, folder_id, Access::Edit)?;
    let space = library::space(s, &folder.space_id).await?;
    let path = format!("{}/{name}", tree.path(folder_id));
    Ok((space, name, path))
}

async fn check_thumbnail(s: &AppState, thumbnail: Option<&str>) -> ApiResult<()> {
    let Some(t) = thumbnail else { return Ok(()) };
    check_sha(t)?;
    if !library::bucket_blob_valid(s, t).await? {
        return Err(ApiError::unprocessable(
            "blob_missing",
            "The thumbnail hasn't finished uploading. Try the upload again.",
        )
        .because("thumbnail"));
    }
    Ok(())
}

fn taken_or(e: sqlx::Error) -> ApiError {
    match &e {
        sqlx::Error::Database(d) if d.is_unique_violation() => file_name_taken(),
        _ => e.into(),
    }
}

async fn check_media_caps(s: &AppState, p: &Principal) -> ApiResult<()> {
    crate::limits::quota(
        s,
        "SELECT COUNT(*) FROM media WHERE trash_id IS NULL",
        crate::limits::MAX_MEDIA,
        "media files",
    )
    .await?;
    crate::limits::quota_for_person(
        s,
        p,
        "SELECT COUNT(*) FROM media WHERE created_by = ? AND trash_id IS NULL AND slide_render = 0",
        s.cfg.max_media_per_person,
        "media files",
    )
    .await
}

pub async fn create(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<MediaInput>,
) -> ApiResult<(StatusCode, Json<Media>)> {
    check_sha(&input.sha256)?;
    check_media_caps(&s, &p).await?;
    if input.mime.trim().is_empty() {
        return Err(mime_missing());
    }
    let (space, name, path) = target(&s, &p, &input.folder_id, &input.name).await?;
    name_free(&s, &input.folder_id, &name, None).await?;
    if let Some(h) = &input.source_sha256 {
        check_sha(h)?;
    }
    if let Some(h) = &input.source_fingerprint {
        check_sha(h)?;
    }
    check_thumbnail(&s, input.thumbnail_sha256.as_deref()).await?;
    let b = s.storage()?;
    let targets = own_targets(
        &s,
        &p.subject,
        &input.folder_id,
        Some(&name),
        None,
        &input.sha256,
    )
    .await?;
    let (key, size, sha_verified) = uploaded(&b, &targets).await?;
    // Hold `media_gate`. An upload registers once and can't be swept. No bucket checks under it.
    let gate = s.media_gate.lock().await;
    require_target(&s, &key).await?;
    let id = new_id();
    let render = input.slide_render && input.kind.as_str() == "image";
    let mut tx = crate::auth::begin_space_edit(&s, &p, &space.id).await?;
    sqlx::query(
        "INSERT INTO media (id, space_id, folder_id, name, path, object_key, kind, sha256, mime, width, height, duration_ms,
            codec, hdr, frame_rate, source_filename, source_sha256, source_fingerprint, thumbnail_sha256, size, created_by, created_at,
            sha_verified, slide_render)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&space.id)
    .bind(&input.folder_id)
    .bind(&name)
    .bind(&path)
    .bind(&key)
    .bind(input.kind.as_str())
    .bind(&input.sha256)
    .bind(input.mime.trim())
    .bind(input.width)
    .bind(input.height)
    .bind(input.duration_ms)
    .bind(&input.codec)
    .bind(input.hdr)
    .bind(input.frame_rate)
    .bind(&input.source_filename)
    .bind(input.source_sha256.as_ref().unwrap_or(&input.sha256))
    .bind(&input.source_fingerprint)
    .bind(&input.thumbnail_sha256)
    .bind(size)
    // API-key media belongs to its person, so all that person's keys share one cap.
    .bind(p.person())
    .bind(now())
    .bind(sha_verified)
    .bind(render)
    .execute(&mut *tx)
    .await
    .map_err(taken_or)?;
    tx.commit().await?;
    if render {
        library::mark_render_folder(&s, &input.folder_id).await?;
    }
    forget_target(&s, &key).await?;
    drop(gate);
    library::notify_media_changed(&s, &space.id, Some(&input.folder_id));
    Ok((
        StatusCode::CREATED,
        Json(library::fetch_media(&s, &id).await?.with_access("edit")),
    ))
}

async fn editable(s: &AppState, p: &Principal, id: &str) -> ApiResult<(Media, Tree)> {
    super::assignments::require_user(p)?;
    let m = library::fetch_media(s, id).await?;
    // Not a file anyone manages: it goes with its slide.
    if m.slide_render {
        return Err(ApiError::missing(crate::error::missing::FILE));
    }
    let tree = Tree::load(s).await?;
    match &m.folder_id {
        Some(f) => access::require_folder(p, &tree, f, Access::Edit)?,
        None => {
            access::require_space(p, &m.space_id, SpaceRole::Editor)?;
            return Err(file_deleted());
        }
    }
    Ok((m, tree))
}

/// Renames or moves a file without moving bytes. A folder in another space moves the file.
pub async fn patch(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<MediaPatch>,
) -> ApiResult<Json<Media>> {
    // Hold `media_gate` so no playlist can start using the file while it changes space.
    let _gate = s.media_gate.lock().await;
    let (m, tree) = editable(&s, &p, &id).await?;
    let old_folder = m.folder_id.clone().unwrap_or_default();
    let folder = input
        .folder_id
        .clone()
        .unwrap_or_else(|| old_folder.clone());
    let name = match &input.name {
        Some(n) => library::check_name(n)?,
        None => m.name.clone(),
    };
    if folder == old_folder && name == m.name {
        return Ok(Json(m.with_access("edit")));
    }
    let dest = tree.get(&folder)?;
    access::require_folder(&p, &tree, &folder, Access::Edit)?;
    name_free(&s, &folder, &name, Some(&m.id)).await?;
    if dest.space_id != m.space_id {
        let users: Vec<String> = sqlx::query_scalar(
            "SELECT pl.id FROM playlist_uses pm JOIN playlists pl ON pl.id = pm.playlist_id
             WHERE pm.media_id = ?1 AND pl.space_id = ?2
             UNION SELECT t.data ->> '$.playlist.id' FROM trash t, json_each(t.data, '$.media') j
             WHERE j.value = ?1 AND t.space_id = ?2 AND t.kind = 'playlist' ORDER BY 1",
        )
        .bind(&m.id)
        .bind(&m.space_id)
        .fetch_all(&s.db)
        .await?;
        let st_users: Vec<String> = sqlx::query_scalar(
            "SELECT st.id FROM soundtrack_media sm JOIN soundtracks st ON st.id = sm.soundtrack_id
             WHERE sm.media_id = ? AND st.space_id = ? ORDER BY st.id",
        )
        .bind(&m.id)
        .bind(&m.space_id)
        .fetch_all(&s.db)
        .await?;
        let templates: Vec<String> = sqlx::query_scalar(
            "SELECT t.id FROM template_media tm JOIN templates t ON t.id = tm.template_id
             WHERE tm.media_id = ? AND t.space_id = ? ORDER BY t.id",
        )
        .bind(&m.id)
        .bind(&m.space_id)
        .fetch_all(&s.db)
        .await?;
        if !users.is_empty() || !st_users.is_empty() || !templates.is_empty() {
            return Err(ApiError::conflict(
                "media_in_use",
                "Playlists, soundtracks or templates use this file, or a playlist in Recently Deleted does. Copy it instead of moving it.",
            )
            .with("playlist_ids", users)
            .with("soundtrack_ids", st_users)
            .with("template_ids", templates));
        }
        if !library::space_holds_object(&s, &dest.space_id, &m.object_key).await? {
            let space = library::space(&s, &dest.space_id).await?;
            library::ensure_space_room(&s, &space, m.size, None).await?;
        }
    }
    let path = format!("{}/{name}", tree.path(&folder));
    let mut tx = crate::auth::begin_space_edit(&s, &p, &m.space_id).await?;
    if dest.space_id != m.space_id {
        crate::auth::require_fresh_space_role_conn(
            &mut tx,
            &s,
            &p,
            &dest.space_id,
            crate::auth::SpaceRole::Editor,
        )
        .await?;
    }
    if p.kind == crate::auth::Kind::User {
        crate::auth::require_fresh_user_conn(&mut tx, &p).await?;
    }
    sqlx::query("UPDATE media SET space_id = ?, folder_id = ?, name = ?, path = ? WHERE id = ?")
        .bind(&dest.space_id)
        .bind(&folder)
        .bind(&name)
        .bind(&path)
        .bind(&m.id)
        .execute(&mut *tx)
        .await
        .map_err(taken_or)?;
    tx.commit().await?;
    library::notify_media_changed(&s, &m.space_id, Some(&old_folder));
    if folder != old_folder {
        library::notify_media_changed(&s, &dest.space_id, Some(&folder));
    }
    Ok(Json(
        library::fetch_media(&s, &id).await?.with_access("edit"),
    ))
}

/// `name`, or `name` with a number before its extension, if not already taken.
async fn unused_name(s: &AppState, folder_id: &str, name: &str) -> ApiResult<String> {
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, format!(".{ext}")),
        _ => (name, String::new()),
    };
    let mut candidate = name.to_string();
    for n in 2..1000 {
        if name_free(s, folder_id, &candidate, None).await.is_ok() {
            return Ok(candidate);
        }
        let suffix = format!(" {n}{ext}");
        let mut cut = stem.len().min(255usize.saturating_sub(suffix.len()));
        while !stem.is_char_boundary(cut) {
            cut -= 1;
        }
        candidate = format!("{}{suffix}", &stem[..cut]);
    }
    name_free(s, folder_id, &candidate, None).await?;
    Ok(candidate)
}

/// A folder name made from the copied item's name.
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

/// Gives `dest_space` the present files in `used`, reusing held objects. Returns old id to new id.
/// Everything that can fail is checked before writing.
pub(super) async fn copy_into_space(
    s: &AppState,
    p: &Principal,
    used: &[Media],
    dest_space: &crate::library::SpaceRow,
    source_name: &str,
) -> ApiResult<HashMap<String, String>> {
    let mut map: HashMap<String, String> = HashMap::new();
    let mut to_copy: Vec<&Media> = vec![];
    let mut new_bytes: HashMap<&str, i64> = HashMap::new();
    for m in used.iter().filter(|m| m.missing_at.is_none()) {
        // Access to the source item doesn't grant access to files from another space.
        if !access::can_see_space(p, &m.space_id) {
            return Err(access::media_not_addable(&m.id, &dest_space.id));
        }
        let held: Option<String> = sqlx::query_scalar(
            "SELECT id FROM media WHERE space_id = ? AND object_key = ? AND missing_at IS NULL
             ORDER BY id != ?, created_at LIMIT 1",
        )
        .bind(&dest_space.id)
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
        library::ensure_space_room(s, dest_space, new_bytes.values().sum(), None).await?;
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media")
            .fetch_one(&s.db)
            .await?;
        let mine: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM media WHERE created_by = ? AND slide_render = 0",
        )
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
                "Copying would pass the media file limit. Delete some files and try again.",
            )
            .with("what", "media files")
            .with("max", max));
        }
        crate::limits::charge_rows(s, p, to_copy.len())?;
        // Rows that share an object share the copy too.
        let mut by_key: HashMap<&str, String> = HashMap::new();
        // Slides' pictures go to the folder the editor keeps them in, not in with the files.
        for (renders, folder_name) in [
            (false, folder_name(source_name)),
            (true, library::RENDER_FOLDER.to_string()),
        ] {
            let batch: Vec<&Media> = to_copy
                .iter()
                .copied()
                .filter(|m| m.slide_render == renders)
                .collect();
            if batch.is_empty() {
                continue;
            }
            let folder =
                super::media_folders::landing_folder(s, p, &dest_space.id, &folder_name).await?;
            if renders {
                library::mark_render_folder(s, &folder).await?;
            }
            let tree = Tree::load(s).await?;
            let path = tree.path(&folder);
            for m in batch {
                let new = match by_key.get(m.object_key.as_str()) {
                    Some(new) => new.clone(),
                    None => super::media::copy_row(s, p, m, &dest_space.id, &folder, &path).await?,
                };
                by_key.insert(&m.object_key, new.clone());
                map.insert(m.id.clone(), new);
            }
            library::notify_media_changed(s, &dest_space.id, Some(&folder));
        }
    }
    Ok(map)
}

/// Adds a row for the same object in `folder_id`. Returns id. `media_gate` must be held.
pub(super) async fn copy_row(
    s: &AppState,
    p: &Principal,
    source: &Media,
    space_id: &str,
    folder_id: &str,
    folder_path: &str,
) -> ApiResult<String> {
    let name = unused_name(s, folder_id, &source.name).await?;
    let id = new_id();
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    crate::auth::require_fresh_key_conn(&mut tx, p).await?;
    crate::auth::require_fresh_space_role_conn(
        &mut tx,
        s,
        p,
        &source.space_id,
        crate::auth::SpaceRole::Operator,
    )
    .await?;
    crate::auth::require_fresh_space_role_conn(
        &mut tx,
        s,
        p,
        space_id,
        crate::auth::SpaceRole::Editor,
    )
    .await?;
    if p.kind == crate::auth::Kind::User {
        crate::auth::require_fresh_user_conn(&mut tx, p).await?;
    }
    let done = sqlx::query(
        "INSERT INTO media (id, space_id, folder_id, name, path, object_key, kind, sha256, mime, width, height, duration_ms,
            codec, hdr, frame_rate, source_filename, source_sha256, source_fingerprint, thumbnail_sha256, size, created_by, created_at,
            sha_verified, slide_render)
         SELECT ?, ?, ?, ?, ?, object_key, kind, sha256, mime, width, height, duration_ms, codec, hdr, frame_rate,
            source_filename, source_sha256, source_fingerprint, thumbnail_sha256, size, ?, ?, sha_verified, slide_render
         FROM media WHERE id = ? AND missing_at IS NULL",
    )
    .bind(&id)
    .bind(space_id)
    .bind(folder_id)
    .bind(&name)
    .bind(format!("{folder_path}/{name}"))
    .bind(p.person())
    .bind(now())
    .bind(&source.id)
    .execute(&mut *tx)
    .await
    .map_err(taken_or)?;
    if done.rows_affected() == 0 {
        return Err(ApiError::missing(crate::error::missing::FILE));
    }
    tx.commit().await?;
    Ok(id)
}

#[derive(Deserialize)]
pub struct CopyInput {
    folder_id: String,
}

/// Copies a file into a folder of any space the caller edits. No bytes are copied.
pub async fn copy(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<CopyInput>,
) -> ApiResult<(StatusCode, Json<Media>)> {
    let (_, _) = visible(&s, &p, &id).await?;
    let tree = Tree::load(&s).await?;
    let dest = tree.get(&input.folder_id)?;
    access::require_folder(&p, &tree, &input.folder_id, Access::Edit)?;
    check_media_caps(&s, &p).await?;
    let gate = s.media_gate.lock().await;
    let (source, _) = visible(&s, &p, &id).await?;
    if source.slide_render {
        return Err(ApiError::missing(crate::error::missing::FILE));
    }
    if source.missing_at.is_some() {
        return Err(file_deleted());
    }
    if !library::space_holds_object(&s, &dest.space_id, &source.object_key).await? {
        let space = library::space(&s, &dest.space_id).await?;
        library::ensure_space_room(&s, &space, source.size, None).await?;
    }
    let new = copy_row(
        &s,
        &p,
        &source,
        &dest.space_id,
        &input.folder_id,
        &tree.path(&input.folder_id),
    )
    .await?;
    drop(gate);
    library::notify_media_changed(&s, &dest.space_id, Some(&input.folder_id));
    Ok((
        StatusCode::CREATED,
        Json(library::fetch_media(&s, &new).await?.with_access("edit")),
    ))
}

pub async fn delete(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let (m, _) = editable(&s, &p, &id).await?;
    library::delete_media(&s, &p, &m.id).await?;
    library::notify_media_changed(&s, &m.space_id, m.folder_id.as_deref());
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct ReplaceInput {
    name: String,
    kind: crate::models::MediaKind,
    sha256: String,
    mime: String,
    width: Option<i64>,
    height: Option<i64>,
    duration_ms: Option<i64>,
    codec: Option<String>,
    hdr: Option<bool>,
    frame_rate: Option<f64>,
    source_filename: Option<String>,
    source_sha256: Option<String>,
    source_fingerprint: Option<String>,
    thumbnail_sha256: Option<String>,
}

pub async fn replace(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<ReplaceInput>,
) -> ApiResult<Json<Media>> {
    check_sha(&input.sha256)?;
    if let Some(h) = &input.source_sha256 {
        check_sha(h)?;
    }
    if let Some(h) = &input.source_fingerprint {
        check_sha(h)?;
    }
    if input.mime.trim().is_empty() {
        return Err(mime_missing());
    }
    check_thumbnail(&s, input.thumbnail_sha256.as_deref()).await?;
    let (m, _) = editable(&s, &p, &id).await?;
    // Check uploaded bytes before taking `media_gate`. Bucket checks may be slow.
    let incoming = if input.sha256 == m.sha256 {
        None
    } else {
        let b = s.storage()?;
        let folder = m.folder_id.clone().unwrap_or_default();
        let targets =
            own_targets(&s, &p.subject, &folder, None, Some(&m.id), &input.sha256).await?;
        match uploaded(&b, &targets).await {
            Ok(found) => Some(found),
            Err(e) => {
                // Uploaded content doesn't match what was claimed. Delete it.
                if e.code == "hash_mismatch" {
                    for t in &targets {
                        library::delete_object(&s, &t.object_key).await?;
                        forget_target(&s, &t.object_key).await?;
                    }
                }
                return Err(e);
            }
        }
    };
    let gate = s.media_gate.lock().await;
    let (m, tree) = editable(&s, &p, &id).await?;
    if input.kind.as_str() != m.kind {
        return Err(ApiError::unprocessable(
            "kind_mismatch",
            format!(
                "A {} can only be replaced with another {}. Pick a matching file.",
                m.kind, m.kind
            ),
        )
        .with("kind", &m.kind));
    }
    let folder = m.folder_id.clone().unwrap_or_default();
    let name = library::check_name(&input.name)?;
    name_free(&s, &folder, &name, Some(&m.id)).await?;
    let path = format!("{}/{name}", tree.path(&folder));
    let (key, size, sha_verified) = match incoming {
        Some((key, size, verified)) => {
            require_target(&s, &key).await?;
            (key, size, Some(verified))
        }
        // Same bytes. Only description fields change.
        None if input.sha256 == m.sha256 => (m.object_key.clone(), m.size, None),
        None => {
            return Err(ApiError::conflict(
                "media_changed",
                "Someone else replaced this file while you were. Refresh and try again.",
            ))
        }
    };
    // A slide's overlay has to stay see-through.
    if canvas::used_as_overlay(&s, &m.id).await? {
        let changed = key != m.object_key;
        canvas::check_overlay_replacement(&s, input.mime.trim(), changed.then_some(&*key)).await?;
    }
    let mut tx = crate::auth::begin_space_edit(&s, &p, &m.space_id).await?;
    sqlx::query(
        "UPDATE media SET name = ?, path = ?, object_key = ?, kind = ?, sha256 = ?, mime = ?, width = ?, height = ?,
            duration_ms = ?, codec = ?, hdr = ?, frame_rate = ?, source_filename = ?, source_sha256 = ?,
            source_fingerprint = ?, thumbnail_sha256 = ?, size = ?, sha_verified = COALESCE(?, sha_verified) WHERE id = ?",
    )
    .bind(&name)
    .bind(&path)
    .bind(&key)
    .bind(input.kind.as_str())
    .bind(&input.sha256)
    .bind(input.mime.trim())
    .bind(input.width)
    .bind(input.height)
    .bind(input.duration_ms)
    .bind(&input.codec)
    .bind(input.hdr)
    .bind(input.frame_rate)
    .bind(&input.source_filename)
    .bind(input.source_sha256.as_ref().unwrap_or(&input.sha256))
    .bind(&input.source_fingerprint)
    .bind(&input.thumbnail_sha256)
    .bind(size)
    .bind(sha_verified)
    .bind(&m.id)
    .execute(&mut *tx)
    .await
    .map_err(taken_or)?;
    if key != m.object_key {
        sqlx::query("DELETE FROM media_upload_targets WHERE object_key = ?")
            .bind(&key)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    if key != m.object_key {
        if let Err(e) = library::release_object(&s, &m.object_key, &m.id).await {
            tracing::warn!("deleting replaced object {}: {}", m.object_key, e.message);
        }
    }
    drop(gate);
    if let Some(t) = m
        .thumbnail_sha256
        .as_deref()
        .filter(|t| Some(*t) != input.thumbnail_sha256.as_deref())
    {
        library::remove_unreferenced_bucket_blob(&s, t).await?;
    }
    library::bump_playlists_using(&s, &m.id).await?;
    library::bump_soundtracks_using(&s, &m.id).await?;
    library::notify_media_changed(&s, &m.space_id, Some(&folder));
    Ok(Json(
        library::fetch_media(&s, &id).await?.with_access("edit"),
    ))
}
