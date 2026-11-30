use crate::error::ApiQuery;
use std::collections::HashSet;

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    access,
    auth::{Principal, Role},
    error::{ApiError, ApiJson, ApiResult},
    library::{self, Access, Tree},
    models::{double_option, Media, MEDIA_COLUMNS},
    reach::World,
    state::AppState,
    util::{new_id, now},
};

fn folder_json(tree: &Tree, id: &str, access: Access) -> Value {
    let f = &tree.folders[id];
    let mut v = json!({
        "id": f.id, "library_id": f.library_id, "name": f.name, "path": tree.path(id),
        "access": access.as_str(), "created_at": f.created_at,
    });
    if let Some(pid) = &f.parent_id {
        v["parent_id"] = json!(pid);
    }
    v
}

fn name_taken(e: sqlx::Error) -> ApiError {
    match &e {
        sqlx::Error::Database(d) if d.is_unique_violation() => {
            ApiError::conflict("name_taken", "that name is already used here").because("folder")
        }
        _ => e.into(),
    }
}

#[derive(Deserialize)]
pub struct ListQuery {
    library_id: Option<String>,
    team_id: Option<String>,
}

pub async fn list(
    State(s): State<AppState>,
    p: Principal,
    ApiQuery(q): ApiQuery<ListQuery>,
) -> ApiResult<Json<Vec<Value>>> {
    super::assignments::require_user(&p)?;
    if let Some(t) = &q.team_id {
        s.require_team(&p, t, Role::Viewer).await?;
    }
    let (w, tree) = (World::load(&s).await?, Tree::load(&s).await?);
    let mut access: Vec<(String, Access)> = vec![];
    for id in tree.folders.keys() {
        if q.library_id
            .as_ref()
            .is_some_and(|l| *l != tree.folders[id].library_id)
        {
            continue;
        }
        let a = match &q.team_id {
            Some(t) if access::team_reaches_folder(&w, &tree, t, id) => {
                if p.role_in(t).is_some_and(|r| r >= Role::Editor) {
                    Access::Edit
                } else {
                    Access::View
                }
            }
            Some(_) => Access::None,
            None => access::folder_access(&p, &w, &tree, id),
        };
        if a != Access::None {
            access.push((id.clone(), a));
        }
    }
    let reached: HashSet<String> = access.iter().map(|(id, _)| id.clone()).collect();
    let mut ancestors: HashSet<String> = HashSet::new();
    for id in &reached {
        for a in tree.ancestors(id) {
            if !reached.contains(&a.id) {
                ancestors.insert(a.id.clone());
            }
        }
    }
    access.extend(ancestors.into_iter().map(|id| (id, Access::None)));
    let mut out: Vec<(String, String, Value)> = access
        .into_iter()
        .map(|(id, a)| {
            (
                tree.folders[&id].library_id.clone(),
                tree.path(&id).to_lowercase(),
                folder_json(&tree, &id, a),
            )
        })
        .collect();
    out.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
    Ok(Json(out.into_iter().map(|(_, _, v)| v).collect()))
}

pub async fn get(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    super::assignments::require_user(&p)?;
    let (w, tree) = (World::load(&s).await?, Tree::load(&s).await?);
    tree.get(&id)?;
    access::require_folder(&p, &w, &tree, &id, Access::View)?;
    Ok(Json(folder_json(
        &tree,
        &id,
        access::folder_access(&p, &w, &tree, &id),
    )))
}

#[derive(Deserialize)]
pub struct FolderInput {
    library_id: String,
    parent_id: Option<String>,
    name: String,
}

pub async fn create(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<FolderInput>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    super::assignments::require_user(&p)?;
    crate::limits::quota(
        &s,
        "SELECT COUNT(*) FROM media_folders",
        crate::limits::MAX_MEDIA_FOLDERS,
        "media folders",
    )
    .await?;
    let name = library::check_name(&input.name)?;
    let lib = library::library(&s, &input.library_id).await?;
    let (w, tree) = (World::load(&s).await?, Tree::load(&s).await?);
    match &input.parent_id {
        None => p.require_admin()?,
        Some(pid) => {
            let parent = tree.get(pid)?;
            if parent.library_id != lib.id {
                return Err(ApiError::unprocessable(
                    "invalid_folder",
                    "the parent folder is in another library",
                )
                .because("parent_other_library"));
            }
            access::require_folder(&p, &w, &tree, pid, Access::Edit)?;
        }
    }
    let id = new_id();
    sqlx::query("INSERT INTO media_folders (id, library_id, parent_id, name, created_at) VALUES (?, ?, ?, ?, ?)")
        .bind(&id)
        .bind(&lib.id)
        .bind(&input.parent_id)
        .bind(&name)
        .bind(now())
        .execute(&s.db)
        .await
        .map_err(name_taken)?;
    library::changed(&s, input.parent_id.as_deref());
    let tree = Tree::load(&s).await?;
    Ok((
        StatusCode::CREATED,
        Json(folder_json(
            &tree,
            &id,
            access::folder_access(&p, &w, &tree, &id),
        )),
    ))
}

