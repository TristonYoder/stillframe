//! Guest links and what a guest may see.

mod common;
use common::*;

#[tokio::test]
async fn manifest_reports_guest_remote_enabled_and_etag_tracks_it() {
    let app = App::new().await;
    let g = app.space().await;
    let (_screen_id, token) = pair(&app, &g, "Lobby", None).await;

    // Default. Org off.
    let r = app
        .call_as(&token, "GET", "/v1/device/manifest", None)
        .await
        .ok();
    let etag_off = r.headers[header::ETAG].to_str().unwrap().to_string();
    let m = r.json();
    assert_eq!(m["guest_remote_enabled"], false);

    // ETag stable while nothing changed.
    let _r = app
        .send(
            "GET",
            "/v1/device/manifest",
            Some(&token),
            &[("if-none-match", &etag_off)],
            Body::empty(),
            false,
        )
        .await
        .expect(StatusCode::NOT_MODIFIED);

    // Org on. Manifest true. ETag changes.
    let _r = app
        .call(
            "PATCH",
            "/v1/settings",
            Some(json!({ "guest_remote_enabled": true })),
        )
        .await
        .ok();
    let r = app
        .send(
            "GET",
            "/v1/device/manifest",
            Some(&token),
            &[("if-none-match", &etag_off)],
            Body::empty(),
            false,
        )
        .await
        .ok();
    let etag_org_on = r.headers[header::ETAG].to_str().unwrap().to_string();
    assert_ne!(etag_org_on, etag_off);
    assert_eq!(r.json()["guest_remote_enabled"], true);

    // Space false beats org true.
    let _r = app
        .call(
            "PATCH",
            &format!("/v1/spaces/{g}"),
            Some(json!({ "guest_remote_enabled": false })),
        )
        .await
        .ok();
    let r = app
        .send(
            "GET",
            "/v1/device/manifest",
            Some(&token),
            &[("if-none-match", &etag_org_on)],
            Body::empty(),
            false,
        )
        .await
        .ok();
    let etag_space_off = r.headers[header::ETAG].to_str().unwrap().to_string();
    assert_ne!(etag_space_off, etag_org_on);
    assert_eq!(r.json()["guest_remote_enabled"], false);

    // Space true beats org false.
    let _r = app
        .call(
            "PATCH",
            "/v1/settings",
            Some(json!({ "guest_remote_enabled": false })),
        )
        .await
        .ok();
    let _r = app
        .call(
            "PATCH",
            &format!("/v1/spaces/{g}"),
            Some(json!({ "guest_remote_enabled": true })),
        )
        .await
        .ok();
    let r = app
        .call_as(&token, "GET", "/v1/device/manifest", None)
        .await
        .ok();
    let etag_space_on = r.headers[header::ETAG].to_str().unwrap().to_string();
    assert_ne!(etag_space_on, etag_space_off);
    assert_eq!(r.json()["guest_remote_enabled"], true);
}

