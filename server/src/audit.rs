//! The audit log: who did what to security-relevant things (API keys so far).

use serde_json::Value;

use crate::{
    auth::Principal,
    state::AppState,
    util::{new_id, now},
};

/// Records an event. A failure to write is logged, never propagated: auditing must not break the action.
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

/// Like `record`, for an actor known only by subject (a key minted later on someone's behalf).
pub async fn record_as(
    s: &AppState,
    sub: Option<&str>,
    name: Option<&str>,
    action: &str,
    target: Option<&str>,
    detail: Value,
) {
    tracing::info!(target: "audit", action, actor = sub, target, %detail, "audit");
    // Keep the log bounded without a timer: every thousand writes, drop rows older than the retention.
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

/// Days the audit log is kept, and the most rows it may hold (whichever bites first).
pub const RETENTION_DAYS: i64 = 400;
pub const MAX_ROWS: i64 = 200_000;

pub async fn prune(s: &AppState) -> Result<(), sqlx::Error> {
    let cutoff = (chrono::Utc::now() - chrono::Duration::days(RETENTION_DAYS))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    crate::limits::delete_batches(&s.db, |limit| {
        sqlx::query("DELETE FROM audit_log WHERE rowid IN (SELECT rowid FROM audit_log WHERE at < ? LIMIT ?)")
            .bind(cutoff.clone())
            .bind(limit)
    })
    .await?;
    // Over the cap the oldest rows go, except the creation of keys that can administer or monitor the server: churn
    // by an ordinary account must not be able to push those out of the record.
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

/// Records an event unless one with the same action and target exists (one atomic statement, so concurrent callers
/// cannot each add one).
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
