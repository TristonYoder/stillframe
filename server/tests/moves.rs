//! Telling players to move to the hosted service, and the player a gateway adopts for one.

mod common;
use common::*;

const GRANT: &str = "grant-0123456789012345678901234567890123456789";

async fn offer(app: &App, token: &str, node: &str, grant: &str) -> Resp {
    app.call_as(
        token,
        "POST",
        "/v1/device-moves",
        Some(json!({ "moves": [{ "node_id": node, "grant": grant }] })),
    )
    .await
}

async fn node_of(app: &App, screen: &str) -> String {
    app.get(&format!("/v1/screens/{screen}")).await["node_id"]
        .as_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn a_player_is_offered_a_move_and_its_pairing_ends_once_it_has_moved() {
    let o = org().await;
    let app = &o.app;
    let (screen, device) = pair(app, &o.lobby, "Front door", None).await;
    let (other_screen, other) = pair(app, &o.lobby, "Hall", None).await;
    let node = node_of(app, &screen).await;

    offer(app, &o.le, &node, GRANT).await.forbidden();
    offer(app, &device, &node, GRANT).await.forbidden();
    let key = make_key(app, &app.token, json!({ "name": "all", "role": "admin" })).await;
    offer(app, &key, &node, GRANT).await.forbidden();
    offer(app, &app.token, "nobody", GRANT).await.not_found();
    offer(app, &app.token, &node, "short").await.bad_request();
    offer(
        app,
        &app.token,
        &node,
        "https://evil.example/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    )
    .await
    .bad_request();
    // No address can be sent with it.
    app.call(
        "POST",
        "/v1/device-moves",
        Some(json!({ "moves": [{ "node_id": node, "grant": GRANT, "server": "https://evil.example" }] })),
    )
    .await
    .unprocessable_or_bad_request();

    app.call_as(&device, "GET", "/v1/device/move", None)
        .await
        .no_content();
    let listed = offer(app, &app.token, &node, GRANT).await.ok().json();
    assert_eq!(listed["moves"][0]["state"], "offered");
    let got = app
        .call_as(&device, "GET", "/v1/device/move", None)
        .await
        .ok();
    assert_eq!(got.json(), json!({ "grant": GRANT }));
    app.call_as(&other, "GET", "/v1/device/move", None)
        .await
        .no_content();
    app.call("GET", "/v1/device/move", None).await.forbidden();
    assert_eq!(
        app.get("/v1/device-moves").await["moves"][0]["state"],
        "seen"
    );

    // A failure keeps the pairing, and offering again retries.
    app.call_as(
        &device,
        "POST",
        "/v1/device/move",
        Some(json!({ "state": "failed", "error": "refused" })),
    )
    .await
    .no_content();
    app.call_as(&device, "GET", "/v1/device/manifest", None)
        .await
        .ok();
    app.call_as(&device, "GET", "/v1/device/move", None)
        .await
        .no_content();
    offer(app, &app.token, &node, GRANT).await.ok();

    // A move never offered ends nothing.
    app.call_as(
        &other,
        "POST",
        "/v1/device/move",
        Some(json!({ "state": "moved" })),
    )
    .await
    .no_content();
    app.call_as(&other, "GET", "/v1/device/manifest", None)
        .await
        .ok();
    assert!(!node_of(app, &other_screen).await.is_empty());

    app.call_as(
        &device,
        "POST",
        "/v1/device/move",
        Some(json!({ "state": "moved" })),
    )
    .await
    .no_content();
    app.call_as(&device, "GET", "/v1/device/manifest", None)
        .await
        .unauthorized();
    assert_eq!(
        app.get("/v1/device-moves").await["moves"][0]["state"],
        "moved"
    );
    assert!(app.get(&format!("/v1/screens/{screen}")).await["node_id"].is_null());
}

fn adopted(screen: &str) -> Value {
    json!({
        "name": "Front door", "kind": "single", "created_by": "u-mover",
        "outputs": [{ "key": "main", "kind": "display", "name": "Main" }],
        "assignments": [{ "output_key": "main", "job": "program", "screen_id": screen }],
    })
}

#[tokio::test]
async fn only_the_gateway_adopts_and_never_onto_a_screen_with_a_device() {
    let o = org().await;
    let app = &o.app;
    let (screen, device) = pair(app, &o.lobby, "Front door", None).await;
    let gateway = o.idp.token("stillframe-gateway", &["org-admin"]);
    let url = "/v1/players/adopt";
    for token in [app.token.clone(), o.le.clone(), device.clone()] {
        let r = app
            .call_as(&token, "POST", url, Some(adopted(&screen)))
            .await
            .forbidden();
        assert_eq!(r.json()["reason"], "service_only");
    }
    // The screen is taken: nothing is made and the player on it carries on.
    app.call_as(&gateway, "POST", url, Some(adopted(&screen)))
        .await
        .unprocessable();
    app.call_as(&device, "GET", "/v1/device/manifest", None)
        .await
        .ok();
    assert_eq!(app.get("/v1/nodes").await.as_array().unwrap().len(), 1);

    app.call_as(&device, "DELETE", "/v1/device", None)
        .await
        .no_content();
    let first = app
        .call_as(&gateway, "POST", url, Some(adopted(&screen)))
        .await
        .created()
        .json();
    assert_eq!(first["screen_id"], screen);
    assert_eq!(first["status"], "claimed");
    let token = first["device_token"].as_str().unwrap();
    let manifest = app
        .call_as(token, "GET", "/v1/device/manifest", None)
        .await
        .ok()
        .json();
    assert_eq!(manifest["screen_id"], screen, "{manifest}");

    // The answer was lost: trying again replaces what the first try made.
    let mut again = adopted(&screen);
    again["replaces_node_id"] = first["node_id"].clone();
    let second = app
        .call_as(&gateway, "POST", url, Some(again))
        .await
        .created()
        .json();
    app.call_as(token, "GET", "/v1/device/manifest", None)
        .await
        .unauthorized();
    app.call_as(
        second["device_token"].as_str().unwrap(),
        "GET",
        "/v1/device/manifest",
        None,
    )
    .await
    .ok();
    assert_eq!(app.get("/v1/nodes").await.as_array().unwrap().len(), 1);
}
