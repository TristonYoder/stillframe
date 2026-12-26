//! The first-week checklist: each step is read from what the organization has now.

use axum::{extract::State, Json};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    auth::Principal,
    error::{ApiJson, ApiResult},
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

async fn checklist(s: &AppState) -> ApiResult<Value> {
    let dismissed: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key = ?")
        .bind(DISMISSED)
        .fetch_optional(&s.db)
        .await?;
    let screen: Option<String> =
        sqlx::query_scalar("SELECT name FROM screens ORDER BY created_at, rowid LIMIT 1")
            .fetch_optional(&s.db)
            .await?;
    let content = exists(
        s,
        "SELECT EXISTS(SELECT 1 FROM media WHERE missing_at IS NULL)",
    )
    .await?;
    // Anything that says what a screen plays: an entry, a background or a change by hand.
    let schedule = exists(
        s,
        "SELECT EXISTS(SELECT 1 FROM schedule_entries WHERE enabled = 1)
             OR EXISTS(SELECT 1 FROM screens
                       WHERE fallback_playlist_id IS NOT NULL OR override_playlist_id IS NOT NULL)
             OR EXISTS(SELECT 1 FROM screen_groups WHERE fallback_playlist_id IS NOT NULL)",
    )
    .await?;
    let mut paired = json!({ "id": "screen", "done": screen.is_some() });
    if let Some(name) = screen {
        paired["name"] = json!(name);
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
