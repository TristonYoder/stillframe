use crate::error::ApiQuery;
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
    library::{self, Access, Tree},
    models::double_option,
    state::AppState,
    util::{new_id, now},
};

const MAX_FOLDER_DEPTH: usize = 32;
const MAX_FOLDER_PATH_BYTES: usize = 4096;

fn path_depth(path: &str) -> usize {
    if path.is_empty() {
        0
    } else {
        path.split('/').count()
    }
}

fn check_folder_limits(
    parent_path: Option<&str>,
    name: &str,
    subtree_max_extra_depth: usize,
) -> ApiResult<()> {
    let (depth, full_len) = match parent_path {
        Some(p) => (path_depth(p) + 1, p.len() + 1 + name.len()),
        None => (1, name.len()),
    };
    if depth + subtree_max_extra_depth > MAX_FOLDER_DEPTH {
        return Err(
            ApiError::unprocessable("folder_too_deep", "folder nesting is too deep")
                .because("folder_too_deep")
                .with("max_depth", MAX_FOLDER_DEPTH as i64),
        );
    }
    // conservative total path bound (name/parent bytes; descendants checked separately on move)
    if full_len > MAX_FOLDER_PATH_BYTES {
        return Err(
            ApiError::unprocessable("folder_path_too_long", "folder path is too long")
                .because("folder_path_too_long")
                .with("max_bytes", MAX_FOLDER_PATH_BYTES as i64),
        );
    }
    Ok(())
}

fn folder_json(tree: &Tree, id: &str, access: Access) -> Value {
    let f = &tree.folders[id];
    let mut v = json!({
        "id": f.id, "space_id": f.space_id, "name": f.name, "path": tree.path(id),
        "access": access.as_str(), "created_at": f.created_at,
    });
    if let Some(pid) = &f.parent_id {
        v["parent_id"] = json!(pid);
    }
    v
}

pub(super) fn name_taken(e: sqlx::Error) -> ApiError {
    match &e {
        sqlx::Error::Database(d) if d.is_unique_violation() => {
            ApiError::conflict("name_taken", "that name is already used here").because("folder")
        }
        _ => e.into(),
    }
}

pub async fn list(
    State(s): State<AppState>,
    p: Principal,
    ApiQuery(q): ApiQuery<super::ListQuery>,
) -> ApiResult<Json<Vec<Value>>> {
    super::assignments::require_user(&p)?;
    if let Some(space) = &q.space_id {
        access::require_space(&p, space, SpaceRole::Operator)?;
    }
    let tree = Tree::load(&s).await?;
    let mut out: Vec<(String, String, Value)> = tree
        .folders
        .values()
        .filter(|f| q.space_id.as_ref().is_none_or(|sp| *sp == f.space_id))
        .filter_map(|f| {
            let a = access::folder_access(&p, &tree, &f.id);
            (a != Access::None).then(|| {
                (
                    f.space_id.clone(),
                    tree.path(&f.id).to_lowercase(),
                    folder_json(&tree, &f.id, a),
                )
            })
        })
        .collect();
    out.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    Ok(Json(out.into_iter().map(|(_, _, v)| v).collect()))
}

/// The folder tree, for a caller with at least `min` on the folder.
async fn held(s: &AppState, p: &Principal, id: &str, min: Access) -> ApiResult<Tree> {
    super::assignments::require_user(p)?;
    let tree = Tree::load(s).await?;
    tree.get(id)?;
    access::require_folder(p, &tree, id, min)?;
    Ok(tree)
}

pub async fn get(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let tree = held(&s, &p, &id, Access::View).await?;
    Ok(Json(folder_json(
        &tree,
        &id,
        access::folder_access(&p, &tree, &id),
    )))
}

#[derive(Deserialize)]
pub struct FolderInput {
    space_id: String,
    parent_id: Option<String>,
    name: String,
}

pub async fn create(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<FolderInput>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    super::assignments::require_user(&p)?;
    access::require_space(&p, &input.space_id, SpaceRole::Editor)?;
    library::space(&s, &input.space_id).await?;
    crate::limits::quota(
        &s,
        "SELECT COUNT(*) FROM media_folders",
        crate::limits::MAX_MEDIA_FOLDERS,
        "media folders",
    )
    .await?;
    crate::limits::quota_for_space(
        &s,
        &p,
        "SELECT COUNT(*) FROM media_folders WHERE space_id = ?",
        &input.space_id,
        crate::limits::MAX_MEDIA_FOLDERS_PER_SPACE,
        "media folders",
    )
    .await?;
    let name = library::check_name(&input.name)?;
    if let Some(pid) = &input.parent_id {
        let tree = Tree::load(&s).await?;
        let parent = tree.get(pid)?;
        access::require_folder(&p, &tree, pid, Access::Edit)?;
        if parent.space_id != input.space_id {
            return Err(ApiError::unprocessable(
                "invalid_folder",
                "the parent folder is in another space",
            )
            .because("parent_other_space"));
        }
        let parent_path = tree.path(pid);
        check_folder_limits(Some(&parent_path), &name, 0)?;
    } else {
        check_folder_limits(None, &name, 0)?;
    }
    let id = new_id();
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    crate::auth::require_fresh_key_conn(&mut tx, &p).await?;
    crate::auth::require_fresh_space_role_conn(&mut tx, &s, &p, &input.space_id, SpaceRole::Editor)
        .await?;
    if p.kind == crate::auth::Kind::User {
        crate::auth::require_fresh_user_conn(&mut tx, &p).await?;
    }
    sqlx::query("INSERT INTO media_folders (id, space_id, parent_id, name, created_at) VALUES (?, ?, ?, ?, ?)")
        .bind(&id)
        .bind(&input.space_id)
        .bind(&input.parent_id)
        .bind(&name)
        .bind(now())
        .execute(&mut *tx)
        .await
        .map_err(name_taken)?;
    tx.commit().await?;
    library::notify_media_changed(&s, &input.space_id, input.parent_id.as_deref());
    let tree = Tree::load(&s).await?;
    Ok((
        StatusCode::CREATED,
        Json(folder_json(
            &tree,
            &id,
            access::folder_access(&p, &tree, &id),
        )),
    ))
}

