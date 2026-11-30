use std::io::SeekFrom;

use axum::{
    body::Body,
    extract::{Path, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, BufWriter};
use tokio_util::io::ReaderStream;

use crate::{
    access,
    auth::Principal,
    error::{ApiError, ApiJson, ApiResult},
    library::{self, Access},
    reach::World,
    state::AppState,
    storage::Backend,
    util::{is_sha256, new_id, now},
};

const READ_BUF: usize = 256 * 1024;
const BLOB_MAX_BYTES: i64 = 25 * 1024 * 1024;
// Private: these bytes were fetched with credentials, so a shared cache in front of the server must not keep them.
const CACHE_CONTROL: &str = "private, max-age=31536000, immutable";

#[derive(Deserialize)]
pub struct UploadInput {
    sha256: String,
    size: i64,
    folder_id: Option<String>,
}

/// The library a bucket blob goes to: the folder's, else the configured default storage, else the oldest S3 library.
async fn upload_library(
    s: &AppState,
    p: &Principal,
    folder_id: Option<&str>,
) -> ApiResult<library::LibraryRow> {
    if let Some(folder_id) = folder_id {
        let (w, tree) = (World::load(s).await?, library::Tree::load(s).await?);
        let folder = tree.get(folder_id)?;
        access::require_folder(p, &w, &tree, folder_id, Access::Edit)?;
        return library::library(s, &folder.library_id).await;
    }
    let managed = library::library(s, "managed").await?;
    if managed.uses_default_storage(s) {
        return Ok(managed);
    }
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {} FROM libraries WHERE kind = 's3' ORDER BY created_at, id LIMIT 1",
        library::LIBRARY_COLUMNS
    )))
    .fetch_optional(&s.db)
    .await?
    .ok_or_else(|| {
        ApiError::unprocessable(
            "storage_not_configured",
            "no S3 storage is configured for blobs",
        )
    })
}

pub async fn upload(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<UploadInput>,
) -> ApiResult<Json<serde_json::Value>> {
    if !p.is_editor_anywhere() {
        return Err(ApiError::forbidden());
    }
    if !is_sha256(&input.sha256) {
        return Err(
            ApiError::bad_request("sha256 must be 64 lowercase hex characters")
                .because("sha256_invalid"),
        );
    }
    if input.size < 0 {
        return Err(ApiError::bad_request("size must not be negative").because("size_negative"));
    }
    if input.size > BLOB_MAX_BYTES {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "file_too_large",
            "blobs are limited to 25 MiB",
        )
        .with("max_bytes", BLOB_MAX_BYTES));
    }
    let lib = upload_library(&s, &p, input.folder_id.as_deref()).await?;
    let Backend::S3(b) = lib.backend(&s)? else {
        return Err(ApiError::unprocessable(
            "storage_not_configured",
            "the library does not use S3 storage",
        ));
    };
    let key = library::bucket_blob_key(&input.sha256);
    let present = b
        .head(&key)
        .await?
        .is_some_and(|(size, _)| size == input.size);
    sqlx::query(
        "INSERT INTO bucket_blobs (sha256, library_id, size, created_at) VALUES (?, ?, ?, ?)
         ON CONFLICT (sha256, library_id) DO UPDATE SET size = excluded.size, created_at = excluded.created_at",
    )
    .bind(&input.sha256)
    .bind(&lib.id)
    .bind(input.size)
    .bind(now())
    .execute(&s.db)
    .await?;
    if present {
        return Ok(Json(json!({ "already_present": true })));
    }
    let (url, headers) = b.put_url(&key, &input.sha256, input.size)?;
    let headers: serde_json::Map<String, serde_json::Value> =
        headers.into_iter().map(|(k, v)| (k, json!(v))).collect();
    let expires = chrono::Utc::now() + chrono::Duration::hours(1);
    Ok(Json(json!({
        "already_present": false, "method": "PUT", "url": url, "headers": headers,
        "expires_at": expires.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    })))
}

