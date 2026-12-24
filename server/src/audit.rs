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
    let org_level = match actor {
        None => true,
        // An admin key for every space writes org-level rows only while its maker is known to be
        // an org admin: one a space admin made, or one whose maker's groups are unknown, doesn't.
        Some(p) if p.is_key() => {
            p.is_org_admin()
                && match p.owner.as_deref() {
                    Some(owner) => crate::auth::last_known_roles(s, owner)
                        .await
                        .ok()
                        .flatten()
                        .is_some_and(|c| c.is_org_admin()),
                    None => false,
                }
        }
        // The hosting gateway acts for the organization.
        Some(p) => p.is_org_admin() || p.service,
    };
    write(s, sub, name, action, target, detail, org_level).await;
}

/// Like `record`, but the actor is known only by subject (never an org-level row).
pub async fn record_as(
    s: &AppState,
    sub: Option<&str>,
    name: Option<&str>,
    action: &str,
    target: Option<&str>,
    detail: Value,
) {
    write(s, sub, name, action, target, detail, sub.is_none()).await;
}

async fn write(
    s: &AppState,
    sub: Option<&str>,
    name: Option<&str>,
    action: &str,
    target: Option<&str>,
    detail: Value,
    org_level: bool,
) {
    tracing::info!(target: "audit", action, actor = sub, target, %detail, "audit");
    // Prune periodically every 1000 writes to keep the log bounded.
    static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 1000 == 999 {
        let _ = prune(s).await;
    }
    let res = sqlx::query("INSERT INTO audit_log (id, at, actor, actor_name, action, target, detail, org_level) VALUES (?, ?, ?, ?, ?, ?, ?, ?)")
        .bind(new_id())
        .bind(now())
        .bind(sub)
        .bind(name)
        .bind(action)
        .bind(target)
        .bind(detail.to_string())
        .bind(org_level)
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
    // When over the cap, remove the oldest rows: first those not written by an org admin, so a
    // space admin's busy work can't push out the org's history, and org-level rows only when
    // they alone fill the cap. An org admin's records of making admin and monitor keys are always
    // kept; anyone else's go with the rest of their rows.
    for org_level in [false, true] {
        loop {
            let (total,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM audit_log")
                .fetch_one(&s.db)
                .await?;
            let excess = total - MAX_ROWS;
            if excess <= 0 {
                return Ok(());
            }
            let gone = sqlx::query(
                "DELETE FROM audit_log WHERE rowid IN (SELECT rowid FROM audit_log \
                 WHERE org_level = ?1 \
                 AND NOT (?1 AND action = 'api_key.created' AND json_extract(detail, '$.role') IN ('admin', 'monitor')) \
                 ORDER BY rowid LIMIT ?2)",
            )
            .bind(org_level)
            .bind(excess.min(PRUNE_BATCH))
            .execute(&s.db)
            .await?
            .rows_affected();
            if gone == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
    }
    Ok(())
}

/// Rows one prune statement deletes, to keep database locks short.
const PRUNE_BATCH: i64 = 2000;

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
        "INSERT INTO audit_log (id, at, actor, actor_name, action, target, detail, org_level) \
         SELECT ?, ?, ?, ?, ?, ?, ?, ? WHERE NOT EXISTS (SELECT 1 FROM audit_log WHERE action = ? AND target = ?)",
    )
    .bind(new_id())
    .bind(now())
    .bind(&actor.subject)
    .bind(&actor.display_name)
    .bind(action)
    .bind(target)
    .bind(detail.to_string())
    .bind(actor.is_org_admin())
    .bind(action)
    .bind(target)
    .execute(&s.db)
    .await;
    if let Err(e) = res {
        tracing::warn!("audit write failed: {e}");
    }
}
