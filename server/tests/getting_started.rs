//! First-week checklist: steps follow real data, dismissal is per organization.

mod common;
use common::*;

async fn steps(app: &App) -> Vec<(String, bool)> {
    let v = app.get("/v1/getting-started").await;
    v["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["id"].as_str().unwrap().to_string(),
                s["done"].as_bool().unwrap(),
            )
        })
        .collect()
}

async fn done(app: &App, id: &str) -> bool {
    steps(app)
        .await
        .iter()
        .find(|(k, _)| k == id)
        .unwrap_or_else(|| panic!("no step {id}"))
        .1
}

#[tokio::test]
async fn steps_tick_from_what_exists() {
    let app = App::new().await;
    // Without a sign-in provider nobody can be invited, so there is no team step.
    let ids: Vec<String> = steps(&app).await.into_iter().map(|s| s.0).collect();
    assert_eq!(ids, ["studio", "screen", "content", "schedule"]);
    assert!(done(&app, "studio").await);
    for id in ["screen", "content", "schedule"] {
        assert!(!done(&app, id).await, "{id}");
    }

    let space = app.space().await;
    let (screen, _) = pair(&app, &space, "Lobby TV", None).await;
    assert!(done(&app, "screen").await);
    let v = app.get("/v1/getting-started").await;
    assert_eq!(v["steps"][1]["name"], "Lobby TV");
    assert!(!done(&app, "content").await);

    app.media(&space, "image", "image/png", b"welcome").await;
    assert!(done(&app, "content").await);
    assert!(!done(&app, "schedule").await);

    let token = app.token.clone();
    let playlist = app.playlist(&token, &space, "Welcome", json!([])).await;
    app.call(
        "PUT",
        &format!("/v1/screens/{screen}/override"),
        Some(json!({ "playlist_id": playlist })),
    )
    .await
    .ok();
    assert!(done(&app, "schedule").await);

    // Deleting the screen takes its tick away again.
    app.call("DELETE", &format!("/v1/screens/{screen}"), None)
        .await
        .no_content();
    assert!(!done(&app, "screen").await);
}

#[tokio::test]
async fn a_background_playlist_counts_as_scheduled() {
    let app = App::new().await;
    let space = app.space().await;
    let token = app.token.clone();
    let playlist = app.playlist(&token, &space, "Welcome", json!([])).await;
    pair(&app, &space, "Lobby TV", Some(&playlist)).await;
    assert!(done(&app, "schedule").await);
}

#[tokio::test]
async fn teammates_and_invites_tick_the_team_step() {
    let o = org().await;
    let app = &o.app;
    // Only the admin has signed in.
    assert!(!done(app, "team").await);
    app.get_as(&o.le, "/v1/me").await;
    assert!(done(app, "team").await);

    // An invitation counts before anyone accepts it.
    sqlx::query("DELETE FROM users")
        .execute(&app.state.db)
        .await
        .unwrap();
    assert!(!done(app, "team").await);
    app.call(
        "POST",
        &format!("/v1/spaces/{}/invites", o.lobby),
        Some(json!({ "email": "sam@example.org", "role": "editor" })),
    )
    .await
    .created();
    assert!(done(app, "team").await);
}

#[tokio::test]
async fn dismissal_is_kept_and_only_admins_see_it() {
    let o = org().await;
    let app = &o.app;
    assert_eq!(app.get("/v1/getting-started").await["dismissed"], false);
    let r = app
        .call(
            "PUT",
            "/v1/getting-started",
            Some(json!({ "dismissed": true })),
        )
        .await
        .ok();
    assert_eq!(r.json()["dismissed"], true);
    assert_eq!(app.get("/v1/getting-started").await["dismissed"], true);
    app.call(
        "PUT",
        "/v1/getting-started",
        Some(json!({ "dismissed": false })),
    )
    .await
    .ok();
    assert_eq!(app.get("/v1/getting-started").await["dismissed"], false);

    app.call_as(&o.le, "GET", "/v1/getting-started", None)
        .await
        .forbidden();
    app.call_as(
        &o.le,
        "PUT",
        "/v1/getting-started",
        Some(json!({ "dismissed": true })),
    )
    .await
    .forbidden();
}

#[tokio::test]
async fn a_screen_whose_device_was_removed_does_not_count() {
    let app = App::new().await;
    let space = app.space().await;
    pair(&app, &space, "Lobby TV", None).await;
    let node: String = sqlx::query_scalar("SELECT node_id FROM screens")
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    app.call("DELETE", &format!("/v1/nodes/{node}?screens=keep"), None)
        .await
        .no_content();
    assert!(!done(&app, "screen").await);
}

#[tokio::test]
async fn a_computer_without_screens_asks_for_its_outputs() {
    let app = App::new().await;
    pair_node(&app, "", "Booth Mac").await;
    let v = app.get("/v1/getting-started").await;
    assert_eq!(v["steps"][1]["done"], false);
    assert_eq!(v["steps"][1]["needs_outputs"], "Booth Mac");
}

#[tokio::test]
async fn only_entries_that_can_still_play_count_as_scheduled() {
    let app = App::new().await;
    let space = app.space().await;
    let (screen, _) = pair(&app, &space, "Lobby TV", None).await;
    let token = app.token.clone();
    let playlist = app.playlist(&token, &space, "Welcome", json!([])).await;
    let entry = |kind: &str, days: &str, ends_on: Option<&str>, ends_at: Option<&str>| {
        let mut e = json!({ "playlist_id": playlist, "screen_ids": [screen], "kind": kind });
        if kind == "once" {
            e["starts_at"] = json!("2020-01-05T09:00");
            e["ends_at"] = json!(ends_at);
        } else {
            e["days"] = serde_json::from_str(days).unwrap();
            e["start_time"] = json!("09:00");
            e["end_time"] = json!("10:00");
            e["starts_on"] = json!("2020-01-01");
            e["ends_on"] = json!(ends_on);
        }
        e
    };
    for past in [
        entry("once", "[]", None, Some("2020-01-05T10:00")),
        entry("weekly", "[7]", Some("2020-03-01"), None),
    ] {
        app.call("POST", "/v1/schedule", Some(past)).await.created();
        assert!(!done(&app, "schedule").await);
    }
    app.call(
        "POST",
        "/v1/schedule",
        Some(entry("weekly", "[1]", None, None)),
    )
    .await
    .created();
    assert!(done(&app, "schedule").await);
}
