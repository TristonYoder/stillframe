use std::{collections::HashMap, path::PathBuf};

use crate::{storage::S3Settings, BRAND_DEFAULT_PORT, BRAND_SLUG};

/// `1`, `true`, `yes`, `on` (any case); everything else false.
fn truthy(v: &str) -> bool {
    matches!(v.to_lowercase().as_str(), "1" | "true" | "yes" | "on")
}

/// S3 storage settings; nothing about storage is kept in the database.
#[derive(Clone)]
pub struct DefaultStorage {
    pub s3: S3Settings,
    pub secret: String,
}

impl std::fmt::Debug for DefaultStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DefaultStorage")
            .field("s3", &self.s3)
            .field("secret", &"<redacted>")
            .finish()
    }
}

/// The roles of a person who made a key or invitation but whose sign-in groups were never stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnknownGroups {
    /// Their keys and invitations keep the rights they were made with (the self-hosted default).
    Trust,
    /// No org role and no monitor role: space roles come only from their `space_members` rows.
    Empty,
}

impl UnknownGroups {
    pub fn parse(v: &str) -> Option<Self> {
        match v.trim().to_lowercase().as_str() {
            "trust" => Some(Self::Trust),
            "empty" => Some(Self::Empty),
            _ => None,
        }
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
    /// Sign-in groups whose members act as editor in every space.
    pub oidc_editor_groups: Vec<String>,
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
    /// The S3 storage every space uses (`<SLUG>_S3_*`).
    pub default_storage: Option<DefaultStorage>,
    /// Finer quota caps; default to `limits`; tests lower them.
    pub max_playlists_per_space: i64,
    pub max_playlist_folders_per_space: i64,
    pub max_schedule_entries_per_space: i64,
    pub max_media_per_person: i64,
    pub max_nodes_per_person: i64,
    /// Smallest upload part an export sends; tests lower it.
    pub export_min_part: u64,
    /// The smallest part of an uploaded copy.
    pub import_min_part: u64,
    /// Server-wide storage cap in bytes (`<SLUG>_MAX_STORAGE_BYTES`); None = no cap.
    pub max_storage_bytes: Option<i64>,
    /// How far past the cap a first import may go; uploads stay refused while over.
    pub import_max_bytes: Option<i64>,
    /// Open sockets per person, shared across sessions + keys; tests lower it.
    pub max_user_sockets: usize,
    /// Unix socket permission bits (`<SLUG>_LISTEN_MODE`, octal); default 666.
    pub listen_mode: u32,
    /// Trust last `X-Forwarded-For` hop (`<SLUG>_TRUST_FORWARDED_FOR`); only behind a controlled proxy.
    pub trust_forwarded_for: bool,
    /// `<SLUG>_UNKNOWN_GROUPS`: `trust` (default) or `empty`.
    pub unknown_groups: UnknownGroups,
    /// Honour the gateway's domain-joiner group. Off unless a hosting gateway signs the tokens.
    pub domain_members: bool,
    /// A device socket silent this long is dropped. Devices answer a ping every 20 seconds.
    pub device_idle: std::time::Duration,
    /// `<SLUG>_RECONCILE_BUCKET`: the daily job that removes objects nothing in the database owns.
    /// Off by default.
    pub reconcile_bucket: bool,
    /// `<SLUG>_TLS`: `auto` (true, the default) or `off`. TCP listener only.
    pub tls: bool,
    /// The operator's own PEM pair (`<SLUG>_TLS_CERT_FILE`, `<SLUG>_TLS_KEY_FILE`).
    pub tls_cert_file: Option<PathBuf>,
    pub tls_key_file: Option<PathBuf>,
    /// `<SLUG>_METRICS_LISTEN`: a second listener serving only `/metrics`, without sign-in.
    pub metrics_listen: Option<crate::metrics::Listen>,
    /// `<SLUG>_UPDATE_CHECK_URL`: where the newest app release is read; `off` never asks.
    pub update_check_url: Option<String>,
    /// `<SLUG>_MIN_APP_VERSION_{MACOS,IOS,TVOS}`, by platform.
    pub min_app_versions: HashMap<String, String>,
    /// `<SLUG>_TELEMETRY`: send the daily anonymous report. Off unless turned on.
    pub telemetry: bool,
    /// `<SLUG>_TELEMETRY_URL`.
    pub telemetry_url: String,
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
            oidc_editor_groups: vec![],
            oidc_token_type: "access_token".into(),
            bonjour: true,
            org_name: None,
            org_timezone: None,
            listen: None,
            default_storage: None,
            public_url: None,
            max_playlists_per_space: crate::limits::MAX_PLAYLISTS_PER_SPACE,
            max_playlist_folders_per_space: crate::limits::MAX_PLAYLIST_FOLDERS_PER_SPACE,
            max_schedule_entries_per_space: crate::limits::MAX_SCHEDULE_ENTRIES_PER_SPACE,
            max_media_per_person: crate::limits::MAX_MEDIA_PER_PERSON,
            max_nodes_per_person: crate::limits::MAX_NODES_PER_PERSON,
            export_min_part: crate::export::upload::MIN_PART,
            import_min_part: crate::import::MIN_PART,
            max_user_sockets: crate::limits::MAX_USER_SOCKETS,
            listen_mode: 0o666,
            trust_forwarded_for: false,
            unknown_groups: UnknownGroups::Trust,
            domain_members: false,
            device_idle: std::time::Duration::from_secs(45),
            reconcile_bucket: false,
            tls: true,
            tls_cert_file: None,
            tls_key_file: None,
            metrics_listen: None,
            update_check_url: None,
            min_app_versions: HashMap::new(),
            telemetry: false,
            telemetry_url: crate::telemetry::ENDPOINT.into(),
            max_storage_bytes: None,
            import_max_bytes: None,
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
        let list = |g: String| -> Vec<String> {
            g.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        };
        if let Some(g) = get("oidc_admin_groups") {
            cfg.oidc_admin_groups = list(g);
        }
        if let Some(g) = get("oidc_editor_groups") {
            cfg.oidc_editor_groups = list(g);
        }
        if let Some(t) = get("oidc_token_type") {
            anyhow::ensure!(
                t == "access_token" || t == "id_token",
                "invalid oidc_token_type"
            );
            cfg.oidc_token_type = t;
        }
        if let Some(b) = get("bonjour") {
            cfg.bonjour = truthy(&b);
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
            let path_style = get("s3_path_style").map(|b| truthy(&b)).unwrap_or(true);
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
        if let Some(b) = get("trust_forwarded_for") {
            cfg.trust_forwarded_for = truthy(&b);
        }
        if let Some(v) = get("listen_mode") {
            cfg.listen_mode = u32::from_str_radix(v.trim_start_matches("0o"), 8)?;
            anyhow::ensure!(
                cfg.listen_mode & 0o600 == 0o600,
                "listen_mode must at least give the owner read and write (e.g. 660)"
            );
        }
        if let Some(v) = get("domain_members") {
            cfg.domain_members = truthy(&v);
        }
        if let Some(v) = get("unknown_groups") {
            cfg.unknown_groups = UnknownGroups::parse(&v).ok_or_else(|| {
                anyhow::anyhow!("{prefix}_UNKNOWN_GROUPS must be trust or empty, not {v}")
            })?;
        }
        if let Some(v) = get("reconcile_bucket") {
            cfg.reconcile_bucket = truthy(&v);
        }
        if let Some(v) = get("tls") {
            cfg.tls = parse_tls(&v)
                .ok_or_else(|| anyhow::anyhow!("{prefix}_TLS must be auto or off, not {v}"))?;
        }
        if let Some(v) = get("metrics_listen") {
            cfg.metrics_listen = Some(crate::metrics::Listen::parse(&v)?);
        }
        cfg.update_check_url = parse_update_check(get("update_check_url").as_deref())?;
        for platform in ["macos", "ios", "tvos"] {
            if let Some(v) = get(&format!("min_app_version_{platform}")) {
                anyhow::ensure!(
                    crate::updates::Version::parse(&v).is_some(),
                    "min_app_version_{platform} must be a version like 1.2.0, not {v}"
                );
                cfg.min_app_versions.insert(platform.into(), v);
            }
        }
        if let Some(v) = get("telemetry") {
            cfg.telemetry = truthy(&v);
        }
        if let Some(v) = get("telemetry_url") {
            anyhow::ensure!(
                v.starts_with("https://") || v.starts_with("http://127.0.0.1"),
                "telemetry_url must be https"
            );
            cfg.telemetry_url = v;
        }
        cfg.tls_cert_file = get("tls_cert_file").map(PathBuf::from);
        cfg.tls_key_file = get("tls_key_file").map(PathBuf::from);
        if let Some(v) = get("import_max_bytes") {
            let v: i64 = v.parse()?;
            anyhow::ensure!(v > 0, "import_max_bytes must be positive if set");
            cfg.import_max_bytes = Some(v);
        }
        if let Some(v) = get("max_storage_bytes") {
            let v: i64 = v.parse()?;
            anyhow::ensure!(v > 0, "max_storage_bytes must be positive if set");
            cfg.max_storage_bytes = Some(v);
        }
        Ok(cfg)
    }
}

fn parse_update_check(v: Option<&str>) -> anyhow::Result<Option<String>> {
    match v.map(str::trim) {
        None => Ok(Some(crate::updates::DEFAULT_CHECK_URL.into())),
        Some(v) if v.eq_ignore_ascii_case("off") => Ok(None),
        Some(v) => {
            anyhow::ensure!(
                v.starts_with("https://") || v.starts_with("http://127.0.0.1"),
                "update_check_url must be https or off"
            );
            Ok(Some(v.into()))
        }
    }
}

fn parse_tls(v: &str) -> Option<bool> {
    match v.trim().to_lowercase().as_str() {
        "auto" => Some(true),
        "off" => Some(false),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{parse_tls, parse_update_check, UnknownGroups};

    #[test]
    fn the_update_check_is_public_by_default_and_can_be_off() {
        let url = |v| parse_update_check(v).unwrap();
        assert_eq!(
            url(None).as_deref(),
            Some(crate::updates::DEFAULT_CHECK_URL)
        );
        assert_eq!(url(Some(" OFF ")), None);
        assert!(url(Some("https://mirror.example/latest.json")).is_some());
        assert!(parse_update_check(Some("http://example.com/x")).is_err());
    }

    #[test]
    fn tls_takes_auto_or_off_only() {
        assert_eq!(parse_tls("auto"), Some(true));
        assert_eq!(parse_tls(" OFF "), Some(false));
        assert_eq!(parse_tls("false"), None);
    }

    #[test]
    fn unknown_groups_takes_trust_or_empty_only() {
        assert_eq!(UnknownGroups::parse("trust"), Some(UnknownGroups::Trust));
        assert_eq!(UnknownGroups::parse(" Empty "), Some(UnknownGroups::Empty));
        assert_eq!(UnknownGroups::parse("none"), None);
    }
}
