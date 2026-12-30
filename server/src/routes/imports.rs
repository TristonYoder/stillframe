//! Loading a downloaded copy into this organization. For organization admins, signed in as
//! themselves.

use axum::{
    body::Body,
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    auth::Principal,
    error::{ApiError, ApiJson, ApiResult},
    import::{self, Import},
    state::AppState,
};

/// An import replaces the whole organization's content, so API keys don't run one.
async fn admin(s: &AppState, p: &Principal) -> ApiResult<Principal> {
    if p.is_key() {
        return Err(ApiError::forbidden().because("admin_required"));
    }
    let p = crate::auth::refreshed(s, p).await?;
    p.require_admin()?;
    Ok(p)
}

pub async fn list(State(s): State<AppState>, p: Principal) -> ApiResult<Json<Value>> {
    admin(&s, &p).await?;
    let (imports, empty) = import::list(&s).await?;
    Ok(Json(json!({ "imports": imports, "empty": empty })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    size_bytes: i64,
}

pub async fn create(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<Input>,
) -> ApiResult<(StatusCode, Json<Import>)> {
    let p = admin(&s, &p).await?;
    let (made, new) = import::create(&s, &p, input.size_bytes).await?;
    let status = if new {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((status, Json(made)))
}

pub async fn get(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<Json<Import>> {
    admin(&s, &p).await?;
    Ok(Json(import::get(&s, &id).await?))
}

pub async fn part(
    State(s): State<AppState>,
    p: Principal,
    Path((id, number)): Path<(String, i64)>,
    body: Body,
) -> ApiResult<StatusCode> {
    admin(&s, &p).await?;
    import::part(&s, &id, number, body).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn start(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<(StatusCode, Json<Import>)> {
    let p = admin(&s, &p).await?;
    let started = import::start(&s, &p, &id).await?;
    Ok((StatusCode::ACCEPTED, Json(started)))
}

pub async fn delete(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let p = admin(&s, &p).await?;
    import::delete(&s, &p, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}
