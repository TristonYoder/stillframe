use crate::error::ApiQuery;
use axum::{
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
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
    util::{new_id, now, random_token, sha256_hex},
};

/// Pairing code characters: no 0, O, 1, I, L or Q (look-alikes of each other or of digits), 30 in all.
pub const ALPHABET: &[u8] = b"23456789ABCDEFGHJKMNPRSTUVWXYZ";
/// Characters in a pairing code. Clients show it as 3 + 3 (`H7K 4PW`); it is stored and compared without the space.
pub const CODE_LEN: usize = 6;

/// A code as typed or scanned: upper case, without spaces or dashes. Anything else is left for the lookup to refuse.
pub fn normalize_code(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .flat_map(char::to_uppercase)
        .collect()
}

/// Whether `code` (already normalised) has the shape of a code this server makes.
pub fn is_code_shaped(code: &str) -> bool {
    code.len() == CODE_LEN && code.bytes().all(|b| ALPHABET.contains(&b))
}
const MAX_PENDING_PAIRINGS: i64 = 200;
const MAX_PENDING_PER_IP: i64 = 10;
/// `nodes.token_hash` of a node whose device has not yet collected its token.
const PENDING_TOKEN: &str = "pending:";

#[derive(Serialize)]
pub struct Session {
    pairing_id: String,
    code: String,
    secret: String,
    expires_at: String,
    /// `<public_url>/claim?code=<CODE>`, only when the server has a public URL. The TV shows it as a QR code.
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
    /// What the device is, so an admin replacing a screen's device can check the right TV is on the other end.
    model: Option<String>,
    device_name: Option<String>,
}

/// A device's own words about itself are shown to admins: trimmed and kept short.
fn short(s: Option<String>) -> Option<String> {
    s.map(|v| v.trim().chars().take(80).collect::<String>())
        .filter(|v| !v.is_empty())
}

/// The body is optional: an absent body (or `kind: "single"`) pairs a single-screen device such as an Apple TV.
pub async fn start(
    State(s): State<AppState>,
    parts: axum::http::request::Parts,
    body: Bytes,
) -> ApiResult<(StatusCode, Json<Session>)> {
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
    // Unauthenticated, so bounded: a flood must not fill the table.
    let (pending,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM pairings WHERE expires_at > ? AND node_id IS NULL")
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
        let others: Vec<(String,)> = sqlx::query_as("SELECT requester_ip FROM pairings WHERE requester_ip IS NOT NULL AND expires_at > ? AND node_id IS NULL").bind(now()).fetch_all(&s.db).await?;
        let mine = others
            .iter()
            .filter(|(o,)| super::device_auth::same_source(o, ip))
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
        let (taken,): (i64,) =
            sqlx::query_as("SELECT COUNT(*) FROM pairings WHERE code = ? AND expires_at > ?")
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
    Ok((
        StatusCode::CREATED,
        Json(Session {
            pairing_id: id,
            code,
            secret,
            expires_at,
            claim_url,
        }),
    ))
}

#[derive(Deserialize)]
pub struct Claim {
    code: String,
    /// The new device's name. Required for a new screen; with `replace_screen_id` it defaults to the screen's name.
    #[serde(default)]
    name: String,
    /// Bind the device to this existing screen instead of making one. The screen's old device, if any, is
    /// disconnected in the same transaction.
    #[serde(default)]
    replace_screen_id: Option<String>,
    /// Replacing from a different network than the old device: the admin has typed the screen's name to say so.
    #[serde(default)]
    confirm_screen_name: Option<String>,
    /// Spaces for the new screen, and for screens the device makes later.
    #[serde(default)]
    space_ids: Option<Vec<String>>,
    playlist_id: Option<String>,
}

pub async fn claim(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<Claim>,
) -> ApiResult<(StatusCode, Json<serde_json::Value>)> {
    // People pair players; a control surface's key has no business adding screens.
    if p.is_device() || p.is_key() {
        return Err(ApiError::forbidden());
    }
    if let Some(screen_id) = input.replace_screen_id.clone() {
        return claim_replace(&s, &p, input, screen_id).await;
    }
    access::require_pair(&p, None)?;
    if input.name.trim().is_empty() {
        return Err(ApiError::bad_request("name must not be empty").because("name_empty"));
    }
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
    // Wrong codes are counted per person, like key claims (but kept apart from them).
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
        // What the screen will be in once it exists.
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
    let mut tx = s.db.begin().await?;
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
        .bind(input.name.trim())
        // No token exists yet: it is made when the device collects it, so none is ever stored. This value is not a hash of anything.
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
            .bind(input.name.trim())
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
    s.broadcast_node(
        &node_id,
        &serde_json::json!({ "type": "node_updated", "node_id": node_id }),
    )
    .await;
    let body = match screen_id {
        Some(sid) => {
            let w = World::load(&s).await?;
            notices::log(
                &s,
                &sid,
                "created",
                &Actor::of(&p, &w, &sid),
                serde_json::json!({ "name": input.name.trim(), "node_id": node_id }),
            )
            .await;
            notices::sync_spaceless(&s, &sid).await?;
            // The new screen is a member of the automatic groups, and may meet their schedules.
            crate::schedule::refresh_clashes(&s, Some(&p)).await?;
            let row = super::screens::fetch_row(&s, &sid).await?;
            serde_json::to_value(super::screens::to_screen(&s, Some(&p), row).await?)?
        }
        None => serde_json::to_value(
            super::nodes::to_node(&s, super::nodes::fetch_row(&s, &node_id).await?).await?,
        )?,
    };
    Ok((StatusCode::CREATED, Json(body)))
}

/// The old device's last address and the new one's: only a hint that they are on one network.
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

/// An admin of the screen, with the screen's spaces. 404 for a screen that does not exist.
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
    // One wording for never existed and timed out, so nobody can probe for valid codes.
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

/// What is waiting behind a code, before it is claimed. Without `replace_screen_id` (adding a device), so the client
/// knows whether it is one screen or a device with its own outputs. With it, the check step of replacing a screen's
/// device, which also says whether old and new look to be on one network. Wrong codes count against the budget of
/// whichever claim follows.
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

/// `POST /v1/pairing/claim` with `replace_screen_id`: the new device takes over an existing screen. The old device's
/// token is revoked in the same transaction that binds the new one, so two devices are never live at once.
async fn claim_replace(
    s: &AppState,
    p: &Principal,
    input: Claim,
    screen_id: String,
) -> ApiResult<(StatusCode, Json<serde_json::Value>)> {
    let screen = replace_target(s, p, &screen_id).await?;
    let spaces = reach::screen_space_ids(s, &screen_id).await?;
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
    // A different network is allowed, but the admin says so by typing the screen's name.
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
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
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
    s.broadcast_node(
        &node_id,
        &serde_json::json!({ "type": "node_updated", "node_id": node_id }),
    )
    .await;
    let offline = super::screens::offline_message(s, &screen_id).await;
    s.broadcast_screen(&screen_id, &offline).await;
    s.broadcast_screen(
        &screen_id,
        &serde_json::json!({ "type": "screen_updated", "screen_id": screen_id }),
    )
    .await;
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
            super::screens::to_screen(s, Some(p), row).await?,
        )?),
    ))
}

