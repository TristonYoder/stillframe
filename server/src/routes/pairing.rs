use crate::error::ApiQuery;
use axum::{
    body::Bytes,
    extract::{Path, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use chrono::{Duration, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;

use crate::{
    access,
    auth::Principal,
    error::{ApiError, ApiJson, ApiResult},
    models::{Output, OutputKind, OutputRole},
    notices::{self, Actor},
    reach::{self, World},
    state::AppState,
    util::{clean_name, new_id, now, random_token, sha256_hex},
};

/// Pairing codes include 30 characters and omit 0, O, 1, I, L, and Q.
pub const ALPHABET: &[u8] = b"23456789ABCDEFGHJKMNPRSTUVWXYZ";
/// Pairing codes are six characters, displayed as `H7K 4PW`, stored without the space.
pub const CODE_LEN: usize = 6;

/// Normalizes codes to uppercase without spaces or dashes. Anything else is left for refusal.
pub fn normalize_code(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .flat_map(char::to_uppercase)
        .collect()
}

/// Whether `code`, already normalized, has the shape this server makes.
pub fn is_code_shaped(code: &str) -> bool {
    code.len() == CODE_LEN && code.bytes().all(|b| ALPHABET.contains(&b))
}
const MAX_PENDING_PAIRINGS: i64 = 200;
const MAX_PENDING_PER_IP: i64 = 10;
/// `nodes.token_hash` of a node whose device hasn't collected its token.
const PENDING_TOKEN: &str = "pending:";

#[derive(Serialize)]
pub struct Session {
    pairing_id: String,
    code: String,
    secret: String,
    expires_at: String,
    /// `<public_url>/claim`. `code`. If `public_url` set. TV shows QR.
    #[serde(skip_serializing_if = "Option::is_none")]
    claim_url: Option<String>,
}

#[derive(Deserialize, Default)]
#[serde(rename_all = "snake_case")]
enum PairingKind {
    #[default]
    Single,
    Node,
}

#[derive(Deserialize, Default)]
struct StartInput {
    #[serde(default)]
    kind: PairingKind,
    mode: Option<crate::assignments::Mode>,
    /// Device model shown so an admin can check the right TV.
    model: Option<String>,
    device_name: Option<String>,
}

/// Device-supplied text shown to admins, trimmed and kept short.
fn short(s: Option<String>) -> Option<String> {
    s.map(|v| v.trim().chars().take(80).collect::<String>())
        .filter(|v| !v.is_empty())
}

/// Secrets and device tokens must not be cached by a proxy or a browser.
fn no_store(r: Response) -> Response {
    let mut r = r;
    r.headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    r.headers_mut()
        .insert(header::PRAGMA, "no-cache".parse().unwrap());
    r
}

/// Optional body. Absent, or `kind: "single"`, pairs a single-screen device.
pub async fn start(
    State(s): State<AppState>,
    parts: axum::http::request::Parts,
    body: Bytes,
) -> ApiResult<Response> {
    let ip = super::device_auth::requester_ip(&s, &parts);
    let _gate = s.code_gate.lock().await;
    let input: StartInput = if body.iter().all(|b| b.is_ascii_whitespace()) {
        StartInput::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| ApiError::bad_request(e.to_string()).because("invalid_body"))?
    };
    let mode = input.mode.unwrap_or_default();
    if matches!(input.kind, PairingKind::Single) && mode != crate::assignments::Mode::Player {
        return Err(ApiError::bad_request(
            "mode only applies to kind node; single-screen devices are players",
        )
        .because("mode_needs_node"));
    }
    let kind = match input.kind {
        PairingKind::Single => "single",
        PairingKind::Node => "node",
    };
    let cutoff = (Utc::now() - Duration::hours(1)).to_rfc3339_opts(SecondsFormat::Millis, true);
    sqlx::query("DELETE FROM pairings WHERE expires_at < ?")
        .bind(cutoff)
        .execute(&s.db)
        .await?;
    // Unauthenticated, so bounded. A flood must not fill the table.
    let pending: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM pairings WHERE expires_at > ? AND node_id IS NULL",
    )
    .bind(now())
    .fetch_one(&s.db)
    .await?;
    if pending >= MAX_PENDING_PAIRINGS {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_requests",
            "too many pairing codes are waiting, try again shortly",
        ));
    }
    if let Some(ip) = &ip {
        let others: Vec<String> = sqlx::query_scalar("SELECT requester_ip FROM pairings WHERE requester_ip IS NOT NULL AND expires_at > ? AND node_id IS NULL").bind(now()).fetch_all(&s.db).await?;
        let mine = others
            .iter()
            .filter(|o| super::device_auth::same_source(o, ip))
            .count() as i64;
        if mine >= MAX_PENDING_PER_IP {
            return Err(ApiError::new(
                StatusCode::TOO_MANY_REQUESTS,
                "too_many_requests",
                "this address has too many pairing codes waiting",
            ));
        }
    }

    let code = loop {
        let code: String = {
            (0..CODE_LEN)
                .map(|_| ALPHABET[rand::random_range(0..ALPHABET.len())] as char)
                .collect()
        };
        let taken: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM pairings WHERE code = ? AND expires_at > ?")
                .bind(&code)
                .bind(now())
                .fetch_one(&s.db)
                .await?;
        if taken == 0 {
            break code;
        }
    };
    let id = new_id();
    let secret = random_token(32);
    let expires_at =
        (Utc::now() + Duration::minutes(10)).to_rfc3339_opts(SecondsFormat::Millis, true);
    sqlx::query("INSERT INTO pairings (id, code, secret_hash, expires_at, kind, mode, created_at, requester_ip, model, device_name) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)")
        .bind(&id)
        .bind(&code)
        .bind(sha256_hex(secret.as_bytes()))
        .bind(&expires_at)
        .bind(kind)
        .bind(mode.as_str())
        .bind(now())
        .bind(&ip)
        .bind(short(input.model))
        .bind(short(input.device_name))
        .execute(&s.db)
        .await?;
    let claim_url = s
        .cfg
        .public_url
        .as_ref()
        .map(|base| format!("{base}/claim?code={code}"));
    Ok(no_store(
        (
            StatusCode::CREATED,
            Json(Session {
                pairing_id: id,
                code,
                secret,
                expires_at,
                claim_url,
            }),
        )
            .into_response(),
    ))
}

