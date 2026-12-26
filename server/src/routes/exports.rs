//! Downloading a copy of the organization. For organization admins, signed in as themselves.

use axum::{
    extract::{Path, State},
    http::{header, StatusCode},
    response::IntoResponse,
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    auth::Principal,
    error::{ApiError, ApiJson, ApiResult},
    export::{self, Export},
    state::AppState,
};

/// A copy holds everything, people's addresses included, so API keys don't get one.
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
    let (exports, media) = export::list(&s).await?;
    Ok(Json(json!({ "exports": exports, "media": media })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    include_media: Option<bool>,
    include_audit_log: Option<bool>,
}

pub async fn create(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<Input>,
) -> ApiResult<(StatusCode, Json<Export>)> {
    let p = admin(&s, &p).await?;
    let made = export::request(
        &s,
        &p,
        input.include_media.unwrap_or(true),
        input.include_audit_log.unwrap_or(true),
    )
    .await?;
    Ok((StatusCode::CREATED, Json(made)))
}

pub async fn download(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<impl IntoResponse> {
    let p = admin(&s, &p).await?;
    let link = export::download(&s, &p, &id).await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(link)))
}

pub async fn delete(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let p = admin(&s, &p).await?;
    export::delete(&s, &p, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}
