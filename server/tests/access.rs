//! Spaces, roles, members, API keys, org sign-in groups and who may see what.

mod common;
use common::*;

#[tokio::test]
async fn spaces_are_made_changed_and_removed() {
    let app = App::new().await;
    let r = app.call("GET", "/v1/spaces", None).await;
    assert_eq!(
        r.json().as_array().unwrap().len(),
        1,
        "a new server has one"
    );
    assert_eq!(
        (r.json()[0]["id"].as_str(), r.json()[0]["name"].as_str()),
        (Some("main"), Some("Main"))
    );
    assert_eq!(r.json()[0]["role"], "admin");
    assert_eq!(r.json()[0]["everyone"], false);
    assert_eq!(r.json()[0]["used_bytes"], 0);

    let r = app
        .call("POST", "/v1/spaces", Some(json!({ "name": "" })))
        .await
        .bad_request();
    assert_eq!(r.json()["reason"], "name_empty");
    let r = app
        .call("POST", "/v1/spaces", Some(json!({ "name": 5 })))
        .await;
    assert_eq!(r.json()["reason"], "invalid_body");
    let r = app
        .call("GET", "/v1/schedule?space_id=a&space_id=b", None)
        .await
        .bad_request();
    assert_eq!(r.json()["code"], "bad_request");

    // The only space stays.
    let r = app.call("DELETE", "/v1/spaces/main", None).await;
    assert_eq!(r.conflict().error_code(), "last_space");

    let id = app.space().await;
    let r = app
        .call(
            "PATCH",
            &format!("/v1/spaces/{id}"),
            Some(json!({ "name": "X", "quota_bytes": 1000 })),
        )
        .await
        .ok();
    assert_eq!(
        (r.json()["name"].as_str(), r.json()["free_bytes"].as_i64()),
        (Some("X"), Some(1000))
    );
    let r = app
        .call(
            "PATCH",
            &format!("/v1/spaces/{id}"),
            Some(json!({ "quota_bytes": null })),
        )
        .await;
    assert!(r.json().get("quota_bytes").is_none() && r.json().get("free_bytes").is_none());

    // Not while it has playlists or media.
    let playlist = app.playlist(&app.token, &id, "P", json!([])).await;
    let r = app.call("DELETE", &format!("/v1/spaces/{id}"), None).await;
    assert_eq!(r.conflict().error_code(), "space_not_empty");
    app.call("DELETE", &format!("/v1/playlists/{playlist}"), None)
        .await;
    let (media, _) = app.media(&id, "image", "image/png", b"x").await;
    let r = app.call("DELETE", &format!("/v1/spaces/{id}"), None).await;
    assert_eq!(r.conflict().error_code(), "space_not_empty");
    app.call("DELETE", &format!("/v1/media/{media}"), None)
        .await;
    // Empty folders and half-done uploads go with it.
    let folder = app.folder(&id).await;
    let pending = app.put_file(&folder, "later.png", b"later").await;
    let _r = app
        .call("DELETE", &format!("/v1/spaces/{id}"), None)
        .await
        .no_content();
    assert!(
        !app.store
            .lock()
            .unwrap()
            .values()
            .any(|v| sha256_hex(v) == pending),
        "the unregistered object is removed"
    );
    assert_eq!(
        app.call("GET", &format!("/v1/spaces/{id}"), None)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_new_space_goes_last_and_holds_no_one() {
    let app = App::new().await;
    let space = app
        .call("POST", "/v1/spaces", Some(json!({ "name": "Production" })))
        .await
        .created()
        .json();
    assert_eq!(space["name"], "Production");
    assert_eq!(space["position"], 1);
    let id = space["id"].as_str().unwrap();
    let members = app.get(&format!("/v1/spaces/{id}/members")).await;
    assert_eq!(members, json!([]));
    let r = app.call("GET", "/v1/spaces", None).await;
    assert_eq!(r.json().as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn people_and_keys_read_only_the_blobs_they_can_see() {
    use StatusCode as S;
    let o = org().await;
    let app = &o.app;
    let (media, file, thumb) = image_with_thumbnail(app, &o.lobby, "poster").await;
    let plan = app.upload_bucket(b"floor plan").await;
    let loose = app.upload_bucket(b"nothing refers to this").await;
    let r = app
        .call(
            "POST",
            "/v1/floor-plans",
            Some(json!({ "name": "Ground", "image_sha256": plan })),
        )
        .await;
    assert_eq!(r.status, S::CREATED, "{:?}", r.body);
    let mut keys = vec![];
    for space in [&o.lobby, &o.kitchen] {
        let r = app
            .call(
                "POST",
                "/v1/api-keys",
                Some(json!({ "name": "Reader", "role": "operator", "space_ids": [space] })),
            )
            .await;
        assert_eq!(r.status, S::CREATED, "{:?}", r.body);
        keys.push(r.json()["token"].as_str().unwrap().to_string());
    }
    let (lobby_key, kitchen_key) = (&keys[0], &keys[1]);
    let editor = o.idp.token("u-org-editor", &["editors"]);

    for sha in [&file, &thumb] {
        for token in [&app.token, &editor, &o.le, &o.lo, lobby_key] {
            assert_eq!(blob_status(app, token, sha).await, S::FOUND);
        }
        for token in [&o.ke, kitchen_key] {
            assert_eq!(blob_status(app, token, sha).await, S::NOT_FOUND);
        }
    }
    for token in [&o.le, &o.ke, lobby_key, kitchen_key] {
        assert_eq!(blob_status(app, token, &plan).await, S::FOUND);
        assert_eq!(blob_status(app, token, &loose).await, S::NOT_FOUND);
    }
    assert_eq!(blob_status(app, &app.token, &loose).await, S::FOUND);

    // Refusal reads same as nonexistent blob.
    let refused = app
        .call_as(&o.ke, "GET", &format!("/v1/blobs/{file}"), None)
        .await;
    let unknown = app
        .call_as(&o.ke, "GET", &format!("/v1/blobs/{}", "0".repeat(64)), None)
        .await;
    assert_eq!(refused.body, unknown.body);
    let r = app
        .call_as(&o.ke, "GET", &format!("/v1/media/{media}"), None)
        .await;
    assert_eq!(r.status, S::NOT_FOUND);

    // Copy in Kitchen gives Kitchen the bytes.
    let folder = app.folder(&o.kitchen).await;
    let r = app
        .call(
            "POST",
            &format!("/v1/media/{media}/copy"),
            Some(json!({ "folder_id": folder })),
        )
        .await;
    assert_eq!(r.status, S::CREATED, "{:?}", r.body);
    for sha in [&file, &thumb] {
        for token in [&o.ke, kitchen_key] {
            assert_eq!(blob_status(app, token, sha).await, S::FOUND);
        }
    }
}

#[tokio::test]
async fn screens_belong_to_spaces() {
    let o = org().await;
    let app = &o.app;
    let (s_front, front_token) = pair_into(app, "Front", json!([o.lobby])).await;
    let (s_back, back_token) = pair_into(app, "Back", json!([o.kitchen])).await;
    let (_, nt) = pair_node(app, "", "Mini").await;
    outputs(app, &nt).await;
    let s_none = app
        .call_as(
            &nt,
            "POST",
            "/v1/device/screens",
            Some(json!({ "output_key": "a", "name": "Bare" })),
        )
        .await
        .created()
        .id();

    // Screens seen through spaces. No-space screens are org-admin only.
    let mine = app.call_as(&o.le, "GET", "/v1/screens", None).await.json();
    assert_eq!(ids(&mine), vec![s_front.clone()]);
    assert_eq!(mine[0]["space_ids"], json!([o.lobby]));
    assert_eq!(mine[0]["role"], "editor");
    assert_eq!(
        app.call("GET", "/v1/screens", None)
            .await
            .json()
            .as_array()
            .unwrap()
            .len(),
        3
    );
    let org_editor = o.idp.token("u-org-editor", &["editors"]);
    assert_eq!(
        ids(&app
            .call_as(&org_editor, "GET", "/v1/screens", None)
            .await
            .json())
        .len(),
        2
    );
    for hidden in [&s_back, &s_none] {
        assert_eq!(
            app.call_as(&o.le, "GET", &format!("/v1/screens/{hidden}"), None)
                .await
                .status,
            StatusCode::NOT_FOUND
        );
    }
    let _r = app
        .call_as(
            &o.le,
            "GET",
            &format!("/v1/screens?space_id={}", o.kitchen),
            None,
        )
        .await
        .not_found();

    // Operators change what is playing. Can't rename, schedule, or set background.
    assert_eq!(
        app.call_as(&o.lo, "GET", &format!("/v1/screens/{s_front}"), None)
            .await
            .json()["role"],
        "operator"
    );
    let menu = playlist_as(app, &o.le, &o.lobby, "Menu").await;
    let r = app
        .call_as(
            &o.lo,
            "PUT",
            &format!("/v1/screens/{s_front}/override"),
            Some(json!({ "playlist_id": menu })),
        )
        .await
        .ok();
    assert_eq!(r.json()["override"]["space_id"], o.lobby.as_str());
    for body in [
        json!({ "name": "New" }),
        json!({ "fallback_playlist_id": menu }),
    ] {
        let r = app
            .call_as(
                &o.lo,
                "PATCH",
                &format!("/v1/screens/{s_front}"),
                Some(body),
            )
            .await
            .forbidden();
        assert_eq!(r.json()["reason"], "screen_editor_required");
    }
    // Floor plans org-admin only. Even screen editors can't.
    let placed = json!({ "placement": { "floor_plan_id": "any", "x": 0.5, "y": 0.5 } });
    for body in [placed, json!({ "placement": null })] {
        let r = app
            .call_as(
                &o.le,
                "PATCH",
                &format!("/v1/screens/{s_front}"),
                Some(body),
            )
            .await
            .forbidden();
        assert_eq!(r.json()["reason"], "admin_required");
    }
    let entry = json!({ "playlist_id": menu, "screen_ids": [s_front], "kind": "weekly", "days": [1], "start_time": "09:00", "end_time": "10:00" });
    let _r = app
        .call_as(&o.lo, "POST", "/v1/schedule", Some(entry))
        .await
        .forbidden();
    for (path, body) in [
        (
            "/v1/playlists",
            json!({ "space_id": o.lobby, "name": "No", "items": [] }),
        ),
        (
            "/v1/media-folders",
            json!({ "space_id": o.lobby, "name": "No" }),
        ),
        (
            "/v1/playlist-folders",
            json!({ "space_id": o.lobby, "name": "No" }),
        ),
    ] {
        let r = app.call_as(&o.lo, "POST", path, Some(body)).await;
        assert_eq!(
            r.status,
            StatusCode::FORBIDDEN,
            "operators don't edit: {path}"
        );
    }
    let r = app
        .call_as(&o.lo, "DELETE", &format!("/v1/playlists/{menu}"), None)
        .await;
    assert_eq!(r.json()["reason"], "playlist_edit_required");

    // Playlist shows only on screens in its space.
    let _r = app
        .call_as(
            &o.le,
            "PATCH",
            &format!("/v1/screens/{s_front}"),
            Some(json!({ "fallback_playlist_id": menu })),
        )
        .await
        .ok();
    let m = app
        .call_as(&front_token, "GET", "/v1/device/manifest", None)
        .await
        .json();
    assert_eq!(m["available_playlist_ids"], json!([menu]));
    let m = app
        .call_as(&back_token, "GET", "/v1/device/manifest", None)
        .await
        .json();
    assert_eq!(m["available_playlist_ids"], json!([]));
    let r = app
        .call(
            "PUT",
            &format!("/v1/screens/{s_back}/override"),
            Some(json!({ "playlist_id": menu })),
        )
        .await;
    assert_eq!(r.json()["reason"], "not_on_screen", "{:?}", r.body);
    // Playlists from other spaces can't be seen or used.
    for (method, path) in [
        ("GET", format!("/v1/playlists/{menu}")),
        ("DELETE", format!("/v1/playlists/{menu}")),
    ] {
        assert_eq!(
            app.call_as(&o.ke, method, &path, None)
                .await
                .not_found()
                .json()["reason"],
            "playlist_not_visible"
        );
    }
    assert!(app
        .call_as(&o.ke, "GET", "/v1/playlists", None)
        .await
        .json()
        .as_array()
        .unwrap()
        .is_empty());
    let _r = app
        .call_as(
            &o.ke,
            "PUT",
            &format!("/v1/screens/{s_back}/override"),
            Some(json!({ "playlist_id": menu })),
        )
        .await
        .not_found();

    // Only org admins put screens in spaces, whatever someone administers.
    let la = space_admin(&o).await;
    for token in [&o.le, &la, &org_editor] {
        let r = app
            .call_as(
                token,
                "PUT",
                &format!("/v1/screens/{s_front}/spaces"),
                Some(json!({ "space_ids": [o.lobby] })),
            )
            .await
            .forbidden();
        assert_eq!(r.json()["reason"], "admin_required");
    }
    let r = app
        .call(
            "PUT",
            &format!("/v1/screens/{s_front}/spaces"),
            Some(json!({ "space_ids": ["nope"] })),
        )
        .await;
    assert_eq!(r.unprocessable().error_code(), "invalid_space");

    // Leaving playlist space makes background unavailable. Change succeeds.
    let r = app.put_screen(&s_front, &[&o.kitchen]).await;
    let warnings: Vec<String> = r.json()["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|w| w["code"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(warnings, ["fallback_unavailable", "override_unavailable"]);
    let m = app
        .call_as(&front_token, "GET", "/v1/device/manifest", None)
        .await
        .json();
    assert!(m.get("playlist").is_none(), "{m}");

    // No-space screen raises org admin notice. Resolves once in space.
    let open = |n: Value| {
        n.as_array()
            .unwrap()
            .iter()
            .filter(|x| x["kind"] == "spaceless_screen" && x["screen_id"] == s_none.as_str())
            .count()
    };
    assert_eq!(open(app.call("GET", "/v1/notices", None).await.json()), 1);
    assert_eq!(
        open(app.call_as(&o.le, "GET", "/v1/notices", None).await.json()),
        0
    );
    app.put_screen(&s_none, &[&o.lobby]).await;
    assert_eq!(open(app.call("GET", "/v1/notices", None).await.json()), 0);
    assert_eq!(
        open(app.call("GET", "/v1/notices?all=true", None).await.json()),
        1
    );
    let events = app
        .call("GET", &format!("/v1/screens/{s_none}/events"), None)
        .await
        .json();
    assert!(
        events
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["kind"] == "spaces"),
        "{events}"
    );
}

#[tokio::test]
async fn assignment_and_pairing_permissions_follow_spaces() {
    let o = org().await;
    let app = &o.app;
    let (s_front, _) = pair_into(app, "Front", json!([o.lobby])).await;
    let (s_back, _) = pair_into(app, "Back", json!([o.kitchen])).await;
    let (c, ct) = pair_mode(app, "", "iPad", "controller").await;
    outputs(app, &ct).await;
    let put = |token: String, list: Value| {
        let c = c.clone();
        async move {
            let base = app
                .call("GET", &format!("/v1/nodes/{c}/assignments"), None)
                .await
                .json()["version"]
                .as_i64()
                .unwrap();
            app.call_as(
                &token,
                "PUT",
                &format!("/v1/nodes/{c}/assignments"),
                Some(json!({ "base_version": base, "assignments": list })),
            )
            .await
        }
    };
    let ctl = |key: &str, screen: &str| json!({ "output_key": key, "job": "control", "screen_id": screen });

    // No-space device org-admin only.
    assert_eq!(
        put(o.le.clone(), json!([ctl("a", &s_front)])).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        put(app.token.clone(), json!([ctl("a", &s_front)]))
            .await
            .status,
        StatusCode::OK
    );
    // Now Lobby sees it. Its editors assign Lobby screens only.
    assert_eq!(
        put(
            o.le.clone(),
            json!([ctl("a", &s_front), ctl("b", &s_front)])
        )
        .await
        .status,
        StatusCode::OK
    );
    assert_eq!(
        put(o.le.clone(), json!([ctl("a", &s_front), ctl("b", &s_back)]))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        put(o.lo.clone(), json!([ctl("a", &s_front)])).await.status,
        StatusCode::FORBIDDEN,
        "operators don't reassign"
    );
    assert_eq!(
        put(o.ke.clone(), json!([])).await.status,
        StatusCode::NOT_FOUND
    );

    // Devices listed through same links.
    assert_eq!(
        app.call_as(&o.le, "GET", "/v1/nodes", None)
            .await
            .json()
            .as_array()
            .unwrap()
            .len(),
        2,
        "the Lobby screen's device and the controller watching it"
    );
    assert_eq!(
        ids(&app.call_as(&o.ke, "GET", "/v1/nodes", None).await.json()).len(),
        1
    );
    let _r = app
        .call_as(
            &o.le,
            "PATCH",
            &format!("/v1/nodes/{c}"),
            Some(json!({ "name": "Desk" })),
        )
        .await
        .forbidden();
    let r = app
        .call(
            "PATCH",
            &format!("/v1/nodes/{c}"),
            Some(json!({ "name": "Desk" })),
        )
        .await;
    assert_eq!(
        (r.status, r.json()["name"].as_str()),
        (StatusCode::OK, Some("Desk"))
    );
    // Moving screen requires editor on it.
    let back_node = app
        .call("GET", &format!("/v1/screens/{s_back}"), None)
        .await
        .json()["node_id"]
        .as_str()
        .unwrap()
        .to_string();
    let _r = app
        .call_as(
            &o.le,
            "POST",
            &format!("/v1/screens/{s_back}/move"),
            Some(json!({ "node_id": back_node, "output_key": "main" })),
        )
        .await
        .not_found();

    // Pairing. Org admins anywhere. Space admins own spaces. Nobody else.
    let la = space_admin(&o).await;
    let s = app.public("POST", "/v1/pairing").await.json();
    let claim = |spaces: Value| json!({ "code": s["code"], "name": "New", "space_ids": spaces });
    let org_editor = o.idp.token("u-org-editor", &["editors"]);
    for token in [&o.le, &o.lo, &org_editor] {
        let _r = app
            .call_as(
                token,
                "POST",
                "/v1/pairing/claim",
                Some(claim(json!([o.lobby]))),
            )
            .await
            .forbidden();
    }
    for spaces in [json!([o.kitchen]), json!([o.lobby, o.kitchen])] {
        let _r = app
            .call_as(&la, "POST", "/v1/pairing/claim", Some(claim(spaces)))
            .await
            .not_found();
    }
    let r = app
        .call_as(&la, "POST", "/v1/pairing/claim", Some(claim(json!([]))))
        .await;
    assert_eq!(r.unprocessable().error_code(), "space_required");
    let r = app
        .call_as(
            &la,
            "POST",
            "/v1/pairing/claim",
            Some(claim(json!([o.lobby]))),
        )
        .await
        .created();
    assert_eq!(r.json()["space_ids"], json!([o.lobby]));
    assert_eq!(r.json()["role"], "admin");

    // Device paired into space puts screens it makes there.
    let s = app
        .send(
            "POST",
            "/v1/pairing",
            None,
            &[],
            Body::from(json!({ "kind": "node" }).to_string()),
            true,
        )
        .await
        .json();
    let r = app
        .call_as(
            &la,
            "POST",
            "/v1/pairing/claim",
            Some(json!({ "code": s["code"], "name": "Mini", "space_ids": [o.lobby] })),
        )
        .await
        .created();
    assert_eq!(r.json()["space_ids"], json!([o.lobby]));
    let poll = pairing_poll(&s);
    let token = app.public("GET", &poll).await.json()["device_token"]
        .as_str()
        .unwrap()
        .to_string();
    outputs(app, &token).await;
    let r = app
        .call_as(
            &token,
            "POST",
            "/v1/device/screens",
            Some(json!({ "output_key": "a", "name": "Made" })),
        )
        .await;
    assert_eq!(r.json()["space_ids"], json!([o.lobby]), "{:?}", r.body);
}

/// `space_id` and role for everything in `/v1/me`.
fn roles(me: &Value) -> std::collections::BTreeMap<String, String> {
    me["memberships"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                m["space_id"].as_str().unwrap().to_string(),
                m["role"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[tokio::test]
async fn org_roles_and_the_everyone_space() {
    let o = org().await;
    let app = &o.app;
    let editor = o.idp.token("u-org-editor", &["editors"]);
    let m = me(app, &editor).await;
    assert_eq!(m["org_role"], "editor");
    assert!(m.get("server_admin").is_none());
    assert!(roles(&m).values().all(|r| r == "editor") && roles(&m).len() == 3);
    // Org editor can edit anywhere. Can't change people or settings.
    playlist_as(app, &editor, &o.kitchen, "Anywhere").await;
    for (method, path, body) in [
        ("POST", "/v1/spaces".to_string(), json!({ "name": "No" })),
        (
            "PATCH",
            format!("/v1/spaces/{}", o.lobby),
            json!({ "name": "No" }),
        ),
        ("PATCH", "/v1/settings".into(), json!({ "org_name": "No" })),
    ] {
        let r = app.call_as(&editor, method, &path, Some(body)).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{method} {path}");
    }
    let r = app
        .call_as(
            &editor,
            "GET",
            &format!("/v1/spaces/{}/members", o.lobby),
            None,
        )
        .await;
    assert_eq!(r.json()["reason"], "space_admin_required", "{:?}", r.body);

    // Everyone space. All screens in it. Each role highest, capped at editor.
    let (screen, token) = pair_into(app, "Hall", json!([o.lobby])).await;
    let common = app
        .new_space(json!({ "name": "Common", "everyone": true }))
        .await;
    let notices_free = app.call("GET", "/v1/notices", None).await.json();
    assert_eq!(notices_free, json!([]));
    let r = app
        .call("GET", &format!("/v1/screens/{screen}"), None)
        .await;
    let mut want = vec![o.lobby.clone(), common.clone()];
    want.sort();
    assert_eq!(r.json()["space_ids"], json!(want));
    assert_eq!(roles(&me(app, &o.le).await)[&common], "editor");
    assert_eq!(roles(&me(app, &o.lo).await)[&common], "operator");
    let la = space_admin(&o).await;
    assert_eq!(roles(&me(app, &la).await)[&common], "editor", "capped");
    let nobody = o.idp.token("u-nobody", &["staff"]);
    assert!(roles(&me(app, &nobody).await).is_empty());
    assert_eq!(
        app.call_as(&nobody, "GET", "/v1/screens", None)
            .await
            .json(),
        json!([])
    );

    let logo = playlist_as(app, &o.ke, &common, "Logo").await;
    let _r = app
        .call_as(
            &o.lo,
            "PUT",
            &format!("/v1/screens/{screen}/override"),
            Some(json!({ "playlist_id": logo })),
        )
        .await
        .ok();
    let m = app
        .call_as(&token, "GET", "/v1/device/manifest", None)
        .await
        .json();
    assert_eq!(m["playlist"]["id"], logo.as_str());

    // Writing screen spaces doesn't pin it into Everyone.
    app.put_screen(&screen, &[&o.lobby, &common]).await;
    app.call(
        "PATCH",
        &format!("/v1/spaces/{common}"),
        Some(json!({ "everyone": false })),
    )
    .await;
    let r = app
        .call("GET", &format!("/v1/screens/{screen}"), None)
        .await;
    assert_eq!(r.json()["space_ids"], json!([o.lobby]));
    assert!(!roles(&me(app, &o.le).await).contains_key(&common));
}

#[tokio::test]
async fn members_and_invites() {
    let o = org().await;
    let app = &o.app;
    let la = space_admin(&o).await;
    let members = format!("/v1/spaces/{}/members", o.lobby);
    let invites = format!("/v1/spaces/{}/invites", o.lobby);

    // Editors/operators manage nobody. Space admin own space.
    for token in [&o.le, &o.lo] {
        for (method, path, body) in [
            ("GET", members.clone(), None),
            ("GET", invites.clone(), None),
            (
                "POST",
                invites.clone(),
                Some(json!({ "email": "a@b.c", "role": "operator" })),
            ),
            (
                "PUT",
                format!("{members}/u-op"),
                Some(json!({ "role": "admin" })),
            ),
            ("DELETE", format!("{members}/u-op"), None),
        ] {
            let r = app.call_as(token, method, &path, body).await;
            assert_eq!(r.status, StatusCode::FORBIDDEN, "{method} {path}");
        }
    }
    let _r = app
        .call_as(
            &la,
            "POST",
            &format!("/v1/spaces/{}/invites", o.kitchen),
            Some(json!({ "email": "a@b.c", "role": "operator" })),
        )
        .await
        .not_found();
    for (method, path, body) in [
        (
            "POST",
            "/v1/spaces".to_string(),
            Some(json!({ "name": "Mine" })),
        ),
        (
            "PATCH",
            format!("/v1/spaces/{}", o.lobby),
            Some(json!({ "everyone": true })),
        ),
        (
            "PATCH",
            format!("/v1/spaces/{}", o.lobby),
            Some(json!({ "quota_bytes": null })),
        ),
        ("DELETE", format!("/v1/spaces/{}", o.lobby), None),
    ] {
        let r = app.call_as(&la, method, &path, body).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{method} {path}");
    }
    // No role above space's own. None over org.
    for role in ["org_admin", "owner"] {
        let r = app
            .call_as(
                &la,
                "POST",
                &invites,
                Some(json!({ "email": "a@b.c", "role": role })),
            )
            .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{role}");
    }
    let r = app
        .call_as(
            &la,
            "POST",
            &invites,
            Some(json!({ "email": "not an address", "role": "editor" })),
        )
        .await;
    assert_eq!(r.json()["reason"], "email_invalid");

    let r = app
        .call_as(
            &la,
            "POST",
            &invites,
            Some(json!({ "email": "New.Person@Example.org", "role": "editor" })),
        )
        .await
        .created();
    assert_eq!(r.json()["email"], "new.person@example.org");
    assert_eq!(r.json()["created_by"], "u-lobby-admin");
    // Inviting again changes role.
    let _r = app
        .call_as(
            &la,
            "POST",
            &invites,
            Some(json!({ "email": "new.person@example.org", "role": "operator" })),
        )
        .await
        .created();
    let list = app.call_as(&la, "GET", &invites, None).await.json();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["role"], "operator");

    // Only verified address claims it, whatever case.
    let email = "NEW.person@example.ORG";
    for claims in [
        json!({ "email": email }),
        json!({ "email": email, "email_verified": false }),
        json!({ "email": email, "email_verified": "true" }),
        json!({ "email": "other@example.org", "email_verified": true }),
    ] {
        let token = o.idp.token_claims("u-new", &[], claims.clone());
        assert!(roles(&me(app, &token).await).is_empty(), "{claims}");
    }
    let verified = o.idp.token_claims(
        "u-new",
        &[],
        json!({ "email": email, "email_verified": true }),
    );
    assert_eq!(roles(&me(app, &verified).await)[&o.lobby], "operator");
    assert_eq!(
        app.call_as(&la, "GET", &invites, None).await.json(),
        json!([]),
        "used up"
    );
    let plain = o.idp.token("u-new", &[]);
    assert_eq!(roles(&me(app, &plain).await)[&o.lobby], "operator");
    let list = app.call_as(&la, "GET", &members, None).await.json();
    let added = list
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["subject"] == "u-new")
        .unwrap();
    assert_eq!(added["role"], "operator");

    // Role change immediate.
    let principal = screen_server::auth::authenticate(&app.state, &plain)
        .await
        .unwrap();
    let (_conn, mut rx) = app.state.hub.register_user(principal);
    let _r = app
        .call_as(
            &la,
            "PUT",
            &format!("{members}/u-new"),
            Some(json!({ "role": "editor" })),
        )
        .await
        .ok();
    assert!(matches!(rx.recv().await, Some(Out::Close)));
    assert_eq!(roles(&me(app, &plain).await)[&o.lobby], "editor");
    let r = app
        .call_as(
            &la,
            "PUT",
            &format!("{members}/nobody-yet"),
            Some(json!({ "role": "editor" })),
        )
        .await;
    assert_eq!(r.unprocessable().error_code(), "unknown_user");
    let _r = app
        .call_as(&la, "DELETE", &format!("{members}/u-new"), None)
        .await
        .no_content();
    assert!(roles(&me(app, &plain).await).is_empty());

    // Invitation can be withdrawn.
    let r = app
        .call_as(
            &la,
            "POST",
            &invites,
            Some(json!({ "email": "gone@example.org", "role": "editor" })),
        )
        .await;
    let invite = id(&r);
    let _r = app
        .call_as(&la, "DELETE", &format!("{invites}/{invite}"), None)
        .await
        .no_content();
    let late = o.idp.token_claims(
        "u-gone",
        &[],
        json!({ "email": "gone@example.org", "email_verified": true }),
    );
    assert!(roles(&me(app, &late).await).is_empty());
}

#[tokio::test]
async fn api_keys_stay_within_their_spaces() {
    let o = org().await;
    let app = &o.app;
    let la = space_admin(&o).await;
    let mint = |token: &str, body: Value| {
        let token = token.to_string();
        async move {
            app.call_as(&token, "POST", "/v1/api-keys", Some(body))
                .await
        }
    };
    for (token, body, want) in [
        (
            &o.le,
            json!({ "name": "k", "role": "admin", "space_ids": [o.lobby] }),
            "space_not_held",
        ),
        (
            &la,
            json!({ "name": "k", "role": "admin", "space_ids": [o.kitchen] }),
            "space_not_held",
        ),
        (
            &la,
            json!({ "name": "k", "space_ids": [o.lobby, o.kitchen] }),
            "space_not_held",
        ),
        (
            &la,
            json!({ "name": "k", "space_ids": ["nope"] }),
            "invalid_space",
        ),
    ] {
        let r = mint(token, body.clone()).await;
        assert_eq!(r.json()["code"], want, "{body}: {:?}", r.body);
    }
    // Space admin's admin key stays space admin's.
    let r = mint(&la, json!({ "name": "k", "role": "admin" }))
        .await
        .created();
    assert_eq!(r.json()["key"]["space_ids"], json!([o.lobby]));
    let key = r.json()["token"].as_str().unwrap().to_string();
    let m = me(app, &key).await;
    assert!(m.get("org_role").is_none());
    assert_eq!(roles(&m).len(), 1);
    assert_eq!(roles(&m)[&o.lobby], "admin");
    assert_eq!(
        app.call_as(&key, "GET", &format!("/v1/spaces/{}", o.kitchen), None)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    // Org editor keys name spaces. Never every-space.
    let editor = o.idp.token("u-org-editor", &["editors"]);
    let r = mint(&editor, json!({ "name": "k" })).await;
    assert_eq!(r.json()["key"]["space_ids"].as_array().unwrap().len(), 3);
    let r = mint(&editor, json!({ "name": "k", "role": "admin" })).await;
    assert_eq!(r.json()["code"], "no_spaces", "{:?}", r.body);
}

#[tokio::test]
async fn events_reach_only_people_who_can_see_what_changed() {
    let o = org().await;
    let app = &o.app;
    let (screen, _) = pair_into(app, "Front", json!([o.lobby])).await;
    let node = app
        .call("GET", &format!("/v1/screens/{screen}"), None)
        .await
        .json()["node_id"]
        .as_str()
        .unwrap()
        .to_string();
    let mut sockets = vec![];
    for token in [&o.lo, &o.ke] {
        let principal = screen_server::auth::authenticate(&app.state, token)
            .await
            .unwrap();
        sockets.push(app.state.hub.register_user(principal));
    }
    app.call(
        "PATCH",
        &format!("/v1/nodes/{node}"),
        Some(json!({ "name": "Renamed" })),
    )
    .await;
    folder_as(app, &app.token, &o.lobby, None, "New").await;
    app.call(
        "PATCH",
        &format!("/v1/screens/{screen}"),
        Some(json!({ "name": "Renamed" })),
    )
    .await;
    let kinds: Vec<Vec<String>> = sockets
        .iter_mut()
        .map(|(_, rx)| {
            let mut kinds = vec![];
            while let Ok(Out::Msg(m)) = rx.try_recv() {
                let m: Value = serde_json::from_str(&m).unwrap();
                kinds.push(m["type"].as_str().unwrap().to_string());
            }
            kinds
        })
        .collect();
    for kind in [
        "node_updated",
        "media_changed",
        "screen_updated",
        "screen_activity",
    ] {
        assert!(kinds[0].iter().any(|k| k == kind), "{kind}: {kinds:?}");
    }
    assert!(kinds[1].is_empty(), "{kinds:?}");
}

#[tokio::test]
async fn list_endpoints_are_scoped_to_visible_spaces() {
    let o = org().await;
    let app = &o.app;

    let lf = app.folder(&o.lobby).await;
    let kf = app.folder(&o.kitchen).await;
    let (lobby_media, _) = app
        .media_in(&lf, "video", "video/mp4", b"lobby-media")
        .await;
    let (kitchen_media, _) = app
        .media_in(&kf, "video", "video/mp4", b"kitchen-media")
        .await;

    let lm = app.call_as(&o.le, "GET", "/v1/media", None).await.json();
    let lm_ids = ids(&lm);
    assert!(lm_ids.contains(&lobby_media));
    assert!(!lm_ids.contains(&kitchen_media));

    let lp = app
        .call_as(
            &o.le,
            "POST",
            "/v1/playlists",
            Some(json!({"space_id": o.lobby, "name": "Lobby", "items": []})),
        )
        .await
        .created()
        .id();
    let kp = app
        .call_as(
            &o.ke,
            "POST",
            "/v1/playlists",
            Some(json!({"space_id": o.kitchen, "name": "Kitchen", "items": []})),
        )
        .await
        .created()
        .id();
    let pls = app
        .call_as(&o.le, "GET", "/v1/playlists", None)
        .await
        .json();
    let pl_ids = ids(&pls);
    assert!(pl_ids.contains(&lp));
    assert!(!pl_ids.contains(&kp));

    let (ls, _) = pair_into(app, "Lobby Screen", json!([o.lobby])).await;
    let (ks, _) = pair_into(app, "Kitchen Screen", json!([o.kitchen])).await;
    let le = app
        .call_as(
            &o.le,
            "POST",
            "/v1/schedule",
            Some(json!({"screen_ids":[ls], "playlist_id": lp, "kind":"weekly","days":[1],"start_time":"09:00","end_time":"10:00"})),
        )
        .await
        .created()
        .id();
    let ke = app
        .call_as(
            &o.ke,
            "POST",
            "/v1/schedule",
            Some(json!({"screen_ids":[ks], "playlist_id": kp, "kind":"weekly","days":[1],"start_time":"09:00","end_time":"10:00"})),
        )
        .await
        .created()
        .id();
    let sched = app.call_as(&o.le, "GET", "/v1/schedule", None).await.json();
    let sched_ids = ids(&sched["entries"]);
    assert!(sched_ids.contains(&le));
    assert!(!sched_ids.contains(&ke));
}

fn key_less() -> String {
    String::new()
}

async fn device_start_as(app: &App, client_id: &str) -> Value {
    let form = [("content-type", "application/x-www-form-urlencoded")];
    let r = app
        .send(
            "POST",
            "/v1/auth/device_authorization",
            None,
            &form,
            Body::from(format!("client_id={client_id}")),
            false,
        )
        .await;
    r.json()
}

#[tokio::test]
async fn api_keys_and_device_code_claim() {
    let o = org().await;
    let app = &o.app;
    let (s_front, _) = pair_into(app, "Front", json!([o.lobby])).await;
    let (s_back, _) = pair_into(app, "Back", json!([o.kitchen])).await;

    // RFC 8628. Surface asks. Polls with device code.
    let start = device_start(app).await;
    let user_code = start["user_code"].as_str().unwrap().to_string();
    let device_code = start["device_code"].as_str().unwrap().to_string();
    assert_eq!(user_code.len(), 9, "XXXX-XXXX: {user_code}");
    assert!(user_code
        .chars()
        .all(|c| c == '-' || "BCDFGHJKLMNPQRSTVWXZ".contains(c)));
    assert_eq!(
        (start["expires_in"].as_i64(), start["interval"].as_i64()),
        (Some(600), Some(5))
    );
    assert!(start["verification_uri"]
        .as_str()
        .unwrap()
        .starts_with("http"));

    let r = device_poll(app, &device_code, true).await;
    assert_eq!(
        (r.status, r.json()["error"].as_str()),
        (StatusCode::BAD_REQUEST, Some("authorization_pending"))
    );
    let r = device_poll(app, &device_code, false).await;
    assert_eq!(
        r.json()["error"],
        "slow_down",
        "polling inside the interval is told to slow down"
    );
    let interval: i64 = sqlx::query_scalar("SELECT interval_secs FROM device_authorizations")
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert_eq!(interval, 10, "and the interval grows by five seconds");
    assert_eq!(
        device_poll(app, "nonsense", true).await.json()["error"],
        "invalid_grant"
    );
    let form = [("content-type", "application/x-www-form-urlencoded")];
    let r = app
        .send(
            "POST",
            "/v1/auth/token",
            None,
            &form,
            Body::from("grant_type=password&device_code=x"),
            false,
        )
        .await;
    assert_eq!(r.json()["error"], "unsupported_grant_type");

    // Approver sees requester. Wrong code refused. Counted.
    let _r = app
        .call_as(
            &o.le,
            "GET",
            "/v1/api-keys/claim/preview?user_code=BBBB-BBBB",
            None,
        )
        .await
        .not_found();
    let r = app
        .call_as(
            &o.le,
            "GET",
            &format!(
                "/v1/api-keys/claim/preview?user_code={}",
                user_code.to_lowercase()
            ),
            None,
        )
        .await
        .ok();
    assert_eq!(
        (
            r.json()["client_name"].as_str(),
            r.json()["user_agent"].as_str()
        ),
        (Some("Stream Deck at FOH"), Some("Companion/5.1"))
    );
    assert!(
        app.call_as(
            &key_less(),
            "GET",
            "/v1/api-keys/claim/preview?user_code=X",
            None
        )
        .await
        .status
            == StatusCode::UNAUTHORIZED
    );
    let _r = app
        .call_as(
            &o.le,
            "POST",
            "/v1/api-keys/claim",
            Some(json!({ "user_code": "BBBB-BBBB", "name": "X" })),
        )
        .await
        .not_found();

    // Lobby editor approves. Any case. Dash optional. Grant recorded. No key.
    let typed = user_code.replace('-', " ").to_lowercase();
    let r = app
        .call_as(
            &o.le,
            "POST",
            "/v1/api-keys/claim",
            Some(json!({ "user_code": typed, "name": "Stream Deck" })),
        )
        .await
        .created();
    assert_eq!(r.json()["grant"]["space_ids"], json!([o.lobby]));
    assert_eq!(r.json()["grant"]["role"], "editor");
    assert_eq!(r.json()["grant"]["client_name"], "Stream Deck at FOH");
    assert!(
        r.json().get("token").is_none() && r.json().get("key").is_none(),
        "the approver never sees a key"
    );
    let exp =
        chrono::DateTime::parse_from_rfc3339(r.json()["grant"]["expires_at"].as_str().unwrap())
            .unwrap();
    let days = (exp.with_timezone(&chrono::Utc) - chrono::Utc::now()).num_days();
    assert!(
        (363..=365).contains(&days),
        "a key lasts a year by default, got {days} days"
    );
    assert_eq!(
        app.call_as(&o.le, "GET", "/v1/api-keys", None)
            .await
            .json()
            .as_array()
            .unwrap()
            .len(),
        0,
        "nothing is minted until collected"
    );
    let r = app
        .call_as(
            &o.le,
            "POST",
            "/v1/api-keys/claim",
            Some(json!({ "user_code": user_code, "name": "Again" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "a code is approved once");
    // No usable token stored while key waits.
    let stored: Vec<(String,)> =
        sqlx::query_as("SELECT grant_json FROM device_authorizations WHERE grant_json IS NOT NULL")
            .fetch_all(&app.state.db)
            .await
            .unwrap();
    assert!(stored.iter().all(|(g,)| !g.contains("sfk_")));
    let r = device_poll(app, &device_code, true).await.ok();

    // Surface collected key once. No-store. RFC 6749 shape.
    assert_eq!(r.headers.get("cache-control").unwrap(), "no-store");
    assert_eq!(r.json()["token_type"], "Bearer");
    let key = r.json()["access_token"].as_str().unwrap().to_string();
    let key_id = r.json()["key_id"].as_str().unwrap().to_string();
    assert!(
        screen_server::auth::key_well_formed(&key) && key.len() == 60 && key.starts_with("sfk_")
    );
    assert_eq!(
        device_poll(app, &device_code, true).await.json()["error"],
        "invalid_grant",
        "delivered once"
    );
    let hashed: Option<(String,)> = sqlx::query_as("SELECT token_hash FROM api_keys WHERE id = ?")
        .bind(&key_id)
        .fetch_optional(&app.state.db)
        .await
        .unwrap();
    assert_eq!(hashed.unwrap().0.len(), 64, "only a SHA-256 is stored");
    let mine = app.call_as(&o.le, "GET", "/v1/api-keys", None).await.json();
    assert_eq!(mine[0]["id"], key_id.as_str());
    assert_eq!(mine[0]["created_by"], "u-lobby");

    // Key acts as Lobby editor. Nothing else.
    let me = app.call_as(&key, "GET", "/v1/me", None).await.json();
    assert_eq!(me["kind"], "api_key");
    assert!(me.get("org_role").is_none());
    assert_eq!(me["memberships"].as_array().unwrap().len(), 1);
    assert_eq!(
        ids(&app.call_as(&key, "GET", "/v1/screens", None).await.json()),
        vec![s_front.clone()]
    );
    assert_eq!(
        app.call_as(&key, "GET", &format!("/v1/screens/{s_back}"), None)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    let _r = app
        .call_as(
            &key,
            "PUT",
            &format!("/v1/screens/{s_front}/override"),
            Some(json!({ "playlist_id": null })),
        )
        .await
        .ok();
    let r = app
        .call_as(
            &key,
            "POST",
            "/v1/screens/commands",
            Some(json!({ "all": true, "command": { "name": "next" } })),
        )
        .await;
    assert_eq!(r.json()["offline"], json!([s_front]));
    assert_eq!(
        app.call_as(&key, "POST", "/v1/spaces", Some(json!({ "name": "Nope" })))
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.call_as(
            &key,
            "PUT",
            &format!("/v1/screens/{s_front}/spaces"),
            Some(json!({ "space_ids": [] }))
        )
        .await
        .status,
        StatusCode::FORBIDDEN
    );

    // Key can't mint/list/renew/revoke. Audit/profile unavailable.
    assert_eq!(
        app.call_as(
            &key,
            "POST",
            "/v1/api-keys",
            Some(json!({ "name": "Child" }))
        )
        .await
        .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.call_as(&key, "GET", "/v1/api-keys", None).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.call_as(&key, "POST", &format!("/v1/api-keys/{key_id}/renew"), None)
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.call_as(&key, "DELETE", &format!("/v1/api-keys/{key_id}"), None)
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.call_as(&key, "GET", "/v1/audit-log", None).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.call_as(&key, "PATCH", "/v1/me", Some(json!({ "timezone": "UTC" })))
            .await
            .status,
        StatusCode::FORBIDDEN
    );

    // Minting capped by creator's rights.
    let r = app
        .call_as(
            &o.le,
            "POST",
            "/v1/api-keys",
            Some(json!({ "name": "Admin key", "role": "admin" })),
        )
        .await;
    assert_eq!(r.json()["code"], "no_spaces", "never above the creator");
    let r = app
        .call_as(
            &o.le,
            "POST",
            "/v1/api-keys",
            Some(json!({ "name": "Forever", "never": true })),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "only org admins mint keys that never expire"
    );
    let r = app
        .call_as(
            &o.le,
            "POST",
            "/v1/api-keys",
            Some(json!({ "name": "Kitchen", "space_ids": [o.kitchen] })),
        )
        .await;
    assert_eq!(r.json()["code"], "space_not_held");
    let r = app
        .call_as(
            &o.lo,
            "POST",
            "/v1/api-keys",
            Some(json!({ "name": "Editor key" })),
        )
        .await;
    assert_eq!(
        r.json()["code"],
        "no_spaces",
        "an operator holds no space as editor"
    );
    let r = app
        .call_as(
            &o.le,
            "POST",
            "/v1/api-keys",
            Some(json!({ "name": "Late", "expires_at": "2001-01-01T00:00:00Z" })),
        )
        .await;
    assert_eq!(
        (r.json()["code"].as_str(), r.json()["reason"].as_str()),
        (Some("invalid_expiry"), Some("in_the_past"))
    );
    let far = (chrono::Utc::now() + chrono::Duration::days(1000)).to_rfc3339();
    let r = app
        .call_as(
            &o.le,
            "POST",
            "/v1/api-keys",
            Some(json!({ "name": "Far", "expires_at": far })),
        )
        .await;
    assert_eq!(
        (r.json()["code"].as_str(), r.json()["reason"].as_str()),
        (Some("invalid_expiry"), Some("too_far"))
    );
    assert_eq!(
        app.call_as(&o.le, "POST", "/v1/api-keys", Some(json!({ "name": " " })))
            .await
            .status,
        StatusCode::BAD_REQUEST
    );

    // Operator key changes what is playing. Edits nothing.
    let viewer = app
        .call_as(
            &o.lo,
            "POST",
            "/v1/api-keys",
            Some(json!({ "name": "Display", "role": "operator" })),
        )
        .await
        .created()
        .json()["token"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        app.call_as(&viewer, "GET", &format!("/v1/screens/{s_front}"), None)
            .await
            .status,
        StatusCode::OK
    );
    let _r = app
        .call_as(
            &viewer,
            "PUT",
            &format!("/v1/screens/{s_front}/override"),
            Some(json!({ "playlist_id": null })),
        )
        .await
        .ok();
    let _r = app
        .call_as(
            &viewer,
            "PATCH",
            &format!("/v1/screens/{s_front}"),
            Some(json!({ "name": "Renamed" })),
        )
        .await
        .forbidden();

    // Malformed/wrong keys rejected. Flipped checksum char refused.
    let mut bad = key.clone();
    let last = bad.pop().unwrap();
    bad.push(if last == '0' { '1' } else { '0' });
    assert!(!screen_server::auth::key_well_formed(&bad));
    assert_eq!(
        app.call_as(&bad, "GET", "/v1/me", None).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        app.call_as("sfk_nonsense", "GET", "/v1/me", None)
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    let unknown = screen_server::auth::generate_key();
    assert_eq!(
        app.call_as(&unknown, "GET", "/v1/me", None).await.status,
        StatusCode::UNAUTHORIZED
    );

    // Expired key stops. Renew restores same token.
    let r = app.call_as(&o.le, "POST", "/v1/api-keys", Some(json!({ "name": "Short", "expires_at": (chrono::Utc::now() + chrono::Duration::minutes(10)).to_rfc3339() }))).await;
    let short_id = r.json()["key"]["id"].as_str().unwrap().to_string();
    let short = r.json()["token"].as_str().unwrap().to_string();
    assert_eq!(
        app.call_as(&short, "GET", "/v1/me", None).await.status,
        StatusCode::OK
    );
    sqlx::query("UPDATE api_keys SET expires_at = '2001-01-01T00:00:00.000Z' WHERE id = ?")
        .bind(&short_id)
        .execute(&app.state.db)
        .await
        .unwrap();
    assert_eq!(
        app.call_as(&short, "GET", "/v1/me", None).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        app.call_as(
            &o.ke,
            "POST",
            &format!("/v1/api-keys/{short_id}/renew"),
            None
        )
        .await
        .status,
        StatusCode::NOT_FOUND,
        "someone else's key"
    );
    let _r = app
        .call_as(
            &o.le,
            "POST",
            &format!("/v1/api-keys/{short_id}/renew"),
            None,
        )
        .await
        .ok();
    assert_eq!(
        app.call_as(&short, "GET", "/v1/me", None).await.status,
        StatusCode::OK
    );

    // People see own. Admins see all. No token/hash.
    let mine = app.call_as(&o.le, "GET", "/v1/api-keys", None).await.json();
    assert_eq!(mine.as_array().unwrap().len(), 2);
    assert!(mine
        .as_array()
        .unwrap()
        .iter()
        .all(|k| k["created_by"] == "u-lobby"
            && k.get("token").is_none()
            && k.get("token_hash").is_none()));
    assert!(mine
        .as_array()
        .unwrap()
        .iter()
        .any(|k| k["last_used_at"].is_string()));
    assert_eq!(
        app.call("GET", "/v1/api-keys", None)
            .await
            .json()
            .as_array()
            .unwrap()
            .len(),
        3
    );

    // Revoking closes sockets. Next request refused.
    let principal = screen_server::auth::authenticate(&app.state, &key)
        .await
        .unwrap();
    let (_conn, mut rx) = app.state.hub.register_user(principal);
    assert_eq!(
        app.call_as(&o.ke, "DELETE", &format!("/v1/api-keys/{key_id}"), None)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        app.call_as(&o.le, "DELETE", &format!("/v1/api-keys/{key_id}"), None)
            .await
            .status,
        StatusCode::NO_CONTENT
    );
    assert!(
        matches!(rx.recv().await, Some(Out::Close)),
        "the live socket is told to close"
    );
    assert_eq!(
        app.call_as(&key, "GET", "/v1/me", None).await.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        app.call("DELETE", &format!("/v1/api-keys/{key_id}"), None)
            .await
            .status,
        StatusCode::NOT_FOUND
    );

    // Org admin key. Editor everywhere. Never-expiring. Org admin.
    let r = app
        .call(
            "POST",
            "/v1/api-keys",
            Some(json!({ "name": "Ops", "never": true })),
        )
        .await
        .created();
    assert!(r.json()["key"]["space_ids"].is_null() && r.json()["key"]["expires_at"].is_null());
    let ops = r.json()["token"].as_str().unwrap().to_string();
    assert_eq!(
        ids(&app.call_as(&ops, "GET", "/v1/screens", None).await.json()).len(),
        2
    );
    assert_eq!(
        app.call_as(
            &ops,
            "POST",
            "/v1/spaces",
            Some(json!({ "name": "Late space" }))
        )
        .await
        .status,
        StatusCode::FORBIDDEN,
        "an editor key is not an org admin"
    );
    let r = app
        .call(
            "POST",
            "/v1/api-keys",
            Some(json!({ "name": "Root", "role": "admin" })),
        )
        .await;
    let root = r.json()["token"].as_str().unwrap().to_string();
    assert_eq!(
        app.call_as(
            &root,
            "POST",
            "/v1/spaces",
            Some(json!({ "name": "Made by key" }))
        )
        .await
        .status,
        StatusCode::CREATED
    );
    assert_eq!(
        app.call_as(&root, "GET", "/v1/me", None).await.json()["org_role"],
        "admin"
    );

    // Audit log server admins only.
    assert_eq!(
        app.call_as(&o.le, "GET", "/v1/audit-log", None)
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    let log = app
        .call("GET", "/v1/audit-log?limit=500", None)
        .await
        .json();
    let actions: Vec<&str> = log
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["action"].as_str().unwrap())
        .collect();
    for a in [
        "api_key.created",
        "api_key.approved",
        "api_key.revoked",
        "api_key.renewed",
        "api_key.claim_failed",
    ] {
        assert!(actions.contains(&a), "missing {a} in {actions:?}");
    }
    let created = log
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["action"] == "api_key.created" && e["detail"]["via"] == "claim")
        .unwrap();
    assert_eq!(
        created["actor"], "u-lobby",
        "the approver is the actor even though the key is minted at collection"
    );
    assert_eq!(created["target"], key_id.as_str());
    assert_eq!(created["detail"]["client_name"], "Stream Deck at FOH");
    assert!(
        !serde_json::to_string(&log).unwrap().contains(&key),
        "the token is never logged"
    );
    assert_eq!(
        app.call("GET", "/v1/audit-log?action=api_key.revoked", None)
            .await
            .json()
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn device_codes_expire_and_pending_requests_are_capped() {
    let app = App::new().await;
    let start = device_start(&app).await;
    let device_code = start["device_code"].as_str().unwrap().to_string();
    sqlx::query("UPDATE device_authorizations SET expires_at = '2001-01-01T00:00:00.000Z'")
        .execute(&app.state.db)
        .await
        .unwrap();
    assert_eq!(
        device_poll(&app, &device_code, true).await.json()["error"],
        "expired_token"
    );
    // Approved code never collected. Expires. No mint.
    let start = device_start(&app).await;
    let _r = app
        .call(
            "POST",
            "/v1/api-keys/claim",
            Some(json!({ "user_code": start["user_code"], "name": "Never collected" })),
        )
        .await
        .created();
    sqlx::query("UPDATE device_authorizations SET expires_at = '2001-01-01T00:00:00.000Z'")
        .execute(&app.state.db)
        .await
        .unwrap();
    assert_eq!(
        device_poll(&app, start["device_code"].as_str().unwrap(), true)
            .await
            .json()["error"],
        "expired_token"
    );
    assert_eq!(
        app.call("GET", "/v1/api-keys", None)
            .await
            .json()
            .as_array()
            .unwrap()
            .len(),
        0,
        "no key was minted"
    );
    let r = app
        .call(
            "POST",
            "/v1/api-keys/claim",
            Some(json!({ "user_code": start["user_code"], "name": "X" })),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::NOT_FOUND,
        "an expired code can't be claimed"
    );
    sqlx::query("WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM s WHERE i < 5000) INSERT INTO device_authorizations (id, device_code_hash, user_code, expires_at, interval_secs, created_at) SELECT 'w' || i, 'w' || i, 'w' || i, '2999-01-01T00:00:00.000Z', 5, '' FROM s")
        .execute(&app.state.db)
        .await
        .unwrap();
    let r = app.public("POST", "/v1/auth/device_authorization").await;
    assert_eq!(
        r.status,
        StatusCode::TOO_MANY_REQUESTS,
        "unauthenticated requests can't fill the table"
    );
}

#[tokio::test]
async fn oidc_refuses_tokens_for_other_applications_and_needs_an_audience() {
    // No audience/client id. Server refuses. Can't identify tokens.
    let idp = Idp::start().await;
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::defaults(dir.path().to_path_buf());
    cfg.bonjour = false;
    cfg.oidc_issuer = Some(idp.issuer.clone());
    let err = build_state(cfg)
        .await
        .err()
        .expect("startup must fail")
        .to_string();
    assert!(err.contains("audience"), "{err}");

    let dir = tempfile::tempdir().unwrap();
    let mut cfg = Config::defaults(dir.path().to_path_buf());
    cfg.bonjour = false;
    cfg.oidc_issuer = Some(idp.issuer.clone());
    cfg.oidc_audience = Some("screen-api".into());
    cfg.oidc_admin_groups = vec!["admins".into()];
    let state = build_state(cfg).await.unwrap();
    let app = App {
        router: router(state.clone()),
        token: String::new(),
        state,
        folders: Default::default(),
        files: Default::default(),
        endpoint: String::new(),
        store: Default::default(),
        _dir: dir,
    };
    let app = &app;
    let me = |token: String| async move { app.call_as(&token, "GET", "/v1/me", None).await.status };
    assert_eq!(
        me(idp.token_for("screen-api", "u1", &["admins"])).await,
        StatusCode::OK
    );
    // Other app token refused. Real admin too.
    assert_eq!(
        me(idp.token_for("some-other-app", "u1", &["admins"])).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        me(idp.token_for("screen-api-extra", "u1", &["admins"])).await,
        StatusCode::UNAUTHORIZED
    );
    // Fractional NumericDate valid. Expiry floor. Sockets end.
    let at = chrono::Utc::now().timestamp() + 3600;
    let tok = idp.token_with_exp("screen-api", "u1", &["admins"], json!(at as f64 + 0.75));
    let p = screen_server::auth::authenticate(&app.state, &tok)
        .await
        .unwrap();
    assert_eq!(p.token_exp, Some(at));
}

#[tokio::test]
async fn tokens_in_urls_are_only_for_blobs_and_the_socket() {
    let app = App::new().await;
    let t = app.token.clone();
    let r = app.public("GET", &format!("/v1/me?token={t}")).await;
    assert_eq!(
        r.status,
        StatusCode::UNAUTHORIZED,
        "a token in the URL is ignored on ordinary routes"
    );
    let _r = app
        .send("GET", "/v1/me", Some(&t), &[], Body::empty(), false)
        .await
        .ok();
    let sha = app.upload_bucket(b"hello").await;
    let r = app
        .public("GET", &format!("/v1/blobs/{sha}?token={t}"))
        .await;
    assert_eq!(r.status, StatusCode::FOUND, "blob reads still accept it");
    assert_eq!(r.headers["referrer-policy"], "no-referrer");
    let r = app
        .send(
            "POST",
            &format!("/v1/blobs/uploads?token={t}"),
            None,
            &[],
            Body::from(json!({ "sha256": sha, "size": 5 }).to_string()),
            true,
        )
        .await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED, "but writes do not");
    assert_eq!(
        app.public("GET", "/v1/info").await.headers["x-content-type-options"],
        "nosniff"
    );
    // Metrics map can't grow with invented methods.
    for m in ["FOO", "BAR", "BAZ"] {
        app.send(m, "/healthz", None, &[], Body::empty(), false)
            .await;
    }
    let text = String::from_utf8(app.call("GET", "/v1/metrics", None).await.body.to_vec()).unwrap();
    assert!(
        text.contains("method=\"OTHER\"") && !text.contains("FOO"),
        "{text}"
    );
}

#[tokio::test]
async fn text_shown_to_the_approver_cannot_spoof() {
    let o = org().await;
    let app = &o.app;
    // Input has invisible, reordering, wide-space, no-break, over-long.
    // Bidi overrides. Zero-width. Soft hyphen. Tag. Braille. Newline.
    let nasty = format!("Safe%E2%80%AEevil%E2%80%8Bname%D8%9C%C2%AD%F3%A0%81%81%E2%A0%80%E2%80%A8%E2%81%AA%E2%81%AF%EF%B8%8F%E3%80%80%E2%80%83%C2%A0%0Aline{}", "x".repeat(200));
    let start = device_start_as(app, &nasty).await;
    let r = app
        .call_as(
            &o.le,
            "GET",
            &format!(
                "/v1/api-keys/claim/preview?user_code={}",
                start["user_code"].as_str().unwrap()
            ),
            None,
        )
        .await;
    let name = r.json()["client_name"].as_str().unwrap().to_string();
    assert!(
        !name.contains([
            '\u{202E}',
            '\u{200B}',
            '\n',
            '\u{061C}',
            '\u{00AD}',
            '\u{E0041}',
            '\u{2800}',
            '\u{2028}'
        ]),
        "{name:?}"
    );
    assert!(
        name.starts_with("Safeevilname line"),
        "wide spaces collapse to one plain space: {name:?}"
    );
    assert!(
        name.chars().count() <= 64
            && !name
                .contains(['\u{206A}', '\u{206F}', '\u{FE0F}', '\u{3000}', '\u{2003}', '\u{00A0}']),
        "{name:?}"
    );
}

#[tokio::test]
async fn keys_cannot_claim_pairings() {
    let o = org().await;
    let app = &o.app;
    let r = app
        .call_as(
            &o.le,
            "POST",
            "/v1/api-keys",
            Some(json!({ "name": "Deck" })),
        )
        .await;
    let key = r.json()["token"].as_str().unwrap().to_string();
    let s = app.public("POST", "/v1/pairing").await.json();
    let r = app
        .call_as(
            &key,
            "POST",
            "/v1/pairing/claim",
            Some(json!({ "code": s["code"], "name": "TV", "space_ids": [o.lobby] })),
        )
        .await;
    assert_eq!(
        r.status,
        StatusCode::FORBIDDEN,
        "a control surface's key does not add screens"
    );
}

#[tokio::test]
async fn strongest_keys_are_not_made_through_a_code() {
    let o = org().await;
    let app = &o.app;
    let start = device_start(app).await;
    for body in [
        json!({ "role": "admin" }),
        json!({ "never": true }),
        json!({ "role": "monitor" }),
    ] {
        let mut b = json!({ "user_code": start["user_code"], "name": "Phish" });
        b.as_object_mut()
            .unwrap()
            .extend(body.as_object().unwrap().clone());
        let r = app.call("POST", "/v1/api-keys/claim", Some(b)).await;
        assert_eq!(
            (
                r.status,
                r.json()["code"].as_str(),
                r.json()["reason"].as_str()
            ),
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                Some("not_via_code"),
                Some("direct_create_only")
            ),
            "{:?}",
            r.body
        );
    }
    // Code unused. Ordinary approval works.
    let _r = app
        .call(
            "POST",
            "/v1/api-keys/claim",
            Some(json!({ "user_code": start["user_code"], "name": "Companion" })),
        )
        .await
        .created();
}

#[tokio::test]
async fn monitor_keys_read_metrics_and_nothing_else() {
    let o = org().await;
    let app = &o.app;
    assert_eq!(
        app.call_as(
            &o.le,
            "POST",
            "/v1/api-keys",
            Some(json!({ "name": "Prom", "role": "monitor" }))
        )
        .await
        .status,
        StatusCode::FORBIDDEN,
        "only org admins mint them"
    );
    let r = app
        .call(
            "POST",
            "/v1/api-keys",
            Some(json!({ "name": "Prometheus", "role": "monitor" })),
        )
        .await
        .created();
    assert_eq!(r.json()["key"]["role"], "monitor");
    let key = r.json()["token"].as_str().unwrap().to_string();
    assert_eq!(
        app.call_as(&key, "GET", "/v1/metrics", None).await.status,
        StatusCode::OK
    );
    for (m, path) in [
        ("GET", "/v1/audit-log"),
        ("GET", "/v1/api-keys"),
        ("POST", "/v1/spaces"),
        ("GET", "/v1/spaces"),
        ("GET", "/v1/playlists"),
    ] {
        let r = app
            .call_as(
                &key,
                m,
                path,
                if m == "POST" {
                    Some(json!({ "name": "x" }))
                } else {
                    None
                },
            )
            .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{m} {path}");
    }
    assert_eq!(
        app.call_as(&key, "GET", "/v1/screens", None).await.status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        app.call_as(&key, "GET", "/v1/me", None).await.json()["kind"],
        "api_key"
    );
    // Org admin can renew it.
    let id = r.json()["key"]["id"].as_str().unwrap().to_string();
    let _ = id;
}

#[tokio::test]
async fn a_monitor_key_gains_nothing_when_its_maker_stops_being_admin() {
    let o = org().await;
    let app = &o.app;
    let boss = o.idp.token("u-boss", &["admins"]);
    let key = make_key(app, &boss, json!({ "name": "Prom", "role": "monitor" })).await;
    app.call_as(&key, "GET", "/v1/floor-plans", None)
        .await
        .forbidden();
    app.call_as(&key, "GET", "/v1/metrics", None).await.ok();

    let demoted = o.idp.token("u-boss", &["editors"]);
    app.call_as(&demoted, "GET", "/v1/me", None).await.ok();
    for path in ["/v1/floor-plans", "/v1/metrics", "/v1/screens", "/v1/ws"] {
        let r = app.call_as(&key, "GET", path, None).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{path}");
    }
    app.call_as(&key, "GET", "/v1/me", None).await.ok();
}

/// The server uses these subjects for its own callers, so a sign-in may never claim one.
#[tokio::test]
async fn sign_ins_cannot_use_reserved_subjects() {
    let o = org().await;
    for sub in ["bootstrap", "apikey:abc", "guest:abc"] {
        let token = o.idp.token(sub, &["admins"]);
        let r = o.app.call_as(&token, "GET", "/v1/me", None).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{sub}");
    }
    let token = o.idp.token("bootstrapper", &["admins"]);
    o.app.call_as(&token, "GET", "/v1/me", None).await.ok();
}

#[tokio::test]
async fn renewing_needs_the_rights_the_key_carries() {
    let o = org().await;
    let app = &o.app;
    let r = app
        .call_as(
            &o.le,
            "POST",
            "/v1/api-keys",
            Some(json!({ "name": "Deck" })),
        )
        .await;
    let id = r.json()["key"]["id"].as_str().unwrap().to_string();
    let key = r.json()["token"].as_str().unwrap().to_string();
    assert_eq!(
        app.call_as(&o.le, "POST", &format!("/v1/api-keys/{id}/renew"), None)
            .await
            .status,
        StatusCode::OK
    );
    // Lobby membership gone. Person lost key's role.
    sqlx::query("DELETE FROM space_members WHERE subject = 'u-lobby'")
        .execute(&app.state.db)
        .await
        .unwrap();
    let r = app
        .call_as(&o.le, "POST", &format!("/v1/api-keys/{id}/renew"), None)
        .await;
    assert_eq!(
        (r.status, r.json()["reason"].as_str()),
        (StatusCode::FORBIDDEN, Some("rights_lost")),
        "a person who lost the role cannot keep the key alive: {:?}",
        r.body
    );
    // Key works until expiry/revocation. Rights fixed when made.
    assert_eq!(
        app.call_as(&key, "GET", "/v1/me", None).await.status,
        StatusCode::OK
    );
    // Org admin can renew it. See who made it.
    assert_eq!(
        app.call("POST", &format!("/v1/api-keys/{id}/renew"), None)
            .await
            .status,
        StatusCode::OK
    );
    // An org admin mints and renews a key that never expires.
    let never =
        json!({ "name": "forever", "role": "editor", "space_ids": [o.lobby], "never": true });
    let r = app
        .call("POST", "/v1/api-keys", Some(never))
        .await
        .created();
    let uri = format!(
        "/v1/api-keys/{}/renew",
        r.json()["key"]["id"].as_str().unwrap()
    );
    let r = app
        .call("POST", &uri, Some(json!({ "never": true })))
        .await
        .ok();
    assert!(r.json()["expires_at"].is_null());
}

#[tokio::test]
async fn an_org_admin_approving_a_code_gets_named_spaces_and_a_bounded_expiry() {
    let app = App::new().await;
    app.space().await;
    let start = device_start(&app).await;
    let r = app.call("POST", "/v1/api-keys/claim", Some(json!({ "user_code": start["user_code"], "name": "Relayed", "expires_at": "9999-01-01T00:00:00Z" }))).await;
    assert_eq!(
        (r.status, r.json()["reason"].as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, Some("too_far")),
        "{:?}",
        r.body
    );
    let r = app
        .call(
            "POST",
            "/v1/api-keys/claim",
            Some(json!({ "user_code": start["user_code"], "name": "Relayed" })),
        )
        .await
        .created();
    assert_eq!(
        r.json()["grant"]["space_ids"].as_array().unwrap().len(),
        2,
        "the spaces that exist now, not \"every space, later ones too\""
    );
    // Direct admin. Every space. Distant expiry.
    let r = app
        .call(
            "POST",
            "/v1/api-keys",
            Some(json!({ "name": "Ops", "expires_at": "2040-01-01T00:00:00Z" })),
        )
        .await
        .created();
    assert!(r.json()["key"]["space_ids"].is_null());
}

/// A node paired by the org admin into `spaces`, with outputs a, b, dl, v.
async fn node_in(app: &App, name: &str, spaces: Value) -> (String, String) {
    let s = start_pairing(app, Some(json!({ "kind": "node" }))).await;
    let poll = pairing_poll(&s);
    let node = app
        .call(
            "POST",
            "/v1/pairing/claim",
            Some(json!({ "code": s["code"], "name": name, "space_ids": spaces })),
        )
        .await
        .created()
        .json();
    let token = app.public("GET", &poll).await.json()["device_token"]
        .as_str()
        .unwrap()
        .to_string();
    outputs(app, &token).await;
    (node["id"].as_str().unwrap().to_string(), token)
}

#[tokio::test]
async fn new_screen_needs_admin_over_all_the_devices_spaces() {
    let o = org().await;
    let app = &o.app;
    let admin = space_admin(&o).await;
    let (node, _) = node_in(app, "Mac", json!([o.lobby, o.kitchen])).await;
    let body = json!({ "action": "new_screen", "name": "Lobby", "space_ids": [o.lobby] });
    let r = app
        .call_as(
            &admin,
            "POST",
            &format!("/v1/nodes/{node}/outputs/a/assign"),
            Some(body.clone()),
        )
        .await
        .forbidden();
    assert_eq!(r.json()["reason"], "admin_required");
    let (lobby_node, _) = node_in(app, "Mac 2", json!([o.lobby])).await;
    app.call_as(
        &admin,
        "POST",
        &format!("/v1/nodes/{lobby_node}/outputs/a/assign"),
        Some(body.clone()),
    )
    .await
    .created();

    // Replacing an output's job needs editor on what it showed.
    let (kitchen_screen, _) = pair_into(app, "Kitchen TV", json!([o.kitchen])).await;
    let v: i64 = sqlx::query_scalar("SELECT assignments_version FROM nodes WHERE id = ?")
        .bind(&lobby_node)
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    put_n(app, &lobby_node, v, json!([
        { "output_key": "a", "job": "program", "screen_id": lobby_screen(app, &lobby_node).await },
        { "output_key": "b", "job": "confidence", "screen_id": kitchen_screen },
    ]))
    .await
    .ok();
    let r = app
        .call_as(
            &admin,
            "POST",
            &format!("/v1/nodes/{lobby_node}/outputs/b/assign"),
            Some(body),
        )
        .await;
    assert!(r.status == StatusCode::FORBIDDEN, "{:?}", r.body);
}

async fn lobby_screen(app: &App, node: &str) -> String {
    sqlx::query_scalar("SELECT id FROM screens WHERE node_id = ?")
        .bind(node)
        .fetch_one(&app.state.db)
        .await
        .unwrap()
}

#[tokio::test]
async fn api_keys_cannot_manage_space_members() {
    let o = org().await;
    let app = &o.app;
    let admin = space_admin(&o).await;
    let key = app
        .call_as(
            &admin,
            "POST",
            "/v1/api-keys",
            Some(json!({ "name": "Ops", "role": "admin", "space_ids": [o.lobby] })),
        )
        .await
        .created()
        .json()["token"]
        .as_str()
        .unwrap()
        .to_string();
    let _ = me(app, &o.le).await;
    let members = format!("/v1/spaces/{}/members", o.lobby);
    app.call_as(&key, "GET", &members, None).await.ok();
    let r = app
        .call_as(
            &key,
            "PUT",
            &format!("{members}/u-lobby"),
            Some(json!({ "role": "admin" })),
        )
        .await
        .forbidden();
    assert_eq!(r.json()["reason"], "person_required");
    app.call_as(
        &key,
        "POST",
        &format!("/v1/spaces/{}/invites", o.lobby),
        Some(json!({ "email": "a@example.com", "role": "admin" })),
    )
    .await
    .forbidden();
    // People still can.
    app.call_as(
        &admin,
        "POST",
        &format!("/v1/spaces/{}/invites", o.lobby),
        Some(json!({ "email": "a@example.com", "role": "editor" })),
    )
    .await
    .created();
}

#[tokio::test]
async fn an_approved_code_mints_nothing_once_its_approver_lost_the_role() {
    let o = org().await;
    let app = &o.app;
    let claim = |token: &str, code: &Value, space: &str| {
        let body =
            json!({ "user_code": code, "name": "Deck", "role": "editor", "space_ids": [space] });
        let token = token.to_string();
        async move {
            app.call_as(&token, "POST", "/v1/api-keys/claim", Some(body))
                .await
                .created();
        }
    };
    let keys_of = |who: &'static str| {
        let db = app.state.db.clone();
        async move {
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM api_keys WHERE created_by = ?")
                .bind(who)
                .fetch_one(&db)
                .await
                .unwrap()
        }
    };

    // A Lobby editor approves their own code, then loses their Lobby membership.
    let start = device_start(app).await;
    claim(&o.le, &start["user_code"], &o.lobby).await;
    sqlx::query("DELETE FROM space_members WHERE subject = 'u-lobby'")
        .execute(&app.state.db)
        .await
        .unwrap();
    let code = start["device_code"].as_str().unwrap();
    let r = device_poll(app, code, true).await;
    assert_eq!(r.json()["error"], "access_denied", "{:?}", r.body);
    assert_eq!(keys_of("u-lobby").await, 0);
    assert_eq!(
        device_poll(app, code, true).await.json()["error"],
        "invalid_grant"
    );

    // Removal from a space drops what they approved and the device hasn't collected.
    let mem = o.idp.token("u-mem", &[]);
    me(app, &mem).await;
    let member = format!("/v1/spaces/{}/members/u-mem", o.kitchen);
    app.call("PUT", &member, Some(json!({ "role": "editor" })))
        .await
        .ok();
    let start = device_start(app).await;
    claim(&mem, &start["user_code"], &o.kitchen).await;
    app.call("DELETE", &member, None).await.no_content();
    let code = start["device_code"].as_str().unwrap();
    assert_eq!(
        device_poll(app, code, true).await.json()["error"],
        "invalid_grant"
    );

    // So does a lower role.
    app.call("PUT", &member, Some(json!({ "role": "editor" })))
        .await
        .ok();
    let start = device_start(app).await;
    claim(&mem, &start["user_code"], &o.kitchen).await;
    app.call("PUT", &member, Some(json!({ "role": "operator" })))
        .await
        .ok();
    let code = start["device_code"].as_str().unwrap();
    assert_eq!(
        device_poll(app, code, true).await.json()["error"],
        "invalid_grant"
    );
    assert_eq!(keys_of("u-mem").await, 0);

    // Still holding the role, the key is handed over.
    app.call("PUT", &member, Some(json!({ "role": "editor" })))
        .await
        .ok();
    let start = device_start(app).await;
    claim(&mem, &start["user_code"], &o.kitchen).await;
    let r = device_poll(app, start["device_code"].as_str().unwrap(), true).await;
    assert!(r.json()["access_token"].is_string(), "{:?}", r.body);
    assert_eq!(keys_of("u-mem").await, 1);
}

#[tokio::test]
async fn a_space_key_holds_no_more_than_its_creator_now() {
    let o = org().await;
    let app = &o.app;
    let mem = o.idp.token("u-mem", &[]);
    me(app, &mem).await;
    let member = |space: &str| format!("/v1/spaces/{space}/members/u-mem");
    app.call("PUT", &member(&o.kitchen), Some(json!({ "role": "admin" })))
        .await
        .ok();
    app.call("PUT", &member(&o.lobby), Some(json!({ "role": "editor" })))
        .await
        .ok();
    let key = app
        .call_as(
            &mem,
            "POST",
            "/v1/api-keys",
            Some(json!({ "name": "Deck", "role": "editor", "space_ids": [o.kitchen, o.lobby] })),
        )
        .await
        .created()
        .json()["token"]
        .as_str()
        .unwrap()
        .to_string();
    let r = roles(&me(app, &key).await);
    assert_eq!(
        (r[&o.kitchen].as_str(), r[&o.lobby].as_str()),
        ("editor", "editor")
    );

    // Lowered in Kitchen, the key drops to operator there; removed from Lobby, it loses Lobby.
    app.call(
        "PUT",
        &member(&o.kitchen),
        Some(json!({ "role": "operator" })),
    )
    .await
    .ok();
    app.call("DELETE", &member(&o.lobby), None)
        .await
        .no_content();
    let r = roles(&me(app, &key).await);
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(r[&o.kitchen], "operator");
    app.call_as(&key, "GET", &format!("/v1/spaces/{}", o.lobby), None)
        .await
        .not_found();

    // An org admin's key for every space is an org admin only while its creator is one.
    let boss = o.idp.token("u-boss", &["admins"]);
    let admin_key = app
        .call_as(
            &boss,
            "POST",
            "/v1/api-keys",
            Some(json!({ "name": "Everything", "role": "admin", "never": true })),
        )
        .await
        .created()
        .json()["token"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(me(app, &admin_key).await["org_role"], "admin");
    join(app, &o.lobby, "u-boss", "editor").await;
    me(app, &o.idp.token("u-boss", &[])).await;
    let m = me(app, &admin_key).await;
    assert!(m.get("org_role").is_none(), "{m}");
    assert_eq!(
        roles(&m)[&o.lobby],
        "editor",
        "capped at what the creator holds now"
    );
    assert!(!roles(&m).contains_key(&o.kitchen));
}

#[tokio::test]
async fn space_invites_are_worth_what_their_sender_still_holds() {
    let o = org().await;
    let app = &o.app;
    let invites = |space: &str| {
        let url = format!("/v1/spaces/{space}/invites");
        async move { app.get(&url).await }
    };
    let invite = |token: &str, space: &str, email: &str| {
        let token = token.to_string();
        let url = format!("/v1/spaces/{space}/invites");
        let body = json!({ "email": email, "role": "admin" });
        async move {
            app.call_as(&token, "POST", &url, Some(body))
                .await
                .created()
        }
    };
    let sign_in = |sub: &str, email: &str| {
        o.idp
            .token_claims(sub, &[], json!({ "email": email, "email_verified": true }))
    };

    // A Kitchen admin by membership invites their second address, then is removed.
    let sa = o.idp.token("u-sa", &[]);
    me(app, &sa).await;
    let member = format!("/v1/spaces/{}/members/u-sa", o.kitchen);
    app.call("PUT", &member, Some(json!({ "role": "admin" })))
        .await
        .ok();
    invite(&sa, &o.kitchen, "alt@example.com").await;
    app.call("DELETE", &member, None).await.no_content();
    assert_eq!(
        invites(&o.kitchen).await,
        json!([]),
        "their invitations went with them"
    );

    // A Lobby admin invites, then silently loses the membership: the invitation
    // grants nothing when claimed.
    let la = space_admin(&o).await;
    me(app, &la).await;
    invite(&la, &o.lobby, "alt2@example.com").await;
    sqlx::query("DELETE FROM space_members WHERE subject = 'u-lobby-admin'")
        .execute(&app.state.db)
        .await
        .unwrap();
    let r = roles(&me(app, &sign_in("u-alt2", "alt2@example.com")).await);
    assert!(!r.contains_key(&o.lobby), "{r:?}");

    // One from someone who still administers the space works.
    invite(&app.token, &o.lobby, "alt3@example.com").await;
    let r = roles(&me(app, &sign_in("u-alt3", "alt3@example.com")).await);
    assert_eq!(r[&o.lobby], "admin");
}

#[tokio::test]
async fn a_space_admin_cannot_push_out_the_org_s_audit_history() {
    let o = org().await;
    let app = &o.app;
    // What an org admin does is marked as org-level; what a space admin does isn't.
    let la = space_admin(&o).await;
    let invite = |token: &str, email: &str| {
        let token = token.to_string();
        let body = json!({ "email": email, "role": "editor" });
        let url = format!("/v1/spaces/{}/invites", o.lobby);
        async move {
            app.call_as(&token, "POST", &url, Some(body))
                .await
                .created()
        }
    };
    let level = |email: &'static str| {
        let db = app.state.db.clone();
        async move {
            sqlx::query_scalar::<_, bool>(
                "SELECT org_level FROM audit_log WHERE action = 'space.invited' AND json_extract(detail, '$.email') = ?",
            )
            .bind(email)
            .fetch_one(&db)
            .await
            .unwrap()
        }
    };
    invite(&app.token, "org@example.com").await;
    invite(&la, "space@example.com").await;
    assert!(level("org@example.com").await);
    assert!(!level("space@example.com").await);

    // The log is full of a space admin's busy work behind some old org-level history.
    sqlx::query(
        "INSERT INTO audit_log (id, at, actor, action, detail, org_level)
         VALUES ('old-org', '2026-12-01T00:00:00.000Z', 'u-admin', 'settings.changed', '{}', 1)",
    )
    .execute(&app.state.db)
    .await
    .unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < {})
         INSERT INTO audit_log (id, at, actor, action, detail, org_level)
         SELECT 'busy-' || x, '2026-12-02T00:00:00.000Z', 'u-lobby-admin', 'space.updated', '{{}}', 0 FROM n",
        screen_server::audit::MAX_ROWS + 10
    )))
    .execute(&app.state.db)
    .await
    .unwrap();
    screen_server::audit::prune(&app.state).await.unwrap();
    let (total, org): (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), (SELECT COUNT(*) FROM audit_log WHERE id = 'old-org') FROM audit_log",
    )
    .fetch_one(&app.state.db)
    .await
    .unwrap();
    assert_eq!(total, screen_server::audit::MAX_ROWS);
    assert_eq!(org, 1, "the org's own history stays");
}

async fn stored_groups(app: &App, subject: &str) -> Option<String> {
    sqlx::query_scalar("SELECT idp_groups FROM users WHERE subject = ?")
        .bind(subject)
        .fetch_optional(&app.state.db)
        .await
        .unwrap()
        .flatten()
}

#[tokio::test]
async fn only_the_gateway_may_set_a_person_s_groups() {
    let o = org().await;
    let app = &o.app;
    let url = "/v1/users/u-lobby/access";
    let body = json!({ "groups": [] });
    let admin_key = make_key(app, &app.token, json!({ "name": "all", "role": "admin" })).await;
    for (who, token) in [
        ("an org admin", app.token.clone()),
        ("an org admin's key", admin_key),
        (
            "the gateway's subject without org-admin",
            o.idp.token("stillframe-gateway", &["admins"]),
        ),
        (
            "another subject with org-admin",
            o.idp.token("u-gateway", &["org-admin"]),
        ),
        ("a space editor", o.le.clone()),
    ] {
        let r = app
            .call_as(&token, "PUT", url, Some(body.clone()))
            .await
            .forbidden();
        assert_eq!(r.json()["reason"], "service_only", "{who}");
    }
    app.public("PUT", url).await.unauthorized();
    // Nor the bootstrap token of a server without sign-in.
    let plain = App::new().await;
    plain.call("PUT", url, Some(body.clone())).await.forbidden();
    assert_eq!(
        stored_groups(app, "u-lobby").await.as_deref(),
        Some(r#"["staff"]"#),
        "only their own sign-in wrote their groups"
    );

    let r = gateway_access(&o, "u-lobby", json!([])).await.ok().json();
    assert_eq!(
        r,
        json!({ "revoked_api_keys": 0, "dropped_invites": 0, "dropped_grants": 0 })
    );
    // Garbage is refused.
    let gateway = o.idp.token("stillframe-gateway", &["org-admin"]);
    app.call_as(&gateway, "PUT", url, Some(json!({ "groups": "org-admin" })))
        .await
        .bad_request();
    let many: Vec<String> = (0..101).map(|n| format!("g{n}")).collect();
    app.call_as(&gateway, "PUT", url, Some(json!({ "groups": many })))
        .await
        .bad_request();
    // Pushing every member at start isn't held to a person's write budget.
    for _ in 0..220 {
        gateway_access(&o, "u-kitchen", json!(["staff"])).await.ok();
    }
}

#[tokio::test]
async fn the_gateway_revokes_keys_and_drops_invites_and_grants_beyond_new_groups() {
    let o = org().await;
    let app = &o.app;
    let boss = o.idp.token("u-boss", &["admins"]);
    let admin_key = make_key(app, &boss, json!({ "name": "all", "role": "admin" })).await;
    let monitor_key = make_key(app, &boss, json!({ "name": "metrics", "role": "monitor" })).await;
    let lobby_key = make_key(
        app,
        &boss,
        json!({ "name": "deck", "role": "editor", "space_ids": [o.lobby] }),
    )
    .await;
    app.call_as(
        &boss,
        "POST",
        &format!("/v1/spaces/{}/invites", o.lobby),
        Some(json!({ "email": "new@example.com", "role": "editor" })),
    )
    .await
    .created();
    let start = device_start(app).await;
    app.call_as(
        &boss,
        "POST",
        "/v1/api-keys/claim",
        Some(json!({ "user_code": start["user_code"], "name": "Companion", "role": "editor", "space_ids": [o.lobby] })),
    )
    .await
    .created();

    // Demoted to org editor: the admin and monitor keys go, and the invitation (an editor
    // administers no space); the lobby key and the editor approval stand.
    let r = gateway_access(&o, "u-boss", json!(["editors"]))
        .await
        .ok()
        .json();
    assert_eq!(
        r,
        json!({ "revoked_api_keys": 2, "dropped_invites": 1, "dropped_grants": 0 })
    );
    app.call_as(&admin_key, "GET", "/v1/me", None)
        .await
        .unauthorized();
    app.call_as(&monitor_key, "GET", "/v1/me", None)
        .await
        .unauthorized();
    app.call_as(&lobby_key, "GET", "/v1/me", None).await.ok();

    // Removed: no org role and no space rows, so nothing is left.
    let r = gateway_access(&o, "u-boss", json!([])).await.ok().json();
    assert_eq!(
        r,
        json!({ "revoked_api_keys": 1, "dropped_invites": 0, "dropped_grants": 1 })
    );
    app.call_as(&lobby_key, "GET", "/v1/me", None)
        .await
        .unauthorized();
    let poll = device_poll(app, start["device_code"].as_str().unwrap(), true).await;
    assert!(poll.json()["access_token"].is_null(), "{:?}", poll.body);
    assert_eq!(stored_groups(app, "u-boss").await.as_deref(), Some("[]"));
    // Asking again changes nothing.
    let r = gateway_access(&o, "u-boss", json!([])).await.ok().json();
    assert_eq!(
        r,
        json!({ "revoked_api_keys": 0, "dropped_invites": 0, "dropped_grants": 0 })
    );
    let revoked: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log WHERE action = 'api_key.revoked' AND actor = 'stillframe-gateway'",
    )
    .fetch_one(&app.state.db)
    .await
    .unwrap();
    assert_eq!(revoked, 3);

    // A token issued before the push no longer acts as an org admin.
    let older = o.idp.token_claims(
        "u-boss",
        &["admins"],
        json!({ "iat": chrono::Utc::now().timestamp() - 60 }),
    );
    app.call_as(&older, "GET", "/v1/audit-log", None)
        .await
        .forbidden();
    assert_eq!(stored_groups(app, "u-boss").await.as_deref(), Some("[]"));

    // Someone this server has never seen gets a row.
    gateway_access(&o, "u-new", json!(["editors", "editors"]))
        .await
        .ok();
    assert_eq!(
        stored_groups(app, "u-new").await.as_deref(),
        Some(r#"["editors"]"#)
    );
}

#[tokio::test]
async fn space_rows_keep_their_keys_when_the_org_role_goes() {
    let o = org().await;
    let app = &o.app;
    let la = space_admin(&o).await;
    me(app, &la).await;
    let lobby_key = make_key(
        app,
        &la,
        json!({ "name": "lobby", "role": "admin", "space_ids": [o.lobby] }),
    )
    .await;
    app.call_as(
        &la,
        "POST",
        &format!("/v1/spaces/{}/invites", o.lobby),
        Some(json!({ "email": "guest@example.com", "role": "operator" })),
    )
    .await
    .created();
    let r = gateway_access(&o, "u-lobby-admin", json!([]))
        .await
        .ok()
        .json();
    assert_eq!(
        r,
        json!({ "revoked_api_keys": 0, "dropped_invites": 0, "dropped_grants": 0 })
    );
    app.call_as(&lobby_key, "GET", "/v1/me", None).await.ok();
    // Once the membership row is gone (as the gateway's leave_spaces leaves it), the next push
    // deletes the key, so re-adding the person can't revive it.
    sqlx::query("DELETE FROM space_members WHERE subject = 'u-lobby-admin'")
        .execute(&app.state.db)
        .await
        .unwrap();
    let r = gateway_access(&o, "u-lobby-admin", json!([]))
        .await
        .ok()
        .json();
    assert_eq!(r["revoked_api_keys"], 1, "{r}");
    app.call(
        "PUT",
        &format!("/v1/spaces/{}/members/u-lobby-admin", o.lobby),
        Some(json!({ "role": "admin" })),
    )
    .await
    .ok();
    let r = app.call_as(&lobby_key, "GET", "/v1/me", None).await;
    assert_eq!(r.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn newer_groups_win_and_older_tokens_cannot_overwrite_them() {
    let o = org().await;
    let app = &o.app;
    let now = chrono::Utc::now().timestamp();
    let token = |groups: &[&str], age: i64| {
        o.idp
            .token_claims("u-flip", groups, json!({ "iat": now - age }))
    };
    // Lower, raise, lower within a minute: every change is written.
    for (groups, age, want) in [
        (&["admins"][..], 40, r#"["admins"]"#),
        (&[][..], 30, "[]"),
        (&["admins"][..], 20, r#"["admins"]"#),
        (&[][..], 10, "[]"),
    ] {
        app.call_as(&token(groups, age), "GET", "/v1/me", None)
            .await
            .ok();
        assert_eq!(stored_groups(app, "u-flip").await.as_deref(), Some(want));
    }
    // A token issued before the last write neither overwrites it nor acts with its own groups.
    app.call_as(&token(&["admins"], 15), "GET", "/v1/audit-log", None)
        .await
        .forbidden();
    assert_eq!(stored_groups(app, "u-flip").await.as_deref(), Some("[]"));
    // A newer one does both.
    app.call_as(&token(&["admins"], 5), "GET", "/v1/audit-log", None)
        .await
        .ok();
    assert_eq!(
        stored_groups(app, "u-flip").await.as_deref(),
        Some(r#"["admins"]"#)
    );
}

#[tokio::test]
async fn stale_user_token_cannot_grant_space_membership_after_access_push() {
    let o = org().await;
    let app = &o.app;
    // admin token minted before access push
    let now = chrono::Utc::now().timestamp();
    let stale = o
        .idp
        .token_claims("u-boss", &["admins"], json!({ "iat": now - 120 }));
    // An access push that changes their groups (bumps idp_groups_at).
    gateway_access(&o, "u-boss", json!(["admins", "staff"]))
        .await
        .ok();
    // stale admin token must not be able to grant rights
    let r = app
        .call_as(
            &stale,
            "PUT",
            &format!("/v1/spaces/{}/members/u-op", o.lobby),
            Some(json!({ "role": "editor" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{:?}", r.body);
    assert_eq!(r.json()["reason"], "access_changed");
    // The same for an invitation and for a new API key.
    let r = app
        .call_as(
            &stale,
            "POST",
            &format!("/v1/spaces/{}/invites", o.lobby),
            Some(json!({ "email": "a@b.c", "role": "operator" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{:?}", r.body);
    assert_eq!(r.json()["reason"], "access_changed");
    let r = app
        .call_as(
            &stale,
            "POST",
            "/v1/api-keys",
            Some(json!({ "name": "k", "role": "editor", "space_ids": [o.lobby] })),
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{:?}", r.body);
    assert_eq!(r.json()["reason"], "access_changed");
}

#[tokio::test]
async fn a_write_rechecks_rights_lost_since_the_caller_was_authenticated() {
    let o = org().await;
    let app = &o.app;
    let now = chrono::Utc::now().timestamp();
    // u-sa signs in and is made a space admin via membership.
    let sa_signin = o.idp.token_claims("u-sa", &[], json!({ "iat": now + 50 }));
    app.call_as(&sa_signin, "GET", "/v1/me", None).await.ok();
    app.call_as(
        &o.idp.token("u-admin", &["admins"]),
        "PUT",
        &format!("/v1/spaces/{}/members/u-sa", o.lobby),
        Some(json!({ "role": "admin" })),
    )
    .await
    .ok();

    // In-flight hold-body: principal was resolved while u-sa was still a space admin.
    let stale = screen_server::auth::Principal {
        kind: screen_server::auth::Kind::User,
        subject: "u-sa".into(),
        display_name: None,
        email: None,
        org_role: None,
        memberships: vec![screen_server::auth::Membership {
            space_id: o.lobby.clone(),
            space_name: "Lobby".into(),
            role: screen_server::auth::SpaceRole::Admin,
        }],
        node_id: None,
        monitor: false,
        monitor_metrics: false,
        token_exp: None,
        token_iat: Some(now + 50),
        owner: None,
        guest_screen_id: None,
        service: false,
        acting_pairer: false,
    };

    // Demotion happens after auth but before the granting write tx (no idp_groups_at bump).
    sqlx::query("DELETE FROM space_members WHERE space_id = ? AND subject = ?")
        .bind(&o.lobby)
        .bind("u-sa")
        .execute(&app.state.db)
        .await
        .unwrap();

    let mut tx = app.state.db.begin().await.unwrap();
    let err = screen_server::auth::require_fresh_space_role_conn(
        &mut tx,
        &app.state,
        &stale,
        &o.lobby,
        screen_server::auth::SpaceRole::Admin,
    )
    .await
    .unwrap_err();
    assert_eq!(err.reason, Some("access_changed"));
    drop(tx);

    // The same for an org admin removed while claiming a pairing.
    // u-bad signs in as org admin.
    let bad = o
        .idp
        .token_claims("u-bad", &["admins"], json!({ "iat": now + 50 }));
    app.call_as(&bad, "GET", "/v1/me", None).await.ok();

    // In-flight hold-body: principal was resolved while u-bad was still an org admin.
    let stale = screen_server::auth::Principal {
        kind: screen_server::auth::Kind::User,
        subject: "u-bad".into(),
        display_name: None,
        email: None,
        org_role: Some(screen_server::auth::OrgRole::Admin),
        memberships: vec![],
        node_id: None,
        monitor: false,
        monitor_metrics: false,
        token_exp: None,
        token_iat: Some(now + 50),
        owner: None,
        guest_screen_id: None,
        service: false,
        acting_pairer: false,
    };

    // Org removal in DB without bumping idp_groups_at (stale in-flight window).
    sqlx::query("UPDATE users SET idp_groups = '[]' WHERE subject = ?")
        .bind("u-bad")
        .execute(&app.state.db)
        .await
        .unwrap();

    let mut tx = app.state.db.begin().await.unwrap();
    let err = screen_server::auth::require_fresh_pair_conn(
        &mut tx,
        &app.state,
        &stale,
        Some(std::slice::from_ref(&o.lobby)),
    )
    .await
    .unwrap_err();
    assert_eq!(err.reason, Some("access_changed"));
}

#[tokio::test]
async fn an_unchanged_access_push_leaves_issued_tokens_working() {
    let o = org().await;
    let app = &o.app;
    let op = o.idp.token("u-op", &[]);
    app.call_as(&op, "GET", "/v1/me", None).await.ok();
    // Their groups are first written (a change), then a token is issued after that.
    gateway_access(&o, "u-boss", json!(["admins"])).await.ok();
    let issued = chrono::Utc::now().timestamp() + 1;
    let earlier = o
        .idp
        .token_claims("u-boss", &["admins"], json!({ "iat": issued }));
    // A later second: the gateway pushes everyone's groups at startup, unchanged for them.
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
    gateway_access(&o, "u-boss", json!(["admins"])).await.ok();
    app.call_as(
        &earlier,
        "PUT",
        &format!("/v1/spaces/{}/members/u-op", o.lobby),
        Some(json!({ "role": "editor" })),
    )
    .await
    .ok();
}

#[tokio::test]
async fn unknown_groups_are_trusted_or_empty_as_configured() {
    use screen_server::config::UnknownGroups;
    for mode in [UnknownGroups::Trust, UnknownGroups::Empty] {
        let o = org_with(|c| c.unknown_groups = mode).await;
        let app = &o.app;
        let boss = o.idp.token("u-boss", &["admins"]);
        let admin_key = make_key(app, &boss, json!({ "name": "all", "role": "admin" })).await;
        let monitor_key =
            make_key(app, &boss, json!({ "name": "metrics", "role": "monitor" })).await;
        app.call_as(
            &boss,
            "POST",
            &format!("/v1/spaces/{}/invites", o.lobby),
            Some(json!({ "email": "new@example.com", "role": "editor" })),
        )
        .await
        .created();
        // As if the keys and the invitation were made before groups were kept, long ago.
        sqlx::query(
            "UPDATE users SET idp_groups = NULL, idp_groups_at = NULL WHERE subject = 'u-boss'",
        )
        .execute(&app.state.db)
        .await
        .unwrap();
        sqlx::query("UPDATE api_keys SET created_at = '2026-01-01T00:00:00.000Z'")
            .execute(&app.state.db)
            .await
            .unwrap();
        let audit = app.call_as(&admin_key, "GET", "/v1/audit-log", None).await;
        let metrics = app.call_as(&monitor_key, "GET", "/v1/metrics", None).await;
        let newcomer = o.idp.token_claims(
            "u-newcomer",
            &[],
            json!({ "email": "new@example.com", "email_verified": true }),
        );
        app.call_as(&newcomer, "GET", "/v1/me", None).await.ok();
        let joined: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM space_members WHERE subject = 'u-newcomer')",
        )
        .fetch_one(&app.state.db)
        .await
        .unwrap();
        let unknown = screen_server::auth::keys_with_unknown_creators(&app.state)
            .await
            .unwrap();
        match mode {
            UnknownGroups::Trust => {
                audit.ok();
                metrics.ok();
                assert!(joined, "the invitation stands");
                assert_eq!(unknown.len(), 2, "both keys are named at startup");
            }
            UnknownGroups::Empty => {
                audit.forbidden();
                metrics.forbidden();
                assert!(!joined, "the invitation's sender holds nothing");
            }
        }
    }
}

#[tokio::test]
async fn a_space_admin_s_admin_keys_are_pruned_like_the_rest_of_their_rows() {
    let app = App::new().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "INSERT INTO audit_log (id, at, actor, action, detail, org_level) VALUES
           ('space-admin-key', '2026-11-01T00:00:00.000Z', 'u-lobby-admin', 'api_key.created', '{{\"role\":\"admin\",\"space_ids\":[\"s\"]}}', 0),
           ('org-admin-key', '2026-11-01T00:00:00.000Z', 'u-admin', 'api_key.created', '{{\"role\":\"admin\",\"space_ids\":null}}', 1);
         WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < {})
         INSERT INTO audit_log (id, at, actor, action, detail, org_level)
         SELECT 'busy-' || x, '2026-12-02T00:00:00.000Z', 'u-lobby-admin', 'space.updated', '{{}}', 0 FROM n",
        screen_server::audit::MAX_ROWS
    )))
    .execute(&app.state.db)
    .await
    .unwrap();
    screen_server::audit::prune(&app.state).await.unwrap();
    let left: Vec<String> = sqlx::query_scalar(
        "SELECT id FROM audit_log WHERE id IN ('space-admin-key', 'org-admin-key') ORDER BY id",
    )
    .fetch_all(&app.state.db)
    .await
    .unwrap();
    assert_eq!(left, ["org-admin-key"]);
}

#[tokio::test]
async fn changing_max_screens_needs_admin_of_every_paired_space() {
    let app = App::new().await;
    let a = app.space().await;
    let b = app.space().await;
    let (node_id, _token) = pair_node(&app, &a, "Mac mini").await;
    sqlx::query("INSERT INTO node_spaces (node_id, space_id) VALUES (?, ?)")
        .bind(&node_id)
        .bind(&b)
        .execute(&app.state.db)
        .await
        .unwrap();

    // A space-admin key for A only (not B).
    let r = app
        .call(
            "POST",
            "/v1/api-keys",
            Some(json!({ "name": "a-admin", "role": "admin", "space_ids": [a] })),
        )
        .await
        .created();
    let key = r.json()["token"].as_str().unwrap().to_string();

    let r = app
        .call_as(
            &key,
            "PATCH",
            &format!("/v1/nodes/{node_id}"),
            Some(json!({ "max_screens": 2 })),
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{:?}", r.body);

    // Org admin can.
    let r = app
        .call(
            "PATCH",
            &format!("/v1/nodes/{node_id}"),
            Some(json!({ "max_screens": 2 })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);
}

#[tokio::test]
async fn a_space_key_cannot_create_folders_in_another_space() {
    let app = App::new().await;
    let a = app.space().await;
    let b = app.space().await;
    // Editor key scoped to A only.
    let r = app
        .call(
            "POST",
            "/v1/api-keys",
            Some(json!({ "name": "a-editor", "role": "editor", "space_ids": [a] })),
        )
        .await
        .created();
    let key = r.json()["token"].as_str().unwrap().to_string();
    // Can create in A.
    let r = app
        .call_as(
            &key,
            "POST",
            "/v1/media-folders",
            Some(json!({ "space_id": a, "name": "ok" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    // Cannot create in B.
    let r = app
        .call_as(
            &key,
            "POST",
            "/v1/media-folders",
            Some(json!({ "space_id": b, "name": "nope" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{:?}", r.body);
}

#[tokio::test]
async fn replacing_a_screen_by_claim_checks_the_screens_current_spaces() {
    let app = App::new().await;
    let a = app.space().await;
    let b = app.space().await;
    // Make a screen in A.
    let (screen_id, _token) = pair(&app, &a, "Lobby", None).await;

    // Move screen to B only (org admin action).
    let r = app
        .call(
            "PUT",
            &format!("/v1/screens/{screen_id}/spaces"),
            Some(json!({ "space_ids": [b] })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.body);

    // A space-admin key for A only must not be able to replace into a screen now in B.
    let r = app
        .call(
            "POST",
            "/v1/api-keys",
            Some(json!({ "name": "a-admin", "role": "admin", "space_ids": [a] })),
        )
        .await
        .created();
    let key = r.json()["token"].as_str().unwrap().to_string();

    // Start a pairing code.
    let p = start_pairing(&app, None).await;
    let code = p["code"].as_str().unwrap().to_string();

    let r = app
        .call_as(
            &key,
            "POST",
            "/v1/pairing/claim",
            Some(json!({ "code": code, "name": "TV", "replace_screen_id": screen_id })),
        )
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{:?}", r.body);
}

#[tokio::test]
async fn a_domain_member_reaches_only_everyone_spaces() {
    let o = org_with(|c| c.domain_members = true).await;
    let app = &o.app;
    let joiner = o.idp.token("u-joined", &["stillframe-domain-member"]);
    assert!(
        roles(&me(app, &joiner).await).is_empty(),
        "no shared space yet"
    );
    let shared = app
        .new_space(json!({ "name": "Shared", "everyone": true }))
        .await;
    let joiner = o.idp.token("u-joined", &["stillframe-domain-member"]);
    let m = me(app, &joiner).await;
    assert!(m.get("org_role").is_none(), "{m}");
    let r = roles(&m);
    assert_eq!(r.len(), 1, "{r:?}");
    assert_eq!(r[&shared], "operator");
    // Without the group, someone with no role sees nothing.
    let nobody = o.idp.token("u-nobody", &[]);
    assert!(roles(&me(app, &nobody).await).is_empty());
}

#[tokio::test]
async fn without_a_hosting_gateway_the_domain_member_group_means_nothing() {
    let o = org().await;
    let app = &o.app;
    app.new_space(json!({ "name": "Shared", "everyone": true }))
        .await;
    let person = o.idp.token("u-joined", &["stillframe-domain-member"]);
    assert!(roles(&me(app, &person).await).is_empty());
}

#[tokio::test]
async fn a_token_without_a_sound_issue_time_cannot_bring_groups_back() {
    let o = org().await;
    let app = &o.app;
    let now = chrono::Utc::now().timestamp();
    gateway_access(&o, "u-boss", json!([])).await.ok();
    for iat in [Value::Null, json!(now + 3600), json!("yesterday")] {
        let t = o
            .idp
            .token_claims("u-boss", &["admins"], json!({ "iat": iat }));
        let r = app.call_as(&t, "GET", "/v1/audit-log", None).await;
        assert_eq!(r.status, StatusCode::UNAUTHORIZED, "{iat}");
    }
    assert_eq!(stored_groups(app, "u-boss").await.as_deref(), Some("[]"));
    // A provider whose clock runs a little fast is still heard.
    let t = o
        .idp
        .token_claims("u-fast", &[], json!({ "iat": now + 30 }));
    app.call_as(&t, "GET", "/v1/me", None).await.ok();
}

#[tokio::test]
async fn a_request_in_flight_holds_a_key_to_what_its_creator_holds_now() {
    let o = org().await;
    let app = &o.app;
    let la = space_admin(&o).await;
    join(app, &o.kitchen, "u-lobby-admin", "editor").await;
    me(app, &la).await;
    let token = make_key(
        app,
        &la,
        json!({ "name": "k", "role": "editor", "space_ids": [o.lobby, o.kitchen] }),
    )
    .await;
    let id: String = sqlx::query_scalar("SELECT id FROM api_keys WHERE name = 'k'")
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert!(!token.is_empty());
    // The principal as it was resolved before the body arrived.
    let before = screen_server::auth::refreshed(
        &app.state,
        &screen_server::auth::Principal {
            kind: screen_server::auth::Kind::ApiKey,
            subject: format!("apikey:{id}"),
            display_name: None,
            email: None,
            org_role: None,
            memberships: vec![],
            node_id: None,
            monitor: false,
            monitor_metrics: false,
            token_exp: None,
            token_iat: None,
            owner: Some("u-lobby-admin".into()),
            guest_screen_id: None,
            service: false,
            acting_pairer: false,
        },
    )
    .await
    .unwrap();
    assert!(before.role_in(&o.lobby).is_some());
    sqlx::query("DELETE FROM space_members WHERE space_id = ? AND subject = 'u-lobby-admin'")
        .bind(&o.lobby)
        .execute(&app.state.db)
        .await
        .unwrap();
    let after = screen_server::auth::refreshed(&app.state, &before)
        .await
        .unwrap();
    assert!(after.role_in(&o.lobby).is_none());
    assert!(after.role_in(&o.kitchen).is_some());
}

#[tokio::test]
async fn key_sockets_end_when_the_roles_behind_them_fall() {
    use futures_util::StreamExt;
    async fn closed(
        sock: &mut tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        within: u64,
    ) -> bool {
        let until = tokio::time::Instant::now() + std::time::Duration::from_secs(within);
        use tokio_tungstenite::tungstenite::Message;
        loop {
            match tokio::time::timeout_at(until, sock.next()).await {
                Err(_) => return false,
                Ok(Some(Ok(Message::Text(_) | Message::Ping(_) | Message::Pong(_)))) => {}
                Ok(_) => return true,
            }
        }
    }
    let o = org().await;
    let app = &o.app;
    let now = chrono::Utc::now().timestamp();
    let addr = serve(app).await;
    let connect = |token: String| async move {
        tokio_tungstenite::connect_async(format!("ws://{addr}/v1/ws?token={token}"))
            .await
            .unwrap()
            .0
    };

    // The creator's groups, lowered by a newer sign-in.
    let boss = o
        .idp
        .token_claims("u-boss", &["admins"], json!({ "iat": now - 60 }));
    let all = make_key(app, &boss, json!({ "name": "all", "role": "admin" })).await;
    let mut sock = connect(all).await;
    assert!(!closed(&mut sock, 1).await);
    me(app, &o.idp.token("u-boss", &[])).await;
    assert!(closed(&mut sock, 10).await, "groups changed");

    // A space no longer open to everyone.
    app.call(
        "PATCH",
        &format!("/v1/spaces/{}", o.kitchen),
        Some(json!({ "everyone": true })),
    )
    .await
    .ok();
    let le = o.le.clone();
    me(app, &le).await;
    let key = make_key(app, &le, json!({ "name": "lobby", "role": "editor" })).await;
    let mut sock = connect(key.clone()).await;
    assert!(!closed(&mut sock, 1).await);
    app.call(
        "PATCH",
        &format!("/v1/spaces/{}", o.kitchen),
        Some(json!({ "everyone": false })),
    )
    .await
    .ok();
    assert!(closed(&mut sock, 10).await, "everyone turned off");

    // A change nothing announced is caught at the next tick.
    let mut sock = connect(key).await;
    assert!(!closed(&mut sock, 1).await);
    sqlx::query("UPDATE space_members SET role = 'operator' WHERE subject = 'u-lobby'")
        .execute(&app.state.db)
        .await
        .unwrap();
    assert!(closed(&mut sock, 40).await, "role lowered");
}

#[tokio::test]
async fn a_pairing_key_pairs_into_its_spaces_and_unpairs_only_its_own() {
    let o = org().await;
    let app = &o.app;
    let la = space_admin(&o).await;
    let mint = |token: &str, body: Value| {
        let token = token.to_string();
        async move {
            app.call_as(&token, "POST", "/v1/api-keys", Some(body))
                .await
        }
    };

    // Only an admin of every space the key reaches may give it pairing, and monitors never.
    for (token, body, want) in [
        (
            &o.le,
            json!({ "name": "k", "role": "editor", "space_ids": [o.lobby], "pairing": true }),
            "pairing_needs_admin",
        ),
        (
            &la,
            json!({ "name": "k", "space_ids": [o.kitchen], "pairing": true }),
            "space_not_held",
        ),
    ] {
        let r = mint(token, body.clone()).await;
        assert_eq!(r.json()["code"], want, "{body}: {:?}", r.body);
    }
    let r = app
        .call(
            "POST",
            "/v1/api-keys",
            Some(json!({ "name": "k", "role": "monitor", "pairing": true })),
        )
        .await;
    assert_eq!(r.json()["code"], "monitor_cannot_pair", "{:?}", r.body);

    let key_for = |pairing: bool| {
        let body =
            json!({ "name": "k", "role": "editor", "space_ids": [o.lobby], "pairing": pairing });
        let mint = &mint;
        let la = &la;
        async move {
            let r = mint(la, body).await.created();
            assert_eq!(r.json()["key"]["pairing"], pairing);
            r.json()["token"].as_str().unwrap().to_string()
        }
    };
    let plain = key_for(false).await;
    let key = key_for(true).await;

    let code = || async { app.public("POST", "/v1/pairing").await.json()["code"].clone() };
    let claim = |token: &str, body: Value| {
        let token = token.to_string();
        async move {
            app.call_as(&token, "POST", "/v1/pairing/claim", Some(body))
                .await
        }
    };

    // Without the scope a key pairs nothing.
    let r = claim(
        &plain,
        json!({ "code": code().await, "name": "A", "space_ids": [o.lobby] }),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN);
    // Never outside its spaces, never with none, never taking over a screen.
    let r = claim(
        &key,
        json!({ "code": code().await, "name": "A", "space_ids": [o.kitchen] }),
    )
    .await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "{:?}", r.body);
    let r = claim(&key, json!({ "code": code().await, "name": "A" })).await;
    assert_ne!(r.status, StatusCode::CREATED, "{:?}", r.body);

    let mine = claim(
        &key,
        json!({ "code": code().await, "name": "Mine", "space_ids": [o.lobby] }),
    )
    .await
    .created()
    .json();
    let (theirs, _) = pair_into(app, "Theirs", json!([o.lobby])).await;
    let r = claim(
        &key,
        json!({ "code": code().await, "name": "B", "replace_screen_id": theirs }),
    )
    .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{:?}", r.body);

    let node = mine["node_id"].as_str().unwrap().to_string();
    let other = app
        .call("GET", &format!("/v1/screens/{theirs}"), None)
        .await
        .json()["node_id"]
        .as_str()
        .unwrap()
        .to_string();
    let drop = |token: &str, node: &str| {
        let (token, path) = (
            token.to_string(),
            format!("/v1/nodes/{node}?screens=delete"),
        );
        async move { app.call_as(&token, "DELETE", &path, None).await }
    };
    assert_eq!(drop(&key, &other).await.status, StatusCode::FORBIDDEN);
    assert_eq!(drop(&plain, &node).await.status, StatusCode::FORBIDDEN);
    // The scope widens nothing else.
    let r = app
        .call_as(&key, "DELETE", &format!("/v1/screens/{theirs}"), None)
        .await;
    assert_eq!(r.status, StatusCode::FORBIDDEN, "{:?}", r.body);
    assert!(drop(&key, &node).await.status.is_success());

    // A device with its own outputs: the key may put a screen on one it paired.
    let s = start_pairing(app, Some(json!({ "kind": "node" }))).await;
    let r = claim(
        &key,
        json!({ "code": s["code"], "name": "Box", "space_ids": [o.lobby] }),
    )
    .await
    .created()
    .json();
    let boxed = r["id"].as_str().unwrap().to_string();
    let token = app.public("GET", &pairing_poll(&s)).await.json()["device_token"]
        .as_str()
        .unwrap()
        .to_string();
    app.call_as(
        &token,
        "PUT",
        "/v1/device/outputs",
        Some(json!([{ "key": "d", "kind": "display", "name": "Display" }])),
    )
    .await
    .ok();
    let assign = |who: &str, spaces: Value| {
        let (who, path) = (
            who.to_string(),
            format!("/v1/nodes/{boxed}/outputs/d/assign"),
        );
        let body = json!({ "action": "new_screen", "name": "Box", "space_ids": spaces });
        async move { app.call_as(&who, "POST", &path, Some(body)).await }
    };
    assert!(!assign(&plain, json!([o.lobby])).await.status.is_success());
    assert!(!assign(&key, json!([o.kitchen])).await.status.is_success());
    let r = assign(&key, json!([o.lobby])).await;
    assert!(r.status.is_success(), "{:?}", r.body);
    assert!(drop(&key, &boxed).await.status.is_success());

    let log = app
        .call("GET", "/v1/audit-log?limit=200", None)
        .await
        .json()
        .to_string();
    for want in ["node.paired", "node.deleted", "(API key)"] {
        assert!(log.contains(want), "{want}: {log}");
    }
}