pub async fn put(
    State(s): State<AppState>,
    p: Principal,
    Path(sha): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<Response> {
    if !p.is_editor_anywhere() {
        return Err(ApiError::forbidden());
    }
    if !is_sha256(&sha) {
        return Err(
            ApiError::bad_request("sha256 must be 64 lowercase hex characters")
                .because("sha256_invalid"),
        );
    }
    let dest = s.blob_path(&sha);
    if let Ok(meta) = tokio::fs::metadata(&dest).await {
        return Ok((
            StatusCode::OK,
            Json(json!({ "sha256": sha, "size": meta.len() })),
        )
            .into_response());
    }

    let len: Option<i64> = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok());
    if len.is_some_and(|l| l as u64 > s.cfg.max_upload_bytes) {
        return Err(too_large(s.cfg.max_upload_bytes));
    }
    if let (Some(len), Some(free)) = (len, crate::storage::disk_free(&s.cfg.data_dir)) {
        if free < len.saturating_add(s.cfg.min_free_bytes) {
            return Err(library::insufficient(free));
        }
    }
    let tmp = s.tmp_dir().join(new_id());
    let result = write_stream(&s, &tmp, body).await;
    let (hash, size) = match result {
        Ok(v) => v,
        Err(e) => {
            let _ = tokio::fs::remove_file(&tmp).await;
            return Err(e);
        }
    };
    if hash != sha {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(ApiError::unprocessable(
            "hash_mismatch",
            "uploaded bytes do not match the sha256 in the path",
        )
        .because("upload"));
    }
    if let Some(dir) = dest.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    if let Err(e) = tokio::fs::rename(&tmp, &dest).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e.into());
    }
    Ok((
        StatusCode::CREATED,
        Json(json!({ "sha256": sha, "size": size })),
    )
        .into_response())
}

fn too_large(max: u64) -> ApiError {
    ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        "upload_too_large",
        "the upload is larger than this server accepts",
    )
    .with("max_bytes", max)
}

/// Streams the body to `tmp`, hashing as it goes. A body with no Content-Length is held to the upload ceiling and
/// to the free-space reserve as it grows, so no one can fill the volume with a chunked upload.
async fn write_stream(s: &AppState, tmp: &std::path::Path, body: Body) -> ApiResult<(String, u64)> {
    let file = tokio::fs::File::create(tmp).await?;
    let mut out = BufWriter::with_capacity(1024 * 1024, file);
    let mut hasher = Sha256::new();
    let mut size = 0u64;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| {
            ApiError::bad_request(format!("upload interrupted: {e}")).because("upload_interrupted")
        })?;
        hasher.update(&chunk);
        let before = size;
        size += chunk.len() as u64;
        if size > s.cfg.max_upload_bytes {
            return Err(too_large(s.cfg.max_upload_bytes));
        }
        // Every 64 MiB: is there still room beyond the reserve?
        if before >> 26 != size >> 26 {
            if let Some(free) = crate::storage::disk_free(&s.cfg.data_dir) {
                if free < s.cfg.min_free_bytes {
                    return Err(library::insufficient(free));
                }
            }
        }
        out.write_all(&chunk).await?;
    }
    out.flush().await?;
    out.get_ref().sync_all().await?;
    Ok((hex::encode(hasher.finalize()), size))
}

enum Located {
    File(tokio::fs::File),
    Redirect(String),
}

/// A file outside the managed store: one in a local library, else a redirect into S3.
async fn locate(s: &AppState, sha: &str) -> ApiResult<Located> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT m.library_id, m.path FROM media m JOIN libraries l ON l.id = m.library_id
         WHERE m.sha256 = ? AND m.missing_at IS NULL ORDER BY CASE l.kind WHEN 'local' THEN 0 ELSE 1 END",
    )
    .bind(sha)
    .fetch_all(&s.db)
    .await?;
    for (lib_id, path) in rows {
        let lib = library::library(s, &lib_id).await?;
        match lib.backend(s)? {
            Backend::Local(root) => {
                if let Ok(p) = crate::storage::within(&root, &path) {
                    if let Ok(f) = tokio::fs::File::open(p).await {
                        return Ok(Located::File(f));
                    }
                }
            }
            Backend::S3(b) => return Ok(Located::Redirect(b.get_url(&path))),
            Backend::Managed => {}
        }
    }
    for (lib_id, _) in library::bucket_blob_rows(s, sha).await? {
        let Ok(lib) = library::library(s, &lib_id).await else {
            continue;
        };
        if let Backend::S3(b) = lib.backend(s)? {
            return Ok(Located::Redirect(b.get_url(&library::bucket_blob_key(sha))));
        }
    }
    Err(ApiError::not_found())
}

