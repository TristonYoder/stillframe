//! The server's single organization. Org listing and settings for the apps.

use axum::{
    extract::{Path, State},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    auth::{OrgRole, Principal, Unscoped},
    error::{ApiError, ApiJson, ApiResult},
    library, schedule, settings,
    state::AppState,
};

/// Themes an org may pick, by id. Every space shows the org's theme.
pub const THEMES: [&str; 11] = [
    "gaff",
    "aurora",
    "contour",
    "contour-bands",
    "daylight-paper",
    "daylight-sun",
    "playful-pastel",
    "paper-light",
    "cool-white",
    "charcoal",
    "warm-dark",
];

/// 422 `invalid_theme` for anything but one of the theme ids.
pub fn check_theme(theme: &str) -> Result<(), ApiError> {
    if THEMES.contains(&theme) {
        return Ok(());
    }
    Err(ApiError::unprocessable(
        "invalid_theme",
        format!(
            "That theme is not available. Pick one of {}.",
            THEMES.join(", ")
        ),
    )
    .with("themes", THEMES))
}

/// Theme for an org that hasn't picked one.
pub const DEFAULT_THEME: &str = "gaff";

/// Unscoped org list. `X-Organization` is ignored because this server has one org.
pub async fn mine(State(s): State<AppState>, Unscoped(p): Unscoped) -> ApiResult<Json<Value>> {
    if p.is_device() {
        return Err(ApiError::forbidden());
    }
    let space_count = if p.org_role.is_some() {
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM spaces")
            .fetch_one(&s.db)
            .await?;
        n as usize
    } else {
        p.memberships.len()
    };
    let mut organization = json!({
        "id": s.org_id(),
        "name": s.org_name(),
        "space_count": space_count,
        "role": match p.org_role {
            Some(OrgRole::Admin) => "admin",
            Some(OrgRole::Editor) => "editor",
            None => "member",
        },
    });
    let (light, dark) = s.org_logos();
    if let Some(sha) = light {
        organization["logo_light_sha256"] = json!(sha);
    }
    if let Some(sha) = dark {
        organization["logo_dark_sha256"] = json!(sha);
    }
    let (light, dark) = s.org_icons();
    if let Some(sha) = light {
        organization["icon_light_sha256"] = json!(sha);
    }
    if let Some(sha) = dark {
        organization["icon_dark_sha256"] = json!(sha);
    }
    Ok(Json(json!({
        "organizations": [organization],
        "can_create": false,
        "invites": [],
    })))
}

pub async fn create(Unscoped(_): Unscoped) -> ApiError {
    ApiError::not_supported("This server has one organization. Use the existing one.")
        .because("single_organization")
}

/// Org members, invites, storage, billing, the gateway's audit log, and leaving or deleting an
/// organization or account belong to a hosting gateway.
pub async fn hosted_only(Unscoped(_): Unscoped) -> ApiError {
    ApiError::not_supported(
        "This is set by the server's configuration or your sign-in provider. Change it there.",
    )
    .because("hosted_only")
}

pub async fn accept_invite(Unscoped(_): Unscoped, Path(_id): Path<String>) -> ApiError {
    ApiError::missing(crate::error::missing::INVITE)
}

fn settings_json(s: &AppState) -> Value {
    let mut locked = vec![];
    if s.cfg.org_name.is_some() {
        locked.push("org_name");
    }
    if s.cfg.org_timezone.is_some() {
        locked.push("timezone");
    }
    let mut settings = json!({
        "organization_id": s.org_id(),
        "org_name": s.org_name(),
        "timezone": s.org_tz().name(),
        "locked": locked,
        "configured": s.org_configured(),
        "storage_configured": s.cfg.default_storage.is_some(),
        "theme": s.org_theme(),
    });
    let (light, dark) = s.org_logos();
    if let Some(sha) = light {
        settings["logo_light_sha256"] = json!(sha);
    }
    if let Some(sha) = dark {
        settings["logo_dark_sha256"] = json!(sha);
    }
    let (light, dark) = s.org_icons();
    if let Some(sha) = light {
        settings["icon_light_sha256"] = json!(sha);
    }
    if let Some(sha) = dark {
        settings["icon_dark_sha256"] = json!(sha);
    }
    settings["guest_remote_enabled"] = json!(s.org_guest_remote_enabled());
    settings["guest_remote_duration_minutes"] = json!(s.org_guest_remote_duration_minutes());
    settings
}

