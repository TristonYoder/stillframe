//! The organization's brand: colors, fonts and extra logos. People read it; admins write it.

use std::collections::{BTreeMap, HashSet};

use axum::{
    body::Body,
    extract::{Path, State},
    http::{header, HeaderMap, StatusCode},
    Json,
};
use serde::{Deserialize, Serialize};

use crate::{
    auth::Principal,
    canvas,
    error::{ApiError, ApiJson, ApiResult},
    library,
    routes::blobs,
    settings,
    state::AppState,
};

const KEY: &str = "org_brand";
const MAX_COLORS: usize = 24;
const MAX_FONTS: usize = 16;
const MAX_LOGOS: usize = 16;

#[derive(Serialize, Deserialize, Default)]
pub struct Brand {
    /// Goes up with every save.
    #[serde(default)]
    pub version: i64,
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
    /// The version this change was made from. Needed to remove a logo.
    version: Option<i64>,
    colors: Option<BTreeMap<String, String>>,
    fonts: Option<Vec<Font>>,
    logos: Option<Vec<Logo>>,
}

async fn load(s: &AppState) -> ApiResult<Brand> {
    let stored = settings::get(&s.db, KEY).await?;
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

/// Limits on the colors, fonts and logos themselves.
pub fn check_values(brand: &Brand) -> ApiResult<()> {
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
    Ok(())
}

async fn check(s: &AppState, brand: &Brand) -> ApiResult<()> {
    check_values(brand)?;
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
    // A stale client must not undo another's change, or drop a logo it never saw.
    let removes = input
        .logos
        .as_ref()
        .is_some_and(|next| before.iter().any(|b| !next.iter().any(|l| l.sha256 == *b)));
    if input.version.map_or(removes, |v| v != brand.version) {
        return Err(ApiError::conflict(
            "conflict",
            "The brand changed since you opened it. Try your change again.",
        )
        .because("brand_version"));
    }
    brand.version += 1;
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
    settings::set(&mut tx, KEY, &serde_json::to_string(&brand)?).await?;
    tx.commit().await?;
    for old in before {
        library::remove_unreferenced_bucket_blob(&s, &old).await?;
    }
    Ok(Json(brand))
}

/// Stores a brand logo sent as the request body, in the organization's storage.
pub async fn upload_logo(
    State(s): State<AppState>,
    p: Principal,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<Json<serde_json::Value>> {
    blobs::require_picture_admin(&p)?;
    let declared = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let bytes = axum::body::to_bytes(body, library::LOGO_MAX_BYTES as usize)
        .await
        .map_err(|_| {
            ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "logo_too_large",
                "The logo is over 1 MiB. Pick a smaller image.",
            )
            .with("max_bytes", library::LOGO_MAX_BYTES)
        })?;
    // The bytes decide the type; SVG and anything else that can carry script is refused.
    let kind = if bytes.starts_with(canvas::PNG_SIGNATURE) {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else {
        None
    };
    if kind != Some(declared) {
        return Err(ApiError::unprocessable(
            "invalid_brand",
            "A logo must be a PNG or JPEG image.",
        )
        .because("logo_type"));
    }
    let sha = library::store_org_blob(&s, &p, bytes.to_vec()).await?;
    Ok(Json(serde_json::json!({ "sha256": sha })))
}

/// A logo or icon's bytes, for a page that may only load from this server: the web console.
pub async fn logo(
    State(s): State<AppState>,
    p: Principal,
    Path(sha): Path<String>,
) -> ApiResult<([(header::HeaderName, &'static str); 1], Vec<u8>)> {
    let missing = || ApiError::missing(crate::error::missing::LOGO);
    if !library::logo_readable(&s, &p, &sha).await? {
        return Err(missing());
    }
    let bytes = s
        .storage()?
        .get_small(
            &library::bucket_blob_key(&sha),
            library::LOGO_MAX_BYTES as usize,
        )
        .await?
        .ok_or_else(missing)?;
    let kind = if bytes.starts_with(canvas::PNG_SIGNATURE) {
        "image/png"
    } else {
        "image/jpeg"
    };
    Ok(([(header::CONTENT_TYPE, kind)], bytes))
}
