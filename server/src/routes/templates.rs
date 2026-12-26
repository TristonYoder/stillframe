//! Slide templates, one set per space. Viewers read them; editors write them.

use std::collections::HashSet;

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    access,
    auth::{Principal, SpaceRole},
    canvas,
    error::{ApiError, ApiJson, ApiQuery, ApiResult},
    library,
    state::AppState,
    util::{clean_name, new_id, now},
};

const MAX_TEMPLATES: i64 = 5000;
const MAX_TEMPLATES_PER_SPACE: i64 = 500;

#[derive(Serialize, sqlx::FromRow)]
pub struct Template {
    id: String,
    space_id: String,
    name: String,
    version: i64,
    /// Left out of lists.
    #[sqlx(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<Value>,
    updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    updated_by: Option<String>,
    /// What the caller may do: `edit` or `view`.
    #[sqlx(skip)]
    access: &'static str,
}

const COLUMNS: &str = "id, space_id, name, version, updated_at, updated_by";

#[derive(Deserialize)]
pub struct TemplateInput {
    space_id: String,
    name: String,
    source: Value,
}

#[derive(Deserialize)]
pub struct TemplateUpdate {
    base_version: i64,
    name: String,
    source: Value,
}

fn not_found() -> ApiError {
    ApiError::not_found().because("template_not_visible")
}

/// A template the caller can see, with its source.
async fn visible(s: &AppState, p: &Principal, id: &str) -> ApiResult<Template> {
    super::assignments::require_user(p)?;
    let row: Option<Template> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM templates WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(&s.db)
    .await?;
    let mut t = row
        .filter(|t| access::can_see_space(p, &t.space_id))
        .ok_or_else(not_found)?;
    let source: String = sqlx::query_scalar("SELECT source FROM templates WHERE id = ?")
        .bind(id)
        .fetch_one(&s.db)
        .await?;
    t.source = Some(serde_json::from_str(&source)?);
    t.access = access::content_access(p, &t.space_id).as_str();
    Ok(t)
}

/// A template the caller may change, with their access as it is now.
async fn editable(s: &AppState, p: &Principal, id: &str) -> ApiResult<(Principal, Template)> {
    let p = crate::auth::refreshed(s, p).await?;
    let t = visible(s, &p, id).await?;
    access::require_space(&p, &t.space_id, SpaceRole::Editor)?;
    Ok((p, t))
}

pub async fn list(
    State(s): State<AppState>,
    p: Principal,
    ApiQuery(q): ApiQuery<super::ListQuery>,
) -> ApiResult<Json<Vec<Template>>> {
    super::assignments::require_user(&p)?;
    if let Some(space) = &q.space_id {
        access::require_space(&p, space, SpaceRole::Operator)?;
    }
    let mut rows: Vec<Template> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM templates WHERE (?1 IS NULL OR space_id = ?1) ORDER BY name, id"
    )))
    .bind(&q.space_id)
    .fetch_all(&s.db)
    .await?;
    rows.retain(|t| access::can_see_space(&p, &t.space_id));
    for t in &mut rows {
        t.access = access::content_access(&p, &t.space_id).as_str();
    }
    Ok(Json(rows))
}

