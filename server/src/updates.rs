//! App versions: comparing them, what the newest release is, and remote updates waiting to run.

use std::{cmp::Ordering, time::Duration};

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{
    state::AppState,
    util::{now, stamp},
};

/// The oldest app each platform can run with. Raise one only when a new feature can't work with
/// older apps; versions are never expired on a timeline.
const MINIMUM: &[(&str, &str)] = &[];

/// Where the newest Mac release is announced.
pub const DEFAULT_CHECK_URL: &str = "https://downloads.stillfra.me/mac/latest.json";

const CHECK_EVERY: Duration = Duration::from_secs(6 * 3600);
const RETRY_AFTER: Duration = Duration::from_secs(15 * 60);
const TICK: Duration = Duration::from_secs(20);
/// An update a device never picked up is given up after this.
const PICKUP_DAYS: i64 = 7;
/// An update a device started and didn't finish is given up after this.
const FINISH_MINUTES: i64 = 45;
const MAX_BODY: usize = 4096;

/// `x.y.z[-pre]`. Missing parts are zero, so `1.0` equals `1.0.0`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    parts: [u64; 3],
    pre: Vec<String>,
}

impl Version {
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim().trim_start_matches('v');
        let text = text.split('+').next()?;
        let (core, pre) = match text.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (text, None),
        };
        let mut parts = [0u64; 3];
        let fields: Vec<&str> = core.split('.').collect();
        if fields.len() > 3 {
            return None;
        }
        for (i, f) in fields.iter().enumerate() {
            if f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            parts[i] = f.parse().ok()?;
        }
        let pre = match pre {
            None => vec![],
            Some(p) if p.split('.').all(|s| !s.is_empty()) => {
                p.split('.').map(String::from).collect()
            }
            Some(_) => return None,
        };
        Some(Self { parts, pre })
    }
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        self.parts.cmp(&other.parts).then_with(|| {
            match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                // A release is newer than its prereleases.
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => {
                    for (a, b) in self.pre.iter().zip(&other.pre) {
                        let order = match (a.parse::<u64>(), b.parse::<u64>()) {
                            (Ok(a), Ok(b)) => a.cmp(&b),
                            (Ok(_), Err(_)) => Ordering::Less,
                            (Err(_), Ok(_)) => Ordering::Greater,
                            _ => a.cmp(b),
                        };
                        if order != Ordering::Equal {
                            return order;
                        }
                    }
                    self.pre.len().cmp(&other.pre.len())
                }
            }
        })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Version first, then the build number when both are known. `None` if a version can't be read.
pub fn compare(a: (&str, Option<i64>), b: (&str, Option<i64>)) -> Option<Ordering> {
    let order = Version::parse(a.0)?.cmp(&Version::parse(b.0)?);
    Some(order.then_with(|| match (a.1, b.1) {
        (Some(a), Some(b)) => a.cmp(&b),
        _ => Ordering::Equal,
    }))
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Release {
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build: Option<i64>,
}

/// The newest release of each platform that the check has heard of.
#[derive(Clone, Debug, Default)]
pub struct Latest {
    pub macos: Option<Release>,
    pub ios: Option<Release>,
    pub tvos: Option<Release>,
    pub checked_at: Option<String>,
}

impl Latest {
    pub fn of(&self, platform: &str) -> Option<&Release> {
        match platform {
            "macos" => self.macos.as_ref(),
            "ios" | "ipados" => self.ios.as_ref(),
            "tvos" => self.tvos.as_ref(),
            _ => None,
        }
    }

    /// `{"version":"1.2.3","build":45,"ios":"1.2.0","tvos":"1.2.0"}`; only `version` is required.
    pub fn parse(text: &[u8]) -> Option<Self> {
        #[derive(Deserialize)]
        struct File {
            version: String,
            build: Option<i64>,
            ios: Option<String>,
            tvos: Option<String>,
        }
        let file: File = serde_json::from_slice(text).ok()?;
        let release = |v: String, build| Version::parse(&v).map(|_| Release { version: v, build });
        Some(Self {
            macos: Some(release(file.version, file.build)?),
            ios: file.ios.and_then(|v| release(v, None)),
            tvos: file.tvos.and_then(|v| release(v, None)),
            checked_at: Some(now()),
        })
    }
}

/// The oldest app version `platform` may run: the built-in one, or a higher configured one.
pub fn minimum(s: &AppState, platform: &str) -> Option<String> {
    let family = if platform == "ipados" {
        "ios"
    } else {
        platform
    };
    let built_in = MINIMUM.iter().find(|(p, _)| *p == family).map(|(_, v)| *v);
    let set = s.cfg.min_app_versions.get(family).map(String::as_str);
    match (built_in, set) {
        (Some(a), Some(b)) => {
            let higher = compare((a, None), (b, None)) != Some(Ordering::Less);
            Some(if higher { a } else { b }.to_string())
        }
        (a, b) => a.or(b).map(String::from),
    }
}

async fn fetch(url: &str) -> anyhow::Result<Latest> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::limited(3))
        .build()?;
    let mut res = client.get(url).send().await?.error_for_status()?;
    let mut body = Vec::new();
    while let Some(chunk) = res.chunk().await? {
        anyhow::ensure!(
            body.len() + chunk.len() <= MAX_BODY,
            "the answer is too big"
        );
        body.extend_from_slice(&chunk);
    }
    Latest::parse(&body).ok_or_else(|| anyhow::anyhow!("not a release file"))
}

/// Asks once for the newest release. A failure keeps what was known.
pub async fn check(s: &AppState) -> anyhow::Result<()> {
    let Some(url) = s.cfg.update_check_url.clone() else {
        return Ok(());
    };
    let found = fetch(&url).await?;
    *s.latest.lock() = found;
    Ok(())
}

