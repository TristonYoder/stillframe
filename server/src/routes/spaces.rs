//! Spaces, and the people added to them by hand or invited by email.

use std::collections::HashSet;

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::FromRow;

use crate::{
    access, audit,
    auth::{Principal, SpaceRole},
    error::{ApiError, ApiJson, ApiResult},
    library::{self, SpaceRow, SPACE_COLUMNS},
    models::{double_option, OidcBinding},
    notices, schedule,
    state::AppState,
    util::{check_guest_remote_duration, clean_name, new_id, now},
};

async fn to_json(
    s: &AppState,
    p: &Principal,
    space: &SpaceRow,
    default_profile: Option<&str>,
) -> ApiResult<Value> {
    let mut v = json!({
        "id": space.id, "name": space.name, "everyone": space.everyone, "position": space.position,
        "used_bytes": library::used_bytes(s, &space.id).await?, "created_at": space.created_at,
        "quality_profile_id": space.quality_profile_id,
        "effective_quality_profile_id": space
            .quality_profile_id
            .clone()
            .or_else(|| default_profile.map(str::to_string)),
    });
    if let Some(role) = p.role_in(&space.id) {
        v["role"] = json!(role);
    }
    if let Some(q) = space.quota_bytes {
        v["quota_bytes"] = json!(q);
    }
    if let Some(sha) = &space.logo_light_sha256 {
        v["logo_light_sha256"] = json!(sha);
    }
    if let Some(sha) = &space.logo_dark_sha256 {
        v["logo_dark_sha256"] = json!(sha);
    }
    if let Some(theme) = &space.theme {
        v["theme"] = json!(theme);
    }
    if let Some(free) = library::free_bytes(s, space).await? {
        v["free_bytes"] = json!(free);
    }
    // Per-space guest remote overrides replace org defaults when explicitly set.
    if p.is_org_admin() || p.role_in(&space.id) == Some(SpaceRole::Admin) {
        v["guest_remote_enabled"] = json!(space.guest_remote_enabled);
        v["guest_remote_duration_minutes"] = json!(space.guest_remote_duration_minutes);
    }
    // Only org admins see which sign-in groups lead here.
    if p.is_org_admin() {
        v["oidc_bindings"] = serde_json::from_str(&space.oidc_bindings).unwrap_or(json!([]));
    }
    Ok(v)
}

pub async fn list(State(s): State<AppState>, p: Principal) -> ApiResult<Json<Vec<Value>>> {
    super::assignments::require_user(&p)?;
    let rows: Vec<SpaceRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {SPACE_COLUMNS} FROM spaces ORDER BY position, name COLLATE NOCASE"
    )))
    .fetch_all(&s.db)
    .await?;
    let default_profile = super::quality_profiles::default_id(&s).await?;
    let mut out = vec![];
    for r in rows.iter().filter(|r| access::can_see_space(&p, &r.id)) {
        out.push(to_json(&s, &p, r, default_profile.as_deref()).await?);
    }
    Ok(Json(out))
}

/// Only people grant access to people: a leaked API key must not add members that outlive it.
fn require_person(p: &Principal) -> ApiResult<()> {
    if p.is_key() {
        return Err(ApiError::forbidden().because("person_required"));
    }
    Ok(())
}

/// The space, for a caller holding at least `min` there.
async fn held(s: &AppState, p: &Principal, id: &str, min: SpaceRole) -> ApiResult<SpaceRow> {
    super::assignments::require_user(p)?;
    access::require_space(p, id, min)?;
    library::space(s, id).await
}

pub async fn get(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let space = held(&s, &p, &id, SpaceRole::Operator).await?;
    let default_profile = super::quality_profiles::default_id(&s).await?;
    Ok(Json(
        to_json(&s, &p, &space, default_profile.as_deref()).await?,
    ))
}

fn check_bindings(bindings: &mut [OidcBinding]) -> ApiResult<()> {
    let mut seen = HashSet::new();
    for b in bindings {
        b.claim_value = b.claim_value.trim().to_string();
        if b.claim_value.is_empty() {
            return Err(
                ApiError::bad_request("oidc_bindings claim_value must not be empty")
                    .because("claim_value_empty"),
            );
        }
        if !seen.insert(b.claim_value.clone()) {
            return Err(ApiError::bad_request(format!(
                "oidc_bindings lists {} more than once",
                b.claim_value
            ))
            .because("claim_value_repeated")
            .with("claim_value", &b.claim_value));
        }
    }
    Ok(())
}

