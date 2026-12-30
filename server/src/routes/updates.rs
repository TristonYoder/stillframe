//! App updates: what each device runs, remote updates an org admin asks for, and the device's side.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    auth::Principal,
    error::{ApiError, ApiJson, ApiResult},
    models::NodeApp,
    state::AppState,
    updates::{compare, minimum},
    util::{now, stamp},
};

/// The furthest ahead an update can be scheduled.
const MAX_AHEAD_DAYS: i64 = 30;
const MAX_NODES: usize = 1000;
/// Why a device says it can't update itself; anything else is stored as `other`.
const BLOCKERS: &[&str] = &["not_writable", "not_signed", "no_key", "other"];
/// Why an update failed, as a device may say it.
const ERRORS: &[&str] = &[
    "download_failed",
    "check_failed",
    "install_failed",
    "no_update",
    "not_allowed",
    "did_not_start",
    "other",
];

fn known(value: &str, list: &[&str]) -> String {
    if list.contains(&value) {
        value
    } else {
        "other"
    }
    .to_string()
}

/// Org admins signed in as themselves; API keys don't update devices.
async fn admin(s: &AppState, p: &Principal) -> ApiResult<Principal> {
    if p.is_key() || p.is_device() {
        return Err(ApiError::forbidden().because("admin_required"));
    }
    let p = crate::auth::refreshed(s, p).await?;
    p.require_admin()?;
    Ok(p)
}

#[derive(Default, sqlx::FromRow)]
struct AppRow {
    platform: Option<String>,
    build: Option<i64>,
    can_update: bool,
    blocker: Option<String>,
}

async fn app_row(s: &AppState, node_id: &str) -> Result<AppRow, sqlx::Error> {
    Ok(sqlx::query_as(
        "SELECT platform, build, can_update, blocker FROM node_apps WHERE node_id = ?",
    )
    .bind(node_id)
    .fetch_optional(&s.db)
    .await?
    .unwrap_or_default())
}

/// The platform a device reported, else what its features or model say.
fn platform_of(row: &AppRow, capabilities: Option<&str>, model: Option<&str>) -> Option<String> {
    if let Some(p) = &row.platform {
        return Some(p.clone());
    }
    let reported = capabilities
        .and_then(|c| serde_json::from_str::<Value>(c).ok())
        .and_then(|c| c["platform"].as_str().map(String::from))
        .filter(|p| p != "other");
    reported.or_else(|| {
        let model = model?;
        [
            ("AppleTV", "tvos"),
            ("iPad", "ipados"),
            ("iPhone", "ios"),
            ("Mac", "macos"),
        ]
        .iter()
        .find(|(prefix, _)| model.starts_with(prefix))
        .map(|(_, p)| (*p).to_string())
    })
}

#[derive(sqlx::FromRow)]
struct UpdateRow {
    version: String,
    state: String,
    error: Option<String>,
    run_at: Option<String>,
    updated_at: String,
}

/// What a device's app is and where its update stands.
pub async fn node_app(
    s: &AppState,
    node_id: &str,
    version: Option<&str>,
    capabilities: Option<&str>,
    model: Option<&str>,
) -> ApiResult<NodeApp> {
    let row = app_row(s, node_id).await?;
    let platform = platform_of(&row, capabilities, model);
    let latest = platform
        .as_deref()
        .and_then(|p| s.latest.lock().of(p).cloned());
    let update_available = match (version, &latest) {
        (Some(v), Some(l)) => compare((v, row.build), (&l.version, l.build))
            .is_some_and(std::cmp::Ordering::is_lt)
            .then(|| l.version.clone()),
        _ => None,
    };
    let min = platform.as_deref().and_then(|p| minimum(s, p));
    let below_minimum = match (version, &min) {
        (Some(v), Some(m)) => compare((v, None), (m, None)).is_some_and(std::cmp::Ordering::is_lt),
        _ => false,
    };
    let update: Option<UpdateRow> = sqlx::query_as(
        "SELECT version, state, error, run_at, updated_at FROM node_updates WHERE node_id = ?",
    )
    .bind(node_id)
    .fetch_optional(&s.db)
    .await?;
    Ok(NodeApp {
        platform,
        build: row.build,
        update_available,
        below_minimum,
        minimum: min,
        can_update: row.can_update,
        blocker: row.blocker,
        update: update.map(|u| crate::models::NodeUpdate {
            version: u.version,
            state: u.state,
            error: u.error,
            run_at: u.run_at,
            updated_at: u.updated_at,
        }),
    })
}

