//! Audit log of security-relevant actions.

use serde_json::Value;

use crate::{
    auth::Principal,
    state::AppState,
    util::{new_id, now},
};

/// Records an audit event.
/// Write failures are logged and not returned to the caller.
pub async fn record(
    s: &AppState,
    actor: Option<&Principal>,
    action: &str,
    target: Option<&str>,
    detail: Value,
) {
    let (sub, name) = actor
        .map(|p| (Some(p.subject.as_str()), p.display_name.as_deref()))
        .unwrap_or((None, None));
    record_as(s, sub, name, action, target, detail).await
}

/// Like `record`, but the actor is known only by subject.
pub async fn record_as(
    s: &AppState,
    sub: Option<&str>,
    name: Option<&str>,
    action: &str,
    target: Option<&str>,
    detail: Value,
) {
    tracing::info!(target: "audit", action, actor = sub, target, %detail, "audit");
    // Prune periodically every 1000 writes to keep the log bounded.
    static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 1000 == 999 {
        let _ = prune(s).await;
    }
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

/// Retention window in days. Rows are also capped by `MAX_ROWS`.
pub const RETENTION_DAYS: i64 = 400;
pub const MAX_ROWS: i64 = 200_000;

pub async fn prune(s: &AppState) -> Result<(), sqlx::Error> {
    let cutoff = crate::limits::days_ago(RETENTION_DAYS);
    crate::limits::delete_batches(&s.db, |limit| {
        sqlx::query("DELETE FROM audit_log WHERE rowid IN (SELECT rowid FROM audit_log WHERE at < ? LIMIT ?)")
            .bind(cutoff.clone())
            .bind(limit)
    })
    .await?;
    // When over the cap, remove the oldest rows.
    // Keep admin and monitor key creation records so important history remains.
    crate::limits::delete_batches(&s.db, |limit| {
        sqlx::query(
            "DELETE FROM audit_log WHERE rowid IN (SELECT rowid FROM audit_log \
             WHERE rowid <= (SELECT MAX(rowid) FROM audit_log) - ? \
             AND NOT (action = 'api_key.created' AND json_extract(detail, '$.role') IN ('admin', 'monitor')) LIMIT ?)",
        )
        .bind(MAX_ROWS)
        .bind(limit)
    })
    .await?;
    Ok(())
}

/// Records an event only when no event with the same action and target exists.
/// The insert is atomic.
pub async fn record_once(
    s: &AppState,
    actor: &Principal,
    action: &str,
    target: &str,
    detail: Value,
) {
    let res = sqlx::query(
        "INSERT INTO audit_log (id, at, actor, actor_name, action, target, detail) \
         SELECT ?, ?, ?, ?, ?, ?, ? WHERE NOT EXISTS (SELECT 1 FROM audit_log WHERE action = ? AND target = ?)",
    )
    .bind(new_id())
    .bind(now())
    .bind(&actor.subject)
    .bind(&actor.display_name)
    .bind(action)
    .bind(target)
    .bind(detail.to_string())
    .bind(action)
    .bind(target)
    .execute(&s.db)
    .await;
    if let Err(e) = res {
        tracing::warn!("audit write failed: {e}");
    }
}
