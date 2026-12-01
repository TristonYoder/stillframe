use crate::error::ApiQuery;
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;

use crate::{
    access,
    auth::{Principal, SpaceRole},
    error::{ApiError, ApiJson, ApiResult},
    state::AppState,
    util::{new_id, now},
};

#[derive(Serialize, FromRow)]
pub struct Folder {
    id: String,
    space_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_id: Option<String>,
    name: String,
    position: i64,
    created_at: String,
    /// What the caller may do: `edit` or `view`.
    #[sqlx(skip)]
    access: &'static str,
}

impl Folder {
    fn for_caller(mut self, p: &Principal) -> Self {
        self.access = access::content_access(p, &self.space_id).as_str();
        self
    }
}

const COLUMNS: &str = "id, space_id, parent_id, name, position, created_at";

async fn fetch(s: &AppState, id: &str) -> ApiResult<Folder> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM playlist_folders WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(&s.db)
    .await?
    .ok_or_else(ApiError::not_found)
}

fn invalid(msg: &str) -> ApiError {
    ApiError::unprocessable("invalid_folder", msg)
}

fn clean_name(name: &str) -> ApiResult<String> {
    let n = name.trim();
    if n.is_empty() {
        return Err(ApiError::bad_request("name must not be empty").because("name_empty"));
    }
    Ok(n.to_string())
}

/// Folders shape the device picker, so devices refetch their manifests.
async fn changed(s: &AppState) {
    crate::schedule::notify_screens(s).await;
}

#[derive(Deserialize)]
pub struct ListQuery {
    space_id: Option<String>,
}

pub async fn list(
    State(s): State<AppState>,
    p: Principal,
    ApiQuery(q): ApiQuery<ListQuery>,
) -> ApiResult<Json<Vec<Folder>>> {
    super::assignments::require_user(&p)?;
    if let Some(space) = &q.space_id {
        access::require_space(&p, space, SpaceRole::Operator)?;
    }
    let rows: Vec<Folder> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM playlist_folders WHERE (?1 IS NULL OR space_id = ?1) ORDER BY position, name"
    )))
    .bind(&q.space_id)
    .fetch_all(&s.db)
    .await?;
    Ok(Json(
        rows.into_iter()
            .filter(|f| access::can_see_space(&p, &f.space_id))
            .map(|f| f.for_caller(&p))
            .collect(),
    ))
}

#[derive(Deserialize)]
pub struct FolderInput {
    space_id: String,
    parent_id: Option<String>,
    name: String,
    position: Option<i64>,
}

async fn check_parent(
    s: &AppState,
    space_id: &str,
    parent: Option<&str>,
    moving: Option<&str>,
) -> ApiResult<()> {
    let mut cur = parent.map(String::from);
    while let Some(id) = cur {
        if Some(id.as_str()) == moving {
            return Err(invalid("a folder can't move into itself or a descendant")
                .because("move_into_self"));
        }
        let row: Option<(String, Option<String>)> =
            sqlx::query_as("SELECT space_id, parent_id FROM playlist_folders WHERE id = ?")
                .bind(&id)
                .fetch_optional(&s.db)
                .await?;
        match row {
            Some((space, next)) if space == space_id => cur = next,
            _ => {
                return Err(
                    invalid("parent folder does not exist in the space").because("parent_unknown")
                )
            }
        }
    }
    Ok(())
}

pub async fn create(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<FolderInput>,
) -> ApiResult<(StatusCode, Json<Folder>)> {
    super::assignments::require_user(&p)?;
    access::require_space(&p, &input.space_id, SpaceRole::Editor)?;
    crate::library::space(&s, &input.space_id).await?;
    crate::limits::quota(
        &s,
        "SELECT COUNT(*) FROM playlist_folders",
        crate::limits::MAX_PLAYLIST_FOLDERS,
        "playlist folders",
    )
    .await?;
    crate::limits::quota_for_space(
        &s,
        &p,
        "SELECT COUNT(*) FROM playlist_folders WHERE space_id = ?",
        &input.space_id,
        s.cfg.max_playlist_folders_per_space,
        "playlist folders",
    )
    .await?;
    let name = clean_name(&input.name)?;
    check_parent(&s, &input.space_id, input.parent_id.as_deref(), None).await?;
    let position = match input.position {
        Some(n) => n,
        None => {
            let (max,): (Option<i64>,) = sqlx::query_as(
                "SELECT MAX(position) FROM playlist_folders WHERE space_id = ? AND parent_id IS ?",
            )
            .bind(&input.space_id)
            .bind(&input.parent_id)
            .fetch_one(&s.db)
            .await?;
            max.map_or(0, |m| m + 1)
        }
    };
    let id = new_id();
    sqlx::query("INSERT INTO playlist_folders (id, space_id, parent_id, name, position, created_at) VALUES (?, ?, ?, ?, ?, ?)")
        .bind(&id)
        .bind(&input.space_id)
        .bind(&input.parent_id)
        .bind(&name)
        .bind(position)
        .bind(now())
        .execute(&s.db)
        .await?;
    changed(&s).await;
    Ok((
        StatusCode::CREATED,
        Json(fetch(&s, &id).await?.for_caller(&p)),
    ))
}

#[derive(Deserialize)]
pub struct FolderPatch {
    #[serde(default, deserialize_with = "crate::models::double_option")]
    parent_id: Option<Option<String>>,
    name: Option<String>,
    position: Option<i64>,
}

/// A folder the caller may change.
async fn editable(s: &AppState, p: &Principal, id: &str) -> ApiResult<Folder> {
    super::assignments::require_user(p)?;
    let folder = fetch(s, id).await?;
    access::require_space(p, &folder.space_id, SpaceRole::Editor)?;
    Ok(folder)
}

pub async fn patch(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<FolderPatch>,
) -> ApiResult<Json<Folder>> {
    let current = editable(&s, &p, &id).await?;
    let name = match &input.name {
        Some(n) => clean_name(n)?,
        None => current.name,
    };
    let parent = input.parent_id.unwrap_or(current.parent_id);
    check_parent(&s, &current.space_id, parent.as_deref(), Some(&id)).await?;
    sqlx::query("UPDATE playlist_folders SET parent_id = ?, name = ?, position = ? WHERE id = ?")
        .bind(&parent)
        .bind(&name)
        .bind(input.position.unwrap_or(current.position))
        .bind(&id)
        .execute(&s.db)
        .await?;
    changed(&s).await;
    Ok(Json(fetch(&s, &id).await?.for_caller(&p)))
}

pub async fn delete(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let current = editable(&s, &p, &id).await?;
    let mut tx = s.db.begin().await?;
    sqlx::query("UPDATE playlist_folders SET parent_id = ? WHERE parent_id = ?")
        .bind(&current.parent_id)
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE playlists SET folder_id = ? WHERE folder_id = ?")
        .bind(&current.parent_id)
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM playlist_folders WHERE id = ?")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    changed(&s).await;
    Ok(StatusCode::NO_CONTENT)
}
