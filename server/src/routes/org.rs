//! The server's single organization: org listing for the apps, and the org settings.

use axum::{
    extract::{Path, State},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    auth::{OrgRole, Principal, Unscoped},
    error::{ApiError, ApiJson, ApiResult},
    library, schedule,
    state::AppState,
};

/// The themes an org may pick, by id. Every space shows the org's theme.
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
        format!("theme must be one of {}", THEMES.join(", ")),
    )
    .with("themes", THEMES))
}

/// The theme of an org that has not picked one.
pub const DEFAULT_THEME: &str = "gaff";

/// The unscoped org list. It ignores `X-Organization` because this server has one org.
pub async fn mine(State(s): State<AppState>, Unscoped(p): Unscoped) -> ApiResult<Json<Value>> {
    if p.is_device() {
        return Err(ApiError::forbidden());
    }
    let space_count = if p.org_role.is_some() {
        let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM spaces")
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
    if let Some(sha) = s.org_image() {
        organization["image_sha256"] = json!(sha);
    }
    Ok(Json(json!({
        "organizations": [organization],
        "can_create": false,
        "invites": [],
    })))
}

pub async fn create(Unscoped(_): Unscoped) -> ApiError {
    ApiError::not_supported("this server hosts a single organization")
        .because("single_organization")
}

pub async fn accept_invite(Unscoped(_): Unscoped, Path(_id): Path<String>) -> ApiError {
    ApiError::not_found()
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
    if let Some(sha) = s.org_image() {
        settings["image_sha256"] = json!(sha);
    }
    let (light, dark) = s.org_logos();
    if let Some(sha) = light {
        settings["logo_light_sha256"] = json!(sha);
    }
    if let Some(sha) = dark {
        settings["logo_dark_sha256"] = json!(sha);
    }
    settings["guest_remote_enabled"] = json!(s.org_guest_remote_enabled());
    settings["guest_remote_duration_minutes"] = json!(s.org_guest_remote_duration_minutes());
    settings
}

pub async fn get_settings(State(s): State<AppState>, p: Principal) -> ApiResult<Json<Value>> {
    if p.is_device() {
        return Err(ApiError::forbidden());
    }
    Ok(Json(settings_json(&s)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsPatch {
    org_name: Option<String>,
    timezone: Option<String>,
    /// A bucket blob to show as the org's picture; empty removes it.
    image_sha256: Option<String>,
    /// One of `THEMES`.
    theme: Option<String>,
    /// Bucket blobs: a transparent PNG shown on dark themes and one shown on light themes (at most 4096 px and 1 MiB, scaled to fit when shown;
    /// clients check the PNG and its size). Empty removes that side.
    logo_light_sha256: Option<String>,
    logo_dark_sha256: Option<String>,
    /// Guest remote links (screen-scoped, expiring).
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
        return Err(ApiError::bad_request("org_name must not be empty").because("org_name_empty"));
    }
    if name.is_some() && s.cfg.org_name.is_some() {
        return Err(ApiError::conflict(
            "setting_locked",
            "org_name is set by an environment variable",
        )
        .because("org_name"));
    }
    if let Some(t) = &timezone {
        if s.cfg.org_timezone.is_some() {
            return Err(ApiError::conflict(
                "setting_locked",
                "timezone is set by an environment variable",
            )
            .because("timezone"));
        }
        if schedule::parse_tz(t).is_none() {
            return Err(ApiError::unprocessable(
                "invalid_timezone",
                "timezone must be an IANA zone name",
            ));
        }
    }

    let image = input.image_sha256;
    if let Some(sha) = image.as_deref().filter(|sha| !sha.is_empty()) {
        if !crate::util::is_sha256(sha) {
            return Err(
                ApiError::bad_request("image_sha256 must be 64 lowercase hex characters")
                    .because("sha256_invalid"),
            );
        }
        if !library::bucket_blob_valid(&s, sha).await? {
            return Err(
                ApiError::unprocessable("blob_missing", "upload the image blob first")
                    .because("image"),
            );
        }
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
    ];
    for (_, field, sha) in &logos {
        if let Some(sha) = sha.as_deref().filter(|sha| !sha.is_empty()) {
            library::check_logo(&s, sha, field).await?;
        }
    }

    let _settings = s.settings_write.lock().await;
    let before_image = s.org_image();
    let before_logos = s.org_logos();
    let before_theme = s.org_theme();
    let before_tz = s.org_tz();
    let before_name = s.org_name();
    let mut tx = s.db.begin().await?;
    for (key, value) in [
        ("org_name", &name),
        ("org_timezone", &timezone),
        ("org_theme", &theme),
    ] {
        if let Some(v) = value {
            sqlx::query("INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = ?2")
                .bind(key)
                .bind(v)
                .execute(&mut *tx)
                .await?;
        }
    }
    if let Some(sha) = &image {
        if sha.is_empty() {
            sqlx::query("DELETE FROM settings WHERE key = 'org_image'")
                .execute(&mut *tx)
                .await?;
        } else {
            sqlx::query("INSERT INTO settings (key, value) VALUES ('org_image', ?1) ON CONFLICT(key) DO UPDATE SET value = ?1")
                .bind(sha)
                .execute(&mut *tx)
                .await?;
        }
    }
    for (key, _, sha) in &logos {
        match sha.as_deref() {
            None => {}
            Some("") => {
                sqlx::query("DELETE FROM settings WHERE key = ?")
                    .bind(key)
                    .execute(&mut *tx)
                    .await?;
            }
            Some(sha) => {
                sqlx::query("INSERT INTO settings (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = ?2")
                    .bind(key)
                    .bind(sha)
                    .execute(&mut *tx)
                    .await?;
            }
        }
    }
    if let Some(v) = input.guest_remote_enabled {
        sqlx::query("INSERT INTO settings (key, value) VALUES ('guest_remote_enabled', ?1) ON CONFLICT(key) DO UPDATE SET value = ?1")
            .bind(if v { "true" } else { "false" })
            .execute(&mut *tx)
            .await?;
    }
    if let Some(v) = input.guest_remote_duration_minutes {
        if !(5..=60 * 24 * 30).contains(&v) {
            return Err(ApiError::unprocessable(
                "invalid_duration",
                "guest_remote_duration_minutes must be between 5 and 43200",
            ));
        }
        sqlx::query("INSERT INTO settings (key, value) VALUES ('guest_remote_duration_minutes', ?1) ON CONFLICT(key) DO UPDATE SET value = ?1")
            .bind(v.to_string())
            .execute(&mut *tx)
            .await?;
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
                _ => org.logo_dark = sha,
            }
        }
        if name.is_some() {
            org.name = name;
        }
        if timezone.is_some() {
            org.timezone = timezone;
        }
        if let Some(sha) = &image {
            org.image = Some(sha.clone()).filter(|sha| !sha.is_empty());
        }
    }
    if let Some(old) = before_image.filter(|old| s.org_image().as_ref() != Some(old)) {
        library::gc_blob(&s, &old).await?;
    }
    let after_logos = s.org_logos();
    for old in [before_logos.0.clone(), before_logos.1.clone()]
        .into_iter()
        .flatten()
    {
        if after_logos.0.as_ref() != Some(&old) && after_logos.1.as_ref() != Some(&old) {
            library::gc_blob(&s, &old).await?;
        }
    }
    if s.org_tz() != before_tz
        || s.org_name() != before_name
        || s.org_theme() != before_theme
        || after_logos != before_logos
    {
        // Devices read the name, theme and logos from the manifest.
        schedule::notify_all(&s).await;
    }
    Ok(Json(settings_json(&s)))
}