#[tokio::test]
async fn guest_link_lifecycle_and_scope() {
    let app = App::new().await;
    let g = app.space().await;
    let (screen_a, device_a) = pair(&app, &g, "Hall", None).await;
    let (screen_b, _device_b) = pair(&app, &g, "Lobby", None).await;

    // Requests are refused when org guest remote is disabled.
    let r = app
        .call_as(
            &device_a,
            "POST",
            &format!("/v1/device/screens/{screen_a}/guest-link"),
            Some(json!({})),
        )
        .await
        .forbidden();
    assert_eq!(r.json()["code"], "guest_remote_disabled");

    // Org remote is enabled, and a device token mints a link.
    let _r = app
        .call(
            "PATCH",
            "/v1/settings",
            Some(json!({ "guest_remote_enabled": true, "guest_remote_duration_minutes": 60 })),
        )
        .await
        .ok();
    let created = app
        .call_as(
            &device_a,
            "POST",
            &format!("/v1/device/screens/{screen_a}/guest-link"),
            Some(json!({})),
        )
        .await
        .created()
        .json();
    let link_id = created["id"].as_str().unwrap().to_string();
    let guest_token = created["token"].as_str().unwrap().to_string();
    assert_eq!(created["screen_id"], screen_a);
    assert!(created["expires_at"].as_str().is_some());
    assert!(guest_token.starts_with("sgr_"));

    // Token stored as hash. Plaintext token not stored.
    let hash = screen_server::util::sha256_hex(guest_token.as_bytes());
    let row: Option<(String, String)> =
        sqlx::query_as("SELECT id, token_hash FROM guest_links WHERE id = ?")
            .bind(&link_id)
            .fetch_optional(&app.state.db)
            .await
            .unwrap();
    let (db_id, db_hash) = row.expect("link row");
    assert_eq!(db_id, link_id);
    assert_eq!(db_hash, hash);
    assert_ne!(db_hash, guest_token);

    // Creation writes an activity event.
    let events = app
        .call("GET", &format!("/v1/screens/{screen_a}/events"), None)
        .await
        .json();
    let created_ev = events
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["kind"] == "guest_link_created")
        .expect("guest_link_created event");
    assert_eq!(created_ev["detail"]["guest_link_id"], link_id);

    // Studio screen editor or admin can list link.
    let list = app
        .get(&format!("/v1/screens/{screen_a}/guest-links"))
        .await
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["id"], link_id);
    assert_eq!(list[0]["screen_id"], screen_a);
    assert_eq!(list[0]["status"], "active");
    assert!(list[0].get("token").is_none());
    assert!(list[0].get("token_hash").is_none());

    // MARK: Allowed guest endpoints
    let r = app
        .call_as(
            &guest_token,
            "GET",
            &format!("/v1/device/manifest?screen_id={screen_a}"),
            None,
        )
        .await
        .ok();
    assert_eq!(r.json()["screen_id"], screen_a);

    let _r = app
        .call_as(
            &guest_token,
            "GET",
            &format!("/v1/device/playlists?screen_id={screen_a}"),
            None,
        )
        .await
        .ok();

    let r = app
        .call_as(
            &guest_token,
            "GET",
            &format!("/v1/device/screens/{screen_a}/status"),
            None,
        )
        .await
        .ok();
    assert_eq!(r.json()["screen_id"], screen_a);

    // Command passes auth. Screen offline in test.
    let r = app
        .call_as(
            &guest_token,
            "POST",
            &format!("/v1/device/screens/{screen_a}/command"),
            Some(json!({ "name": "reload" })),
        )
        .await
        .conflict();
    assert_eq!(r.json()["code"], "screen_offline");

    // A guest never chooses what plays, not even on its own screen: no playlist, no blank.
    let pl = app
        .call(
            "POST",
            "/v1/playlists",
            Some(json!({ "space_id": g, "name": "P", "items": [] })),
        )
        .await
        .created()
        .id();
    for choice in [json!(pl), Value::Null] {
        let r = app
            .call_as(
                &guest_token,
                "PUT",
                "/v1/device/playlist",
                Some(json!({ "screen_id": screen_a, "playlist_id": choice })),
            )
            .await
            .forbidden();
        assert_eq!(r.json()["reason"], "guest_not_allowed");
    }
    let screen = app.get(&format!("/v1/screens/{screen_a}")).await;
    assert_eq!(screen["fallback_playlist_id"], Value::Null, "{screen}");
    assert_eq!(screen["override"], Value::Null, "{screen}");

    // Guest extends own link.
    let extended = app
        .call_as(
            &guest_token,
            "POST",
            "/v1/guest-link/extend",
            Some(json!({})),
        )
        .await
        .ok()
        .json();
    assert_eq!(extended["id"], link_id);
    assert_eq!(extended["screen_id"], screen_a);
    let new_expires = extended["expires_at"].as_str().unwrap().to_string();
    assert!(new_expires.as_str() > created["expires_at"].as_str().unwrap());
    // `expires_at` updated in database.
    let db_expires: (String,) = sqlx::query_as("SELECT expires_at FROM guest_links WHERE id = ?")
        .bind(&link_id)
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert_eq!(db_expires.0, new_expires);
    let events = app
        .call("GET", &format!("/v1/screens/{screen_a}/events"), None)
        .await
        .json();
    assert!(events
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["kind"] == "guest_link_extended" && e["detail"]["guest_link_id"] == link_id));

    // MARK: Refused other screens
    let other_screen_status = app
        .call_as(
            &guest_token,
            "GET",
            &format!("/v1/device/screens/{screen_b}/status"),
            None,
        )
        .await;
    assert_eq!(
        other_screen_status.status,
        StatusCode::NOT_FOUND,
        "{:?}",
        other_screen_status.body
    );
    let _r = app
        .call_as(
            &guest_token,
            "POST",
            &format!("/v1/device/screens/{screen_b}/command"),
            Some(json!({"name":"reload"})),
        )
        .await
        .forbidden();
    let _r = app
        .call_as(
            &guest_token,
            "GET",
            &format!("/v1/device/manifest?screen_id={screen_b}"),
            None,
        )
        .await
        .not_found();
    let _r = app
        .call_as(
            &guest_token,
            "GET",
            &format!("/v1/device/playlists?screen_id={screen_b}"),
            None,
        )
        .await
        .not_found();
    let _r = app
        .call_as(
            &guest_token,
            "PUT",
            "/v1/device/playlist",
            Some(json!({"screen_id": screen_b, "playlist_id": pl})),
        )
        .await
        .forbidden();

    // MARK: Refused non-guest endpoints
    // Device endpoints can't use guest scope.
    let _r = app
        .call_as(&guest_token, "GET", "/v1/device/node", None)
        .await
        .forbidden();
    let _r = app
        .call_as(&guest_token, "PUT", "/v1/device/outputs", Some(json!([])))
        .await
        .forbidden();
    let _r = app.call_as(&guest_token, "PUT", "/v1/device/capabilities", Some(json!({"platform":"macos","jobs":["program","control","confidence","mirror"],"max_virtual_outputs":0}))).await.forbidden();
    let _r = app
        .call_as(
            &guest_token,
            "POST",
            "/v1/device/screens",
            Some(json!({"output_key":"x","name":"X"})),
        )
        .await
        .forbidden();
    let _r = app
        .call_as(&guest_token, "GET", "/v1/device/assignments", None)
        .await
        .forbidden();
    let _r = app
        .call_as(
            &guest_token,
            "PUT",
            "/v1/device/assignments",
            Some(json!({"base_version":0,"assignments":[]})),
        )
        .await
        .forbidden();
    let _r = app
        .call_as(
            &guest_token,
            "PUT",
            "/v1/device/mode",
            Some(json!({"mode":"player"})),
        )
        .await
        .forbidden();
    let _r = app
        .call_as(&guest_token, "DELETE", "/v1/device", None)
        .await
        .forbidden();
    let _r = app
        .call_as(
            &guest_token,
            "POST",
            &format!("/v1/device/screens/{screen_a}/guest-link"),
            Some(json!({})),
        )
        .await
        .forbidden();

    // Studio, admin, user endpoints.
    let _r = app
        .call_as(&guest_token, "GET", "/v1/screens", None)
        .await
        .forbidden_or_not_found();
    let _r = app
        .call_as(
            &guest_token,
            "GET",
            &format!("/v1/screens/{screen_a}"),
            None,
        )
        .await
        .forbidden_or_not_found();
    let _r = app
        .call_as(
            &guest_token,
            "GET",
            &format!("/v1/screens/{screen_b}"),
            None,
        )
        .await
        .forbidden_or_not_found();
    let _r = app
        .call_as(&guest_token, "GET", "/v1/spaces", None)
        .await
        .forbidden_or_not_found();
    let _r = app
        .call_as(&guest_token, "GET", "/v1/nodes", None)
        .await
        .forbidden_or_not_found();
    let _r = app
        .call_as(&guest_token, "GET", "/v1/settings", None)
        .await
        .forbidden_or_not_found();
    let _r = app
        .call_as(&guest_token, "GET", "/v1/me", None)
        .await
        .forbidden_or_not_found();
    let _r = app
        .call_as(&guest_token, "GET", "/v1/playlists", None)
        .await
        .forbidden_or_not_found();
    let _r = app
        .call_as(&guest_token, "GET", "/v1/media", None)
        .await
        .forbidden_or_not_found();
    let _r = app
        .call_as(&guest_token, "GET", "/v1/schedule", None)
        .await
        .forbidden_or_not_found();
    let _r = app
        .call_as(&guest_token, "GET", "/v1/api-keys", None)
        .await
        .forbidden_or_not_found();
    let _r = app
        .call_as(&guest_token, "GET", "/v1/audit-log", None)
        .await
        .forbidden_or_not_found();
    let r = app
        .call_as(
            &guest_token,
            "POST",
            &format!("/v1/screens/{screen_a}/guest-links"),
            Some(json!({})),
        )
        .await;
    // No POST route. Request still refused. 405, 404, 403.
    assert!(
        r.status == StatusCode::METHOD_NOT_ALLOWED
            || r.status == StatusCode::NOT_FOUND
            || r.status == StatusCode::FORBIDDEN,
        "{:?}",
        r.body
    );
    let _r = app
        .call_as(
            &guest_token,
            "GET",
            &format!("/v1/screens/{screen_a}/guest-links"),
            None,
        )
        .await
        .forbidden_or_not_found();

    // Other authenticated routes reject guests.
    // Public routes read no principal. No leak.
    for (method, path, body) in [
        (
            "PATCH",
            "/v1/me".to_string(),
            Some(json!({ "name": "Guest" })),
        ),
        ("GET", "/v1/me/organizations".to_string(), None),
        (
            "POST",
            "/v1/organizations".to_string(),
            Some(json!({ "name": "X" })),
        ),
        ("POST", "/v1/invites/x/accept".to_string(), None),
        ("GET", "/v1/media-folders".to_string(), None),
        ("GET", "/v1/playlist-folders".to_string(), None),
        ("GET", "/v1/screen-groups".to_string(), None),
        ("GET", "/v1/floor-plans".to_string(), None),
        ("GET", "/v1/notices".to_string(), None),
        ("GET", format!("/v1/spaces/{g}/members"), None),
        ("GET", format!("/v1/spaces/{g}/invites"), None),
        (
            "POST",
            "/v1/blobs/uploads".to_string(),
            Some(json!({ "sha256": "0".repeat(64), "size": 1 })),
        ),
        ("GET", "/v1/nodes/x/outputs".to_string(), None),
        ("GET", format!("/v1/screens/{screen_a}/events"), None),
        (
            "POST",
            "/v1/screens/commands".to_string(),
            Some(json!({ "screen_ids": [screen_a], "command": { "name": "reload" } })),
        ),
        ("GET", "/v1/schedule/timeline".to_string(), None),
        ("GET", "/v1/device/node".to_string(), None),
    ] {
        let is_json = body.is_some();
        let r = app
            .send(
                method,
                &path,
                Some(&guest_token),
                &[],
                body.map(|b| Body::from(b.to_string()))
                    .unwrap_or_else(Body::empty),
                is_json,
            )
            .await;
        assert_eq!(
            r.status,
            StatusCode::FORBIDDEN,
            "{method} {path}: {:?}",
            r.body
        );
        assert_eq!(r.json()["reason"], "guest_not_allowed", "{method} {path}");
    }

    // The socket upgrade passes the guest check; what it carries is tested below.
    let upgrade = [
        ("connection", "Upgrade"),
        ("upgrade", "websocket"),
        ("sec-websocket-version", "13"),
        ("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ=="),
    ];
    for token in [&guest_token, &app.token] {
        let _r = app
            .send("GET", "/v1/ws", Some(token), &upgrade, Body::empty(), false)
            .await
            .expect(StatusCode::UPGRADE_REQUIRED);
    }

    // Guest revokes own link.
    let _r = app
        .call_as(&guest_token, "DELETE", "/v1/guest-link", None)
        .await
        .no_content();
    // `revoked_at` set in database.
    let revoked: (Option<String>,) =
        sqlx::query_as("SELECT revoked_at FROM guest_links WHERE id = ?")
            .bind(&link_id)
            .fetch_one(&app.state.db)
            .await
            .unwrap();
    assert!(revoked.0.is_some());
    let events = app
        .call("GET", &format!("/v1/screens/{screen_a}/events"), None)
        .await
        .json();
    assert!(events
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e["kind"] == "guest_link_revoked" && e["detail"]["guest_link_id"] == link_id));

    // Revoked token is refused.
    let _r = app
        .call_as(
            &guest_token,
            "GET",
            &format!("/v1/device/screens/{screen_a}/status"),
            None,
        )
        .await
        .unauthorized();
}