pub async fn get(State(s): State<AppState>, p: Principal) -> ApiResult<Json<Value>> {
    super::assignments::require_user(&p)?;
    let latest = s.latest.lock().clone();
    let min = |platform| minimum(&s, platform);
    Ok(Json(json!({
        "enabled": s.cfg.update_check_url.is_some(),
        "checked_at": latest.checked_at,
        "latest": { "macos": latest.macos, "ios": latest.ios, "tvos": latest.tvos },
        "minimum": { "macos": min("macos"), "ios": min("ios"), "tvos": min("tvos") },
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    #[serde(default)]
    node_ids: Vec<String>,
    /// Every device with a newer version that can take it.
    #[serde(default)]
    all: bool,
    /// Wait until then; left out, they start now.
    run_at: Option<DateTime<Utc>>,
}

#[derive(sqlx::FromRow)]
struct Target {
    id: String,
    app_version: Option<String>,
    capabilities: Option<String>,
    model: Option<String>,
}

pub async fn request(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<Request>,
) -> ApiResult<Json<Value>> {
    let p = admin(&s, &p).await?;
    if input.all == !input.node_ids.is_empty() || input.node_ids.len() > MAX_NODES {
        return Err(ApiError::bad_request("Choose devices, or all of them.")
            .because("update_targets_invalid"));
    }
    let ahead = Utc::now() + chrono::Duration::days(MAX_AHEAD_DAYS);
    if input.run_at.is_some_and(|t| t > ahead) {
        return Err(
            ApiError::bad_request("Pick a time within the next 30 days.")
                .because("update_time_too_far"),
        );
    }
    let run_at = input.run_at.filter(|t| *t > Utc::now()).map(stamp);
    let targets: Vec<Target> =
        sqlx::query_as("SELECT id, app_version, capabilities, model FROM nodes ORDER BY name")
            .fetch_all(&s.db)
            .await?;
    for id in &input.node_ids {
        if !targets.iter().any(|t| t.id == *id) {
            return Err(ApiError::missing(crate::error::missing::DEVICE));
        }
    }
    let mut ready = vec![];
    let mut skipped = vec![];
    for t in targets
        .iter()
        .filter(|t| input.all || input.node_ids.contains(&t.id))
    {
        let app = node_app(
            &s,
            &t.id,
            t.app_version.as_deref(),
            t.capabilities.as_deref(),
            t.model.as_deref(),
        )
        .await?;
        let busy = app.update.as_ref().is_some_and(|u| {
            matches!(
                u.state.as_str(),
                "downloading" | "installing" | "restarting"
            )
        });
        let latest = s.latest.lock().macos.clone();
        let reason = if app.platform.as_deref() != Some("macos") {
            Some("not_macos")
        } else if latest.is_none() {
            Some("no_release")
        } else if app.update_available.is_none() {
            Some("up_to_date")
        } else if !app.can_update {
            Some("cannot_update")
        } else if busy {
            Some("already_updating")
        } else {
            None
        };
        match (reason, latest) {
            (None, Some(latest)) => ready.push((t.id.clone(), latest)),
            (reason, _) => skipped.push(json!({ "node_id": t.id, "reason": reason })),
        }
    }
    let state = if run_at.is_some() {
        "scheduled"
    } else {
        "requested"
    };
    let mut tx = crate::auth::begin_org_admin(&s, &p).await?;
    for (node, release) in &ready {
        sqlx::query(
            "INSERT OR REPLACE INTO node_updates
             (node_id, version, build, state, error, run_at, requested_by, updated_at)
             VALUES (?, ?, ?, ?, NULL, ?, ?, ?)",
        )
        .bind(node)
        .bind(&release.version)
        .bind(release.build)
        .bind(state)
        .bind(&run_at)
        .bind(&p.subject)
        .bind(now())
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    let ids: Vec<&str> = ready.iter().map(|(id, _)| id.as_str()).collect();
    if !ids.is_empty() {
        crate::audit::record(
            &s,
            Some(&p),
            "app_update.requested",
            None,
            json!({ "node_ids": ids, "version": ready[0].1.version, "run_at": run_at }),
        )
        .await;
    }
    for (node, _) in &ready {
        if run_at.is_none() {
            s.hub
                .send_node(node, &json!({ "type": "update_requested" }));
        }
        super::screens::node_updated(&s, node).await;
    }
    let updates: Vec<Value> = ids
        .iter()
        .map(|id| json!({ "node_id": id, "state": state }))
        .collect();
    Ok(Json(json!({ "updates": updates, "skipped": skipped })))
}

/// Cancels an update that hasn't started, or clears a finished one.
pub async fn cancel(
    State(s): State<AppState>,
    p: Principal,
    Path(node_id): Path<String>,
) -> ApiResult<StatusCode> {
    let p = admin(&s, &p).await?;
    let mut tx = crate::auth::begin_org_admin(&s, &p).await?;
    let state: Option<String> =
        sqlx::query_scalar("SELECT state FROM node_updates WHERE node_id = ?")
            .bind(&node_id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some(state) = state else {
        return Err(ApiError::missing(crate::error::missing::DEVICE));
    };
    if matches!(state.as_str(), "downloading" | "installing" | "restarting") {
        return Err(ApiError::conflict(
            "update_in_progress",
            "This device is already updating. Wait for it to finish.",
        ));
    }
    sqlx::query("DELETE FROM node_updates WHERE node_id = ?")
        .bind(&node_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    if matches!(state.as_str(), "scheduled" | "requested") {
        crate::audit::record(
            &s,
            Some(&p),
            "app_update.cancelled",
            Some(&node_id),
            json!({}),
        )
        .await;
    }
    super::screens::node_updated(&s, &node_id).await;
    Ok(StatusCode::NO_CONTENT)
}

fn device(p: &Principal) -> ApiResult<String> {
    p.node_id
        .clone()
        .filter(|_| p.is_device())
        .ok_or_else(ApiError::forbidden)
}

/// What a device is told: the update to run now, and whether it is too old.
async fn told(s: &AppState, node_id: &str) -> ApiResult<Json<Value>> {
    let node = super::nodes::fetch_row(s, node_id)
        .await
        .map_err(|_| ApiError::unauthorized())?;
    let app = node_app(
        s,
        node_id,
        node.app_version.as_deref(),
        node.capabilities.as_deref(),
        node.model.as_deref(),
    )
    .await?;
    let due: Option<(String, Option<i64>)> = sqlx::query_as(
        "SELECT version, build FROM node_updates
         WHERE node_id = ? AND state IN ('requested', 'scheduled', 'downloading', 'installing')
           AND (run_at IS NULL OR run_at <= ?)",
    )
    .bind(node_id)
    .bind(now())
    .fetch_optional(&s.db)
    .await?;
    Ok(Json(json!({
        "update": due.map(|(version, build)| json!({ "version": version, "build": build })),
        "update_available": app.update_available,
        "below_minimum": app.below_minimum,
        "minimum": app.minimum,
    })))
}

pub async fn device_get(State(s): State<AppState>, p: Principal) -> ApiResult<Json<Value>> {
    let node = device(&p)?;
    told(&s, &node).await
}

#[derive(Deserialize)]
pub struct App {
    version: String,
    build: Option<i64>,
    platform: crate::assignments::Platform,
    #[serde(default)]
    can_update: bool,
    blocker: Option<String>,
}

/// A device says what it runs. Reaching the version asked for ends its update well.
pub async fn device_put(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<App>,
) -> ApiResult<Json<Value>> {
    let node = device(&p)?;
    let version: String = input.version.chars().take(64).collect();
    if crate::updates::Version::parse(&version).is_none() {
        return Err(ApiError::unprocessable(
            "invalid_version",
            "The device reported its version wrongly. Update the app and reconnect it.",
        ));
    }
    let mac = input.platform == crate::assignments::Platform::Macos;
    let blocker = input.blocker.as_deref().map(|b| known(b, BLOCKERS));
    let before = super::nodes::fetch_row(&s, &node)
        .await
        .map_err(|_| ApiError::unauthorized())?;
    let old = app_row(&s, &node).await?;
    sqlx::query(
        "INSERT INTO node_apps (node_id, platform, build, can_update, blocker) VALUES (?, ?, ?, ?, ?)
         ON CONFLICT(node_id) DO UPDATE SET platform = excluded.platform, build = excluded.build,
         can_update = excluded.can_update, blocker = excluded.blocker",
    )
    .bind(&node)
    .bind(input.platform.as_str())
    .bind(input.build)
    .bind(mac && input.can_update)
    .bind(&blocker)
    .execute(&s.db)
    .await?;
    sqlx::query("UPDATE nodes SET app_version = ? WHERE id = ?")
        .bind(&version)
        .bind(&node)
        .execute(&s.db)
        .await?;
    let target: Option<(String, Option<i64>)> = sqlx::query_as(
        "SELECT version, build FROM node_updates WHERE node_id = ? AND state != 'succeeded'",
    )
    .bind(&node)
    .fetch_optional(&s.db)
    .await?;
    let reached = target.is_some_and(|(v, b)| {
        compare((&version, input.build), (&v, b)).is_some_and(std::cmp::Ordering::is_ge)
    });
    if reached {
        crate::updates::finish(&s, &node, "succeeded", None).await?;
    } else if before.app_version.as_deref() != Some(version.as_str())
        || old.build != input.build
        || old.can_update != (mac && input.can_update)
        || old.blocker != blocker
    {
        super::screens::node_updated(&s, &node).await;
    }
    told(&s, &node).await
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    Downloading,
    Installing,
    Restarting,
    Failed,
    RolledBack,
}

#[derive(Deserialize)]
pub struct Progress {
    state: Step,
    error: Option<String>,
}

pub async fn device_report(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<Progress>,
) -> ApiResult<StatusCode> {
    let node = device(&p)?;
    let (state, from): (&str, &str) = match input.state {
        Step::Downloading => ("downloading", "('requested', 'scheduled', 'downloading')"),
        Step::Installing => (
            "installing",
            "('requested', 'scheduled', 'downloading', 'installing')",
        ),
        Step::Restarting => (
            "restarting",
            "('requested', 'scheduled', 'downloading', 'installing', 'restarting')",
        ),
        Step::Failed => {
            let error = input.error.as_deref().map(|e| known(e, ERRORS));
            crate::updates::finish(&s, &node, "failed", error.as_deref()).await?;
            return Ok(StatusCode::NO_CONTENT);
        }
        Step::RolledBack => {
            crate::updates::finish(&s, &node, "rolled_back", None).await?;
            return Ok(StatusCode::NO_CONTENT);
        }
    };
    let changed = sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE node_updates SET state = ?, error = NULL, updated_at = ?
         WHERE node_id = ? AND state IN {from}"
    )))
    .bind(state)
    .bind(now())
    .bind(&node)
    .execute(&s.db)
    .await?
    .rows_affected()
        > 0;
    if changed {
        super::screens::node_updated(&s, &node).await;
    }
    Ok(StatusCode::NO_CONTENT)
}
