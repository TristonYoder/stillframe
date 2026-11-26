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

/// Days the audit log is kept.
pub const RETENTION_DAYS: i64 = 400;

pub async fn prune(s: &AppState) -> Result<(), sqlx::Error> {
    let cutoff = (chrono::Utc::now() - chrono::Duration::days(RETENTION_DAYS)).to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    sqlx::query("DELETE FROM audit_log WHERE at < ?").bind(cutoff).execute(&s.db).await?;
    Ok(())
}
