//! Screen offline alerts: the wait, grouping, restarts, mutes, schedules and once-only mail.

mod common;
use common::*;

use chrono::{DateTime, Duration, TimeZone, Utc};
use screen_server::alerts::tick;

/// A Monday, far enough ahead that nothing has expired.
fn start() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2030, 3, 4, 8, 0, 0).unwrap()
}

fn mins(m: i64) -> Duration {
    Duration::minutes(m)
}

async fn hosted() -> (App, String, String) {
    let app = App::with(|c| {
        c.domain_members = true;
        c.org_timezone = Some("UTC".into());
    })
    .await;
    let space = app.space().await;
    let token = app.token.clone();
    let playlist = app
        .playlist(&token, &space, "Welcome Loop", json!([]))
        .await;
    (app, space, playlist)
}

/// Pairs a screen last heard from at `seen`; gives its screen and node ids.
async fn screen(
    app: &App,
    space: &str,
    name: &str,
    playlist: Option<&str>,
    seen: DateTime<Utc>,
) -> (String, String) {
    let (id, _) = pair(app, space, name, playlist).await;
    sqlx::query("UPDATE screens SET last_seen_at = ? WHERE id = ?")
        .bind(seen.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .bind(&id)
        .execute(&app.state.db)
        .await
        .unwrap();
    let node: String = sqlx::query_scalar("SELECT node_id FROM screens WHERE id = ?")
        .bind(&id)
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    (id, node)
}

async fn run(app: &App, at: DateTime<Utc>) {
    tick(&app.state, at, start() - mins(600)).await.unwrap();
}

/// Queued mail as (kind, screen names).
async fn mail(app: &App) -> Vec<(String, Vec<String>)> {
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT kind, payload FROM alert_outbox ORDER BY created_at, rowid")
            .fetch_all(&app.state.db)
            .await
            .unwrap();
    rows.into_iter()
        .map(|(kind, payload)| {
            let v: Value = serde_json::from_str(&payload).unwrap();
            let names = v["screens"].as_array().unwrap().iter();
            (
                kind,
                names
                    .map(|l| l["name"].as_str().unwrap().to_string())
                    .collect(),
            )
        })
        .collect()
}

fn one(kind: &str, names: &[&str]) -> (String, Vec<String>) {
    (kind.into(), names.iter().map(ToString::to_string).collect())
}

async fn offline_notices(app: &App) -> usize {
    let v = app.get("/v1/notices").await;
    v.as_array()
        .unwrap()
        .iter()
        .filter(|n| n["kind"] == "screen_offline")
        .count()
}

#[tokio::test]
async fn one_alert_after_the_wait_and_one_when_it_is_back() {
    let (app, space, pl) = hosted().await;
    let (_, node) = screen(&app, &space, "Lobby TV", Some(&pl), start()).await;
    run(&app, start()).await;
    run(&app, start() + mins(9)).await;
    assert!(mail(&app).await.is_empty());
    assert_eq!(offline_notices(&app).await, 0);
    run(&app, start() + mins(10)).await;
    run(&app, start() + mins(11)).await;
    run(&app, start() + mins(300)).await;
    assert_eq!(mail(&app).await, [one("offline", &["Lobby TV"])]);
    assert_eq!(offline_notices(&app).await, 1);
    let v = app.get("/v1/screen-alerts").await;
    assert_eq!(v["open"][0]["screen_name"], "Lobby TV");
    assert_eq!(v["open"][0]["playlist"], "Welcome Loop");
    assert!(v["open"][0]["alerted_at"].is_string());

    let back = start() + mins(400);
    let (_c, _rx) = app.state.hub.register_node(&node);
    run(&app, back).await;
    assert_eq!(mail(&app).await.len(), 1, "it has to stay back first");
    assert_eq!(offline_notices(&app).await, 0, "resolved at once");
    run(&app, back + mins(1)).await;
    assert_eq!(mail(&app).await.len(), 1);
    run(&app, back + mins(2)).await;
    run(&app, back + mins(3)).await;
    assert_eq!(mail(&app).await[1], one("back", &["Lobby TV"]));
    assert_eq!(mail(&app).await.len(), 2);
    assert_eq!(offline_notices(&app).await, 0, "resolved");
    let v = app.get("/v1/screen-alerts").await;
    assert_eq!(v["open"], json!([]));
    assert_eq!(v["history"][0]["screen_name"], "Lobby TV");
}

#[tokio::test]
async fn screens_that_drop_together_share_one_alert() {
    let (app, space, pl) = hosted().await;
    screen(&app, &space, "A", Some(&pl), start()).await;
    screen(&app, &space, "B", Some(&pl), start() + mins(4)).await;
    screen(&app, &space, "C", Some(&pl), start() + mins(8)).await;
    for m in 8..=30 {
        run(&app, start() + mins(m)).await;
    }
    assert_eq!(
        mail(&app).await,
        [one("offline", &["A", "B"]), one("offline", &["C"])]
    );
}

#[tokio::test]
async fn short_drops_and_flapping_stay_quiet() {
    let (app, space, pl) = hosted().await;
    let (_, node) = screen(&app, &space, "Cafe", Some(&pl), start()).await;
    run(&app, start()).await;
    // Back for less than the wait is the same outage.
    let (conn, _rx) = app.state.hub.register_node(&node);
    run(&app, start() + mins(3)).await;
    app.state.hub.unregister_node(&node, conn);
    run(&app, start() + mins(3) + Duration::seconds(30)).await;
    let (_c, _rx2) = app.state.hub.register_node(&node);
    for m in [6, 8, 16, 17] {
        run(&app, start() + mins(m)).await;
    }
    assert!(mail(&app).await.is_empty());
    let v = app.get("/v1/screen-alerts").await;
    assert_eq!(v["history"].as_array().unwrap().len(), 1, "{v}");
    assert_eq!(v["history"][0]["alerted_at"], Value::Null);
}

#[tokio::test]
async fn flapping_after_an_alert_is_still_one_outage() {
    let (app, space, pl) = hosted().await;
    let (_, node) = screen(&app, &space, "Cafe", Some(&pl), start()).await;
    run(&app, start()).await;
    run(&app, start() + mins(10)).await;
    for up in [20, 30, 40] {
        let (conn, _rx) = app.state.hub.register_node(&node);
        run(&app, start() + mins(up)).await;
        assert_eq!(offline_notices(&app).await, 0);
        app.state.hub.unregister_node(&node, conn);
        run(&app, start() + mins(up + 5)).await;
        assert_eq!(offline_notices(&app).await, 1, "the same notice again");
    }
    assert_eq!(mail(&app).await, [one("offline", &["Cafe"])]);
    let (_c, _rx) = app.state.hub.register_node(&node);
    run(&app, start() + mins(50)).await;
    run(&app, start() + mins(60)).await;
    assert_eq!(mail(&app).await[1], one("back", &["Cafe"]));
    assert_eq!(mail(&app).await.len(), 2);
}

#[tokio::test]
async fn a_screen_is_back_after_two_steady_minutes() {
    let (app, space, pl) = hosted().await;
    let (_, node) = screen(&app, &space, "Cafe", Some(&pl), start()).await;
    run(&app, start()).await;
    run(&app, start() + mins(10)).await;
    let (_c, _rx) = app.state.hub.register_node(&node);
    run(&app, start() + mins(20)).await;
    run(&app, start() + mins(21)).await;
    let v = app.get("/v1/screen-alerts").await;
    assert_eq!(v["open"].as_array().unwrap().len(), 0, "{v}");
    assert_eq!(v["confirming"][0]["screen_name"], "Cafe", "{v}");
    assert_eq!(mail(&app).await.len(), 1);
    run(&app, start() + mins(22)).await;
    let v = app.get("/v1/screen-alerts").await;
    assert_eq!(v["confirming"].as_array().unwrap().len(), 0, "{v}");
    assert_eq!(v["history"].as_array().unwrap().len(), 1, "{v}");
    assert_eq!(mail(&app).await[1], one("back", &["Cafe"]));
}

#[tokio::test]
async fn a_restart_neither_repeats_nor_loses_an_alert() {
    let (app, space, pl) = hosted().await;
    screen(&app, &space, "Lobby TV", Some(&pl), start()).await;
    run(&app, start()).await;
    run(&app, start() + mins(10)).await;
    assert_eq!(mail(&app).await.len(), 1);
    screen(&app, &space, "Hall", Some(&pl), start() + mins(60)).await;
    // A new start: everything looks offline again until devices reconnect.
    let boot = start() + mins(65);
    for m in [67, 70, 72, 90] {
        tick(&app.state, start() + mins(m), boot).await.unwrap();
    }
    assert_eq!(
        mail(&app).await,
        [one("offline", &["Lobby TV"]), one("offline", &["Hall"])]
    );
    // Hall was last heard from before the restart, so its wait began at the start.
    let since: String = sqlx::query_scalar(
        "SELECT o.started_at FROM screen_outages o JOIN screens s ON s.id = o.screen_id WHERE s.name = 'Hall'",
    )
    .fetch_one(&app.state.db)
    .await
    .unwrap();
    assert!(since.starts_with("2030-03-04T09:05"), "{since}");
}

#[tokio::test]
async fn only_while_something_is_scheduled() {
    let (app, space, pl) = hosted().await;
    let (id, _) = screen(&app, &space, "Lobby TV", Some(&pl), start()).await;
    // Nothing to play at all.
    screen(&app, &space, "Spare", None, start()).await;
    app.call(
        "POST",
        "/v1/schedule",
        Some(
            json!({ "screen_ids": [id], "playlist_id": pl, "kind": "weekly",
                     "days": [1,2,3,4,5,6,7], "start_time": "09:00", "end_time": "12:00" }),
        ),
    )
    .await
    .created();
    for m in [0, 30, 59] {
        run(&app, start() + mins(m)).await;
    }
    assert!(mail(&app).await.is_empty(), "nothing before 9");
    // The wait starts at 9:00, not at the moment it dropped.
    run(&app, start() + mins(60)).await;
    run(&app, start() + mins(69)).await;
    assert!(mail(&app).await.is_empty());
    run(&app, start() + mins(70)).await;
    assert_eq!(mail(&app).await, [one("offline", &["Lobby TV"])]);
    let v: String = sqlx::query_scalar("SELECT payload FROM alert_outbox")
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    let v: Value = serde_json::from_str(&v).unwrap();
    assert_eq!(v["screens"][0]["playlist"], "Welcome Loop");
    assert_eq!(v["screens"][0]["until"], "12:00 PM");
    assert_eq!(v["screens"][0]["since"], "8:00 AM");

    app.call(
        "PATCH",
        "/v1/screen-alerts",
        Some(json!({ "only_scheduled": false })),
    )
    .await
    .ok();
    run(&app, start() + mins(80)).await;
    run(&app, start() + mins(90)).await;
    assert_eq!(mail(&app).await[1], one("offline", &["Spare"]));
}

#[tokio::test]
async fn a_muted_screen_waits_until_the_mute_ends() {
    let (app, space, pl) = hosted().await;
    let (id, node) = screen(&app, &space, "Lobby TV", Some(&pl), start()).await;
    sqlx::query(
        "INSERT INTO alert_mutes (screen_id, until) VALUES (?, '2030-03-04T09:00:00.000Z')",
    )
    .bind(&id)
    .execute(&app.state.db)
    .await
    .unwrap();
    for m in [0, 10, 59] {
        run(&app, start() + mins(m)).await;
    }
    assert!(mail(&app).await.is_empty());
    run(&app, start() + mins(60)).await;
    assert_eq!(mail(&app).await, [one("offline", &["Lobby TV"])]);
    // Muted after the alert: no "back online" either.
    sqlx::query(
        "INSERT INTO alert_mutes (screen_id, until) VALUES (?, '2030-03-05T07:00:00.000Z')",
    )
    .bind(&id)
    .execute(&app.state.db)
    .await
    .unwrap();
    let (_c, _rx) = app.state.hub.register_node(&node);
    run(&app, start() + mins(70)).await;
    run(&app, start() + mins(72)).await;
    assert_eq!(mail(&app).await.len(), 1);

    let v = app
        .call("PUT", &format!("/v1/screens/{id}/alert-mute"), None)
        .await
        .ok()
        .json();
    assert_eq!(v["screen_name"], "Lobby TV");
    assert!(v["until"].as_str().unwrap().contains("T07:00:00"));
    app.call("DELETE", &format!("/v1/screens/{id}/alert-mute"), None)
        .await
        .no_content();
}

#[tokio::test]
async fn the_morning_summary_goes_once_a_day() {
    let (app, space, pl) = hosted().await;
    screen(&app, &space, "Lobby TV", Some(&pl), start() - mins(600)).await;
    app.call(
        "PATCH",
        "/v1/screen-alerts",
        Some(json!({ "morning_summary": true })),
    )
    .await
    .ok();
    let night = start() - mins(540);
    run(&app, night).await;
    run(&app, night + mins(10)).await;
    // Quiet hours end at 6:00; the alert follows the wait.
    run(&app, start() - mins(120)).await;
    run(&app, start() - mins(110)).await;
    run(&app, start()).await;
    run(&app, start() + mins(1)).await;
    let kinds = |m: Vec<(String, Vec<String>)>| m.into_iter().filter(|m| m.0 == "summary").count();
    assert_eq!(kinds(mail(&app).await), 1);
    // Next morning: one more, and yesterday's uncollected mail has expired.
    run(&app, start() + mins(60 * 24 + 5)).await;
    assert_eq!(mail(&app).await, [one("summary", &["Lobby TV"])]);
}

#[tokio::test]
async fn self_hosted_servers_notify_in_the_app_only() {
    let app = App::with(|c| c.org_timezone = Some("UTC".into())).await;
    let space = app.space().await;
    let token = app.token.clone();
    let pl = app.playlist(&token, &space, "Loop", json!([])).await;
    screen(&app, &space, "Lobby TV", Some(&pl), start()).await;
    run(&app, start()).await;
    run(&app, start() + mins(15)).await;
    assert!(mail(&app).await.is_empty());
    assert_eq!(offline_notices(&app).await, 1);
    let v = app.get("/v1/screen-alerts").await;
    assert_eq!(v["email_available"], false);
    // Only the hosting gateway collects mail.
    app.call("GET", "/v1/screen-alerts/outbox", None)
        .await
        .forbidden();
}

#[tokio::test]
async fn settings_have_defaults_and_only_offered_waits() {
    let (app, _, _) = hosted().await;
    let v = app.get("/v1/screen-alerts").await;
    assert_eq!(
        v["settings"],
        json!({ "email": true, "wait_minutes": 10, "only_scheduled": true,
                "send_to": "admins", "morning_summary": false,
                "quiet_hours": true, "quiet_from": "23:00", "quiet_to": "06:00" })
    );
    app.call(
        "PATCH",
        "/v1/screen-alerts",
        Some(json!({ "wait_minutes": 7 })),
    )
    .await
    .unprocessable();
    let v = app
        .call(
            "PATCH",
            "/v1/screen-alerts",
            Some(json!({ "wait_minutes": 30, "send_to": "space_admins" })),
        )
        .await
        .ok()
        .json();
    assert_eq!(v["settings"]["wait_minutes"], 30);
    assert_eq!(v["settings"]["send_to"], "space_admins");
    assert_eq!(v["settings"]["email"], true);
}

#[tokio::test]
async fn an_ended_one_off_does_not_count_as_a_schedule() {
    let (app, space, pl) = hosted().await;
    let (id, _) = screen(&app, &space, "Lobby TV", Some(&pl), start()).await;
    app.call(
        "POST",
        "/v1/schedule",
        Some(
            json!({ "screen_ids": [id], "playlist_id": pl, "kind": "once",
                     "starts_at": "2030-03-01T09:00", "ends_at": "2030-03-01T10:00" }),
        ),
    )
    .await
    .created();
    run(&app, start()).await;
    run(&app, start() + mins(10)).await;
    assert_eq!(mail(&app).await, [one("offline", &["Lobby TV"])]);
}

#[tokio::test]
async fn quiet_hours_hold_screens_without_a_schedule() {
    let (app, space, pl) = hosted().await;
    let night = start() + mins(15 * 60); // 23:00
    screen(&app, &space, "Hall", Some(&pl), night).await;
    let (id, _) = screen(&app, &space, "Cafe", Some(&pl), night).await;
    app.call(
        "POST",
        "/v1/schedule",
        Some(
            json!({ "screen_ids": [id], "playlist_id": pl, "kind": "once",
                     "starts_at": "2030-03-04T23:00", "ends_at": "2030-03-05T12:00" }),
        ),
    )
    .await
    .created();
    run(&app, night).await;
    run(&app, night + mins(10)).await;
    assert_eq!(
        mail(&app).await,
        [one("offline", &["Cafe"])],
        "scheduled screens follow the schedule"
    );
    // The wait starts when the quiet ends.
    run(&app, night + mins(7 * 60)).await;
    run(&app, night + mins(7 * 60 + 9)).await;
    assert_eq!(mail(&app).await.len(), 1);
    run(&app, night + mins(7 * 60 + 10)).await;
    assert_eq!(mail(&app).await[1], one("offline", &["Hall"]));

    for bad in [
        json!({ "quiet_from": "25:00" }),
        json!({ "quiet_to": "23:00" }),
    ] {
        app.call("PATCH", "/v1/screen-alerts", Some(bad))
            .await
            .unprocessable();
    }
}

#[tokio::test]
async fn an_alert_lands_whole_or_not_at_all() {
    let (app, space, pl) = hosted().await;
    screen(&app, &space, "Lobby TV", Some(&pl), start()).await;
    run(&app, start()).await;
    sqlx::query("ALTER TABLE alert_outbox RENAME TO away")
        .execute(&app.state.db)
        .await
        .unwrap();
    assert!(tick(&app.state, start() + mins(10), start() - mins(600))
        .await
        .is_err());
    assert_eq!(offline_notices(&app).await, 0);
    sqlx::query("ALTER TABLE away RENAME TO alert_outbox")
        .execute(&app.state.db)
        .await
        .unwrap();
    run(&app, start() + mins(11)).await;
    assert_eq!(mail(&app).await, [one("offline", &["Lobby TV"])]);
    assert_eq!(offline_notices(&app).await, 1);
}

#[tokio::test]
async fn deleting_or_unpairing_a_screen_closes_its_notices() {
    let (app, space, pl) = hosted().await;
    let (deleted, _) = screen(&app, &space, "A", Some(&pl), start()).await;
    let (unpaired, _) = screen(&app, &space, "B", Some(&pl), start()).await;
    run(&app, start()).await;
    run(&app, start() + mins(10)).await;
    assert_eq!(offline_notices(&app).await, 2);
    app.call("DELETE", &format!("/v1/screens/{deleted}"), None)
        .await
        .no_content();
    sqlx::query("UPDATE screens SET node_id = NULL WHERE id = ?")
        .bind(&unpaired)
        .execute(&app.state.db)
        .await
        .unwrap();
    run(&app, start() + mins(11)).await;
    assert_eq!(offline_notices(&app).await, 0);
}

#[tokio::test]
async fn a_silent_device_is_dropped_and_dated_from_its_last_frame() {
    let app = App::with(|c| c.device_idle = std::time::Duration::from_secs(1)).await;
    let space = app.space().await;
    let token = app.token.clone();
    let pl = app.playlist(&token, &space, "Loop", json!([])).await;
    let (id, device) = pair(&app, &space, "Lobby TV", Some(&pl)).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = app.router.clone();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    // Never read, so the server hears nothing back, like a TV that lost power.
    let (_socket, _) =
        tokio_tungstenite::connect_async(format!("ws://{addr}/v1/ws?token={device}"))
            .await
            .unwrap();
    let node: String = sqlx::query_scalar("SELECT node_id FROM screens WHERE id = ?")
        .bind(&id)
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    let connected = Utc::now();
    assert!(app.state.hub.is_online(&node));
    tokio::time::sleep(std::time::Duration::from_millis(1800)).await;
    assert!(!app.state.hub.is_online(&node));
    let (heard, seen): (String, String) =
        sqlx::query_as("SELECT last_heard_at, last_seen_at FROM screens WHERE id = ?")
            .bind(&id)
            .fetch_one(&app.state.db)
            .await
            .unwrap();
    let at = |t: &str| DateTime::parse_from_rfc3339(t).unwrap().to_utc();
    assert!(at(&heard) <= connected, "{heard}");
    assert!(at(&seen) > at(&heard), "the disconnect didn't move it");
    tick(&app.state, Utc::now(), start() - mins(60 * 24 * 3650))
        .await
        .unwrap();
    let since: String = sqlx::query_scalar("SELECT started_at FROM screen_outages")
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert_eq!(at(&since), at(&heard));
}

#[tokio::test]
async fn the_outbox_is_read_in_pages() {
    let org = org_with(|c| c.domain_members = true).await;
    let app = &org.app;
    let payload = json!({ "screens": [], "filler": "x".repeat(200 * 1024) }).to_string();
    for id in ["a", "b", "c"] {
        sqlx::query("INSERT INTO alert_outbox (id, kind, payload, created_at) VALUES (?, 'offline', ?, '2030-01-01T00:00:00.000Z')")
            .bind(id)
            .bind(&payload)
            .execute(&app.state.db)
            .await
            .unwrap();
    }
    let gateway = org.idp.token("stillframe-gateway", &["org-admin"]);
    let mut seen = vec![];
    let mut path = "/v1/screen-alerts/outbox".to_string();
    loop {
        let v = app.get_as(&gateway, &path).await;
        for m in v["mails"].as_array().unwrap() {
            seen.push(m["id"].as_str().unwrap().to_string());
        }
        let Some(next) = v["next"].as_str() else {
            break;
        };
        path = format!("/v1/screen-alerts/outbox?after={next}");
    }
    assert_eq!(seen, ["a", "b", "c"]);
}
