use std::{collections::HashMap, time::Duration};

use axum::response::IntoResponse;
use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        State,
    },
    http::{header, HeaderMap},
    response::Response,
};
use serde::Deserialize;
use serde_json::json;
use tokio::time::{interval_at, Instant};

use crate::{
    auth::Principal,
    error::ApiError,
    hub::Out,
    metrics::Client,
    models::{NodeStatus, OutputStatus, ScreenStatus},
    reports::ScreenReport,
    state::AppState,
    util::now,
};

/// Max socket message and frame size. Larger payloads are rejected.
const MAX_MESSAGE: usize = 64 * 1024;
/// Max time for one client write. Stopped readers can't hold a connection forever.
const SEND_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

async fn send(sock: &mut WebSocket, m: Message) -> bool {
    tokio::time::timeout(SEND_TIMEOUT, sock.send(m))
        .await
        .is_ok_and(|r| r.is_ok())
}

/// Per-socket rate limit allows `RATE` messages per second with burst `BURST`.
/// `CLOSE_AFTER` consecutive dropped messages close the connection.
const RATE: f64 = 20.0;
const BURST: f64 = 60.0;
const CLOSE_AFTER: u32 = 600;

enum Admit {
    Yes,
    Drop,
    Close,
}

struct RateLimiter {
    tokens: f64,
    at: std::time::Instant,
    dropped: u32,
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self {
            tokens: BURST,
            at: std::time::Instant::now(),
            dropped: 0,
        }
    }
}

impl RateLimiter {
    fn admit(&mut self) -> Admit {
        let now = std::time::Instant::now();
        self.tokens = (self.tokens + now.duration_since(self.at).as_secs_f64() * RATE).min(BURST);
        self.at = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            self.dropped = 0;
            return Admit::Yes;
        }
        self.dropped += 1;
        if self.dropped >= CLOSE_AFTER {
            Admit::Close
        } else {
            Admit::Drop
        }
    }
}

/// Open sockets one guest link may hold: a phone, a second tab and a reconnect.
const MAX_GUEST_SOCKETS: usize = 3;
/// How long a guest socket trusts its last look at the link. Revoking closes it at once.
const LINK_CHECK_FOR: Duration = Duration::from_secs(2);

/// A screen's report is saved at most this often.
const REPORT_EVERY: Duration = Duration::from_secs(30);

/// Outputs a node may report.
const MAX_OUTPUTS: usize = 64;

fn too_many_sockets() -> ApiError {
    ApiError::new(
        axum::http::StatusCode::TOO_MANY_REQUESTS,
        "too_many_sockets",
        "Too many open connections for this account. Close some apps or tabs and try again.",
    )
}

pub async fn upgrade(
    State(s): State<AppState>,
    p: Principal,
    headers: HeaderMap,
    up: WebSocketUpgrade,
) -> Response {
    let agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let client = Client::of(p.is_device(), p.is_guest(), agent);
    // Connecting costs a broadcast to every viewer, so it has a budget too.
    if let Err(e) = crate::limits::admit_connect(&s, &p) {
        return e.into_response();
    }
    // Key sockets count toward the key creator's limit, like that person's own sessions.
    let cap = match p.is_guest() {
        true => s.cfg.max_user_sockets.min(MAX_GUEST_SOCKETS),
        false => s.cfg.max_user_sockets,
    };
    if !p.is_device() && s.hub.user_sockets(p.person()) >= cap {
        return too_many_sockets().into_response();
    }
    up.max_message_size(MAX_MESSAGE)
        .max_frame_size(MAX_MESSAGE)
        .on_upgrade(move |sock| async move {
            let _counted = s.count_socket(client);
            if p.is_device() {
                device_socket(s, p, sock).await;
            } else if p.is_guest() {
                guest_socket(s, p, sock).await;
            } else {
                user_socket(s, p, sock).await;
            }
        })
}

#[derive(Deserialize)]
struct ClientMessage {
    #[serde(rename = "type")]
    kind: String,
    screen_id: Option<String>,
    status: Option<ScreenStatus>,
    report: Option<ScreenReport>,
    outputs: Option<Vec<OutputStatus>>,
    /// Assignments version the device is running. Studio shows it as Applied.
    assignments_version: Option<i64>,
}