#[tokio::test]
async fn guest_link_host_revoke_and_expiry() {
    let app = App::new().await;
    let g = app.space().await;
    let (screen_a, device_a) = pair(&app, &g, "Hall", None).await;

    // Enable guest remote.
    let _r = app
        .call(
            "PATCH",
            "/v1/settings",
            Some(json!({ "guest_remote_enabled": true, "guest_remote_duration_minutes": 60 })),
        )
        .await
        .ok();

    // Mint two links. One for host revoke. One for expiry.
    let host_revoke = app
        .call_as(
            &device_a,
            "POST",
            &format!("/v1/device/screens/{screen_a}/guest-link"),
            Some(json!({})),
        )
        .await
        .created()
        .json();
    let host_link_id = host_revoke["id"].as_str().unwrap().to_string();
    let host_token = host_revoke["token"].as_str().unwrap().to_string();

    let expiring = app
        .call_as(
            &device_a,
            "POST",
            &format!("/v1/device/screens/{screen_a}/guest-link"),
            Some(json!({})),
        )
        .await
        .created()
        .json();
    let expiring_id = expiring["id"].as_str().unwrap().to_string();
    let expiring_token = expiring["token"].as_str().unwrap().to_string();

    // Host screen editor or admin revokes link.
    let _r = app
        .call(
            "DELETE",
            &format!("/v1/screens/{screen_a}/guest-links/{host_link_id}"),
            None,
        )
        .await
        .no_content();
    let row: (Option<String>,) = sqlx::query_as("SELECT revoked_at FROM guest_links WHERE id = ?")
        .bind(&host_link_id)
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert!(row.0.is_some(), "revoked_at set in DB");
    // Revoked token is refused.
    let _r = app
        .call_as(
            &host_token,
            "GET",
            &format!("/v1/device/screens/{screen_a}/status"),
            None,
        )
        .await
        .unauthorized();
    // Revocation writes activity event.
    let events = app
        .call("GET", &format!("/v1/screens/{screen_a}/events"), None)
        .await
        .json();
    assert!(events.as_array().unwrap().iter().any(|e| {
        e["kind"] == "guest_link_revoked" && e["detail"]["guest_link_id"] == host_link_id
    }));

    // Expired link refused.
    let past = "2000-01-01T00:00:00.000Z";
    sqlx::query("UPDATE guest_links SET expires_at = ? WHERE id = ?")
        .bind(past)
        .bind(&expiring_id)
        .execute(&app.state.db)
        .await
        .unwrap();
    let _r = app
        .call_as(
            &expiring_token,
            "GET",
            &format!("/v1/device/screens/{screen_a}/status"),
            None,
        )
        .await
        .unauthorized();
    // Extend rejects expired link.
    let _r = app
        .call_as(
            &expiring_token,
            "POST",
            "/v1/guest-link/extend",
            Some(json!({})),
        )
        .await
        .unauthorized();

    // List shows statuses.
    let list = app
        .get(&format!("/v1/screens/{screen_a}/guest-links"))
        .await
        .as_array()
        .unwrap()
        .clone();
    let revoked = list.iter().find(|l| l["id"] == host_link_id).unwrap();
    assert_eq!(revoked["status"], "revoked");
    let expired = list.iter().find(|l| l["id"] == expiring_id).unwrap();
    assert_eq!(expired["status"], "expired");
}