/// Keeps the newest release current and sends waiting updates to their devices.
pub async fn run(s: AppState) {
    let mut shutdown = s.shutdown.subscribe();
    let mut tick = tokio::time::interval(TICK);
    let mut next_check = tokio::time::Instant::now();
    loop {
        tokio::select! {
            _ = tick.tick() => {}
            _ = shutdown.changed() => return,
        }
        if s.cfg.update_check_url.is_some() && tokio::time::Instant::now() >= next_check {
            next_check = tokio::time::Instant::now()
                + match check(&s).await {
                    Ok(()) => CHECK_EVERY,
                    Err(e) => {
                        // Offline and unreleased servers are normal.
                        tracing::debug!("checking for app updates: {e}");
                        RETRY_AFTER
                    }
                };
        }
        if let Err(e) = dispatch(&s).await {
            tracing::warn!("app updates: {e}");
        }
    }
}

/// Offers each due update to its device, and gives up on the ones that took too long.
pub async fn dispatch(s: &AppState) -> Result<(), sqlx::Error> {
    let at = now();
    let ago = |d: chrono::Duration| stamp(chrono::Utc::now() - d);
    let stale: Vec<(String, String)> = sqlx::query_as(
        "SELECT node_id, state FROM node_updates
         WHERE (state IN ('requested', 'scheduled') AND COALESCE(run_at, updated_at) < ?1)
            OR (state IN ('downloading', 'installing', 'restarting') AND updated_at < ?2)",
    )
    .bind(ago(chrono::Duration::days(PICKUP_DAYS)))
    .bind(ago(chrono::Duration::minutes(FINISH_MINUTES)))
    .fetch_all(&s.db)
    .await?;
    for (node, state) in stale {
        let error = if matches!(state.as_str(), "requested" | "scheduled") {
            "not_picked_up"
        } else {
            "timed_out"
        };
        finish(s, &node, "failed", Some(error)).await?;
    }
    let due: Vec<String> = sqlx::query_scalar(
        "SELECT node_id FROM node_updates
         WHERE state IN ('requested', 'scheduled') AND (run_at IS NULL OR run_at <= ?)",
    )
    .bind(&at)
    .fetch_all(&s.db)
    .await?;
    for node in due {
        let started = sqlx::query(
            "UPDATE node_updates SET state = 'requested' WHERE node_id = ? AND state = 'scheduled'",
        )
        .bind(&node)
        .execute(&s.db)
        .await?
        .rows_affected()
            > 0;
        s.hub
            .send_node(&node, &json!({ "type": "update_requested" }));
        if started {
            crate::routes::screens::node_updated(s, &node).await;
        }
    }
    Ok(())
}

/// Ends an update that is still under way, and records how it ended.
pub async fn finish(
    s: &AppState,
    node: &str,
    state: &str,
    error: Option<&str>,
) -> Result<(), sqlx::Error> {
    let changed = sqlx::query(
        "UPDATE node_updates SET state = ?1, error = ?2, updated_at = ?3
         WHERE node_id = ?4 AND state != ?1 AND state != 'succeeded'",
    )
    .bind(state)
    .bind(error)
    .bind(now())
    .bind(node)
    .execute(&s.db)
    .await?
    .rows_affected()
        > 0;
    if changed {
        crate::audit::record(
            s,
            None,
            &format!("app_update.{state}"),
            Some(node),
            json!({ "error": error }),
        )
        .await;
        crate::routes::screens::node_updated(s, node).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn order(a: &str, b: &str) -> Ordering {
        compare((a, None), (b, None)).unwrap()
    }

    #[test]
    fn versions_compare_as_semver() {
        assert_eq!(order("0.1.0", "1.0"), Ordering::Less);
        assert_eq!(order("1.0", "0.1.0"), Ordering::Greater);
        assert_eq!(order("1.0", "1.0.0"), Ordering::Equal);
        assert_eq!(order("1.9.0", "1.10.0"), Ordering::Less);
        assert_eq!(order("v1.2.3", "1.2.3"), Ordering::Equal);
        assert_eq!(order("1.2.3+9", "1.2.3"), Ordering::Equal);
        assert_eq!(order("1.2.3-beta.1", "1.2.3"), Ordering::Less);
        assert_eq!(order("1.2.3-beta.2", "1.2.3-beta.10"), Ordering::Less);
        assert_eq!(order("1.2.3-alpha", "1.2.3-beta"), Ordering::Less);
        for bad in ["", "1.0 (beta)", "1..0", "1.2.3.4", "one", "1.2-"] {
            assert_eq!(Version::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn the_build_number_breaks_a_tie_only() {
        let cmp = |a, b| compare(a, b).unwrap();
        assert_eq!(cmp(("1.2", Some(9)), ("1.2.0", Some(10))), Ordering::Less);
        assert_eq!(cmp(("1.3", Some(1)), ("1.2", Some(10))), Ordering::Greater);
        assert_eq!(cmp(("1.2", None), ("1.2", Some(10))), Ordering::Equal);
    }

    #[test]
    fn the_release_file_needs_only_a_version() {
        let latest = Latest::parse(br#"{"version":"1.2.3"}"#).unwrap();
        assert_eq!(latest.of("macos").unwrap().version, "1.2.3");
        assert_eq!(latest.of("tvos"), None);
        let latest = Latest::parse(br#"{"version":"1.3.0","build":7,"ios":"1.2.0"}"#).unwrap();
        assert_eq!(latest.of("ipados").unwrap().version, "1.2.0");
        assert_eq!(latest.of("macos").unwrap().build, Some(7));
        assert!(Latest::parse(br#"{"version":"<html>"}"#).is_none());
        assert!(Latest::parse(b"<html>").is_none());
    }
}
