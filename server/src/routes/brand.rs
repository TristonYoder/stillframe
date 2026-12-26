//! The organization's brand: colors, fonts and extra logos. People read it; admins write it.

use std::collections::{BTreeMap, HashSet};

use axum::{extract::State, Json};
use serde::{Deserialize, Serialize};

use crate::{
    auth::Principal,
    error::{ApiError, ApiJson, ApiResult},
    library,
    state::AppState,
};

const MAX_COLORS: usize = 24;
const MAX_FONTS: usize = 16;
const MAX_LOGOS: usize = 16;

#[derive(Serialize, Deserialize, Default)]
pub struct Brand {
    /// Name to `#RRGGBB`.
    #[serde(default)]
    pub colors: BTreeMap<String, String>,
    #[serde(default)]
    pub fonts: Vec<Font>,
    #[serde(default)]
    pub logos: Vec<Logo>,
}

#[derive(Serialize, Deserialize)]
pub struct Font {
    /// What it is for, such as `headline`.
    pub role: String,
    pub family: String,
}

/// An extra logo: a bucket blob, like the organization's own logos.
#[derive(Serialize, Deserialize)]
pub struct Logo {
    pub name: String,
    pub sha256: String,
}

/// A part left out keeps what is stored.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BrandInput {
    colors: Option<BTreeMap<String, String>>,
    fonts: Option<Vec<Font>>,
    logos: Option<Vec<Logo>>,
}

async fn load(s: &AppState) -> ApiResult<Brand> {
    let stored: Option<String> =
        sqlx::query_scalar("SELECT value FROM settings WHERE key = 'org_brand'")
            .fetch_optional(&s.db)
            .await?;
    Ok(match stored {
        Some(v) => serde_json::from_str(&v)?,
        None => Brand::default(),
    })
}

pub async fn get(State(s): State<AppState>, p: Principal) -> ApiResult<Json<Brand>> {
    super::assignments::require_user(&p)?;
    Ok(Json(load(&s).await?))
}

fn invalid(reason: &'static str, message: &str) -> ApiError {
    ApiError::unprocessable("invalid_brand", message).because(reason)
}

fn short(text: &str, max: usize) -> bool {
    !text.trim().is_empty() && text.chars().count() <= max
}

async fn check(s: &AppState, brand: &Brand) -> ApiResult<()> {
    let color = |c: &str| {
        c.strip_prefix('#')
            .is_some_and(|h| h.len() == 6 && h.bytes().all(|b| b.is_ascii_hexdigit()))
    };
    if brand.colors.len() > MAX_COLORS
        || brand
            .colors
            .iter()
            .any(|(name, c)| !short(name, 32) || !color(c))
    {
        return Err(invalid(
            "brand_color",
            "Each brand color needs a name and a value like #1A2B3C.",
        ));
    }
    if brand.fonts.len() > MAX_FONTS
        || brand
            .fonts
            .iter()
            .any(|f| !short(&f.role, 32) || !short(&f.family, 128))
    {
        return Err(invalid(
            "brand_font",
            "Each brand font needs a use and a name.",
        ));
    }
    let mut seen = HashSet::new();
    if brand.logos.len() > MAX_LOGOS
        || brand
            .logos
            .iter()
            .any(|l| !short(&l.name, 64) || !seen.insert(&l.sha256))
    {
        return Err(invalid(
            "brand_logo",
            "Each brand logo needs its own image and a name.",
        ));
    }
    for logo in &brand.logos {
        library::check_logo(s, &logo.sha256, "logos").await?;
    }
    Ok(())
}

pub async fn put(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<BrandInput>,
) -> ApiResult<Json<Brand>> {
    p.require_admin()?;
    let _settings = s.settings_write.lock().await;
    let mut brand = load(&s).await?;
    let before: Vec<String> = brand.logos.iter().map(|l| l.sha256.clone()).collect();
    if let Some(colors) = input.colors {
        brand.colors = colors;
    }
    if let Some(fonts) = input.fonts {
        brand.fonts = fonts;
    }
    if let Some(logos) = input.logos {
        brand.logos = logos;
    }
    check(&s, &brand).await?;
    let mut tx = crate::auth::begin_org_admin(&s, &p).await?;
    sqlx::query(
        "INSERT INTO settings (key, value) VALUES ('org_brand', ?1)
         ON CONFLICT(key) DO UPDATE SET value = ?1",
    )
    .bind(serde_json::to_string(&brand)?)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    for old in before {
        library::remove_unreferenced_bucket_blob(&s, &old).await?;
    }
    Ok(Json(brand))
}