#[tokio::test]
async fn guest_link_endpoints_require_auth() {
    let app = App::new().await;
    let g = app.space().await;
    let (screen_a, device_a) = pair(&app, &g, "Hall", None).await;
    let (_screen_b, device_b) = pair(&app, &g, "Lobby", None).await;

    // Enable guest remote. Mint link.
    app.call(
        "PATCH",
        "/v1/settings",
        Some(json!({ "guest_remote_enabled": true })),
    )
    .await;
    let r = app
        .call_as(
            &device_a,
            "POST",
            &format!("/v1/device/screens/{screen_a}/guest-link"),
            Some(json!({})),
        )
        .await
        .created();
    let link_id = r.id();
    let guest_token = r.json()["token"].as_str().unwrap().to_string();

    // Unauthenticated refused.
    for (method, path, body) in [
        (
            "POST",
            format!("/v1/device/screens/{screen_a}/guest-link"),
            Some(json!({})),
        ),
        ("GET", format!("/v1/screens/{screen_a}/guest-links"), None),
        (
            "DELETE",
            format!("/v1/screens/{screen_a}/guest-links/{link_id}"),
            None,
        ),
        ("POST", "/v1/guest-link/extend".to_string(), Some(json!({}))),
        ("DELETE", "/v1/guest-link".to_string(), None),
    ] {
        let r = app
            .send(
                method,
                &path,
                None,
                &[],
                body.map(|b| Body::from(serde_json::to_vec(&b).unwrap()))
                    .unwrap_or_else(Body::empty),
                false,
            )
            .await;
        assert_eq!(
            r.status,
            StatusCode::UNAUTHORIZED,
            "{method} {path}: {:?}",
            r.body
        );
    }

    // Device can't mint link for screen it doesn't own.
    let _r = app
        .call_as(
            &device_b,
            "POST",
            &format!("/v1/device/screens/{screen_a}/guest-link"),
            Some(json!({})),
        )
        .await
        .not_found();

    // Non-guest can't use guest-self endpoints.
    let _r = app
        .call("POST", "/v1/guest-link/extend", Some(json!({})))
        .await
        .forbidden();
    let _r = app.call("DELETE", "/v1/guest-link", None).await.forbidden();

    // Minted link still works. Refusals cause no side effects.
    let _r = app
        .call_as(
            &guest_token,
            "GET",
            &format!("/v1/device/screens/{screen_a}/status"),
            None,
        )
        .await
        .ok();
}