fn check_quota(quota: Option<i64>) -> ApiResult<()> {
    if quota.is_some_and(|q| q < 0) {
        return Err(
            ApiError::bad_request("quota_bytes must not be negative").because("quota_negative")
        );
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct SpaceInput {
    name: String,
    #[serde(default)]
    everyone: bool,
    #[serde(default)]
    oidc_bindings: Vec<OidcBinding>,
    quota_bytes: Option<i64>,
    position: Option<i64>,
}

/// Screen space membership changed. Flag screens left in none, recheck clashes, refresh devices.
async fn reach_changed(s: &AppState, p: &Principal) -> ApiResult<()> {
    notices::sync_all_spaceless(s).await?;
    schedule::refresh_clashes(s, Some(p)).await?;
    schedule::notify_all(s).await;
    Ok(())
}

fn broadcast_spaces_changed(s: &AppState) {
    s.hub.broadcast_all(&json!({ "type": "spaces_changed" }));
}

pub async fn create(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(mut input): ApiJson<SpaceInput>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    p.require_admin()?;
    let name = clean_name(&input.name)?;
    check_bindings(&mut input.oidc_bindings)?;
    check_quota(input.quota_bytes)?;
    crate::limits::quota(
        &s,
        "SELECT COUNT(*) FROM spaces",
        crate::limits::MAX_SPACES,
        "spaces",
    )
    .await?;
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    crate::auth::require_fresh_org_admin_conn(&mut tx, &s, &p).await?;
    let position = match input.position {
        Some(n) => n,
        None => {
            let max: Option<i64> = sqlx::query_scalar("SELECT MAX(position) FROM spaces")
                .fetch_one(&mut *tx)
                .await?;
            max.map_or(0, |m| m + 1)
        }
    };
    let id = new_id();
    sqlx::query(
        "INSERT INTO spaces (id, name, everyone, oidc_bindings, quota_bytes, position, created_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&name)
    .bind(input.everyone)
    .bind(serde_json::to_string(&input.oidc_bindings)?)
    .bind(input.quota_bytes)
    .bind(position)
    .bind(now())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    if input.everyone {
        reach_changed(&s, &p).await?;
    }
    broadcast_spaces_changed(&s);
    let space = library::space(&s, &id).await?;
    let default_profile = super::quality_profiles::default_id(&s).await?;
    Ok((
        StatusCode::CREATED,
        Json(to_json(&s, &p, &space, default_profile.as_deref()).await?),
    ))
}

#[derive(Deserialize)]
pub struct SpacePatch {
    name: Option<String>,
    everyone: Option<bool>,
    oidc_bindings: Option<Vec<OidcBinding>>,
    #[serde(default, deserialize_with = "double_option")]
    quota_bytes: Option<Option<i64>>,
    position: Option<i64>,
    /// Bucket blobs: transparent PNGs for dark and light, max 4096 px and 1 MiB.
    /// Null or empty removes a side. Space admins may set these.
    #[serde(default, deserialize_with = "double_option")]
    logo_light_sha256: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    logo_dark_sha256: Option<Option<String>>,
    /// Theme for this space. Null or empty uses the org's. Space admins may set it.
    #[serde(default, deserialize_with = "double_option")]
    theme: Option<Option<String>>,
    /// Guest remote on/off override. Null uses org default. Space or org admins may set.
    /// Guest remote duration override in minutes. Null uses org default.
    #[serde(default, deserialize_with = "double_option")]
    guest_remote_enabled: Option<Option<bool>>,
    #[serde(default, deserialize_with = "double_option")]
    guest_remote_duration_minutes: Option<Option<i64>>,
    /// Quality profile for this space. Null uses the default profile.
    #[serde(default, deserialize_with = "double_option")]
    quality_profile_id: Option<Option<String>>,
}

pub async fn patch(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(mut input): ApiJson<SpacePatch>,
) -> ApiResult<Json<Value>> {
    let current = held(&s, &p, &id, SpaceRole::Operator).await?;
    // Space admins change logo, theme, and guest remote. Org admins change other fields.
    let logo_touched = input.logo_light_sha256.is_some()
        || input.logo_dark_sha256.is_some()
        || input.theme.is_some();
    let other_touched = input.name.is_some()
        || input.everyone.is_some()
        || input.oidc_bindings.is_some()
        || input.quota_bytes.is_some()
        || input.position.is_some()
        || input.quality_profile_id.is_some();
    let guest_touched =
        input.guest_remote_enabled.is_some() || input.guest_remote_duration_minutes.is_some();
    if logo_touched || guest_touched {
        // Require space admin for logo, theme, or guest remote changes.
        access::require_space(&p, &id, SpaceRole::Admin)?;
    }
    if other_touched || (!logo_touched && !guest_touched) {
        p.require_admin()?;
    }
    let pick = |wanted: &Option<Option<String>>, current: &Option<String>| -> Option<String> {
        match wanted {
            None => current.clone(),
            Some(w) => w.clone().filter(|sha| !sha.is_empty()),
        }
    };
    let logo_light = pick(&input.logo_light_sha256, &current.logo_light_sha256);
    let logo_dark = pick(&input.logo_dark_sha256, &current.logo_dark_sha256);
    for (field, wanted, now) in [
        ("logo_light_sha256", &logo_light, &current.logo_light_sha256),
        ("logo_dark_sha256", &logo_dark, &current.logo_dark_sha256),
    ] {
        if let Some(sha) = wanted.as_deref().filter(|_| wanted != now) {
            library::check_logo(&s, sha, field).await?;
        }
    }
    let theme = pick(&input.theme, &current.theme);
    if let Some(t) = theme.as_deref().filter(|_| theme != current.theme) {
        super::org::check_theme(t)?;
    }
    let quality_profile_id = match &input.quality_profile_id {
        None => current.quality_profile_id.clone(),
        Some(v) => v.clone().filter(|s| !s.is_empty()),
    };
    if let Some(pid) = quality_profile_id.as_deref() {
        let exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM quality_profiles WHERE id = ?)")
                .bind(pid)
                .fetch_one(&s.db)
                .await?;
        if !exists {
            return Err(ApiError::bad_request("unknown quality profile")
                .because("unknown_quality_profile")
                .with("quality_profile_id", pid));
        }
    }
    let name = match &input.name {
        Some(n) => clean_name(n)?,
        None => current.name,
    };
    let bindings = match &mut input.oidc_bindings {
        Some(b) => {
            check_bindings(b)?;
            serde_json::to_string(b)?
        }
        None => current.oidc_bindings,
    };
    let quota = input.quota_bytes.unwrap_or(current.quota_bytes);
    check_quota(quota)?;
    let everyone = input.everyone.unwrap_or(current.everyone);
    let guest_enabled = match input.guest_remote_enabled {
        None => current.guest_remote_enabled,
        Some(v) => v,
    };
    let guest_duration = match input.guest_remote_duration_minutes {
        None => current.guest_remote_duration_minutes,
        Some(v) => v,
    };
    if let Some(v) = input.guest_remote_duration_minutes.and_then(|v| v) {
        check_guest_remote_duration(v)?;
    }
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    if other_touched || (!logo_touched && !guest_touched) {
        crate::auth::require_fresh_org_admin_conn(&mut tx, &s, &p).await?;
    } else {
        crate::auth::require_fresh_space_role_conn(&mut tx, &s, &p, &id, SpaceRole::Admin).await?;
    }
    sqlx::query(
        "UPDATE spaces SET name = ?, everyone = ?, oidc_bindings = ?, quota_bytes = ?, position = ?,
            logo_light_sha256 = ?, logo_dark_sha256 = ?, guest_remote_enabled = ?, guest_remote_duration_minutes = ?, theme = ?,
            quality_profile_id = ? WHERE id = ?",
    )
    .bind(&name)
    .bind(everyone)
    .bind(&bindings)
    .bind(quota)
    .bind(input.position.unwrap_or(current.position))
    .bind(&logo_light)
    .bind(&logo_dark)
    .bind(guest_enabled)
    .bind(guest_duration)
    .bind(&theme)
    .bind(&quality_profile_id)
    .bind(&id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    for old in [&current.logo_light_sha256, &current.logo_dark_sha256]
        .into_iter()
        .flatten()
    {
        library::remove_unreferenced_bucket_blob(&s, old).await?;
    }
    if everyone != current.everyone {
        reach_changed(&s, &p).await?;
    } else {
        // Devices show the space's name in their playlist picker.
        schedule::notify_screens(&s).await;
    }
    broadcast_spaces_changed(&s);
    let space = library::space(&s, &id).await?;
    let default_profile = super::quality_profiles::default_id(&s).await?;
    Ok(Json(
        to_json(&s, &p, &space, default_profile.as_deref()).await?,
    ))
}

/// Cancels pending and partially uploaded content for a space being deleted.
async fn drop_uploads(s: &AppState, space_id: &str) -> ApiResult<()> {
    let uploads: Vec<(String, String)> =
        sqlx::query_as("SELECT object_key, s3_upload_id FROM media_uploads WHERE space_id = ?")
            .bind(space_id)
            .fetch_all(&s.db)
            .await?;
    let targets: Vec<String> =
        sqlx::query_scalar("SELECT object_key FROM media_upload_targets WHERE space_id = ?")
            .bind(space_id)
            .fetch_all(&s.db)
            .await?;
    if uploads.is_empty() && targets.is_empty() {
        return Ok(());
    }
    let bucket = s.storage()?;
    for (key, upload_id) in uploads.into_iter().filter(|(_, u)| !u.is_empty()) {
        bucket.abort_multipart(&key, &upload_id).await?;
    }
    for key in targets {
        library::remember_deleted(s, &key).await?;
        bucket.delete(&key).await?;
    }
    Ok(())
}

pub async fn delete(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let gone = held(&s, &p, &id, SpaceRole::Operator).await?;
    p.require_admin()?;
    library::sweep_missing(&s).await?;
    let (media, playlists, soundtracks, spaces): (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM media WHERE space_id = ?1), (SELECT COUNT(*) FROM playlists WHERE space_id = ?1),
                (SELECT COUNT(*) FROM soundtracks WHERE space_id = ?1), (SELECT COUNT(*) FROM spaces)",
    )
    .bind(&id)
    .fetch_one(&s.db)
    .await?;
    if media > 0 || playlists > 0 || soundtracks > 0 {
        return Err(ApiError::conflict(
            "space_not_empty",
            "move or delete the space's media, playlists and soundtracks first",
        )
        .with("media", media)
        .with("playlists", playlists)
        .with("soundtracks", soundtracks));
    }
    if spaces <= 1 {
        return Err(ApiError::conflict(
            "last_space",
            "the only space can't be removed",
        ));
    }
    drop_uploads(&s, &id).await?;
    // Delete the space's own group and any group left with no other space.
    let groups: Vec<String> = sqlx::query_scalar(
        "SELECT 'space:' || ?1 UNION SELECT group_id FROM screen_group_spaces WHERE group_id IN
            (SELECT group_id FROM screen_group_spaces WHERE space_id = ?1)
         GROUP BY group_id HAVING COUNT(*) = 1",
    )
    .bind(&id)
    .fetch_all(&s.db)
    .await?;
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    crate::auth::require_fresh_key_conn(&mut tx, &p).await?;
    crate::auth::require_fresh_org_admin_conn(&mut tx, &s, &p).await?;
    let mut emptied = vec![];
    for group in &groups {
        emptied.extend(super::screen_groups::drop_group(&mut tx, group).await?);
    }
    for sql in [
        "DELETE FROM media_folders WHERE space_id = ?",
        "DELETE FROM spaces WHERE id = ?",
    ] {
        sqlx::query(sql).bind(&id).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    for entry in &emptied {
        notices::resolve_entry(&s, entry).await?;
    }
    for sha in [&gone.logo_light_sha256, &gone.logo_dark_sha256]
        .into_iter()
        .flatten()
    {
        library::remove_unreferenced_bucket_blob(&s, sha).await?;
    }
    reach_changed(&s, &p).await?;
    broadcast_spaces_changed(&s);
    audit::record(
        &s,
        Some(&p),
        "space.deleted",
        Some(&id),
        json!({ "screen_groups": groups }),
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

// MARK: Members

#[derive(Serialize, FromRow)]
pub struct Member {
    subject: String,
    role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    email: Option<String>,
    created_at: String,
}

const MEMBERS: &str =
    "SELECT m.subject, m.role, u.display_name, u.email, m.created_at FROM space_members m
     LEFT JOIN users u ON u.subject = m.subject WHERE m.space_id = ?";

pub async fn members(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<Json<Vec<Member>>> {
    held(&s, &p, &id, SpaceRole::Admin).await?;
    let rows = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "{MEMBERS} ORDER BY COALESCE(u.display_name, m.subject) COLLATE NOCASE"
    )))
    .bind(&id)
    .fetch_all(&s.db)
    .await?;
    Ok(Json(rows))
}

#[derive(Deserialize)]
pub struct RoleInput {
    role: SpaceRole,
}

/// Adds someone who has signed in before, or changes their role. New people are invited by email.
pub async fn put_member(
    State(s): State<AppState>,
    p: Principal,
    Path((id, subject)): Path<(String, String)>,
    ApiJson(input): ApiJson<RoleInput>,
) -> ApiResult<Json<Member>> {
    require_person(&p)?;
    held(&s, &p, &id, SpaceRole::Admin).await?;
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    crate::auth::require_fresh_space_role_conn(&mut tx, &s, &p, &id, SpaceRole::Admin).await?;
    let known: Option<String> = sqlx::query_scalar("SELECT subject FROM users WHERE subject = ?")
        .bind(&subject)
        .fetch_optional(&mut *tx)
        .await?;
    if known.is_none() {
        return Err(ApiError::unprocessable(
            "unknown_user",
            "no one with that id has signed in; invite them by email",
        ));
    }
    let was: Option<String> =
        sqlx::query_scalar("SELECT role FROM space_members WHERE space_id = ? AND subject = ?")
            .bind(&id)
            .bind(&subject)
            .fetch_optional(&mut *tx)
            .await?;
    sqlx::query(
        "INSERT INTO space_members (space_id, subject, role, created_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (space_id, subject) DO UPDATE SET role = ?3",
    )
    .bind(&id)
    .bind(&subject)
    .bind(input.role.as_str())
    .bind(now())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    // Close sockets holding the member's old rights.
    s.hub.close_subject(&subject);
    if was
        .as_deref()
        .and_then(SpaceRole::parse)
        .is_some_and(|r| r > input.role)
    {
        rights_lowered(&s, &subject, &id).await?;
    }
    audit::record(
        &s,
        Some(&p),
        "space.member_set",
        Some(&id),
        json!({ "subject": subject, "role": input.role }),
    )
    .await;
    let member = sqlx::query_as(sqlx::AssertSqlSafe(format!("{MEMBERS} AND m.subject = ?")))
        .bind(&id)
        .bind(&subject)
        .fetch_one(&s.db)
        .await?;
    Ok(Json(member))
}

pub async fn delete_member(
    State(s): State<AppState>,
    p: Principal,
    Path((id, subject)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    require_person(&p)?;
    held(&s, &p, &id, SpaceRole::Admin).await?;
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    crate::auth::require_fresh_space_role_conn(&mut tx, &s, &p, &id, SpaceRole::Admin).await?;
    let gone = sqlx::query("DELETE FROM space_members WHERE space_id = ? AND subject = ?")
        .bind(&id)
        .bind(&subject)
        .execute(&mut *tx)
        .await?;
    if gone.rows_affected() == 0 {
        return Err(ApiError::not_found());
    }
    // R4-07: when a removed member has no remaining space memberships and no active group-based
    // org role, keys they created can no longer be justified by any right.
    let remaining: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM space_members WHERE subject = ?")
        .bind(&subject)
        .fetch_one(&mut *tx)
        .await?;
    let groups: Option<String> =
        sqlx::query_scalar("SELECT idp_groups FROM users WHERE subject = ?")
            .bind(&subject)
            .fetch_optional(&mut *tx)
            .await?
            .flatten();
    let has_groups = groups
        .as_deref()
        .and_then(|j| serde_json::from_str::<Vec<String>>(j).ok())
        .is_some_and(|v| !v.is_empty());
    let mut revoked: Vec<(String, String)> = vec![];
    if remaining == 0 && !has_groups {
        let keys: Vec<(String, String)> =
            sqlx::query_as("SELECT id, name FROM api_keys WHERE created_by = ?")
                .bind(&subject)
                .fetch_all(&mut *tx)
                .await?;
        for (kid, _name) in &keys {
            sqlx::query("DELETE FROM api_keys WHERE id = ?")
                .bind(kid)
                .execute(&mut *tx)
                .await?;
        }
        revoked = keys;
    }
    tx.commit().await?;
    let _ = super::media::drop_uploads_for_subject(&s, &subject, Some(&id)).await?;
    s.hub.close_subject(&subject);
    rights_lowered(&s, &subject, &id).await?;
    for (kid, name) in &revoked {
        audit::record(
            &s,
            Some(&p),
            "api_key.revoked",
            Some(kid),
            json!({ "name": name, "created_by": subject, "reason": "rights_lost" }),
        )
        .await;
        s.hub.close_subject(&format!("apikey:{kid}"));
        s.touched.lock().remove(&format!("apikey:{kid}"));
    }
    audit::record(
        &s,
        Some(&p),
        "space.member_removed",
        Some(&id),
        json!({ "subject": subject }),
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

/// After `subject` was removed from `space` or lowered there: invitations they sent to it go
/// unless they still administer it, approved device codes they haven't handed over yet go, and
/// sockets of their API keys close, so the keys reconnect capped at what the person holds now.
async fn rights_lowered(s: &AppState, subject: &str, space: &str) -> ApiResult<()> {
    let admin = crate::auth::may_still_grant(s, subject, space, SpaceRole::Admin).await?;
    if !admin {
        sqlx::query("DELETE FROM space_invites WHERE space_id = ? AND created_by = ?")
            .bind(space)
            .bind(subject)
            .execute(&s.db)
            .await?;
    }
    super::device_auth::drop_uncollected_grants(s, subject).await?;
    let keys: Vec<String> = sqlx::query_scalar("SELECT id FROM api_keys WHERE created_by = ?")
        .bind(subject)
        .fetch_all(&s.db)
        .await?;
    for key in keys {
        s.hub.close_subject(&format!("apikey:{key}"));
    }
    Ok(())
}

// MARK: Invites

#[derive(Serialize, FromRow)]
pub struct Invite {
    id: String,
    space_id: String,
    email: String,
    role: String,
    created_by: String,
    created_at: String,
}

const INVITE_COLUMNS: &str = "id, space_id, email, role, created_by, created_at";

pub async fn invites(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<Json<Vec<Invite>>> {
    held(&s, &p, &id, SpaceRole::Admin).await?;
    let rows = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {INVITE_COLUMNS} FROM space_invites WHERE space_id = ? ORDER BY email"
    )))
    .bind(&id)
    .fetch_all(&s.db)
    .await?;
    Ok(Json(rows))
}

#[derive(Deserialize)]
pub struct InviteInput {
    email: String,
    role: SpaceRole,
}

/// Records an invitation without sending mail. Re-inviting an address changes its role.
pub async fn create_invite(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<InviteInput>,
) -> ApiResult<(StatusCode, Json<Invite>)> {
    require_person(&p)?;
    held(&s, &p, &id, SpaceRole::Admin).await?;
    let email = input.email.trim().to_lowercase();
    let shaped = email
        .split_once('@')
        .is_some_and(|(a, b)| !a.is_empty() && !b.is_empty());
    if !shaped || email.len() > 254 || email.contains(char::is_whitespace) {
        return Err(ApiError::bad_request("email is not an address").because("email_invalid"));
    }
    crate::limits::quota_for_space(
        &s,
        &p,
        "SELECT COUNT(*) FROM space_invites WHERE space_id = ?",
        &id,
        crate::limits::MAX_INVITES_PER_SPACE,
        "invitations",
    )
    .await?;
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    crate::auth::require_fresh_space_role_conn(&mut tx, &s, &p, &id, SpaceRole::Admin).await?;
    sqlx::query(
        "INSERT INTO space_invites (id, space_id, email, role, created_by, created_at) VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT (space_id, email) DO UPDATE SET role = excluded.role, created_by = excluded.created_by",
    )
    .bind(new_id())
    .bind(&id)
    .bind(&email)
    .bind(input.role.as_str())
    .bind(&p.subject)
    .bind(now())
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    audit::record(
        &s,
        Some(&p),
        "space.invited",
        Some(&id),
        json!({ "email": email, "role": input.role }),
    )
    .await;
    let invite = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {INVITE_COLUMNS} FROM space_invites WHERE space_id = ? AND email = ?"
    )))
    .bind(&id)
    .bind(&email)
    .fetch_one(&s.db)
    .await?;
    Ok((StatusCode::CREATED, Json(invite)))
}

pub async fn delete_invite(
    State(s): State<AppState>,
    p: Principal,
    Path((id, invite)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    require_person(&p)?;
    held(&s, &p, &id, SpaceRole::Admin).await?;
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    crate::auth::require_fresh_key_conn(&mut tx, &p).await?;
    crate::auth::require_fresh_space_role_conn(&mut tx, &s, &p, &id, SpaceRole::Admin).await?;
    if p.kind == crate::auth::Kind::User {
        crate::auth::require_fresh_user_conn(&mut tx, &p).await?;
    }
    let gone = sqlx::query("DELETE FROM space_invites WHERE id = ? AND space_id = ?")
        .bind(&invite)
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    if gone.rows_affected() == 0 {
        return Err(ApiError::not_found());
    }
    tx.commit().await?;
    audit::record(
        &s,
        Some(&p),
        "space.invite_removed",
        Some(&id),
        json!({ "invite": invite }),
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}
