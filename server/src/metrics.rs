//! Prometheus text metrics. Labels come from fixed sets or route templates, never from ids or names.

use std::{
    collections::BTreeMap,
    fmt::{Display, Write},
    net::{IpAddr, SocketAddr},
    sync::atomic::{AtomicI64, AtomicU64, Ordering},
    time::Instant,
};

use axum::{extract::State, http::header, response::IntoResponse, routing::get, Router};
use parking_lot::Mutex;

use crate::{state::AppState, BRAND_SLUG};

pub const CONTENT_TYPE: &str = "text/plain; version=0.0.4; charset=utf-8";
const BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];
/// Distinct version and OS pairs shown; the rest count as `other`.
const MAX_VERSIONS: usize = 50;

/// A device-supplied label value: short and plain, else `other`.
pub fn safe_label(v: &str) -> &str {
    let plain = v.len() <= 40
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_ ".contains(&b));
    if plain {
        v
    } else {
        "other"
    }
}

/// Exposition text being built.
#[derive(Default)]
pub struct Expo(pub String);

impl Expo {
    pub fn family(&mut self, name: &str, kind: &str, help: &str) {
        let _ = writeln!(self.0, "# HELP {name} {help}\n# TYPE {name} {kind}");
    }

    pub fn sample(&mut self, name: &str, labels: &[(&str, &str)], value: impl Display) {
        self.0.push_str(name);
        for (i, (k, v)) in labels.iter().enumerate() {
            let v = v
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', " ");
            let _ = write!(self.0, "{}{k}=\"{v}\"", if i == 0 { '{' } else { ',' });
        }
        if !labels.is_empty() {
            self.0.push('}');
        }
        let _ = writeln!(self.0, " {value}");
    }

    pub fn gauge(&mut self, name: &str, help: &str, value: impl Display) {
        self.family(name, "gauge", help);
        self.sample(name, &[], value);
    }

    pub fn counter(&mut self, name: &str, help: &str, value: impl Display) {
        self.family(name, "counter", help);
        self.sample(name, &[], value);
    }
}

#[derive(Default)]
pub struct Histogram {
    /// Observations per bucket, not cumulative.
    counts: Vec<u64>,
    sum: f64,
    count: u64,
}

impl Histogram {
    pub fn observe(&mut self, bounds: &[f64], value: f64) {
        self.counts.resize(bounds.len(), 0);
        if let Some(i) = bounds.iter().position(|b| value <= *b) {
            self.counts[i] += 1;
        }
        self.sum += value;
        self.count += 1;
    }

    /// The `_bucket`, `_sum` and `_count` samples.
    pub fn render(&self, out: &mut Expo, name: &str, bounds: &[f64], labels: &[(&str, &str)]) {
        let bucket = format!("{name}_bucket");
        let mut total = 0;
        for (i, b) in bounds.iter().enumerate() {
            total += self.counts.get(i).copied().unwrap_or(0);
            let le = b.to_string();
            let mut l = labels.to_vec();
            l.push(("le", &le));
            out.sample(&bucket, &l, total);
        }
        let mut l = labels.to_vec();
        l.push(("le", "+Inf"));
        out.sample(&bucket, &l, self.count);
        out.sample(&format!("{name}_sum"), labels, self.sum);
        out.sample(&format!("{name}_count"), labels, self.count);
    }
}

/// Requests by route template.
#[derive(Default)]
pub struct Http {
    requests: Mutex<BTreeMap<(&'static str, String, u16), u64>>,
    latency: Mutex<BTreeMap<(&'static str, String), Histogram>>,
}

/// Unknown methods share one label so client input can't grow the set.
pub fn method_label(method: &str) -> &'static str {
    ["GET", "HEAD", "POST", "PUT", "PATCH", "DELETE", "OPTIONS"]
        .into_iter()
        .find(|m| *m == method)
        .unwrap_or("OTHER")
}

impl Http {
    pub fn record(&self, method: &str, route: &str, status: u16, since: Instant) {
        let method = method_label(method);
        *self
            .requests
            .lock()
            .entry((method, route.to_string(), status))
            .or_insert(0) += 1;
        // A socket upgrade's time says nothing about the server.
        if status != 101 {
            self.latency
                .lock()
                .entry((method, route.to_string()))
                .or_default()
                .observe(BUCKETS, since.elapsed().as_secs_f64());
        }
    }

