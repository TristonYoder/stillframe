use std::{collections::HashMap, ops::Deref, sync::Arc, time::Duration};

use parking_lot::Mutex;
use sqlx::{
    sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous},
    SqlitePool,
};
use tokio::sync::{watch, Notify};

use crate::{
    auth::{DeviceInfo, Oidc},
    config::Config,
    error::ApiResult,
    hub::Hub,
    models::{NodeStatus, ScreenStatus},
    storage::S3,
    util::{new_id, random_token, GUEST_REMOTE_MAX_MINUTES, GUEST_REMOTE_MIN_MINUTES},
};

pub struct Inner {
    pub cfg: Config,
    pub db: SqlitePool,
    pub server_id: String,
    pub tls: Option<crate::tls::Tls>,
    pub bootstrap: Option<String>,
    pub hub: Hub,
    pub oidc: Option<Oidc>,
    pub devices: Mutex<HashMap<String, DeviceInfo>>,
    pub touched: Mutex<HashMap<String, std::time::Instant>>,
    pub stats: crate::metrics::Stats,
    pub started: std::time::Instant,
    /// Serialises count + insert for unauthenticated codes so bursts can't all pass the cap.
    pub code_gate: tokio::sync::Mutex<()>,
    /// Token buckets per principal for writes and socket connects (see `limits`).
    pub budgets: crate::limits::Budgets,
    /// Permits for requests that are expensive by nature (see `limits::heavy`).
    pub heavy: tokio::sync::Semaphore,
    /// Heavy requests in flight per principal slot (see `limits::heavy`).
    pub heavy_active: parking_lot::Mutex<std::collections::HashMap<String, usize>>,
    /// API keys: check per-person cap + insert row under this lock.
    pub key_gate: tokio::sync::Mutex<()>,
    /// Failed API-key claims per person: (count, window start); slows code guessing.
    pub claim_failures: Mutex<HashMap<String, (u32, std::time::Instant)>>,
    pub statuses: Mutex<HashMap<String, ScreenStatus>>,
    pub node_statuses: Mutex<HashMap<String, NodeStatus>>,
    pub shutdown: watch::Sender<bool>,
    pub schedule_wake: Notify,
    /// Wakes the export builder.
    pub export_wake: Notify,
    /// Wakes the import runner.
    pub import_wake: Notify,
    /// The newest releases, as last heard.
    pub latest: Mutex<crate::updates::Latest>,
    /// One uploaded part in memory at a time.
    pub import_parts: tokio::sync::Mutex<()>,
    pub org: Mutex<StoredOrg>,
    /// Serialises checks for unreferenced bucket objects across media changes + playlist saves.
    pub media_gate: tokio::sync::Mutex<()>,
    /// Serialises folder moves so two can't make a cycle.
    pub folder_gate: tokio::sync::Mutex<()>,
    /// Serialises conflict check + write for schedule entries + group backgrounds.
    pub schedule_gate: tokio::sync::Mutex<()>,
    /// One clash recalculation at a time.
    pub clash_gate: Arc<tokio::sync::Mutex<()>>,
    /// Serializes `PATCH /v1/settings` across read, write + in-memory update.
    pub settings_write: tokio::sync::Mutex<()>,
}

/// Org settings written by first-run setup (`PATCH /v1/settings`); env vars win over these.
#[derive(Clone, Default)]
pub struct StoredOrg {
    pub name: Option<String>,
    pub timezone: Option<String>,
    /// Theme id; unset uses default.
    pub theme: Option<String>,
    /// Logo SHA-256s (bucket blobs); `light` for dark themes, `dark` for light.
    pub logo_light: Option<String>,
    pub logo_dark: Option<String>,
    /// A square mark for small spots, beside the logo. Either side serves both.
    pub icon_light: Option<String>,
    pub icon_dark: Option<String>,
    /// Guest remote links, screen-scoped + expiring; default off, 48 hours.
    pub guest_remote_enabled: Option<bool>,
    pub guest_remote_duration_minutes: Option<i64>,
}

#[derive(Clone)]
pub struct AppState(pub Arc<Inner>);

impl Deref for AppState {
    type Target = Inner;
    fn deref(&self) -> &Inner {
        &self.0
    }
}

impl AppState {
    /// Returns the configured storage bucket.
    /// Returns an error when storage is not configured.
    pub fn storage(&self) -> ApiResult<S3> {
        let d = self
            .cfg
            .default_storage
            .as_ref()
            .ok_or_else(crate::library::storage_not_configured)?;
        S3::new(&d.s3, &d.secret)
    }