#[tokio::test]
async fn space_guest_remote_overrides_via_api() {
    let o = org().await;
    let app = &o.app;
    let la = space_admin(&o).await;
    let path = format!("/v1/spaces/{}", o.lobby);

    // Org admin sees override fields. Null by default.
    let body = app.get(&path).await;
    assert!(body.get("guest_remote_enabled").is_some());
    assert!(body["guest_remote_enabled"].is_null());
    assert!(body["guest_remote_duration_minutes"].is_null());

    // Space admin can see. Editor/operator can't.
    assert!(app
        .get_as(&la, &path)
        .await
        .get("guest_remote_enabled")
        .is_some());
    for token in [&o.le, &o.lo] {
        let r = app.call_as(token, "GET", &path, None).await.ok();
        assert!(
            r.json().get("guest_remote_enabled").is_none(),
            "{:?}",
            r.body
        );
        assert!(r.json().get("guest_remote_duration_minutes").is_none());
    }

    // Space admin sets overrides.
    let body = app
        .call_as(
            &la,
            "PATCH",
            &path,
            Some(json!({ "guest_remote_enabled": true, "guest_remote_duration_minutes": 120 })),
        )
        .await
        .ok()
        .json();
    assert_eq!(body["guest_remote_enabled"], true);
    assert_eq!(body["guest_remote_duration_minutes"], 120);

    // Overrides written to database.
    let row: (Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT guest_remote_enabled, guest_remote_duration_minutes FROM spaces WHERE id = ?",
    )
    .bind(&o.lobby)
    .fetch_one(&app.state.db)
    .await
    .unwrap();
    assert_eq!(row.0, Some(1));
    assert_eq!(row.1, Some(120));

    // Space or org admin can read.
    for token in [&la, &app.token] {
        let r = app.call_as(token, "GET", &path, None).await.ok();
        assert_eq!(r.json()["guest_remote_enabled"], true);
        assert_eq!(r.json()["guest_remote_duration_minutes"], 120);
    }

    // Editor/operator can't set.
    for token in [&o.le, &o.lo] {
        let r = app
            .call_as(
                token,
                "PATCH",
                &path,
                Some(json!({ "guest_remote_enabled": false })),
            )
            .await
            .forbidden();
        assert_eq!(r.json()["code"], "forbidden");
        assert_eq!(r.json()["reason"], "space_admin_required");
    }
    // Fields unchanged. Space admin.
    let row: (Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT guest_remote_enabled, guest_remote_duration_minutes FROM spaces WHERE id = ?",
    )
    .bind(&o.lobby)
    .fetch_one(&app.state.db)
    .await
    .unwrap();
    assert_eq!(row, (Some(1), Some(120)));

    // Space admin can't make other changes.
    let r = app
        .call_as(
            &la,
            "PATCH",
            &path,
            Some(json!({ "name": "Renamed", "guest_remote_enabled": true })),
        )
        .await
        .forbidden();
    assert_eq!(r.json()["code"], "forbidden");
    assert_eq!(r.json()["reason"], "admin_required");

    // Clear overrides with null.
    let r = app
        .call_as(
            &la,
            "PATCH",
            &path,
            Some(json!({ "guest_remote_enabled": null, "guest_remote_duration_minutes": null })),
        )
        .await
        .ok();
    assert!(r.json()["guest_remote_enabled"].is_null());
    assert!(r.json()["guest_remote_duration_minutes"].is_null());
    let row: (Option<i64>, Option<i64>) = sqlx::query_as(
        "SELECT guest_remote_enabled, guest_remote_duration_minutes FROM spaces WHERE id = ?",
    )
    .bind(&o.lobby)
    .fetch_one(&app.state.db)
    .await
    .unwrap();
    assert_eq!(row, (None, None));

    // Duration out of range.
    let r = app
        .call_as(
            &la,
            "PATCH",
            &path,
            Some(json!({ "guest_remote_duration_minutes": 1 })),
        )
        .await
        .unprocessable();
    assert_eq!(r.json()["code"], "invalid_duration");

    // Override controls guest-link minting.
    let (screen, device) = pair_into(app, "Lobby TV", json!([o.lobby])).await;
    let mint = |token: &str| {
        let path = format!("/v1/device/screens/{screen}/guest-link");
        let token = token.to_string();
        async move { app.call_as(&token, "POST", &path, Some(json!({}))).await }
    };
    // Org disabled but space enabled. Link allowed.
    app.call(
        "PATCH",
        "/v1/settings",
        Some(json!({ "guest_remote_enabled": false })),
    )
    .await;
    let _r = app
        .call_as(
            &la,
            "PATCH",
            &path,
            Some(json!({ "guest_remote_enabled": true })),
        )
        .await
        .ok();
    assert!(mint(&device).await.created().json()["token"]
        .as_str()
        .unwrap()
        .starts_with("sgr_"));

    // Org enabled but space disabled. Link refused.
    app.call(
        "PATCH",
        "/v1/settings",
        Some(json!({ "guest_remote_enabled": true })),
    )
    .await;
    let _r = app
        .call_as(
            &la,
            "PATCH",
            &path,
            Some(json!({ "guest_remote_enabled": false })),
        )
        .await
        .ok();
    assert_eq!(
        mint(&device).await.forbidden().json()["code"],
        "guest_remote_disabled"
    );

    // Unauthenticated refused.
    let _r = app
        .send(
            "PATCH",
            &path,
            None,
            &[],
            Body::from(serde_json::to_vec(&json!({ "guest_remote_enabled": true })).unwrap()),
            false,
        )
        .await
        .unauthorized();
}

#[tokio::test]
async fn guest_links_honour_the_switch_lifetime_and_device() {
    let app = App::new().await;
    let g = app.space().await;
    let (screen, device) = pair(&app, &g, "Hall", None).await;
    app.call(
        "PATCH",
        "/v1/settings",
        Some(json!({ "guest_remote_enabled": true, "guest_remote_duration_minutes": 60 })),
    )
    .await
    .ok();
    let mint_url = format!("/v1/device/screens/{screen}/guest-link");
    let mint = || app.call_as(&device, "POST", &mint_url, Some(json!({})));
    let link = mint().await.created().json();
    let guest = link["token"].as_str().unwrap().to_string();
    let link_id = link["id"].as_str().unwrap().to_string();
    let status = format!("/v1/device/screens/{screen}/status");
    app.call_as(&guest, "GET", &status, None).await.ok();

    // Turning guest remote off stops the link and its extension.
    app.call(
        "PATCH",
        "/v1/settings",
        Some(json!({ "guest_remote_enabled": false })),
    )
    .await
    .ok();
    app.call_as(&guest, "GET", &status, None)
        .await
        .unauthorized();
    app.call_as(&guest, "POST", "/v1/guest-link/extend", Some(json!({})))
        .await
        .unauthorized();
    app.call(
        "PATCH",
        "/v1/settings",
        Some(json!({ "guest_remote_enabled": true })),
    )
    .await
    .ok();
    app.call_as(&guest, "GET", &status, None).await.ok();

    // Extending never goes past 30 days from when the link was made.
    let made = (chrono::Utc::now() - chrono::Duration::days(30) + chrono::Duration::minutes(10))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    sqlx::query("UPDATE guest_links SET created_at = ? WHERE id = ?")
        .bind(&made)
        .bind(&link_id)
        .execute(&app.state.db)
        .await
        .unwrap();
    let extended = app
        .call_as(&guest, "POST", "/v1/guest-link/extend", Some(json!({})))
        .await
        .ok()
        .json();
    let end = chrono::DateTime::parse_from_rfc3339(&made).unwrap() + chrono::Duration::days(30);
    let got =
        chrono::DateTime::parse_from_rfc3339(extended["expires_at"].as_str().unwrap()).unwrap();
    assert!(got <= end, "{got} after {end}");
    let old = (chrono::Utc::now() - chrono::Duration::days(31))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    sqlx::query("UPDATE guest_links SET created_at = ? WHERE id = ?")
        .bind(&old)
        .bind(&link_id)
        .execute(&app.state.db)
        .await
        .unwrap();
    app.call_as(&guest, "GET", &status, None)
        .await
        .unauthorized();

    // Unpairing the device revokes the links it made.
    let second = mint().await.created().json()["token"]
        .as_str()
        .unwrap()
        .to_string();
    app.call_as(&second, "GET", &status, None).await.ok();
    let node: String = sqlx::query_scalar("SELECT node_id FROM screens WHERE id = ?")
        .bind(&screen)
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    app.call("DELETE", &format!("/v1/nodes/{node}"), None)
        .await
        .no_content();
    app.call_as(&second, "GET", &status, None)
        .await
        .unauthorized();
}

