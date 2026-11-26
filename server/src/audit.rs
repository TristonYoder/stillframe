//! The audit log: who did what to security-relevant things (API keys so far).

use serde_json::Value;

use crate::{
    auth::Principal,
    state::AppState,
    util::{new_id, now},
};

/// Records an event. A failure to write is logged, never propagated: auditing must not break the action.
pub async fn record(s: &AppState, actor: Option<&Principal>, action: &str, target: Option<&str>, detail: Value) {
    let (sub, name) = actor.map(|p| (Some(p.subject.as_str()), p.display_name.as_deref())).unwrap_or((None, None));
    record_as(s, sub, name, action, target, detail).await
}

/// Like `record`, for an actor known only by subject (a key minted later on someone's behalf).
pub async fn record_as(s: &AppState, sub: Option<&str>, name: Option<&str>, action: &str, target: Option<&str>, detail: Value) {
    tracing::info!(target: "audit", action, actor = sub, target, %detail, "audit");
    let res = sqlx::query("INSERT INTO audit_log (id, at, actor, actor_name, action, target, detail) VALUES (?, ?, ?, ?, ?, ?, ?)")
        .bind(new_id())
        .bind(now())
        .bind(sub)
        .bind(name)
        .bind(action)
        .bind(target)
        .bind(detail.to_string())
        .execute(&s.db)
        .await;
    if let Err(e) = res {
        tracing::warn!("audit write failed: {e}");
    }
}