    /// The org's id: this installation's `server_id`.
    pub fn org_id(&self) -> &str {
        &self.server_id
    }

    pub fn org_name(&self) -> String {
        self.cfg
            .org_name
            .clone()
            .or_else(|| self.org.lock().name.clone())
            .unwrap_or_else(|| crate::BRAND_NAME.to_string())
    }

    /// Org theme id; `routes::DEFAULT_THEME` until admin picks.
    pub fn org_theme(&self) -> String {
        self.org
            .lock()
            .theme
            .clone()
            .unwrap_or_else(|| crate::routes::DEFAULT_THEME.to_string())
    }

    /// The org's logo pair, `(light, dark)`.
    pub fn org_icons(&self) -> (Option<String>, Option<String>) {
        let org = self.org.lock();
        (org.icon_light.clone(), org.icon_dark.clone())
    }

    pub fn org_logos(&self) -> (Option<String>, Option<String>) {
        let org = self.org.lock();
        (org.logo_light.clone(), org.logo_dark.clone())
    }

    pub fn org_guest_remote_enabled(&self) -> bool {
        self.org.lock().guest_remote_enabled.unwrap_or(false)
    }

    pub fn org_guest_remote_duration_minutes(&self) -> i64 {
        self.org
            .lock()
            .guest_remote_duration_minutes
            .unwrap_or(2880)
            .clamp(GUEST_REMOTE_MIN_MINUTES, GUEST_REMOTE_MAX_MINUTES)
    }

    /// Returns whether the organization name was set by environment or setup.
    pub fn org_configured(&self) -> bool {
        self.cfg.org_name.is_some() || self.org.lock().name.is_some()
    }

    pub fn org_tz(&self) -> chrono_tz::Tz {
        self.cfg
            .org_timezone
            .clone()
            .or_else(|| self.org.lock().timezone.clone())
            .and_then(|t| t.parse().ok())
            .or_else(|| self.cfg.default_timezone.parse().ok())
            .unwrap_or(chrono_tz::Tz::UTC)
    }

    pub fn forget_device_tokens(&self, node_id: &str) {
        self.devices.lock().retain(|_, d| d.node_id != node_id);
    }

    /// Notify all screens with playlist; devices refetch with If-None-Match.
    pub async fn notify_screens_for_playlist(&self, playlist_id: &str, version: i64) {
        for (id, node_id) in crate::schedule::screens_playing(self, playlist_id)
            .await
            .unwrap_or_default()
        {
            self.notify_manifest(node_id.as_deref(), &id, version);
        }
    }

    /// Sends to org admins and everyone with a role in one of the screen's spaces.
    pub async fn broadcast_screen(&self, screen_id: &str, msg: &serde_json::Value) {
        match crate::reach::screen_space_ids(self, screen_id).await {
            Ok(spaces) => self.hub.broadcast_spaces(&spaces, msg),
            Err(_) => self.hub.broadcast_spaces(&[], msg),
        }
        // An allow list: activity entries name people, so guests never get them.
        if matches!(
            msg["type"].as_str(),
            Some("screen_status" | "screen_online" | "screen_offline" | "screen_updated")
        ) {
            self.hub.send_guests(screen_id, msg);
        }
    }

    /// Spaces through which people see device: paired + screens played/controlled/watched.
    pub async fn node_spaces(&self, node_id: &str) -> Vec<String> {
        sqlx::query_scalar(
            "WITH seen(id) AS (
                SELECT id FROM screens WHERE node_id = ?1
                UNION SELECT screen_id FROM assignments WHERE node_id = ?1 AND job != 'off' AND screen_id IS NOT NULL)
             SELECT space_id FROM node_spaces WHERE node_id = ?1
             UNION SELECT space_id FROM screen_spaces WHERE screen_id IN (SELECT id FROM seen)
             UNION SELECT id FROM spaces WHERE everyone AND EXISTS (SELECT 1 FROM seen)",
        )
        .bind(node_id)
        .fetch_all(&self.db)
        .await
        .unwrap_or_default()
    }

    /// Sends to org admins and everyone who can see the device.
    pub async fn broadcast_node(&self, node_id: &str, msg: &serde_json::Value) {
        self.hub
            .broadcast_spaces(&self.node_spaces(node_id).await, msg);
    }

    /// Tells the node that plays `screen_id` to refetch that screen's manifest.
    pub fn notify_manifest(&self, node_id: Option<&str>, screen_id: &str, version: i64) {
        let msg = serde_json::json!({ "type": "manifest_changed", "screen_id": screen_id, "version": version });
        if let Some(node_id) = node_id {
            self.hub.send_node(node_id, &msg);
        }
        self.hub.send_subscribers(screen_id, node_id, &msg);
        self.hub.send_guests(screen_id, &msg);
    }
}

