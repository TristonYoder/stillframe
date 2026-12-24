use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::FromRow;

use crate::{
    auth::Principal,
    error::{ApiError, ApiJson, ApiResult},
    library,
    state::AppState,
    util::{is_sha256, new_id, now},
};

#[derive(Serialize, FromRow)]
pub struct FloorPlan {
    id: String,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    image_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image_width: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image_height: Option<i64>,
    position: i64,
    created_at: String,
}

const COLUMNS: &str = "id, name, image_sha256, image_width, image_height, position, created_at";

#[derive(Deserialize)]
pub struct FloorPlanInput {
    name: String,
    #[serde(default)]
    image_sha256: Option<String>,
    #[serde(default)]
    image_width: Option<i64>,
    #[serde(default)]
    image_height: Option<i64>,
    #[serde(default)]
    position: Option<i64>,
}

const MAX_IMAGE_SIDE: i64 = 100_000;

fn validate(input: &mut FloorPlanInput) -> ApiResult<()> {
    input.name = crate::util::clean_name(&input.name)?;
    if input.image_sha256.as_deref().is_some_and(|h| !is_sha256(h)) {
        return Err(ApiError::bad_request(
            "The image checksum isn't valid. Update the app and try again.",
        )
        .because("sha256_invalid"));
    }
    if input.image_width.is_some_and(|w| w < 1) || input.image_height.is_some_and(|h| h < 1) {
        return Err(
            ApiError::bad_request("That image size isn't valid. Pick another image.")
                .because("image_size_invalid"),
        );
    }
    if input.image_width.is_some_and(|w| w > MAX_IMAGE_SIDE)
        || input.image_height.is_some_and(|h| h > MAX_IMAGE_SIDE)
    {
        return Err(ApiError::unprocessable(
            "invalid_floor_plan",
            "That image is too large. Use one of 100,000 pixels a side or less.",
        )
        .because("image_too_large")
        .with("max", MAX_IMAGE_SIDE));
    }
    Ok(())
}

async fn check_blob(s: &AppState, input: &FloorPlanInput) -> ApiResult<()> {
    if let Some(sha) = &input.image_sha256 {
        if !library::bucket_blob_valid(s, sha).await? {
            return Err(ApiError::unprocessable(
                "blob_missing",
                "The image hasn't finished uploading. Upload it again, then save.",
            )
            .because("image"));
        }
    }
    Ok(())
}

async fn fetch(s: &AppState, id: &str) -> ApiResult<FloorPlan> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM floor_plans WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(&s.db)
    .await?
    .ok_or_else(|| ApiError::missing(crate::error::missing::FLOOR_PLAN))
}

fn broadcast_floor_plans_changed(s: &AppState) {
    s.hub
        .broadcast_all(&json!({ "type": "floor_plans_changed" }));
}

pub async fn list(State(s): State<AppState>, p: Principal) -> ApiResult<Json<Vec<FloorPlan>>> {
    super::assignments::require_user(&p)?;
    let rows = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM floor_plans ORDER BY position, created_at"
    )))
    .fetch_all(&s.db)
    .await?;
    Ok(Json(rows))
}

pub async fn create(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(mut input): ApiJson<FloorPlanInput>,
) -> ApiResult<(StatusCode, Json<FloorPlan>)> {
    p.require_admin()?;
    validate(&mut input)?;
    check_blob(&s, &input).await?;
    let id = new_id();
    let mut tx = crate::auth::begin_org_admin(&s, &p).await?;
    let position = match input.position {
        Some(n) => n,
        None => {
            let max: Option<i64> = sqlx::query_scalar("SELECT MAX(position) FROM floor_plans")
                .fetch_one(&mut *tx)
                .await?;
            max.map_or(0, |m| m + 1)
        }
    };
    sqlx::query(
        "INSERT INTO floor_plans (id, name, image_sha256, image_width, image_height, position, created_at)
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&input.name)
    .bind(&input.image_sha256)
    .bind(input.image_width)
    .bind(input.image_height)
    .bind(position)
    .bind(now())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    broadcast_floor_plans_changed(&s);
    Ok((StatusCode::CREATED, Json(fetch(&s, &id).await?)))
}

pub async fn update(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(mut input): ApiJson<FloorPlanInput>,
) -> ApiResult<Json<FloorPlan>> {
    let existing = fetch(&s, &id).await?;
    p.require_admin()?;
    validate(&mut input)?;
    check_blob(&s, &input).await?;
    let mut tx = crate::auth::begin_org_admin(&s, &p).await?;
    sqlx::query("UPDATE floor_plans SET name = ?, image_sha256 = ?, image_width = ?, image_height = ?, position = ? WHERE id = ?")
        .bind(&input.name)
        .bind(&input.image_sha256)
        .bind(input.image_width)
        .bind(input.image_height)
        .bind(input.position.unwrap_or(existing.position))
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    if let Some(old) = existing
        .image_sha256
        .as_deref()
        .filter(|old| Some(*old) != input.image_sha256.as_deref())
    {
        library::remove_unreferenced_bucket_blob(&s, old).await?;
    }
    broadcast_floor_plans_changed(&s);
    Ok(Json(fetch(&s, &id).await?))
}

pub async fn delete(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    p.require_admin()?;
    let existing = fetch(&s, &id).await?;
    let mut tx = crate::auth::begin_org_admin(&s, &p).await?;
    sqlx::query("UPDATE screens SET placement_plan_id = NULL, placement_x = NULL, placement_y = NULL, placement_width = NULL, placement_style = NULL WHERE placement_plan_id = ?")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM floor_plans WHERE id = ?")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    if let Some(sha) = &existing.image_sha256 {
        library::remove_unreferenced_bucket_blob(&s, sha).await?;
    }
    broadcast_floor_plans_changed(&s);
    Ok(StatusCode::NO_CONTENT)
}