#[derive(Deserialize)]
pub struct Claim {
    code: String,
    /// New device name. Required for a new screen. `replace_screen_id` uses screen name.
    #[serde(default)]
    name: String,
    /// Bind to an existing screen instead of creating one. Disconnect any old device atomically.
    #[serde(default)]
    replace_screen_id: Option<String>,
    /// On replacement from a different network, the admin types the screen's name.
    #[serde(default)]
    confirm_screen_name: Option<String>,
    /// Spaces for a new screen and screens the device makes later.
    #[serde(default)]
    space_ids: Option<Vec<String>>,
    playlist_id: Option<String>,
}

pub async fn claim(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<Claim>,
) -> ApiResult<(StatusCode, Json<serde_json::Value>)> {
    // Only people can pair players. Control-surface keys can't add screens.
    if p.is_device() || p.is_key() {
        return Err(ApiError::forbidden());
    }
    if let Some(screen_id) = input.replace_screen_id.clone() {
        return claim_replace(&s, &p, input, screen_id).await;
    }
    access::require_pair(&p, None)?;
    let name = clean_name(&input.name)?;
    crate::limits::quota(
        &s,
        "SELECT COUNT(*) FROM nodes",
        crate::limits::MAX_NODES,
        "devices",
    )
    .await?;
    crate::limits::quota(
        &s,
        "SELECT COUNT(*) FROM screens",
        crate::limits::MAX_SCREENS,
        "screens",
    )
    .await?;
    crate::limits::quota_for_person(
        &s,
        &p,
        "SELECT COUNT(*) FROM nodes WHERE created_by = ?",
        s.cfg.max_nodes_per_person,
        "devices",
    )
    .await?;
    // Wrong codes count per person, separately from key claims.
    super::api_keys::reserve_attempt(&s, "pairing", &p.subject)?;
    let code = normalize_code(&input.code);
    let pairing: Option<(String, String, String)> = sqlx::query_as(
        "SELECT id, kind, mode FROM pairings WHERE code = ? AND expires_at > ? AND node_id IS NULL ORDER BY created_at DESC LIMIT 1",
    )
    .bind(&code)
    .bind(now())
    .fetch_optional(&s.db)
    .await?;
    let Some((pairing_id, kind, mode)) = pairing else {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "pairing_not_found",
            "unknown or expired code",
        ));
    };
    super::api_keys::release_attempt(&s, "pairing", &p.subject);
    let single = kind == "single";
    if !single && input.playlist_id.is_some() {
        return Err(
            ApiError::bad_request("playlist_id only applies to single-screen pairings")
                .because("single_screen_only"),
        );
    }
    let asked = input.space_ids.clone().unwrap_or_default();
    access::require_pair(&p, Some(&asked))?;
    let spaces = reach::check_spaces(&s, &asked).await?;
    if let Some(pid) = &input.playlist_id {
        let mut w = World::load(&s).await?;
        access::require_see_playlist(&p, &w, pid)?;
        // Check playlist access against spaces the new screen will join.
        w.add_screen("new", spaces.iter().map(String::as_str));
        if !access::playlist_available(&w, pid, "new") {
            return Err(access::playlist_unavailable(
                &w,
                pid,
                "new",
                "not_on_screen",
            ));
        }
    }

    let node_id = new_id();
    let screen_id = single.then(new_id);
    let created = now();
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    crate::auth::require_fresh_pair_conn(&mut tx, &s, &p, Some(&spaces)).await?;
    let outputs = match &screen_id {
        Some(sid) => serde_json::to_string(&[Output {
            key: "main".into(),
            kind: OutputKind::Display,
            name: "Main".into(),
            role: OutputRole::Program,
            screen_id: Some(sid.clone()),
            format: None,
            audio_device: None,
            supported_formats: None,
        }])?,
        None => "[]".into(),
    };
    sqlx::query("INSERT INTO nodes (id, name, token_hash, outputs, single, mode, created_at, created_by) VALUES (?, ?, ?, ?, ?, ?, ?, ?)")
        .bind(&node_id)
        .bind(&name)
        // No token exists yet. `PENDING_TOKEN` is a placeholder, not a hash.
        .bind(format!("{PENDING_TOKEN}{node_id}"))
        .bind(outputs)
        .bind(single)
        .bind(&mode)
        .bind(&created)
        .bind(&p.subject)
        .execute(&mut *tx)
        .await?;
    if let Some(sid) = &screen_id {
        sqlx::query("INSERT INTO screens (id, name, fallback_playlist_id, node_id, created_at) VALUES (?, ?, ?, ?, ?)")
            .bind(sid)
            .bind(&name)
            .bind(&input.playlist_id)
            .bind(&node_id)
            .bind(&created)
            .execute(&mut *tx)
            .await?;
        super::screens::set_spaces(&mut tx, sid, &spaces).await?;
        sqlx::query(
            "INSERT INTO assignments (node_id, output_key, job, screen_id, updated_by, updated_at) VALUES (?, 'main', 'program', ?, 'pairing', ?)",
        )
        .bind(&node_id)
        .bind(sid)
        .bind(&created)
        .execute(&mut *tx)
        .await?;
        sqlx::query("UPDATE nodes SET assignments_version = 1, applied_assignments_version = 1 WHERE id = ?").bind(&node_id).execute(&mut *tx).await?;
    }
    for space in &spaces {
        sqlx::query(
            "INSERT INTO node_spaces (node_id, space_id) SELECT ?, id FROM spaces WHERE id = ? AND NOT everyone",
        )
        .bind(&node_id)
        .bind(space)
        .execute(&mut *tx)
        .await?;
    }
    let res = sqlx::query(
        "UPDATE pairings SET node_id = ?, screen_id = ? WHERE id = ? AND node_id IS NULL",
    )
    .bind(&node_id)
    .bind(&screen_id)
    .bind(&pairing_id)
    .execute(&mut *tx)
    .await?;
    if res.rows_affected() == 0 {
        return Err(ApiError::new(
            StatusCode::NOT_FOUND,
            "pairing_not_found",
            "unknown or expired code",
        ));
    }
    tx.commit().await?;
    super::screens::node_updated(&s, &node_id).await;
    let body = match screen_id {
        Some(sid) => {
            let w = World::load(&s).await?;
            notices::log(
                &s,
                &sid,
                "created",
                &Actor::of(&p, &w, &sid),
                serde_json::json!({ "name": name, "node_id": node_id }),
            )
            .await;
            notices::sync_spaceless(&s, &sid).await?;
            // The new screen joins automatic groups and may match their schedules.
            crate::schedule::refresh_clashes(&s, Some(&p)).await?;
            let row = super::screens::fetch_row(&s, &sid).await?;
            serde_json::to_value(super::screens::screen_from_row(&s, Some(&p), row).await?)?
        }
        None => serde_json::to_value(
            super::nodes::to_node(&s, super::nodes::fetch_row(&s, &node_id).await?).await?,
        )?,
    };
    Ok((StatusCode::CREATED, Json(body)))
}

