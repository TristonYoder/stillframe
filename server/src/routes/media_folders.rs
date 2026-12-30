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

fn folder_too_deep() -> ApiError {
    ApiError::unprocessable(
        "folder_too_deep",
        "Folders are nested too deep. Move this one higher up.",
    )
    .because("folder_too_deep")
    .with("max_depth", MAX_FOLDER_DEPTH as i64)
}

fn folder_path_too_long() -> ApiError {
    ApiError::unprocessable(
        "folder_path_too_long",
        "The folder path is too long. Use shorter names or fewer levels.",
    )
    .because("folder_path_too_long")
    .with("max_bytes", MAX_FOLDER_PATH_BYTES as i64)
}

/// Validates a folder's place in the tree for a write (the name was checked by the caller,
/// under its route's rules). Shared by `/v1/folders` and `/v1/media-folders`, and run inside
/// the caller's write transaction.
/// `moving` is the folder being moved: its subtree is measured against the caps too.
pub(super) async fn check_folder_write(
    conn: &mut sqlx::SqliteConnection,
    space_id: &str,
    parent: Option<&str>,
    name: &str,
    moving: Option<&str>,
) -> ApiResult<String> {
    let name = name.to_string();
    // Walk up from the parent: it must exist in this space, with no loop.
    let mut parts: Vec<String> = vec![];
    let mut seen = std::collections::HashSet::new();
    let mut cur = parent.map(str::to_string);
    while let Some(id) = cur {
        if !seen.insert(id.clone()) {
            return Err(ApiError::unprocessable(
                "invalid_folder",
                "These folders contain each other. Move one out and try again.",
            )
            .because("folder_cycle"));
        }
        if Some(id.as_str()) == moving {
            return Err(ApiError::unprocessable(
                "invalid_folder",
                "A folder can't move into itself or its subfolders. Pick another destination.",
            )
            .because("move_into_self"));
        }
        let row: Option<(String, Option<String>, String)> =
            sqlx::query_as("SELECT space_id, parent_id, name FROM media_folders WHERE id = ?")
                .bind(&id)
                .fetch_optional(&mut *conn)
                .await?;
        let Some((space, next, n)) = row else {
            return Err(ApiError::unprocessable(
                "invalid_folder",
                "That parent folder isn't in this space. Refresh and pick another.",
            )
            .because("parent_unknown"));
        };
        if space != space_id {
            return Err(ApiError::unprocessable(
                "invalid_folder",
                "That parent folder is in another space. Pick one in this space.",
            )
            .because("parent_other_space"));
        }
        parts.push(n);
        cur = next;
    }
    let parent_depth = parts.len();
    let parent_len: usize =
        parts.iter().map(String::len).sum::<usize>() + parent_depth.saturating_sub(1);
    let new_depth = parent_depth + 1;
    let new_len = if parts.is_empty() {
        name.len()
    } else {
        parent_len + 1 + name.len()
    };
    if new_depth > MAX_FOLDER_DEPTH {
        return Err(folder_too_deep());
    }
    if new_len > MAX_FOLDER_PATH_BYTES {
        return Err(folder_path_too_long());
    }
    if let Some(moving_id) = moving {
        // Measure the moved subtree against its new place.
        let rows: Vec<(String, Option<String>, String)> =
            sqlx::query_as("SELECT id, parent_id, name FROM media_folders WHERE space_id = ?")
                .bind(space_id)
                .fetch_all(&mut *conn)
                .await?;
        let map: std::collections::HashMap<String, (Option<String>, String)> = rows
            .into_iter()
            .map(|(id, parent, name)| (id, (parent, name)))
            .collect();
        let path = |id: &str| -> String {
            let mut names: Vec<String> = vec![];
            let mut cur = Some(id.to_string());
            let mut seen = std::collections::HashSet::new();
            while let Some(id) = cur {
                if !seen.insert(id.clone()) {
                    break;
                }
                let Some((parent, name)) = map.get(&id) else {
                    break;
                };
                names.push(name.clone());
                cur = parent.clone();
            }
            names.reverse();
            names.join("/")
        };
        let old_path = path(moving_id);
        let old_depth = path_depth(&old_path);
        let mut sub = vec![moving_id.to_string()];
        let mut in_sub: std::collections::HashSet<String> = sub.iter().cloned().collect();
        let mut i = 0;
        while i < sub.len() {
            let cur = sub[i].clone();
            for (id, (parent, _)) in &map {
                if parent.as_deref() == Some(cur.as_str()) && in_sub.insert(id.clone()) {
                    sub.push(id.clone());
                }
            }
            i += 1;
        }
        let mut extra_depth = 0;
        let mut max_old_len = old_path.len();
        for id in &sub {
            let path = path(id);
            extra_depth = extra_depth.max(path_depth(&path).saturating_sub(old_depth));
            max_old_len = max_old_len.max(path.len());
        }
        if new_depth + extra_depth > MAX_FOLDER_DEPTH {
            return Err(folder_too_deep());
        }
        if new_len + max_old_len.saturating_sub(old_path.len()) > MAX_FOLDER_PATH_BYTES {
            return Err(folder_path_too_long());
        }
    }
    Ok(name)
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
        sqlx::Error::Database(d) if d.is_unique_violation() => ApiError::conflict(
            "name_taken",
            "That name is already used here. Pick a different name.",
        )
        .because("folder"),
        _ => e.into(),
    }
}

