//! The opt-in daily report of a self-hosted server: an install id, versions, bucketed counts,
//! features in use and where errors happened. No message text, names or addresses.

use std::{collections::BTreeMap, path::Path, sync::Arc, time::Duration};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tracing_subscriber::layer::{Context, Layer};

use crate::state::AppState;

pub const ENDPOINT: &str = "https://telemetry.stillfra.me/v1/report";
pub const SCHEMA: u32 = 1;
pub const BUCKETS: &[&str] = &["0", "1", "2-5", "6-10", "11-25", "26-100", "101+"];
/// Error places kept between two reports, and sent in one.
pub const MAX_ERRORS: usize = 50;
pub const KINDS: &[&str] = &["error", "panic"];
pub const OSES: &[&str] = &["linux", "macos", "other"];
/// Features a report may name, each with the query that says whether it is in use.
pub const FEATURES: &[(&str, &str)] = &[
    ("schedule", "SELECT EXISTS (SELECT 1 FROM schedule_entries)"),
    ("soundtracks", "SELECT EXISTS (SELECT 1 FROM soundtracks)"),
    (
        "screen_groups",
        "SELECT EXISTS (SELECT 1 FROM screen_groups)",
    ),
    ("floor_plans", "SELECT EXISTS (SELECT 1 FROM floor_plans)"),
    ("guest_remote", "SELECT EXISTS (SELECT 1 FROM guest_links)"),
    ("api_keys", "SELECT EXISTS (SELECT 1 FROM api_keys)"),
    ("nodes", "SELECT EXISTS (SELECT 1 FROM nodes)"),
];
/// Features read from the configuration.
pub const CONFIG_FEATURES: &[&str] = &["sign_in", "storage"];
const EVERY: Duration = Duration::from_secs(24 * 60 * 60);
const STATE_FILE: &str = "telemetry.json";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Counts {
    pub organizations: String,
    pub screens: String,
    pub spaces: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorCount {
    pub kind: String,
    /// `src/file.rs:12`, or `crate-1.0/src/file.rs:12`.
    pub location: String,
    pub version: String,
    pub count: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    pub schema: u32,
    /// Random; made when reporting is first turned on.
    pub install_id: String,
    pub version: String,
    pub os: String,
    pub arch: String,
    pub counts: Counts,
    pub features: Vec<String>,
    pub errors: Vec<ErrorCount>,
}

pub fn bucket(n: i64) -> &'static str {
    BUCKETS[match n {
        ..=0 => 0,
        1 => 1,
        2..=5 => 2,
        6..=10 => 3,
        11..=25 => 4,
        26..=100 => 5,
        _ => 6,
    }]
}

fn plain(v: &str, max: usize, extra: &str) -> bool {
    !v.is_empty()
        && v.len() <= max
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || extra.as_bytes().contains(&b))
}

/// Whether a location is a relative source file and line, and nothing else.
pub fn location_ok(v: &str) -> bool {
    let Some((path, line)) = v.rsplit_once(':') else {
        return false;
    };
    plain(path, 120, "_./-+")
        && plain(line, 7, "")
        && line.bytes().all(|b| b.is_ascii_digit())
        && path.ends_with(".rs")
        && !path.starts_with('/')
        && !path.split('/').any(|p| p == ".." || p.is_empty())
        && (path.starts_with("src/") || path.contains("/src/"))
}

/// A source path with nothing of the build machine in it: no home folder, no user name.
pub fn scrub_location(file: &str, line: u32) -> String {
    let file = file.replace('\\', "/");
    let kept = if let Some((_, rest)) = file.split_once("/registry/src/") {
        // Drop the registry's own folder; what is left starts at the crate and its version.
        rest.split_once('/').map(|(_, c)| c.to_string())
    } else if let Some((_, rest)) = file.split_once("cargo-vendor-dir/") {
        Some(rest.to_string())
    } else if file.starts_with("src/") {
        Some(file.clone())
    } else {
        file.rfind("/src/").map(|i| file[i + 1..].to_string())
    };
    let out = format!("{}:{line}", kept.unwrap_or_default());
    if location_ok(&out) {
        out
    } else {
        "src/unknown.rs:0".into()
    }
}

impl Report {
    /// Every field from a fixed set or a strict pattern; the receiver refuses anything else.
    pub fn validate(&self) -> Result<(), &'static str> {
        let check = |ok: bool, what| if ok { Ok(()) } else { Err(what) };
        check(self.schema == SCHEMA, "schema")?;
        check(
            self.install_id.len() == 36 && uuid::Uuid::parse_str(&self.install_id).is_ok(),
            "install_id",
        )?;
        check(plain(&self.version, 32, ".-+"), "version")?;
        check(OSES.contains(&self.os.as_str()), "os")?;
        check(plain(&self.arch, 16, "_"), "arch")?;
        for c in [
            &self.counts.organizations,
            &self.counts.screens,
            &self.counts.spaces,
        ] {
            check(BUCKETS.contains(&c.as_str()), "counts")?;
        }
        check(
            self.features.len() <= 32
                && self.features.iter().all(|f| {
                    CONFIG_FEATURES.contains(&f.as_str())
                        || FEATURES.iter().any(|(name, _)| name == f)
                }),
            "features",
        )?;
        check(self.errors.len() <= MAX_ERRORS, "errors")?;
        for e in &self.errors {
            check(KINDS.contains(&e.kind.as_str()), "errors.kind")?;
            check(location_ok(&e.location), "errors.location")?;
            check(plain(&e.version, 32, ".-+"), "errors.version")?;
        }
        Ok(())
    }
}