pub async fn get_settings(State(s): State<AppState>, p: Principal) -> ApiResult<Json<Value>> {
    if p.is_device() {
        return Err(ApiError::forbidden());
    }
    let mut settings = settings_json(&s);
    settings["storage"] = json!({
        "limit_bytes": s.cfg.max_storage_bytes,
        "used_bytes": library::server_used_bytes(&s, None).await?,
    });
    Ok(Json(settings))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsPatch {
    org_name: Option<String>,
    timezone: Option<String>,
    /// One of `THEMES`.
    theme: Option<String>,
    /// Bucket blobs: transparent PNGs, one per theme, max 4096 px and 1 MiB. Empty removes.
    logo_light_sha256: Option<String>,
    logo_dark_sha256: Option<String>,
    icon_light_sha256: Option<String>,
    icon_dark_sha256: Option<String>,
    /// Guest remote links for one screen, with an expiry.
    guest_remote_enabled: Option<bool>,
    guest_remote_duration_minutes: Option<i64>,
}

pub async fn patch_settings(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<SettingsPatch>,
) -> ApiResult<Json<Value>> {
    p.require_admin()?;
    let name = input.org_name.map(|n| n.trim().to_string());
    let timezone = input.timezone.map(|t| t.trim().to_string());
    if name.as_deref() == Some("") {
        return Err(
            ApiError::bad_request("Your organization needs a name. Enter one.")
                .because("org_name_empty"),
        );
    }
    if name.is_some() && s.cfg.org_name.is_some() {
        return Err(ApiError::conflict(
            "setting_locked",
            "The organization name is set in the server configuration. Change it there.",
        )
        .because("org_name"));
    }
    if let Some(t) = &timezone {
        if s.cfg.org_timezone.is_some() {
            return Err(ApiError::conflict(
                "setting_locked",
                "The time zone is set in the server configuration. Change it there.",
            )
            .because("timezone"));
        }
        schedule::check_timezone(t)?;
    }

    let theme = input.theme.map(|t| t.trim().to_string());
    if let Some(t) = &theme {
        check_theme(t)?;
    }
    let logos = [
        (
            "org_logo_light",
            "logo_light_sha256",
            input.logo_light_sha256,
        ),
        ("org_logo_dark", "logo_dark_sha256", input.logo_dark_sha256),
        (
            "org_icon_light",
            "icon_light_sha256",
            input.icon_light_sha256,
        ),
        ("org_icon_dark", "icon_dark_sha256", input.icon_dark_sha256),
    ];
    for (_, field, sha) in &logos {
        if let Some(sha) = sha.as_deref().filter(|sha| !sha.is_empty()) {
            library::check_logo(&s, sha, field).await?;
        }
    }

    let _settings = s.settings_write.lock().await;
    let before_logos = s.org_logos();
    let before_icons = s.org_icons();
    let before_theme = s.org_theme();
    let before_tz = s.org_tz();
    let before_name = s.org_name();
    let mut tx = crate::auth::begin_org_admin(&s, &p).await?;
    for (key, value) in [
        ("org_name", &name),
        ("org_timezone", &timezone),
        ("org_theme", &theme),
    ] {
        if let Some(v) = value {
            settings::set(&mut tx, key, v).await?;
        }
    }
    for (key, _, sha) in &logos {
        match sha.as_deref() {
            None => {}
            Some("") => {
                settings::delete(&mut tx, key).await?;
            }
            Some(sha) => {
                settings::set(&mut tx, key, sha).await?;
            }
        }
    }
    if let Some(v) = input.guest_remote_enabled {
        settings::set(
            &mut tx,
            "guest_remote_enabled",
            if v { "true" } else { "false" },
        )
        .await?;
    }
    if let Some(v) = input.guest_remote_duration_minutes {
        crate::util::check_guest_remote_duration(v)?;
        settings::set(&mut tx, "guest_remote_duration_minutes", &v.to_string()).await?;
    }
    tx.commit().await?;
    {
        let mut org = s.org.lock();
        if let Some(v) = input.guest_remote_enabled {
            org.guest_remote_enabled = Some(v);
        }
        if let Some(v) = input.guest_remote_duration_minutes {
            org.guest_remote_duration_minutes = Some(v);
        }
        if theme.is_some() {
            org.theme = theme;
        }
        for (key, _, sha) in &logos {
            let Some(sha) = sha else { continue };
            let sha = Some(sha.clone()).filter(|sha| !sha.is_empty());
            match *key {
                "org_logo_light" => org.logo_light = sha,
                "org_logo_dark" => org.logo_dark = sha,
                "org_icon_light" => org.icon_light = sha,
                _ => org.icon_dark = sha,
            }
        }
        if name.is_some() {
            org.name = name;
        }
        if timezone.is_some() {
            org.timezone = timezone;
        }
    }
    let after_logos = s.org_logos();
    // Each is removed only if nothing else names it.
    for old in [
        before_logos.0.clone(),
        before_logos.1.clone(),
        before_icons.0,
        before_icons.1,
    ]
    .into_iter()
    .flatten()
    {
        library::remove_unreferenced_bucket_blob(&s, &old).await?;
    }
    if s.org_tz() != before_tz
        || s.org_name() != before_name
        || s.org_theme() != before_theme
        || after_logos != before_logos
    {
        // Devices read the name, theme, and logos from the manifest.
        schedule::notify_all(&s).await;
    }
    Ok(Json(settings_json(&s)))
}