pub async fn list(
    State(s): State<AppState>,
    p: Principal,
    ApiQuery(q): ApiQuery<FolderQuery>,
) -> ApiResult<Json<Vec<Value>>> {
    super::assignments::require_user(&p)?;
    if let Some(space) = &q.space_id {
        access::require_space(&p, space, SpaceRole::Operator)?;
    }
    // Paths are walked and lowercased for every visible folder; don't let listings pile up.
    let _heavy = crate::limits::heavy(&s, &p).await?;
    let tree = Tree::load(&s).await?;
    let hidden = library::hidden_folders(&s).await?;
    let mut out: Vec<(String, String, Value)> = tree
        .folders
        .values()
        .filter(|f| q.space_id.as_ref().is_none_or(|sp| *sp == f.space_id))
        .filter(|f| q.include_renders.unwrap_or(false) || !hidden.contains(&f.id))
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

#[derive(Deserialize)]
pub struct FolderQuery {
    space_id: Option<String>,
    /// Also the folders that only hold slides' pictures.
    include_renders: Option<bool>,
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
    // A hidden folder of slides' pictures by this name becomes the person's own.
    if input.parent_id.is_none() {
        let hidden = library::hidden_folders(&s).await?;
        let tree = Tree::load(&s).await?;
        let taken = tree.folders.values().find(|f| {
            hidden.contains(&f.id)
                && f.space_id == input.space_id
                && f.parent_id.is_none()
                && f.name.eq_ignore_ascii_case(&name)
        });
        if let Some(f) = taken {
            drop(crate::auth::begin_space_edit(&s, &p, &input.space_id).await?);
            sqlx::query("UPDATE media_folders SET slide_renders = 0 WHERE id = ?")
                .bind(&f.id)
                .execute(&s.db)
                .await?;
            library::notify_media_changed(&s, &input.space_id, None);
            return Ok((
                StatusCode::CREATED,
                Json(folder_json(
                    &tree,
                    &f.id,
                    access::folder_access(&p, &tree, &f.id),
                )),
            ));
        }
    }
    if let Some(pid) = &input.parent_id {
        let tree = Tree::load(&s).await?;
        let parent = tree.get(pid)?;
        access::require_folder(&p, &tree, pid, Access::Edit)?;
        if parent.space_id != input.space_id {
            return Err(ApiError::unprocessable(
                "invalid_folder",
                "That parent folder is in another space. Pick one in this space.",
            )
            .because("parent_other_space"));
        }
    }
    let id = new_id();
    let mut tx = crate::auth::begin_space_edit(&s, &p, &input.space_id).await?;
    let name = check_folder_write(
        &mut tx,
        &input.space_id,
        input.parent_id.as_deref(),
        &name,
        None,
    )
    .await?;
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
                    "A folder can't move into itself, a subfolder or another space. Pick another destination.",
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
    let mut tx = crate::auth::begin_space_edit(&s, &p, &folder.space_id).await?;
    check_folder_write(
        &mut tx,
        &folder.space_id,
        parent.as_deref(),
        &name,
        Some(&id),
    )
    .await?;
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
    let folder = tree.get(&id)?;
    let (space_id, name) = (folder.space_id.clone(), folder.name.clone());
    let sub = tree.subtree(&id);
    let media = s.media_gate.lock().await;
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    super::folders::require_fresh_editor(&mut tx, &s, &p, &space_id).await?;
    let trashed = library::trash_folder_files(&mut tx, &p, &space_id, &name, &sub).await?;
    let mut removed = vec![];
    for f in sub.iter().rev() {
        let gone = sqlx::query("DELETE FROM media_folders WHERE id = ?")
            .bind(f)
            .execute(&mut *tx)
            .await?;
        if gone.rows_affected() == 1 {
            removed.push(tree.path(f));
        }
    }
    removed.reverse();
    library::record_removed_folders(&mut tx, &trashed, &removed).await?;
    tx.commit().await?;
    drop(media);
    library::folder_trashed(&s, &p, trashed, &id, &name, &space_id).await?;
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

/// The top-level folder a copy lands its files in: found by name, or made within the server's
/// and the space's folder caps (playlist and soundtrack copies share it).
pub(super) async fn landing_folder(
    s: &AppState,
    p: &crate::auth::Principal,
    space_id: &str,
    name: &str,
) -> ApiResult<String> {
    let found: Option<String> = sqlx::query_scalar(
        "SELECT id FROM media_folders WHERE space_id = ? AND parent_id IS NULL AND name = ? COLLATE NOCASE",
    )
    .bind(space_id)
    .bind(name)
    .fetch_optional(&s.db)
    .await?;
    if let Some(id) = found {
        return Ok(id);
    }
    crate::limits::quota(
        s,
        "SELECT COUNT(*) FROM media_folders",
        crate::limits::MAX_MEDIA_FOLDERS,
        "media folders",
    )
    .await?;
    crate::limits::quota_for_space(
        s,
        p,
        "SELECT COUNT(*) FROM media_folders WHERE space_id = ?",
        space_id,
        crate::limits::MAX_MEDIA_FOLDERS_PER_SPACE,
        "media folders",
    )
    .await?;
    let id = new_id();
    sqlx::query("INSERT INTO media_folders (id, space_id, name, created_at) VALUES (?, ?, ?, ?)")
        .bind(&id)
        .bind(space_id)
        .bind(name)
        .bind(now())
        .execute(&s.db)
        .await?;
    Ok(id)
}
