//! Pairing, devices, outputs, assignments and what a device may read.

mod common;
use axum::body::Body;
use common::*;

#[tokio::test]
async fn pairing_and_manifest() {
    let app = App::new().await;
    let g = app.space().await;
    let (v1, sha_v1) = app.media(&g, "video", "video/mp4", b"video-1").await;
    let (v2, sha_v2) = app.media(&g, "video", "video/mp4", b"video-2").await;
    let (img, sha_img) = app.media(&g, "image", "image/png", b"image-1").await;
    let (p1, sha_p1) = app.media(&g, "image", "image/png", b"page-1").await;
    let (p2, sha_p2) = app.media(&g, "image", "image/png", b"page-2").await;
    let (aud, sha_aud) = app.media(&g, "audio", "audio/mp4", b"audio-1").await;

    let r = app
        .call(
            "POST",
            "/v1/playlists",
            Some(json!({ "space_id": g, "name": "P", "items": [
                { "kind": "video", "media_id": v1 },
                { "kind": "image", "media_id": img },
                { "kind": "sequence", "pages": [p1, p2] },
                { "kind": "video", "media_id": v2 },
                { "kind": "video", "media_id": v1 },
            ]})),
        )
        .await;
    let pl = r.json();
    let pid = pl["id"].as_str().unwrap().to_string();
    // soundtrack cue at playlist level.
    let st = app
        .call(
            "POST",
            "/v1/soundtracks",
            Some(json!({
                "space_id": g, "name": "Bed", "tracks": [aud]
            })),
        )
        .await
        .created()
        .json();
    let put = json!({
        "base_version": 1, "name": "P", "loop": true, "defaults": pl["defaults"], "items": pl["items"],
        "soundtrack": { "mode": "set", "soundtrack_id": st["id"] },
    });
    let _r = app
        .call("PUT", &format!("/v1/playlists/{pid}"), Some(put))
        .await
        .ok();

    let (screen_id, token) = pair(&app, &g, "Lobby TV", Some(&pid)).await;

    let r = app.call_as(&token, "GET", "/v1/me", None).await;
    assert_eq!(r.json()["kind"], "device");
    assert_eq!(r.json()["screen_id"], screen_id);

    let r = app
        .call_as(&token, "GET", "/v1/device/manifest", None)
        .await
        .ok();
    let etag = r.headers[header::ETAG].to_str().unwrap().to_string();
    let m = r.json();
    assert_eq!(m["screen_name"], "Lobby TV");
    assert_eq!(m["playlist"]["version"], 2);
    let shas: Vec<&str> = m["assets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["sha256"].as_str().unwrap())
        .collect();
    assert_eq!(
        shas,
        vec![
            sha_aud.as_str(),
            sha_v1.as_str(),
            sha_img.as_str(),
            sha_p1.as_str(),
            sha_p2.as_str(),
            sha_v2.as_str()
        ]
    );
    let idx: Vec<i64> = m["assets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["first_use_index"].as_i64().unwrap())
        .collect();
    assert_eq!(idx, vec![0, 0, 1, 2, 2, 3]);
    assert_eq!(m["assets"][1]["path"], format!("/v1/blobs/{sha_v1}"));
    assert_eq!(m["assets"][1]["mime"], "video/mp4");
    assert_eq!(m["media"].as_array().unwrap().len(), 6);

    let _r = app
        .send(
            "GET",
            "/v1/device/manifest",
            Some(&token),
            &[("if-none-match", &etag)],
            Body::empty(),
            false,
        )
        .await
        .expect(StatusCode::NOT_MODIFIED);

    let _r = app
        .call_as(&token, "GET", &format!("/v1/blobs/{sha_v1}"), None)
        .await
        .found();
    let _r = app
        .call_as(&token, "GET", "/v1/media", None)
        .await
        .forbidden();
    let _r = app
        .call("GET", "/v1/device/manifest", None)
        .await
        .unauthorized();

    let _r = app
        .call(
            "POST",
            &format!("/v1/screens/{screen_id}/command"),
            Some(json!({ "name": "next" })),
        )
        .await
        .conflict();

    let r = app
        .call(
            "PATCH",
            &format!("/v1/screens/{screen_id}"),
            Some(json!({ "fallback_playlist_id": null })),
        )
        .await;
    assert!(r.json().get("fallback_playlist_id").is_none());
    let r = app
        .call_as(&token, "GET", "/v1/device/manifest", None)
        .await;
    assert_ne!(r.headers[header::ETAG].to_str().unwrap(), etag);
    assert!(r.json().get("playlist").is_none());

    let _r = app
        .call("DELETE", &format!("/v1/screens/{screen_id}"), None)
        .await
        .no_content();
    let _r = app
        .call_as(&token, "GET", "/v1/device/manifest", None)
        .await
        .unauthorized();
}

#[tokio::test]
async fn device_selects_playlist() {
    let app = App::new().await;
    let g = app.space().await;
    let other = app.space().await;
    let (img, _) = app.media(&g, "image", "image/png", b"img").await;
    let a = app
        .playlist(
            &app.token,
            &g,
            "A",
            json!([{ "kind": "image", "media_id": img }]),
        )
        .await;
    let b = app.playlist(&app.token, &g, "B", json!([])).await;
    let foreign = app.playlist(&app.token, &other, "X", json!([])).await;
    let (screen_id, token) = pair(&app, &g, "Hall", None).await;

    let tree = app.get_as(&token, "/v1/device/playlists").await;
    assert_eq!(tree.as_array().unwrap().len(), 1);
    assert_eq!(
        (tree[0]["kind"].as_str(), tree[0]["id"].as_str()),
        (Some("space"), Some(g.as_str()))
    );
    let names: Vec<&str> = tree[0]["children"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["A", "B"]);

    let _r = app
        .call_as(
            &token,
            "PUT",
            "/v1/device/playlist",
            Some(json!({ "playlist_id": a })),
        )
        .await
        .no_content();
    let r = app
        .call("GET", &format!("/v1/screens/{screen_id}"), None)
        .await;
    assert_eq!(r.json()["fallback_playlist_id"], a);
    let r = app
        .call_as(&token, "GET", "/v1/device/manifest", None)
        .await;
    assert_eq!(r.json()["playlist"]["id"], a);
    assert_eq!(r.json()["playlist"]["space_id"], g.as_str());
    assert_eq!(r.json()["spaces"][0]["id"], g.as_str());

    let _r = app
        .call_as(
            &token,
            "PUT",
            "/v1/device/playlist",
            Some(json!({ "playlist_id": foreign })),
        )
        .await
        .unprocessable();
    let _r = app
        .call_as(
            &token,
            "PUT",
            "/v1/device/playlist",
            Some(json!({ "playlist_id": b })),
        )
        .await
        .no_content();
    let _r = app
        .call_as(
            &token,
            "PUT",
            "/v1/device/playlist",
            Some(json!({ "fallback_playlist_id": null })),
        )
        .await
        .no_content();
    let r = app
        .call("GET", &format!("/v1/screens/{screen_id}"), None)
        .await;
    assert!(r.json().get("fallback_playlist_id").is_none());

    let _r = app
        .call("GET", "/v1/device/playlists", None)
        .await
        .unauthorized();
    let _r = app
        .call(
            "PUT",
            "/v1/device/playlist",
            Some(json!({ "playlist_id": a })),
        )
        .await
        .unauthorized();
}

#[tokio::test]
async fn floor_plans_and_placement() {
    let app = App::new().await;
    let g = app.space().await;
    let (screen, _) = pair(&app, &g, "Hall", None).await;

    let missing = "0".repeat(64);
    let _r = app
        .call(
            "POST",
            "/v1/floor-plans",
            Some(json!({ "team_id": g, "name": "Ground", "image_sha256": missing })),
        )
        .await
        .unprocessable();
    let sha = app.upload_bucket(b"map").await;
    let plan = app
        .call("POST", "/v1/floor-plans", Some(json!({ "team_id": g, "name": " Ground ", "image_sha256": sha, "image_width": 1600, "image_height": 900 })))
        .await.created().json();
    assert_eq!(plan["name"], "Ground");
    assert_eq!(plan["position"], 0);
    for (w, h) in [(100_001, 900), (1600, i64::MAX)] {
        let r = app
            .call(
                "POST",
                "/v1/floor-plans",
                Some(json!({ "name": "Huge", "image_width": w, "image_height": h })),
            )
            .await
            .unprocessable();
        assert_eq!(r.json()["reason"], "image_too_large");
    }
    let plan_id = plan["id"].as_str().unwrap().to_string();
    let r = app
        .call(
            "POST",
            "/v1/floor-plans",
            Some(json!({ "team_id": g, "name": "Upstairs" })),
        )
        .await;
    assert_eq!(r.json()["position"], 1);

    let _r = app
        .call(
            "PATCH",
            &format!("/v1/screens/{screen}"),
            Some(json!({ "placement": { "floor_plan_id": plan_id, "x": 1.5, "y": 0.2 } })),
        )
        .await
        .bad_request();
    let r = app
        .call(
            "PATCH",
            &format!("/v1/screens/{screen}"),
            Some(json!({ "placement": { "floor_plan_id": plan_id, "x": 0.25, "y": 0.75 } })),
        )
        .await
        .ok();
    assert_eq!(r.json()["placement"]["x"], 0.25);
    assert_eq!(r.json()["placement"]["width"], 0.16);
    assert_eq!(r.json()["placement"]["style"], "preview");
    let sized =
        json!({ "floor_plan_id": plan_id, "x": 0.25, "y": 0.75, "width": 0.3, "style": "icon" });
    let r = app
        .call(
            "PATCH",
            &format!("/v1/screens/{screen}"),
            Some(json!({ "placement": sized })),
        )
        .await
        .ok();
    assert_eq!(r.json()["placement"]["width"], 0.3);
    assert_eq!(r.json()["placement"]["style"], "icon");
    for width in [0.0, 0.9] {
        let _r = app
            .call(
                "PATCH",
                &format!("/v1/screens/{screen}"),
                Some(json!({ "placement": { "floor_plan_id": plan_id, "x": 0.2, "y": 0.2, "width": width } })),
            )
            .await.bad_request();
    }

    let r = app
        .call(
            "PUT",
            &format!("/v1/floor-plans/{plan_id}"),
            Some(json!({ "team_id": g, "name": "Lobby floor", "image_sha256": null })),
        )
        .await
        .ok();
    assert!(r.json().get("image_sha256").is_none());
    assert_eq!(r.json()["position"], 0);

    let r = app
        .call("GET", &format!("/v1/floor-plans?team_id={g}"), None)
        .await;
    assert_eq!(r.json().as_array().unwrap().len(), 2);

    let _r = app
        .call("DELETE", &format!("/v1/floor-plans/{plan_id}"), None)
        .await
        .no_content();
    let r = app
        .call("GET", &format!("/v1/screens/{screen}"), None)
        .await;
    assert!(r.json().get("placement").is_none());

    let _r = app
        .call(
            "PATCH",
            &format!("/v1/screens/{screen}"),
            Some(json!({ "placement": { "floor_plan_id": plan_id, "x": 0.1, "y": 0.1 } })),
        )
        .await
        .unprocessable();
}

#[tokio::test]
async fn a_screen_whose_device_turns_monitor_says_so() {
    let app = App::new().await;
    let g = app.space().await;
    let (stage, _) = pair(&app, &g, "Stage", None).await;
    let (foh, _) = pair(&app, &g, "Booth", None).await;
    let screen = |id: &str| format!("/v1/screens/{id}");
    let node = app.call("GET", &screen(&foh), None).await.json()["node_id"]
        .as_str()
        .unwrap()
        .to_string();
    let assign = |version: i64, job: &str, target: &str| {
        let body = json!({ "base_version": version, "assignments": [{ "output_key": "main", "job": job, "screen_id": target }] });
        let uri = format!("/v1/nodes/{node}/assignments");
        let app = &app;
        async move {
            app.call("PUT", &uri, Some(body)).await.ok().json()["version"]
                .as_i64()
                .unwrap()
        }
    };
    let current = app
        .call("GET", &format!("/v1/nodes/{node}/assignments"), None)
        .await
        .json()["version"]
        .as_i64()
        .unwrap();

    let version = assign(current, "confidence", &stage).await;
    let r = app.call("GET", &screen(&foh), None).await.json();
    assert!(r.get("node_id").is_none());
    assert_eq!(r["monitoring"]["node_id"], node.as_str());
    assert_eq!(r["monitoring"]["job"], "confidence");
    assert_eq!(r["monitoring"]["screen_id"], stage.as_str());
    assert_eq!(r["monitoring"]["online"], false);
    let r = app.call("GET", &screen(&stage), None).await.json();
    assert!(r.get("monitoring").is_none());

    assign(version, "program", &foh).await;
    let r = app.call("GET", &screen(&foh), None).await.json();
    assert_eq!(r["node_id"], node.as_str());
    assert!(r.get("monitoring").is_none());
}

#[tokio::test]
async fn single_pairing_creates_node_and_screen() {
    let app = App::new().await;
    let g = app.space().await;
    let (screen_id, token) = pair(&app, &g, "Hall", None).await;
    let screen = app
        .call("GET", &format!("/v1/screens/{screen_id}"), None)
        .await
        .json();
    assert_eq!(screen["output_keys"], json!(["main"]));
    let node_id = screen["node_id"].as_str().unwrap();
    let r = app
        .call("GET", &format!("/v1/nodes?team_id={g}"), None)
        .await;
    assert_eq!(r.json().as_array().unwrap().len(), 1);
    assert_eq!(r.json()[0]["id"], node_id);
    assert_eq!(r.json()[0]["screen_ids"], json!([screen_id]));

    let r = app.call_as(&token, "GET", "/v1/device/node", None).await;
    assert_eq!(r.json()["node"]["id"], node_id);
    assert_eq!(r.json()["screens"][0]["id"], screen_id);

    // Explicit `screen_id` works. Someone else's screen doesn't.
    let _r = app
        .call_as(
            &token,
            "GET",
            &format!("/v1/device/manifest?screen_id={screen_id}"),
            None,
        )
        .await
        .ok();
    let (other, _) = pair(&app, &g, "Other", None).await;
    let _r = app
        .call_as(
            &token,
            "GET",
            &format!("/v1/device/manifest?screen_id={other}"),
            None,
        )
        .await
        .not_found();
    let _r = app
        .call_as(
            &token,
            "PUT",
            "/v1/device/playlist",
            Some(json!({ "screen_id": other, "playlist_id": null })),
        )
        .await
        .not_found();
    let _r = app
        .call_as(
            &token,
            "PUT",
            "/v1/device/playlist",
            Some(json!({ "screen_id": screen_id, "playlist_id": null })),
        )
        .await
        .no_content();

    // Editors can't reach device endpoints. Devices can't list node teams' data.
    let _r = app
        .call("GET", "/v1/device/node", None)
        .await
        .unauthorized();
}

#[tokio::test]
async fn node_outputs_and_screen_creation() {
    let app = App::new().await;
    let g = app.space().await;
    let (node_id, token) = pair_node(&app, &g, "Mac mini").await;

    // No screens yet. Implicit resolution is ambiguous.
    let r = app
        .call_as(&token, "GET", "/v1/device/manifest", None)
        .await
        .unprocessable();
    assert_eq!(r.json()["code"], "screen_id_required");

    let r = app
        .call_as(
            &token,
            "POST",
            "/v1/device/screens",
            Some(json!({ "output_key": "hdmi-1", "name": "Left" })),
        )
        .await
        .unprocessable();
    assert_eq!(r.json()["code"], "unknown_output");

    let outputs = json!([
        { "key": "hdmi-1", "kind": "display", "name": "Left", "role": "program" },
        { "key": "hdmi-2", "kind": "external", "name": "Right", "role": "program", "format": "1080p60" },
        { "key": "dl-1", "kind": "decklink", "name": "DeckLink 1", "role": "none", "format": "1920x1080@59.94",
          "supported_formats": ["1920x1080@50", "1920x1080@59.94", "3840x2160@29.97"] },
        { "key": "v-1", "kind": "virtual", "name": "Virtual", "role": "confidence", "audio_device": "BlackHole" },
    ]);
    let r = app
        .call_as(&token, "PUT", "/v1/device/outputs", Some(outputs.clone()))
        .await
        .ok();
    let dl = r.json()["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["key"] == "dl-1")
        .cloned()
        .unwrap();
    assert_eq!(dl["supported_formats"].as_array().unwrap().len(), 3);
    let many: Vec<String> = (0..129).map(|i| format!("mode-{i}")).collect();
    let r = app
        .call_as(
            &token,
            "PUT",
            "/v1/device/outputs",
            Some(json!([{ "key": "dl-1", "kind": "decklink", "name": "DL", "supported_formats": many }])),
        )
        .await.unprocessable();
    assert_eq!(r.json()["reason"], "too_many_formats");
    let bad = json!([{ "key": "a", "kind": "hdmi", "name": "A", "role": "program" }]);
    assert_eq!(
        app.call_as(&token, "PUT", "/v1/device/outputs", Some(bad))
            .await
            .status,
        StatusCode::BAD_REQUEST
    );
    let dup = json!([
        { "key": "a", "kind": "display", "name": "A", "role": "program" },
        { "key": "a", "kind": "display", "name": "B", "role": "program" },
    ]);
    assert_eq!(
        app.call_as(&token, "PUT", "/v1/device/outputs", Some(dup))
            .await
            .status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
    // Reported `screen_id` is ignored. Stored role comes from empty assignments.
    let foreign = json!([{ "key": "a", "kind": "display", "name": "A", "role": "program", "screen_id": "nope" }]);
    let r = app
        .call_as(&token, "PUT", "/v1/device/outputs", Some(foreign))
        .await
        .ok();
    assert!(
        r.json()["outputs"][0].get("screen_id").is_none(),
        "{:?}",
        r.json()
    );
    assert_eq!(r.json()["outputs"][0]["role"], "none");
    let _r = app
        .call_as(&token, "PUT", "/v1/device/outputs", Some(outputs))
        .await
        .ok();
    let r = app.call("GET", &format!("/v1/nodes/{node_id}"), None).await;
    assert_eq!(r.json()["outputs"].as_array().unwrap().len(), 4);

    let left = app
        .call_as(
            &token,
            "POST",
            "/v1/device/screens",
            Some(json!({ "output_key": "hdmi-1", "name": " Left TV " })),
        )
        .await
        .created()
        .json();
    assert_eq!(left["name"], "Left TV");
    assert_eq!(left["space_ids"], json!([]));
    assert_eq!(left["node_id"], node_id);
    assert_eq!(left["output_keys"], json!(["hdmi-1"]));
    let left_id = left["id"].as_str().unwrap().to_string();

    let r = app
        .call_as(
            &token,
            "POST",
            "/v1/device/screens",
            Some(json!({ "output_key": "hdmi-1", "name": "Again" })),
        )
        .await
        .conflict();
    assert_eq!(r.json()["code"], "output_has_screen");

    // One screen. Implicit works. Two screens. Implicit stops. Explicit works.
    let r = app
        .call_as(&token, "GET", "/v1/device/manifest", None)
        .await
        .ok();
    assert_eq!(r.json()["screen_id"], left_id);
    let right_id = app
        .call_as(
            &token,
            "POST",
            "/v1/device/screens",
            Some(json!({ "output_key": "hdmi-2", "name": "Right" })),
        )
        .await
        .created()
        .id();
    let _r = app
        .call_as(&token, "GET", "/v1/device/manifest", None)
        .await
        .unprocessable();
    let r = app
        .call_as(
            &token,
            "GET",
            &format!("/v1/device/manifest?screen_id={right_id}"),
            None,
        )
        .await
        .ok();
    assert_eq!(r.json()["screen_name"], "Right");
    let _r = app
        .call_as(&token, "GET", "/v1/device/playlists", None)
        .await
        .unprocessable();
    let _r = app
        .call_as(
            &token,
            "GET",
            &format!("/v1/device/playlists?screen_id={left_id}"),
            None,
        )
        .await
        .ok();

    let r = app.call_as(&token, "GET", "/v1/device/node", None).await;
    assert_eq!(r.json()["screens"].as_array().unwrap().len(), 2);
    let node = app
        .call("GET", &format!("/v1/nodes/{node_id}"), None)
        .await
        .json();
    assert_eq!(node["screen_ids"].as_array().unwrap().len(), 2);
    let out = node["outputs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["key"] == "hdmi-1")
        .unwrap()
        .clone();
    assert_eq!(out["screen_id"], left_id);

    // Replacing outputs never deletes screens.
    let _r = app
        .call_as(&token, "PUT", "/v1/device/outputs", Some(json!([])))
        .await
        .ok();
    assert_eq!(
        app.call("GET", &format!("/v1/screens/{left_id}"), None)
            .await
            .status,
        StatusCode::OK
    );

    // Deleting a screen of multi-output node keeps node and token.
    let _r = app
        .call("DELETE", &format!("/v1/screens/{right_id}"), None)
        .await
        .no_content();
    assert_eq!(
        app.call_as(&token, "GET", "/v1/device/node", None)
            .await
            .status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn node_socket_routes_screen_messages_and_jump() {
    let app = App::new().await;
    let g = app.space().await;
    let (node_id, token) = pair_node(&app, &g, "Mac mini").await;
    app.call_as(
        &token,
        "PUT",
        "/v1/device/outputs",
        Some(json!([
            { "key": "a", "kind": "display", "name": "A", "role": "program" },
            { "key": "b", "kind": "display", "name": "B", "role": "program" },
        ])),
    )
    .await;
    let mk = |key: &str| json!({ "output_key": key, "name": key });
    let a = app
        .call_as(&token, "POST", "/v1/device/screens", Some(mk("a")))
        .await
        .id();
    let b = app
        .call_as(&token, "POST", "/v1/device/screens", Some(mk("b")))
        .await
        .id();

    // Offline. A valid jump is delivered nowhere.
    let jump = json!({ "name": "jump", "item_index": 2, "step_index": 1 });
    let _r = app
        .call(
            "POST",
            &format!("/v1/screens/{a}/command"),
            Some(jump.clone()),
        )
        .await
        .conflict();
    assert_eq!(
        app.call("GET", &format!("/v1/screens/{a}"), None)
            .await
            .json()["online"],
        false
    );

    let (_conn, mut rx) = app.state.hub.register_node(&node_id);
    assert_eq!(
        app.call("GET", &format!("/v1/screens/{b}"), None)
            .await
            .json()["online"],
        true
    );

    let _r = app
        .call("POST", &format!("/v1/screens/{b}/command"), Some(jump))
        .await
        .expect(StatusCode::ACCEPTED);
    let Some(Out::Msg(m)) = rx.recv().await else {
        panic!("no message")
    };
    let m: Value = serde_json::from_str(&m).unwrap();
    assert_eq!(m["type"], "command");
    assert_eq!(m["screen_id"], b);
    assert_eq!(m["command"]["name"], "jump");
    assert_eq!(m["command"]["item_index"], 2);
    assert_eq!(m["command"]["step_index"], 1);

    let _r = app
        .call(
            "POST",
            &format!("/v1/screens/{a}/command"),
            Some(json!({ "name": "jump" })),
        )
        .await
        .bad_request();
    let _r = app
        .call(
            "POST",
            &format!("/v1/screens/{a}/command"),
            Some(json!({ "name": "next" })),
        )
        .await
        .expect(StatusCode::ACCEPTED);
    let Some(Out::Msg(m)) = rx.recv().await else {
        panic!("no message")
    };
    assert_eq!(serde_json::from_str::<Value>(&m).unwrap()["screen_id"], a);

    // Manifest changes are routed to node. They name the screen.
    let _r = app
        .call(
            "PATCH",
            &format!("/v1/screens/{a}"),
            Some(json!({ "fallback_playlist_id": null })),
        )
        .await
        .ok();
    let Some(Out::Msg(m)) = rx.recv().await else {
        panic!("no message")
    };
    let m: Value = serde_json::from_str(&m).unwrap();
    assert_eq!(
        (
            m["type"].as_str(),
            m["screen_id"].as_str(),
            m["version"].as_i64()
        ),
        (Some("manifest_changed"), Some(a.as_str()), Some(0))
    );
}

#[tokio::test]
async fn delete_node_keeps_screens_unplaced_and_revokes_the_token() {
    let app = App::new().await;
    let g = app.space().await;
    let (node, token) = pair_node(&app, &g, "Mac mini").await;
    app.call_as(
        &token,
        "PUT",
        "/v1/device/outputs",
        Some(json!([
            { "key": "a", "kind": "display", "name": "A" },
            { "key": "b", "kind": "display", "name": "B" },
        ])),
    )
    .await;
    let mk = |key: &str| json!({ "output_key": key, "name": key });
    let a = app
        .call_as(&token, "POST", "/v1/device/screens", Some(mk("a")))
        .await
        .id();
    let b = app
        .call_as(&token, "POST", "/v1/device/screens", Some(mk("b")))
        .await
        .id();
    app.put_screen(&a, &[&g]).await;

    // Schedule entry and space on first screen must survive deletion.
    let playlist = app.playlist(&app.token, &g, "P", json!([])).await;
    let entry_id = app
        .call(
            "POST",
            "/v1/schedule",
            Some(json!({ "playlist_id": playlist, "kind": "once", "screen_ids": [a], "starts_at": at(1, 10), "ends_at": at(1, 12) })),
        )
        .await.created().id();

    let principal = screen_server::auth::authenticate(&app.state, &app.token)
        .await
        .unwrap();
    let (_conn, mut rx) = app.state.hub.register_user(principal);
    let (_node_conn, mut node_rx) = app.state.hub.register_node(&node);
    let _r = app
        .call("DELETE", &format!("/v1/nodes/{node}"), None)
        .await
        .no_content();

    // Device unpaired. Gets message. Socket closes. Token dies.
    assert_eq!(recv_json(&mut node_rx).await["type"], "unpaired");
    assert!(matches!(node_rx.recv().await, Some(Out::Close)));
    assert_eq!(
        app.call_as(&token, "GET", "/v1/device/node", None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        app.call("GET", &format!("/v1/nodes/{node}"), None)
            .await
            .status,
        StatusCode::NOT_FOUND
    );

    // Studio hears about node and both screens, in order.
    let mut kinds = vec![];
    for _ in 0..5 {
        kinds.push(recv_json(&mut rx).await);
    }
    assert_eq!(kinds[0]["type"], "node_updated");
    assert_eq!(kinds[0]["node_id"], node);
    for (i, id) in [&a, &b].into_iter().enumerate() {
        assert_eq!(kinds[1 + i * 2]["type"], "screen_offline");
        assert_eq!(kinds[2 + i * 2]["type"], "screen_updated");
        assert_eq!(kinds[1 + i * 2]["screen_id"].as_str(), Some(id.as_str()));
        assert_eq!(kinds[2 + i * 2]["screen_id"].as_str(), Some(id.as_str()));
    }

    for id in [&a, &b] {
        let screen = app
            .call("GET", &format!("/v1/screens/{id}"), None)
            .await
            .json();
        assert!(screen["node_id"].is_null(), "{screen}");
        assert_eq!(screen["output_keys"], json!([]));
    }
    let first = app
        .call("GET", &format!("/v1/screens/{a}"), None)
        .await
        .json();
    assert_eq!(first["space_ids"], json!([g]));
    let entry_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM schedule_entries WHERE id = ?")
        .bind(&entry_id)
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert_eq!(entry_count, 1, "the schedule is untouched");
    let assignments: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM assignments WHERE node_id = ?")
        .bind(&node)
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert_eq!(assignments, 0);
    let log = app
        .call("GET", "/v1/audit-log?action=node.deleted", None)
        .await
        .json();
    assert_eq!(log.as_array().unwrap().len(), 1);
    assert_eq!(log[0]["target"], json!(node));
    assert_eq!(log[0]["detail"]["screens"], "keep");
}

#[tokio::test]
async fn delete_node_deletes_its_screens_with_the_screen_logic() {
    let app = App::new().await;
    let g = app.space().await;
    let (node, token) = pair_node(&app, &g, "Mac mini").await;
    app.call_as(
        &token,
        "PUT",
        "/v1/device/outputs",
        Some(json!([
            { "key": "a", "kind": "display", "name": "A" },
            { "key": "b", "kind": "display", "name": "B" },
        ])),
    )
    .await;
    let mk = |key: &str| json!({ "output_key": key, "name": key });
    let a = app
        .call_as(&token, "POST", "/v1/device/screens", Some(mk("a")))
        .await
        .id();
    let b = app
        .call_as(&token, "POST", "/v1/device/screens", Some(mk("b")))
        .await
        .id();

    // Another node watches first screen. Its assignment must go off.
    let (controller, ct) = pair_mode(&app, &g, "iPad", "controller").await;
    outputs(&app, &ct).await;
    let _r = put_n(
        &app,
        &controller,
        0,
        json!([{ "output_key": "a", "job": "control", "screen_id": &a }]),
    )
    .await
    .ok();
    let (_conn, mut controller_rx) = app.state.hub.register_node(&controller);

    let _r = app
        .call("DELETE", &format!("/v1/nodes/{node}?screens=delete"), None)
        .await
        .no_content();
    for id in [&a, &b] {
        assert_eq!(
            app.call("GET", &format!("/v1/screens/{id}"), None)
                .await
                .status,
            StatusCode::NOT_FOUND
        );
    }
    assert_eq!(
        app.call("GET", &format!("/v1/nodes/{node}"), None)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        app.call_as(&token, "GET", "/v1/device/node", None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );

    let assignments = app
        .call("GET", &format!("/v1/nodes/{controller}/assignments"), None)
        .await
        .json();
    assert_eq!(assignments["assignments"][0]["job"], "off");
    assert!(assignments["assignments"][0].get("screen_id").is_none());
    // Watcher job turned off. Studio, not device, gets `node_updated`.
    assert_eq!(
        recv_json(&mut controller_rx).await["type"],
        "assignments_changed"
    );

    let log = app
        .call("GET", "/v1/audit-log?action=node.deleted", None)
        .await
        .json();
    assert_eq!(log.as_array().unwrap().len(), 1);
    assert_eq!(log[0]["detail"]["screens"], "delete");
    let ids: Vec<String> = log[0]["detail"]["screen_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(ids.contains(&a) && ids.contains(&b));
}

#[tokio::test]
async fn delete_node_is_admin_only_and_validates_its_query() {
    let o = org().await;
    let app = &o.app;
    let (node, _) = pair_node(app, "", "Mini").await;
    let _r = app
        .call_as(&o.le, "DELETE", &format!("/v1/nodes/{node}"), None)
        .await
        .forbidden();
    assert_eq!(
        app.call("GET", &format!("/v1/nodes/{node}"), None)
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        app.call("DELETE", "/v1/nodes/unknown", None).await.status,
        StatusCode::NOT_FOUND
    );
    let r = app
        .call("DELETE", &format!("/v1/nodes/{node}?screens=other"), None)
        .await
        .bad_request();
    assert_eq!(r.json()["reason"], "invalid_query");
}

async fn put_a(app: &App, token: &str, base: i64, list: Value) -> Resp {
    app.call_as(
        token,
        "PUT",
        "/v1/device/assignments",
        Some(json!({ "base_version": base, "assignments": list })),
    )
    .await
}

async fn recv_json(rx: &mut tokio::sync::mpsc::Receiver<Out>) -> Value {
    let Some(Out::Msg(m)) = rx.recv().await else {
        panic!("no message")
    };
    serde_json::from_str(&m).unwrap()
}

#[tokio::test]
async fn assignments_validation_and_versions() {
    let app = App::new().await;
    let g = app.space().await;
    let (node, token, screen) = player(&app, &g, "Mini").await;
    // `create_screen` made the screen job.
    let cur = app
        .call_as(&token, "GET", "/v1/device/assignments", None)
        .await
        .json();
    assert_eq!(cur["mode"], "player");
    assert_eq!(cur["version"], 1);
    assert_eq!(cur["assignments"][0]["job"], "program");
    assert_eq!(cur["assignments"][0]["screen_id"], screen);
    let node_json = app
        .call("GET", &format!("/v1/nodes/{node}"), None)
        .await
        .json();
    assert_eq!(
        (
            node_json["assignments_version"].as_i64(),
            node_json["applied_assignments_version"].as_i64()
        ),
        (Some(1), Some(1))
    );

    let keep = json!({ "output_key": "a", "job": "program", "screen_id": screen });
    let bad = |list: Value| put_a(&app, &token, 1, list);
    assert_eq!(
        bad(json!([keep, { "output_key": "zzz", "job": "control", "screen_id": screen }]))
            .await
            .unprocessable()
            .error_code(),
        "unknown_output"
    );
    assert_eq!(
        bad(json!([keep, { "output_key": "dl", "job": "control", "screen_id": screen }]))
            .await
            .unprocessable()
            .error_code(),
        "control_needs_input"
    );
    assert_eq!(
        bad(json!([keep, { "output_key": "v", "job": "control", "screen_id": screen }]))
            .await
            .unprocessable()
            .error_code(),
        "control_needs_input"
    );
    // Device can only use assigned screens. Studio can't take another node's screen.
    let (_n2, _t2, other) = player(&app, &g, "Other").await;
    assert_eq!(
        bad(json!([keep, { "output_key": "b", "job": "control", "screen_id": other }]))
            .await
            .forbidden()
            .error_code(),
        "target_not_assigned"
    );
    let c = put_n(
        &app,
        &node,
        1,
        json!([keep, { "output_key": "b", "job": "program", "screen_id": other }]),
    )
    .await
    .unprocessable()
    .error_code();
    assert_eq!(c, "screen_must_be_local");
    let c = put_n(
        &app,
        &node,
        1,
        json!([keep, { "output_key": "b", "job": "control", "screen_id": "nope" }]),
    )
    .await
    .unprocessable()
    .error_code();
    assert_eq!(c, "unknown_screen");
    assert_eq!(
        bad(json!([keep, { "output_key": "b", "job": "control" }]))
            .await
            .unprocessable()
            .error_code(),
        "screen_required"
    );
    // Unknown outputs are only allowed when off.
    let ok = bad(json!([keep, { "output_key": "gone", "job": "off" }]))
        .await
        .ok();
    assert_eq!(ok.json()["version"], 2);

    // Several outputs of one device may play a screen's audio; a second device may not.
    let audio = |key: &str, job: &str, sid: &str| json!({ "output_key": key, "job": job, "screen_id": sid, "settings": { "audio": { "enabled": true, "delay_ms": 40 } } });
    let both = put_a(
        &app,
        &token,
        2,
        json!([
            audio("a", "program", &screen),
            audio("b", "program", &screen)
        ]),
    )
    .await
    .ok()
    .json();
    assert_eq!(
        both["assignments"][1]["settings"]["audio"]["delay_ms"], 40,
        "{both}"
    );
    let (n4, t4) = pair_mode(&app, &g, "iPad", "controller").await;
    outputs(&app, &t4).await;
    let r = put_n(&app, &n4, 0, json!([audio("a", "control", &screen)])).await;
    assert_eq!(r.unprocessable().error_code(), "audio_conflict");

    // Stale `base_version`. 409 with current body.
    let body = put_a(&app, &token, 1, json!([])).await.conflict().json();
    assert_eq!(body["code"], "version_conflict");
    assert_eq!(body["current"]["version"], 3);
    assert_eq!(body["current"]["assignments"][0]["screen_id"], screen);
    assert_eq!(
        body["current"]["assignments"][0]["settings"]["audio"]["enabled"],
        true
    );
}

#[tokio::test]
async fn a_screen_output_plays_audio_until_it_is_turned_off() {
    let app = App::new().await;
    let g = app.space().await;
    let (node, token, screen) = player(&app, &g, "Mini").await;
    let current = || async {
        app.call_as(&token, "GET", "/v1/device/assignments", None)
            .await
            .ok()
            .json()
    };
    let audio = |set: &Value, key: &str| {
        set["assignments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["output_key"] == key)
            .unwrap()["settings"]["audio"]["enabled"]
            .clone()
    };
    // Creating a screen stores no settings.
    let set = current().await;
    assert_eq!(audio(&set, "a"), true, "{set}");

    // Leaving the setting out means on; a mirror gets none.
    let base = set["version"].as_i64().unwrap();
    let keep = json!({ "output_key": "a", "job": "program", "screen_id": screen });
    let set = put_a(
        &app,
        &token,
        base,
        json!([keep, { "output_key": "b", "job": "mirror", "mirror_of": screen }]),
    )
    .await
    .ok()
    .json();
    assert_eq!(audio(&set, "a"), true, "{set}");
    assert_eq!(audio(&set, "b"), Value::Null, "{set}");

    // An explicit off is kept, through a later save by someone else.
    let off = json!({ "output_key": "a", "job": "program", "screen_id": screen, "settings": { "audio": { "enabled": false } } });
    let set = put_n(&app, &node, set["version"].as_i64().unwrap(), json!([off]))
        .await
        .ok()
        .json();
    assert_eq!(audio(&set, "a"), false, "{set}");
    assert_eq!(audio(&current().await, "a"), false);

    // Another output's "off" doesn't follow it into a new screen.
    let watching = json!({ "output_key": "b", "job": "confidence", "screen_id": screen, "settings": { "audio": { "enabled": false } } });
    let set = put_n(
        &app,
        &node,
        set["version"].as_i64().unwrap(),
        json!([off, watching]),
    )
    .await
    .ok()
    .json();
    assert_eq!(audio(&set, "b"), Value::Null, "{set}");
    app.call_as(
        &token,
        "POST",
        "/v1/device/screens",
        Some(json!({ "output_key": "b", "name": "Second" })),
    )
    .await
    .created();
    assert_eq!(audio(&current().await, "b"), true);
}

#[tokio::test]
async fn controller_mode_limits_jobs() {
    let app = App::new().await;
    let g = app.space().await;
    let (_p, _pt, screen) = player(&app, &g, "Mini").await;
    let (node, token) = pair_mode(&app, &g, "iPad", "controller").await;
    outputs(&app, &token).await;
    let r = put_n(
        &app,
        &node,
        0,
        json!([{ "output_key": "a", "job": "program", "screen_id": screen }]),
    )
    .await;
    assert_eq!(r.unprocessable().error_code(), "job_not_allowed_in_mode");
    // Controller devices own no screens. Creating one refused.
    let r = app
        .call_as(
            &token,
            "POST",
            "/v1/device/screens",
            Some(json!({ "output_key": "a", "name": "x" })),
        )
        .await;
    assert_eq!(r.unprocessable().error_code(), "job_not_allowed_in_mode");
    // `control` and `confidence` can target any screen on any controller output.
    let r = put_n(&app, &node, 0, json!([
        { "output_key": "a", "job": "control", "screen_id": screen, "settings": { "view": "operator", "clock": 24 } },
        { "output_key": "b", "job": "confidence", "screen_id": screen, "settings": { "clock": 12, "show_as": "window" } },
        { "output_key": "dl", "job": "off", "settings": { "format": "1920x1080@50", "enabled": true, "pixel_format": "2vuy", "idle": "hold" } },
    ])).await.ok();
    assert_eq!(r.json()["assignments"].as_array().unwrap().len(), 3);
    // Window mode is stored and returned; absent stays absent (a window).
    let shown = |key: &str| {
        r.json()["assignments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["output_key"] == key)
            .unwrap()["settings"]["show_as"]
            .clone()
    };
    assert_eq!((shown("a"), shown("b")), (Value::Null, json!("window")));
    // Shared output keeps chosen mode and on switch even with no job.
    let dl = r.json()["assignments"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["output_key"] == "dl")
        .cloned()
        .unwrap();
    assert_eq!(
        (
            dl["settings"]["format"].as_str(),
            dl["settings"]["enabled"].as_bool()
        ),
        (Some("1920x1080@50"), Some(true)),
        "{dl}"
    );
    assert_eq!(
        (
            dl["settings"]["pixel_format"].as_str(),
            dl["settings"]["idle"].as_str()
        ),
        (Some("2vuy"), Some("hold")),
        "{dl}"
    );
    let bad = put_n(
        &app,
        &node,
        1,
        json!([{ "output_key": "dl", "job": "off", "settings": { "pixel_format": "rgb" } }]),
    )
    .await;
    assert_eq!(bad.unprocessable().error_code(), "invalid_assignments");
    let bad = put_n(
        &app,
        &node,
        1,
        json!([{ "output_key": "dl", "job": "off", "settings": { "idle": "dim" } }]),
    )
    .await;
    assert_eq!(bad.unprocessable().error_code(), "invalid_assignments");
    let bad_clock = put_n(&app, &node, 1, json!([{ "output_key": "a", "job": "control", "screen_id": screen, "settings": { "clock": 5 } }])).await;
    assert_eq!(
        bad_clock.unprocessable().error_code(),
        "invalid_assignments"
    );

    // Device can rearrange its own assignments.
    let _r = put_a(
        &app,
        &token,
        1,
        json!([{ "output_key": "b", "job": "control", "screen_id": screen }]),
    )
    .await
    .ok();
}

#[tokio::test]
async fn device_capabilities_limit_jobs() {
    let app = App::new().await;
    let g = app.space().await;
    let (node, token, screen) = player(&app, &g, "Apple TV").await;

    // Unreported node omits capability field. Still accepts every job.
    assert!(app.call("GET", "/v1/nodes", None).await.json()[0]
        .get("capabilities")
        .is_none());
    assert!(app
        .call("GET", &format!("/v1/nodes/{node}"), None)
        .await
        .json()
        .get("capabilities")
        .is_none());
    assert!(app
        .call_as(&token, "GET", "/v1/device/node", None)
        .await
        .json()["node"]
        .get("capabilities")
        .is_none());
    let v = version(&app, &token).await;
    let v = put_a(
        &app,
        &token,
        v,
        json!([
            { "output_key": "a", "job": "program", "screen_id": screen },
            { "output_key": "b", "job": "control", "screen_id": screen },
        ]),
    )
    .await
    .ok()
    .json()["version"]
        .as_i64()
        .unwrap();

    // Bad reports include unknown platforms, missing fields, `off`, repeats, invalid caps.
    for body in [
        json!({ "platform": "watchos", "jobs": [], "max_virtual_outputs": 1 }),
        json!({ "platform": "tvos", "jobs": [] }),
        json!({ "platform": "tvos", "jobs": ["program", "off"], "max_virtual_outputs": 1 }),
        json!({ "platform": "tvos", "jobs": ["confidence", "confidence"], "max_virtual_outputs": 1 }),
        json!({ "platform": "tvos", "jobs": [], "max_virtual_outputs": 17 }),
        json!({ "platform": "tvos", "jobs": [], "max_virtual_outputs": -1 }),
    ] {
        let r = app
            .call_as(&token, "PUT", "/v1/device/capabilities", Some(body.clone()))
            .await;
        assert!(!r.status.is_success(), "{body}: {:?}", r.body);
    }
    let caps =
        json!({ "platform": "tvos", "jobs": ["program", "confidence"], "max_virtual_outputs": 2 });
    assert_eq!(
        app.call("PUT", "/v1/device/capabilities", Some(caps.clone()))
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );

    let principal = screen_server::auth::authenticate(&app.state, &app.token)
        .await
        .unwrap();
    let (_conn, mut rx) = app.state.hub.register_user(principal);
    let r = app
        .call_as(&token, "PUT", "/v1/device/capabilities", Some(caps.clone()))
        .await
        .ok();
    assert_eq!(r.json()["capabilities"], caps);
    assert_eq!(recv_json(&mut rx).await["type"], "node_updated");
    let _r = app
        .call_as(&token, "PUT", "/v1/device/capabilities", Some(caps.clone()))
        .await
        .ok();
    assert!(
        rx.try_recv().is_err(),
        "an unchanged report must not be broadcast"
    );

    for got in [
        app.call("GET", "/v1/nodes", None).await.json()[0].clone(),
        app.call("GET", &format!("/v1/nodes/{node}"), None)
            .await
            .json(),
        app.call_as(&token, "GET", "/v1/device/node", None)
            .await
            .json()["node"]
            .clone(),
    ] {
        assert_eq!(got["capabilities"], caps);
    }

    // Control job saved before report stays until assignments edited.
    let cur = app
        .call_as(&token, "GET", "/v1/device/assignments", None)
        .await
        .json();
    assert!(cur["assignments"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["job"] == "control"));
    let unsupported = || {
        json!([
            { "output_key": "a", "job": "program", "screen_id": screen },
            { "output_key": "b", "job": "control", "screen_id": screen },
        ])
    };
    let rejected = |r: Resp| async move {
        let r = r.unprocessable();
        let body = r.json();
        assert_eq!(body["code"], "invalid_assignments");
        assert_eq!(body["reason"], "job_not_supported");
        assert_eq!(
            body["params"],
            json!({ "job": "control", "output": "b", "platform": "tvos" })
        );
    };
    rejected(put_a(&app, &token, v, unsupported()).await).await;
    rejected(put_n(&app, &node, v, unsupported()).await).await;
    // Mode change re-saves kept control job. It is refused too.
    rejected(
        app.call_as(
            &token,
            "PUT",
            "/v1/device/mode",
            Some(json!({ "mode": "controller" })),
        )
        .await,
    )
    .await;

    let _r = put_a(
        &app,
        &token,
        v,
        json!([
            { "output_key": "a", "job": "program", "screen_id": screen },
            { "output_key": "b", "job": "confidence", "screen_id": screen },
            { "output_key": "dl", "job": "off" },
        ]),
    )
    .await
    .ok();
    // No unsupported job. Same mode change succeeds. Program dropped.
    let r = app
        .call_as(
            &token,
            "PUT",
            "/v1/device/mode",
            Some(json!({ "mode": "controller" })),
        )
        .await
        .ok();
    assert!(!r.json()["assignments"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["job"] == "program"));
}

#[tokio::test]
async fn unplace_on_job_removal_and_mode_change() {
    let app = App::new().await;
    let g = app.space().await;
    let (node, token, screen) = player(&app, &g, "Mini").await;
    let r = app
        .call_as(
            &token,
            "POST",
            "/v1/device/screens",
            Some(json!({ "output_key": "b", "name": "Second" })),
        )
        .await;
    let second = r.id();

    // Removing screen job unplaces. Never deletes.
    let v = version(&app, &token).await;
    let _r = put_a(
        &app,
        &token,
        v,
        json!([
            { "output_key": "a", "job": "off" },
            { "output_key": "b", "job": "program", "screen_id": second },
        ]),
    )
    .await
    .ok();
    let s = app
        .call("GET", &format!("/v1/screens/{screen}"), None)
        .await
        .json();
    assert!(
        s.get("node_id").is_none() && s["output_keys"] == json!([]),
        "{s}"
    );
    let listed = app
        .call("GET", &format!("/v1/screens?team_id={g}"), None)
        .await
        .json();
    assert!(listed
        .as_array()
        .unwrap()
        .iter()
        .any(|x| x["id"] == screen && x.get("node_id").is_none()));
    let n = app
        .call("GET", &format!("/v1/nodes/{node}"), None)
        .await
        .json();
    assert_eq!(n["screen_ids"], json!([second]));
    // Unplaced screen no longer device's. Studio can place it again.
    let v = version(&app, &token).await;
    let take = json!([
        { "output_key": "a", "job": "program", "screen_id": screen },
        { "output_key": "b", "job": "program", "screen_id": second },
    ]);
    assert_eq!(
        put_a(&app, &token, v, take).await.forbidden().error_code(),
        "target_not_assigned"
    );
    let _r = put_n(
        &app,
        &node,
        v,
        json!([
            { "output_key": "a", "job": "program", "screen_id": screen },
            { "output_key": "b", "job": "program", "screen_id": second },
        ]),
    )
    .await
    .ok();
    assert_eq!(
        app.call("GET", &format!("/v1/screens/{screen}"), None)
            .await
            .json()["output_keys"],
        json!(["a"])
    );

    // Leaving player releases screens, removes program/mirror jobs, keeps control.
    let v = version(&app, &token).await;
    let _r = put_a(
        &app,
        &token,
        v,
        json!([
            { "output_key": "a", "job": "program", "screen_id": screen },
            { "output_key": "b", "job": "control", "screen_id": second },
        ]),
    )
    .await
    .ok();
    let body = app
        .call_as(
            &token,
            "PUT",
            "/v1/device/mode",
            Some(json!({ "mode": "stage" })),
        )
        .await
        .ok()
        .json();
    assert_eq!(body["mode"], "stage");
    let jobs: Vec<_> = body["assignments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| {
            (
                a["output_key"].as_str().unwrap(),
                a["job"].as_str().unwrap(),
            )
        })
        .collect();
    assert!(!jobs.iter().any(|(_, j)| *j == "program"), "{jobs:?}");
    assert!(jobs.contains(&("b", "control")));
    for id in [&screen, &second] {
        let s = app
            .call("GET", &format!("/v1/screens/{id}"), None)
            .await
            .json();
        assert!(s.get("node_id").is_none(), "{s}");
    }
    let n = app
        .call("GET", &format!("/v1/nodes/{node}"), None)
        .await
        .json();
    assert_eq!(n["mode"], "stage");
    assert_eq!(n["screen_ids"], json!([]));
    assert_eq!(n["applied_assignments_version"], n["assignments_version"]);
    let _r = app
        .call_as(
            &token,
            "PUT",
            "/v1/device/mode",
            Some(json!({ "mode": "bogus" })),
        )
        .await
        .bad_request();
}

#[tokio::test]
async fn editor_assignments_and_move() {
    let app = App::new().await;
    let g = app.space().await;
    let (n1, t1, screen) = player(&app, &g, "Mini").await;
    let (n2, t2) = pair_node(&app, &g, "Studio").await;
    outputs(&app, &t2).await;
    let audio = json!({ "audio": { "enabled": true, "device": "HDMI" } });
    let v = version(&app, &t1).await;
    let _r = put_a(
        &app,
        &t1,
        v,
        json!([{ "output_key": "a", "job": "program", "screen_id": screen, "settings": audio }]),
    )
    .await
    .ok();

    // Editor `GET` and `PUT`, versioned, with `updated_by` from user.
    let r = app
        .call("GET", &format!("/v1/nodes/{n2}/assignments"), None)
        .await;
    assert_eq!(
        (r.json()["version"].as_i64(), r.json()["mode"].as_str()),
        (Some(0), Some("player"))
    );
    let _r = app
        .call(
            "PUT",
            &format!("/v1/nodes/{n2}/assignments"),
            Some(json!({ "base_version": 5, "assignments": [] })),
        )
        .await
        .conflict();
    let by = app.call("PUT", &format!("/v1/nodes/{n2}/assignments"), Some(json!({ "base_version": 0, "assignments": [{ "output_key": "b", "job": "confidence", "screen_id": screen }] }))).await.ok().json()["assignments"][0]["updated_by"].clone();
    assert!(by.is_string() && by != json!(n2), "{by}");
    let studio = app
        .call("GET", &format!("/v1/nodes/{n2}"), None)
        .await
        .json();
    assert_eq!(
        (
            studio["assignments_version"].as_i64(),
            studio["applied_assignments_version"].as_i64()
        ),
        (Some(1), Some(0))
    );

    // Move to other node output. Settings follow. Old output goes off.
    let r = app
        .call(
            "POST",
            &format!("/v1/screens/{screen}/move"),
            Some(json!({ "node_id": n2, "output_key": "zzz" })),
        )
        .await;
    assert_eq!(r.unprocessable().error_code(), "unknown_output");
    let r = app
        .call(
            "POST",
            &format!("/v1/screens/{screen}/move"),
            Some(json!({ "node_id": "nope", "output_key": "a" })),
        )
        .await;
    assert_eq!(r.unprocessable().error_code(), "unknown_node");

    let r = app
        .call(
            "POST",
            &format!("/v1/screens/{screen}/move"),
            Some(json!({ "node_id": n2, "output_key": "a" })),
        )
        .await
        .ok();
    assert_eq!(
        (
            r.json()["node_id"].as_str(),
            r.json()["output_keys"].clone()
        ),
        (Some(n2.as_str()), json!(["a"]))
    );
    let old = app
        .call("GET", &format!("/v1/nodes/{n1}/assignments"), None)
        .await
        .json();
    let a = old["assignments"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["output_key"] == "a")
        .unwrap();
    assert_eq!(a["job"], "off");
    assert!(a.get("screen_id").is_none());
    assert_eq!(old["version"], 3);
    let new = app
        .call("GET", &format!("/v1/nodes/{n2}/assignments"), None)
        .await
        .json();
    let a = new["assignments"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["output_key"] == "a")
        .unwrap();
    assert_eq!(
        (a["job"].as_str(), a["screen_id"].as_str()),
        (Some("program"), Some(screen.as_str()))
    );
    assert_eq!(a["settings"]["audio"]["device"], "HDMI");
    assert_eq!(new["version"], 2);
    // Confidence job on new node keeps pointing at screen.
    assert!(new["assignments"]
        .as_array()
        .unwrap()
        .iter()
        .any(|a| a["job"] == "confidence" && a["screen_id"] == screen));
    let n1_json = app
        .call("GET", &format!("/v1/nodes/{n1}"), None)
        .await
        .json();
    assert_eq!(n1_json["screen_ids"], json!([]));

    // Moving to output in controller mode refused.
    let (nc, tc) = pair_mode(&app, &g, "iPad", "controller").await;
    outputs(&app, &tc).await;
    let r = app
        .call(
            "POST",
            &format!("/v1/screens/{screen}/move"),
            Some(json!({ "node_id": nc, "output_key": "a" })),
        )
        .await;
    assert_eq!(r.unprocessable().error_code(), "job_not_allowed_in_mode");
    // Move back to first node. Old output off. Another output used.
    let r = app
        .call(
            "POST",
            &format!("/v1/screens/{screen}/move"),
            Some(json!({ "node_id": n1, "output_key": "b" })),
        )
        .await
        .ok();
    assert_eq!(r.json()["node_id"], n1);
    let _ = t2;
}

#[tokio::test]
async fn placing_a_screen_needs_editor_on_the_target_device_s_space() {
    let o = org().await;
    let app = &o.app;
    // A screen the caller edits (lobby) and a device paired into the kitchen.
    let (_, _, screen) = player(app, &o.lobby, "Lobby TV").await;
    let (node, dev) = pair_node(app, &o.kitchen, "Kitchen TV").await;
    outputs(app, &dev).await;
    let target_screen = app
        .call_as(
            &dev,
            "POST",
            "/v1/device/screens",
            Some(json!({ "output_key": "a", "name": "K" })),
        )
        .await
        .created()
        .id();
    app.call(
        "PUT",
        &format!("/v1/screens/{target_screen}/spaces"),
        Some(json!({ "space_ids": [o.kitchen] })),
    )
    .await
    .ok();

    // Seeing the device as an operator is not enough to place a screen on it.
    let op = o.idp.token("u-mix", &[]);
    join(app, &o.lobby, "u-mix", "editor").await;
    join(app, &o.kitchen, "u-mix", "operator").await;
    let r = app
        .call_as(
            &op,
            "POST",
            &format!("/v1/screens/{screen}/move"),
            Some(json!({ "node_id": node, "output_key": "b" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{:?}", r.body);
    assert_eq!(r.json()["reason"], "node_manage_required");
    let r = app
        .call_as(
            &op,
            "PUT",
            &format!("/v1/nodes/{node}/assignments"),
            Some(json!({ "base_version": 0, "assignments": [] })),
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{:?}", r.body);

    // Nor to give one of its outputs a job, even for a screen the caller edits.
    for body in [
        json!({ "action": "confidence", "screen_id": screen }),
        json!({ "action": "off" }),
    ] {
        let r = app
            .call_as(
                &op,
                "POST",
                &format!("/v1/nodes/{node}/outputs/b/assign"),
                Some(body),
            )
            .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{:?}", r.body);
        assert_eq!(r.json()["reason"], "node_manage_required");
    }

    // An editor of the device's space may.
    let ed = o.idp.token("u-mix-ed", &[]);
    join(app, &o.lobby, "u-mix-ed", "editor").await;
    join(app, &o.kitchen, "u-mix-ed", "editor").await;
    app.call_as(
        &ed,
        "POST",
        &format!("/v1/screens/{screen}/move"),
        Some(json!({ "node_id": node, "output_key": "b" })),
    )
    .await
    .ok();
}

#[tokio::test]
async fn program_outputs_and_moves_keep_their_own_audio() {
    let app = App::new().await;
    let g = app.space().await;
    let (node, token, screen) = player(&app, &g, "Mini").await;
    // One screen can play on several outputs. Device can move it.
    let v = version(&app, &token).await;
    let _r = put_a(
        &app,
        &token,
        v,
        json!([
            { "output_key": "a", "job": "program", "screen_id": screen },
            { "output_key": "b", "job": "program", "screen_id": screen },
        ]),
    )
    .await
    .ok();
    assert_eq!(
        app.call("GET", &format!("/v1/screens/{screen}"), None)
            .await
            .json()["output_keys"],
        json!(["a", "b"])
    );
    let _r = put_a(
        &app,
        &token,
        v + 1,
        json!([{ "output_key": "a", "job": "program", "screen_id": screen }]),
    )
    .await
    .ok();

    let second = app
        .call_as(
            &token,
            "POST",
            "/v1/device/screens",
            Some(json!({ "output_key": "b", "name": "Second" })),
        )
        .await
        .created();
    let second_id = second.id();
    let v = version(&app, &token).await;
    let _r = put_a(&app, &token, v, json!([
        { "output_key": "a", "job": "program", "screen_id": screen, "settings": { "audio": { "enabled": false } } },
        { "output_key": "b", "job": "program", "screen_id": second_id, "settings": { "audio": { "enabled": true } } },
        { "output_key": "v", "job": "program", "screen_id": second_id },
    ])).await.ok();
    // Moving `screen` onto `b`. `second` keeps playing on `v`.
    let _r = app
        .call(
            "POST",
            &format!("/v1/screens/{screen}/move"),
            Some(json!({ "node_id": node, "output_key": "b" })),
        )
        .await
        .ok();
    let body = app
        .call("GET", &format!("/v1/nodes/{node}/assignments"), None)
        .await
        .json();
    let jobs: Vec<_> = body["assignments"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| {
            (
                a["output_key"].as_str().unwrap(),
                a["job"].as_str().unwrap(),
            )
        })
        .collect();
    assert!(
        jobs.contains(&("a", "off"))
            && jobs.contains(&("b", "program"))
            && jobs.contains(&("v", "program")),
        "{jobs:?}"
    );
    let moved = body["assignments"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["output_key"] == "b")
        .unwrap();
    assert_eq!(moved["screen_id"], screen);
    assert_eq!(moved["settings"]["audio"]["enabled"], false, "{moved}");
    assert_eq!(
        app.call("GET", &format!("/v1/screens/{second_id}"), None)
            .await
            .json()["output_keys"],
        json!(["v"])
    );

    // Unplaced screen onto output doesn't take output's audio.
    let v = body["version"].as_i64().unwrap();
    let _r = put_a(&app, &token, v, json!([
        { "output_key": "b", "job": "program", "screen_id": screen, "settings": { "audio": { "enabled": true, "device": "HDMI" } } },
    ])).await.ok();
    assert!(app
        .call("GET", &format!("/v1/screens/{second_id}"), None)
        .await
        .json()
        .get("node_id")
        .is_none());
    let _r = app
        .call(
            "POST",
            &format!("/v1/screens/{second_id}/move"),
            Some(json!({ "node_id": node, "output_key": "b" })),
        )
        .await
        .ok();
    let body = app
        .call("GET", &format!("/v1/nodes/{node}/assignments"), None)
        .await
        .json();
    let landed = body["assignments"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["output_key"] == "b")
        .unwrap();
    assert_eq!(landed["screen_id"], second_id);
    assert_eq!(landed["settings"]["audio"]["enabled"], true, "{landed}");
}

#[tokio::test]
async fn remote_command_manifest_and_blob_access() {
    let app = App::new().await;
    let g = app.space().await;
    let (_pn, _pt, screen) = player(&app, &g, "Mini").await;
    let (_p2, _pt2, other) = player(&app, &g, "Other").await;
    let (cn, ct) = pair_mode(&app, &g, "iPad", "controller").await;
    outputs(&app, &ct).await;

    // Without assignment, no remote command or remote manifest.
    let cmd = json!({ "name": "next" });
    let _r = app
        .call_as(
            &ct,
            "POST",
            &format!("/v1/device/screens/{screen}/command"),
            Some(cmd.clone()),
        )
        .await
        .forbidden();
    let _r = app
        .call_as(
            &ct,
            "GET",
            &format!("/v1/device/manifest?screen_id={screen}"),
            None,
        )
        .await
        .not_found();

    let _r = put_n(
        &app,
        &cn,
        0,
        json!([
            { "output_key": "a", "job": "control", "screen_id": screen },
            { "output_key": "b", "job": "confidence", "screen_id": other },
        ]),
    )
    .await
    .ok();

    // Owner must be online to receive it.
    let _r = app
        .call_as(
            &ct,
            "POST",
            &format!("/v1/device/screens/{screen}/command"),
            Some(cmd.clone()),
        )
        .await
        .conflict();
    let owner = app
        .call("GET", &format!("/v1/screens/{screen}"), None)
        .await
        .json()["node_id"]
        .as_str()
        .unwrap()
        .to_string();
    let (_c, mut rx) = app.state.hub.register_node(&owner);
    let _r = app
        .call_as(
            &ct,
            "POST",
            &format!("/v1/device/screens/{screen}/command"),
            Some(json!({ "name": "jump", "item_index": 3 })),
        )
        .await
        .expect(StatusCode::ACCEPTED);
    let Some(Out::Msg(m)) = rx.recv().await else {
        panic!("no message")
    };
    let m: Value = serde_json::from_str(&m).unwrap();
    assert_eq!(
        (
            m["type"].as_str(),
            m["screen_id"].as_str(),
            m["command"]["item_index"].as_i64()
        ),
        (Some("command"), Some(screen.as_str()), Some(3))
    );
    let _r = app
        .call_as(
            &ct,
            "POST",
            &format!("/v1/device/screens/{screen}/command"),
            Some(json!({ "name": "jump" })),
        )
        .await
        .bad_request();
    // Confidence-only can send `next`, `prev`, `blackout`. Others refused.
    // Unrelated screens and plain devices are refused.
    let _r = app
        .call_as(
            &ct,
            "POST",
            &format!("/v1/device/screens/{other}/command"),
            Some(json!({ "name": "jump", "item_index": 1 })),
        )
        .await
        .forbidden();
    let _r = app
        .call(
            "POST",
            &format!("/v1/device/screens/{screen}/command"),
            Some(cmd),
        )
        .await
        .unauthorized();

    // `control` and `confidence`. Read manifest/blobs. No writes.
    for id in [&screen, &other] {
        let r = app
            .call_as(
                &ct,
                "GET",
                &format!("/v1/device/manifest?screen_id={id}"),
                None,
            )
            .await
            .ok();
        assert_eq!(r.json()["screen_id"], *id);
    }
    // Remote playlist. `control`. Confidence-only 403. Unrelated 404.
    let pl = app
        .call(
            "POST",
            "/v1/playlists",
            Some(json!({ "space_id": g, "name": "Remote", "items": [] })),
        )
        .await
        .id();
    let r = app
        .call_as(
            &ct,
            "GET",
            &format!("/v1/device/playlists?screen_id={screen}"),
            None,
        )
        .await
        .ok();
    assert!(r.json()[0]["children"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["id"] == pl));
    let _r = app
        .call_as(
            &ct,
            "GET",
            &format!("/v1/device/playlists?screen_id={other}"),
            None,
        )
        .await
        .forbidden();
    let _r = app
        .call_as(
            &ct,
            "PUT",
            "/v1/device/playlist",
            Some(json!({ "screen_id": screen, "playlist_id": pl })),
        )
        .await
        .no_content();
    assert_eq!(
        app.call("GET", &format!("/v1/screens/{screen}"), None)
            .await
            .json()["fallback_playlist_id"],
        pl
    );
    let _r = app
        .call_as(
            &ct,
            "PUT",
            "/v1/device/playlist",
            Some(json!({ "screen_id": other, "playlist_id": pl })),
        )
        .await
        .forbidden();
    let _r = app
        .call_as(
            &ct,
            "PUT",
            "/v1/device/playlist",
            Some(json!({ "screen_id": uuid::Uuid::new_v4().to_string(), "playlist_id": pl })),
        )
        .await
        .not_found();
    // Followed screens' files readable. Unrelated blobs aren't.
    let (media, file) = app.media(&g, "image", "image/png", b"on screen").await;
    app.playlist(
        &app.token,
        &g,
        "Files",
        json!([{ "kind": "image", "media_id": media }]),
    )
    .await;
    let loose = app.upload_bucket(b"thumbnail bytes").await;
    assert_eq!(blob_status(&app, &ct, &file).await, StatusCode::FOUND);
    assert_eq!(blob_status(&app, &ct, &loose).await, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn devices_read_only_the_blobs_of_screens_they_may_see() {
    use StatusCode as S;
    let o = org().await;
    let app = &o.app;
    let (media, file, thumb) = image_with_thumbnail(app, &o.lobby, "poster").await;
    let (front, front_token) = pair_into(app, "Front TV", json!([o.kitchen])).await;
    let (_, back_token) = pair_into(app, "Back TV", json!([o.kitchen])).await;
    let (node, follower) = pair_mode(app, &o.lobby, "iPad", "controller").await;
    outputs(app, &follower).await;
    let plan = app.upload_bucket(b"floor plan").await;
    let r = app
        .call(
            "POST",
            "/v1/floor-plans",
            Some(json!({ "name": "Ground", "image_sha256": plan })),
        )
        .await;
    assert_eq!(r.status, S::CREATED, "{:?}", r.body);
    app.playlist(
        &app.token,
        &o.lobby,
        "Loop",
        json!([{ "kind": "image", "media_id": media }]),
    )
    .await;

    // Playlist's space isn't one of screen's spaces.
    assert_eq!(blob_status(app, &front_token, &file).await, S::NOT_FOUND);
    app.put_screen(&front, &[&o.lobby]).await;

    let r = app
        .call_as(&front_token, "GET", "/v1/device/manifest", None)
        .await;
    assert_eq!(r.json()["assets"][0]["sha256"], file);
    for sha in [&file, &thumb] {
        assert_eq!(blob_status(app, &front_token, sha).await, S::FOUND);
        assert_eq!(blob_status(app, &back_token, sha).await, S::NOT_FOUND);
        assert_eq!(blob_status(app, &follower, sha).await, S::NOT_FOUND);
        let uri = format!("/v1/blobs/{sha}?token={front_token}");
        let r = app.public("GET", &uri).await;
        assert_eq!(
            r.status,
            S::FOUND,
            "media players pass the token in the URL"
        );
        let uri = format!("/v1/blobs/{sha}?token={back_token}");
        let r = app.public("GET", &uri).await;
        assert_eq!(r.status, S::NOT_FOUND);
    }
    assert_eq!(blob_status(app, &front_token, &plan).await, S::NOT_FOUND);

    // `control`. `confidence`. Opens. Stopping.
    let mut version = 0;
    for job in ["control", "confidence"] {
        let r = put_n(
            app,
            &node,
            version,
            json!([{ "output_key": "a", "job": job, "screen_id": front }]),
        )
        .await;
        assert_eq!(r.status, S::OK, "{:?}", r.body);
        version = r.json()["version"].as_i64().unwrap();
        for sha in [&file, &thumb] {
            assert_eq!(blob_status(app, &follower, sha).await, S::FOUND, "{job}");
        }
        let r = put_n(app, &node, version, json!([])).await;
        assert_eq!(r.status, S::OK, "{:?}", r.body);
        version = r.json()["version"].as_i64().unwrap();
        assert_eq!(blob_status(app, &follower, &file).await, S::NOT_FOUND);
    }
}

#[tokio::test]
async fn watchers_receive_status_manifest_and_assignment_messages() {
    let app = App::new().await;
    let g = app.space().await;
    let (pn, _pt, screen) = player(&app, &g, "Mini").await;
    let (cn, ct) = pair_mode(&app, &g, "iPad", "controller").await;
    outputs(&app, &ct).await;
    let (_pc, mut prx) = app.state.hub.register_node(&pn);
    let (_cc, mut crx) = app.state.hub.register_node(&cn);
    app.state.statuses.lock().insert(
        screen.clone(),
        screen_server::models::ScreenStatus::simple(screen_server::models::ScreenState::Playing),
    );

    let _r = put_n(
        &app,
        &cn,
        0,
        json!([{ "output_key": "a", "job": "control", "screen_id": screen }]),
    )
    .await
    .ok();
    let m = recv_json(&mut crx).await;
    assert_eq!(
        (m["type"].as_str(), m["version"].as_i64()),
        (Some("assignments_changed"), Some(1))
    );
    // Current status pushed when node starts watching.
    let m = recv_json(&mut crx).await;
    assert_eq!(
        (
            m["type"].as_str(),
            m["screen_id"].as_str(),
            m["status"]["state"].as_str()
        ),
        (
            Some("screen_status"),
            Some(screen.as_str()),
            Some("playing")
        )
    );

    // Player status fanned out. Not echoed.
    let msg =
        json!({ "type": "screen_status", "screen_id": screen, "status": { "state": "idle" } });
    app.state.hub.send_subscribers(&screen, Some(&pn), &msg);
    assert_eq!(recv_json(&mut crx).await["type"], "screen_status");
    assert!(prx.try_recv().is_err());

    // Manifest changes reach watcher and player, once each.
    let _r = app
        .call(
            "PATCH",
            &format!("/v1/screens/{screen}"),
            Some(json!({ "fallback_playlist_id": null })),
        )
        .await
        .ok();
    let m = recv_json(&mut crx).await;
    assert_eq!(
        (m["type"].as_str(), m["screen_id"].as_str()),
        (Some("manifest_changed"), Some(screen.as_str()))
    );
    let Some(Out::Msg(m)) = prx.recv().await else {
        panic!("no message")
    };
    assert!(m.contains("manifest_changed"));
    assert!(prx.try_recv().is_err());

    // Dropping assignment stops fan-out.
    let _r = put_n(&app, &cn, 1, json!([{ "output_key": "a", "job": "off" }]))
        .await
        .ok();
    assert_eq!(recv_json(&mut crx).await["type"], "assignments_changed");
    app.state.hub.send_subscribers(&screen, Some(&pn), &msg);
    assert!(crx.try_recv().is_err());
}

#[tokio::test]
async fn pairing_makes_the_device_token_at_hand_over() {
    let o = org().await;
    let app = &o.app;
    let s = app.public("POST", "/v1/pairing").await.json();
    let r = app
        .call(
            "POST",
            "/v1/pairing/claim",
            Some(json!({ "code": s["code"], "name": "TV", "space_ids": [o.lobby] })),
        )
        .await
        .created();
    let node = r.json()["node_id"].as_str().unwrap().to_string();
    // No token. Placeholder hash. Nothing usable stored.
    let hash: String = sqlx::query_scalar("SELECT token_hash FROM nodes WHERE id = ?")
        .bind(&node)
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert_eq!(hash, format!("pending:{node}"));
    let stored: Vec<(Option<String>,)> = sqlx::query_as("SELECT device_token FROM pairings")
        .fetch_all(&app.state.db)
        .await
        .unwrap();
    assert!(stored.iter().all(|(t,)| t.is_none()));
    let poll = pairing_poll(&s);
    // Racing polls. One token total.
    let polls = futures_util::future::join_all(many(8, |_| app.public("GET", &poll))).await;
    let tokens: Vec<String> = polls
        .iter()
        .filter_map(|r| r.json()["device_token"].as_str().map(String::from))
        .collect();
    assert_eq!(tokens.len(), 1, "exactly one poll receives the token");
    assert!(polls.iter().all(|r| r.json()["status"] == "claimed"));
    let hash: String = sqlx::query_scalar("SELECT token_hash FROM nodes WHERE id = ?")
        .bind(&node)
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert_eq!(
        hash,
        sha256_hex(tokens[0].as_bytes()),
        "only the hash is stored"
    );
    assert_eq!(
        app.call_as(&tokens[0], "GET", "/v1/device/node", None)
            .await
            .status,
        StatusCode::OK
    );
    assert!(
        app.public("GET", &poll)
            .await
            .json()
            .get("device_token")
            .is_none(),
        "collected once"
    );
    // Placeholder can't be presented as token.
    assert_eq!(
        app.call_as(&format!("pending:{node}"), "GET", "/v1/device/node", None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn a_pairing_made_before_the_change_still_delivers_its_token_once() {
    let o = org().await;
    let app = &o.app;
    let s = app.public("POST", "/v1/pairing").await.json();
    let r = app
        .call(
            "POST",
            "/v1/pairing/claim",
            Some(json!({ "code": s["code"], "name": "Old TV", "space_ids": [o.lobby] })),
        )
        .await;
    let node = r.json()["node_id"].as_str().unwrap().to_string();
    // Old pairing: real node token hash, plaintext pairing token.
    sqlx::query("UPDATE nodes SET token_hash = ? WHERE id = ?")
        .bind(sha256_hex(b"legacy-token"))
        .bind(&node)
        .execute(&app.state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE pairings SET device_token = 'legacy-token'")
        .execute(&app.state.db)
        .await
        .unwrap();
    let poll = pairing_poll(&s);
    assert_eq!(
        app.public("GET", &poll).await.json()["device_token"],
        "legacy-token"
    );
    assert!(
        app.public("GET", &poll)
            .await
            .json()
            .get("device_token")
            .is_none(),
        "once"
    );
    let left: Option<(Option<String>,)> = sqlx::query_as("SELECT device_token FROM pairings")
        .fetch_optional(&app.state.db)
        .await
        .unwrap();
    assert_eq!(left.unwrap().0, None, "the plaintext is cleared");
}

#[tokio::test]
async fn a_node_pairing_takes_spaces_but_no_playlist() {
    let o = org().await;
    let app = &o.app;
    let body = || Body::from(r#"{"kind":"node"}"#);
    let s = app
        .send(
            "POST",
            "/v1/pairing",
            None,
            &[("content-type", "application/json")],
            body(),
            true,
        )
        .await
        .json();
    let r = app
        .call(
            "POST",
            "/v1/pairing/claim",
            Some(json!({ "code": s["code"], "name": "iPad", "space_ids": [] })),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::CREATED,
        "an empty list is fine for a node: {:?}",
        r.body
    );
    let s = app
        .send(
            "POST",
            "/v1/pairing",
            None,
            &[("content-type", "application/json")],
            body(),
            true,
        )
        .await
        .json();
    let r = app
        .call(
            "POST",
            "/v1/pairing/claim",
            Some(json!({ "code": s["code"], "name": "iPad", "space_ids": [o.lobby], "playlist_id": "x" })),
        )
        .await;
    assert_eq!(
        (r.status, r.json()["reason"].as_str()),
        (StatusCode::BAD_REQUEST, Some("single_screen_only")),
        "{:?}",
        r.body
    );
}

#[tokio::test]
async fn pairing_codes_avoid_lookalikes_and_the_secret_stays_out_of_urls() {
    let app = App::new().await;
    let space = app.space().await;
    let mut all = String::new();
    for _ in 0..90 {
        let s = start_pairing(&app, None).await;
        let code = s["code"].as_str().unwrap();
        assert_eq!(code.len(), 6);
        all.push_str(code);
    }
    for bad in ['0', 'O', '1', 'I', 'L', 'Q'] {
        assert!(!all.contains(bad), "{bad} in {all}");
    }
    assert!(all
        .chars()
        .all(|c| "23456789ABCDEFGHJKMNPRSTUVWXYZ".contains(c)));

    // Apps show two triplets. Space. Dash. Lower case. Claims.
    let claim = |code: String, name: &str| {
        app.call(
            "POST",
            "/v1/pairing/claim",
            Some(json!({ "code": code, "name": name, "space_ids": [space] })),
        )
    };
    let s = start_pairing(&app, None).await;
    let c = s["code"].as_str().unwrap();
    let spaced = format!("{} {}", c[..3].to_lowercase(), &c[3..]);
    let _r = claim(spaced, "Spaced").await.created();
    let s = start_pairing(&app, None).await;
    let c = s["code"].as_str().unwrap();
    let _r = claim(format!(" {}-{} ", &c[..3], &c[3..]), "Dashed")
        .await
        .created();
    // Look-alike. Unknown. Wrong guess.
    let _r = claim("H7K4P0".into(), "Nope").await.not_found();
    {
        let s = start_pairing(&app, None).await;
        // In the URL: as if unknown, so the secret can't be checked from logs either.
        assert_eq!(
            app.public_raw("GET", &pairing_poll(&s)).await.status,
            StatusCode::NOT_FOUND
        );
        // In the header: answered.
        let r = app.public("GET", &pairing_poll(&s)).await;
        assert_eq!(r.status, StatusCode::OK);
    }
}

#[tokio::test]
async fn pairing_offers_a_claim_link_only_with_a_public_url() {
    let app = App::new().await;
    let s = start_pairing(&app, None).await;
    assert!(s.get("claim_url").is_none(), "no public URL, no link: {s}");
    let n = start_pairing(&app, Some(json!({ "kind": "node" }))).await;
    assert!(n.get("claim_url").is_none());
    let info = app.public("GET", "/v1/info").await.json();
    assert!(
        info.get("public_claim_url").is_none(),
        "no public URL, no claim page: {info}"
    );

    let app = App::with(|c| c.public_url = Some("https://tv.example".into())).await;
    let info = app.public("GET", "/v1/info").await.json();
    assert_eq!(info["public_url"], "https://tv.example");
    assert_eq!(info["public_claim_url"], "https://tv.example/claim");
    let s = start_pairing(&app, None).await;
    let code = s["code"].as_str().unwrap();
    assert_eq!(
        s["claim_url"],
        json!(format!("https://tv.example/claim?code={code}"))
    );
    assert!(!code.contains(' '), "stored and returned without the space");
    let n = start_pairing(&app, Some(json!({ "kind": "node" }))).await;
    let code = n["code"].as_str().unwrap();
    assert_eq!(
        n["claim_url"],
        json!(format!("https://tv.example/claim?code={code}"))
    );
}

#[tokio::test]
async fn the_pairing_poll_carries_the_hand_off_details() {
    let o = org().await;
    let app = &o.app;
    app.call(
        "PATCH",
        "/v1/settings",
        Some(json!({ "org_name": "Example Org", "theme": "charcoal" })),
    )
    .await;
    let light = app.upload_bucket(b"org light").await;
    let _r = app
        .call(
            "PATCH",
            "/v1/settings",
            Some(json!({ "logo_light_sha256": light })),
        )
        .await
        .ok();

    let s = start_pairing(app, None).await;
    let poll = pairing_poll(&s);
    let v = get_page(app, &poll).await.json();
    assert_eq!(v, json!({ "status": "pending" }));
    let _r = app
        .call(
            "POST",
            "/v1/pairing/claim",
            Some(json!({ "code": s["code"], "name": "Lobby TV", "space_ids": [o.lobby] })),
        )
        .await
        .created();
    let v = get_page(app, &poll).await.json();
    assert_eq!(v["status"], "claimed");
    assert_eq!(v["screen_name"], "Lobby TV");
    assert_eq!(v["node_name"], "Lobby TV");
    assert_eq!(v["org_name"], "Example Org");
    assert_eq!(v["theme"], "charcoal");
    assert_eq!(
        v["logos"],
        json!({ "org": { "light": light, "dark": light }, "spaces": {} })
    );
    assert_eq!(v["space_ids"], json!([o.lobby]));
    assert!(v["device_token"].is_string());
    // Next poll. No second token.
    let v = get_page(app, &poll).await.json();
    assert_eq!(v["screen_name"], "Lobby TV");
    assert!(v.get("device_token").is_none());

    // Control surface. No screen name.
    let s = start_pairing(app, Some(json!({ "kind": "node" }))).await;
    let poll = pairing_poll(&s);
    app.call(
        "POST",
        "/v1/pairing/claim",
        Some(json!({ "code": s["code"], "name": "iPad" })),
    )
    .await;
    let v = get_page(app, &poll).await.json();
    assert_eq!(v["node_name"], "iPad");
    assert!(v.get("screen_name").is_none());
    assert_eq!(v["space_ids"], json!([]), "a node claimed into no space");

    // Node. Two spaces. Screen. Same two.
    let mut want = vec![o.lobby.clone(), o.kitchen.clone()];
    want.sort();
    for kind in [json!({ "kind": "node" }), json!({})] {
        let s = start_pairing(app, Some(kind)).await;
        let poll = pairing_poll(&s);
        let _r = app
            .call(
                "POST",
                "/v1/pairing/claim",
                Some(
                    json!({ "code": s["code"], "name": "Both", "space_ids": [o.kitchen, o.lobby] }),
                ),
            )
            .await
            .created();
        let v = get_page(app, &poll).await.json();
        assert_eq!(v["space_ids"], json!(want));
    }
}

#[tokio::test]
async fn a_connected_device_is_told_it_was_removed() {
    let app = App::new().await;
    let g = app.space().await;
    let (screen, token) = pair_into(&app, "Front", json!([g])).await;
    let node = app
        .call("GET", &format!("/v1/screens/{screen}"), None)
        .await
        .json()["node_id"]
        .as_str()
        .unwrap()
        .to_string();
    let (_c, mut rx) = app.state.hub.register_node(&node);
    let _r = app
        .call("DELETE", &format!("/v1/screens/{screen}"), None)
        .await
        .no_content();
    let m = recv_json(&mut rx).await;
    assert_eq!(
        (m["type"].as_str(), m["reason"].as_str()),
        (Some("unpaired"), Some("removed")),
        "{m}"
    );
    assert!(matches!(rx.recv().await, Some(Out::Close)));
    assert_eq!(
        app.call_as(&token, "GET", "/v1/device/node", None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );

    // Device deleted. Screen not.
    let (screen2, token2) = pair_into(&app, "Back", json!([g])).await;
    let node2 = app
        .call("GET", &format!("/v1/screens/{screen2}"), None)
        .await
        .json()["node_id"]
        .as_str()
        .unwrap()
        .to_string();
    let (_c, mut rx) = app.state.hub.register_node(&node2);
    let _r = app
        .call("DELETE", &format!("/v1/nodes/{node2}"), None)
        .await
        .no_content();
    let m = recv_json(&mut rx).await;
    assert_eq!(
        (m["type"].as_str(), m["reason"].as_str()),
        (Some("unpaired"), Some("removed")),
        "{m}"
    );

    // Offline. Token dead. Plain 401.
    let (screen3, token3) = pair_into(&app, "Side", json!([g])).await;
    let _r = app
        .call("DELETE", &format!("/v1/screens/{screen3}"), None)
        .await
        .no_content();
    let r = app
        .call_as(&token3, "GET", "/v1/device/manifest", None)
        .await
        .unauthorized();
    // Next call. Reason.
    assert_eq!(r.json()["reason"], "device_unpaired");
    assert_eq!(r.json()["params"]["reason"], "removed");
    let _ = token2;
}

#[tokio::test]
async fn a_confidence_device_may_only_move_the_show() {
    let app = App::new().await;
    let g = app.space().await;
    let (screen, _t) = pair_into(&app, "Stage", json!([g])).await;
    let (other, _t2) = pair_into(&app, "Hall", json!([g])).await;
    let (conf, ct) = pair_mode(&app, &g, "Monitor", "controller").await;
    outputs(&app, &ct).await;
    let (ctl, cltoken) = pair_mode(&app, &g, "Remote", "controller").await;
    outputs(&app, &cltoken).await;
    let _r = put_n(
        &app,
        &conf,
        0,
        json!([{ "output_key": "a", "job": "confidence", "screen_id": screen }]),
    )
    .await
    .ok();
    let _r = put_n(
        &app,
        &ctl,
        0,
        json!([{ "output_key": "a", "job": "control", "screen_id": screen }]),
    )
    .await
    .ok();

    let owner = app
        .call("GET", &format!("/v1/screens/{screen}"), None)
        .await
        .json()["node_id"]
        .as_str()
        .unwrap()
        .to_string();
    let send = |token: &str, id: &str, cmd: Value| {
        let token = token.to_string();
        let uri = format!("/v1/device/screens/{id}/command");
        let app = &app;
        async move { app.call_as(&token, "POST", &uri, Some(cmd)).await }
    };

    // Offline. Allowed command. Offline answer.
    for cmd in [
        json!({ "name": "next" }),
        json!({ "name": "prev" }),
        json!({ "name": "blackout" }),
    ] {
        assert_eq!(send(&ct, &screen, cmd).await.status, StatusCode::CONFLICT);
    }
    let (_c, mut rx) = app.state.hub.register_node(&owner);

    // `next`. `prev`. `blackout`.
    for name in ["next", "prev", "blackout"] {
        let r = send(&ct, &screen, json!({ "name": name })).await;
        assert_eq!(r.status, StatusCode::ACCEPTED, "{name}: {:?}", r.body);
        let m = recv_json(&mut rx).await;
        assert_eq!(m["type"], "command");
        assert_eq!(m["screen_id"], json!(screen));
        assert_eq!(m["command"]["name"], name);
    }
    let _r = send(&ct, &screen, json!({ "name": "blackout", "on": true }))
        .await
        .expect(StatusCode::ACCEPTED);
    assert_eq!(recv_json(&mut rx).await["command"]["name"], "blackout");

    // Refused. Reason.
    for cmd in [
        json!({ "name": "jump", "item_index": 2 }),
        json!({ "name": "go" }),
        json!({ "name": "reload" }),
        json!({ "name": "identify" }),
    ] {
        let r = send(&ct, &screen, cmd.clone()).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{cmd}");
        let j = r.json();
        assert_eq!(j["reason"], "confidence_command_not_allowed");
        assert_eq!(j["params"]["command"], cmd["name"]);
        assert_eq!(j["params"]["allowed"], json!(["next", "prev", "blackout"]));
    }
    assert!(rx.try_recv().is_err(), "nothing refused was sent");

    // No job. Even allowed.
    for name in ["next", "jump"] {
        let r = send(&ct, &other, json!({ "name": name, "item_index": 1 }))
            .await
            .forbidden();
        assert_eq!(r.json()["reason"], "screen_not_controlled");
    }

    // `control`. Larger set.
    let _r = send(
        &cltoken,
        &screen,
        json!({ "name": "jump", "item_index": 2 }),
    )
    .await
    .expect(StatusCode::ACCEPTED);
    assert_eq!(recv_json(&mut rx).await["command"]["item_index"], 2);
    let _r = send(&cltoken, &screen, json!({ "name": "reload" }))
        .await
        .expect(StatusCode::ACCEPTED);
}

#[tokio::test]
async fn a_watcher_learns_when_the_screen_was_last_seen() {
    let app = App::new().await;
    let g = app.space().await;
    let (screen, _t) = pair_into(&app, "Stage", json!([g])).await;
    let (conf, ct) = pair_mode(&app, &g, "Monitor", "controller").await;
    outputs(&app, &ct).await;
    let (_o, other_token) = pair_into(&app, "Hall", json!([g])).await;
    let _r = put_n(
        &app,
        &conf,
        0,
        json!([{ "output_key": "a", "job": "confidence", "screen_id": screen }]),
    )
    .await
    .ok();
    let seen = "2026-03-04T05:06:07.000Z";
    sqlx::query("UPDATE screens SET last_seen_at = ? WHERE id = ?")
        .bind(seen)
        .bind(&screen)
        .execute(&app.state.db)
        .await
        .unwrap();

    // Reconnect. Watched state.
    let uri = format!("/v1/device/screens/{screen}/status");
    let r = app.call_as(&ct, "GET", &uri, None).await.ok();
    assert_eq!(
        r.json(),
        json!({ "screen_id": screen, "name": "Stage", "online": false, "last_seen_at": seen })
    );
    // No job. Can't read.
    assert_eq!(
        app.call_as(&other_token, "GET", &uri, None).await.status,
        StatusCode::NOT_FOUND
    );

    // Online. Last player status.
    let owner = app
        .call("GET", &format!("/v1/screens/{screen}"), None)
        .await
        .json()["node_id"]
        .as_str()
        .unwrap()
        .to_string();
    let (_c, _rx) = app.state.hub.register_node(&owner);
    let mut st =
        screen_server::models::ScreenStatus::simple(screen_server::models::ScreenState::Playing);
    st.is_video = Some(true);
    st.next_title = Some("Closing".into());
    app.state.statuses.lock().insert(screen.clone(), st);
    let j = app.call_as(&ct, "GET", &uri, None).await.json();
    assert_eq!(j["online"], true);
    assert_eq!(j["status"]["is_video"], true);
    assert_eq!(j["status"]["next_title"], "Closing");

    // `last_seen_at`. Watcher. Screen deleted.
    let (_wc, mut wrx) = app.state.hub.register_node(&conf);
    screen_server::assignments::refresh_subscriptions(&app.state, &conf).await;
    while wrx.try_recv().is_ok() {}
    let _r = app
        .call("DELETE", &format!("/v1/screens/{screen}"), None)
        .await
        .no_content();
    let mut offline = None;
    while let Ok(Out::Msg(m)) = wrx.try_recv() {
        let m: Value = serde_json::from_str(&m).unwrap();
        if m["type"] == "screen_offline" {
            offline = Some(m);
        }
    }
    let m = offline.expect("the watcher is told");
    assert_eq!(m["screen_id"], json!(screen));
    assert_eq!(m["last_seen_at"], seen);
}

async fn raw_pairing(app: &App, kind: &str) -> (String, String, String) {
    let s = app
        .send(
            "POST",
            "/v1/pairing",
            Some(&app.token),
            &[],
            Body::from(
                json!({ "kind": kind, "model": "Apple TV 4K", "device_name": "Apple TV" })
                    .to_string(),
            ),
            true,
        )
        .await
        .created();
    let s = s.json();
    (
        s["code"].as_str().unwrap().to_string(),
        s["pairing_id"].as_str().unwrap().to_string(),
        s["secret"].as_str().unwrap().to_string(),
    )
}

#[tokio::test]
async fn disconnecting_a_device_leaves_the_screen_with_no_device() {
    let o = org().await;
    let app = &o.app;
    let (screen, token) = pair_into(app, "Lobby TV", json!([o.lobby])).await;
    let node: String = sqlx::query_scalar("SELECT node_id FROM screens WHERE id = ?")
        .bind(&screen)
        .fetch_one(&app.state.db)
        .await
        .unwrap();

    // Editors/operators read. Can't disconnect.
    let _r = app
        .call_as(
            &o.le,
            "DELETE",
            &format!("/v1/nodes/{node}?reason=disconnected"),
            None,
        )
        .await
        .forbidden();

    // Space admin in every screen space.
    let admin = space_admin(&o).await;
    let (_c, mut node_rx) = app.state.hub.register_node(&node);
    let _r = app
        .call_as(
            &admin,
            "DELETE",
            &format!("/v1/nodes/{node}?reason=disconnected"),
            None,
        )
        .await
        .no_content();
    let msg = recv_json(&mut node_rx).await;
    assert_eq!(msg["type"], "unpaired");
    assert_eq!(msg["reason"], "disconnected");

    // Offline. Next call. Reason.
    let r = app
        .call_as(&token, "GET", "/v1/device/node", None)
        .await
        .unauthorized();
    assert_eq!(r.json()["reason"], "device_unpaired");
    assert_eq!(r.json()["params"]["reason"], "disconnected");

    // Screen remains. No device. Says what happened.
    let s = app
        .call("GET", &format!("/v1/screens/{screen}"), None)
        .await
        .json();
    assert!(s["node_id"].is_null(), "{s}");
    assert_eq!(s["space_ids"], json!([o.lobby]));
    let events = app
        .call("GET", &format!("/v1/screens/{screen}/events"), None)
        .await
        .json();
    assert!(
        events
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["kind"] == "device_disconnected"),
        "{events}"
    );
    let log = app
        .call("GET", "/v1/audit-log?action=node.disconnected", None)
        .await
        .json();
    assert_eq!(log.as_array().unwrap().len(), 1);

    // Plain removal. `removed`.
    let (screen2, token2) = pair_into(app, "Other", json!([o.lobby])).await;
    let node2: String = sqlx::query_scalar("SELECT node_id FROM screens WHERE id = ?")
        .bind(&screen2)
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    app.call("DELETE", &format!("/v1/nodes/{node2}"), None)
        .await;
    let r = app.call_as(&token2, "GET", "/v1/device/node", None).await;
    assert_eq!(r.json()["params"]["reason"], "removed");
}

#[tokio::test]
async fn a_new_device_replaces_a_screens_device_in_one_step() {
    let o = org().await;
    let app = &o.app;
    let (screen, old_token) = pair_into(app, "Lobby TV", json!([o.lobby])).await;
    let old_node: String = sqlx::query_scalar("SELECT node_id FROM screens WHERE id = ?")
        .bind(&screen)
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    let (_c, mut old_rx) = app.state.hub.register_node(&old_node);

    // Editor can't. Unknown/expired match.
    let (code, pairing_id, secret) = raw_pairing(app, "single").await;
    let body = |c: &str| json!({ "code": c, "replace_screen_id": screen });
    let _r = app
        .call_as(&o.le, "POST", "/v1/pairing/claim", Some(body(&code)))
        .await
        .forbidden();
    let unknown = app
        .call("POST", "/v1/pairing/claim", Some(body("ZZZZZZ")))
        .await
        .not_found();
    sqlx::query("UPDATE pairings SET expires_at = '2000-01-01T00:00:00.000Z' WHERE id = ?")
        .bind(&pairing_id)
        .execute(&app.state.db)
        .await
        .unwrap();
    let expired = app
        .call("POST", "/v1/pairing/claim", Some(body(&code)))
        .await
        .not_found();
    assert_eq!(unknown.json(), expired.json(), "no probing");

    // Mac/iPad node. Not Apple TV.
    let (ncode, _, _) = raw_pairing(app, "node").await;
    let r = app
        .call("POST", "/v1/pairing/claim", Some(body(&ncode)))
        .await
        .unprocessable();
    assert_eq!(r.json()["code"], "replace_needs_screen_device");

    // Check. What's behind.
    let (code, pairing_id, secret2) = {
        let (c, i, s) = raw_pairing(app, "single").await;
        (c, i, s)
    };
    let _ = secret;
    let r = app
        .call(
            "GET",
            &format!("/v1/pairing/preview?code={code}&replace_screen_id={screen}"),
            None,
        )
        .await
        .ok();
    assert_eq!(r.json()["model"], "Apple TV 4K");

    // Different network. Screen name.
    sqlx::query("UPDATE nodes SET last_ip = '203.0.113.5' WHERE id = ?")
        .bind(&old_node)
        .execute(&app.state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE pairings SET requester_ip = '198.51.100.9' WHERE id = ?")
        .bind(&pairing_id)
        .execute(&app.state.db)
        .await
        .unwrap();
    let r = app
        .call(
            "GET",
            &format!("/v1/pairing/preview?code={code}&replace_screen_id={screen}"),
            None,
        )
        .await;
    assert_eq!(r.json()["same_network"], false);
    let r = app
        .call("POST", "/v1/pairing/claim", Some(body(&code)))
        .await
        .unprocessable();
    assert_eq!(r.json()["code"], "different_network");
    // Old untouched. Claim succeeds.
    assert_eq!(
        app.call_as(&old_token, "GET", "/v1/device/node", None)
            .await
            .status,
        StatusCode::OK
    );

    let mut b = body(&code);
    b["confirm_screen_name"] = json!("Lobby TV");
    let r = app
        .call("POST", "/v1/pairing/claim", Some(b))
        .await
        .created();
    assert_eq!(r.json()["id"], json!(screen));

    // Old. Online. 401. Reason.
    let msg = recv_json(&mut old_rx).await;
    assert_eq!(msg["reason"], "replaced");
    let r = app
        .call_as(&old_token, "GET", "/v1/device/node", None)
        .await
        .unauthorized();
    assert_eq!(r.json()["params"]["reason"], "replaced");

    // New. Same screen. Token.
    let poll = format!("/v1/pairing/{pairing_id}?secret={secret2}");
    let v = app.public("GET", &poll).await.json();
    assert_eq!(v["status"], "claimed");
    assert_eq!(v["screen_id"], json!(screen));
    let new_token = v["device_token"].as_str().unwrap();
    assert_eq!(
        app.call_as(new_token, "GET", "/v1/device/node", None)
            .await
            .status,
        StatusCode::OK
    );
    let s = app
        .call("GET", &format!("/v1/screens/{screen}"), None)
        .await
        .json();
    assert!(s["node_id"].is_string() && s["node_id"] != json!(old_node));
    assert_eq!(s["space_ids"], json!([o.lobby]));
    let gone: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM nodes WHERE id = ?")
        .bind(&old_node)
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert_eq!(gone, 0);

    // Same code. Can't reuse. Device. Screen.
    let r = app
        .call("POST", "/v1/pairing/claim", Some(body(&code)))
        .await
        .conflict();
    assert_eq!(r.json()["code"], "device_in_use");

    let events = app
        .call("GET", &format!("/v1/screens/{screen}/events"), None)
        .await
        .json();
    assert!(events
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["kind"] == "device_replaced"));
    let log = app
        .call("GET", "/v1/audit-log?action=screen.device_replaced", None)
        .await
        .json();
    assert_eq!(log.as_array().unwrap().len(), 1);

    // No device. New one.
    let node: String = s["node_id"].as_str().unwrap().to_string();
    app.call(
        "DELETE",
        &format!("/v1/nodes/{node}?reason=disconnected"),
        None,
    )
    .await;
    let (code, pid, sec) = raw_pairing(app, "single").await;
    let _r = app
        .call("POST", "/v1/pairing/claim", Some(body(&code)))
        .await
        .created();
    let v = app
        .public("GET", &format!("/v1/pairing/{pid}?secret={sec}"))
        .await
        .json();
    assert_eq!(v["screen_id"], json!(screen));
}

#[tokio::test]
async fn a_device_can_disconnect_itself_and_nothing_else() {
    let o = org().await;
    let app = &o.app;
    let (screen, token) = pair_into(app, "Lobby TV", json!([o.lobby])).await;
    // People can't use device endpoint.
    assert_eq!(
        app.call("DELETE", "/v1/device", None).await.status,
        StatusCode::FORBIDDEN
    );
    let _r = app
        .call_as(&token, "DELETE", "/v1/device", None)
        .await
        .no_content();
    let r = app
        .call_as(&token, "GET", "/v1/device/node", None)
        .await
        .unauthorized();
    assert_eq!(r.json()["params"]["reason"], "disconnected");
    let s = app
        .call("GET", &format!("/v1/screens/{screen}"), None)
        .await
        .json();
    assert!(s["node_id"].is_null(), "{s}");
    let events = app
        .call("GET", &format!("/v1/screens/{screen}/events"), None)
        .await
        .json();
    let e = events
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "device_disconnected")
        .expect("logged");
    assert_eq!(e["detail"]["by"], "device");
    let log = app
        .call("GET", "/v1/audit-log?action=node.disconnected", None)
        .await
        .json();
    assert_eq!(log[0]["detail"]["by"], "device");
}

#[tokio::test]
async fn node_outputs_list_and_assign_actions() {
    let app = App::new().await;
    let g = app.space().await;
    let (screen_a, token) = pair(&app, &g, "Hall", None).await;

    // Find node owning paired screen.
    let screen = app
        .call("GET", &format!("/v1/screens/{screen_a}"), None)
        .await
        .json();
    let node_id = screen["node_id"].as_str().unwrap().to_string();

    // Report outputs. Keep keys. Assignments.
    let existing = app
        .call("GET", &format!("/v1/nodes/{node_id}/outputs"), None)
        .await
        .json();
    let mut outputs = existing.as_array().unwrap().clone();
    outputs.push(json!({ "key": "hdmi-2", "kind": "display", "name": "HDMI 2" }));
    outputs.push(json!({ "key": "v-1", "kind": "virtual", "name": "Virtual" }));
    let _r = app
        .call_as(
            &token,
            "PUT",
            "/v1/device/outputs",
            Some(Value::Array(outputs.clone())),
        )
        .await
        .ok();

    let list = app
        .get(&format!("/v1/nodes/{node_id}/outputs"))
        .await
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(list.len(), outputs.len());
    let keys: Vec<_> = list.iter().map(|o| o["key"].as_str().unwrap()).collect();
    assert!(keys.contains(&"hdmi-2") && keys.contains(&"v-1"));

    // Unassigned. No active assignment.
    let unassigned = app
        .get(&format!("/v1/nodes/{node_id}/outputs?unassigned=true"))
        .await
        .as_array()
        .unwrap()
        .clone();
    // `hdmi-2`. `v-1`. No assignment.
    assert!(
        unassigned.iter().any(|o| o["key"] == "hdmi-2"),
        "{unassigned:?}"
    );
    assert!(
        unassigned.iter().any(|o| o["key"] == "v-1"),
        "{unassigned:?}"
    );

    // `new_screen`. `hdmi-2`.
    let body = app
        .call(
            "POST",
            &format!("/v1/nodes/{node_id}/outputs/hdmi-2/assign"),
            Some(json!({ "action": "new_screen", "name": "Lobby", "space_ids": [g] })),
        )
        .await
        .created()
        .json();
    let screen_b = body["screen"]["id"].as_str().unwrap().to_string();
    assert_eq!(body["screen"]["name"], "Lobby");
    assert_eq!(body["screen"]["node_id"], node_id);
    // DB/response. Screen. `hdmi-2`.
    let sb = app
        .call("GET", &format!("/v1/screens/{screen_b}"), None)
        .await
        .json();
    assert_eq!(sb["node_id"], node_id);
    assert_eq!(sb["name"], "Lobby");
    let outs = app
        .call("GET", &format!("/v1/nodes/{node_id}/outputs"), None)
        .await
        .json();
    let hdmi2 = outs
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["key"] == "hdmi-2")
        .unwrap();
    assert_eq!(hdmi2["assignment"]["job"], "program");
    assert_eq!(hdmi2["assignment"]["screen_id"], screen_b);

    // `mirror`. `v-1`. `screen_a`. Same node.
    let _r = app
        .call(
            "POST",
            &format!("/v1/nodes/{node_id}/outputs/v-1/assign"),
            Some(json!({ "action": "mirror", "mirror_of": screen_a })),
        )
        .await
        .ok();
    let outs = app
        .call("GET", &format!("/v1/nodes/{node_id}/outputs"), None)
        .await
        .json();
    let v1 = outs
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["key"] == "v-1")
        .unwrap();
    assert_eq!(v1["assignment"]["job"], "mirror");
    assert_eq!(v1["assignment"]["mirror_of"], screen_a);

    // Mirror target. Same node.
    let (other_screen, _other_token) = pair(&app, &g, "Other", None).await;
    let r = app
        .call(
            "POST",
            &format!("/v1/nodes/{node_id}/outputs/v-1/assign"),
            Some(json!({ "action": "mirror", "mirror_of": other_screen })),
        )
        .await
        .unprocessable();
    assert_eq!(r.json()["code"], "screen_must_be_local");
    // DB. `screen_a`.
    let outs = app
        .call("GET", &format!("/v1/nodes/{node_id}/outputs"), None)
        .await
        .json();
    let v1 = outs
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["key"] == "v-1")
        .unwrap();
    assert_eq!(v1["assignment"]["mirror_of"], screen_a);

    // `confidence`. `v-1`. `screen_b`.
    let _r = app
        .call(
            "POST",
            &format!("/v1/nodes/{node_id}/outputs/v-1/assign"),
            Some(json!({ "action": "confidence", "screen_id": screen_b })),
        )
        .await
        .ok();
    let outs = app
        .call("GET", &format!("/v1/nodes/{node_id}/outputs"), None)
        .await
        .json();
    let v1 = outs
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["key"] == "v-1")
        .unwrap();
    assert_eq!(v1["assignment"]["job"], "confidence");
    assert_eq!(v1["assignment"]["screen_id"], screen_b);

    // `off`. `v-1`.
    let _r = app
        .call(
            "POST",
            &format!("/v1/nodes/{node_id}/outputs/v-1/assign"),
            Some(json!({ "action": "off" })),
        )
        .await
        .ok();
    let outs = app
        .call("GET", &format!("/v1/nodes/{node_id}/outputs"), None)
        .await
        .json();
    let v1 = outs
        .as_array()
        .unwrap()
        .iter()
        .find(|o| o["key"] == "v-1")
        .unwrap();
    assert!(
        v1["assignment"].is_null() || v1["assignment"]["job"] == "off",
        "{v1}"
    );

    // Unauthorized callers refused.
    let _r = app
        .public("GET", &format!("/v1/nodes/{node_id}/outputs"))
        .await
        .unauthorized();
    let _r = app
        .send(
            "POST",
            &format!("/v1/nodes/{node_id}/outputs/hdmi-2/assign"),
            None,
            &[],
            Body::from(serde_json::to_vec(&json!({ "action": "off" })).unwrap()),
            false,
        )
        .await
        .unauthorized();

    // Device token. Not Studio user.
    let _r = app
        .call_as(&token, "GET", &format!("/v1/nodes/{node_id}/outputs"), None)
        .await
        .forbidden();
    let _r = app
        .call_as(
            &token,
            "POST",
            &format!("/v1/nodes/{node_id}/outputs/hdmi-2/assign"),
            Some(json!({ "action": "off" })),
        )
        .await
        .forbidden();
}

#[tokio::test]
async fn the_preview_says_what_kind_of_device_is_waiting_before_it_is_added() {
    let app = App::new().await;
    for (body, kind) in [(None, "single"), (Some(json!({ "kind": "node" })), "node")] {
        let s = start_pairing(&app, body).await;
        let code = s["code"].as_str().unwrap();
        let r = app
            .call("GET", &format!("/v1/pairing/preview?code={code}"), None)
            .await
            .ok();
        assert_eq!(r.json()["kind"], kind);
        assert!(r.json().get("same_network").is_none());
    }
    let r = app
        .call("GET", "/v1/pairing/preview?code=ZZZZZZ", None)
        .await
        .not_found();
    assert_eq!(r.json()["code"], "pairing_not_found");
}

#[tokio::test]
async fn device_playlist_preview() {
    let app = App::new().await;
    let g = app.space().await;
    let other = app.space().await;
    let (img, _) = app.media(&g, "image", "image/png", b"img1").await;
    let (vid, _) = app.media(&g, "video", "video/mp4", b"vid1").await;
    let (img2, _) = app.media(&g, "image", "image/png", b"img2").await;
    let (img3, _) = app.media(&g, "image", "image/png", b"img3").await;

    // give img a thumbnail so preview_thumbnails is exercised
    sqlx::query("UPDATE media SET thumbnail_sha256 = ? WHERE id = ?")
        .bind("thumbsha-img")
        .bind(&img)
        .execute(&app.state.db)
        .await
        .unwrap();

    let pl = app
        .call(
            "POST",
            "/v1/playlists",
            Some(json!({
                "space_id": g,
                "name": "Preview",
                "items": [
                    { "kind": "image", "media_id": img },
                    { "kind": "video", "media_id": vid },
                    { "kind": "sequence", "pages": [img2, img3] },
                    { "kind": "image", "media_id": img3 }
                ]
            })),
        )
        .await
        .created()
        .json();
    let pid = pl["id"].as_str().unwrap().to_string();
    let item_ids: Vec<String> = pl["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_string())
        .collect();
    let upd = json!({
        "base_version": pl["version"],
        "name": "Preview",
        "loop": pl["loop"],
        "defaults": pl["defaults"],
        "items": pl["items"]
    });
    let _r = app
        .call("PUT", &format!("/v1/playlists/{pid}"), Some(upd))
        .await
        .ok();

    let img_name = app.get(&format!("/v1/media/{img}")).await["name"]
        .as_str()
        .unwrap()
        .to_string();
    let vid_name = app.get(&format!("/v1/media/{vid}")).await["name"]
        .as_str()
        .unwrap()
        .to_string();
    let img2_name = app.get(&format!("/v1/media/{img2}")).await["name"]
        .as_str()
        .unwrap()
        .to_string();

    let foreign = app.playlist(&app.token, &other, "X", json!([])).await;
    let (_screen_id, token) = pair(&app, &g, "Hall", Some(&pid)).await;

    let r = app
        .get_as(&token, &format!("/v1/device/playlists/{pid}/preview"))
        .await;
    assert_eq!(r["id"], pid);
    assert_eq!(r["name"], "Preview");
    assert_eq!(r["loop"], true);
    assert_eq!(r["default_then"], "hold");
    assert_eq!(r["item_count"], 4);
    let items = r["items"].as_array().unwrap();
    assert_eq!(items.len(), 4);

    assert_eq!(items[0]["kind"], "image");
    assert_eq!(items[0]["media_id"], img);
    assert_eq!(items[0]["name"], img_name);
    assert_eq!(items[0]["duration_ms"], 10000);
    assert_eq!(items[0]["thumbnail_sha256"], "thumbsha-img");
    assert!(items[0].get("page_count").is_none());
    assert_eq!(items[0]["id"], item_ids[0]);

    assert_eq!(items[1]["kind"], "video");
    assert_eq!(items[1]["media_id"], vid);
    assert_eq!(items[1]["name"], vid_name);
    assert!(items[1]["duration_ms"].is_null()); // no duration set on test media
    assert!(items[1]["thumbnail_sha256"].is_null());

    assert_eq!(items[2]["kind"], "sequence");
    assert!(items[2]["media_id"].is_null());
    assert_eq!(items[2]["name"], img2_name); // first page's name
    assert_eq!(items[2]["page_count"], 2);
    assert!(items[2]["duration_ms"].is_null());

    assert_eq!(items[3]["kind"], "image");
    assert_eq!(items[3]["media_id"], img3);

    assert_eq!(r["preview_media_ids"], json!([img, vid, img2, img3]));
    // only those with a thumbnail, same order
    assert_eq!(r["preview_thumbnails"], json!(["thumbsha-img"]));

    // missing media is included with nulls
    sqlx::query("UPDATE media SET missing_at = ? WHERE id = ?")
        .bind("2026-01-01T00:00:00Z")
        .bind(&vid)
        .execute(&app.state.db)
        .await
        .unwrap();
    let r2 = app
        .get_as(&token, &format!("/v1/device/playlists/{pid}/preview"))
        .await;
    let items2 = r2["items"].as_array().unwrap();
    assert_eq!(items2[1]["media_id"], vid);
    assert!(items2[1]["duration_ms"].is_null());
    assert!(items2[1]["thumbnail_sha256"].is_null());
    assert_eq!(items2[1]["name"], vid_name);

    // unavailable playlist -> 422
    let err = app
        .call_as(
            &token,
            "GET",
            &format!("/v1/device/playlists/{foreign}/preview"),
            None,
        )
        .await
        .unprocessable()
        .json();
    assert_eq!(err["code"], "playlist_unavailable");

    // unknown id -> 404
    let _r = app
        .call_as(
            &token,
            "GET",
            "/v1/device/playlists/00000000-0000-0000-0000-000000000000/preview",
            None,
        )
        .await
        .not_found();

    // user token -> 401/403 as for other device endpoints
    let _r = app
        .call("GET", &format!("/v1/device/playlists/{pid}/preview"), None)
        .await
        .unauthorized();
}

#[tokio::test]
async fn confidence_needs_a_screen_that_plays() {
    let app = App::new().await;
    let g = app.space().await;
    let (player_node, _pt, screen) = player(&app, &g, "Mini").await;
    let (node, token) = pair_mode(&app, &g, "iPad", "controller").await;
    outputs(&app, &token).await;

    // Watching a played screen is fine.
    put_n(
        &app,
        &node,
        0,
        json!([{ "output_key": "b", "job": "confidence", "screen_id": screen }]),
    )
    .await
    .ok();

    // Once nothing plays it, the kept output stays through other edits...
    let pv: i64 = sqlx::query_scalar("SELECT assignments_version FROM nodes WHERE id = ?")
        .bind(&player_node)
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    put_n(
        &app,
        &player_node,
        pv,
        json!([{ "output_key": "a", "job": "off" }]),
    )
    .await
    .ok();
    let nv: i64 = sqlx::query_scalar("SELECT assignments_version FROM nodes WHERE id = ?")
        .bind(&node)
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    put_n(
        &app,
        &node,
        nv,
        json!([
            { "output_key": "b", "job": "confidence", "screen_id": screen },
            { "output_key": "a", "job": "off", "settings": { "clock": 24 } },
        ]),
    )
    .await
    .ok();

    // ...but no other device can start watching it.
    let (other, other_token) = pair_mode(&app, &g, "iPad 2", "controller").await;
    outputs(&app, &other_token).await;
    let r = put_n(
        &app,
        &other,
        0,
        json!([
            { "output_key": "a", "job": "confidence", "screen_id": screen },
        ]),
    )
    .await;
    assert_eq!(r.unprocessable().error_code(), "screen_not_played");
    let r = app
        .call(
            "POST",
            &format!("/v1/nodes/{other}/outputs/a/assign"),
            Some(json!({ "action": "confidence", "screen_id": screen })),
        )
        .await;
    assert_eq!(r.unprocessable().error_code(), "screen_not_played");
}

#[tokio::test]
async fn a_device_cannot_raise_its_own_job() {
    let app = App::new().await;
    let g = app.space().await;
    let (_p, _pt, screen) = player(&app, &g, "Mini").await;
    let (node, token) = pair_mode(&app, &g, "iPad", "controller").await;
    outputs(&app, &token).await;
    put_n(
        &app,
        &node,
        0,
        json!([{ "output_key": "b", "job": "confidence", "screen_id": screen }]),
    )
    .await
    .ok();
    let r = put_a(
        &app,
        &token,
        1,
        json!([{ "output_key": "b", "job": "control", "screen_id": screen }]),
    )
    .await
    .forbidden();
    assert_eq!(r.error_code(), "job_not_allowed");
    let r = put_a(
        &app,
        &token,
        1,
        json!([
            { "output_key": "b", "job": "confidence", "screen_id": screen },
            { "output_key": "a", "job": "control", "screen_id": screen },
        ]),
    )
    .await
    .forbidden();
    assert_eq!(r.json()["params"]["screen"], screen);
    // Rearranging what it has is still fine.
    put_a(
        &app,
        &token,
        1,
        json!([{ "output_key": "a", "job": "confidence", "screen_id": screen }]),
    )
    .await
    .ok();
    // A controlling device may watch instead.
    put_n(
        &app,
        &node,
        2,
        json!([{ "output_key": "a", "job": "control", "screen_id": screen }]),
    )
    .await
    .ok();
    put_a(
        &app,
        &token,
        3,
        json!([{ "output_key": "b", "job": "confidence", "screen_id": screen }]),
    )
    .await
    .ok();
}

#[tokio::test]
async fn deleting_a_devices_screens_needs_an_org_admin() {
    let o = org().await;
    let app = &o.app;
    let admin = space_admin(&o).await;
    let (screen, _) = pair_into(app, "Lobby TV", json!([o.lobby])).await;
    let node: String = sqlx::query_scalar("SELECT node_id FROM screens WHERE id = ?")
        .bind(&screen)
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    let r = app
        .call_as(
            &admin,
            "DELETE",
            &format!("/v1/nodes/{node}?screens=delete"),
            None,
        )
        .await
        .forbidden();
    assert_eq!(r.json()["reason"], "admin_required");
    app.call_as(
        &admin,
        "DELETE",
        &format!("/v1/nodes/{node}?screens=keep"),
        None,
    )
    .await
    .no_content();
    app.call("GET", &format!("/v1/screens/{screen}"), None)
        .await
        .ok();
}

#[tokio::test]
async fn replacing_a_device_needs_rights_over_all_its_spaces() {
    let o = org().await;
    let app = &o.app;
    let admin = space_admin(&o).await;
    let (screen, _) = pair_into(app, "Lobby TV", json!([o.lobby])).await;
    let node: String = sqlx::query_scalar("SELECT node_id FROM screens WHERE id = ?")
        .bind(&screen)
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    // The old device also serves the kitchen.
    sqlx::query("INSERT INTO node_spaces (node_id, space_id) VALUES (?, ?)")
        .bind(&node)
        .bind(&o.kitchen)
        .execute(&app.state.db)
        .await
        .unwrap();
    let (code, _, _) = raw_pairing(app, "single").await;
    let r = app
        .call_as(
            &admin,
            "POST",
            "/v1/pairing/claim",
            Some(json!({ "code": code, "replace_screen_id": screen, "confirm_screen_name": "Lobby TV" })),
        )
        .await
        .forbidden();
    assert_eq!(r.json()["reason"], "admin_required");
    app.call(
        "POST",
        "/v1/pairing/claim",
        Some(
            json!({ "code": code, "replace_screen_id": screen, "confirm_screen_name": "Lobby TV" }),
        ),
    )
    .await
    .created();
}

/// Screens the gateway bills: every distinct screen a program, confidence or mirror job shows.
async fn billed_screens(app: &App) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(DISTINCT screen_id) FROM assignments WHERE job IN ('program', 'confidence', 'mirror')",
    )
    .fetch_one(&app.state.db)
    .await
    .unwrap()
}

#[tokio::test]
async fn a_released_screen_keeps_its_watchers_and_still_counts() {
    let app = App::new().await;
    let g = app.space().await;
    let (spare, spare_token, first) = player(&app, &g, "Spare").await;
    let (tv1, t1) = pair_mode(&app, &g, "TV 1", "controller").await;
    outputs(&app, &t1).await;
    put_n(
        &app,
        &tv1,
        0,
        json!([{ "output_key": "a", "job": "confidence", "screen_id": first }]),
    )
    .await
    .ok();
    // The spare output moves on to a second screen, and a second TV watches that one.
    let second = app
        .call_as(
            &spare_token,
            "POST",
            "/v1/device/screens",
            Some(json!({ "output_key": "b", "name": "Second" })),
        )
        .await
        .created()
        .id();
    put_n(
        &app,
        &spare,
        node_version(&app, &spare).await,
        json!([
            { "output_key": "a", "job": "off" },
            { "output_key": "b", "job": "program", "screen_id": second },
        ]),
    )
    .await
    .ok();
    let (tv2, t2) = pair_mode(&app, &g, "TV 2", "controller").await;
    outputs(&app, &t2).await;
    put_n(
        &app,
        &tv2,
        0,
        json!([{ "output_key": "a", "job": "confidence", "screen_id": second }]),
    )
    .await
    .ok();
    // The first screen's watcher stays (the TV is still set up for it), and it is still a
    // screen the gateway counts: two contents shown, two screens billed.
    let kept: Option<String> = sqlx::query_scalar(
        "SELECT screen_id FROM assignments WHERE node_id = ? AND job = 'confidence'",
    )
    .bind(&tv1)
    .fetch_optional(&app.state.db)
    .await
    .unwrap();
    assert_eq!(kept.as_deref(), Some(first.as_str()));
    assert_eq!(billed_screens(&app).await, 2);
}

#[tokio::test]
async fn a_sequence_item_cannot_name_a_file() {
    let o = org().await;
    let app = &o.app;
    let (kitchen, _) = app.media(&o.kitchen, "image", "image/png", b"k").await;
    let (lobby, _) = app.media(&o.lobby, "image", "image/png", b"l").await;
    let r = app
        .call_as(
            &o.le,
            "POST",
            "/v1/playlists",
            Some(json!({ "space_id": o.lobby, "name": "Trick", "items": [
                { "kind": "sequence", "media_id": kitchen, "pages": [lobby] }
            ] })),
        )
        .await
        .unprocessable();
    assert_eq!(r.json()["reason"], "item_has_media");
}

/// Rows written before the check above existed must not reach a screen either.
#[tokio::test]
async fn a_screen_is_never_served_media_from_outside_the_playlist_s_space() {
    let o = org().await;
    let app = &o.app;
    let (secret, secret_sha) = app
        .media(&o.kitchen, "image", "image/png", b"kitchen secret")
        .await;
    let (tune, tune_sha) = app
        .media(&o.kitchen, "audio", "audio/mp4", b"kitchen tune")
        .await;
    let (poster, poster_sha) = app
        .media(&o.lobby, "image", "image/png", b"lobby poster")
        .await;
    let (bed, _) = app
        .media(&o.lobby, "audio", "audio/mp4", b"lobby bed")
        .await;
    let bed_track = app
        .call(
            "POST",
            "/v1/soundtracks",
            Some(json!({ "space_id": o.lobby, "name": "Bed", "tracks": [bed] })),
        )
        .await
        .created()
        .id();
    let item = |m: &str| json!({ "kind": "image", "media_id": m });
    let pl = app
        .call(
            "POST",
            "/v1/playlists",
            Some(json!({ "space_id": o.lobby, "name": "Loop",
                "soundtrack": { "mode": "set", "soundtrack_id": bed_track },
                "items": [item(&poster), item(&poster)] })),
        )
        .await
        .created()
        .json();
    let pl_id = pl["id"].as_str().unwrap();
    let mut items = pl["items"].clone();
    items[0]["media_id"] = json!(secret);
    sqlx::query("UPDATE playlists SET items = ? WHERE id = ?")
        .bind(items.to_string())
        .bind(pl_id)
        .execute(&app.state.db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO playlist_media (playlist_id, media_id) VALUES (?, ?)")
        .bind(pl_id)
        .bind(&secret)
        .execute(&app.state.db)
        .await
        .unwrap();
    sqlx::query("UPDATE soundtracks SET tracks = ? WHERE id = ?")
        .bind(json!([tune]).to_string())
        .bind(&bed_track)
        .execute(&app.state.db)
        .await
        .unwrap();
    let (_, device) = pair_into(app, "Front TV", json!([o.lobby])).await;

    let manifest = app
        .call_as(&device, "GET", "/v1/device/manifest", None)
        .await
        .ok()
        .json();
    let text = manifest.to_string();
    assert!(text.contains(&poster_sha), "its own media is still served");
    for hidden in [&secret_sha, &tune_sha] {
        assert!(!text.contains(hidden.as_str()), "{text}");
    }
    assert_eq!(
        blob_status(app, &device, &secret_sha).await,
        StatusCode::NOT_FOUND
    );
    let preview = app
        .call_as(
            &device,
            "GET",
            &format!("/v1/device/playlists/{pl_id}/preview"),
            None,
        )
        .await
        .ok()
        .json();
    assert_eq!(preview["items"][0]["name"], "Unknown", "{preview}");
}

#[tokio::test]
async fn studio_and_the_device_add_edit_and_remove_ndi_outputs() {
    let app = App::new().await;
    let g = app.space().await;
    let (node, token) = pair_node(&app, &g, "Mac mini").await;
    let add = format!("/v1/nodes/{node}/ndi-outputs");
    let r = app
        .call("POST", &add, Some(json!({ "name": "Lobby" })))
        .await
        .unprocessable();
    assert_eq!(r.json()["reason"], "ndi_unsupported");
    let _r = app
        .call_as(
            &token,
            "PUT",
            "/v1/device/capabilities",
            Some(
                json!({ "platform": "macos", "jobs": ["program", "mirror", "confidence"],
                "max_virtual_outputs": 0, "max_ndi_outputs": 2 }),
            ),
        )
        .await
        .ok();
    outputs(&app, &token).await;

    // Added from Studio: listed at once, and pending until the device applies it.
    let body = app
        .call(
            "POST",
            &add,
            Some(json!({ "name": "Lobby", "format": "1920x1080@59.94" })),
        )
        .await
        .created()
        .json();
    let key = body["key"].as_str().unwrap().to_string();
    assert!(key.starts_with("ndi-"), "{key}");
    let set = app
        .call_as(&token, "GET", "/v1/device/assignments", None)
        .await
        .json();
    assert_eq!(
        set["wanted_outputs"],
        json!([{ "key": key, "kind": "ndi", "ndi_name": "Lobby", "format": "1920x1080@59.94" }])
    );
    let node_url = format!("/v1/nodes/{node}");
    let seen = app.call("GET", &node_url, None).await.json();
    assert!(
        seen["assignments_version"].as_i64() > seen["applied_assignments_version"].as_i64(),
        "{seen}"
    );
    // A report from before the device made it does not drop it.
    outputs(&app, &token).await;
    let listed = |v: &Value| {
        v["outputs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|o| o["key"] == key.as_str() && o["kind"] == "ndi")
    };
    assert!(listed(&app.call("GET", &node_url, None).await.json()));

    // It takes a screen; its name and groups are ordinary settings; it never plays audio.
    let made = app
        .call(
            "POST",
            &format!("/v1/nodes/{node}/outputs/{key}/assign"),
            Some(json!({ "action": "new_screen", "name": "Feed" })),
        )
        .await
        .created()
        .json();
    let screen = made["screen"]["id"].as_str().unwrap().to_string();
    let version = made["assignments"]["version"].as_i64().unwrap();
    let edit = |job: &str, settings: Value| {
        json!({ "base_version": version, "assignments": [
            { "output_key": key, "job": job, "screen_id": screen, "settings": settings }] })
    };
    let put = format!("/v1/nodes/{node}/assignments");
    // A Mac takes no control job on any output.
    let r = app
        .call("PUT", &put, Some(edit("control", json!({}))))
        .await
        .unprocessable();
    assert_eq!(r.json()["reason"], "job_not_supported");
    let saved = app
        .call(
            "PUT",
            &put,
            Some(edit(
                "program",
                json!({ "ndi_name": "Stage", "ndi_groups": "av", "audio": { "enabled": true } }),
            )),
        )
        .await
        .ok()
        .json();
    assert_eq!(
        saved["assignments"][0]["settings"],
        json!({ "ndi_name": "Stage", "ndi_groups": "av", "format": "1920x1080@59.94", "audio": { "enabled": true } })
    );
    assert_eq!(saved["wanted_outputs"][0]["ndi_name"], "Stage");
    // Turning an NDI output's audio off is kept.
    let off = json!({ "base_version": saved["version"], "assignments": [
        { "output_key": key, "job": "program", "screen_id": screen, "settings": { "audio": { "enabled": false } } }] });
    let quiet = app.call("PUT", &put, Some(off)).await.ok().json();
    assert_eq!(
        quiet["assignments"][0]["settings"]["audio"]["enabled"],
        false
    );

    // Added on the device, twice for a lost answer. A third is one too many.
    let local = json!({ "key": "ndi-local", "name": "Booth" });
    for _ in 0..2 {
        let r = app
            .call_as(
                &token,
                "POST",
                "/v1/device/ndi-outputs",
                Some(local.clone()),
            )
            .await
            .created()
            .json();
        assert_eq!(
            r["assignments"]["wanted_outputs"].as_array().unwrap().len(),
            2
        );
    }
    let r = app
        .call("POST", &add, Some(json!({ "name": "Third" })))
        .await
        .unprocessable();
    assert_eq!(r.json()["reason"], "ndi_output_limit");

    // Removed from Studio: the screen stays, unplaced, and a late report cannot bring it back.
    let after = app
        .call("DELETE", &format!("{add}/{key}"), None)
        .await
        .ok()
        .json();
    assert_eq!(after["wanted_outputs"].as_array().unwrap().len(), 1);
    let screen = app
        .call("GET", &format!("/v1/screens/{screen}"), None)
        .await
        .ok()
        .json();
    assert!(screen.get("node_id").is_none_or(Value::is_null), "{screen}");
    let _r = app
        .call_as(
            &token,
            "PUT",
            "/v1/device/outputs",
            Some(json!([{ "key": key, "kind": "ndi", "name": "Stage" }])),
        )
        .await
        .ok();
    assert!(!listed(&app.call("GET", &node_url, None).await.json()));
    let none = app
        .call_as(&token, "DELETE", "/v1/device/ndi-outputs/ndi-local", None)
        .await
        .ok()
        .json();
    assert_eq!(none["wanted_outputs"], json!([]));
}

#[tokio::test]
async fn an_older_app_never_sees_ndi_outputs_and_saving_from_it_keeps_them() {
    let app = App::new().await;
    let g = app.space().await;
    let (node, token) = pair_node(&app, &g, "Mac mini").await;
    app.call_as(
        &token,
        "PUT",
        "/v1/device/capabilities",
        Some(
            json!({ "platform": "macos", "jobs": ["program", "mirror", "confidence"],
            "max_virtual_outputs": 0, "max_ndi_outputs": 2 }),
        ),
    )
    .await
    .ok();
    outputs(&app, &token).await;
    let key = app
        .call(
            "POST",
            &format!("/v1/nodes/{node}/ndi-outputs"),
            Some(json!({ "name": "Lobby" })),
        )
        .await
        .created()
        .json()["key"]
        .as_str()
        .unwrap()
        .to_string();
    let url = format!("/v1/nodes/{node}/assignments");
    let version = |v: &Value| v["version"].as_i64().unwrap();
    let now = app.get(&url).await;
    app.call(
        "PUT",
        &url,
        Some(json!({ "base_version": version(&now),
            "assignments": [{ "output_key": key, "job": "program", "settings": {} }] })),
    )
    .await
    .ok();

    let owner = app.token.clone();
    let old = |method: &'static str, uri: String, body: Option<Value>| {
        let (app, owner) = (&app, owner.clone());
        async move {
            let json = body.is_some();
            let body = body.map_or_else(Body::empty, |b| Body::from(b.to_string()));
            app.send(method, &uri, Some(&owner), &[], body, json)
                .await
                .ok()
                .json()
        }
    };
    for uri in [
        format!("/v1/nodes/{node}"),
        "/v1/nodes".to_string(),
        format!("/v1/nodes/{node}/outputs"),
        url.clone(),
    ] {
        let mut seen = old("GET", uri.clone(), None).await;
        // Only an app that knows NDI reads the wanted list.
        if let Some(reply) = seen.as_object_mut() {
            reply.remove("wanted_outputs");
        }
        assert!(!seen.to_string().contains(&key), "{uri}: {seen}");
        assert!(app.get(&uri).await.to_string().contains(&key), "{uri}");
    }

    // The older app saves the list it was shown, which has nothing for the NDI output.
    let shown = old("GET", url.clone(), None).await;
    old(
        "PUT",
        url.clone(),
        Some(json!({ "base_version": version(&shown), "assignments": [] })),
    )
    .await;
    let kept = app.get(&url).await;
    let ndi = kept["assignments"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["output_key"] == key.as_str())
        .expect("kept");
    assert_eq!(ndi["job"], "program");
}

#[tokio::test]
async fn an_ndi_output_takes_the_confidence_job_like_sdi() {
    let app = App::new().await;
    let g = app.space().await;
    let (node, token) = pair_node(&app, &g, "Mac mini").await;
    app.call_as(
        &token,
        "PUT",
        "/v1/device/capabilities",
        Some(
            json!({ "platform": "macos", "jobs": ["program", "mirror", "confidence"],
            "max_virtual_outputs": 0, "max_ndi_outputs": 2 }),
        ),
    )
    .await
    .ok();
    outputs(&app, &token).await;
    let key = app
        .call(
            "POST",
            &format!("/v1/nodes/{node}/ndi-outputs"),
            Some(json!({ "name": "Stage feed" })),
        )
        .await
        .created()
        .json()["key"]
        .as_str()
        .unwrap()
        .to_string();
    let made = app
        .call(
            "POST",
            &format!("/v1/nodes/{node}/outputs/a/assign"),
            Some(json!({ "action": "new_screen", "name": "Hall" })),
        )
        .await
        .created()
        .json();
    let screen = made["screen"]["id"].as_str().unwrap().to_string();
    let url = format!("/v1/nodes/{node}/assignments");
    let put = |base: i64| {
        json!({ "base_version": base, "assignments": [
            { "output_key": "a", "job": "program", "screen_id": screen },
            { "output_key": key, "job": "confidence", "screen_id": screen,
              "settings": { "clock": 12, "idle": "hold" } }] })
    };
    let version = made["assignments"]["version"].as_i64().unwrap();
    let saved = app.call("PUT", &url, Some(put(version))).await.ok().json();
    let ndi = |v: &Value| {
        v["assignments"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["output_key"] == key.as_str())
            .unwrap()
            .clone()
    };
    assert_eq!(ndi(&saved)["job"], "confidence");
    assert_eq!(ndi(&saved)["settings"]["clock"], 12);
    assert_eq!(saved["wanted_outputs"][0]["key"], key.as_str());

    // A Stage device has only confidence outputs, NDI included.
    let stage = app
        .call(
            "PATCH",
            &format!("/v1/nodes/{node}"),
            Some(json!({ "mode": "stage" })),
        )
        .await;
    stage.ok();
    let now = app.get(&url).await;
    assert_eq!(ndi(&now)["job"], "confidence", "{now}");
}

#[tokio::test]
async fn ndi_has_no_limit_and_counters_reset_on_an_online_device() {
    let app = App::new().await;
    let g = app.space().await;
    let (node, token) = pair_node(&app, &g, "Mac mini").await;
    app.call_as(
        &token,
        "PUT",
        "/v1/device/capabilities",
        Some(json!({ "platform": "macos", "jobs": ["program"],
            "max_virtual_outputs": 0, "max_ndi_outputs": 16 })),
    )
    .await
    .ok();
    let add = format!("/v1/nodes/{node}/ndi-outputs");
    for n in 0..18 {
        app.call("POST", &add, Some(json!({ "name": format!("Feed {n}") })))
            .await
            .created();
    }

    let reset = format!("/v1/nodes/{node}/reset-counters");
    let r = app.call("POST", &reset, None).await.conflict();
    assert_eq!(r.json()["reason"], "device_offline", "{}", r.json());
    let (_conn, mut rx) = app.state.hub.register_node(&node);
    app.call("POST", &reset, None).await.no_content();
    assert_eq!(recv_json(&mut rx).await["type"], "reset_counters");
    // A device can't ask for it.
    app.call_as(&token, "POST", &reset, None).await.forbidden();
}
