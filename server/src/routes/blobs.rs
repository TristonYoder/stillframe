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
    library::{self, Access, Tree},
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
    // A thumbnail belongs to the space of the folder it is for; floor plans and the org picture to none.
    let space_id = match &input.folder_id {
        Some(folder_id) => {
            let tree = Tree::load(&s).await?;
            let space = tree.get(folder_id)?.space_id.clone();
            access::require_folder(&p, &tree, folder_id, Access::Edit)?;
            Some(space)
        }
        None => None,
    };
    let b = s.storage()?;
    let key = library::bucket_blob_key(&input.sha256);
    let present = b
        .head(&key)
        .await?
        .is_some_and(|(size, _)| size == input.size);
    sqlx::query(
        "INSERT INTO bucket_blobs (sha256, space_id, size, created_at) VALUES (?, ?, ?, ?)
         ON CONFLICT (sha256) DO UPDATE SET size = excluded.size, created_at = excluded.created_at",
    )
    .bind(&input.sha256)
    .bind(&space_id)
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

pub async fn get(
    State(s): State<AppState>,
    p: Principal,
    Path(sha): Path<String>,
) -> ApiResult<Response> {
    // A file the caller may not see answers like one that doesn't exist.
    if !is_sha256(&sha) {
        return Err(ApiError::not_found());
    }
    let key = library::blob_readable(&s, &p, &sha)
        .await?
        .ok_or_else(ApiError::not_found)?;
    let bucket = s.storage().map_err(|_| ApiError::not_found())?;
    Ok(Response::builder()
        .status(StatusCode::FOUND)
        .header(header::LOCATION, bucket.get_url(&key))
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::empty())
        .unwrap())
}