enum RangeSpec {
    Full,
    Part(u64, u64),
    Unsatisfiable,
}

fn parse_range(header: Option<&str>, len: u64) -> RangeSpec {
    let Some(spec) = header.and_then(|h| h.trim().strip_prefix("bytes=")) else {
        return RangeSpec::Full;
    };
    if spec.contains(',') {
        return RangeSpec::Full;
    }
    let Some((a, b)) = spec.split_once('-') else {
        return RangeSpec::Full;
    };
    let (a, b) = (a.trim(), b.trim());
    if a.is_empty() {
        let Ok(n) = b.parse::<u64>() else {
            return RangeSpec::Full;
        };
        if n == 0 || len == 0 {
            return RangeSpec::Unsatisfiable;
        }
        return RangeSpec::Part(len.saturating_sub(n), len - 1);
    }
    let Ok(start) = a.parse::<u64>() else {
        return RangeSpec::Full;
    };
    let end = if b.is_empty() {
        len.saturating_sub(1)
    } else {
        match b.parse::<u64>() {
            Ok(e) => e.min(len.saturating_sub(1)),
            Err(_) => return RangeSpec::Full,
        }
    };
    if start >= len || start > end {
        return RangeSpec::Unsatisfiable;
    }
    RangeSpec::Part(start, end)
}

pub async fn get(
    State(s): State<AppState>,
    _p: Principal,
    method: Method,
    Path(sha): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    if !is_sha256(&sha) {
        return Err(ApiError::not_found());
    }
    let mut file = match tokio::fs::File::open(s.blob_path(&sha)).await {
        Ok(f) => f,
        Err(_) => match locate(&s, &sha).await? {
            Located::File(f) => f,
            Located::Redirect(url) => {
                return Ok(Response::builder()
                    .status(StatusCode::FOUND)
                    .header(header::LOCATION, url)
                    .header(header::CACHE_CONTROL, "no-store")
                    .body(Body::empty())
                    .unwrap());
            }
        },
    };
    let len = file.metadata().await?.len();
    let etag = format!("\"{sha}\"");

    let mut resp = Response::builder()
        .header(header::ETAG, &etag)
        .header(header::CACHE_CONTROL, CACHE_CONTROL)
        .header(header::ACCEPT_RANGES, "bytes");

    let matches = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .any(|t| t.trim() == "*" || t.trim().trim_start_matches("W/") == etag)
        });
    if matches {
        return Ok(resp
            .status(StatusCode::NOT_MODIFIED)
            .body(Body::empty())
            .unwrap());
    }

    let mime: Option<(String,)> = sqlx::query_as("SELECT mime FROM media WHERE sha256 = ? LIMIT 1")
        .bind(&sha)
        .fetch_optional(&s.db)
        .await?;
    let content_type = mime
        .and_then(|(m,)| HeaderValue::from_str(&m).ok())
        .unwrap_or(HeaderValue::from_static("application/octet-stream"));
    resp = resp.header(header::CONTENT_TYPE, content_type);

    let range = parse_range(
        headers.get(header::RANGE).and_then(|v| v.to_str().ok()),
        len,
    );
    let (status, start, count) = match range {
        RangeSpec::Full => (StatusCode::OK, 0, len),
        RangeSpec::Part(a, b) => {
            resp = resp.header(header::CONTENT_RANGE, format!("bytes {a}-{b}/{len}"));
            (StatusCode::PARTIAL_CONTENT, a, b - a + 1)
        }
        RangeSpec::Unsatisfiable => {
            return Ok(resp
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{len}"))
                .body(Body::empty())
                .unwrap());
        }
    };
    resp = resp.status(status).header(header::CONTENT_LENGTH, count);
    if method == Method::HEAD {
        return Ok(resp.body(Body::empty()).unwrap());
    }
    if start > 0 {
        file.seek(SeekFrom::Start(start)).await?;
    }
    let stream = ReaderStream::with_capacity(file.take(count), READ_BUF);
    Ok(resp.body(Body::from_stream(stream)).unwrap())
}
