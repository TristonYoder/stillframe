use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::Serialize;
use serde_json::{json, Value};

use crate::{
    access,
    auth::{self, Principal},
    error::{ApiError, ApiResult},
    state::AppState,
    util::{new_id, now, sha256_hex, GUEST_REMOTE_MAX_MINUTES, GUEST_REMOTE_MIN_MINUTES},
};

#[derive(Serialize)]
pub struct GuestLink {
    pub id: String,
    pub screen_id: String,
    pub created_at: String,
    pub expires_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_by_name: Option<String>,
    pub status: &'static str,
}

fn status(expires_at: &str, revoked_at: &Option<String>) -> &'static str {
    if revoked_at.is_some() {
        "revoked"
    } else if expires_at <= now().as_str() {
        "expired"
    } else {
        "active"
    }
}

pub(super) async fn enabled_for_screen(s: &AppState, screen_id: &str) -> ApiResult<bool> {
    Ok(effective_enabled_duration(s, screen_id).await?.0)
}

/// The longest a guest link lives, however often it is extended.
pub const GUEST_LINK_MAX_LIFETIME: chrono::Duration = chrono::Duration::days(30);

/// When a link made at `created_at` stops working at the latest.
pub(crate) fn lifetime_end(created_at: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(created_at)
        .ok()
        .map(|t| t.with_timezone(&chrono::Utc) + GUEST_LINK_MAX_LIFETIME)
}

/// When the guest link behind `p` stops: its expiry or its lifetime's end, whichever is first.
pub(crate) async fn link_end(
    s: &AppState,
    p: &crate::auth::Principal,
) -> ApiResult<chrono::DateTime<chrono::Utc>> {
    let id = p.subject.strip_prefix("guest:").unwrap_or(&p.subject);
    let (expires_at, created_at): (String, String) =
        sqlx::query_as("SELECT expires_at, created_at FROM guest_links WHERE id = ?")
            .bind(id)
            .fetch_optional(&s.db)
            .await?
            .ok_or_else(ApiError::unauthorized)?;
    let expires = chrono::DateTime::parse_from_rfc3339(&expires_at)
        .map_err(ApiError::internal)?
        .with_timezone(&chrono::Utc);
    Ok(lifetime_end(&created_at).map_or(expires, |end| end.min(expires)))
}

pub(crate) async fn effective_enabled_duration(
    s: &AppState,
    screen_id: &str,
) -> ApiResult<(bool, i64)> {
    // Per-space overrides replace org defaults when explicitly set.
    let rows: Vec<(Option<i64>, Option<i64>)> = sqlx::query_as(
        "SELECT sp.guest_remote_enabled, sp.guest_remote_duration_minutes
         FROM screen_spaces ss JOIN spaces sp ON sp.id = ss.space_id
         WHERE ss.screen_id = ? ORDER BY sp.position, sp.name",
    )
    .bind(screen_id)
    .fetch_all(&s.db)
    .await?;
    let mut enabled = s.org_guest_remote_enabled();
    let mut duration = s.org_guest_remote_duration_minutes();
    for (en, dur) in rows {
        if let Some(e) = en {
            enabled = e != 0;
        }
        if let Some(d) = dur {
            duration = d.clamp(GUEST_REMOTE_MIN_MINUTES, GUEST_REMOTE_MAX_MINUTES);
        }
    }
    Ok((enabled, duration))
}

async fn require_screen_editor_for_screen(
    s: &AppState,
    p: &Principal,
    screen_id: &str,
) -> ApiResult<()> {
    let w = crate::reach::World::load(s).await?;
    access::require_screen(p, &w, screen_id, crate::auth::SpaceRole::Editor)
}

