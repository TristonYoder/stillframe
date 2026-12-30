//! App versions of devices, and the remote updates org admins ask for.

mod common;
use common::*;

use screen_server::updates::{self, Latest};

fn release(app: &App, json: &str) {
    *app.state.latest.lock() = Latest::parse(json.as_bytes()).unwrap();
}

async fn node_of(app: &App, screen: &str) -> String {
    app.get(&format!("/v1/screens/{screen}")).await["node_id"]
        .as_str()
        .unwrap()
        .to_string()
}

async fn says(app: &App, device: &str, version: &str, platform: &str) -> Value {
    app.call_as(
        device,
        "PUT",
        "/v1/device/app",
        Some(json!({ "version": version, "platform": platform, "can_update": true })),
    )
    .await
    .ok()
    .json()
}

async fn step(app: &App, device: &str, state: &str) {
    app.call_as(
        device,
        "POST",
        "/v1/device/update",
        Some(json!({ "state": state })),
    )
    .await
    .no_content();
}

async fn ask(app: &App, token: &str, body: Value) -> Resp {
    app.call_as(token, "POST", "/v1/app-updates", Some(body))
        .await
}

async fn node(app: &App, id: &str) -> Value {
    app.get(&format!("/v1/nodes/{id}")).await
}

async fn audited(app: &App, action: &str) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE action = ?")
        .bind(action)
        .fetch_one(&app.state.db)
        .await
        .unwrap()
}