/// Holds the data folder for as long as the returned file lives, so an import can't run beside
/// a server that is using it.
pub fn lock_data_dir(dir: &std::path::Path) -> anyhow::Result<std::fs::File> {
    std::fs::create_dir_all(dir)?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("server.lock"))?;
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => {
            anyhow::bail!("a server is already using {}; stop it first", dir.display())
        }
        // Some network file systems have no locks.
        Err(std::fs::TryLockError::Error(e)) => tracing::warn!("locking the data folder: {e}"),
    }
    Ok(file)
}

/// The organization's settings as they are stored.
pub async fn stored_org(db: &SqlitePool) -> sqlx::Result<StoredOrg> {
    let stored: Vec<(String, String)> = sqlx::query_as(
        "SELECT key, value FROM settings WHERE key IN ('org_name', 'org_timezone', 'org_theme', 'org_logo_light', 'org_logo_dark', 'org_icon_light', 'org_icon_dark', 'guest_remote_enabled', 'guest_remote_duration_minutes')",
    )
    .fetch_all(db)
    .await?;
    let mut org = StoredOrg::default();
    for (k, v) in stored {
        match k.as_str() {
            "org_name" => org.name = Some(v),
            "org_theme" => {
                org.theme = Some(v).filter(|t| crate::routes::THEMES.contains(&t.as_str()));
            }
            "org_logo_light" => org.logo_light = Some(v),
            "org_logo_dark" => org.logo_dark = Some(v),
            "org_icon_light" => org.icon_light = Some(v),
            "org_icon_dark" => org.icon_dark = Some(v),
            "guest_remote_enabled" => org.guest_remote_enabled = Some(v == "true" || v == "1"),
            "guest_remote_duration_minutes" => org.guest_remote_duration_minutes = v.parse().ok(),
            _ => org.timezone = Some(v),
        }
    }
    Ok(org)
}

pub async fn build_state(cfg: Config) -> anyhow::Result<AppState> {
    tokio::fs::create_dir_all(cfg.data_dir.join("tmp")).await?;
    if let Ok(mut rd) = tokio::fs::read_dir(cfg.data_dir.join("tmp")).await {
        while let Ok(Some(e)) = rd.next_entry().await {
            let _ = tokio::fs::remove_file(e.path()).await;
        }
    }

    let opts = SqliteConnectOptions::new()
        .filename(cfg.data_dir.join("db.sqlite"))
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .foreign_keys(true)
        .busy_timeout(Duration::from_secs(5));
    let db = SqlitePoolOptions::new()
        .max_connections(8)
        .connect_with(opts)
        .await?;
    migrate(&db, &cfg.data_dir).await?;
    let cutoff = crate::limits::days_ago(crate::audit::RETENTION_DAYS);
    sqlx::query("DELETE FROM audit_log WHERE at < ?")
        .bind(cutoff)
        .execute(&db)
        .await?;

    let existing: Option<String> =
        sqlx::query_scalar("SELECT value FROM settings WHERE key = 'server_id'")
            .fetch_optional(&db)
            .await?;
    let server_id = match existing {
        Some(v) => v,
        None => {
            let id = new_id();
            sqlx::query("INSERT INTO settings (key, value) VALUES ('server_id', ?)")
                .bind(&id)
                .execute(&db)
                .await?;
            id
        }
    };

    let org = stored_org(&db).await?;

    let oidc = cfg
        .oidc_issuer
        .clone()
        .map(|issuer| {
            Oidc::new(
                issuer,
                cfg.oidc_client_id.clone(),
                cfg.oidc_audience.clone(),
                cfg.oidc_groups_claim.clone(),
                cfg.oidc_admin_groups.clone(),
                cfg.oidc_editor_groups.clone(),
            )
        })
        .transpose()?;

    let bootstrap = match &cfg.bootstrap_token_file {
        Some(path) => Some(std::fs::read_to_string(path)?.trim().to_string()),
        None if oidc.is_none() => Some(load_or_create_bootstrap(&cfg.data_dir)?),
        None => None,
    };
    if bootstrap.as_deref() == Some("") {
        anyhow::bail!("bootstrap token file is empty");
    }

    let tls = crate::tls::load(&cfg)?;
    let (shutdown, _) = watch::channel(false);
    Ok(AppState(Arc::new(Inner {
        cfg,
        db,
        server_id,
        tls,
        bootstrap,
        hub: Hub::default(),
        oidc,
        devices: Mutex::default(),
        touched: Mutex::default(),
        claim_failures: Mutex::default(),
        stats: Default::default(),
        started: std::time::Instant::now(),
        code_gate: tokio::sync::Mutex::new(()),
        budgets: Default::default(),
        heavy: tokio::sync::Semaphore::new(crate::limits::heavy_permits()),
        heavy_active: Mutex::default(),
        key_gate: tokio::sync::Mutex::new(()),
        statuses: Mutex::default(),
        node_statuses: Mutex::default(),
        shutdown,
        schedule_wake: Notify::new(),
        export_wake: Notify::new(),
        import_wake: Notify::new(),
        latest: Mutex::default(),
        import_parts: tokio::sync::Mutex::new(()),
        org: Mutex::new(org),
        media_gate: tokio::sync::Mutex::new(()),
        folder_gate: tokio::sync::Mutex::new(()),
        schedule_gate: tokio::sync::Mutex::new(()),
        clash_gate: Default::default(),
        settings_write: tokio::sync::Mutex::new(()),
    })))
}

