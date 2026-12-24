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
    error::{ApiError, ApiJson, ApiResult},
    library::{self, Access, SpaceRow, Tree},
    models::{Media, MediaInput, MediaPatch, MEDIA_COLUMNS},
    state::AppState,
    storage::{S3, S3_MAX_OBJECT},
    util::{check_sha, new_id, now},
};

#[derive(Deserialize)]
pub struct ListQuery {
    folder_id: Option<String>,
    space_id: Option<String>,
    kind: Option<String>,
    source_sha256: Option<String>,
    source_fingerprint: Option<String>,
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
         WHERE (?1 IS NULL OR folder_id = ?1)
           AND (?2 IS NULL OR kind = ?2)
           AND (?3 IS NULL OR source_sha256 = ?3)
           AND (?4 IS NULL OR space_id = ?4)
           AND (?5 IS NULL OR source_fingerprint = ?5)
           AND (?6 IS NULL OR space_id IN (SELECT value FROM json_each(?6)))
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
        .ok_or_else(ApiError::not_found)?;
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
        Some(_) => Err(ApiError::conflict(
            "name_taken",
            "the folder already has a file with that name",
        )
        .because("file")),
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

#[derive(Deserialize)]
pub struct UploadInput {
    folder_id: String,
    name: String,
    sha256: String,
    size: i64,
    #[allow(dead_code)]
    mime: String,
    replaces: Option<String>,
}

/// Signed or multipart-joined object awaiting registration. Only its uploader may use it.
#[derive(sqlx::FromRow)]
struct TargetRow {
    object_key: String,
    sha256: String,
    size: i64,
    sha_verified: bool,
}

/// This person's pending uploads of these bytes for `name`, or any name when replacing `replaces`.
async fn own_targets(
    s: &AppState,
    by: &str,
    folder_id: &str,
    name: Option<&str>,
    replaces: Option<&str>,
    sha: &str,
) -> ApiResult<Vec<TargetRow>> {
    Ok(sqlx::query_as(
        "SELECT object_key, sha256, size, sha_verified FROM media_upload_targets
         WHERE created_by = ?1 AND folder_id = ?2 AND (?3 IS NULL OR name = ?3) AND replaces IS ?4 AND sha256 = ?5
         ORDER BY created_at DESC, rowid DESC",
    )
    .bind(by)
    .bind(folder_id)
    .bind(name)
    .bind(replaces)
    .bind(sha)
    .fetch_all(&s.db)
    .await?)
}

async fn forget_target(s: &AppState, object_key: &str) -> ApiResult<()> {
    sqlx::query("DELETE FROM media_upload_targets WHERE object_key = ?")
        .bind(object_key)
        .execute(&s.db)
        .await?;
    Ok(())
}

/// Target is still pending. Nothing registered or swept it since lookup.
async fn require_target(s: &AppState, object_key: &str) -> ApiResult<()> {
    let waiting: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM media_upload_targets WHERE object_key = ?)",
    )
    .bind(object_key)
    .fetch_one(&s.db)
    .await?;
    if waiting {
        Ok(())
    } else {
        Err(
            ApiError::unprocessable("blob_missing", "the file has not been uploaded to S3")
                .because("file"),
        )
    }
}

/// Finds an uploaded object among this person's targets matching what was signed.
/// Returns its key, size, and whether S3 checked its SHA-256.
async fn uploaded(b: &S3, targets: &[TargetRow]) -> ApiResult<(String, i64, bool)> {
    let mut found_wrong = false;
    for t in targets {
        match b.head_info(&t.object_key).await? {
            Some(info) if info.matches_single(&t.sha256, Some(t.size)) => {
                return Ok((t.object_key.clone(), info.size, t.sha_verified))
            }
            Some(_) => found_wrong = true,
            None => {}
        }
    }
    Err(if found_wrong {
        ApiError::unprocessable("hash_mismatch", "the object in S3 does not match sha256")
            .because("object")
    } else {
        ApiError::unprocessable("blob_missing", "the file has not been uploaded to S3")
            .because("file")
    })
}