/// Old and new device addresses. A match only suggests one network.
async fn same_network(
    s: &AppState,
    screen: &crate::models::ScreenRow,
    pairing_ip: Option<&str>,
) -> Option<bool> {
    let old: Option<String> = match &screen.node_id {
        Some(n) => sqlx::query_scalar("SELECT last_ip FROM nodes WHERE id = ?")
            .bind(n)
            .fetch_optional(&s.db)
            .await
            .ok()
            .flatten()
            .flatten(),
        None => None,
    };
    match (old.as_deref(), pairing_ip) {
        (Some(a), Some(b)) => Some(super::device_auth::same_source(a, b)),
        _ => None,
    }
}

/// Requires admin on the screen. 404 if it doesn't exist.
async fn replace_target(
    s: &AppState,
    p: &Principal,
    screen_id: &str,
) -> ApiResult<crate::models::ScreenRow> {
    let row = super::screens::fetch_row(s, screen_id).await?;
    let spaces = reach::screen_space_ids(s, screen_id).await?;
    access::require_device_admin(p, &reach::without_everyone(s, &spaces).await?)?;
    Ok(row)
}

fn code_not_found() -> ApiError {
    // Same error for unknown and expired codes. Valid codes can't be probed.
    ApiError::new(
        StatusCode::NOT_FOUND,
        "pairing_not_found",
        "unknown or expired code",
    )
}

