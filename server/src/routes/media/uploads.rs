//! Uploading files to storage: signing, multipart and cleanup.

use super::*;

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
pub(super) struct TargetRow {
    pub(super) object_key: String,
    sha256: String,
    size: i64,
    sha_verified: bool,
}

/// This person's pending uploads of these bytes for `name`, or any name when replacing `replaces`.
pub(super) async fn own_targets(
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

pub(super) async fn forget_target(s: &AppState, object_key: &str) -> ApiResult<()> {
    sqlx::query("DELETE FROM media_upload_targets WHERE object_key = ?")
        .bind(object_key)
        .execute(&s.db)
        .await?;
    Ok(())
}

/// Target is still pending. Nothing registered or swept it since lookup.
pub(super) async fn require_target(s: &AppState, object_key: &str) -> ApiResult<()> {
    let waiting: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM media_upload_targets WHERE object_key = ?)",
    )
    .bind(object_key)
    .fetch_one(&s.db)
    .await?;
    if waiting {
        Ok(())
    } else {
        Err(ApiError::unprocessable(
            "blob_missing",
            "The file didn't reach storage. Upload it again.",
        )
        .because("file"))
    }
}

/// Finds an uploaded object among this person's targets matching what was signed.
/// Returns its key, size, and whether S3 checked its SHA-256.
pub(super) async fn uploaded(b: &S3, targets: &[TargetRow]) -> ApiResult<(String, i64, bool)> {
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
        ApiError::unprocessable(
            "hash_mismatch",
            "The uploaded file is damaged. Upload it again.",
        )
        .because("object")
    } else {
        ApiError::unprocessable(
            "blob_missing",
            "The file didn't reach storage. Upload it again.",
        )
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
            return Err(ApiError::bad_request(
                "A replacement must stay in the file's folder. Try again from that folder.",
            )
            .because("folder_mismatch"));
        }
        if m.sha256 == input.sha256 {
            return Ok(Json(json!({ "already_present": true })));
        }
    }
    if input.size < 0 {
        return Err(ApiError::bad_request(
            "The file size isn't valid. Try uploading the file again.",
        )
        .because("size_negative"));
    }
    let b = s.storage()?;
    if input.size > S3_MAX_OBJECT {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "file_too_large",
            "Files over 5 TiB are not supported. Pick a smaller file.",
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
            return Err(ApiError::missing(crate::error::missing::UPLOAD));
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
    crate::routes::assignments::require_user(p)?;
    let row = upload_row(s, id)
        .await?
        .ok_or_else(|| ApiError::missing(crate::error::missing::UPLOAD))?;
    if row.created_by != p.subject {
        return Err(ApiError::forbidden());
    }
    access::require_space(p, &row.space_id, SpaceRole::Editor)?;
    Ok((row, s.storage()?))
}

/// An upload the caller may cancel: their own, or anyone's in a space they administer.
async fn cancellable_upload(s: &AppState, p: &Principal, id: &str) -> ApiResult<(UploadRow, S3)> {
    crate::routes::assignments::require_user(p)?;
    let row = upload_row(s, id)
        .await?
        .ok_or_else(|| ApiError::missing(crate::error::missing::UPLOAD))?;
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
    crate::routes::assignments::require_user(&p)?;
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
        return Err(ApiError::bad_request(
            "The upload asked for too many parts at once. Update the app and try again.",
        )
        .because("part_batch_invalid"));
    }
    let expires = (chrono::Utc::now()
        + chrono::Duration::from_std(crate::storage::PRESIGN_TTL).unwrap_or_default())
    .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let mut out = vec![];
    for part in &input.parts {
        check_sha(&part.sha256)?;
        if part.number < 1 || part.number > row.part_count {
            return Err(ApiError::bad_request(format!(
                "Part numbers run from 1 to {}. Restart the upload.",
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
                format!("Part {n} of the upload didn't finish. Retry the upload."),
            )
            .because("part_unsigned")
            .with("part", n));
        };
        parts.push((n as u16, etag.to_string()));
    }
    b.complete_multipart(&row.object_key, &row.s3_upload_id, &parts)
        .await?;
    let info = b.head_info(&row.object_key).await?.ok_or_else(|| {
        ApiError::unprocessable(
            "upload_incomplete",
            "The upload didn't finish in storage. Upload the file again.",
        )
        .because("not_joined")
    })?;
    if info.size != row.size {
        library::delete_object(&s, &row.object_key).await?;
        forget_upload(&s, &row.id).await?;
        return Err(ApiError::unprocessable(
            "hash_mismatch",
            "The uploaded file is the wrong size. Upload it again.",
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
    s.stats
        .uploads_ok
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    s.stats.upload_bytes.fetch_add(
        row.size.unsigned_abs(),
        std::sync::atomic::Ordering::Relaxed,
    );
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
    library::purge_expired_trash(s, chrono::Utc::now()).await;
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