pub async fn upload(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<UploadInput>,
) -> ApiResult<Json<Value>> {
    check_sha(&input.sha256)?;
    let (space, name, _) = target(&s, &p, &input.folder_id, &input.name).await?;
    name_free(&s, &input.folder_id, &name, input.replaces.as_deref()).await?;
    let replaces = input.replaces.as_deref();
    if let Some(id) = replaces {
        let (m, _) = editable(&s, &p, id).await?;
        if m.folder_id.as_deref() != Some(input.folder_id.as_str()) {
            return Err(
                ApiError::bad_request("folder_id must be the replaced file's folder")
                    .because("folder_mismatch"),
            );
        }
        if m.sha256 == input.sha256 {
            return Ok(Json(json!({ "already_present": true })));
        }
    }
    if input.size < 0 {
        return Err(ApiError::bad_request("size must not be negative").because("size_negative"));
    }
    let b = s.storage()?;
    if input.size > S3_MAX_OBJECT {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "file_too_large",
            "S3 objects are limited to 5 TiB",
        ));
    }
    // Re-requesting the same file reuses its key and signed bytes. Anything else gets a new key.
    let earlier = own_targets(
        &s,
        &p.subject,
        &input.folder_id,
        Some(&name),
        replaces,
        &input.sha256,
    )
    .await?
    .into_iter()
    .find(|t| t.size == input.size);
    let present = match &earlier {
        Some(t) => b
            .head(&t.object_key)
            .await?
            .is_some_and(|(_, sha)| sha.as_deref() == Some(input.sha256.as_str())),
        None => false,
    };
    if let Some((part_size, part_count)) = b.plan(input.size) {
        if present {
            return Ok(Json(json!({ "already_present": true })));
        }
        // Each multipart upload needs a fresh key because parts have no checksum.
        let key = library::new_object_key(&space.id, &name);
        let id = new_id();
        // Reserve the bytes before the S3 call, so parallel uploads can't all pass the quota check.
        let gate = s.media_gate.lock().await;
        library::ensure_space_for_upload(&s, &space, input.size, None).await?;
        library::ensure_person_room(&s, &p, &space, input.size, None).await?;
        let mut tx = crate::auth::begin_space_edit(&s, &p, &space.id).await?;
        sqlx::query(
            "INSERT INTO media_uploads (id, s3_upload_id, space_id, folder_id, name, replaces, object_key, sha256, size,
                part_size, part_count, created_by, created_at)
             VALUES (?, '', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(&space.id)
        .bind(&input.folder_id)
        .bind(&name)
        .bind(replaces)
        .bind(&key)
        .bind(&input.sha256)
        .bind(input.size)
        .bind(part_size)
        .bind(part_count)
        .bind(&p.subject)
        .bind(now())
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        drop(gate);
        let s3_upload_id = match b.create_multipart(&key, &input.sha256).await {
            Ok(v) => v,
            Err(e) => {
                forget_upload(&s, &id).await?;
                return Err(e);
            }
        };
        let kept = sqlx::query("UPDATE media_uploads SET s3_upload_id = ? WHERE id = ?")
            .bind(&s3_upload_id)
            .bind(&id)
            .execute(&s.db)
            .await?;
        if kept.rows_affected() == 0 {
            // The reservation went with its space meanwhile.
            let _ = b.abort_multipart(&key, &s3_upload_id).await;
            return Err(ApiError::not_found());
        }
        return Ok(Json(json!({
            "already_present": false,
            "multipart": { "upload_id": id, "part_size": part_size, "part_count": part_count },
        })));
    }
    let reissued = earlier.map(|t| t.object_key);
    let key = reissued
        .clone()
        .unwrap_or_else(|| library::new_object_key(&space.id, &name));
    // Check and reserve together, so parallel uploads can't all pass the quota check.
    let gate = s.media_gate.lock().await;
    library::ensure_space_for_upload(&s, &space, input.size, reissued.as_deref()).await?;
    library::ensure_person_room(&s, &p, &space, input.size, reissued.as_deref()).await?;
    let mut tx = crate::auth::begin_space_edit(&s, &p, &space.id).await?;
    sqlx::query(
        "INSERT INTO media_upload_targets (object_key, space_id, folder_id, name, replaces, sha256, size, created_by, created_at, sha_verified)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (object_key) DO UPDATE SET created_at = excluded.created_at",
    )
    .bind(&key)
    .bind(&space.id)
    .bind(&input.folder_id)
    .bind(&name)
    .bind(replaces)
    .bind(&input.sha256)
    .bind(input.size)
    .bind(&p.subject)
    .bind(now())
    .bind(true)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    drop(gate);
    let (url, headers) = b.put_url(&key, &input.sha256, input.size)?;
    Ok(Json(crate::util::presigned_put(url, headers, present)))
}

