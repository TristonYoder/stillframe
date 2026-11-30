use std::{collections::HashMap, path::PathBuf};

use crate::{storage::S3Settings, BRAND_DEFAULT_PORT, BRAND_SLUG};

/// S3 storage from settings, used by the built-in library and by new libraries without their own storage.
#[derive(Clone)]
pub struct DefaultStorage {
    pub s3: S3Settings,
    pub secret: String,
}

impl DefaultStorage {
    /// The storage for one library: the configured bucket and key prefix, under `libraries/<id>/`.
    pub fn for_library(&self, id: &str) -> (S3Settings, String) {
        let mut s3 = self.s3.clone();
        let base = s3.prefix.trim_matches('/');
        s3.prefix = if base.is_empty() {
            format!("libraries/{id}")
        } else {
            format!("{base}/libraries/{id}")
        };
        (s3, self.secret.clone())
    }
}

impl std::fmt::Debug for DefaultStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DefaultStorage")
            .field("s3", &self.s3)
            .field("secret", &"<redacted>")
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub port: u16,
    pub bind: String,
    pub data_dir: PathBuf,
    pub bootstrap_token_file: Option<PathBuf>,
    pub oidc_issuer: Option<String>,
    pub oidc_client_id: Option<String>,
    pub oidc_audience: Option<String>,
    pub oidc_groups_claim: String,
    pub oidc_admin_groups: Vec<String>,
    pub oidc_token_type: String,
    pub bonjour: bool,
    /// Org display name from `<SLUG>_ORG_NAME`; wins over the stored setting.
    pub org_name: Option<String>,
    /// Org IANA zone from `<SLUG>_ORG_TIMEZONE`; wins over the stored setting.
    pub org_timezone: Option<String>,
    /// Zone used when neither env nor setup set one: the host zone, else UTC.
    pub default_timezone: String,
    /// `unix:/path` listens on a unix socket instead of `bind`:`port`.
    pub listen: Option<String>,
    /// Externally reachable base URL (behind a reverse proxy or gateway).
    pub public_url: Option<String>,
    /// Directories local libraries may live under (`<SLUG>_LIBRARY_ROOTS`, comma-separated).
    pub library_roots: Vec<PathBuf>,
    /// S3 storage for the built-in library and for new libraries without their own (`<SLUG>_S3_*`).
    pub default_storage: Option<DefaultStorage>,
    /// Largest single upload (`<SLUG>_MAX_UPLOAD_BYTES`). Stops a chunked body without Content-Length filling the disk.
    pub max_upload_bytes: u64,
    /// Finer quota caps, defaulting to the constants in `limits`. Tests lower them to exercise the per-team and
    /// per-person caps without filling thousands of rows.
    pub max_playlists_per_team: i64,
    pub max_playlist_folders_per_team: i64,
    pub max_schedule_entries_per_team: i64,
    pub max_media_per_person: i64,
    pub max_nodes_per_person: i64,
    /// Open user sockets for one person, shared by their sessions and all their API keys. Tests lower it to exercise
    /// the cap without opening twenty sockets.
    pub max_user_sockets: usize,
    /// Free space an upload must leave on the data volume (`<SLUG>_MIN_FREE_BYTES`).
    pub min_free_bytes: i64,
    /// Permission bits of the unix socket (`<SLUG>_LISTEN_MODE`, octal). Default 666: a proxy running as another user must be
    /// able to connect, and every request still needs a token. Use 660 with a shared group to restrict it.
    pub listen_mode: u32,
    /// Trust the last `X-Forwarded-For` hop as the client address (`<SLUG>_TRUST_FORWARDED_FOR`). Only turn this on behind
    /// a proxy you control that sets the header; otherwise anyone could claim any address.
    pub trust_forwarded_for: bool,
}