pub async fn get(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<Json<Template>> {
    Ok(Json(visible(&s, &p, &id).await?))
}

fn check_source(source: &Value) -> ApiResult<()> {
    canvas::check_source(source, canvas::MAX_TEMPLATE_SOURCE_BYTES).map_err(|(reason, message)| {
        ApiError::unprocessable("invalid_template", message).because(reason)
    })
}

/// Records the files the source names: ones in the space, or already held.
async fn record_files(
    conn: &mut sqlx::SqliteConnection,
    id: &str,
    space_id: &str,
    source: &Value,
) -> ApiResult<()> {
    let mut ids = HashSet::new();
    canvas::ids_in(source, &mut ids);
    let held: Vec<String> =
        sqlx::query_scalar("SELECT media_id FROM template_media WHERE template_id = ?")
            .bind(id)
            .fetch_all(&mut *conn)
            .await?;
    sqlx::query("DELETE FROM template_media WHERE template_id = ?")
        .bind(id)
        .execute(&mut *conn)
        .await?;
    sqlx::query(
        "INSERT INTO template_media (template_id, media_id)
         SELECT ?1, id FROM media WHERE id IN (SELECT value FROM json_each(?2))
           AND ((space_id = ?3 AND missing_at IS NULL) OR id IN (SELECT value FROM json_each(?4)))",
    )
    .bind(id)
    .bind(serde_json::to_string(&ids)?)
    .bind(space_id)
    .bind(serde_json::to_string(&held)?)
    .execute(conn)
    .await?;
    Ok(())
}

pub async fn create(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<TemplateInput>,
) -> ApiResult<(StatusCode, Json<Template>)> {
    let p = crate::auth::refreshed(&s, &p).await?;
    super::assignments::require_user(&p)?;
    access::require_space(&p, &input.space_id, SpaceRole::Editor)?;
    library::space(&s, &input.space_id).await?;
    let name = clean_name(&input.name)?;
    check_source(&input.source)?;
    crate::limits::quota(
        &s,
        "SELECT COUNT(*) FROM templates",
        MAX_TEMPLATES,
        "templates",
    )
    .await?;
    crate::limits::quota_for_space(
        &s,
        &p,
        "SELECT COUNT(*) FROM templates WHERE space_id = ?",
        &input.space_id,
        MAX_TEMPLATES_PER_SPACE,
        "templates",
    )
    .await?;
    let id = new_id();
    // Hold `media_gate` so a named file can't change space before it is recorded.
    let gate = s.media_gate.lock().await;
    let mut tx = crate::auth::begin_space_edit(&s, &p, &input.space_id).await?;
    sqlx::query(
        "INSERT INTO templates (id, space_id, name, version, source, updated_at, updated_by)
         VALUES (?, ?, ?, 1, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&input.space_id)
    .bind(&name)
    .bind(serde_json::to_string(&input.source)?)
    .bind(now())
    .bind(&p.subject)
    .execute(&mut *tx)
    .await?;
    record_files(&mut tx, &id, &input.space_id, &input.source).await?;
    tx.commit().await?;
    drop(gate);
    Ok((StatusCode::CREATED, Json(visible(&s, &p, &id).await?)))
}

pub async fn update(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<TemplateUpdate>,
) -> ApiResult<Json<Template>> {
    let (p, current) = editable(&s, &p, &id).await?;
    let name = clean_name(&input.name)?;
    check_source(&input.source)?;
    let gate = s.media_gate.lock().await;
    let mut tx = crate::auth::begin_space_edit(&s, &p, &current.space_id).await?;
    let res = sqlx::query(
        "UPDATE templates SET name = ?, source = ?, version = version + 1, updated_at = ?, updated_by = ?
         WHERE id = ? AND version = ?",
    )
    .bind(&name)
    .bind(serde_json::to_string(&input.source)?)
    .bind(now())
    .bind(&p.subject)
    .bind(&id)
    .bind(input.base_version)
    .execute(&mut *tx)
    .await?;
    if res.rows_affected() == 0 {
        drop(tx);
        return Err(ApiError::version_conflict(
            "Someone else changed this template. Reload and make your change again.",
            "template",
            &visible(&s, &p, &id).await?,
        ));
    }
    record_files(&mut tx, &id, &current.space_id, &input.source).await?;
    tx.commit().await?;
    drop(gate);
    library::sweep_missing(&s).await?;
    Ok(Json(visible(&s, &p, &id).await?))
}

/// Removes it for good. Slides made from it keep their own design and pictures.
pub async fn delete(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let (p, current) = editable(&s, &p, &id).await?;
    let mut tx = crate::auth::begin_space_edit(&s, &p, &current.space_id).await?;
    sqlx::query("DELETE FROM templates WHERE id = ?")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    library::sweep_missing(&s).await?;
    let detail = serde_json::json!({ "kind": "template", "name": current.name, "space_id": current.space_id });
    crate::audit::record(&s, Some(&p), "content.deleted", Some(&id), detail).await;
    Ok(StatusCode::NO_CONTENT)
}