#[derive(Deserialize)]
pub struct FolderPatch {
    name: Option<String>,
    #[serde(default, deserialize_with = "double_option")]
    parent_id: Option<Option<String>>,
}

/// Renames or moves a folder within its space. Only the database changes. Bucket keys stay.
pub async fn patch(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<FolderPatch>,
) -> ApiResult<Json<Value>> {
    // Read the tree and move under one lock, so two moves can't make a cycle between them.
    let _gate = s.folder_gate.lock().await;
    let tree = held(&s, &p, &id, Access::Edit).await?;
    let folder = tree.get(&id)?.clone();
    let name = match &input.name {
        Some(n) => library::check_name(n)?,
        None => folder.name.clone(),
    };
    let parent = match &input.parent_id {
        None => folder.parent_id.clone(),
        Some(None) => None,
        Some(Some(pid)) => {
            let target = tree.get(pid)?;
            access::require_folder(&p, &tree, pid, Access::Edit)?;
            if target.space_id != folder.space_id || tree.subtree(&id).contains(pid) {
                return Err(ApiError::unprocessable(
                    "invalid_folder",
                    "a folder can't move into itself, a subfolder, or another space",
                )
                .because("move_invalid"));
            }
            Some(pid.clone())
        }
    };
    if name == folder.name && parent == folder.parent_id {
        return Ok(Json(folder_json(
            &tree,
            &id,
            access::folder_access(&p, &tree, &id),
        )));
    }
    let old_path = tree.path(&id);
    let new_path = match &parent {
        Some(pid) => format!("{}/{name}", tree.path(pid)),
        None => name.clone(),
    };
    let sub = tree.subtree(&id);
    // Depth and total path length caps (R5-05).
    let base_depth = path_depth(&new_path);
    let old_depth = path_depth(&old_path);
    let extra_depth = sub
        .iter()
        .map(|fid| path_depth(&tree.path(fid)).saturating_sub(old_depth))
        .max()
        .unwrap_or(0);
    if base_depth + extra_depth > MAX_FOLDER_DEPTH {
        return Err(
            ApiError::unprocessable("folder_too_deep", "folder nesting is too deep")
                .because("folder_too_deep")
                .with("max_depth", MAX_FOLDER_DEPTH as i64),
        );
    }
    let max_old_len = sub
        .iter()
        .map(|fid| tree.path(fid).len())
        .max()
        .unwrap_or(old_path.len());
    let max_new_len = new_path.len() + max_old_len.saturating_sub(old_path.len());
    if max_new_len > MAX_FOLDER_PATH_BYTES {
        return Err(
            ApiError::unprocessable("folder_path_too_long", "folder path is too long")
                .because("folder_path_too_long")
                .with("max_bytes", MAX_FOLDER_PATH_BYTES as i64),
        );
    }
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    crate::auth::require_fresh_key_conn(&mut tx, &p).await?;
    crate::auth::require_fresh_space_role_conn(
        &mut tx,
        &s,
        &p,
        &folder.space_id,
        SpaceRole::Editor,
    )
    .await?;
    if p.kind == crate::auth::Kind::User {
        crate::auth::require_fresh_user_conn(&mut tx, &p).await?;
    }
    sqlx::query("UPDATE media_folders SET name = ?, parent_id = ? WHERE id = ?")
        .bind(&name)
        .bind(&parent)
        .bind(&id)
        .execute(&mut *tx)
        .await
        .map_err(name_taken)?;
    sqlx::query(
        "UPDATE media SET path = ? || substr(path, ?) WHERE folder_id IN (SELECT value FROM json_each(?))",
    )
    .bind(&new_path)
    .bind(old_path.chars().count() as i64 + 1)
    .bind(serde_json::to_string(&sub)?)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    library::notify_media_changed(&s, &folder.space_id, None);
    let tree = Tree::load(&s).await?;
    Ok(Json(folder_json(
        &tree,
        &id,
        access::folder_access(&p, &tree, &id),
    )))
}

pub async fn delete(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let _gate = s.folder_gate.lock().await;
    let tree = held(&s, &p, &id, Access::Edit).await?;
    let space_id = tree.get(&id)?.space_id.clone();
    let sub = tree.subtree(&id);
    let files: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM media WHERE folder_id IN (SELECT value FROM json_each(?))",
    )
    .bind(serde_json::to_string(&sub)?)
    .fetch_all(&s.db)
    .await?;
    for file in &files {
        library::delete_media(&s, &p, file).await?;
    }
    for f in sub.iter().rev() {
        sqlx::query("DELETE FROM media_folders WHERE id = ?")
            .bind(f)
            .execute(&s.db)
            .await?;
    }
    library::notify_media_changed(&s, &space_id, None);
    Ok(StatusCode::NO_CONTENT)
}

pub async fn usage(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let _heavy = crate::limits::heavy(&s, &p).await?;
    let tree = held(&s, &p, &id, Access::View).await?;
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM media WHERE folder_id IN (SELECT value FROM json_each(?))",
    )
    .bind(serde_json::to_string(&tree.subtree(&id))?)
    .fetch_all(&s.db)
    .await?;
    Ok(Json(library::usage(&s, &p, &ids).await?))
}
