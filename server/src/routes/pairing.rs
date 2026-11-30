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
    auth::{Principal, Role},
    error::{ApiError, ApiJson, ApiResult},
    models::{Output, OutputKind, OutputRole},
    notices::{self, Actor},
    reach::{self, World},
    state::AppState,
    util::{new_id, now, random_token, sha256_hex},
};

const ALPHABET: &[u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";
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
            (0..6)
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
    sqlx::query("INSERT INTO pairings (id, code, secret_hash, expires_at, kind, mode, created_at, requester_ip) VALUES (?, ?, ?, ?, ?, ?, ?, ?)")
        .bind(&id)
        .bind(&code)
        .bind(sha256_hex(secret.as_bytes()))
        .bind(&expires_at)
        .bind(kind)
        .bind(mode.as_str())
        .bind(now())
        .bind(&ip)
        .execute(&s.db)
        .await?;
    Ok((
        StatusCode::CREATED,
        Json(Session {
            pairing_id: id,
            code,
            secret,
            expires_at,
        }),
    ))
}

#[derive(Deserialize)]
pub struct Claim {
    code: String,
    name: String,
    #[serde(default)]
    content_group_ids: Option<Vec<String>>,
    playlist_id: Option<String>,
}

pub async fn claim(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<Claim>,
) -> ApiResult<(StatusCode, Json<serde_json::Value>)> {
    // People pair players; a control surface's key has no business adding screens.
    if !p.is_editor_anywhere() || p.is_device() || p.is_key() {
        return Err(ApiError::forbidden());
    }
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
    let code = input.code.trim().to_uppercase();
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
    // An empty content group list says nothing, and Studio sends one for every pairing that is not a single screen.
    if !single
        && (input.playlist_id.is_some()
            || input
                .content_group_ids
                .as_ref()
                .is_some_and(|t| !t.is_empty()))
    {
        return Err(ApiError::bad_request(
            "content_group_ids and playlist_id only apply to single-screen pairings",
        )
        .because("single_screen_only"));
    }
    let content_groups =
        reach::check_content_groups(&s, input.content_group_ids.as_deref().unwrap_or_default())
            .await?;
    let w = World::load(&s).await?;
    if single && !p.server_admin {
        // An editor's new screen must land in their reach, with only content groups their teams hold.
        let held = |t: &String| {
            p.memberships
                .iter()
                .any(|m| m.role >= Role::Editor && w.team_holds(&m.team_id, t))
        };
        if let Some(t) = content_groups.iter().find(|t| !held(t)) {
            return Err(ApiError::unprocessable(
                "invalid_content_group",
                format!("content group {t} is not held by a team you edit"),
            )
            .because("content_group_not_editable")
            .with("content_group", t));
        }
        let reached = p.memberships.iter().any(|m| {
            m.role >= Role::Editor
                && w.teams.get(&m.team_id).is_some_and(|team| {
                    content_groups
                        .iter()
                        .any(|t| team.content_groups.contains(t))
                        || (team.all && !content_groups.is_empty())
                })
        });
        if !reached {
            return Err(ApiError::unprocessable(
                "content_group_required",
                "give the screen at least one content group a team you edit holds",
            ));
        }
    }
    if let Some(pid) = &input.playlist_id {
        let shares = w
            .playlist_content_groups
            .get(pid)
            .is_some_and(|pt| content_groups.iter().any(|t| pt.contains(t)));
        if !access::can_edit_playlist(&p, &w, pid) {
            return Err(access::playlist_not_team(&w, pid));
        }
        if !shares {
            return Err(ApiError::unprocessable(
                "playlist_unavailable",
                "playlist is not available on this screen",
            )
            .because("not_on_screen")
            .with("playlist", pid)
            .with("content_groups", &content_groups));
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
        for t in &content_groups {
            sqlx::query(
                "INSERT INTO screen_content_groups (screen_id, content_group_id) VALUES (?, ?)",
            )
            .bind(sid)
            .bind(t)
            .execute(&mut *tx)
            .await?;
        }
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
    s.hub
        .broadcast_all(&serde_json::json!({ "type": "node_updated", "node_id": node_id }));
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
            notices::sync_ungrouped(&s, &sid).await?;
            let row = super::screens::fetch_row(&s, &sid).await?;
            serde_json::to_value(super::screens::to_screen(&s, row).await?)?
        }
        None => serde_json::to_value(
            super::nodes::to_node(&s, super::nodes::fetch_row(&s, &node_id).await?).await?,
        )?,
    };
    Ok((StatusCode::CREATED, Json(body)))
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
    /// Only set on rows written before tokens were minted at hand-over; delivered once and cleared.
    device_token: Option<String>,
}

pub async fn poll(
    State(s): State<AppState>,
    Path(id): Path<String>,
    ApiQuery(q): ApiQuery<PollQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    let row: PairingRow =
        sqlx::query_as("SELECT secret_hash, expires_at, node_id, screen_id, device_token FROM pairings WHERE id = ?")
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
        if let Some(screen_id) = row.screen_id {
            v["screen_id"] = serde_json::json!(screen_id);
        }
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