#[derive(sqlx::FromRow)]
struct UploadRow {
    id: String,
    s3_upload_id: String,
    space_id: String,
    folder_id: String,
    name: String,
    replaces: Option<String>,
    object_key: String,
    sha256: String,
    size: i64,
    part_size: i64,
    part_count: i64,
    created_by: String,
}

const UPLOAD_COLUMNS: &str = "id, s3_upload_id, space_id, folder_id, name, replaces, object_key, sha256, size, part_size, part_count, created_by";

async fn upload_row(s: &AppState, id: &str) -> ApiResult<Option<UploadRow>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {UPLOAD_COLUMNS} FROM media_uploads WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(&s.db)
    .await?)
}

/// Caller's multipart upload if they can still add files to its space, plus the bucket.
async fn own_upload(s: &AppState, p: &Principal, id: &str) -> ApiResult<(UploadRow, S3)> {
    super::assignments::require_user(p)?;
    let row = upload_row(s, id).await?.ok_or_else(ApiError::not_found)?;
    if row.created_by != p.subject {
        return Err(ApiError::forbidden());
    }
    access::require_space(p, &row.space_id, SpaceRole::Editor)?;
    Ok((row, s.storage()?))
}

/// An upload the caller may cancel: their own, or anyone's in a space they administer.
async fn cancellable_upload(s: &AppState, p: &Principal, id: &str) -> ApiResult<(UploadRow, S3)> {
    super::assignments::require_user(p)?;
    let row = upload_row(s, id).await?.ok_or_else(ApiError::not_found)?;
    if row.created_by == p.subject {
        access::require_space(p, &row.space_id, SpaceRole::Editor)?;
    } else {
        access::require_space(p, &row.space_id, SpaceRole::Admin)?;
    }
    Ok((row, s.storage()?))
}

async fn forget_upload(s: &AppState, id: &str) -> ApiResult<()> {
    sqlx::query("DELETE FROM media_uploads WHERE id = ?")
        .bind(id)
        .execute(&s.db)
        .await?;
    Ok(())
}

#[derive(serde::Serialize)]
pub struct UploadInfo {
    pub id: String,
    pub space_id: String,
    pub folder_id: String,
    pub name: String,
    pub size: i64,
    pub created_by: String,
    pub created_at: String,
    pub part_count: i64,
    pub parts_signed: i64,
}

#[derive(Deserialize)]
pub struct UploadListQuery {
    space_id: Option<String>,
}

/// id, space_id, folder_id, name, size, created_by, created_at, part_count, parts_signed
type ListedUpload = (
    String,
    String,
    String,
    String,
    i64,
    String,
    String,
    i64,
    i64,
);