fn load_or_create_bootstrap(dir: &std::path::Path) -> anyhow::Result<String> {
    use std::{io::Write, os::unix::fs::OpenOptionsExt};
    let path = dir.join("bootstrap-token");
    if let Ok(t) = std::fs::read_to_string(&path) {
        if !t.trim().is_empty() {
            return Ok(t.trim().to_string());
        }
    }
    let token = random_token(32);
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)?;
    f.write_all(token.as_bytes())?;
    tracing::info!("generated bootstrap token at {}", path.display());
    Ok(token)
}

/// Creates schema version 47 in an empty database.
const BASELINE: &str = include_str!("../migrations/0047_baseline.sql");
const BASELINE_VERSION: i64 = 47;
/// Migrations from version 48 on, in order.
const NEXT: &[&str] = &[
    include_str!("../migrations/0048_ndi_outputs.sql"),
    include_str!("../migrations/0049_decklink_audio_device.sql"),
    include_str!("../migrations/0050_one_logo.sql"),
    include_str!("../migrations/0051_imports.sql"),
    include_str!("../migrations/0052_keep_original.sql"),
    include_str!("../migrations/0053_move.sql"),
    include_str!("../migrations/0054_app_updates.sql"),
    include_str!("../migrations/0055_key_pairing.sql"),
    include_str!("../migrations/0056_drop_key_pairing.sql"),
    include_str!("../migrations/0057_slide_renders.sql"),
    include_str!("../migrations/0058_tag_slide_renders.sql"),
];
/// Upgrades an older database up to the baseline; step `n` leaves it at version `n`. Never edit.
const LEGACY: &[&str] = &[
    include_str!("../migrations/legacy/0001_init.sql"),
    include_str!("../migrations/legacy/0002_schedule.sql"),
    include_str!("../migrations/legacy/0003_skip_dates.sql"),
    include_str!("../migrations/legacy/0004_floor_plans.sql"),
    include_str!("../migrations/legacy/0005_teams.sql"),
    include_str!("../migrations/legacy/0006_nodes.sql"),
    include_str!("../migrations/legacy/0007_screen_tags.sql"),
    include_str!("../migrations/legacy/0008_libraries.sql"),
    include_str!("../migrations/legacy/0009_media_uploads.sql"),
    include_str!("../migrations/legacy/0010_source_sha256.sql"),
    include_str!("../migrations/legacy/0011_api_keys.sql"),
    include_str!("../migrations/legacy/0012_limits_and_index.sql"),
    include_str!("../migrations/legacy/0013_access_model.sql"),
    include_str!("../migrations/legacy/0014_content_groups.sql"),
    include_str!("../migrations/legacy/0015_node_creator.sql"),
    include_str!("../migrations/legacy/0016_events_index.sql"),
    include_str!("../migrations/legacy/0017_node_capabilities.sql"),
    include_str!("../migrations/legacy/0018_upload_targets.sql"),
    include_str!("../migrations/legacy/0019_bucket_blobs.sql"),
    include_str!("../migrations/legacy/0020_s3_only.sql"),
    include_str!("../migrations/legacy/0021_thumbnail_index.sql"),
    include_str!("../migrations/legacy/0022_spaces.sql"),
    include_str!("../migrations/legacy/0023_screen_groups.sql"),
    include_str!("../migrations/legacy/0024_placement_look.sql"),
    include_str!("../migrations/legacy/0025_screen_last_node.sql"),
    include_str!("../migrations/legacy/0026_logos.sql"),
    include_str!("../migrations/legacy/0027_repair.sql"),
    include_str!("../migrations/legacy/0028_guest_links.sql"),
    include_str!("../migrations/legacy/0029_space_theme.sql"),
    include_str!("../migrations/legacy/0030_unified_folders.sql"),
    include_str!("../migrations/legacy/0031_quality_profiles.sql"),
    include_str!("../migrations/legacy/0032_source_fingerprint.sql"),
    include_str!("../migrations/legacy/0033_soundtracks.sql"),
    include_str!("../migrations/legacy/0034_playlist_soundtracks.sql"),
    include_str!("../migrations/legacy/0035_beds_to_soundtracks.sql"),
    include_str!("../migrations/legacy/0036_upload_hardening.sql"),
    include_str!("../migrations/legacy/0037_rights_follow_people.sql"),
    include_str!("../migrations/legacy/0038_round3_hardening.sql"),
    include_str!("../migrations/legacy/0039_max_screens.sql"),
    include_str!("../migrations/legacy/0040_drop_space_oidc_bindings.sql"),
    include_str!("../migrations/legacy/0041_default_screen_audio.sql"),
    include_str!("../migrations/legacy/0042_screen_alerts.sql"),
    include_str!("../migrations/legacy/0043_recently_deleted.sql"),
    include_str!("../migrations/legacy/0044_item_show_dates.sql"),
    include_str!("../migrations/legacy/0045_exports.sql"),
    include_str!("../migrations/legacy/0046_screen_reports.sql"),
    include_str!("../migrations/legacy/0047_canvas.sql"),
];