#[tokio::test]
async fn a_confidence_device_cannot_mint_guest_links() {
    let app = App::new().await;
    let g = app.space().await;
    let (_p, _pt, screen) = player(&app, &g, "Mini").await;
    let (node, token) = pair_mode(&app, &g, "iPad", "controller").await;
    outputs(&app, &token).await;
    app.call(
        "PATCH",
        "/v1/settings",
        Some(json!({ "guest_remote_enabled": true })),
    )
    .await
    .ok();
    put_n(
        &app,
        &node,
        0,
        json!([{ "output_key": "b", "job": "confidence", "screen_id": screen }]),
    )
    .await
    .ok();
    let mint_url = format!("/v1/device/screens/{screen}/guest-link");
    let mint = || app.call_as(&token, "POST", &mint_url, Some(json!({})));
    assert_eq!(
        mint().await.forbidden().json()["reason"],
        "screen_not_controlled"
    );
    put_n(
        &app,
        &node,
        1,
        json!([{ "output_key": "a", "job": "control", "screen_id": screen }]),
    )
    .await
    .ok();
    mint().await.created();
}

#[tokio::test]
async fn guest_links_stop_when_their_device_no_longer_plays_or_controls_the_screen() {
    let app = &App::new().await;
    let g = app.space().await;
    app.call(
        "PATCH",
        "/v1/settings",
        Some(json!({ "guest_remote_enabled": true })),
    )
    .await
    .ok();
    let mint = |device: &str, screen: &str| {
        let device = device.to_string();
        let url = format!("/v1/device/screens/{screen}/guest-link");
        async move {
            app.call_as(&device, "POST", &url, Some(json!({})))
                .await
                .created()
                .json()["token"]
                .as_str()
                .unwrap()
                .to_string()
        }
    };
    let works = |guest: &str| {
        let guest = guest.to_string();
        async move {
            app.call_as(&guest, "GET", "/v1/device/manifest", None)
                .await
                .status
        }
    };
    let (player_node, player_token, screen) = player(app, &g, "Hall").await;
    let (remote, remote_token) = pair_mode(app, &g, "iPad", "controller").await;
    outputs(app, &remote_token).await;
    put_n(
        app,
        &remote,
        0,
        json!([{ "output_key": "a", "job": "control", "screen_id": screen }]),
    )
    .await
    .ok();
    let from_player = mint(&player_token, &screen).await;
    let from_remote = mint(&remote_token, &screen).await;
    assert_eq!(works(&from_player).await, StatusCode::OK);
    assert_eq!(works(&from_remote).await, StatusCode::OK);

    // The controller is lowered to a confidence monitor: its guest's link stops.
    put_n(
        app,
        &remote,
        node_version(app, &remote).await,
        json!([{ "output_key": "a", "job": "confidence", "screen_id": screen }]),
    )
    .await
    .ok();
    assert_eq!(works(&from_remote).await, StatusCode::UNAUTHORIZED);
    assert_eq!(works(&from_player).await, StatusCode::OK);

    // The player stops playing the screen: its guest's link stops too.
    put_n(
        app,
        &player_node,
        node_version(app, &player_node).await,
        json!([{ "output_key": "a", "job": "off" }]),
    )
    .await
    .ok();
    let r = app
        .call_as(&from_player, "GET", "/v1/device/manifest", None)
        .await
        .unauthorized();
    assert_eq!(r.json()["reason"], "screen_not_controlled");
}

#[tokio::test]
async fn the_guest_manifest_leaves_out_who_made_things_and_file_origins() {
    let app = App::new().await;
    let g = app.space().await;
    let (media, _) = app.media(&g, "image", "image/png", b"slide").await;
    sqlx::query("UPDATE media SET source_filename = 'holiday-final-v3.key'")
        .execute(&app.state.db)
        .await
        .unwrap();
    let pl = app
        .playlist(
            &app.token,
            &g,
            "Show",
            json!([{ "kind": "image", "media_id": media }]),
        )
        .await;
    let (screen, device) = pair(&app, &g, "Hall", Some(&pl)).await;
    app.call(
        "PATCH",
        "/v1/settings",
        Some(json!({ "guest_remote_enabled": true })),
    )
    .await
    .ok();
    let guest = app
        .call_as(
            &device,
            "POST",
            &format!("/v1/device/screens/{screen}/guest-link"),
            Some(json!({})),
        )
        .await
        .created()
        .json()["token"]
        .as_str()
        .unwrap()
        .to_string();
    let seen = app.get_as(&device, "/v1/device/manifest").await;
    assert_eq!(seen["media"][0]["source_filename"], "holiday-final-v3.key");
    assert!(seen["media"][0]["created_by"].is_string());
    assert!(seen["playlists"][0]["updated_by"].is_string());
    let m = app.get_as(&guest, "/v1/device/manifest").await;
    assert_eq!(m["media"][0]["id"], media, "{m}");
    assert_eq!(m["media"][0]["source_filename"], Value::Null);
    assert_eq!(m["media"][0]["created_by"], Value::Null);
    assert!(m["playlists"][0].get("updated_by").is_none());
    assert!(m["playlist"].get("updated_by").is_none());
}

#[tokio::test]
async fn a_guest_s_choice_ends_with_their_link() {
    let app = App::new().await;
    let g = app.space().await;
    let (media, _) = app.media(&g, "image", "image/png", b"slide").await;
    let pl = app
        .playlist(
            &app.token,
            &g,
            "Show",
            json!([{ "kind": "image", "media_id": media }]),
        )
        .await;
    let (screen, device) = pair(&app, &g, "Hall", Some(&pl)).await;
    app.call(
        "PATCH",
        "/v1/settings",
        Some(json!({ "guest_remote_enabled": true })),
    )
    .await
    .ok();
    let link = || async {
        let v = app
            .call_as(
                &device,
                "POST",
                &format!("/v1/device/screens/{screen}/guest-link"),
                Some(json!({})),
            )
            .await
            .created()
            .json();
        (
            v["id"].as_str().unwrap().to_string(),
            v["token"].as_str().unwrap().to_string(),
        )
    };
    // Guests can no longer set one; a choice made before an upgrade is written directly.
    let blank = |id: String| {
        let screen = screen.clone();
        let app = &app;
        async move {
            sqlx::query(
                "UPDATE screens SET override_set = 1, override_playlist_id = NULL, override_set_by = ? WHERE id = ?",
            )
            .bind(format!("guest:{id}"))
            .bind(&screen)
            .execute(&app.state.db)
            .await
            .unwrap();
        }
    };
    let override_by = || async {
        sqlx::query_scalar::<_, Option<String>>("SELECT override_set_by FROM screens WHERE id = ?")
            .bind(&screen)
            .fetch_one(&app.state.db)
            .await
            .unwrap()
    };

    // Revoked by staff.
    let (id, _) = link().await;
    blank(id.clone()).await;
    assert_eq!(override_by().await, Some(format!("guest:{id}")));
    app.call(
        "DELETE",
        &format!("/v1/screens/{screen}/guest-links/{id}"),
        None,
    )
    .await
    .no_content();
    assert_eq!(override_by().await, None);

    // Ended by the guest's host.
    let (id, token) = link().await;
    blank(id).await;
    app.call_as(&token, "DELETE", "/v1/guest-link", None)
        .await
        .no_content();
    assert_eq!(override_by().await, None);

    // Guest remote turned off: the next schedule pass clears it.
    let (id, _) = link().await;
    blank(id).await;
    app.call(
        "PATCH",
        "/v1/settings",
        Some(json!({ "guest_remote_enabled": false })),
    )
    .await
    .ok();
    let cleared = screen_server::routes::end_dead_guest_overrides(&app.state)
        .await
        .unwrap();
    assert_eq!(cleared, std::slice::from_ref(&screen));
    assert_eq!(override_by().await, None);

    // A staff override is left alone.
    app.call(
        "PUT",
        &format!("/v1/screens/{screen}/override"),
        Some(json!({ "playlist_id": null })),
    )
    .await
    .ok();
    assert!(screen_server::routes::end_dead_guest_overrides(&app.state)
        .await
        .unwrap()
        .is_empty());
    assert!(override_by().await.is_some());
}

