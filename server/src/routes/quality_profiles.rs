//! Admin-defined quality profiles for import.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sqlx::FromRow;

use crate::{
    auth::Principal,
    error::{ApiError, ApiJson, ApiResult},
    state::AppState,
    util::{clean_name, new_id, now},
};

#[derive(FromRow, Clone)]
pub struct QualityProfileRow {
    pub id: String,
    pub name: String,
    pub max_long_edge: Option<i64>,
    pub video_bitrate_bps: i64,
    pub codec: String,
    pub reencode_within_limits: i64,
    pub is_default: i64,
    pub keep_original: i64,
    pub created_at: String,
    pub updated_at: String,
}

pub const COLUMNS: &str = "id, name, max_long_edge, video_bitrate_bps, codec, reencode_within_limits, is_default, keep_original, created_at, updated_at";

pub fn to_json(row: &QualityProfileRow) -> Value {
    json!({
        "id": row.id,
        "name": row.name,
        "max_long_edge": row.max_long_edge,
        "video_bitrate_bps": row.video_bitrate_bps,
        "codec": row.codec,
        "reencode_within_limits": row.reencode_within_limits != 0,
        "is_default": row.is_default != 0,
        "keep_original": row.keep_original != 0,
        "created_at": row.created_at,
        "updated_at": row.updated_at,
    })
}

pub async fn fetch(state: &AppState, id: &str) -> ApiResult<QualityProfileRow> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM quality_profiles WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(&state.db)
    .await?
    .ok_or_else(|| ApiError::missing(crate::error::missing::PROFILE))
}

pub async fn default_id(state: &AppState) -> ApiResult<Option<String>> {
    let id: Option<String> =
        sqlx::query_scalar("SELECT id FROM quality_profiles WHERE is_default = 1")
            .fetch_optional(&state.db)
            .await?;
    Ok(id)
}

fn check_name(name: &str) -> ApiResult<String> {
    let name = clean_name(name)?;
    let len = name.chars().count();
    if !(1..=60).contains(&len) {
        return Err(ApiError::bad_request(
            "The name must be 1 to 60 characters. Change it and save.",
        )
        .because("name_length"));
    }
    Ok(name)
}

fn check_max_long_edge(v: Option<i64>) -> ApiResult<()> {
    if let Some(n) = v {
        if !(240..=7680).contains(&n) {
            return Err(ApiError::bad_request(
                "The longest side must be empty or 240 to 7680 pixels. Change it and save.",
            )
            .because("max_long_edge_invalid"));
        }
    }
    Ok(())
}

fn check_bitrate(v: i64) -> ApiResult<()> {
    if !(500_000..=200_000_000).contains(&v) {
        return Err(
            ApiError::bad_request("Bitrate must be 0.5 to 200 Mbps. Change it and save.")
                .because("video_bitrate_bps_invalid"),
        );
    }
    Ok(())
}

fn check_codec(codec: &str) -> ApiResult<String> {
    let c = codec.trim().to_lowercase();
    if c != "hevc" && c != "h264" {
        return Err(
            ApiError::bad_request("Pick HEVC or H.264 as the codec.").because("codec_invalid")
        );
    }
    Ok(c)
}

fn builtin() -> ApiError {
    ApiError::conflict(
        "builtin_profile",
        "Keep original is built in. It can be chosen, but not changed or deleted.",
    )
    .because("builtin_profile")
}

pub async fn list(State(s): State<AppState>, p: Principal) -> ApiResult<Json<Vec<Value>>> {
    super::assignments::require_user(&p)?;
    let rows: Vec<QualityProfileRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM quality_profiles ORDER BY is_default DESC, name COLLATE NOCASE"
    )))
    .fetch_all(&s.db)
    .await?;
    Ok(Json(rows.iter().map(to_json).collect()))
}

#[derive(Deserialize)]
pub struct ProfileInput {
    name: String,
    max_long_edge: Option<i64>,
    video_bitrate_bps: i64,
    codec: String,
    #[serde(default)]
    reencode_within_limits: bool,
    #[serde(default)]
    is_default: bool,
}

pub async fn create(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<ProfileInput>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    p.require_admin()?;
    let name = check_name(&input.name)?;
    check_max_long_edge(input.max_long_edge)?;
    check_bitrate(input.video_bitrate_bps)?;
    let codec = check_codec(&input.codec)?;
    let id = new_id();
    let ts = now();
    let mut tx = crate::auth::begin_org_admin(&s, &p).await?;
    if input.is_default {
        sqlx::query(
            "UPDATE quality_profiles SET is_default = 0, updated_at = ? WHERE is_default = 1",
        )
        .bind(&ts)
        .execute(&mut *tx)
        .await?;
    }
    let res = sqlx::query(
        "INSERT INTO quality_profiles (id, name, max_long_edge, video_bitrate_bps, codec, reencode_within_limits, is_default, created_at, updated_at)
         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&name)
    .bind(input.max_long_edge)
    .bind(input.video_bitrate_bps)
    .bind(&codec)
    .bind(input.reencode_within_limits as i64)
    .bind(input.is_default as i64)
    .bind(&ts)
    .bind(&ts)
    .execute(&mut *tx)
    .await;
    if let Err(e) = res {
        if let sqlx::Error::Database(db) = &e {
            if db.is_unique_violation() {
                return Err(ApiError::conflict(
                    "name_taken",
                    "A quality profile with that name already exists. Use a different name.",
                )
                .because("name_taken"));
            }
        }
        return Err(e.into());
    }
    // Keep the invariant: there must always be one default.
    ensure_default_exists(&mut tx).await?;
    tx.commit().await?;
    let row = fetch(&s, &id).await?;
    Ok((StatusCode::CREATED, Json(to_json(&row))))
}