#[derive(Deserialize)]
pub struct PollQuery {
    secret: String,
}

#[derive(sqlx::FromRow)]
struct PairingRow {
    secret_hash: String,
    expires_at: String,
    node_id: Option<String>,
    screen_id: Option<String>,
    replaced: bool,
    /// Only set on rows written before tokens were minted at hand-over; delivered once and cleared.
    device_token: Option<String>,
}

pub async fn poll(
    State(s): State<AppState>,
    Path(id): Path<String>,
    ApiQuery(q): ApiQuery<PollQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    let row: PairingRow =
        sqlx::query_as("SELECT secret_hash, expires_at, node_id, screen_id, replaced, device_token FROM pairings WHERE id = ?")
            .bind(&id)
            .fetch_optional(&s.db)
            .await?
            .ok_or_else(ApiError::not_found)?;
    let given = sha256_hex(q.secret.as_bytes());
    if !bool::from(given.as_bytes().ct_eq(row.secret_hash.as_bytes())) {
        return Err(ApiError::not_found());
    }
    if let Some(node_id) = row.node_id {
        let mut v = serde_json::json!({ "status": "claimed", "node_id": node_id });
        // What the hand-off screen shows ("Screen added", the name, the org), and its theme and logos.
        let node_name: Option<(String,)> = sqlx::query_as("SELECT name FROM nodes WHERE id = ?")
            .bind(&node_id)
            .fetch_optional(&s.db)
            .await?;
        v["node_name"] = serde_json::json!(node_name.map(|(n,)| n));
        v["org_name"] = serde_json::json!(s.org_name());
        if row.replaced {
            v["replaced"] = serde_json::json!(true);
        }
        let mut spaces = vec![];
        // The spaces the device was claimed into: the screen's, else (a node) those its future screens start in.
        let node_spaces = s.node_spaces(&node_id).await;
        if let Some(screen_id) = row.screen_id {
            let name: Option<(String,)> = sqlx::query_as("SELECT name FROM screens WHERE id = ?")
                .bind(&screen_id)
                .fetch_optional(&s.db)
                .await?;
            if let Some((name,)) = name {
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
        // The token is made now, at hand-over, and only its hash is stored. The update only matches a node that has not
        // collected one, so two polls racing get one token between them.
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
                .bind(&id)
                .execute(&s.db)
                .await?;
            v["device_token"] = serde_json::json!(token);
        } else if let Some(old) = &row.device_token {
            // A pairing made before this change still holds its token: hand it over once and clear it.
            let cleared = sqlx::query("UPDATE pairings SET device_token = NULL, token_delivered = 1 WHERE id = ? AND device_token IS NOT NULL")
                .bind(&id)
                .execute(&s.db)
                .await?
                .rows_affected();
            if cleared > 0 {
                v["device_token"] = serde_json::json!(old);
            }
        }
        return Ok(Json(v));
    }
    if row.expires_at.as_str() < now().as_str() {
        return Ok(Json(serde_json::json!({ "status": "expired" })));
    }
    Ok(Json(serde_json::json!({ "status": "pending" })))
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