#[tokio::test]
async fn a_guest_link_has_no_bigger_write_budget_than_a_screen() {
    let app = App::new().await;
    let g = app.space().await;
    let (screen, device) = pair(&app, &g, "Hall", None).await;
    app.call(
        "PATCH",
        "/v1/settings",
        Some(json!({ "guest_remote_enabled": true })),
    )
    .await
    .ok();
    let guest = app
        .call_as(
            &device,
            "POST",
            &format!("/v1/device/screens/{screen}/guest-link"),
            None,
        )
        .await
        .created()
        .json()["token"]
        .as_str()
        .unwrap()
        .to_string();
    let mut limited = None;
    for i in 0..60 {
        let r = app
            .call_as(
                &guest,
                "POST",
                &format!("/v1/device/screens/{screen}/command"),
                Some(json!({ "name": "reload" })),
            )
            .await;
        if r.status == StatusCode::TOO_MANY_REQUESTS {
            limited = Some(i);
            break;
        }
    }
    assert!(
        matches!(limited, Some(n) if (15..=30).contains(&n)),
        "got {limited:?}"
    );
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect(addr: std::net::SocketAddr, token: &str) -> Socket {
    tokio_tungstenite::connect_async(format!("ws://{addr}/v1/ws?token={token}"))
        .await
        .unwrap()
        .0
}

/// Every message until the socket is quiet, and whether the server closed it.
async fn drain(sock: &mut Socket) -> (Vec<Value>, bool) {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;
    let mut out = vec![];
    loop {
        match tokio::time::timeout(std::time::Duration::from_millis(400), sock.next()).await {
            Err(_) => return (out, false),
            Ok(Some(Ok(Message::Text(t)))) => out.push(serde_json::from_str(&t).unwrap()),
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => {}
            Ok(_) => return (out, true),
        }
    }
}

/// The longest wait for something the server does promptly, even on a loaded build host.
const SOON: std::time::Duration = std::time::Duration::from_secs(15);

/// Every message until `done` accepts them and the socket is then quiet, and whether the
/// server closed it. Waits up to `SOON` for `done`.
async fn drain_until(sock: &mut Socket, done: impl Fn(&[Value]) -> bool) -> (Vec<Value>, bool) {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::Message;
    let deadline = tokio::time::Instant::now() + SOON;
    let mut out = vec![];
    while !done(&out) {
        match tokio::time::timeout_at(deadline, sock.next()).await {
            Err(_) => return (out, false),
            Ok(Some(Ok(Message::Text(t)))) => out.push(serde_json::from_str(&t).unwrap()),
            Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => {}
            Ok(_) => return (out, true),
        }
    }
    let (rest, closed) = drain(sock).await;
    out.extend(rest);
    (out, closed)
}

/// Every message until the server closes the socket, and whether it did within `SOON`.
async fn drain_to_close(sock: &mut Socket) -> (Vec<Value>, bool) {
    drain_until(sock, |_| false).await
}

fn has_status(messages: &[Value]) -> bool {
    messages.iter().any(|m| m["type"] == "screen_status")
}

fn has_item(messages: &[Value], index: i64) -> bool {
    messages
        .iter()
        .any(|m| m["type"] == "screen_status" && m["status"]["item_index"] == index)
}

async fn report(sock: &mut Socket, index: i64) {
    use futures_util::SinkExt;
    let msg = json!({ "type": "status", "status": { "state": "playing", "item_index": index } });
    sock.send(tokio_tungstenite::tungstenite::Message::Text(
        msg.to_string().into(),
    ))
    .await
    .unwrap();
}

async fn guest_link(app: &App, device: &str, screen: &str) -> String {
    app.call_as(
        device,
        "POST",
        &format!("/v1/device/screens/{screen}/guest-link"),
        Some(json!({})),
    )
    .await
    .created()
    .json()["token"]
        .as_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn a_guest_socket_hears_only_its_own_screen() {
    let app = App::new().await;
    let g = app.space().await;
    let (screen_a, device_a) = pair(&app, &g, "Hall", None).await;
    let (screen_b, device_b) = pair(&app, &g, "Lobby", None).await;
    let _r = app
        .call(
            "PATCH",
            "/v1/settings",
            Some(json!({ "guest_remote_enabled": true })),
        )
        .await
        .ok();
    let guest = guest_link(&app, &device_a, &screen_a).await;

    let addr = serve(&app).await;

    // Screen B is already playing when the guest connects.
    let mut tv_b = connect(addr, &device_b).await;
    report(&mut tv_b, 7).await;
    let mut tv_a = connect(addr, &device_a).await;
    report(&mut tv_a, 1).await;
    drain(&mut tv_a).await;
    let mut remote = connect(addr, &guest).await;
    let (hello, closed) = drain_until(&mut remote, |m| has_item(m, 1)).await;
    assert!(!closed);
    assert!(has_item(&hello, 1), "{hello:?}");
    let mut seen = hello;

    // Live traffic for both screens, activity, and organization-wide broadcasts.
    report(&mut tv_b, 8).await;
    report(&mut tv_a, 2).await;
    for screen in [&screen_b, &screen_a] {
        let _r = app
            .call(
                "POST",
                &format!("/v1/screens/{screen}/command"),
                Some(json!({ "name": "go" })),
            )
            .await;
        let _r = app
            .call(
                "PATCH",
                &format!("/v1/screens/{screen}"),
                Some(json!({ "name": format!("Renamed {screen}") })),
            )
            .await
            .ok();
    }
    app.new_space(json!({ "name": "Elsewhere" })).await;
    let _r = app
        .call(
            "PATCH",
            "/v1/settings",
            Some(json!({ "theme": "daylight-sun" })),
        )
        .await
        .ok();
    let changed = |m: &[Value]| m.iter().any(|m| m["type"] == "manifest_changed");
    let (more, closed) = drain_until(&mut remote, |m| has_item(m, 2) && changed(m)).await;
    assert!(!closed);
    assert!(has_item(&more, 2), "{more:?}");
    assert!(changed(&more), "{more:?}");
    seen.extend(more);

    let allowed = [
        "screen_status",
        "screen_online",
        "screen_offline",
        "screen_updated",
        "manifest_changed",
    ];
    for m in &seen {
        if m["type"] == "hello" {
            continue;
        }
        assert_eq!(m["screen_id"], screen_a.as_str(), "{m}");
        assert!(allowed.contains(&m["type"].as_str().unwrap()), "{m}");
    }

    // Stopping the share closes the socket.
    let _r = app
        .call_as(&guest, "DELETE", "/v1/guest-link", None)
        .await
        .no_content();
    let (after, closed) = drain_to_close(&mut remote).await;
    assert!(closed, "{after:?}");

    // A command the server has nothing to send for still answers with the screen's status.
    let guest = guest_link(&app, &device_a, &screen_a).await;
    let mut remote = connect(addr, &guest).await;
    drain_until(&mut remote, has_status).await;
    let _r = app
        .call_as(
            &guest,
            "POST",
            &format!("/v1/device/screens/{screen_a}/command"),
            Some(json!({ "name": "blackout", "on": false })),
        )
        .await;
    let (again, _) = drain_until(&mut remote, has_status).await;
    assert!(has_status(&again), "{again:?}");
    drop(remote);

    // One link holds only a few sockets.
    let guest = guest_link(&app, &device_a, &screen_a).await;
    let mut held = Vec::new();
    for _ in 0..3 {
        let mut socket = connect(addr, &guest).await;
        // The hello follows registration, so this socket counts against the cap.
        drain_until(&mut socket, |m| !m.is_empty()).await;
        held.push(socket);
    }
    let fourth = tokio_tungstenite::connect_async(format!("ws://{addr}/v1/ws?token={guest}")).await;
    assert!(fourth.is_err(), "a fourth socket on one link is refused");
    drop(held);

    // Turning guest remote off silences a link within moments.
    let guest = guest_link(&app, &device_a, &screen_a).await;
    let mut remote = connect(addr, &guest).await;
    drain_until(&mut remote, has_status).await;
    let _r = app
        .call(
            "PATCH",
            "/v1/settings",
            Some(json!({ "guest_remote_enabled": false })),
        )
        .await
        .ok();
    // The socket trusts its last look at the link for 2s. This is a minimum wait, so a slow
    // host only lengthens it. The next message must then close the socket unheard, well
    // before the 20s ping would.
    tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
    report(&mut tv_a, 3).await;
    let (after, closed) = drain_to_close(&mut remote).await;
    assert!(closed, "{after:?}");
    assert!(!has_item(&after, 3), "{after:?}");
}

#[tokio::test]
async fn a_guest_reads_its_link_and_thumbnails_only() {
    let app = App::new().await;
    let g = app.space().await;
    let (screen_a, device_a) = pair(&app, &g, "Hall", None).await;
    let other = app.new_space(json!({ "name": "Other" })).await;
    let _r = app
        .call(
            "PATCH",
            "/v1/settings",
            Some(json!({ "guest_remote_enabled": true, "theme": "daylight-sun" })),
        )
        .await
        .ok();
    let (media, file, thumb) = image_with_thumbnail(&app, &g, "mine").await;
    let (_, _, other_thumb) = image_with_thumbnail(&app, &other, "theirs").await;
    let token = app.token.clone();
    let playlist = app
        .playlist(
            &token,
            &g,
            "Loop",
            json!([{ "kind": "image", "media_id": media }]),
        )
        .await;
    let guest = guest_link(&app, &device_a, &screen_a).await;

    let link = app.get_as(&guest, "/v1/guest-link").await;
    assert_eq!(link["screen_id"], screen_a.as_str());
    assert_eq!(link["screen_name"], "Hall");
    assert_eq!(link["theme"], "daylight-sun");
    assert!(link["organization_name"].is_string() && link["expires_at"].is_string());
    assert!(link.get("created_by").is_none() && link.get("created_by_name").is_none());
    // Reading does not extend the link.
    assert_eq!(app.get_as(&guest, "/v1/guest-link").await, link);
    let _r = app.call("GET", "/v1/guest-link", None).await.forbidden();

    // The theme follows the space of what is playing.
    let _r = app
        .call(
            "PATCH",
            &format!("/v1/spaces/{g}"),
            Some(json!({ "theme": "paper-light" })),
        )
        .await
        .ok();
    assert_eq!(
        app.get_as(&guest, "/v1/guest-link").await["theme"],
        "daylight-sun"
    );
    let _r = app
        .call(
            "PATCH",
            &format!("/v1/screens/{screen_a}"),
            Some(json!({ "fallback_playlist_id": playlist })),
        )
        .await
        .ok();
    assert_eq!(
        app.get_as(&guest, "/v1/guest-link").await["theme"],
        "paper-light"
    );

    let _r = app
        .call_as(&guest, "GET", &format!("/v1/blobs/{thumb}"), None)
        .await
        .found();
    for sha in [&file, &other_thumb] {
        let _r = app
            .call_as(&guest, "GET", &format!("/v1/blobs/{sha}"), None)
            .await
            .not_found();
    }
}