/// Lists unfinished uploads. Space admins see uploads in spaces they administer; others see their own.
pub async fn list_uploads(
    State(s): State<AppState>,
    p: Principal,
    ApiQuery(q): ApiQuery<UploadListQuery>,
) -> ApiResult<Json<Vec<UploadInfo>>> {
    super::assignments::require_user(&p)?;
    let rows: Vec<ListedUpload> = sqlx::query_as(
        "SELECT u.id, u.space_id, u.folder_id, u.name, u.size, u.created_by, u.created_at, u.part_count,
                (SELECT COUNT(*) FROM media_upload_parts p WHERE p.upload_id = u.id)
           FROM media_uploads u ORDER BY u.created_at DESC, u.id",
    )
    .fetch_all(&s.db)
    .await?;
    let mut out = vec![];
    for (id, space_id, folder_id, name, size, created_by, created_at, part_count, parts_signed) in
        rows
    {
        if let Some(filter) = &q.space_id {
            if &space_id != filter {
                continue;
            }
        }
        let own = created_by == p.subject;
        let admin = p.is_org_admin() || p.role_in(&space_id) == Some(SpaceRole::Admin);
        if !own && !admin {
            continue;
        }
        out.push(UploadInfo {
            id,
            space_id,
            folder_id,
            name,
            size,
            created_by,
            created_at,
            part_count,
            parts_signed,
        });
    }
    Ok(Json(out))
}

/// Drops unfinished multipart uploads made by `subject`. When `space_id` is given, only that space.
pub async fn drop_uploads_for_subject(
    s: &AppState,
    subject: &str,
    space_id: Option<&str>,
) -> ApiResult<u64> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT id FROM media_uploads WHERE created_by = ?1 AND (?2 IS NULL OR space_id = ?2)",
    )
    .bind(subject)
    .bind(space_id)
    .fetch_all(&s.db)
    .await?;
    let mut dropped = 0u64;
    let Ok(b) = s.storage() else {
        // No storage configured: just drop rows.
        for (id,) in rows {
            let _ = forget_upload(s, &id).await;
            dropped += 1;
        }
        return Ok(dropped);
    };
    for (id,) in rows {
        let Ok(Some(row)) = upload_row(s, &id).await else {
            continue;
        };
        if !row.s3_upload_id.is_empty() {
            let _ = b.abort_multipart(&row.object_key, &row.s3_upload_id).await;
        }
        let _ = delete_if_unowned(s, &row.object_key).await;
        let _ = forget_upload(s, &id).await;
        dropped += 1;
    }
    // Also drop idle signed PUT targets (no object arrived yet) for this subject.
    let targets: Vec<(String,)> = sqlx::query_as(
        "SELECT object_key FROM media_upload_targets WHERE created_by = ?1 AND (?2 IS NULL OR space_id = ?2)",
    )
    .bind(subject)
    .bind(space_id)
    .fetch_all(&s.db)
    .await?;
    for (key,) in targets {
        // Forget the reservation first, so the object counts as unowned and is deleted (with a
        // tombstone for whatever the still-live signed URL brings later).
        let _ = forget_target(s, &key).await;
        let _ = delete_if_unowned(s, &key).await;
    }
    Ok(dropped)
}

#[derive(Deserialize)]
pub struct PartSha {
    number: i64,
    sha256: String,
}

#[derive(Deserialize)]
pub struct PartsInput {
    parts: Vec<PartSha>,
}

pub async fn upload_parts(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<PartsInput>,
) -> ApiResult<Json<Value>> {
    let (row, b) = own_upload(&s, &p, &id).await?;
    if input.parts.is_empty() || input.parts.len() > 100 {
        return Err(
            ApiError::bad_request("sign between 1 and 100 parts at a time")
                .because("part_batch_invalid"),
        );
    }
    let expires = (chrono::Utc::now()
        + chrono::Duration::from_std(crate::storage::PRESIGN_TTL).unwrap_or_default())
    .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let mut out = vec![];
    for part in &input.parts {
        check_sha(&part.sha256)?;
        if part.number < 1 || part.number > row.part_count {
            return Err(ApiError::bad_request(format!(
                "part numbers run from 1 to {}",
                row.part_count
            ))
            .because("part_number_invalid")
            .with("part_count", row.part_count));
        }
        let length = if part.number == row.part_count {
            row.size - row.part_size * (row.part_count - 1)
        } else {
            row.part_size
        };
        let url = b.part_url(
            &row.object_key,
            &row.s3_upload_id,
            part.number as u16,
            length,
        );
        sqlx::query("INSERT INTO media_upload_parts (upload_id, number, sha256) VALUES (?, ?, ?) ON CONFLICT DO UPDATE SET sha256 = excluded.sha256")
            .bind(&row.id)
            .bind(part.number)
            .bind(&part.sha256)
            .execute(&s.db)
            .await?;
        out.push(json!({ "number": part.number, "method": "PUT", "url": url, "headers": {}, "expires_at": expires }));
    }
    Ok(Json(Value::Array(out)))
}

