use axum::{
    body::Body,
    extract::{Path, State},
    http::{header, StatusCode},
    response::Response,
    Json,
};
use serde::Deserialize;
use serde_json::json;

use crate::{
    access,
    auth::Principal,
    error::{ApiError, ApiJson, ApiResult},
    library::{self, Access, DEFAULT_LIBRARY},
    reach::World,
    state::AppState,
    util::{is_sha256, now},
};

const BLOB_MAX_BYTES: i64 = 25 * 1024 * 1024;

#[derive(Deserialize)]
pub struct UploadInput {
    sha256: String,
    size: i64,
    folder_id: Option<String>,
}

/// The library a bucket blob goes to: the folder's, else the default library when default storage is configured,
/// else the oldest library with its own storage.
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
    if s.cfg.default_storage.is_some() {
        return library::library(s, DEFAULT_LIBRARY).await;
    }
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {} FROM libraries WHERE s3 IS NOT NULL ORDER BY created_at, id LIMIT 1",
        library::LIBRARY_COLUMNS
    )))
    .fetch_optional(&s.db)
    .await?
    .ok_or_else(library::storage_not_configured)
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
    let b = lib.storage(&s)?;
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

/// A presigned URL (or the CDN URL) for a media file, else for a thumbnail or floor plan image.
async fn locate(s: &AppState, sha: &str) -> ApiResult<String> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT library_id, path FROM media WHERE sha256 = ? AND missing_at IS NULL",
    )
    .bind(sha)
    .fetch_all(&s.db)
    .await?;
    for (lib_id, path) in rows {
        if let Some(b) = library::library(s, &lib_id).await?.bucket(s)? {
            return Ok(b.get_url(&path));
        }
    }
    for (lib_id, _) in library::bucket_blob_rows(s, sha).await? {
        let Ok(lib) = library::library(s, &lib_id).await else {
            continue;
        };
        if let Some(b) = lib.bucket(s)? {
            return Ok(b.get_url(&library::bucket_blob_key(sha)));
        }
    }
    Err(ApiError::not_found())
}

pub async fn get(
    State(s): State<AppState>,
    p: Principal,
    Path(sha): Path<String>,
) -> ApiResult<Response> {
    // A file the caller may not see answers like one that doesn't exist.
    if !is_sha256(&sha) || !library::blob_readable(&s, &p, &sha).await? {
        return Err(ApiError::not_found());
    }
    Ok(Response::builder()
        .status(StatusCode::FOUND)
        .header(header::LOCATION, locate(&s, &sha).await?)
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::empty())
        .unwrap())
}