#[derive(Deserialize)]
pub struct PreviewQuery {
    code: String,
    replace_screen_id: Option<String>,
}

/// Previews a code's device. Replacement checks `same_network`. Wrong codes count.
pub async fn preview(
    State(s): State<AppState>,
    p: Principal,
    ApiQuery(q): ApiQuery<PreviewQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    if p.is_device() || p.is_key() {
        return Err(ApiError::forbidden());
    }
    let screen = match &q.replace_screen_id {
        Some(id) => Some(replace_target(&s, &p, id).await?),
        None => {
            access::require_pair(&p, None)?;
            None
        }
    };
    let budget = if screen.is_some() {
        super::api_keys::reserve(&s, "repair", &p.subject, 5)?;
        "repair"
    } else {
        super::api_keys::reserve_attempt(&s, "pairing", &p.subject)?;
        "pairing"
    };
    let code = normalize_code(&q.code);
    let row: Option<(String, Option<String>, Option<String>, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT kind, model, device_name, requester_ip, node_id FROM pairings WHERE code = ? AND expires_at > ? ORDER BY created_at DESC LIMIT 1",
    )
    .bind(&code)
    .bind(now())
    .fetch_optional(&s.db)
    .await?;
    let Some((kind, model, device_name, ip, claimed)) = row else {
        return Err(code_not_found());
    };
    if claimed.is_some() {
        return Err(ApiError::conflict(
            "device_in_use",
            "that device belongs to a screen already",
        ));
    }
    super::api_keys::release_attempt(&s, budget, &p.subject);
    let mut v = serde_json::json!({
        "kind": kind,
        "model": model,
        "device_name": device_name,
        "code": code,
    });
    if let Some(screen) = &screen {
        if let Some(same) = same_network(&s, screen, ip.as_deref()).await {
            v["same_network"] = serde_json::json!(same);
        }
    }
    Ok(Json(v))
}