/// Apply pending migrations; refuse newer schemas; snapshot existing DBs.
async fn migrate(db: &SqlitePool, data_dir: &std::path::Path) -> anyhow::Result<()> {
    let (current,): (i64,) = sqlx::query_as("PRAGMA user_version").fetch_one(db).await?;
    let latest = BASELINE_VERSION + NEXT.len() as i64;
    anyhow::ensure!(
        current <= latest,
        "the database is at schema version {current} but this server only knows version {latest}: it was written by a newer server. Run the newer server, or restore a backup"
    );
    if current > 0 && current < latest {
        snapshot(db, data_dir, current, latest).await?;
    }
    let start: Vec<(i64, &str)> = if current == 0 {
        vec![(BASELINE_VERSION, BASELINE)]
    } else {
        (1..).zip(LEGACY.iter().copied()).collect()
    };
    let next = (BASELINE_VERSION + 1..).zip(NEXT.iter().copied());
    // One connection throughout: another may still hold the schema from before an earlier step, and
    // SQLite then refuses to alter a column that step added.
    let mut conn = db.acquire().await?;
    for (version, sql) in start.into_iter().chain(next).filter(|(v, _)| *v > current) {
        let mut tx = sqlx::Connection::begin(&mut *conn).await?;
        sqlx::raw_sql(sql).execute(&mut *tx).await?;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "PRAGMA user_version = {version}"
        )))
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
    }
    restrict_db_files(data_dir);
    Ok(())
}

async fn snapshot(
    db: &SqlitePool,
    data_dir: &std::path::Path,
    from: i64,
    to: i64,
) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = data_dir.join("backups");
    std::fs::create_dir_all(&dir)?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    let name = format!(
        "pre-migrate-v{from}-to-v{to}-{}.sqlite",
        chrono::Utc::now().format("%Y%m%dT%H%M%SZ")
    );
    let path = dir.join(&name);
    sqlx::query("VACUUM INTO ?")
        .bind(path.to_string_lossy().to_string())
        .execute(db)
        .await?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    tracing::info!("saved a pre-migration snapshot to {}", path.display());
    let mut old: Vec<_> = std::fs::read_dir(&dir)?
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with("pre-migrate-"))
        .collect();
    // Sort by modification time; version numbers don't sort as text.
    old.sort_by_key(|e| e.metadata().and_then(|m| m.modified()).ok());
    while old.len() > 3 {
        let _ = std::fs::remove_file(old.remove(0).path());
    }
    Ok(())
}

/// Make db files owner-only; db contains token hashes.
fn restrict_db_files(data_dir: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    for name in ["db.sqlite", "db.sqlite-wal", "db.sqlite-shm"] {
        let path = data_dir.join(name);
        if path.exists() {
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
    }
}