#[derive(Deserialize)]
pub struct PartEtag {
    number: i64,
    etag: String,
}

#[derive(Deserialize)]
pub struct CompleteInput {
    parts: Vec<PartEtag>,
}

pub async fn complete_upload(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<CompleteInput>,
) -> ApiResult<StatusCode> {
    let (row, b) = own_upload(&s, &p, &id).await?;
    // S3 joins the parts before a row records the result. Finish in a task of its own, so a
    // client that disconnects can't stop it between the two.
    tokio::spawn(finish_upload(s, p, row, b, input))
        .await
        .map_err(ApiError::internal)?
}

async fn finish_upload(
    s: AppState,
    p: Principal,
    row: UploadRow,
    b: S3,
    input: CompleteInput,
) -> ApiResult<StatusCode> {
    let signed: Vec<(i64,)> =
        sqlx::query_as("SELECT number FROM media_upload_parts WHERE upload_id = ?")
            .bind(&row.id)
            .fetch_all(&s.db)
            .await?;
    let etags: std::collections::HashMap<i64, &str> = input
        .parts
        .iter()
        .map(|p| (p.number, p.etag.as_str()))
        .collect();
    let mut parts = vec![];
    for n in 1..=row.part_count {
        let (true, Some(etag)) = (signed.contains(&(n,)), etags.get(&n)) else {
            return Err(ApiError::unprocessable(
                "upload_incomplete",
                format!("part {n} was not signed or has no ETag"),
            )
            .because("part_unsigned")
            .with("part", n));
        };
        parts.push((n as u16, etag.to_string()));
    }
    b.complete_multipart(&row.object_key, &row.s3_upload_id, &parts)
        .await?;
    let info = b.head_info(&row.object_key).await?.ok_or_else(|| {
        ApiError::unprocessable("upload_incomplete", "the joined file is not in S3")
            .because("not_joined")
    })?;
    if info.size != row.size {
        library::delete_object(&s, &row.object_key).await?;
        forget_upload(&s, &row.id).await?;
        return Err(ApiError::unprocessable(
            "hash_mismatch",
            "the joined file does not match the declared size",
        )
        .because("joined"));
    }
    let mut tx = crate::auth::begin_space_edit(&s, &p, &row.space_id).await?;
    sqlx::query(
        "INSERT INTO media_upload_targets (object_key, space_id, folder_id, name, replaces, sha256, size, created_by, created_at, sha_verified)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
         ON CONFLICT (object_key) DO UPDATE SET created_at = excluded.created_at",
    )
    .bind(&row.object_key)
    .bind(&row.space_id)
    .bind(&row.folder_id)
    .bind(&row.name)
    .bind(row.replaces.as_deref())
    .bind(&row.sha256)
    .bind(row.size)
    .bind(&row.created_by)
    .bind(now())
    .bind(false)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM media_uploads WHERE id = ?")
        .bind(&row.id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn abort_upload(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let (row, b) = cancellable_upload(&s, &p, &id).await?;
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    crate::auth::require_fresh_key_conn(&mut tx, &p).await?;
    let min = if row.created_by == p.subject {
        crate::auth::SpaceRole::Editor
    } else {
        crate::auth::SpaceRole::Admin
    };
    crate::auth::require_fresh_space_role_conn(&mut tx, &s, &p, &row.space_id, min).await?;
    if p.kind == crate::auth::Kind::User {
        crate::auth::require_fresh_user_conn(&mut tx, &p).await?;
    }
    sqlx::query("DELETE FROM media_uploads WHERE id = ?")
        .bind(&row.id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    // After the commit: a slow bucket must not hold the organization's one write lock. Parts
    // a failed abort leaves behind are the bucket's to expire.
    if !row.s3_upload_id.is_empty() {
        if let Err(e) = b.abort_multipart(&row.object_key, &row.s3_upload_id).await {
            tracing::warn!(upload = row.id, "aborting the multipart upload: {e:?}");
        }
    }
    delete_if_unowned(&s, &row.object_key).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Deletes the object of a dropped multipart upload unless a file or a pending target owns it.
/// S3 may have joined it already (a `complete` that never recorded it), and then nothing else
/// would count or delete it. Aborting a joined upload only answers 404.
async fn delete_if_unowned(s: &AppState, key: &str) -> ApiResult<()> {
    let _gate = s.media_gate.lock().await;
    let owned: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM media WHERE object_key = ?1)
             OR EXISTS (SELECT 1 FROM media_upload_targets WHERE object_key = ?1)",
    )
    .bind(key)
    .fetch_one(&s.db)
    .await?;
    if !owned {
        library::delete_object(s, key).await?;
    }
    Ok(())
}

/// How long a reservation may wait with nothing sent before it is dropped: a multipart upload
/// with no part signed, or a signed PUT whose object never arrived.
const IDLE_RESERVATION: chrono::Duration = chrono::Duration::hours(2);

/// Aborts stale multipart uploads and removes abandoned objects, hourly.
pub async fn sweep_uploads(s: AppState) {
    let mut runs: u64 = 0;
    loop {
        sweep_uploads_once(&s).await;
        // Once a day, an hour after start, compare the bucket with what the database owns, when
        // `<SLUG>_RECONCILE_BUCKET` turns that on.
        if s.cfg.reconcile_bucket && runs % 24 == 1 {
            library::reconcile_bucket_once(&s, chrono::Utc::now()).await;
        }
        runs += 1;
        tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
    }
}

/// One cleanup pass, also used by tests.
pub async fn sweep_uploads_once(s: &AppState) {
    let cutoff = (chrono::Utc::now() - chrono::Duration::hours(24))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let idle = (chrono::Utc::now() - IDLE_RESERVATION)
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);

    let stale: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM media_uploads u WHERE created_at < ?1
            OR (created_at < ?2 AND NOT EXISTS (SELECT 1 FROM media_upload_parts p WHERE p.upload_id = u.id))",
    )
    .bind(&cutoff)
    .bind(&idle)
    .fetch_all(&s.db)
    .await
    .unwrap_or_default();
    for id in stale {
        let Ok(Some(row)) = upload_row(s, &id).await else {
            continue;
        };
        let Ok(b) = s.storage() else { continue };
        // An empty upload id is a reservation whose S3 call never finished.
        if !row.s3_upload_id.is_empty() {
            if let Err(e) = b.abort_multipart(&row.object_key, &row.s3_upload_id).await {
                tracing::warn!("aborting stale upload {id}: {}", e.message);
                continue;
            }
        }
        if let Err(e) = delete_if_unowned(s, &row.object_key).await {
            tracing::warn!("deleting stale upload {id}: {}", e.message);
            continue;
        }
        let _ = forget_upload(s, &id).await;
    }

    // A multipart upload with parts signed but no bytes sent stops holding space after the idle
    // window.
    let signed_idle: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM media_uploads WHERE created_at < ?1 AND created_at >= ?2
           AND EXISTS (SELECT 1 FROM media_upload_parts p WHERE p.upload_id = media_uploads.id)",
    )
    .bind(&idle)
    .bind(&cutoff)
    .fetch_all(&s.db)
    .await
    .unwrap_or_default();
    for id in signed_idle {
        let Ok(Some(row)) = upload_row(s, &id).await else {
            continue;
        };
        let Ok(b) = s.storage() else { continue };
        if row.s3_upload_id.is_empty() {
            continue;
        }
        match b.list_parts_count(&row.object_key, &row.s3_upload_id).await {
            Ok(0) => {}
            Ok(_) => continue, // bytes actually arrived; keep the 24-hour lifetime
            Err(e) => {
                tracing::warn!("listing parts for idle upload {id}: {}", e.message);
                continue;
            }
        }
        if let Err(e) = b.abort_multipart(&row.object_key, &row.s3_upload_id).await {
            tracing::warn!("aborting idle upload {id}: {}", e.message);
            continue;
        }
        if let Err(e) = delete_if_unowned(s, &row.object_key).await {
            tracing::warn!("deleting idle upload {id}: {}", e.message);
            continue;
        }
        let _ = forget_upload(s, &id).await;
    }

    // A signed PUT whose object never came stops holding its bytes after a while.
    let idle_targets: Vec<String> = sqlx::query_scalar(
        "SELECT object_key FROM media_upload_targets WHERE created_at < ? AND created_at >= ?",
    )
    .bind(&idle)
    .bind(&cutoff)
    .fetch_all(&s.db)
    .await
    .unwrap_or_default();
    for key in idle_targets {
        let Ok(b) = s.storage() else { break };
        if !matches!(b.head(&key).await, Ok(None)) {
            continue;
        }
        let _gate = s.media_gate.lock().await;
        // The tombstone deletes whatever a URL that is still live brings later.
        if library::remember_deleted(s, &key).await.is_ok() {
            let _ = forget_target(s, &key).await;
        }
    }

    let stale: Vec<String> = match sqlx::query_scalar(
        "SELECT object_key FROM media_upload_targets WHERE created_at < ?",
    )
    .bind(&cutoff)
    .fetch_all(&s.db)
    .await
    {
        Ok(rows) => rows,
        Err(_) => return,
    };
    for key in stale {
        let _gate = s.media_gate.lock().await;
        // A media row owns its object, so never touch it.
        let used: Option<String> =
            match sqlx::query_scalar("SELECT id FROM media WHERE object_key = ? LIMIT 1")
                .bind(&key)
                .fetch_optional(&s.db)
                .await
            {
                Ok(v) => v,
                Err(_) => continue,
            };
        if used.is_none() {
            let Ok(b) = s.storage() else { continue };
            // The key was issued for this upload alone, so any object there is abandoned.
            if let Err(e) = b.delete(&key).await {
                tracing::warn!("deleting stale target {key}: {}", e.message);
                continue;
            }
        }
        let _ = forget_target(s, &key).await;
    }

    // A bucket blob whose object never came stops holding room, like a signed PUT.
    let idle_blobs: Vec<String> =
        sqlx::query_scalar("SELECT sha256 FROM bucket_blobs WHERE pending = 1 AND created_at < ?")
            .bind(&idle)
            .fetch_all(&s.db)
            .await
            .unwrap_or_default();
    for sha in idle_blobs {
        let Ok(b) = s.storage() else { break };
        let key = library::bucket_blob_key(&sha);
        match b.head(&key).await {
            Ok(None) => {}
            Ok(Some(_)) => {
                let _ = sqlx::query("UPDATE bucket_blobs SET pending = 0 WHERE sha256 = ?")
                    .bind(&sha)
                    .execute(&s.db)
                    .await;
                continue;
            }
            Err(_) => continue,
        }
        let _gate = s.media_gate.lock().await;
        // The tombstone deletes whatever a URL that is still live brings later.
        if library::remember_deleted(s, &key).await.is_ok() {
            let _ = sqlx::query("DELETE FROM bucket_blobs WHERE sha256 = ? AND pending = 1")
                .bind(&sha)
                .execute(&s.db)
                .await;
        }
    }

    library::sweep_bucket_blobs_once(s).await;
    library::sweep_tombstones_once(s).await;
}