/// `POST /v1/pairing/claim` with `replace_screen_id`. Replaces a screen's device atomically.
/// Revokes the old token as it binds the new one. No two devices are live at once.
async fn claim_replace(
    s: &AppState,
    p: &Principal,
    input: Claim,
    screen_id: String,
) -> ApiResult<(StatusCode, Json<serde_json::Value>)> {
    let screen = replace_target(s, p, &screen_id).await?;
    super::api_keys::reserve(s, "repair", &p.subject, 5)?;
    let code = normalize_code(&input.code);
    let pairing: Option<(String, String, Option<String>, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT id, kind, node_id, requester_ip, device_name FROM pairings WHERE code = ? AND expires_at > ? ORDER BY created_at DESC LIMIT 1",
    )
    .bind(&code)
    .bind(now())
    .fetch_optional(&s.db)
    .await?;
    let Some((pairing_id, kind, claimed, ip, device_name)) = pairing else {
        return Err(code_not_found());
    };
    if claimed.is_some() {
        return Err(ApiError::conflict(
            "device_in_use",
            "that device belongs to a screen already",
        ));
    }
    super::api_keys::release_attempt(s, "repair", &p.subject);
    if kind != "single" {
        return Err(ApiError::unprocessable(
            "replace_needs_screen_device",
            "this code is from a Mac or iPad node, not a single-screen device such as an Apple TV",
        ));
    }
    // A different network is allowed when the admin types the screen's name.
    if same_network(s, &screen, ip.as_deref()).await == Some(false)
        && input.confirm_screen_name.as_deref().map(str::trim) != Some(screen.name.as_str())
    {
        return Err(ApiError::unprocessable(
            "different_network",
            "the new device is on a different network: type the screen's name to confirm",
        ));
    }
    let name = match input.name.trim() {
        "" => device_name.unwrap_or_else(|| screen.name.clone()),
        n => n.to_string(),
    };

    let node_id = new_id();
    let created = now();
    let old_node = screen.node_id.clone();
    let audience = match &old_node {
        Some(n) => s.node_spaces(n).await,
        None => vec![],
    };
    // The old device's other jobs go too, so the caller needs rights over all its spaces.
    if old_node.is_some() {
        access::require_device_admin(p, &reach::without_everyone(s, &audience).await?)?;
    }
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    crate::auth::require_fresh_key_conn(&mut tx, p).await?;
    // Read the screen's current spaces inside the tx; the screen may have moved.
    let spaces: Vec<String> = sqlx::query_scalar(
        "SELECT space_id FROM screen_spaces WHERE screen_id = ? ORDER BY space_id",
    )
    .bind(&screen_id)
    .fetch_all(&mut *tx)
    .await?;
    let target_spaces = reach::without_everyone(s, &spaces).await?;
    if target_spaces.is_empty() {
        crate::auth::require_fresh_org_admin_conn(&mut tx, s, p).await?;
    } else {
        for sid_space in &target_spaces {
            crate::auth::require_fresh_space_role_conn(
                &mut tx,
                s,
                p,
                sid_space,
                crate::auth::SpaceRole::Admin,
            )
            .await?;
        }
        if p.kind == crate::auth::Kind::User {
            crate::auth::require_fresh_user_conn(&mut tx, p).await?;
        }
    }
    if old_node.is_some() {
        let old_spaces = reach::without_everyone(s, &audience).await?;
        if old_spaces.is_empty() {
            crate::auth::require_fresh_org_admin_conn(&mut tx, s, p).await?;
        } else {
            for sid_space in &old_spaces {
                crate::auth::require_fresh_space_role_conn(
                    &mut tx,
                    s,
                    p,
                    sid_space,
                    crate::auth::SpaceRole::Admin,
                )
                .await?;
            }
            if p.kind == crate::auth::Kind::User {
                crate::auth::require_fresh_user_conn(&mut tx, p).await?;
            }
        }
    }
    if target_spaces.is_empty() && old_node.is_none() && p.kind == crate::auth::Kind::User {
        crate::auth::require_fresh_user_conn(&mut tx, p).await?;
    }
    if let Some(old) = &old_node {
        super::nodes::tombstone(&mut tx, old, "replaced").await?;
        sqlx::query("DELETE FROM assignments WHERE node_id = ?")
            .bind(old)
            .execute(&mut *tx)
            .await?;
    }
    let outputs = serde_json::to_string(&[Output {
        key: "main".into(),
        kind: OutputKind::Display,
        name: "Main".into(),
        role: OutputRole::Program,
        screen_id: Some(screen_id.clone()),
        format: None,
        audio_device: None,
        supported_formats: None,
    }])?;
    sqlx::query("INSERT INTO nodes (id, name, token_hash, outputs, single, mode, created_at, created_by) VALUES (?, ?, ?, ?, 1, 'player', ?, ?)")
        .bind(&node_id)
        .bind(&name)
        .bind(format!("{PENDING_TOKEN}{node_id}"))
        .bind(outputs)
        .bind(&created)
        .bind(&p.subject)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE screens SET node_id = ? WHERE id = ?")
        .bind(&node_id)
        .bind(&screen_id)
        .execute(&mut *tx)
        .await?;
    if let Some(old) = &old_node {
        sqlx::query("DELETE FROM nodes WHERE id = ?")
            .bind(old)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query(
        "INSERT INTO assignments (node_id, output_key, job, screen_id, updated_by, updated_at) VALUES (?, 'main', 'program', ?, 'pairing', ?)",
    )
    .bind(&node_id)
    .bind(&screen_id)
    .bind(&created)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE nodes SET assignments_version = 1, applied_assignments_version = 1 WHERE id = ?",
    )
    .bind(&node_id)
    .execute(&mut *tx)
    .await?;
    for space in &spaces {
        sqlx::query(
            "INSERT INTO node_spaces (node_id, space_id) SELECT ?, id FROM spaces WHERE id = ? AND NOT everyone",
        )
        .bind(&node_id)
        .bind(space)
        .execute(&mut *tx)
        .await?;
    }
    let res = sqlx::query(
        "UPDATE pairings SET node_id = ?, screen_id = ?, replaced = 1 WHERE id = ? AND node_id IS NULL",
    )
    .bind(&node_id)
    .bind(&screen_id)
    .bind(&pairing_id)
    .execute(&mut *tx)
    .await?;
    if res.rows_affected() == 0 {
        return Err(code_not_found());
    }
    tx.commit().await?;

    if let Some(old) = &old_node {
        s.forget_device_tokens(old);
        s.node_statuses.lock().remove(old);
        s.hub.send_node(
            old,
            &serde_json::json!({ "type": "unpaired", "reason": "replaced" }),
        );
        s.hub.close_node(old);
        s.hub.broadcast_spaces(
            &audience,
            &serde_json::json!({ "type": "node_updated", "node_id": old }),
        );
    }
    s.statuses.lock().remove(&screen_id);
    super::screens::node_updated(s, &node_id).await;
    let offline = super::screens::offline_message(s, &screen_id).await;
    s.broadcast_screen(&screen_id, &offline).await;
    super::screens::broadcast_screen_updated(s, &screen_id).await;
    let detail =
        serde_json::json!({ "old_node_id": old_node, "new_node_id": node_id, "by": "studio" });
    let w = World::load(s).await?;
    notices::log(
        s,
        &screen_id,
        "device_replaced",
        &Actor::of(p, &w, &screen_id),
        detail.clone(),
    )
    .await;
    crate::audit::record(
        s,
        Some(p),
        "screen.device_replaced",
        Some(&screen_id),
        detail,
    )
    .await;
    let row = super::screens::fetch_row(s, &screen_id).await?;
    Ok((
        StatusCode::CREATED,
        Json(serde_json::to_value(
            super::screens::screen_from_row(s, Some(p), row).await?,
        )?),
    ))
}