impl Config {
    pub fn defaults(data_dir: PathBuf) -> Self {
        Self {
            port: BRAND_DEFAULT_PORT.parse().unwrap_or(8420),
            bind: "0.0.0.0".into(),
            data_dir,
            bootstrap_token_file: None,
            oidc_issuer: None,
            oidc_client_id: None,
            oidc_audience: None,
            oidc_groups_claim: "groups".into(),
            oidc_admin_groups: vec![],
            oidc_token_type: "access_token".into(),
            bonjour: true,
            org_name: None,
            org_timezone: None,
            listen: None,
            library_roots: vec![],
            default_storage: None,
            public_url: None,
            max_upload_bytes: 64 * 1024 * 1024 * 1024,
            max_playlists_per_team: crate::limits::MAX_PLAYLISTS_PER_TEAM,
            max_playlist_folders_per_team: crate::limits::MAX_PLAYLIST_FOLDERS_PER_TEAM,
            max_schedule_entries_per_team: crate::limits::MAX_SCHEDULE_ENTRIES_PER_TEAM,
            max_media_per_person: crate::limits::MAX_MEDIA_PER_PERSON,
            max_nodes_per_person: crate::limits::MAX_NODES_PER_PERSON,
            max_user_sockets: crate::limits::MAX_USER_SOCKETS,
            min_free_bytes: 512 * 1024 * 1024,
            listen_mode: 0o666,
            trust_forwarded_for: false,
            default_timezone: iana_time_zone::get_timezone()
                .ok()
                .filter(|t| t.parse::<chrono_tz::Tz>().is_ok())
                .unwrap_or_else(|| "UTC".into()),
        }
    }