    pub fn render(&self, out: &mut Expo, prefix: &str) {
        let requests = self.requests.lock();
        let mut by_status: BTreeMap<(&str, u16), u64> = BTreeMap::new();
        for ((m, _, s), n) in requests.iter() {
            *by_status.entry((m, *s)).or_insert(0) += n;
        }
        let name = format!("{prefix}_http_responses_total");
        out.family(&name, "counter", "Responses by method and status");
        for ((m, s), n) in by_status {
            out.sample(&name, &[("method", m), ("status", &s.to_string())], n);
        }
        let name = format!("{prefix}_http_requests_total");
        out.family(&name, "counter", "Requests by route and status");
        for ((m, r, s), n) in requests.iter() {
            let s = s.to_string();
            out.sample(&name, &[("method", m), ("route", r), ("status", &s)], n);
        }
        let name = format!("{prefix}_http_request_duration_seconds");
        out.family(&name, "histogram", "Time to answer a request");
        for ((m, r), h) in self.latency.lock().iter() {
            h.render(out, &name, BUCKETS, &[("method", m), ("route", r)]);
        }
    }
}

/// Who holds a socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Client {
    Player,
    Node,
    Studio,
    Remote,
    Guest,
    Other,
}

impl Client {
    const ALL: [(Client, &'static str); 6] = [
        (Client::Player, "player"),
        (Client::Node, "node"),
        (Client::Studio, "studio"),
        (Client::Remote, "remote"),
        (Client::Guest, "guest"),
        (Client::Other, "other"),
    ];

    /// From the sign-in kind and the app's `User-Agent` product name.
    pub fn of(device: bool, guest: bool, user_agent: &str) -> Self {
        let app = user_agent.split('/').next().unwrap_or("");
        match () {
            () if guest => Self::Guest,
            () if device && app.contains("Player") => Self::Player,
            () if device => Self::Node,
            () if app.contains("Studio") => Self::Studio,
            () if app.contains("Remote") => Self::Remote,
            () => Self::Other,
        }
    }
}

/// Counters this process keeps; gauges are read from the database when scraped.
#[derive(Default)]
pub struct Stats {
    pub http: Http,
    sockets: [AtomicI64; 6],
    pub upload_bytes: AtomicU64,
    pub uploads_ok: AtomicU64,
    pub uploads_failed: AtomicU64,
    pub syncs_ok: AtomicU64,
    pub syncs_failed: AtomicU64,
    pub playback_errors: AtomicU64,
    pub dropped_frames: AtomicU64,
}

/// Counts one socket until dropped.
pub struct Socket(AppState, usize);

impl Drop for Socket {
    fn drop(&mut self) {
        self.0.stats.sockets[self.1].fetch_sub(1, Ordering::Relaxed);
    }
}

impl AppState {
    pub fn count_socket(&self, client: Client) -> Socket {
        let i = client as usize;
        self.stats.sockets[i].fetch_add(1, Ordering::Relaxed);
        Socket(self.clone(), i)
    }
}

/// Resident bytes and CPU seconds of this process; Linux only.
pub fn process() -> Option<(u64, f64)> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // Fields after the name, which may itself hold spaces.
    let rest: Vec<&str> = stat.rsplit(')').next()?.split_whitespace().collect();
    let ticks: u64 = rest.get(11)?.parse::<u64>().ok()? + rest.get(12)?.parse::<u64>().ok()?;
    // Linux reports 4 KiB pages and 100 ticks a second on the hosts this runs on.
    Some((pages * 4096, ticks as f64 / 100.0))
}

