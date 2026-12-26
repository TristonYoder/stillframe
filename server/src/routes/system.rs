use axum::{
    extract::MatchedPath,
    extract::{Path, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    auth::{Kind, Membership, Principal},
    error::{ApiError, ApiJson, ApiResult},
    state::AppState,
    BRAND_NAME, BRAND_SLUG,
};

pub async fn info(State(s): State<AppState>) -> Json<Value> {
    let mut v = json!({
        "name": BRAND_NAME,
        "slug": BRAND_SLUG,
        "version": env!("CARGO_PKG_VERSION"),
        "api_version": 1,
        "server_id": s.server_id,
        "oidc_enabled": s.oidc.is_some(),
    });
    if let Some(t) = &s.tls {
        v["tls_pin"] = json!(t.pin);
    }
    if let Some(u) = &s.cfg.public_url {
        v["public_url"] = json!(u);
        v["public_claim_url"] = json!(format!("{u}/claim"));
    }
    Json(v)
}

/// Public org logo for sign-in. `light` is for dark backgrounds, `dark` for light ones.
pub async fn logo(State(s): State<AppState>, Path(variant): Path<String>) -> ApiResult<Response> {
    let (light, dark) = s.org_logos();
    let sha = match variant.as_str() {
        "light" => light,
        "dark" => dark,
        _ => None,
    }
    .ok_or_else(|| ApiError::missing(crate::error::missing::LOGO))?;
    let bucket = s
        .storage()
        .map_err(|_| ApiError::missing(crate::error::missing::LOGO))?;
    Ok((
        StatusCode::FOUND,
        [
            (
                header::LOCATION,
                bucket.logo_url(&crate::library::bucket_blob_key(&sha)),
            ),
            (header::CACHE_CONTROL, "no-store".to_string()),
        ],
    )
        .into_response())
}

pub async fn auth_config(State(s): State<AppState>) -> Json<Value> {
    match &s.oidc {
        None => Json(json!({ "oidc_enabled": false })),
        Some(o) => {
            let mut scopes = vec!["openid".to_string(), "profile".into(), "email".into()];
            scopes.push(o.groups_claim.clone());
            Json(json!({
                "oidc_enabled": true,
                "issuer": o.issuer,
                "client_id": o.client_id,
                "scopes": scopes,
                "token_type": s.cfg.oidc_token_type,
            }))
        }
    }
}

pub async fn me(State(s): State<AppState>, p: Principal) -> ApiResult<Json<Value>> {
    // With an org role, every space is listed with the role it gives there.
    let memberships: Vec<Membership> = if p.org_role.is_some() {
        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT id, name FROM spaces ORDER BY position, name")
                .fetch_all(&s.db)
                .await?;
        rows.into_iter()
            .filter_map(|(space_id, space_name)| {
                p.role_in(&space_id).map(|role| Membership {
                    space_id,
                    space_name,
                    role,
                })
            })
            .collect()
    } else {
        p.memberships.clone()
    };
    let mut v = json!({
        "kind": p.kind,
        "subject": p.subject,
        "memberships": memberships,
    });
    if let Some(role) = p.org_role {
        v["org_role"] = json!(role);
    }
    if let Some(n) = &p.display_name {
        v["display_name"] = json!(n);
    }
    if let Some(e) = &p.email {
        v["email"] = json!(e);
    }
    let tz: Option<(Option<String>,)> =
        sqlx::query_as("SELECT timezone FROM users WHERE subject = ?")
            .bind(&p.subject)
            .fetch_optional(&s.db)
            .await?;
    if let Some((Some(z),)) = tz {
        v["timezone"] = json!(z);
    }
    if p.kind == Kind::Device {
        v["node_id"] = json!(p.node_id);
        if let Some(node_id) = &p.node_id {
            let ids = super::nodes::screen_ids(&s, node_id).await?;
            if let [only] = ids.as_slice() {
                v["screen_id"] = json!(only);
            }
        }
    }
    Ok(Json(v))
}

#[derive(Deserialize)]
pub struct MePatch {
    #[serde(default, deserialize_with = "crate::models::double_option")]
    timezone: Option<Option<String>>,
}

pub async fn patch_me(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<MePatch>,
) -> ApiResult<Json<Value>> {
    if p.is_device() || p.is_key() {
        return Err(ApiError::forbidden());
    }
    if let Some(tz) = &input.timezone {
        if tz
            .as_deref()
            .is_some_and(|z| crate::schedule::parse_tz(z).is_none())
        {
            return Err(ApiError::unprocessable(
                "invalid_timezone",
                "That time zone is not recognized. Pick one from the list.",
            ));
        }
        sqlx::query(
            "INSERT INTO users (subject, display_name, email, last_seen_at, timezone) VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT(subject) DO UPDATE SET timezone = ?5",
        )
        .bind(&p.subject)
        .bind(&p.display_name)
        .bind(&p.email)
        .bind(crate::util::now())
        .bind(tz)
        .execute(&s.db)
        .await?;
    }
    me(State(s), p).await
}

/// Liveness and database reachability, for container and gateway health checks. No auth, no detail.
pub async fn healthz(State(s): State<AppState>) -> (axum::http::StatusCode, Json<Value>) {
    match sqlx::query_scalar::<_, i64>("SELECT 1")
        .fetch_one(&s.db)
        .await
    {
        Ok(_) => (axum::http::StatusCode::OK, Json(json!({ "status": "ok" }))),
        Err(_) => (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "unavailable" })),
        ),
    }
}

/// Counts and times requests by route template. Sets `nosniff` and `no-referrer`.
pub async fn count_requests(
    State(s): State<AppState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let started = std::time::Instant::now();
    let method = req.method().clone();
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map_or_else(|| "unmatched".to_string(), |m| m.as_str().to_string());
    let mut resp = next.run(req).await;
    let status = resp.status().as_u16();
    s.stats
        .http
        .record(method.as_str(), &route, status, started);
    // An upload that didn't finish, whichever step said so.
    if status >= 400 && route == "/v1/media/uploads/{id}/complete" {
        s.stats
            .uploads_failed
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    let h = resp.headers_mut();
    h.insert("x-content-type-options", "nosniff".parse().unwrap());
    h.insert("referrer-policy", "no-referrer".parse().unwrap());
    resp
}

/// Prometheus exposition. Org admins and `monitor` keys only.
pub async fn metrics(
    State(s): State<AppState>,
    p: Principal,
) -> ApiResult<axum::response::Response> {
    p.require_monitor()?;
    Ok((
        [(
            axum::http::header::CONTENT_TYPE,
            crate::metrics::CONTENT_TYPE,
        )],
        crate::metrics::render(&s).await,
    )
        .into_response())
}