/// Error places seen since the last report. Messages and fields are never read.
#[derive(Clone, Default)]
pub struct Errors(Arc<Mutex<BTreeMap<(&'static str, String), u32>>>);

impl Errors {
    pub fn add(&self, kind: &'static str, file: &str, line: u32) {
        let key = (kind, scrub_location(file, line));
        let mut map = self.0.lock();
        if map.len() < MAX_ERRORS || map.contains_key(&key) {
            let n = map.entry(key).or_insert(0);
            *n = n.saturating_add(1);
        }
    }

    pub fn take(&self) -> Vec<ErrorCount> {
        std::mem::take(&mut *self.0.lock())
            .into_iter()
            .map(|((kind, location), count)| ErrorCount {
                kind: kind.into(),
                location,
                version: env!("CARGO_PKG_VERSION").into(),
                count,
            })
            .collect()
    }

    pub fn catch_panics(&self) {
        let errors = self.clone();
        let next = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if let Some(at) = info.location() {
                errors.add("panic", at.file(), at.line());
            }
            next(info);
        }));
    }
}

impl<S: tracing::Subscriber> Layer<S> for Errors {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        let m = event.metadata();
        if *m.level() == tracing::Level::ERROR {
            self.add("error", m.file().unwrap_or(""), m.line().unwrap_or(0));
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Saved {
    install_id: String,
    #[serde(default)]
    sent_at: i64,
}

fn load(dir: &Path) -> Saved {
    let saved: Option<Saved> = std::fs::read(dir.join(STATE_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());
    saved.unwrap_or_else(|| Saved {
        install_id: uuid::Uuid::new_v4().to_string(),
        sent_at: 0,
    })
}

fn save(dir: &Path, saved: &Saved) -> std::io::Result<()> {
    std::fs::write(
        dir.join(STATE_FILE),
        serde_json::to_vec(saved).unwrap_or_default(),
    )
}

/// What would be sent now, without the errors.
pub async fn report(s: &AppState, install_id: &str) -> Report {
    let count = |sql: &'static str| async move {
        sqlx::query_scalar::<_, i64>(sql)
            .fetch_one(&s.db)
            .await
            .unwrap_or(0)
    };
    let mut features = vec![];
    for (name, sql) in FEATURES {
        if count(sql).await != 0 {
            features.push((*name).to_string());
        }
    }
    for (name, on) in [
        ("sign_in", s.cfg.oidc_issuer.is_some()),
        ("storage", s.cfg.default_storage.is_some()),
    ] {
        if on {
            features.push(name.into());
        }
    }
    Report {
        schema: SCHEMA,
        install_id: install_id.into(),
        version: env!("CARGO_PKG_VERSION").into(),
        os: match std::env::consts::OS {
            os @ ("linux" | "macos") => os.into(),
            _ => "other".into(),
        },
        arch: std::env::consts::ARCH.into(),
        counts: Counts {
            organizations: bucket(1).into(),
            screens: bucket(count("SELECT COUNT(*) FROM screens").await).into(),
            spaces: bucket(count("SELECT COUNT(*) FROM spaces").await).into(),
        },
        features,
        errors: vec![],
    }
}

/// Sends one report if a day has passed. A failure loses nothing but that day's errors.
pub async fn send_if_due(s: &AppState, errors: &Errors) {
    if !s.cfg.telemetry {
        return;
    }
    let mut saved = load(&s.cfg.data_dir);
    let now = chrono::Utc::now().timestamp();
    if now - saved.sent_at < EVERY.as_secs() as i64 - 3600 {
        return;
    }
    // Saved first, so a server that restarts often still sends once a day.
    saved.sent_at = now;
    if let Err(e) = save(&s.cfg.data_dir, &saved) {
        tracing::warn!("telemetry: saving its state: {e}");
        return;
    }
    let mut body = report(s, &saved.install_id).await;
    body.errors = errors.take();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build();
    let sent = match client {
        Ok(c) => c.post(&s.cfg.telemetry_url).json(&body).send().await,
        Err(e) => Err(e),
    };
    match sent {
        Ok(r) if r.status().is_success() => tracing::debug!("telemetry sent"),
        Ok(r) => tracing::debug!("telemetry: answered {}", r.status()),
        Err(e) => tracing::debug!("telemetry: {e}"),
    }
}

pub async fn run(s: AppState, errors: Errors) {
    // Not at once: a server being set up or restarted in a loop says nothing.
    tokio::time::sleep(Duration::from_secs(5 * 60)).await;
    loop {
        send_if_due(&s, &errors).await;
        tokio::time::sleep(Duration::from_secs(60 * 60)).await;
    }
}