    pub fn from_env() -> anyhow::Result<Self> {
        let prefix = BRAND_SLUG.to_uppercase();
        let file: HashMap<String, String> = match std::env::var(format!("{prefix}_CONFIG")) {
            Ok(path) => {
                let text = std::fs::read_to_string(&path)?;
                let table: toml::Table = text.parse()?;
                table
                    .into_iter()
                    .map(|(k, v)| {
                        let s = match v {
                            toml::Value::String(s) => s,
                            toml::Value::Array(a) => a
                                .iter()
                                .filter_map(|x| x.as_str().map(String::from))
                                .collect::<Vec<_>>()
                                .join(","),
                            other => other.to_string(),
                        };
                        (k.to_lowercase(), s)
                    })
                    .collect()
            }
            Err(_) => HashMap::new(),
        };
        let get = |key: &str| -> Option<String> {
            std::env::var(format!("{prefix}_{}", key.to_uppercase()))
                .ok()
                .or_else(|| file.get(key).cloned())
                .filter(|s| !s.is_empty())
        };
        let mut cfg = Self::defaults(PathBuf::from(
            get("data_dir").unwrap_or_else(|| "./data".into()),
        ));
        if let Some(p) = get("port") {
            cfg.port = p.parse()?;
        }
        if let Some(b) = get("bind") {
            cfg.bind = b;
        }
        cfg.bootstrap_token_file = get("bootstrap_token_file").map(PathBuf::from);
        cfg.oidc_issuer = get("oidc_issuer");
        cfg.oidc_client_id = get("oidc_client_id");
        cfg.oidc_audience = get("oidc_audience");
        if let Some(c) = get("oidc_groups_claim") {
            cfg.oidc_groups_claim = c;
        }
        if let Some(g) = get("oidc_admin_groups") {
            cfg.oidc_admin_groups = g
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        }
        if let Some(t) = get("oidc_token_type") {
            anyhow::ensure!(
                t == "access_token" || t == "id_token",
                "invalid oidc_token_type"
            );
            cfg.oidc_token_type = t;
        }
        if let Some(b) = get("bonjour") {
            cfg.bonjour = matches!(b.to_lowercase().as_str(), "1" | "true" | "yes" | "on");
        }
        cfg.org_name = get("org_name")
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty());
        if let Some(t) = get("org_timezone") {
            anyhow::ensure!(
                t.parse::<chrono_tz::Tz>().is_ok(),
                "invalid org_timezone {t}"
            );
            cfg.org_timezone = Some(t);
        }
        if get("timezone").is_some() {
            anyhow::bail!(
                "{prefix}_TIMEZONE was renamed to {prefix}_ORG_TIMEZONE; set only the new variable (the old one is refused, not read)"
            );
        }
        if let Some(l) = get("listen") {
            anyhow::ensure!(
                l.strip_prefix("unix:").is_some_and(|p| !p.is_empty()),
                "listen must be unix:/path (use bind and port for TCP)"
            );
            cfg.listen = Some(l);
        }
        cfg.public_url = get("public_url").map(|u| u.trim_end_matches('/').to_string());
        let secret_file = get("s3_secret_access_key_file");
        let secret = get("s3_secret_access_key");
        let any_s3 = [
            "s3_endpoint",
            "s3_region",
            "s3_bucket",
            "s3_prefix",
            "s3_path_style",
            "s3_access_key_id",
        ]
        .iter()
        .any(|k| get(k).is_some())
            || secret_file.is_some()
            || secret.is_some();
        if any_s3 {
            let endpoint = get("s3_endpoint");
            let bucket = get("s3_bucket");
            let access_key_id = get("s3_access_key_id");
            let mut missing = vec![];
            if endpoint.is_none() {
                missing.push(format!("{prefix}_S3_ENDPOINT"));
            }
            if bucket.is_none() {
                missing.push(format!("{prefix}_S3_BUCKET"));
            }
            if access_key_id.is_none() {
                missing.push(format!("{prefix}_S3_ACCESS_KEY_ID"));
            }
            if secret_file.is_none() && secret.is_none() {
                missing.push(format!(
                    "{prefix}_S3_SECRET_ACCESS_KEY_FILE or {prefix}_S3_SECRET_ACCESS_KEY"
                ));
            }
            anyhow::ensure!(
                missing.is_empty(),
                "default S3 storage is missing {}",
                missing.join(", ")
            );
            let secret = match secret_file {
                Some(path) => {
                    let text = std::fs::read_to_string(&path).map_err(|e| {
                        anyhow::anyhow!("reading {prefix}_S3_SECRET_ACCESS_KEY_FILE {path}: {e}")
                    })?;
                    let text = text.trim().to_string();
                    anyhow::ensure!(
                        !text.is_empty(),
                        "{prefix}_S3_SECRET_ACCESS_KEY_FILE {path} is empty"
                    );
                    text
                }
                None => secret.unwrap_or_default(),
            };
            let path_style = get("s3_path_style")
                .map(|b| matches!(b.to_lowercase().as_str(), "1" | "true" | "yes" | "on"))
                .unwrap_or(true);
            cfg.default_storage = Some(DefaultStorage {
                s3: S3Settings {
                    endpoint,
                    region: get("s3_region").unwrap_or_else(|| "auto".into()),
                    bucket: bucket.unwrap_or_default(),
                    prefix: get("s3_prefix").unwrap_or_default(),
                    path_style,
                    access_key_id: access_key_id.unwrap_or_default(),
                    cdn_base_url: None,
                    part_size_mib: None,
                },
                secret,
            });
        }
        if let Some(r) = get("library_roots") {
            for root in r.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                let p = PathBuf::from(root);
                anyhow::ensure!(
                    p.is_absolute(),
                    "library_roots entries must be absolute paths: {root}"
                );
                cfg.library_roots.push(p);
            }
        }
        if let Some(v) = get("max_upload_bytes") {
            cfg.max_upload_bytes = v.parse()?;
        }
        if let Some(v) = get("min_free_bytes") {
            cfg.min_free_bytes = v.parse()?;
        }
        if let Some(b) = get("trust_forwarded_for") {
            cfg.trust_forwarded_for =
                matches!(b.to_lowercase().as_str(), "1" | "true" | "yes" | "on");
        }
        if let Some(v) = get("listen_mode") {
            cfg.listen_mode = u32::from_str_radix(v.trim_start_matches("0o"), 8)?;
            anyhow::ensure!(
                cfg.listen_mode & 0o600 == 0o600,
                "listen_mode must at least give the owner read and write (e.g. 660)"
            );
        }
        Ok(cfg)
    }
}
