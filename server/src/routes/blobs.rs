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
    auth::{Principal, SpaceRole},
    error::{ApiError, ApiJson, ApiResult},
    library::{self, Access, Tree},
    state::AppState,
    util::{check_sha, now},
};

/// Thumbnails and logos are small, so most blobs are capped at 5 MiB.
const BLOB_MAX_BYTES: i64 = 5 * 1024 * 1024;
/// Floor plan images come straight from the venue's file, so org admins may send more.
const ADMIN_BLOB_MAX_BYTES: i64 = 25 * 1024 * 1024;

#[derive(Deserialize)]
pub struct UploadInput {
    sha256: String,
    size: i64,
    folder_id: Option<String>,
}

/// Without a folder a blob is a floor plan, org picture or logo: org and space admins set those.
pub(crate) fn require_picture_admin(p: &Principal) -> ApiResult<()> {
    if p.is_org_admin() || p.memberships.iter().any(|m| m.role == SpaceRole::Admin) {
        Ok(())
    } else {
        Err(ApiError::forbidden().because("admin_required"))
    }
}

pub(crate) async fn require_fresh_blob_access(
    tx: &mut sqlx::SqliteConnection,
    s: &AppState,
    p: &Principal,
    folder_id: Option<&str>,
    size: i64,
) -> ApiResult<Option<String>> {
    match folder_id {
        Some(folder_id) => {
            let space: Option<String> =
                sqlx::query_scalar("SELECT space_id FROM media_folders WHERE id = ?")
                    .bind(folder_id)
                    .fetch_optional(&mut *tx)
                    .await?;
            let Some(space) = space else {
                return Err(ApiError::access_changed());
            };
            crate::auth::require_fresh_space_role_conn(&mut *tx, s, p, &space, SpaceRole::Editor)
                .await?;
            Ok(Some(space))
        }
        None => {
            crate::auth::require_fresh_key_conn(&mut *tx, p).await?;
            if p.kind == crate::auth::Kind::User {
                crate::auth::require_fresh_user_conn(&mut *tx, p).await?;
            }
            let spaces: Vec<String> = sqlx::query_scalar("SELECT id FROM spaces ORDER BY id")
                .fetch_all(&mut *tx)
                .await?;
            crate::auth::require_fresh_any_space_role_conn(
                &mut *tx,
                s,
                p,
                &spaces,
                SpaceRole::Editor,
            )
            .await?;
            crate::auth::require_fresh_any_space_role_conn(
                &mut *tx,
                s,
                p,
                &spaces,
                SpaceRole::Admin,
            )
            .await?;
            if size > BLOB_MAX_BYTES {
                crate::auth::require_fresh_org_admin_conn(&mut *tx, s, p).await?;
            }
            Ok(None)
        }
    }
}

pub async fn upload(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<UploadInput>,
) -> ApiResult<Json<serde_json::Value>> {
    if !p.is_editor_anywhere() {
        return Err(ApiError::forbidden());
    }
    if input.folder_id.is_none() {
        require_picture_admin(&p)?;
    }
    check_sha(&input.sha256)?;
    if input.size < 0 {
        return Err(ApiError::bad_request(
            "The file size isn't valid. Try uploading the file again.",
        )
        .because("size_negative"));
    }
    let max = if input.folder_id.is_none() && p.is_org_admin() {
        ADMIN_BLOB_MAX_BYTES
    } else {
        BLOB_MAX_BYTES
    };
    if input.size > max {
        return Err(ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "file_too_large",
            format!(
                "That file is over the {} MiB limit. Pick a smaller one.",
                max / (1024 * 1024)
            ),
        )
        .with("max_bytes", max));
    }
    // A thumbnail belongs to its folder's space. Floor plans and org pictures belong to no space.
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
    let stored = b.head(&key).await?;
    let present = stored.as_ref().is_some_and(|(size, _)| *size == input.size);
    // The stored object's own size, when its hash shows it really holds these bytes.
    let actual = stored
        .filter(|(_, sha)| sha.as_deref() == Some(input.sha256.as_str()))
        .map(|(size, _)| size);
    {
        // Count the blob against the cap and record it together, so parallel requests can't all pass.
        let _gate = s.media_gate.lock().await;
        let known: Option<i64> =
            sqlx::query_scalar("SELECT size FROM bucket_blobs WHERE sha256 = ?")
                .bind(&input.sha256)
                .fetch_optional(&s.db)
                .await?;
        let extra = input.size - known.unwrap_or(0);
        if extra > 0 {
            // A thumbnail takes room in its folder's space, like the file it belongs to.
            let space = match &space_id {
                Some(space_id) => Some(library::space(&s, space_id).await?),
                None => None,
            };
            if let Some(space) = &space {
                library::ensure_space_room(&s, space, extra, None).await?;
            }
            library::ensure_server_room(&s, extra, None).await?;
            // A reservation whose object hasn't come yet counts as the person's unfinished upload.
            if !present {
                library::ensure_person_room_in(&s, &p, space.as_ref(), extra, None).await?;
            }
        }
        // A repeat request keeps the first `created_at` and maker, so it can't hold off the sweep
        // of an unused blob, and the larger size, so a smaller claim can't hide bytes already
        // signed. An object already stored under its hash gives the true size. A blob whose object
        // isn't there yet is pending: it stops holding room after two hours if none arrives.
        let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
        let space_id =
            require_fresh_blob_access(&mut tx, &s, &p, input.folder_id.as_deref(), input.size)
                .await?;
        sqlx::query(
            "INSERT INTO bucket_blobs (sha256, space_id, size, created_at, created_by, pending) VALUES (?1, ?2, ?3, ?4, ?6, ?7)
             ON CONFLICT (sha256) DO UPDATE SET size = COALESCE(?5, MAX(size, excluded.size)),
               pending = CASE WHEN ?7 THEN pending ELSE 0 END",
        )
        .bind(&input.sha256)
        .bind(&space_id)
        .bind(actual.unwrap_or(input.size))
        .bind(now())
        .bind(actual)
        .bind(&p.subject)
        .bind(!present)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    }
    if present {
        return Ok(Json(json!({ "already_present": true })));
    }
    let (url, headers) = b.put_url(&key, &input.sha256, input.size)?;
    Ok(Json(crate::util::presigned_put(url, headers, false)))
}

pub async fn get(
    State(s): State<AppState>,
    p: Principal,
    Path(sha): Path<String>,
) -> ApiResult<Response> {
    // A file the caller may not see answers like one that doesn't exist.
    if !crate::util::is_sha256(&sha) {
        return Err(ApiError::missing(crate::error::missing::FILE));
    }
    let key = library::blob_readable(&s, &p, &sha)
        .await?
        .ok_or_else(|| ApiError::missing(crate::error::missing::FILE))?;
    let bucket = s
        .storage()
        .map_err(|_| ApiError::missing(crate::error::missing::FILE))?;
    Ok(Response::builder()
        .status(StatusCode::FOUND)
        .header(header::LOCATION, bucket.get_url(&key))
        .header(header::CACHE_CONTROL, "no-store")
        .body(Body::empty())
        .unwrap())
}
