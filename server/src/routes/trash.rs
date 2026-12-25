use crate::error::ApiQuery;
use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};

use crate::{
    access,
    auth::{Principal, SpaceRole},
    error::ApiResult,
    library::{self, TrashItem},
    state::AppState,
};

pub async fn list(
    State(s): State<AppState>,
    p: Principal,
    ApiQuery(q): ApiQuery<super::ListQuery>,
) -> ApiResult<Json<Vec<TrashItem>>> {
    super::assignments::require_user(&p)?;
    let _heavy = crate::limits::heavy(&s, &p).await?;
    if let Some(space) = &q.space_id {
        access::require_space(&p, space, SpaceRole::Editor)?;
    }
    Ok(Json(
        library::list_trash(&s, &p, q.space_id.as_deref()).await?,
    ))
}

pub async fn restore(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    super::assignments::require_user(&p)?;
    let p = crate::auth::refreshed(&s, &p).await?;
    library::restore_trash(&s, &p, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn delete(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    super::assignments::require_user(&p)?;
    let p = crate::auth::refreshed(&s, &p).await?;
    library::purge_trash(&s, &p, &id).await?;
    Ok(StatusCode::NO_CONTENT)
}