pub async fn render(s: &AppState) -> String {
    let p = BRAND_SLUG;
    let count = |sql: &'static str| async move {
        sqlx::query_scalar::<_, i64>(sql)
            .fetch_one(&s.db)
            .await
            .unwrap_or(0)
    };
    let screens: Vec<Option<String>> = sqlx::query_scalar("SELECT node_id FROM screens")
        .fetch_all(&s.db)
        .await
        .unwrap_or_default();
    let online_nodes: std::collections::HashSet<String> =
        s.hub.online_nodes().into_iter().collect();
    let online = screens
        .iter()
        .filter(|n| n.as_ref().is_some_and(|n| online_nodes.contains(n)))
        .count();
    let (node_sockets, user_sockets) = s.hub.counts();
    let pending: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM device_authorizations WHERE expires_at > ? AND api_key_id IS NULL",
    )
    .bind(crate::util::now())
    .fetch_one(&s.db)
    .await
    .unwrap_or(0);
    let used = crate::library::server_used_bytes(s, None)
        .await
        .unwrap_or(0);
    let versions: Vec<(Option<String>, Option<String>, i64)> = sqlx::query_as(
        "SELECT json_extract(report, '$.app_version'), json_extract(report, '$.os_version'), COUNT(*)
         FROM screens s CROSS JOIN screen_reports r ON r.screen_id = s.id AND r.hour =
             (SELECT hour FROM screen_reports WHERE screen_id = s.id ORDER BY hour DESC LIMIT 1)
         GROUP BY 1, 2 ORDER BY 3 DESC, 1, 2",
    )
    .fetch_all(&s.db)
    .await
    .unwrap_or_default();

    let mut out = Expo::default();
    let n = |name: &str| format!("{p}_{name}");
    for (name, help, value) in [
        (
            "screens",
            "Screens known to the server",
            screens.len() as i64,
        ),
        (
            "screens_online",
            "Screens with a connected device",
            online as i64,
        ),
        (
            "screens_offline",
            "Screens without a connected device",
            (screens.len() - online) as i64,
        ),
        (
            "spaces",
            "Spaces",
            count("SELECT COUNT(*) FROM spaces").await,
        ),
        (
            "nodes",
            "Paired devices",
            count("SELECT COUNT(*) FROM nodes").await,
        ),
        (
            "nodes_online",
            "Devices with a live socket",
            online_nodes.len() as i64,
        ),
        ("node_sockets", "Open device sockets", node_sockets as i64),
        (
            "user_sockets",
            "Open user and API key sockets",
            user_sockets as i64,
        ),
        (
            "api_keys",
            "API keys, including expired ones",
            count("SELECT COUNT(*) FROM api_keys").await,
        ),
        (
            "device_codes_pending",
            "Sign-in codes waiting to be claimed",
            pending,
        ),
        (
            "db_schema_version",
            "SQLite schema version",
            count("PRAGMA user_version").await,
        ),
        (
            "uptime_seconds",
            "Seconds since start",
            s.started.elapsed().as_secs() as i64,
        ),
        ("storage_bytes", "Bytes of files stored", used),
        (
            "alert_outbox_depth",
            "Screen alerts waiting to be sent",
            count("SELECT COUNT(*) FROM alert_outbox").await,
        ),
    ] {
        out.gauge(&n(name), help, value);
    }
    if let Some(max) = s.cfg.max_storage_bytes {
        out.gauge(&n("storage_quota_bytes"), "Storage limit", max);
    }
    let st = &s.stats;
    let name = n("websocket_connections");
    out.family(&name, "gauge", "Open sockets by app");
    for (client, label) in Client::ALL {
        let v = st.sockets[client as usize].load(Ordering::Relaxed);
        out.sample(&name, &[("client", label)], v);
    }
    let load = |a: &AtomicU64| a.load(Ordering::Relaxed);
    out.counter(
        &n("media_upload_bytes_total"),
        "Bytes of finished uploads",
        load(&st.upload_bytes),
    );
    for (name, help, ok, failed) in [
        (
            "media_uploads_total",
            "Uploads finished",
            &st.uploads_ok,
            &st.uploads_failed,
        ),
        (
            "deck_syncs_total",
            "Playlist syncs screens reported",
            &st.syncs_ok,
            &st.syncs_failed,
        ),
    ] {
        let name = n(name);
        out.family(&name, "counter", help);
        out.sample(&name, &[("result", "ok")], load(ok));
        out.sample(&name, &[("result", "failed")], load(failed));
    }
    out.counter(
        &n("playback_errors_total"),
        "Playback errors screens reported",
        load(&st.playback_errors),
    );
    out.counter(
        &n("dropped_frames_total"),
        "Video frames screens dropped",
        load(&st.dropped_frames),
    );
    let name = n("screens_by_version");
    out.family(
        &name,
        "gauge",
        "Screens by the app and OS they last reported",
    );
    // Added up after cleaning, so devices can't make series of their own.
    let mut shown: BTreeMap<(String, String), i64> = BTreeMap::new();
    for (app, os, count) in versions {
        let mut key = (
            safe_label(&app.unwrap_or_default()).to_string(),
            safe_label(&os.unwrap_or_default()).to_string(),
        );
        if shown.len() >= MAX_VERSIONS && !shown.contains_key(&key) {
            key = ("other".into(), "other".into());
        }
        *shown.entry(key).or_insert(0) += count;
    }
    for ((app, os), count) in shown {
        out.sample(&name, &[("version", &app), ("os", &os)], count);
    }
    st.http.render(&mut out, p);
    let name = n("build_info");
    out.family(&name, "gauge", "Version");
    out.sample(&name, &[("version", env!("CARGO_PKG_VERSION"))], 1);
    if let Some((memory, cpu)) = process() {
        out.gauge("process_resident_memory_bytes", "Memory in use", memory);
        out.counter("process_cpu_seconds_total", "CPU time used", cpu);
    }
    out.0
}

/// Where the metrics listener may be: a unix socket, or a loopback or private address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Listen {
    Unix(std::path::PathBuf),
    Tcp(SocketAddr),
}