#[derive(Deserialize)]
pub struct PollQuery {
    secret: Option<String>,
}

#[derive(Deserialize)]
pub struct PollBody {
    secret: String,
}

/// The pairing secret may travel in the query (old apps), a header, or a POST body.
fn poll_secret(query: Option<String>, headers: &HeaderMap) -> Option<String> {
    let header = headers
        .get("x-pairing-secret")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .or_else(|| {
            headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
                .map(str::to_string)
        });
    query.or(header)
}

#[derive(sqlx::FromRow)]
struct PairingRow {
    secret_hash: String,
    expires_at: String,
    node_id: Option<String>,
    screen_id: Option<String>,
    replaced: bool,
    /// Legacy token stored before hand-over. Delivered once and cleared.
    device_token: Option<String>,
}

pub async fn poll(
    State(s): State<AppState>,
    Path(id): Path<String>,
    ApiQuery(q): ApiQuery<PollQuery>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let secret = poll_secret(q.secret, &headers).ok_or_else(ApiError::not_found)?;
    poll_response(&s, &id, &secret).await
}

/// Same as `poll`, with the secret in the body instead of the URL.
pub async fn poll_post(
    State(s): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<PollBody>,
) -> ApiResult<Response> {
    poll_response(&s, &id, &body.secret).await
}

