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
    library::Tree,
    state::AppState,
    util::{clean_name, new_id, now},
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
    /// Holds nothing but slides' pictures.
    #[sqlx(skip)]
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    hidden: bool,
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
        "SELECT {COLUMNS} FROM media_folders WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(&s.db)
    .await?
    .ok_or_else(|| ApiError::missing(crate::error::missing::FOLDER))
}

/// Folders shape the device picker, so devices refetch their manifests.
async fn notify_folders_changed(s: &AppState) {
    crate::schedule::notify_screens(s).await;
}

pub async fn list(
    State(s): State<AppState>,
    p: Principal,
    ApiQuery(q): ApiQuery<super::media_folders::FolderQuery>,
) -> ApiResult<Json<Vec<Folder>>> {
    super::assignments::require_user(&p)?;
    if let Some(space) = &q.space_id {
        access::require_space(&p, space, SpaceRole::Operator)?;
    }
    let rows: Vec<Folder> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM media_folders WHERE (?1 IS NULL OR space_id = ?1) ORDER BY position, name"
    )))
    .bind(&q.space_id)
    .fetch_all(&s.db)
    .await?;
    let hidden = crate::library::hidden_folders(&s).await?;
    let all = q.include_renders.unwrap_or(false);
    Ok(Json(
        rows.into_iter()
            .filter(|f| access::can_see_space(&p, &f.space_id))
            .filter(|f| all || !hidden.contains(&f.id))
            .map(|mut f| {
                f.hidden = hidden.contains(&f.id);
                f
            })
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

/// Fresh access checks for a folder write inside its transaction.
pub(super) async fn require_fresh_editor(
    tx: &mut sqlx::SqliteConnection,
    s: &AppState,
    p: &Principal,
    space_id: &str,
) -> ApiResult<()> {
    crate::auth::require_fresh_key_conn(tx, p).await?;
    crate::auth::require_fresh_space_role_conn(tx, s, p, space_id, SpaceRole::Editor).await?;
    if p.kind == crate::auth::Kind::User {
        crate::auth::require_fresh_user_conn(tx, p).await?;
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
        "SELECT COUNT(*) FROM media_folders",
        crate::limits::MAX_PLAYLIST_FOLDERS,
        "playlist folders",
    )
    .await?;
    crate::limits::quota_for_space(
        &s,
        &p,
        "SELECT COUNT(*) FROM media_folders WHERE space_id = ?",
        &input.space_id,
        s.cfg.max_playlist_folders_per_space,
        "playlist folders",
    )
    .await?;
    let name = clean_name(&input.name)?;
    if input.parent_id.is_none() {
        if let Some(id) =
            crate::library::adopt_hidden_folder(&s, &p, &input.space_id, &name).await?
        {
            notify_folders_changed(&s).await;
            return Ok((
                StatusCode::CREATED,
                Json(fetch(&s, &id).await?.for_caller(&p)),
            ));
        }
    }
    let id = new_id();
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    require_fresh_editor(&mut tx, &s, &p, &input.space_id).await?;
    let name = super::media_folders::check_folder_write(
        &mut tx,
        &input.space_id,
        input.parent_id.as_deref(),
        &name,
        None,
    )
    .await?;
    let position = match input.position {
        Some(n) => n,
        None => {
            let max: Option<i64> = sqlx::query_scalar(
                "SELECT MAX(position) FROM media_folders WHERE space_id = ? AND parent_id IS ?",
            )
            .bind(&input.space_id)
            .bind(&input.parent_id)
            .fetch_one(&mut *tx)
            .await?;
            max.map_or(0, |m| m + 1)
        }
    };
    sqlx::query("INSERT INTO media_folders (id, space_id, parent_id, name, position, created_at) VALUES (?, ?, ?, ?, ?, ?)")
        .bind(&id)
        .bind(&input.space_id)
        .bind(&input.parent_id)
        .bind(&name)
        .bind(position)
        .bind(now())
        .execute(&mut *tx)
        .await
        .map_err(super::media_folders::name_taken)?;
    tx.commit().await?;
    notify_folders_changed(&s).await;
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
    // Check and move under one lock, so two moves can't make a cycle between them.
    let _gate = s.folder_gate.lock().await;
    let current = editable(&s, &p, &id).await?;
    let name = match &input.name {
        Some(n) => clean_name(n)?,
        None => current.name,
    };
    let parent = input.parent_id.unwrap_or(current.parent_id);
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    require_fresh_editor(&mut tx, &s, &p, &current.space_id).await?;
    let name = super::media_folders::check_folder_write(
        &mut tx,
        &current.space_id,
        parent.as_deref(),
        &name,
        Some(&id),
    )
    .await?;
    sqlx::query("UPDATE media_folders SET parent_id = ?, name = ?, position = ? WHERE id = ?")
        .bind(&parent)
        .bind(&name)
        .bind(input.position.unwrap_or(current.position))
        .bind(&id)
        .execute(&mut *tx)
        .await
        .map_err(super::media_folders::name_taken)?;
    tx.commit().await?;
    notify_folders_changed(&s).await;
    Ok(Json(fetch(&s, &id).await?.for_caller(&p)))
}

pub async fn delete(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let _gate = s.folder_gate.lock().await;
    let current = editable(&s, &p, &id).await?;
    let tree = Tree::load(&s).await?;
    let sub = tree.subtree(&id);
    let old_path = tree.path(&id);
    let (new_base, offset) = match &current.parent_id {
        Some(pid) => (tree.path(pid), old_path.chars().count() as i64 + 1),
        None => (String::new(), old_path.chars().count() as i64 + 2),
    };
    let sub_json = serde_json::to_string(&sub)?;
    let _media = s.media_gate.lock().await;
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    require_fresh_editor(&mut tx, &s, &p, &current.space_id).await?;
    // Media lives in folders, so a top-level folder's own files have nowhere to move up to:
    // they go to Recently Deleted.
    let trashed = match current.parent_id {
        None => {
            let own = std::slice::from_ref(&id);
            crate::library::trash_folder_files(&mut tx, &p, &current.space_id, &current.name, own)
                .await?
        }
        Some(_) => Default::default(),
    };
    sqlx::query(
        "UPDATE media SET path = ? || substr(path, ?) WHERE folder_id IN (SELECT value FROM json_each(?))",
    )
    .bind(&new_base)
    .bind(offset)
    .bind(&sub_json)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE media SET folder_id = ? WHERE folder_id = ?")
        .bind(&current.parent_id)
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE media_folders SET parent_id = ? WHERE parent_id = ?")
        .bind(&current.parent_id)
        .bind(&id)
        .execute(&mut *tx)
        .await
        .map_err(super::media_folders::name_taken)?;
    sqlx::query("UPDATE playlists SET folder_id = ? WHERE folder_id = ?")
        .bind(&current.parent_id)
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE soundtracks SET folder_id = ? WHERE folder_id = ?")
        .bind(&current.parent_id)
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM media_folders WHERE id = ?")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    crate::library::record_removed_folders(&mut tx, &trashed, std::slice::from_ref(&old_path))
        .await?;
    tx.commit().await?;
    drop(_media);
    if current.parent_id.is_none() {
        let space = &current.space_id;
        crate::library::folder_trashed(&s, &p, trashed, &id, &current.name, space).await?;
    }
    crate::library::notify_media_changed(&s, &current.space_id, None);
    notify_folders_changed(&s).await;
    Ok(StatusCode::NO_CONTENT)
}
