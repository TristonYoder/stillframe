use axum::{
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
    if let Some(u) = &s.cfg.public_url {
        v["public_url"] = json!(u);
        v["public_claim_url"] = json!(format!("{u}/claim"));
    }
    Json(v)
}

/// The org's logo, for the sign-in screen: readable without a token, like the server's name. `light` is the artwork
/// for dark backgrounds, `dark` for light ones.
pub async fn logo(State(s): State<AppState>, Path(variant): Path<String>) -> ApiResult<Response> {
    let (light, dark) = s.org_logos();
    let sha = match variant.as_str() {
        "light" => light,
        "dark" => dark,
        _ => None,
    }
    .ok_or_else(ApiError::not_found)?;
    let bucket = s.storage().map_err(|_| ApiError::not_found())?;
    Ok((
        StatusCode::FOUND,
        [
            (header::LOCATION, bucket.get_url(&crate::library::bucket_blob_key(&sha))),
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
                "timezone must be an IANA zone",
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

/// Counts every response by method and status for `/v1/metrics`, and sets headers that keep a browser from
/// treating API output as a page. A blob URL may carry a `?token=`, which must not travel on to storage as a referrer.
pub async fn count_requests(
    State(s): State<AppState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    // Only the standard methods get their own label: the method string is client input, and an unbounded label set
    // would let anyone grow this map without limit.
    let method = match req.method().as_str() {
        m @ ("GET" | "HEAD" | "POST" | "PUT" | "PATCH" | "DELETE" | "OPTIONS") => m.to_string(),
        _ => "OTHER".to_string(),
    };
    let mut resp = next.run(req).await;
    *s.requests
        .lock()
        .entry((method, resp.status().as_u16()))
        .or_insert(0) += 1;
    let h = resp.headers_mut();
    h.insert("x-content-type-options", "nosniff".parse().unwrap());
    h.insert("referrer-policy", "no-referrer".parse().unwrap());
    resp
}

/// Prometheus text exposition. Org admins and `monitor` keys only (give a scraper a monitor key). Gauges are read at scrape time.
pub async fn metrics(
    State(s): State<AppState>,
    p: Principal,
) -> ApiResult<axum::response::Response> {
    use std::fmt::Write;
    p.require_monitor()?;
    let slug = crate::BRAND_SLUG;
    let count = |sql: &'static str| {
        let db = s.db.clone();
        async move {
            sqlx::query_scalar::<_, i64>(sql)
                .fetch_one(&db)
                .await
                .unwrap_or(0)
        }
    };
    let screens = count("SELECT COUNT(*) FROM screens").await;
    let spaces = count("SELECT COUNT(*) FROM spaces").await;
    let nodes = count("SELECT COUNT(*) FROM nodes").await;
    let keys = count("SELECT COUNT(*) FROM api_keys").await;
    let pending = {
        let db = s.db.clone();
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM device_authorizations WHERE expires_at > ? AND api_key_id IS NULL").bind(crate::util::now()).fetch_one(&db).await.unwrap_or(0)
    };
    let schema: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(&s.db)
        .await
        .unwrap_or(0);
    let (node_sockets, user_sockets) = s.hub.counts();
    let online = s.hub.online_nodes().len();
    let mut out = String::new();
    let mut gauge = |name: &str, help: &str, v: i64| {
        let _ = writeln!(
            out,
            "# HELP {slug}_{name} {help}\n# TYPE {slug}_{name} gauge\n{slug}_{name} {v}"
        );
    };
    gauge("screens", "Screens known to the server", screens);
    gauge("spaces", "Spaces", spaces);
    gauge("nodes", "Paired devices", nodes);
    gauge("nodes_online", "Devices with a live socket", online as i64);
    gauge("node_sockets", "Open device sockets", node_sockets as i64);
    gauge(
        "user_sockets",
        "Open user and API key sockets",
        user_sockets as i64,
    );
    gauge("api_keys", "API keys, including expired ones", keys);
    gauge(
        "device_codes_pending",
        "Sign-in codes waiting to be claimed",
        pending,
    );
    gauge("db_schema_version", "SQLite schema version", schema);
    gauge(
        "uptime_seconds",
        "Seconds since start",
        s.started.elapsed().as_secs() as i64,
    );
    let _ = writeln!(out, "# HELP {slug}_build_info Version\n# TYPE {slug}_build_info gauge\n{slug}_build_info{{version=\"{}\"}} 1", env!("CARGO_PKG_VERSION"));
    let _ = writeln!(out, "# HELP {slug}_http_responses_total Responses by method and status\n# TYPE {slug}_http_responses_total counter");
    let mut rows: Vec<_> = s
        .requests
        .lock()
        .iter()
        .map(|((m, st), n)| (m.clone(), *st, *n))
        .collect();
    rows.sort();
    for (m, st, n) in rows {
        let _ = writeln!(
            out,
            "{slug}_http_responses_total{{method=\"{m}\",status=\"{st}\"}} {n}"
        );
    }
    Ok((
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        out,
    )
        .into_response())
}
