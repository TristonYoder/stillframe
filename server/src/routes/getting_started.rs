//! The first-week checklist: each step is read from what the organization has now.

use axum::{extract::State, Json};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    auth::Principal,
    error::{ApiJson, ApiResult},
    schedule::{has_future, EntryRow, ENTRY_COLUMNS},
    state::AppState,
};

const DISMISSED: &str = "getting_started_dismissed";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    dismissed: bool,
}

async fn exists(s: &AppState, query: &'static str) -> ApiResult<bool> {
    Ok(sqlx::query_scalar(query).fetch_one(&s.db).await?)
}

/// An entry with an occurrence still to come, a background, or a change by hand.
async fn scheduled(s: &AppState) -> ApiResult<bool> {
    let standing = exists(
        s,
        "SELECT EXISTS(SELECT 1 FROM screens
                       WHERE fallback_playlist_id IS NOT NULL OR override_playlist_id IS NOT NULL)
             OR EXISTS(SELECT 1 FROM screen_groups WHERE fallback_playlist_id IS NOT NULL)",
    )
    .await?;
    if standing {
        return Ok(true);
    }
    let rows: Vec<EntryRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {ENTRY_COLUMNS} FROM schedule_entries WHERE enabled = 1"
    )))
    .fetch_all(&s.db)
    .await?;
    let (tz, now) = (s.org_tz(), Utc::now());
    Ok(rows
        .into_iter()
        .any(|row| has_future(&row.into_entry(), &tz, now)))
}

async fn checklist(s: &AppState) -> ApiResult<Value> {
    let dismissed: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key = ?")
        .bind(DISMISSED)
        .fetch_optional(&s.db)
        .await?;
    // A screen whose device was removed can't play, so it doesn't count.
    let screen: Option<String> = sqlx::query_scalar(
        "SELECT name FROM screens WHERE node_id IS NOT NULL ORDER BY created_at, rowid LIMIT 1",
    )
    .fetch_optional(&s.db)
    .await?;
    let content = exists(
        s,
        "SELECT EXISTS(SELECT 1 FROM media WHERE missing_at IS NULL)",
    )
    .await?;
    let schedule = scheduled(s).await?;
    let mut paired = json!({ "id": "screen", "done": screen.is_some() });
    if let Some(name) = screen {
        paired["name"] = json!(name);
    } else {
        // A computer with several outputs has no screen until each output is given one.
        let waiting: Option<String> = sqlx::query_scalar(
            "SELECT name FROM nodes WHERE single = 0 ORDER BY created_at, rowid LIMIT 1",
        )
        .fetch_optional(&s.db)
        .await?;
        if let Some(name) = waiting {
            paired["needs_outputs"] = json!(name);
        }
    }
    // Only the apps ask a server with no gateway, so whoever reads this has Studio.
    let mut steps = vec![
        json!({ "id": "studio", "done": true }),
        paired,
        json!({ "id": "content", "done": content }),
        json!({ "id": "schedule", "done": schedule }),
    ];
    if s.cfg.oidc_issuer.is_some() {
        let team = exists(
            s,
            "SELECT (SELECT COUNT(*) FROM users) > 1 OR EXISTS(SELECT 1 FROM space_invites)",
        )
        .await?;
        steps.push(json!({ "id": "team", "done": team }));
    }
    Ok(json!({ "dismissed": dismissed.is_some(), "steps": steps }))
}

pub async fn get(State(s): State<AppState>, p: Principal) -> ApiResult<Json<Value>> {
    p.require_admin()?;
    Ok(Json(checklist(&s).await?))
}

pub async fn put(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<Input>,
) -> ApiResult<Json<Value>> {
    p.require_admin()?;
    let query = if input.dismissed {
        "INSERT INTO settings (key, value) VALUES (?1, 'true') ON CONFLICT(key) DO NOTHING"
    } else {
        "DELETE FROM settings WHERE key = ?1"
    };
    let mut tx = crate::auth::begin_org_admin(&s, &p).await?;
    sqlx::query(query).bind(DISMISSED).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(Json(checklist(&s).await?))
}