async fn poll_response(s: &AppState, id: &str, secret: &str) -> ApiResult<Response> {
    let row: PairingRow =
        sqlx::query_as("SELECT secret_hash, expires_at, node_id, screen_id, replaced, device_token FROM pairings WHERE id = ?")
            .bind(id)
            .fetch_optional(&s.db)
            .await?
            .ok_or_else(ApiError::not_found)?;
    let given = sha256_hex(secret.as_bytes());
    if !bool::from(given.as_bytes().ct_eq(row.secret_hash.as_bytes())) {
        return Err(ApiError::not_found());
    }
    if let Some(node_id) = row.node_id {
        let mut v = serde_json::json!({ "status": "claimed", "node_id": node_id });
        // Hand-off screen shows "Screen added", name, org, theme, and logos.
        let node_name: Option<String> = sqlx::query_scalar("SELECT name FROM nodes WHERE id = ?")
            .bind(&node_id)
            .fetch_optional(&s.db)
            .await?;
        v["node_name"] = serde_json::json!(node_name);
        v["org_name"] = serde_json::json!(s.org_name());
        if row.replaced {
            v["replaced"] = serde_json::json!(true);
        }
        let mut spaces = vec![];
        // Spaces claimed for a screen, or future screens on a node.
        let node_spaces = s.node_spaces(&node_id).await;
        if let Some(screen_id) = row.screen_id {
            let name: Option<String> = sqlx::query_scalar("SELECT name FROM screens WHERE id = ?")
                .bind(&screen_id)
                .fetch_optional(&s.db)
                .await?;
            if let Some(name) = name {
                v["screen_name"] = serde_json::json!(name);
            }
            spaces = reach::screen_space_ids(&s, &screen_id).await?;
            v["screen_id"] = serde_json::json!(screen_id);
        }
        let mut claimed: Vec<String> = if spaces.is_empty() {
            node_spaces
        } else {
            spaces.clone()
        };
        claimed.sort();
        v["space_ids"] = serde_json::json!(claimed);
        v["theme"] = serde_json::json!(super::device::theme_for(&s, &claimed).await?);
        v["logos"] = super::device::logos_json(&s, &claimed).await?;
        // Mint a token at hand-over and store only its hash. Racing polls get one token.
        let token = random_token(32);
        let taken = sqlx::query("UPDATE nodes SET token_hash = ? WHERE id = ? AND token_hash = ?")
            .bind(sha256_hex(token.as_bytes()))
            .bind(&node_id)
            .bind(format!("{PENDING_TOKEN}{node_id}"))
            .execute(&s.db)
            .await?
            .rows_affected();
        if taken > 0 {
            sqlx::query("UPDATE pairings SET token_delivered = 1 WHERE id = ?")
                .bind(id)
                .execute(&s.db)
                .await?;
            v["device_token"] = serde_json::json!(token);
        } else if let Some(old) = &row.device_token {
            // Legacy pairings hold a token. Deliver it once and clear it.
            let cleared = sqlx::query("UPDATE pairings SET device_token = NULL, token_delivered = 1 WHERE id = ? AND device_token IS NOT NULL")
                .bind(id)
                .execute(&s.db)
                .await?
                .rows_affected();
            if cleared > 0 {
                v["device_token"] = serde_json::json!(old);
            }
        }
        return Ok(no_store(Json(v).into_response()));
    }
    if row.expires_at.as_str() < now().as_str() {
        return Ok(no_store(
            Json(serde_json::json!({ "status": "expired" })).into_response(),
        ));
    }
    Ok(no_store(
        Json(serde_json::json!({ "status": "pending" })).into_response(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_alphabet_has_no_lookalikes() {
        assert_eq!(ALPHABET.len(), 30);
        for c in "01OILQ".bytes() {
            assert!(!ALPHABET.contains(&c), "{}", c as char);
        }
        let mut seen = std::collections::HashSet::new();
        assert!(ALPHABET
            .iter()
            .all(|c| seen.insert(*c) && c.is_ascii_alphanumeric()));
    }

    #[test]
    fn codes_ignore_case_spaces_and_dashes() {
        assert_eq!(normalize_code(" h7k 4pw "), "H7K4PW");
        assert_eq!(normalize_code("h7k-4pw"), "H7K4PW");
        assert_eq!(normalize_code("H7K\t- 4 PW"), "H7K4PW");
        assert!(is_code_shaped("H7K4PW"));
        assert!(!is_code_shaped("H7K4P"), "too short");
        assert!(!is_code_shaped("H7K4PWX"), "too long");
        assert!(!is_code_shaped("H7K4P0"), "0 is not in the alphabet");
        assert!(!is_code_shaped("H7K4PL"), "L is not in the alphabet");
        assert!(
            !is_code_shaped("H7K 4PW"),
            "spaces are removed before the check"
        );
    }
}