fn private(ip: IpAddr) -> bool {
    match ip {
        // 100.64.0.0/10 is where tailnet addresses live.
        IpAddr::V4(a) => {
            a.is_loopback()
                || a.is_private()
                || (a.octets()[0] == 100 && (64..128).contains(&a.octets()[1]))
        }
        IpAddr::V6(a) => a.is_loopback() || (a.segments()[0] & 0xfe00) == 0xfc00,
    }
}

impl Listen {
    pub fn parse(v: &str) -> anyhow::Result<Self> {
        if let Some(path) = v.strip_prefix("unix:") {
            anyhow::ensure!(!path.is_empty(), "metrics_listen needs a socket path");
            return Ok(Self::Unix(path.into()));
        }
        let addr: SocketAddr = v
            .parse()
            .map_err(|_| anyhow::anyhow!("metrics_listen must be address:port or unix:/path"))?;
        anyhow::ensure!(
            private(addr.ip()),
            "metrics_listen must be a loopback, private or tailnet address: metrics have no sign-in"
        );
        Ok(Self::Tcp(addr))
    }
}

/// Serves `app` on the metrics listener until the process ends. An address that isn't up yet
/// (a tailnet one at boot) is tried again, waiting longer each time.
pub async fn serve(listen: Listen, app: Router) -> anyhow::Result<()> {
    match listen {
        Listen::Tcp(addr) => {
            let l = bound(|| tokio::net::TcpListener::bind(addr)).await;
            axum::serve(l, app).await?;
        }
        Listen::Unix(path) => {
            use std::os::unix::fs::{FileTypeExt, PermissionsExt};
            let l = bound(|| async {
                if std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_socket()) {
                    std::fs::remove_file(&path)?;
                }
                tokio::net::UnixListener::bind(&path)
            })
            .await;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666))?;
            axum::serve(l, app).await?;
        }
    }
    Ok(())
}

async fn bound<T, F>(mut bind: impl FnMut() -> F) -> T
where
    F: std::future::Future<Output = std::io::Result<T>>,
{
    let mut wait = std::time::Duration::from_millis(500);
    let mut logged = false;
    loop {
        match bind().await {
            Ok(l) => return l,
            Err(e) if !logged => {
                logged = true;
                tracing::warn!("metrics listener not up yet, retrying: {e}");
            }
            Err(_) => {}
        }
        tokio::time::sleep(wait).await;
        wait = (wait * 2).min(std::time::Duration::from_secs(60));
    }
}

/// The metrics listener's only route. It has no sign-in, so it is never the public one.
pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/metrics", get(scrape))
        .with_state(state)
}

async fn scrape(State(s): State<AppState>) -> impl IntoResponse {
    ([(header::CONTENT_TYPE, CONTENT_TYPE)], render(&s).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_private_addresses_may_serve_metrics() {
        for ok in [
            "127.0.0.1:9431",
            "100.64.0.9:9431",
            "10.0.0.2:1",
            "[::1]:1",
            "unix:/run/m.sock",
        ] {
            assert!(Listen::parse(ok).is_ok(), "{ok}");
        }
        for bad in [
            "0.0.0.0:9431",
            "[::]:9431",
            "8.8.8.8:1",
            "100.128.0.1:1",
            "unix:",
            "host:1",
        ] {
            assert!(Listen::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn histograms_are_cumulative_and_labels_escaped() {
        let mut h = Histogram::default();
        for v in [0.5, 1.5, 9.0] {
            h.observe(&[1.0, 2.0], v);
        }
        let mut out = Expo::default();
        h.render(&mut out, "x", &[1.0, 2.0], &[("a", "q\"\n")]);
        assert_eq!(
            out.0,
            "x_bucket{a=\"q\\\" \",le=\"1\"} 1\nx_bucket{a=\"q\\\" \",le=\"2\"} 2\n\
             x_bucket{a=\"q\\\" \",le=\"+Inf\"} 3\nx_sum{a=\"q\\\" \"} 11\nx_count{a=\"q\\\" \"} 3\n"
        );
    }

    #[test]
    fn clients_are_told_apart_by_app() {
        assert_eq!(
            Client::of(true, false, "Player/4 CFNetwork/1"),
            Client::Player
        );
        assert_eq!(
            Client::of(true, false, "Stillframe/4 CFNetwork/1"),
            Client::Node
        );
        assert_eq!(Client::of(false, false, "Studio/4"), Client::Studio);
        assert_eq!(Client::of(false, false, "Remote/4"), Client::Remote);
        assert_eq!(Client::of(false, true, "Studio/4"), Client::Guest);
        assert_eq!(Client::of(false, false, "Mozilla/5.0"), Client::Other);
    }
}