pub async fn list_for_screen(
    State(s): State<AppState>,
    p: Principal,
    Path(screen_id): Path<String>,
) -> ApiResult<Json<Vec<GuestLink>>> {
    super::screens::fetch_row(&s, &screen_id).await?;
    require_screen_editor_for_screen(&s, &p, &screen_id).await?;
    let rows: Vec<(
        String,
        String,
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    )> = sqlx::query_as(
        "SELECT id, screen_id, created_at, expires_at, revoked_at, last_used_at, created_by_name
         FROM guest_links WHERE screen_id = ? ORDER BY created_at DESC",
    )
    .bind(&screen_id)
    .fetch_all(&s.db)
    .await?;
    Ok(Json(
        rows.into_iter()
            .map(
                |(
                    id,
                    screen_id,
                    created_at,
                    expires_at,
                    revoked_at,
                    last_used_at,
                    created_by_name,
                )| GuestLink {
                    status: status(&expires_at, &revoked_at),
                    id,
                    screen_id,
                    created_at,
                    expires_at,
                    revoked_at,
                    last_used_at,
                    created_by_name,
                },
            )
            .collect(),
    ))
}

pub async fn create_for_device_screen(
    State(s): State<AppState>,
    p: Principal,
    Path(screen_id): Path<String>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    if let Some(gid) = &p.guest_screen_id {
        // Guests can't mint more guest links.
        let _ = gid;
        return Err(ApiError::forbidden());
    }
    let node_id = super::device::device_node(&p)?;
    let screen = super::screens::fetch_row(&s, &screen_id).await?;
    if screen.node_id.as_deref() != Some(node_id) {
        // A node controlling the screen may too. Confidence only watches, so its guests would
        // get more than it has.
        if !crate::assignments::targets(&s, node_id, &screen_id, false).await? {
            if crate::assignments::targets(&s, node_id, &screen_id, true).await? {
                return Err(ApiError::forbidden().because("screen_not_controlled"));
            }
            return Err(ApiError::not_found());
        }
    }
    let (enabled, duration_minutes) = effective_enabled_duration(&s, &screen_id).await?;
    if !enabled {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "guest_remote_disabled",
            "guest remote links are disabled for this screen",
        ));
    }
    let id = new_id();
    let token = auth::generate_guest_token();
    let token_hash = sha256_hex(token.as_bytes());
    let created_at = now();
    let expires_at = (chrono::Utc::now() + chrono::Duration::minutes(duration_minutes))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    let created_by = p.subject.clone();
    let created_by_name = screen.name.clone();
    sqlx::query(
        "INSERT INTO guest_links (id, screen_id, token_hash, created_by, created_by_name, created_at, expires_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&screen_id)
    .bind(&token_hash)
    .bind(&created_by)
    .bind(Some(format!("{} (device)", created_by_name)))
    .bind(&created_at)
    .bind(&expires_at)
    .execute(&s.db)
    .await?;

    let actor = crate::notices::Actor {
        sub: created_by.clone(),
        name: Some(screen.name.clone()),
        space_id: None,
    };
    crate::notices::log(
        &s,
        &screen_id,
        "guest_link_created",
        &actor,
        json!({ "guest_link_id": id, "expires_at": expires_at }),
    )
    .await;

    Ok((
        StatusCode::CREATED,
        Json(json!({
            "id": id,
            "screen_id": screen_id,
            "token": token,
            "expires_at": expires_at,
        })),
    ))
}