#[tokio::test]
async fn an_org_admin_updates_a_mac_and_it_reports_back() {
    let o = org().await;
    let app = &o.app;
    let (screen, device) = pair(app, &o.lobby, "Front door", None).await;
    let id = node_of(app, &screen).await;
    let all = json!({ "all": true });

    // Nothing is known until a release is heard of.
    let told = says(app, &device, "1.0", "macos").await;
    assert_eq!(told["update"], Value::Null);
    let got = ask(app, &app.token, all.clone()).await.ok().json();
    assert_eq!(got["skipped"][0]["reason"], "no_release");
    release(app, r#"{"version":"1.0.0"}"#);
    let got = ask(app, &app.token, all.clone()).await.ok().json();
    assert_eq!(got["skipped"][0]["reason"], "up_to_date", "1.0 is 1.0.0");
    release(app, r#"{"version":"1.3.0"}"#);
    assert_eq!(node(app, &id).await["app"]["update_available"], "1.3.0");

    // Only an org admin signed in as themselves.
    ask(app, &o.le, all.clone()).await.forbidden();
    ask(app, &device, all.clone()).await.forbidden();
    let key = make_key(app, &app.token, json!({ "name": "k", "role": "admin" })).await;
    ask(app, &key, all.clone()).await.forbidden();
    ask(app, &app.token, json!({})).await.bad_request();
    ask(app, &app.token, json!({ "node_ids": ["nobody"] }))
        .await
        .not_found();
    assert_eq!(audited(app, "app_update.requested").await, 0);

    let got = ask(app, &app.token, all.clone()).await.ok().json();
    assert_eq!(got["updates"][0]["node_id"], id.as_str());
    assert_eq!(audited(app, "app_update.requested").await, 1);
    let told = says(app, &device, "1.0", "macos").await;
    assert_eq!(told["update"]["version"], "1.3.0");

    step(app, &device, "downloading").await;
    app.call("DELETE", &format!("/v1/app-updates/{id}"), None)
        .await
        .conflict();
    let got = ask(app, &app.token, all.clone()).await.ok().json();
    assert_eq!(got["skipped"][0]["reason"], "already_updating");
    step(app, &device, "installing").await;
    step(app, &device, "restarting").await;
    assert_eq!(node(app, &id).await["app"]["update"]["state"], "restarting");

    says(app, &device, "1.3.0", "macos").await;
    let n = node(app, &id).await;
    assert_eq!(n["app"]["update"]["state"], "succeeded");
    assert_eq!(n["app"]["update_available"], Value::Null);
    assert_eq!(n["app_version"], "1.3.0");
    assert_eq!(audited(app, "app_update.succeeded").await, 1);
    app.call("DELETE", &format!("/v1/app-updates/{id}"), None)
        .await
        .no_content();
    assert_eq!(node(app, &id).await["app"]["update"], Value::Null);
}

#[tokio::test]
async fn a_scheduled_update_waits_and_a_rolled_back_one_says_so() {
    let o = org().await;
    let app = &o.app;
    let (screen, device) = pair(app, &o.lobby, "Hall", None).await;
    let id = node_of(app, &screen).await;
    release(app, r#"{"version":"2.0.0"}"#);
    says(app, &device, "1.0.0", "macos").await;

    let later = (chrono::Utc::now() + chrono::Duration::hours(3)).to_rfc3339();
    ask(
        app,
        &app.token,
        json!({ "node_ids": [id], "run_at": later }),
    )
    .await
    .ok();
    assert_eq!(node(app, &id).await["app"]["update"]["state"], "scheduled");
    updates::dispatch(&app.state).await.unwrap();
    let told = says(app, &device, "1.0.0", "macos").await;
    assert_eq!(told["update"], Value::Null, "not due yet");
    app.call("DELETE", &format!("/v1/app-updates/{id}"), None)
        .await
        .no_content();
    assert_eq!(audited(app, "app_update.cancelled").await, 1);
    let far = (chrono::Utc::now() + chrono::Duration::days(60)).to_rfc3339();
    ask(app, &app.token, json!({ "all": true, "run_at": far }))
        .await
        .bad_request();

    ask(app, &app.token, json!({ "node_ids": [id] })).await.ok();
    step(app, &device, "restarting").await;
    says(app, &device, "1.0.0", "macos").await;
    step(app, &device, "rolled_back").await;
    let n = node(app, &id).await;
    assert_eq!(n["app"]["update"]["state"], "rolled_back");
    assert_eq!(n["app"]["update_available"], "2.0.0");
    assert_eq!(audited(app, "app_update.rolled_back").await, 1);
}

#[tokio::test]
async fn an_update_that_stalls_is_given_up() {
    let o = org().await;
    let app = &o.app;
    let (screen, device) = pair(app, &o.lobby, "Hall", None).await;
    let id = node_of(app, &screen).await;
    release(app, r#"{"version":"2.0.0"}"#);
    says(app, &device, "1.0.0", "macos").await;
    ask(app, &app.token, json!({ "all": true })).await.ok();
    step(app, &device, "installing").await;
    sqlx::query("UPDATE node_updates SET updated_at = '2000-01-01T00:00:00.000Z'")
        .execute(&app.state.db)
        .await
        .unwrap();
    updates::dispatch(&app.state).await.unwrap();
    let n = node(app, &id).await;
    assert_eq!(n["app"]["update"]["state"], "failed");
    assert_eq!(n["app"]["update"]["error"], "timed_out");
}

#[tokio::test]
async fn other_platforms_update_from_their_store_and_old_ones_must_update() {
    let o = org_with(|c| {
        c.min_app_versions.insert("tvos".into(), "1.1.0".into());
    })
    .await;
    let app = &o.app;
    let (screen, device) = pair(app, &o.lobby, "TV", None).await;
    let id = node_of(app, &screen).await;
    release(app, r#"{"version":"2.0.0","tvos":"1.5.0"}"#);
    let told = says(app, &device, "1.0.0", "tvos").await;
    assert_eq!(told["update_available"], "1.5.0");
    assert_eq!(told["below_minimum"], true);
    assert_eq!(told["minimum"], "1.1.0");
    let n = node(app, &id).await;
    assert_eq!(n["app"]["below_minimum"], true);
    assert_eq!(n["app"]["can_update"], false, "whatever it claims");
    let got = ask(app, &app.token, json!({ "all": true }))
        .await
        .ok()
        .json();
    assert_eq!(got["skipped"][0]["reason"], "not_macos");
    assert_eq!(
        says(app, &device, "1.5", "tvos").await["below_minimum"],
        false
    );

    let status = app.get("/v1/app-updates").await;
    assert_eq!(status["latest"]["macos"]["version"], "2.0.0");
    assert_eq!(status["minimum"]["tvos"], "1.1.0");
    assert_eq!(status["enabled"], false);
    app.call_as(&device, "GET", "/v1/app-updates", None)
        .await
        .forbidden();
    app.call_as(&o.le, "GET", "/v1/app-updates", None)
        .await
        .ok();
    app.call("GET", "/v1/device/app", None).await.forbidden();
    app.call_as(
        &device,
        "PUT",
        "/v1/device/app",
        Some(json!({ "version": "soon", "platform": "tvos" })),
    )
    .await
    .expect(StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn the_release_file_is_read_from_the_configured_address() {
    use axum::routing::get;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/latest.json", listener.local_addr().unwrap());
    let server = Router::new().route(
        "/latest.json",
        get(|| async { r#"{"version":"3.1.4","build":15}"# }),
    );
    tokio::spawn(async move { axum::serve(listener, server).await });
    let app = App::with(|c| c.update_check_url = Some(url)).await;
    updates::check(&app.state).await.unwrap();
    let status = app.get("/v1/app-updates").await;
    assert_eq!(status["latest"]["macos"]["version"], "3.1.4");
    assert_eq!(status["latest"]["macos"]["build"], 15);
    assert_eq!(status["enabled"], true);
}
