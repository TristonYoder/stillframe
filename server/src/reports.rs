//! Screen reports: what a player or Node says about itself with its check-in.

use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::{state::AppState, util::now};

/// Hourly rows kept for each screen.
pub const HISTORY: i64 = 168;
/// Most text in one field.
const MAX_TEXT: usize = 64;
/// Error codes a device may name. Anything else is stored as `other`, so no free text gets in.
pub const ERROR_CODES: &[&str] = &[
    "download_failed",
    "hash_mismatch",
    "manifest_failed",
    "playback_failed",
    "storage_full",
    "output_lost",
    "other",
];

/// Counts (`playback_errors`, `dropped_frames`, `syncs`, `sync_failures`) run since the app started.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScreenReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_build: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uptime_seconds: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub playback_errors: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dropped_frames: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_bytes: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_filled_percent: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_width: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_height: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub syncs: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_failures: Option<i64>,
}

impl ScreenReport {
    /// Keeps only short plain text and numbers in range; this is untrusted input.
    pub fn clean(&mut self) {
        for f in [
            &mut self.app_version,
            &mut self.app_build,
            &mut self.os_version,
            &mut self.model,
        ] {
            *f = f.take().and_then(|t| {
                let t: String = t
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || " ._,()+-".contains(*c))
                    .take(MAX_TEXT)
                    .collect();
                (!t.trim().is_empty()).then(|| t.trim().to_string())
            });
        }
        for f in [
            &mut self.uptime_seconds,
            &mut self.playback_errors,
            &mut self.dropped_frames,
            &mut self.cache_bytes,
            &mut self.cache_filled_percent,
            &mut self.display_width,
            &mut self.display_height,
            &mut self.syncs,
            &mut self.sync_failures,
        ] {
            *f = f.map(|v| v.clamp(0, 1 << 50));
        }
        self.cache_filled_percent = self.cache_filled_percent.map(|v| v.min(100));
        self.last_error = self.last_error.take().map(|c| {
            if ERROR_CODES.contains(&c.as_str()) {
                c
            } else {
                "other".into()
            }
        });
    }
}

/// How much a since-start count grew; a restarted app counts from zero again.
fn grown(new: Option<i64>, old: Option<i64>, restarted: bool) -> u64 {
    let new = new.unwrap_or(0);
    let old = if restarted { 0 } else { old.unwrap_or(0) };
    u64::try_from(if new >= old { new - old } else { new }).unwrap_or(0)
}

pub async fn record(s: &AppState, screen_id: &str, mut report: ScreenReport) -> sqlx::Result<()> {
    report.clean();
    let previous = history(s, screen_id, 1).await?.pop().map(|(_, r)| r);
    let at = now();
    sqlx::query(
        "INSERT INTO screen_reports (screen_id, hour, reported_at, report) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (screen_id, hour) DO UPDATE SET reported_at = ?3, report = ?4",
    )
    .bind(screen_id)
    .bind(at.get(..13).unwrap_or(&at))
    .bind(&at)
    .bind(serde_json::to_string(&report).unwrap_or_default())
    .execute(&s.db)
    .await?;
    sqlx::query(
        "DELETE FROM screen_reports WHERE screen_id = ?1 AND hour NOT IN
             (SELECT hour FROM screen_reports WHERE screen_id = ?1 ORDER BY hour DESC LIMIT ?2)",
    )
    .bind(screen_id)
    .bind(HISTORY)
    .execute(&s.db)
    .await?;
    // The first report from a screen may carry days of counts; only growth after it is counted.
    if let Some(old) = previous {
        let restarted = report.uptime_seconds < old.uptime_seconds;
        let add = |a: &AtomicU64, new, old| {
            a.fetch_add(grown(new, old, restarted), Ordering::Relaxed);
        };
        let st = &s.stats;
        add(&st.syncs_ok, report.syncs, old.syncs);
        add(&st.syncs_failed, report.sync_failures, old.sync_failures);
        add(
            &st.playback_errors,
            report.playback_errors,
            old.playback_errors,
        );
        add(
            &st.dropped_frames,
            report.dropped_frames,
            old.dropped_frames,
        );
    }
    Ok(())
}

/// Newest first, as `(reported_at, report)`.
pub async fn history(
    s: &AppState,
    screen_id: &str,
    limit: i64,
) -> sqlx::Result<Vec<(String, ScreenReport)>> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT reported_at, report FROM screen_reports WHERE screen_id = ?
         ORDER BY hour DESC LIMIT ?",
    )
    .bind(screen_id)
    .bind(limit)
    .fetch_all(&s.db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(at, r)| (at, serde_json::from_str(&r).unwrap_or_default()))
        .collect())
}