pub async fn revoke_for_screen(
    State(s): State<AppState>,
    p: Principal,
    Path((screen_id, link_id)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    super::screens::fetch_row(&s, &screen_id).await?;
    require_screen_editor_for_screen(&s, &p, &screen_id).await?;
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT id, revoked_at FROM guest_links WHERE id = ? AND screen_id = ?")
            .bind(&link_id)
            .bind(&screen_id)
            .fetch_optional(&s.db)
            .await?;
    let Some((_id, revoked_at)) = row else {
        return Err(ApiError::not_found());
    };
    if revoked_at.is_none() {
        sqlx::query("UPDATE guest_links SET revoked_at = ? WHERE id = ?")
            .bind(now())
            .bind(&link_id)
            .execute(&s.db)
            .await?;
        let actor =
            crate::notices::Actor::of(&p, &crate::reach::World::load(&s).await?, &screen_id);
        crate::notices::log(
            &s,
            &screen_id,
            "guest_link_revoked",
            &actor,
            json!({ "guest_link_id": link_id }),
        )
        .await;
    }
    Ok(StatusCode::NO_CONTENT)
}

pub async fn extend_self(State(s): State<AppState>, p: Principal) -> ApiResult<Json<Value>> {
    let Some(screen_id) = p.guest_screen_id.clone() else {
        return Err(ApiError::forbidden());
    };
    let link_id = p
        .subject
        .strip_prefix("guest:")
        .unwrap_or(&p.subject)
        .to_string();
    let row: Option<(String, Option<String>, String)> =
        sqlx::query_as("SELECT expires_at, revoked_at, created_at FROM guest_links WHERE id = ?")
            .bind(&link_id)
            .fetch_optional(&s.db)
            .await?;
    let Some((expires_at, revoked_at, created_at)) = row else {
        return Err(ApiError::unauthorized());
    };
    if revoked_at.is_some() || expires_at.as_str() <= now().as_str() {
        return Err(ApiError::unauthorized());
    }
    let (enabled, duration_minutes) = effective_enabled_duration(&s, &screen_id).await?;
    if !enabled {
        return Err(ApiError::unauthorized().because("guest_remote_disabled"));
    }
    // Extending never takes a link past its maximum lifetime.
    let Some(end) = lifetime_end(&created_at) else {
        return Err(ApiError::unauthorized());
    };
    let wanted = chrono::Utc::now() + chrono::Duration::minutes(duration_minutes);
    let new_expires = wanted.min(end);
    if new_expires <= chrono::Utc::now() {
        return Err(ApiError::unauthorized().because("guest_link_too_old"));
    }
    let new_expires = new_expires.to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    sqlx::query("UPDATE guest_links SET expires_at = ? WHERE id = ?")
        .bind(&new_expires)
        .bind(&link_id)
        .execute(&s.db)
        .await?;
    let actor = crate::notices::Actor {
        sub: p.subject.clone(),
        name: p.display_name.clone(),
        space_id: None,
    };
    crate::notices::log(
        &s,
        &screen_id,
        "guest_link_extended",
        &actor,
        json!({ "guest_link_id": link_id, "expires_at": new_expires }),
    )
    .await;
    Ok(Json(
        json!({ "id": link_id, "screen_id": screen_id, "expires_at": new_expires }),
    ))
}

pub async fn revoke_self(State(s): State<AppState>, p: Principal) -> ApiResult<StatusCode> {
    let Some(screen_id) = p.guest_screen_id.clone() else {
        return Err(ApiError::forbidden());
    };
    let link_id = p
        .subject
        .strip_prefix("guest:")
        .unwrap_or(&p.subject)
        .to_string();
    let row: Option<(Option<String>,)> =
        sqlx::query_as("SELECT revoked_at FROM guest_links WHERE id = ?")
            .bind(&link_id)
            .fetch_optional(&s.db)
            .await?;
    let Some((revoked_at,)) = row else {
        return Err(ApiError::unauthorized());
    };
    if revoked_at.is_none() {
        sqlx::query("UPDATE guest_links SET revoked_at = ? WHERE id = ?")
            .bind(now())
            .bind(&link_id)
            .execute(&s.db)
            .await?;
        let actor = crate::notices::Actor {
            sub: p.subject.clone(),
            name: p.display_name.clone(),
            space_id: None,
        };
        crate::notices::log(
            &s,
            &screen_id,
            "guest_link_revoked",
            &actor,
            json!({ "guest_link_id": link_id, "by": "host" }),
        )
        .await;
    }
    Ok(StatusCode::NO_CONTENT)
}