#[derive(Deserialize)]
pub struct FolderPatch {
    name: Option<String>,
    #[serde(default, deserialize_with = "double_option")]
    parent_id: Option<Option<String>>,
}

async fn has_files(s: &AppState, folder_ids: &[String]) -> ApiResult<bool> {
    let (n,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM media WHERE folder_id IN (SELECT value FROM json_each(?))",
    )
    .bind(serde_json::to_string(folder_ids)?)
    .fetch_one(&s.db)
    .await?;
    Ok(n > 0)
}

pub async fn patch(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<FolderPatch>,
) -> ApiResult<Json<Value>> {
    super::assignments::require_user(&p)?;
    let (w, tree) = (World::load(&s).await?, Tree::load(&s).await?);
    let folder = tree.get(&id)?.clone();
    access::require_folder(&p, &w, &tree, &id, Access::Edit)?;
    if folder.parent_id.is_none() {
        p.require_admin()?;
    }
    let name = match &input.name {
        Some(n) => library::check_name(n)?,
        None => folder.name.clone(),
    };
    let parent = match &input.parent_id {
        None => folder.parent_id.clone(),
        Some(None) => {
            p.require_admin()?;
            None
        }
        Some(Some(pid)) => {
            let target = tree.get(pid)?;
            if target.library_id != folder.library_id || tree.subtree(&id).contains(pid) {
                return Err(ApiError::unprocessable(
                    "invalid_folder",
                    "a folder can't move into itself, a subfolder, or another library",
                )
                .because("move_invalid"));
            }
            access::require_folder(&p, &w, &tree, pid, Access::Edit)?;
            Some(pid.clone())
        }
    };
    if name == folder.name && parent == folder.parent_id {
        return Ok(Json(folder_json(
            &tree,
            &id,
            access::folder_access(&p, &w, &tree, &id),
        )));
    }
    let old_path = tree.path(&id);
    let new_path = match &parent {
        Some(pid) => format!("{}/{name}", tree.path(pid)),
        None => name.clone(),
    };
    let taken: Option<(String,)> = sqlx::query_as(
        "SELECT id FROM media_folders WHERE library_id = ? AND COALESCE(parent_id, '') = COALESCE(?, '') AND name = ? COLLATE NOCASE AND id != ?",
    )
    .bind(&folder.library_id)
    .bind(&parent)
    .bind(&name)
    .bind(&id)
    .fetch_optional(&s.db)
    .await?;
    if taken.is_some() {
        return Err(
            ApiError::conflict("name_taken", "that name is already used here").because("folder"),
        );
    }
    let lib = library::library(&s, &folder.library_id).await?;
    let sub = tree.subtree(&id);
    if old_path != new_path {
        match lib.bucket(&s)? {
            Some(b) => b.rename_dir(&old_path, &new_path).await?,
            // Without storage only an empty folder can be renamed: its files' objects couldn't follow.
            None if has_files(&s, &sub).await? => return Err(library::storage_not_configured()),
            None => {}
        }
    }
    let mut tx = s.db.begin().await?;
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
    library::changed(&s, None);
    let tree = Tree::load(&s).await?;
    Ok(Json(folder_json(
        &tree,
        &id,
        access::folder_access(&p, &w, &tree, &id),
    )))
}

pub async fn delete(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    super::assignments::require_user(&p)?;
    let (w, tree) = (World::load(&s).await?, Tree::load(&s).await?);
    let folder = tree.get(&id)?.clone();
    access::require_folder(&p, &w, &tree, &id, Access::Edit)?;
    if folder.parent_id.is_none() {
        p.require_admin()?;
    }
    let sub = tree.subtree(&id);
    let files: Vec<Media> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {MEDIA_COLUMNS} FROM media WHERE folder_id IN (SELECT value FROM json_each(?))"
    )))
    .bind(serde_json::to_string(&sub)?)
    .fetch_all(&s.db)
    .await?;
    for m in &files {
        library::delete_media(&s, &p, m).await?;
    }
    let lib = library::library(&s, &folder.library_id).await?;
    if let Some(b) = lib.bucket(&s)? {
        b.remove_dir(&tree.path(&id)).await?;
    }
    for f in sub.iter().rev() {
        sqlx::query("DELETE FROM media_folders WHERE id = ?")
            .bind(f)
            .execute(&s.db)
            .await?;
    }
    library::changed(&s, None);
    Ok(StatusCode::NO_CONTENT)
}

pub async fn usage(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let _heavy = crate::limits::heavy(&s, &p).await?;
    super::assignments::require_user(&p)?;
    let (w, tree) = (World::load(&s).await?, Tree::load(&s).await?);
    tree.get(&id)?;
    access::require_folder(&p, &w, &tree, &id, Access::View)?;
    let ids: Vec<(String,)> =
        sqlx::query_as("SELECT id FROM media WHERE folder_id IN (SELECT value FROM json_each(?))")
            .bind(serde_json::to_string(&tree.subtree(&id))?)
            .fetch_all(&s.db)
            .await?;
    let ids: Vec<String> = ids.into_iter().map(|(i,)| i).collect();
    Ok(Json(library::usage(&s, &p, &ids).await?))
}