#[derive(Deserialize)]
pub struct ProfilePatch {
    name: Option<String>,
    #[serde(default, deserialize_with = "crate::models::double_option")]
    max_long_edge: Option<Option<i64>>,
    video_bitrate_bps: Option<i64>,
    codec: Option<String>,
    reencode_within_limits: Option<bool>,
    is_default: Option<bool>,
}

pub async fn patch(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<ProfilePatch>,
) -> ApiResult<Json<Value>> {
    p.require_admin()?;
    let cur = fetch(&s, &id).await?;
    let changes_settings = input.name.is_some()
        || input.max_long_edge.is_some()
        || input.video_bitrate_bps.is_some()
        || input.codec.is_some()
        || input.reencode_within_limits.is_some();
    if cur.keep_original != 0 && changes_settings {
        return Err(builtin());
    }
    let name = match &input.name {
        Some(n) => check_name(n)?,
        None => cur.name.clone(),
    };
    let max_long_edge = match input.max_long_edge {
        Some(v) => v,
        None => cur.max_long_edge,
    };
    check_max_long_edge(max_long_edge)?;
    let bitrate = input.video_bitrate_bps.unwrap_or(cur.video_bitrate_bps);
    check_bitrate(bitrate)?;
    let codec = match &input.codec {
        Some(c) => check_codec(c)?,
        None => cur.codec.clone(),
    };
    let reencode = input
        .reencode_within_limits
        .unwrap_or(cur.reencode_within_limits != 0);
    let is_default = input.is_default.unwrap_or(cur.is_default != 0);
    let ts = now();
    let mut tx = crate::auth::begin_org_admin(&s, &p).await?;
    if is_default && cur.is_default == 0 {
        sqlx::query(
            "UPDATE quality_profiles SET is_default = 0, updated_at = ? WHERE is_default = 1",
        )
        .bind(&ts)
        .execute(&mut *tx)
        .await?;
    }
    let res = sqlx::query(
        "UPDATE quality_profiles SET name = ?, max_long_edge = ?, video_bitrate_bps = ?, codec = ?,
         reencode_within_limits = ?, is_default = ?, updated_at = ? WHERE id = ?",
    )
    .bind(&name)
    .bind(max_long_edge)
    .bind(bitrate)
    .bind(&codec)
    .bind(reencode as i64)
    .bind(is_default as i64)
    .bind(&ts)
    .bind(&id)
    .execute(&mut *tx)
    .await;
    if let Err(e) = res {
        if let sqlx::Error::Database(db) = &e {
            if db.is_unique_violation() {
                return Err(ApiError::conflict(
                    "name_taken",
                    "A quality profile with that name already exists. Use a different name.",
                )
                .because("name_taken"));
            }
        }
        return Err(e.into());
    }
    // If caller unset default on the only default, keep invariant.
    ensure_default_exists(&mut tx).await?;
    tx.commit().await?;
    let row = fetch(&s, &id).await?;
    Ok(Json(to_json(&row)))
}

async fn ensure_default_exists(tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>) -> ApiResult<()> {
    let has: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM quality_profiles WHERE is_default = 1)")
            .fetch_one(&mut **tx)
            .await?;
    if !has {
        return Err(ApiError::conflict(
            "default_required",
            "One quality profile must be the default. Make another the default first.",
        )
        .because("default_required"));
    }
    Ok(())
}

pub async fn delete(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    p.require_admin()?;
    let cur = fetch(&s, &id).await?;
    if cur.keep_original != 0 {
        return Err(builtin());
    }
    if cur.is_default != 0 {
        return Err(ApiError::conflict(
            "default_profile",
            "You can't delete the default quality profile. Make another the default first.",
        )
        .because("default_profile"));
    }
    let used: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM spaces WHERE quality_profile_id = ?)")
            .bind(&id)
            .fetch_one(&s.db)
            .await?;
    if used {
        return Err(ApiError::conflict(
            "profile_in_use",
            "Spaces use this quality profile. Change those spaces first.",
        )
        .because("profile_in_use"));
    }
    let mut tx = crate::auth::begin_org_admin(&s, &p).await?;
    let res = sqlx::query("DELETE FROM quality_profiles WHERE id = ?")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    if res.rows_affected() == 0 {
        return Err(ApiError::missing(crate::error::missing::PROFILE));
    }
    Ok(StatusCode::NO_CONTENT)
}