async fn check_thumbnail(s: &AppState, thumbnail: Option<&str>) -> ApiResult<()> {
    let Some(t) = thumbnail else { return Ok(()) };
    check_sha(t)?;
    if !library::bucket_blob_valid(s, t).await? {
        return Err(ApiError::unprocessable(
            "blob_missing",
            "thumbnail blob has not been uploaded",
        )
        .because("thumbnail"));
    }
    Ok(())
}

fn taken_or(e: sqlx::Error) -> ApiError {
    match &e {
        sqlx::Error::Database(d) if d.is_unique_violation() => {
            ApiError::conflict("name_taken", "the folder already has a file with that name")
                .because("file")
        }
        _ => e.into(),
    }
}

async fn check_media_caps(s: &AppState, p: &Principal) -> ApiResult<()> {
    crate::limits::quota(
        s,
        "SELECT COUNT(*) FROM media",
        crate::limits::MAX_MEDIA,
        "media files",
    )
    .await?;
    crate::limits::quota_for_person(
        s,
        p,
        "SELECT COUNT(*) FROM media WHERE created_by = ?",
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
        return Err(ApiError::bad_request("mime is required").because("mime_required"));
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
    let mut tx = crate::auth::begin_space_edit(&s, &p, &space.id).await?;
    sqlx::query(
        "INSERT INTO media (id, space_id, folder_id, name, path, object_key, kind, sha256, mime, width, height, duration_ms,
            codec, hdr, frame_rate, source_filename, source_sha256, source_fingerprint, thumbnail_sha256, size, created_by, created_at,
            sha_verified)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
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
    .execute(&mut *tx)
    .await
    .map_err(taken_or)?;
    tx.commit().await?;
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
    let tree = Tree::load(s).await?;
    match &m.folder_id {
        Some(f) => access::require_folder(p, &tree, f, Access::Edit)?,
        None => {
            access::require_space(p, &m.space_id, SpaceRole::Editor)?;
            return Err(ApiError::unprocessable(
                "media_missing",
                "the file was deleted",
            ));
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
            "SELECT pl.id FROM playlist_media pm JOIN playlists pl ON pl.id = pm.playlist_id
             WHERE pm.media_id = ? AND pl.space_id = ? ORDER BY pl.id",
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
        if !users.is_empty() || !st_users.is_empty() {
            return Err(ApiError::conflict(
                "media_in_use",
                "playlists or soundtracks in this space use the file; copy it instead",
            )
            .with("playlist_ids", users)
            .with("soundtrack_ids", st_users));
        }
        if !library::space_holds_object(&s, &dest.space_id, &m.object_key).await? {
            let space = library::space(&s, &dest.space_id).await?;
            library::ensure_space(&s, &space, m.size).await?;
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
        library::ensure_space(s, dest_space, new_bytes.values().sum()).await?;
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
        crate::limits::charge_rows(s, p, to_copy.len())?;
        let folder =
            super::media_folders::landing_folder(s, p, &dest_space.id, &folder_name(source_name))
                .await?;
        let tree = Tree::load(s).await?;
        let path = tree.path(&folder);
        // Rows that share an object share the copy too.
        let mut by_key: HashMap<&str, String> = HashMap::new();
        for m in to_copy {
            let new = match by_key.get(m.object_key.as_str()) {
                Some(new) => new.clone(),
                None => super::media::copy_row(s, p, m, &dest_space.id, &folder, &path).await?,
            };
            by_key.insert(&m.object_key, new.clone());
            map.insert(m.id.clone(), new);
        }
        library::notify_media_changed(s, &dest_space.id, Some(&folder));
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
            sha_verified)
         SELECT ?, ?, ?, ?, ?, object_key, kind, sha256, mime, width, height, duration_ms, codec, hdr, frame_rate,
            source_filename, source_sha256, source_fingerprint, thumbnail_sha256, size, ?, ?, sha_verified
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
        return Err(ApiError::not_found());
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
    if source.missing_at.is_some() {
        return Err(ApiError::unprocessable(
            "media_missing",
            "the file was deleted",
        ));
    }
    if !library::space_holds_object(&s, &dest.space_id, &source.object_key).await? {
        let space = library::space(&s, &dest.space_id).await?;
        library::ensure_space(&s, &space, source.size).await?;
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
        return Err(ApiError::bad_request("mime is required").because("mime_required"));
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
            format!("a {} can only be replaced with another {}", m.kind, m.kind),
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
                "the file was replaced while this replace ran",
            ))
        }
    };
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