async fn node_screens(s: &AppState, node_id: &str) -> crate::error::ApiResult<Vec<String>> {
    super::nodes::screen_ids(s, node_id).await
}

async fn device_socket(s: AppState, p: Principal, mut sock: WebSocket) {
    let Some(node_id) = p.node_id.clone() else {
        return;
    };
    let (conn, mut rx) = s.hub.register_node(&node_id);
    touch_last_seen(&s, &node_id).await;
    note_heard(&s, &node_id, &now()).await;
    let mut screens = node_screens(&s, &node_id).await.unwrap_or_default();
    crate::assignments::refresh_subscriptions(&s, &node_id).await;
    s.broadcast_node(
        &node_id,
        &json!({ "type": "node_online", "node_id": node_id }),
    )
    .await;
    for id in &screens {
        s.hub.send_subscribers(
            id,
            Some(&node_id),
            &json!({ "type": "screen_online", "screen_id": id }),
        );
    }
    for id in &screens {
        s.broadcast_screen(id, &json!({ "type": "screen_online", "screen_id": id }))
            .await;
    }
    let hello = json!({ "type": "hello", "server_id": s.server_id }).to_string();
    let mut alive = send(&mut sock, Message::Text(hello.into())).await;

    let mut shutdown = s.shutdown.subscribe();
    let mut tick = interval_at(
        Instant::now() + Duration::from_secs(20),
        Duration::from_secs(20),
    );
    let mut last_write = std::time::Instant::now();
    // The last frame of any kind, pongs included: when, and when that was saved.
    let (mut heard, mut heard_at, mut saved) = (Instant::now(), now(), Instant::now());
    let mut reported_info = (None, None, None);
    let mut applied_version = -1;
    let mut reported: HashMap<String, Instant> = HashMap::new();
    let mut limiter = RateLimiter::default();
    while alive {
        tokio::select! {
            out = rx.recv() => match out {
                Some(Out::Msg(text)) => alive = send(&mut sock, Message::Text(text.into())).await,
                Some(Out::Close) | None => {
                    let _ = send(&mut sock, Message::Close(None)).await;
                    alive = false;
                }
            },
            msg = sock.recv() => match msg.inspect(|m| if m.is_ok() {
                (heard, heard_at) = (Instant::now(), now());
            }) {
                Some(Ok(Message::Text(text))) => {
                    // Too-frequent reports are dropped. Sustained flooding closes the socket.
                    match limiter.admit() {
                        Admit::Yes => {}
                        Admit::Drop => continue,
                        Admit::Close => {
                            tracing::warn!(node_id, "closing a device socket that is flooding");
                            alive = false;
                            continue;
                        }
                    }
                    let Ok(m) = serde_json::from_str::<ClientMessage>(&text) else { continue };
                    if let Some(v) = m.assignments_version {
                        if v != applied_version {
                            applied_version = v;
                            record_applied_version(&s, &node_id, v).await;
                        }
                    }
                    match m.kind.as_str() {
                        "status" => {
                            let Some(mut status) = m.status else { continue };
                            status.clip();
                            // Ownership comes from screens table, not connect list. A query failure keeps current list.
                            let Ok(current) = node_screens(&s, &node_id).await else {
                                continue;
                            };
                            for id in screens.iter().filter(|id| !current.contains(id)) {
                                s.statuses.lock().remove(id);
                            }
                            screens = current;
                            let screen_id = match &m.screen_id {
                                Some(id) if screens.contains(id) => id.clone(),
                                Some(_) => continue,
                                None if screens.len() == 1 => screens[0].clone(),
                                None => continue,
                            };
                            status.updated_at = Some(now());
                            let previous = s.statuses.lock().get(&screen_id).cloned();
                            status.stamp_progress(previous.as_ref(), now());
                            let info = (status.model.clone(), status.os_version.clone(), status.app_version.clone());
                            s.statuses.lock().insert(screen_id.clone(), status.clone());
                            let msg = json!({ "type": "screen_status", "screen_id": screen_id, "status": status });
                            s.broadcast_screen(&screen_id, &msg).await;
                            s.hub.send_subscribers(&screen_id, Some(&node_id), &msg);
                            if info != (None, None, None) && info != reported_info {
                                reported_info = info.clone();
                                record_device_info(&s, &node_id, &info).await;
                            }
                            if last_write.elapsed() > Duration::from_secs(30) {
                                last_write = std::time::Instant::now();
                                touch_last_seen(&s, &node_id).await;
                            }
                        }
                        "screen_report" => {
                            let (Some(report), Some(screen_id)) = (m.report, m.screen_id) else {
                                continue;
                            };
                            if reported.get(&screen_id).is_some_and(|at| at.elapsed() < REPORT_EVERY) {
                                continue;
                            }
                            // Only a screen of this node; asked again, as screens move.
                            if !node_screens(&s, &node_id).await.is_ok_and(|ids| ids.contains(&screen_id)) {
                                continue;
                            }
                            reported.insert(screen_id.clone(), Instant::now());
                            if let Err(e) = crate::reports::record(&s, &screen_id, report).await {
                                tracing::warn!("saving a screen report: {e}");
                            }
                        }
                        "node_status" => {
                            let Some(mut outputs) = m.outputs else { continue };
                            outputs.truncate(MAX_OUTPUTS);
                            outputs.iter_mut().for_each(crate::models::OutputStatus::clip);
                            let status = NodeStatus { outputs, updated_at: now() };
                            s.node_statuses.lock().insert(node_id.clone(), status.clone());
                            let msg = json!({
                                "type": "node_status", "node_id": node_id,
                                "outputs": status.outputs, "updated_at": status.updated_at,
                            });
                            s.broadcast_node(&node_id, &msg).await;
                        }
                        _ => {}
                    }
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => alive = false,
                Some(Ok(_)) => {}
            },
            _ = tick.tick() => {
                alive = send(&mut sock, Message::Ping(Default::default())).await;
                if saved.elapsed() >= Duration::from_secs(15) {
                    saved = Instant::now();
                    note_heard(&s, &node_id, &heard_at).await;
                }
            }
            // A TV that lost power closes nothing; silence is the only sign.
            _ = tokio::time::sleep_until(heard + s.cfg.device_idle) => alive = false,
            _ = shutdown.changed() => {
                let _ = send(&mut sock, Message::Close(None)).await;
                alive = false;
            }
        }
    }

    note_heard(&s, &node_id, &heard_at).await;
    if s.hub.unregister_node(&node_id, conn) {
        s.node_statuses.lock().remove(&node_id);
        touch_last_seen(&s, &node_id).await;
        // Union cached screens with a fresh read. Failed reads must not skip offline.
        let mut ids = screens;
        if let Ok(current) = node_screens(&s, &node_id).await {
            for id in current {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        for id in ids {
            s.statuses.lock().remove(&id);
            // `last_seen_at` is when the screen's device was last heard from.
            let msg = super::screens::offline_message(&s, &id).await;
            s.broadcast_screen(&id, &msg).await;
            s.hub.send_subscribers(&id, Some(&node_id), &msg);
        }
        s.broadcast_node(
            &node_id,
            &json!({ "type": "node_offline", "node_id": node_id }),
        )
        .await;
    }
}

async fn record_applied_version(s: &AppState, node_id: &str, version: i64) {
    let res = sqlx::query("UPDATE nodes SET applied_assignments_version = ? WHERE id = ? AND applied_assignments_version != ?")
        .bind(version)
        .bind(node_id)
        .bind(version)
        .execute(&s.db)
        .await;
    if res.is_ok_and(|r| r.rows_affected() > 0) {
        super::screens::node_updated(s, node_id).await;
    }
}

async fn record_device_info(
    s: &AppState,
    node_id: &str,
    info: &(Option<String>, Option<String>, Option<String>),
) {
    let _ = sqlx::query(
        "UPDATE nodes SET model = COALESCE(?, model), os_version = COALESCE(?, os_version), app_version = COALESCE(?, app_version) WHERE id = ?",
    )
    .bind(&info.0)
    .bind(&info.1)
    .bind(&info.2)
    .bind(node_id)
    .execute(&s.db)
    .await;
}

async fn touch_last_seen(s: &AppState, node_id: &str) {
    let stamp = now();
    let _ = sqlx::query("UPDATE nodes SET last_seen_at = ? WHERE id = ?")
        .bind(&stamp)
        .bind(node_id)
        .execute(&s.db)
        .await;
    let _ = sqlx::query("UPDATE screens SET last_seen_at = ? WHERE node_id = ?")
        .bind(&stamp)
        .bind(node_id)
        .execute(&s.db)
        .await;
}

/// Never moves backwards, so a replaced socket can't undo a newer one.
async fn note_heard(s: &AppState, node_id: &str, at: &str) {
    let _ = sqlx::query(
        "UPDATE screens SET last_heard_at = ?1
         WHERE node_id = ?2 AND (last_heard_at IS NULL OR last_heard_at < ?1)",
    )
    .bind(at)
    .bind(node_id)
    .execute(&s.db)
    .await;
}

/// The key still exists and holds what it held when it connected. Catches whatever didn't close
/// the socket itself, including a change made while it was connecting.
async fn key_unchanged(s: &AppState, p: &Principal) -> bool {
    let held = |p: &Principal| {
        let mut spaces: Vec<(String, crate::auth::SpaceRole)> = p
            .memberships
            .iter()
            .map(|m| (m.space_id.clone(), m.role))
            .collect();
        spaces.sort();
        (p.org_role, spaces)
    };
    crate::auth::key_by_subject(s, &p.subject)
        .await
        .is_ok_and(|now| held(&now) == held(p))
}

async fn user_socket(s: AppState, p: Principal, mut sock: WebSocket) {
    let Some((conn, mut rx)) = s.hub.try_register_user(p.clone(), s.cfg.max_user_sockets) else {
        let _ = send(&mut sock, Message::Close(None)).await;
        return;
    };
    let hello = json!({ "type": "hello", "server_id": s.server_id }).to_string();
    let mut alive = send(&mut sock, Message::Text(hello.into())).await;
    let w = crate::reach::World::load(&s).await.unwrap_or_default();
    for node_id in s.hub.online_nodes() {
        if !alive {
            continue;
        }
        let screens = node_screens(&s, &node_id).await.unwrap_or_default();
        let mut msgs = vec![];
        let spaces = s.node_spaces(&node_id).await;
        if crate::access::can_see_node(&p, &w, &screens, &spaces) {
            msgs.push(json!({ "type": "node_online", "node_id": node_id }));
            let node_status = s.node_statuses.lock().get(&node_id).cloned();
            if let Some(st) = node_status {
                msgs.push(json!({ "type": "node_status", "node_id": node_id, "outputs": st.outputs, "updated_at": st.updated_at }));
            }
        }
        for screen_id in screens {
            if !crate::access::can_see_screen(&p, &w, &screen_id) {
                continue;
            }
            msgs.push(json!({ "type": "screen_online", "screen_id": screen_id }));
            let status = s.statuses.lock().get(&screen_id).cloned();
            if let Some(status) = status {
                msgs.push(
                    json!({ "type": "screen_status", "screen_id": screen_id, "status": status }),
                );
            }
        }
        for m in msgs {
            alive = alive && send(&mut sock, Message::Text(m.to_string().into())).await;
        }
    }

    let mut shutdown = s.shutdown.subscribe();
    let mut tick = interval_at(
        Instant::now() + Duration::from_secs(20),
        Duration::from_secs(20),
    );
    while alive {
        tokio::select! {
            out = rx.recv() => match out {
                Some(Out::Msg(text)) => alive = send(&mut sock, Message::Text(text.into())).await,
                Some(Out::Close) | None => alive = false,
            },
            msg = sock.recv() => match msg {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => alive = false,
                Some(Ok(_)) => {}
            },
            // Revoked or expired keys end. User tokens end when expired.
            // Reconnecting needs a fresh one. Removed access doesn't linger.
            _ = tick.tick() => alive = send(&mut sock, Message::Ping(Default::default())).await
                && (!p.is_key() || key_unchanged(&s, &p).await)
                && p.token_exp.is_none_or(|e| e > chrono::Utc::now().timestamp()),
            _ = shutdown.changed() => {
                let _ = send(&mut sock, Message::Close(None)).await;
                alive = false;
            }
        }
    }
    s.hub.unregister_user(conn);
}

/// Sends a screen's last reported status again to everyone who follows it.
pub(crate) async fn repeat_status(s: &AppState, screen_id: &str, node_id: Option<&str>) {
    let Some(status) = s.statuses.lock().get(screen_id).cloned() else {
        return;
    };
    let msg = json!({ "type": "screen_status", "screen_id": screen_id, "status": status });
    s.broadcast_screen(screen_id, &msg).await;
    s.hub.send_subscribers(screen_id, node_id, &msg);
}

/// A guest link's socket: its one screen only, closed within moments of the link ending.
async fn guest_socket(s: AppState, p: Principal, mut sock: WebSocket) {
    let Some(screen_id) = p.guest_screen_id.clone() else {
        return;
    };
    let link_id = p.subject.trim_start_matches("guest:").to_string();
    let Some((conn, mut rx)) = s
        .hub
        .try_register_user(p.clone(), s.cfg.max_user_sockets.min(MAX_GUEST_SOCKETS))
    else {
        let _ = send(&mut sock, Message::Close(None)).await;
        return;
    };
    let hello = json!({ "type": "hello", "server_id": s.server_id }).to_string();
    let mut alive = send(&mut sock, Message::Text(hello.into())).await;
    for node_id in s.hub.online_nodes() {
        let screens = node_screens(&s, &node_id).await.unwrap_or_default();
        if !screens.contains(&screen_id) {
            continue;
        }
        let mut msgs = vec![json!({ "type": "screen_online", "screen_id": screen_id })];
        let status = s.statuses.lock().get(&screen_id).cloned();
        if let Some(status) = status {
            msgs.push(json!({ "type": "screen_status", "screen_id": screen_id, "status": status }));
        }
        for m in msgs {
            alive = alive && send(&mut sock, Message::Text(m.to_string().into())).await;
        }
    }

    let mut checked: Option<(Instant, bool)> = None;
    let mut shutdown = s.shutdown.subscribe();
    let mut tick = interval_at(
        Instant::now() + Duration::from_secs(20),
        Duration::from_secs(20),
    );
    while alive {
        tokio::select! {
            out = rx.recv() => match out {
                // Checked per message, so a link that ended hears nothing more.
                Some(Out::Msg(text)) => alive = link_still_live(&s, &link_id, &mut checked).await
                    && send(&mut sock, Message::Text(text.into())).await,
                Some(Out::Close) | None => alive = false,
            },
            msg = sock.recv() => match msg {
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => alive = false,
                Some(Ok(_)) => {}
            },
            _ = tick.tick() => alive = link_still_live(&s, &link_id, &mut checked).await
                && send(&mut sock, Message::Ping(Default::default())).await,
            _ = shutdown.changed() => alive = false,
        }
    }
    let _ = send(&mut sock, Message::Close(None)).await;
    s.hub.unregister_user(conn);
}

/// `link_live`, asked at most once per `LINK_CHECK_FOR`.
async fn link_still_live(s: &AppState, id: &str, checked: &mut Option<(Instant, bool)>) -> bool {
    if let Some((at, live)) = *checked {
        if at.elapsed() < LINK_CHECK_FOR {
            return live;
        }
    }
    let live = crate::routes::guest_links::link_live(s, id)
        .await
        .unwrap_or(false);
    *checked = Some((Instant::now(), live));
    live
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_socket_cap_denial_is_a_429_too_many_sockets() {
        let e = too_many_sockets();
        assert_eq!(
            (e.status, e.code),
            (
                axum::http::StatusCode::TOO_MANY_REQUESTS,
                "too_many_sockets"
            )
        );
        assert!(e.reason.is_none(), "the cap needs no finer reason");
    }

    #[test]
    fn a_flooding_device_is_dropped_then_closed() {
        let mut l = RateLimiter::default();
        let mut admitted = 0;
        let mut closed_at = None;
        for i in 0..2000 {
            match l.admit() {
                Admit::Yes => admitted += 1,
                Admit::Drop => {}
                Admit::Close => {
                    closed_at = Some(i);
                    break;
                }
            }
        }
        assert!(
            (60..70).contains(&admitted),
            "the burst gets through, the rest does not ({admitted})"
        );
        assert!(closed_at.is_some(), "a sustained flood ends the connection");
        // An ordinary player reporting every 100 ms is never limited.
        let mut calm = RateLimiter {
            at: std::time::Instant::now() - std::time::Duration::from_secs(5),
            ..Default::default()
        };
        assert!(matches!(calm.admit(), Admit::Yes));
    }
}
