//! Notices (the inbox) and the screen activity log.

use serde::Serialize;
use serde_json::{json, Value};
use sqlx::FromRow;

use crate::{
    auth::Principal,
    error::ApiResult,
    reach::World,
    state::AppState,
    util::{new_id, now},
};

#[derive(Serialize, FromRow)]
pub struct Notice {
    pub id: String,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screen_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entry_id: Option<String>,
    #[serde(skip)]
    pub detail: String,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dismissed_at: Option<String>,
}

pub const NOTICE_COLUMNS: &str =
    "id, kind, screen_id, entry_id, detail, created_at, resolved_at, dismissed_at";

impl Notice {
    pub fn to_json(&self) -> Value {
        let mut v = serde_json::to_value(self).unwrap_or_default();
        v["detail"] = serde_json::from_str(&self.detail).unwrap_or_else(|_| json!({}));
        v
    }
}

/// Creates a notice. When `user_sub` is `None`, the notice is sent to every admin.
pub async fn create(
    s: &AppState,
    user_sub: Option<&str>,
    kind: &str,
    screen_id: Option<&str>,
    entry_id: Option<&str>,
    detail: Value,
) -> ApiResult<()> {
    let mut conn = s.db.acquire().await?;
    let id = insert(&mut conn, user_sub, kind, screen_id, entry_id, detail).await?;
    drop(conn);
    emit(s, user_sub, &id).await?;
    Ok(())
}

/// `create` inside a transaction; `emit` the ID once it has committed.
pub(crate) async fn insert(
    conn: &mut sqlx::SqliteConnection,
    user_sub: Option<&str>,
    kind: &str,
    screen_id: Option<&str>,
    entry_id: Option<&str>,
    detail: Value,
) -> Result<String, sqlx::Error> {
    let id = new_id();
    sqlx::query("INSERT INTO notices (id, user_sub, kind, screen_id, entry_id, detail, created_at) VALUES (?, ?, ?, ?, ?, ?, ?)")
        .bind(&id)
        .bind(user_sub)
        .bind(kind)
        .bind(screen_id)
        .bind(entry_id)
        .bind(detail.to_string())
        .bind(now())
        .execute(conn)
        .await?;
    Ok(id)
}

/// Fetch a new notice and send it to `user_sub`.
pub(crate) async fn emit(
    s: &AppState,
    user_sub: Option<&str>,
    id: &str,
) -> Result<(), sqlx::Error> {
    let n: Notice = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {NOTICE_COLUMNS} FROM notices WHERE id = ?"
    )))
    .bind(id)
    .fetch_one(&s.db)
    .await?;
    s.hub.send_user(
        user_sub,
        &json!({ "type": "notice", "notice": n.to_json() }),
    );
    Ok(())
}

/// A `media_missing` notice to one user, keyed by the media so it can resolve later.
pub async fn create_media(
    s: &AppState,
    user_sub: &str,
    media_id: &str,
    detail: Value,
) -> ApiResult<()> {
    let id = new_id();
    sqlx::query("INSERT INTO notices (id, user_sub, kind, media_id, detail, created_at) VALUES (?, ?, 'media_missing', ?, ?, ?)")
        .bind(&id)
        .bind(user_sub)
        .bind(media_id)
        .bind(detail.to_string())
        .bind(now())
        .execute(&s.db)
        .await?;
    emit(s, Some(user_sub), &id).await?;
    Ok(())
}

pub async fn resolve_entry(s: &AppState, entry_id: &str) -> ApiResult<()> {
    sqlx::query("UPDATE notices SET resolved_at = ? WHERE entry_id = ? AND kind = 'schedule_conflict' AND resolved_at IS NULL")
        .bind(now())
        .bind(entry_id)
        .execute(&s.db)
        .await?;
    Ok(())
}

/// Keeps the org admins' `spaceless_screen` notice in step with the screen's spaces.
pub async fn sync_spaceless(s: &AppState, screen_id: &str) -> ApiResult<()> {
    let spaces = crate::reach::screen_space_ids(s, screen_id).await?.len();
    let open: Option<String> = sqlx::query_scalar(
        "SELECT id FROM notices WHERE kind = 'spaceless_screen' AND screen_id = ? AND resolved_at IS NULL LIMIT 1",
    )
    .bind(screen_id)
    .fetch_optional(&s.db)
    .await?;
    let exists: Option<String> = sqlx::query_scalar("SELECT name FROM screens WHERE id = ?")
        .bind(screen_id)
        .fetch_optional(&s.db)
        .await?;
    match (exists, spaces, open) {
        (Some(name), 0, None) => {
            create(
                s,
                None,
                "spaceless_screen",
                Some(screen_id),
                None,
                json!({ "screen_name": name }),
            )
            .await?;
        }
        (None, _, Some(_)) | (Some(_), 1.., Some(_)) => {
            sqlx::query("UPDATE notices SET resolved_at = ? WHERE kind = 'spaceless_screen' AND screen_id = ? AND resolved_at IS NULL")
                .bind(now())
                .bind(screen_id)
                .execute(&s.db)
                .await?;
        }
        _ => {}
    }
    Ok(())
}

/// `sync_spaceless` for every screen, after a space changed under them.
pub async fn sync_all_spaceless(s: &AppState) -> ApiResult<()> {
    let screens: Vec<String> = sqlx::query_scalar("SELECT id FROM screens")
        .fetch_all(&s.db)
        .await?;
    for id in screens {
        sync_spaceless(s, &id).await?;
    }
    Ok(())
}

pub struct Actor {
    pub sub: String,
    pub name: Option<String>,
    pub space_id: Option<String>,
}

impl Actor {
    pub fn of(p: &Principal, w: &World, screen_id: &str) -> Self {
        Actor {
            sub: p.subject.clone(),
            name: p.display_name.clone(),
            space_id: p.acting_space(w, screen_id),
        }
    }
}

/// The file is back or nothing uses it, so its "missing" notices are done.
pub async fn resolve_media_missing(
    conn: &mut sqlx::SqliteConnection,
    media_id: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE notices SET resolved_at = ?
         WHERE kind = 'media_missing' AND media_id = ? AND resolved_at IS NULL",
    )
    .bind(now())
    .bind(media_id)
    .execute(conn)
    .await?;
    Ok(())
}

/// Writes one activity log entry and sends `screen_activity` to everyone who can see the screen.
pub async fn log(s: &AppState, screen_id: &str, kind: &str, actor: &Actor, detail: Value) {
    let id = new_id();
    let stamp = now();
    let res = sqlx::query(
        "INSERT INTO screen_events (id, screen_id, kind, user_sub, user_name, space_id, detail, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(screen_id)
    .bind(kind)
    .bind(&actor.sub)
    .bind(&actor.name)
    .bind(&actor.space_id)
    .bind(detail.to_string())
    .bind(&stamp)
    .execute(&s.db)
    .await;
    if let Err(e) = res {
        tracing::warn!("activity log write failed: {e}");
        return;
    }
    let mut event = json!({ "id": id, "screen_id": screen_id, "kind": kind, "user_sub": actor.sub, "detail": detail, "created_at": stamp });
    if let Some(n) = &actor.name {
        event["user_name"] = json!(n);
    }
    if let Some(t) = &actor.space_id {
        event["space_id"] = json!(t);
    }
    s.broadcast_screen(
        screen_id,
        &json!({ "type": "screen_activity", "screen_id": screen_id, "event": event }),
    )
    .await;
}
