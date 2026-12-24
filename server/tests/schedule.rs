//! Schedules, screen groups and clashes.

mod common;
use common::*;

#[tokio::test]
async fn schedule_resolves_events_weekly_and_overrides() {
    use chrono::{DateTime, Duration, Timelike, Utc};
    let app = App::new().await;
    let g = app.space().await;
    let r = app
        .call("PATCH", "/v1/settings", Some(json!({ "timezone": "UTC" })))
        .await;
    assert_eq!(r.json()["timezone"], "UTC");

    let (img, _) = app.media(&g, "image", "image/png", b"one").await;
    let (img2, sha2) = app.media(&g, "image", "image/png", b"two").await;
    let mk = |name: &str, m: &str| json!({ "space_id": g, "name": name, "items": [{ "kind": "image", "media_id": m }] });
    let id = |r: Resp| r.id();
    let a = id(app.call("POST", "/v1/playlists", Some(mk("A", &img))).await);
    let b = id(app.call("POST", "/v1/playlists", Some(mk("B", &img))).await);
    let c = id(app
        .call("POST", "/v1/playlists", Some(mk("C", &img2)))
        .await);
    let (screen, token) = pair(&app, &g, "Hall", Some(&a)).await;

    let now = Utc::now()
        .with_second(0)
        .unwrap()
        .with_nanosecond(0)
        .unwrap();
    let local = |d: DateTime<Utc>| d.format("%Y-%m-%dT%H:%M").to_string();
    let clock = |d: DateTime<Utc>| d.format("%H:%M").to_string();

    let _bad = app
        .call("POST", "/v1/schedule", Some(json!({ "screen_ids": [screen], "playlist_id": b, "kind": "once", "starts_at": local(now), "ends_at": local(now) })))
        .await.unprocessable();
    let _bad = app
        .call("POST", "/v1/schedule", Some(json!({ "screen_ids": [screen], "playlist_id": b, "kind": "weekly", "days": [], "start_time": "07:00", "end_time": "08:00" })))
        .await.unprocessable();

    let r = app
        .call("POST", "/v1/schedule", Some(json!({ "screen_ids": [screen], "playlist_id": b, "kind": "weekly", "days": [3], "start_time": "07:00:15", "end_time": "08:00:00", "enabled": false })))
        .await.created();
    assert_eq!(r.json()["start_time"], "07:00:15");
    assert_eq!(r.json()["end_time"], "08:00");
    let seconds_entry = r.id();
    assert_eq!(
        app.call("DELETE", &format!("/v1/schedule/{seconds_entry}"), None)
            .await
            .status,
        StatusCode::NO_CONTENT
    );

    let event_end = now + Duration::hours(2);
    let event = app
        .call(
            "POST",
            "/v1/schedule",
            Some(json!({ "screen_ids": [screen], "playlist_id": b, "kind": "once", "title": "Launch", "starts_at": local(now - Duration::hours(1)), "ends_at": local(event_end) })),
        )
        .await.created().id();
    let _r = app
        .call(
            "POST",
            "/v1/schedule",
            Some(json!({ "playlist_id": c, "kind": "weekly", "days": [1,2,3,4,5,6,7], "screen_ids": [screen],
                         "start_time": clock(now + Duration::hours(3)), "end_time": clock(now + Duration::hours(4)) })),
        )
        .await.created();

    let r = app
        .call("GET", &format!("/v1/schedule?space_id={g}"), None)
        .await;
    assert_eq!(r.json()["timezone"], "UTC");
    assert_eq!(r.json()["entries"].as_array().unwrap().len(), 2);

    let r = app
        .call_as(&token, "GET", "/v1/device/manifest", None)
        .await;
    let m = r.json();
    assert_eq!(m["playlist"]["id"], b);
    assert_eq!(m["timeline"][0]["source"], "once");
    assert_eq!(m["timeline"][0]["entry_id"], event);
    let sources: Vec<&str> = m["timeline"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["source"].as_str().unwrap())
        .collect();
    assert_eq!(&sources[..4], &["once", "default", "weekly", "default"]);
    let ids: Vec<&str> = m["playlists"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec![b.as_str(), a.as_str(), c.as_str()]);
    assert!(m["assets"]
        .as_array()
        .unwrap()
        .iter()
        .any(|x| x["sha256"] == sha2.as_str()));
    let etag = r
        .headers
        .get(header::ETAG)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    let _r = app
        .send(
            "GET",
            "/v1/device/manifest",
            Some(&token),
            &[("If-None-Match", &etag)],
            Body::empty(),
            false,
        )
        .await
        .expect(StatusCode::NOT_MODIFIED);

    let from = Utc::now().to_rfc3339();
    let to = (Utc::now() + Duration::hours(6)).to_rfc3339();
    let r = app
        .call(
            "GET",
            &format!(
                "/v1/schedule/timeline?space_id={g}&from={}&to={}",
                from.replace('+', "%2B"),
                to.replace('+', "%2B")
            ),
            None,
        )
        .await
        .ok();
    assert_eq!(r.json()["screens"][0]["segments"][0]["playlist_id"], b);

    let r = app
        .call(
            "PUT",
            &format!("/v1/screens/{screen}/override"),
            Some(json!({ "playlist_id": c, "until_next_change": true })),
        )
        .await
        .ok();
    let until =
        DateTime::parse_from_rfc3339(r.json()["override"]["until"].as_str().unwrap()).unwrap();
    assert_eq!(until, event_end);
    let r = app
        .call_as(&token, "GET", "/v1/device/manifest", None)
        .await;
    assert_eq!(r.json()["playlist"]["id"], c);
    assert_eq!(r.json()["timeline"][0]["source"], "override");
    let r = app
        .call("DELETE", &format!("/v1/screens/{screen}/override"), None)
        .await;
    assert!(r.json().get("override").is_none());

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
        .call("GET", &format!("/v1/screens/{screen}"), None)
        .await;
    assert_eq!(r.json()["override"]["playlist_id"], a);

    let _r = app
        .call("DELETE", &format!("/v1/schedule/{event}"), None)
        .await
        .no_content();
    let _r = app
        .call("DELETE", &format!("/v1/playlists/{c}"), None)
        .await
        .no_content();
    let r = app
        .call("GET", &format!("/v1/schedule?space_id={g}"), None)
        .await;
    assert_eq!(r.json()["entries"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn schedules_name_screens_and_overlapping_one_offs_are_refused() {
    let o = org().await;
    let app = &o.app;
    let (screen, _) = pair_into(app, "Shared", json!([o.lobby, o.kitchen])).await;
    let (own, _) = pair_into(app, "Own", json!([o.lobby])).await;
    let (back, _) = pair_into(app, "Back", json!([o.kitchen])).await;
    let p = playlist_as(app, &o.le, &o.lobby, "P").await;
    let q = playlist_as(app, &o.ke, &o.kitchen, "Q").await;

    let once = |pl: &str, screens: &[&str], a: u32, b: u32| json!({ "playlist_id": pl, "kind": "once", "screen_ids": screens, "starts_at": at(1, a), "ends_at": at(1, b) });
    let r = app
        .call_as(&o.le, "POST", "/v1/schedule", Some(once(&p, &[], 10, 12)))
        .await;
    assert_eq!(r.json()["reason"], "targets_required", "{:?}", r.body);
    // Editor on every named screen. Playlist available on every one.
    let _r = app
        .call_as(
            &o.le,
            "POST",
            "/v1/schedule",
            Some(once(&p, &[&screen, &back], 10, 12)),
        )
        .await
        .not_found();
    let r = app
        .call(
            "POST",
            "/v1/schedule",
            Some(once(&p, &[&screen, &back], 10, 12)),
        )
        .await;
    assert_eq!(r.json()["reason"], "not_on_screen", "{:?}", r.body);
    assert_eq!(r.json()["params"]["screen"], back.as_str());
    let r = app
        .call_as(
            &o.le,
            "POST",
            "/v1/schedule",
            Some(once(&q, &[&screen], 10, 12)),
        )
        .await;
    assert_eq!(r.json()["reason"], "playlist_unknown", "{:?}", r.body);

    let r = app
        .call_as(
            &o.le,
            "POST",
            "/v1/schedule",
            Some(once(&p, &[&screen, &own], 10, 12)),
        )
        .await
        .created();
    let first = r.id();
    assert_eq!(r.json()["created_by"], "u-lobby");
    assert_eq!(r.json()["access"], "edit");
    assert_eq!(r.json()["playlist_name"], "P");

    // Anyone seeing screen sees it. Change needs editor on all.
    let seen = app.call_as(&o.ke, "GET", "/v1/schedule", None).await.json();
    assert_eq!(seen["entries"][0]["id"], first.as_str());
    assert_eq!(seen["entries"][0]["access"], "view");
    // The playlist is another space's, so it isn't named.
    assert!(seen["entries"][0].get("playlist_name").is_none());
    for (method, body) in [
        ("DELETE", None),
        ("PATCH", Some(json!({ "enabled": false }))),
        ("PUT", Some(once(&q, &[&screen], 10, 12))),
    ] {
        let r = app
            .call_as(&o.ke, method, &format!("/v1/schedule/{first}"), body)
            .await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{method}");
    }
    let _r = app
        .call_as(&o.lo, "DELETE", &format!("/v1/schedule/{first}"), None)
        .await
        .forbidden();

    // Preview shows clash before saving.
    let r = app
        .call_as(
            &o.ke,
            "POST",
            "/v1/schedule/preview",
            Some(once(&q, &[&screen], 11, 13)),
        )
        .await
        .ok();
    let pv = &r.json()["screens"][0];
    assert_eq!(pv["screen_id"], screen);
    assert_eq!(pv["clashes"][0]["entry_ids"][0], first);
    assert_eq!(pv["covers"][0]["entry_id"], first);

    let e = app
        .call_as(
            &o.ke,
            "POST",
            "/v1/schedule",
            Some(once(&q, &[&screen], 11, 13)),
        )
        .await
        .conflict()
        .json();
    assert_eq!(e["code"], "schedule_conflict");
    assert_eq!(e["conflicts"][0]["entry_id"], first.as_str());
    assert_eq!(e["conflicts"][0]["kind"], "once");
    assert_eq!(e["conflicts"][0]["screen_ids"], json!([screen]));
    // Back-to-back fine. Weekly under one-offs.
    assert_eq!(
        app.call_as(
            &o.ke,
            "POST",
            "/v1/schedule",
            Some(once(&q, &[&screen], 12, 13))
        )
        .await
        .status,
        StatusCode::CREATED
    );
    let weekly = json!({ "playlist_id": q, "screen_ids": [screen], "kind": "weekly", "days": [1,2,3,4,5,6,7], "start_time": "09:00", "end_time": "17:00" });
    assert_eq!(
        app.call_as(&o.ke, "POST", "/v1/schedule", Some(weekly))
            .await
            .status,
        StatusCode::CREATED
    );
    let all = app.call_as(&o.le, "GET", "/v1/schedule", None).await.json();
    assert_eq!(all["entries"].as_array().unwrap().len(), 3);
    let kitchen_only = app
        .call_as(
            &o.ke,
            "GET",
            &format!("/v1/schedule?space_id={}", o.kitchen),
            None,
        )
        .await
        .json();
    assert_eq!(kitchen_only["entries"].as_array().unwrap().len(), 3);

    // Deleting screen removes it. Entry with none goes.
    app.call("DELETE", &format!("/v1/screens/{screen}"), None)
        .await;
    let left = app.call("GET", "/v1/schedule", None).await.json();
    assert_eq!(left["entries"].as_array().unwrap().len(), 1);
    assert_eq!(left["entries"][0]["screen_ids"], json!([own]));
}

#[tokio::test]
async fn a_clash_that_appears_later_is_allowed_and_flagged() {
    let o = org().await;
    let app = &o.app;
    let (screen, _) = pair_into(app, "Front", json!([o.lobby, o.kitchen])).await;
    let p = playlist_as(app, &o.le, &o.lobby, "P").await;
    let q = playlist_as(app, &o.ke, &o.kitchen, "Q").await;
    let once = |pl: &str, a: u32, b: u32| json!({ "playlist_id": pl, "kind": "once", "screen_ids": [screen], "starts_at": at(1, a), "ends_at": at(1, b) });
    let kitchen_entry = app
        .call_as(&o.ke, "POST", "/v1/schedule", Some(once(&q, 11, 13)))
        .await
        .created()
        .id();

    // Kitchen playlist stops. Lobby can take slot.
    app.put_screen(&screen, &[&o.lobby]).await;
    let lobby_entry = app
        .call_as(&o.le, "POST", "/v1/schedule", Some(once(&p, 10, 12)))
        .await
        .created()
        .id();

    // Screen back in Kitchen. Both one-offs at 11-12.
    let r = app.put_screen(&screen, &[&o.lobby, &o.kitchen]).await;
    let clash = &r.json()["clashes"][0];
    assert_eq!(clash["entry_ids"], json!([kitchen_entry, lobby_entry]));
    assert_eq!(clash["screen_id"], screen);
    let entries = app.call("GET", "/v1/schedule", None).await.json();
    assert!(
        entries["entries"]
            .as_array()
            .unwrap()
            .iter()
            .all(|e| e["needs_resolution"] == true),
        "{entries}"
    );
    let conflict = |token: &str| {
        let token = token.to_string();
        async move {
            app.call_as(&token, "GET", "/v1/notices", None)
                .await
                .json()
                .as_array()
                .unwrap()
                .iter()
                .filter(|n| n["kind"] == "schedule_conflict")
                .count()
        }
    };
    assert_eq!(conflict(&o.le).await, 1);
    assert_eq!(conflict(&o.ke).await, 1);
    assert_eq!(conflict(&app.token).await, 2);

    // Newer entry plays while unresolved.
    let from = format!("{}:00Z", at(1, 11));
    let to = format!("{}:00Z", at(1, 12));
    let t = app
        .call(
            "GET",
            &format!("/v1/schedule/timeline?from={from}&to={to}"),
            None,
        )
        .await
        .json();
    let segs = &t["screens"][0]["segments"];
    assert_eq!(
        (segs[0]["entry_id"].as_str(), segs[0]["space_id"].as_str()),
        (Some(lobby_entry.as_str()), Some(o.lobby.as_str()))
    );
    assert_eq!(segs[0]["playlist_name"], "P");

    // Saving unchanged refused. Moving it clears both.
    let _r = app
        .call_as(
            &o.le,
            "PUT",
            &format!("/v1/schedule/{lobby_entry}"),
            Some(once(&p, 10, 12)),
        )
        .await
        .conflict();
    let r = app
        .call_as(
            &o.le,
            "PUT",
            &format!("/v1/schedule/{lobby_entry}"),
            Some(once(&p, 10, 11)),
        )
        .await
        .ok();
    assert_eq!(r.json()["needs_resolution"], false);
    assert_eq!(conflict(&o.le).await, 0);
    assert_eq!(conflict(&o.ke).await, 0);
    let entries = app.call("GET", "/v1/schedule", None).await.json();
    assert!(entries["entries"]
        .as_array()
        .unwrap()
        .iter()
        .all(|e| e["needs_resolution"] == false));
}

#[tokio::test]
async fn bulk_commands_blackout_state_and_schedule_patch() {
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

    // Offline screens reported. Not failed.
    let r = app
        .call(
            "POST",
            "/v1/screens/commands",
            Some(json!({ "all": true, "command": { "name": "next" } })),
        )
        .await
        .ok();
    assert_eq!(r.json()["offline"].as_array().unwrap().len(), 2);
    assert_eq!(r.json()["delivered"].as_array().unwrap().len(), 0);

    let (_conn, mut rx) = app.state.hub.register_node(&node_id);
    let r = app
        .call(
            "POST",
            "/v1/screens/commands",
            Some(json!({ "all": true, "command": { "name": "identify" } })),
        )
        .await;
    assert_eq!(r.json()["delivered"].as_array().unwrap().len(), 2);
    for _ in 0..2 {
        let Some(Out::Msg(m)) = rx.recv().await else {
            panic!("no message")
        };
        assert_eq!(
            serde_json::from_str::<Value>(&m).unwrap()["command"]["name"],
            "identify"
        );
    }

    // Explicit blackout not forwarded if matching. `on` never reaches device.
    let _r = app
        .call(
            "POST",
            &format!("/v1/screens/{a}/command"),
            Some(json!({ "name": "blackout", "on": false })),
        )
        .await
        .expect(StatusCode::ACCEPTED);
    let _r = app
        .call(
            "POST",
            &format!("/v1/screens/{a}/command"),
            Some(json!({ "name": "blackout", "on": true })),
        )
        .await
        .expect(StatusCode::ACCEPTED);
    let Some(Out::Msg(m)) = rx.recv().await else {
        panic!("no message")
    };
    let m: Value = serde_json::from_str(&m).unwrap();
    assert_eq!(m["command"]["name"], "blackout");
    assert!(m["command"].get("on").is_none());
    assert!(rx.try_recv().is_err());
    app.state.statuses.lock().insert(
        a.clone(),
        screen_server::models::ScreenStatus {
            blackout: Some(true),
            ..screen_server::models::ScreenStatus::simple(
                screen_server::models::ScreenState::Playing,
            )
        },
    );
    let _r = app
        .call(
            "POST",
            &format!("/v1/screens/{a}/command"),
            Some(json!({ "name": "blackout", "on": true })),
        )
        .await
        .expect(StatusCode::ACCEPTED);
    assert!(rx.try_recv().is_err());
    let _r = app
        .call(
            "POST",
            &format!("/v1/screens/{a}/command"),
            Some(json!({ "name": "next", "on": true })),
        )
        .await
        .bad_request();
    let _r = app
        .call(
            "POST",
            "/v1/screens/commands",
            Some(json!({ "screen_ids": [], "command": { "name": "next" } })),
        )
        .await
        .unprocessable();
    let _ = b;

    // Bulk override accepts `all`. `until_next_change`.
    let r = app
        .call(
            "POST",
            "/v1/screens/overrides",
            Some(json!({ "all": true, "playlist_id": null, "until_next_change": true })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json());
    assert_eq!(r.json()["screens"].as_array().unwrap().len(), 2);
    let r = app
        .call(
            "POST",
            "/v1/screens/overrides",
            Some(json!({ "all": true, "clear": true })),
        )
        .await;
    assert_eq!(r.json()["screens"].as_array().unwrap().len(), 2);

    // Schedule quick toggles.
    app.put_screen(&a, &[&g]).await;
    let r = app
        .call(
            "POST",
            "/v1/schedule",
            Some(json!({
                "playlist_id": null, "screen_ids": [a], "kind": "weekly",
                "days": [1, 2, 3], "start_time": "08:00", "end_time": "09:00",
            })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.json());
    let id = r.id();
    let r = app
        .call(
            "PATCH",
            &format!("/v1/schedule/{id}"),
            Some(json!({ "enabled": false, "skip_add": ["2027-01-04", "2027-01-04"] })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{:?}", r.json());
    assert_eq!(r.json()["enabled"], false);
    assert_eq!(r.json()["skip_dates"], json!(["2027-01-04"]));
    let r = app
        .call(
            "PATCH",
            &format!("/v1/schedule/{id}"),
            Some(json!({ "skip_remove": ["2027-01-04"] })),
        )
        .await;
    assert!(r.json().get("skip_dates").is_none());
    let _r = app
        .call(
            "PATCH",
            &format!("/v1/schedule/{id}"),
            Some(json!({ "skip_add": ["nope"] })),
        )
        .await
        .unprocessable();
}

/// One-image playlist. Playlist id and sha.
async fn one_image(app: &App, token: &str, space: &str, name: &str) -> (String, String) {
    let (media, sha) = app
        .media(space, "image", "image/png", name.as_bytes())
        .await;
    let playlist = app
        .playlist(
            token,
            space,
            name,
            json!([{ "kind": "image", "media_id": media }]),
        )
        .await;
    (playlist, sha)
}

/// Daily around now. Hour either side. UTC.
fn around_now() -> (String, String) {
    let now = chrono::Utc::now();
    let clock = |d: chrono::DateTime<chrono::Utc>| d.format("%H:%M").to_string();
    (
        clock(now - chrono::Duration::hours(1)),
        clock(now + chrono::Duration::hours(1)),
    )
}

fn daily(playlist: &str, screens: &[&str], groups: &[&str], start: &str, end: &str) -> Value {
    json!({ "playlist_id": playlist, "screen_ids": screens, "group_ids": groups, "kind": "weekly",
        "days": [1,2,3,4,5,6,7], "start_time": start, "end_time": end })
}

async fn entry_of(app: &App, id: &str) -> Option<Value> {
    app.call("GET", "/v1/schedule", None).await.json()["entries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["id"] == id)
        .cloned()
}

#[tokio::test]
async fn groups_are_listed_made_and_managed_by_the_rules() {
    let g = grouped().await;
    let (o, app) = (&g.o, &g.o.app);
    let la = space_admin(o).await;
    let editor = o.idp.token("u-org-editor", &["editors"]);

    // Automatic. `all`. Per-space.
    let listed = |token: &str| {
        let token = token.to_string();
        async move {
            ids(&app
                .call_as(&token, "GET", "/v1/screen-groups", None)
                .await
                .json())
        }
    };
    let space_group = format!("space:{}", o.lobby);
    assert_eq!(listed(&o.lo).await, [space_group.clone(), g.group.clone()]);
    assert_eq!(
        listed(&editor).await.len(),
        5,
        "all, three spaces, one custom"
    );
    assert_eq!(listed(&editor).await[0], "all");
    assert_eq!(listed(&o.ke).await, [format!("space:{}", o.kitchen)]);
    for (token, group) in [(&o.le, "all"), (&o.ke, g.group.as_str())] {
        let r = app
            .call_as(token, "GET", &format!("/v1/screen-groups/{group}"), None)
            .await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{group}");
        assert_eq!(r.json()["reason"], "group_not_visible");
    }
    let r = app
        .call_as(
            &o.lo,
            "GET",
            &format!("/v1/screen-groups/{}", g.group),
            None,
        )
        .await
        .json();
    assert_eq!(r["role"], "operator");
    assert_eq!(r["can_manage"], false);
    assert_eq!(r["automatic"], false);
    assert_eq!(r["space_ids"], json!([o.lobby]));
    assert_eq!(r["screen_ids"].as_array().unwrap().len(), 2);
    // Invisible member. Id/name. Nothing else.
    assert!(r["screens"]
        .as_array()
        .unwrap()
        .contains(&json!({ "id": g.back, "name": "Back" })));
    assert_eq!(
        app.call_as(&o.lo, "GET", &format!("/v1/screens/{}", g.back), None)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    let screen = app
        .call_as(&o.lo, "GET", &format!("/v1/screens/{}", g.front), None)
        .await
        .json();
    let mut want = vec![g.group.clone(), space_group.clone()];
    want.sort();
    assert_eq!(screen["group_ids"], json!(want));

    // Org admins or admins of every space can make groups.
    for token in [&o.le, &o.lo, &editor] {
        let _r = make_group(app, token, "No", &[&o.lobby], &[])
            .await
            .forbidden();
    }
    let _r = make_group(app, &la, "No", &[&o.lobby, &o.kitchen], &[])
        .await
        .not_found();
    let r = make_group(app, &la, "No", &[], &[]).await;
    assert_eq!(r.unprocessable().error_code(), "space_required");
    // Space admin adds own screens.
    let _r = make_group(app, &la, "No", &[&o.lobby], &[&g.back])
        .await
        .not_found();
    let r = make_group(app, &la, "Mine", &[&o.lobby], &[&g.front])
        .await
        .created();
    assert_eq!(r.json()["can_manage"], true);
    let mine = format!("/v1/screen-groups/{}", id(&r));
    let _r = app
        .call_as(
            &la,
            "PATCH",
            &mine,
            Some(json!({ "screen_ids": [g.front, g.back] })),
        )
        .await
        .not_found();
    let (shared, _) = pair_into(app, "Shared", json!([o.lobby, o.kitchen])).await;
    let _r = app
        .call_as(
            &la,
            "PATCH",
            &mine,
            Some(json!({ "screen_ids": [g.front, shared] })),
        )
        .await
        .ok();
    // Managers can remove any screen.
    let both = format!("/v1/screen-groups/{}", g.group);
    let r = app
        .call_as(
            &la,
            "PATCH",
            &both,
            Some(json!({ "screen_ids": [g.front] })),
        )
        .await
        .ok();
    assert_eq!(r.json()["screen_ids"], json!([g.front]));
    for token in [&o.le, &o.lo] {
        for body in [json!({ "name": "No" }), json!({ "screen_ids": [] })] {
            let r = app.call_as(token, "PATCH", &both, Some(body)).await;
            assert_eq!(r.json()["reason"], "group_manage_required", "{:?}", r.body);
        }
        let _r = app.call_as(token, "DELETE", &both, None).await.forbidden();
    }
    // Automatic unchanged.
    for method in ["PATCH", "DELETE"] {
        let r = app
            .call(
                method,
                &format!("/v1/screen-groups/{space_group}"),
                Some(json!({ "name": "No" })),
            )
            .await;
        assert_eq!(r.conflict().error_code(), "automatic_group", "{method}");
    }
    let _r = app.call_as(&la, "DELETE", &mine, None).await.no_content();
    let log = app
        .call("GET", "/v1/audit-log?limit=100", None)
        .await
        .json()
        .to_string();
    for action in [
        "screen_group.created",
        "screen_group.updated",
        "screen_group.deleted",
    ] {
        assert!(log.contains(action), "{action}");
    }
}

#[tokio::test]
async fn group_content_reaches_members_only_while_something_brings_it() {
    let g = grouped().await;
    let (o, app) = (&g.o, &g.o.app);
    let (playlist, sha) = one_image(app, &o.le, &o.lobby, "Poster").await;
    let (start, end) = around_now();
    // Back isn't in Lobby. No Lobby content reaches it.
    assert_eq!(holds(app, &g.back_token).await, (vec![], None));
    assert_eq!(
        blob_status(app, &g.back_token, &sha).await,
        StatusCode::NOT_FOUND
    );

    // Back can't take playlist alone. Group can.
    let r = app
        .call(
            "POST",
            "/v1/schedule",
            Some(daily(&playlist, &[&g.back], &[], &start, &end)),
        )
        .await;
    assert_eq!(r.json()["reason"], "not_on_screen", "{:?}", r.body);
    let r = app
        .call_as(
            &o.lo,
            "POST",
            "/v1/schedule",
            Some(daily(&playlist, &[], &[&g.group], &start, &end)),
        )
        .await;
    assert_eq!(r.json()["reason"], "group_editor_required", "{:?}", r.body);
    let kitchen = playlist_as(app, &o.ke, &o.kitchen, "Kitchen").await;
    let r = app
        .call(
            "POST",
            "/v1/schedule",
            Some(daily(&kitchen, &[], &[&g.group], &start, &end)),
        )
        .await;
    assert_eq!(r.json()["reason"], "not_on_group", "{:?}", r.body);
    // Lobby editor controls group, not screen inside it.
    let _r = app
        .call_as(
            &o.le,
            "POST",
            "/v1/schedule",
            Some(daily(&playlist, &[&g.back], &[&g.group], &start, &end)),
        )
        .await
        .not_found();
    let r = app
        .call_as(
            &o.le,
            "POST",
            "/v1/schedule",
            Some(daily(&playlist, &[], &[&g.group], &start, &end)),
        )
        .await
        .created();
    let entry = id(&r);
    assert_eq!(r.json()["group_ids"], json!([g.group]));
    assert_eq!(r.json()["skip_screen_ids"], json!([]));
    assert_eq!(r.json()["access"], "edit");
    for token in [&g.front_token, &g.back_token] {
        assert_eq!(
            holds(app, token).await.1.as_deref(),
            Some(playlist.as_str())
        );
        assert_eq!(blob_status(app, token, &sha).await, StatusCode::FOUND);
    }
    // Screen schedule shared. Kitchen can see. Can't change.
    let seen = app.call_as(&o.ke, "GET", "/v1/schedule", None).await.json();
    assert_eq!(seen["entries"][0]["id"], entry.as_str());
    assert_eq!(seen["entries"][0]["access"], "view");
    // TV picker offers only screen's own playlists.
    let picker = app
        .call_as(&g.back_token, "GET", "/v1/device/playlists", None)
        .await
        .json()
        .to_string();
    assert!(!picker.contains(&playlist), "{picker}");

    // Leaving ends. Rejoining restores.
    let both = format!("/v1/screen-groups/{}", g.group);
    app.call("PATCH", &both, Some(json!({ "screen_ids": [g.front] })))
        .await;
    assert_eq!(
        blob_status(app, &g.back_token, &sha).await,
        StatusCode::NOT_FOUND
    );
    assert!(!holds(app, &g.back_token).await.0.contains(&playlist));
    app.call(
        "PATCH",
        &both,
        Some(json!({ "screen_ids": [g.front, g.back] })),
    )
    .await;
    assert_eq!(
        blob_status(app, &g.back_token, &sha).await,
        StatusCode::FOUND
    );
    // Switching off or deleting ends it.
    app.call(
        "PATCH",
        &format!("/v1/schedule/{entry}"),
        Some(json!({ "enabled": false })),
    )
    .await;
    assert_eq!(
        blob_status(app, &g.back_token, &sha).await,
        StatusCode::NOT_FOUND
    );
    app.call("DELETE", &format!("/v1/schedule/{entry}"), None)
        .await;
    assert!(!holds(app, &g.back_token).await.0.contains(&playlist));
    // One-off that is over brings nothing.
    let _r = app
        .call(
            "POST",
            "/v1/schedule",
            Some(
                json!({ "playlist_id": playlist, "group_ids": [g.group], "kind": "once",
                "starts_at": at(-3, 10), "ends_at": at(-3, 11) }),
            ),
        )
        .await
        .created();
    assert_eq!(
        blob_status(app, &g.back_token, &sha).await,
        StatusCode::NOT_FOUND
    );

    // Screen added later is covered.
    let (late, late_token) = pair_into(app, "Late", json!([o.kitchen])).await;
    app.call(
        "POST",
        "/v1/schedule",
        Some(daily(&playlist, &[], &[&g.group], &start, &end)),
    )
    .await;
    assert_eq!(
        blob_status(app, &late_token, &sha).await,
        StatusCode::NOT_FOUND
    );
    let _r = app
        .call(
            "PATCH",
            &both,
            Some(json!({ "screen_ids": [g.front, g.back, late] })),
        )
        .await
        .ok();
    assert_eq!(
        holds(app, &late_token).await.1.as_deref(),
        Some(playlist.as_str())
    );
    assert_eq!(blob_status(app, &late_token, &sha).await, StatusCode::FOUND);
    // Deleting group removes entries with no target.
    app.call("DELETE", &both, None).await;
    assert_eq!(
        app.call("GET", "/v1/schedule", None).await.json()["entries"],
        json!([])
    );
    assert_eq!(
        blob_status(app, &late_token, &sha).await,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn automatic_groups_cover_screens_added_later() {
    let o = org().await;
    let app = &o.app;
    let playlist = playlist_as(app, &o.le, &o.lobby, "Lobby wide").await;
    let (start, end) = around_now();
    let space = format!("space:{}", o.lobby);
    let _r = app
        .call_as(
            &o.le,
            "POST",
            "/v1/schedule",
            Some(daily(&playlist, &[], &[&space], &start, &end)),
        )
        .await
        .created();
    let (_, token) = pair_into(app, "New", json!([o.lobby])).await;
    assert_eq!(
        holds(app, &token).await.1.as_deref(),
        Some(playlist.as_str())
    );

    // `all`. Org editor. Any space playlist.
    let _r = app
        .call_as(
            &o.le,
            "POST",
            "/v1/schedule",
            Some(daily(&playlist, &[], &["all"], "01:00", "02:00")),
        )
        .await
        .not_found();
    let (kitchen, sha) = one_image(app, &o.ke, &o.kitchen, "Everywhere").await;
    let editor = o.idp.token("u-org-editor", &["editors"]);
    let r = app
        .call_as(
            &editor,
            "PATCH",
            "/v1/screen-groups/all",
            Some(json!({ "fallback_playlist_id": kitchen })),
        )
        .await
        .ok();
    assert_eq!(r.json()["fallback_playlist_id"], kitchen.as_str());
    assert_eq!(blob_status(app, &token, &sha).await, StatusCode::FOUND);
}

#[tokio::test]
async fn a_clash_is_refused_until_replaced_or_skipped() {
    let g = grouped().await;
    let (o, app) = (&g.o, &g.o.app);
    let lobby = playlist_as(app, &o.le, &o.lobby, "Lobby loop").await;
    let kitchen = playlist_as(app, &o.ke, &o.kitchen, "Kitchen loop").await;
    let (other, _) = pair_into(app, "Other", json!([o.kitchen])).await;
    // Kitchen's schedule on two screens.
    let mut theirs = daily(&kitchen, &[&g.back, &other], &[], "09:00", "11:00");
    theirs["title"] = json!("Breakfast");
    let r = app
        .call_as(&o.ke, "POST", "/v1/schedule", Some(theirs))
        .await
        .created();
    let theirs = id(&r);

    // Back conflict. Request refused. No changes.
    let mine = daily(&lobby, &[], &[&g.group], "10:00", "12:00");
    let preview = app
        .call_as(&o.le, "POST", "/v1/schedule/preview", Some(mine.clone()))
        .await
        .json();
    let previewed: Vec<&str> = preview["screens"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["screen_id"].as_str().unwrap())
        .collect();
    assert_eq!(previewed, [g.front.as_str()], "only screens they can see");
    let e = app
        .call_as(&o.le, "POST", "/v1/schedule", Some(mine.clone()))
        .await
        .conflict()
        .json();
    assert_eq!(e["code"], "schedule_conflict");
    assert_eq!(preview["conflicts"], e["conflicts"]);
    let c = &e["conflicts"][0];
    assert_eq!(c["entry_id"], theirs.as_str());
    // They can't see that entry or its playlist, so neither is named.
    assert!(c.get("title").is_none() && c.get("playlist_name").is_none());
    assert_eq!(c["kind"], "weekly");
    assert_eq!(c["screen_ids"], json!([g.back]));
    assert!(c["starts_at"].is_string() && c["ends_at"].is_string());
    let all = app.call("GET", "/v1/schedule", None).await.json();
    assert_eq!(all["entries"].as_array().unwrap().len(), 1);
    assert_eq!(
        entry_of(app, &theirs).await.unwrap()["screen_ids"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // Skip. New entry leaves screen alone.
    let mut skipping = mine.clone();
    skipping["resolution"] = json!("skip");
    let r = app
        .call_as(&o.le, "POST", "/v1/schedule", Some(skipping))
        .await
        .created();
    assert_eq!(r.json()["skip_screen_ids"], json!([g.back]));
    assert_eq!(r.json()["needs_resolution"], false);
    let skipped = id(&r);
    app.call("DELETE", &format!("/v1/schedule/{skipped}"), None)
        .await;

    // Replace is refused for an entry the caller can't edit : the older one is kitchen's.
    let mut replacing = mine.clone();
    replacing["resolution"] = json!("replace");
    let _r = app
        .call_as(&o.le, "POST", "/v1/schedule", Some(replacing.clone()))
        .await
        .conflict();
    // An org admin can. Only conflicting screen leaves older entry.
    let r = app
        .call("POST", "/v1/schedule", Some(replacing))
        .await
        .created();
    assert_eq!(r.json()["skip_screen_ids"], json!([]));
    let ours = id(&r);
    assert_eq!(
        entry_of(app, &theirs).await.unwrap()["screen_ids"],
        json!([other]),
        "the screen outside the target keeps it"
    );

    // Other screen. Older entry with nothing goes.
    let _r = app
        .call_as(
            &o.ke,
            "POST",
            "/v1/schedule",
            Some(daily(&kitchen, &[&other], &[], "10:00", "13:00")),
        )
        .await
        .conflict();
    let mut last = daily(&kitchen, &[&other], &[], "09:00", "13:00");
    last["resolution"] = json!("replace");
    let _r = app
        .call_as(&o.ke, "POST", "/v1/schedule", Some(last))
        .await
        .created();
    assert!(entry_of(app, &theirs).await.is_none());

    // Group member replaced. Keeps group. Skips member.
    let mut over = daily(&kitchen, &[&g.back], &[], "11:00", "11:30");
    let _r = app
        .call_as(&o.ke, "POST", "/v1/schedule", Some(over.clone()))
        .await
        .conflict();
    over["resolution"] = json!("replace");
    // The entry being trimmed is the lobby group's, which kitchen can't edit.
    let _r = app
        .call_as(&o.ke, "POST", "/v1/schedule", Some(over.clone()))
        .await
        .conflict();
    let _r = app.call("POST", "/v1/schedule", Some(over)).await.created();
    let kept = entry_of(app, &ours).await.unwrap();
    assert_eq!(kept["group_ids"], json!([g.group]));
    assert_eq!(kept["skip_screen_ids"], json!([g.back]));

    // Switching on or moving into taken slot refused.
    let mut off = daily(&lobby, &[&g.front], &[], "10:00", "10:30");
    off["enabled"] = json!(false);
    let r = app
        .call_as(&o.le, "POST", "/v1/schedule", Some(off))
        .await
        .created();
    let off = format!("/v1/schedule/{}", id(&r));
    let r = app
        .call_as(&o.le, "PATCH", &off, Some(json!({ "enabled": true })))
        .await
        .conflict();
    assert_eq!(r.json()["conflicts"][0]["entry_id"], ours.as_str());
    let _r = app
        .call_as(
            &o.le,
            "PUT",
            &off,
            Some(daily(&lobby, &[&g.front], &[], "10:15", "10:30")),
        )
        .await
        .conflict();
    let _r = app
        .call_as(
            &o.le,
            "PATCH",
            &off,
            Some(json!({ "enabled": true, "resolution": "replace" })),
        )
        .await
        .ok();
    assert_eq!(
        entry_of(app, &ours).await.unwrap()["skip_screen_ids"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    // One-offs sit above weekly without clashing.
    let _r = app
        .call_as(
            &o.le,
            "POST",
            "/v1/schedule",
            Some(
                json!({ "playlist_id": lobby, "screen_ids": [g.front], "kind": "once",
                "starts_at": at(1, 10), "ends_at": at(1, 11) }),
            ),
        )
        .await
        .created();
}

#[tokio::test]
async fn replacing_another_groups_background_needs_manage_rights() {
    let o = org().await;
    let app = &o.app;
    let (front, _) = pair_into(app, "Front", json!([o.lobby])).await;
    let a = id(&make_group(app, &app.token, "A", &[&o.lobby], &[&front])
        .await
        .created());
    let b = id(&make_group(app, &app.token, "B", &[&o.lobby], &[&front])
        .await
        .created());
    let one = playlist_as(app, &o.le, &o.lobby, "One").await;
    let two = playlist_as(app, &o.le, &o.lobby, "Two").await;
    app.call(
        "PATCH",
        &format!("/v1/screen-groups/{b}"),
        Some(json!({ "fallback_playlist_id": two })),
    )
    .await
    .ok();
    // A space editor can't rewrite another group's background...
    let r = app
        .call_as(
            &o.le,
            "PATCH",
            &format!("/v1/screen-groups/{a}"),
            Some(json!({ "fallback_playlist_id": one, "resolution": "replace" })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT, "{:?}", r.body);
    // ...but may skip the shared screen.
    app.call_as(
        &o.le,
        "PATCH",
        &format!("/v1/screen-groups/{a}"),
        Some(json!({ "fallback_playlist_id": one, "resolution": "skip" })),
    )
    .await
    .ok();
}

#[tokio::test]
async fn backgrounds_are_the_screens_own_then_a_groups() {
    let g = grouped().await;
    let (o, app) = (&g.o, &g.o.app);
    let own = playlist_as(app, &o.le, &o.lobby, "Own").await;
    let (shared, sha) = one_image(app, &o.le, &o.lobby, "Group background").await;
    let (newer, _) = one_image(app, &o.le, &o.lobby, "Second group").await;
    let both = format!("/v1/screen-groups/{}", g.group);
    let r = app
        .call_as(
            &o.lo,
            "PATCH",
            &both,
            Some(json!({ "fallback_playlist_id": shared })),
        )
        .await;
    assert_eq!(r.json()["reason"], "group_editor_required", "{:?}", r.body);
    let _r = app
        .call_as(
            &o.le,
            "PATCH",
            &both,
            Some(json!({ "fallback_playlist_id": shared })),
        )
        .await
        .ok();
    for token in [&g.front_token, &g.back_token] {
        assert_eq!(holds(app, token).await.1.as_deref(), Some(shared.as_str()));
    }
    assert_eq!(
        blob_status(app, &g.back_token, &sha).await,
        StatusCode::FOUND
    );
    // Screen's own wins.
    let _r = app
        .call(
            "PATCH",
            &format!("/v1/screens/{}", g.front),
            Some(json!({ "fallback_playlist_id": own })),
        )
        .await
        .ok();
    assert_eq!(
        holds(app, &g.front_token).await.1.as_deref(),
        Some(own.as_str())
    );

    // Other group. Conflict. Whole request. Resolve.
    let r = make_group(app, &app.token, "Back only", &[&o.lobby], &[&g.back]).await;
    let second = format!("/v1/screen-groups/{}", id(&r));
    let set = json!({ "name": "Renamed", "fallback_playlist_id": newer });
    let c = app
        .call("PATCH", &second, Some(set.clone()))
        .await
        .conflict()
        .json()["conflicts"][0]
        .clone();
    assert_eq!(
        (c["kind"].as_str(), c["group_id"].as_str()),
        (Some("background"), Some(g.group.as_str()))
    );
    assert_eq!(c["playlist_name"], "Group background");
    assert_eq!(c["screen_ids"], json!([g.back]));
    let now = app.call("GET", &second, None).await.json();
    assert_eq!(now["name"], "Back only");
    assert!(now.get("fallback_playlist_id").is_none());

    let mut skip = set.clone();
    skip["resolution"] = json!("skip");
    assert_eq!(
        app.call("PATCH", &second, Some(skip)).await.ok().json()["fallback_skip_screen_ids"],
        json!([g.back])
    );
    assert_eq!(
        holds(app, &g.back_token).await.1.as_deref(),
        Some(shared.as_str())
    );
    let mut replace = set;
    replace["resolution"] = json!("replace");
    assert_eq!(
        app.call("PATCH", &second, Some(replace)).await.ok().json()["fallback_skip_screen_ids"],
        json!([])
    );
    assert_eq!(
        holds(app, &g.back_token).await.1.as_deref(),
        Some(newer.as_str())
    );
    let first = app.call("GET", &both, None).await.json();
    assert_eq!(first["fallback_skip_screen_ids"], json!([g.back]));
    assert_eq!(first["fallback_playlist_id"], shared.as_str());
    assert_eq!(
        blob_status(app, &g.back_token, &sha).await,
        StatusCode::NOT_FOUND
    );

    // Second group. Flagged. Newest plays.
    app.call("PATCH", &second, Some(json!({ "screen_ids": [] })))
        .await;
    let (late, late_token) = pair_into(app, "Late", json!([o.kitchen])).await;
    app.call(
        "PATCH",
        &both,
        Some(json!({ "screen_ids": [g.front, late] })),
    )
    .await;
    let _r = app
        .call("PATCH", &second, Some(json!({ "screen_ids": [late] })))
        .await
        .ok();
    assert_eq!(
        holds(app, &late_token).await.1.as_deref(),
        Some(newer.as_str())
    );
    let flagged = |n: Value| {
        n.as_array()
            .unwrap()
            .iter()
            .filter(|n| n["kind"] == "background_conflict")
            .count()
    };
    assert_eq!(
        flagged(app.call("GET", "/v1/notices", None).await.json()),
        1
    );
    app.call(
        "PATCH",
        &second,
        Some(json!({ "fallback_playlist_id": null })),
    )
    .await;
    assert_eq!(
        flagged(app.call("GET", "/v1/notices", None).await.json()),
        0
    );
    assert_eq!(
        holds(app, &late_token).await.1.as_deref(),
        Some(shared.as_str())
    );
}

#[tokio::test]
async fn a_screen_joining_a_group_flags_clashes_and_the_screens_own_entry_wins() {
    let g = grouped().await;
    let (o, app) = (&g.o, &g.o.app);
    let both = format!("/v1/screen-groups/{}", g.group);
    app.call("PATCH", &both, Some(json!({ "screen_ids": [g.front] })))
        .await;
    let lobby = playlist_as(app, &o.le, &o.lobby, "Group").await;
    let kitchen = playlist_as(app, &o.ke, &o.kitchen, "Own").await;
    let (start, end) = around_now();
    let own = id(&app
        .call_as(
            &o.ke,
            "POST",
            "/v1/schedule",
            Some(daily(&kitchen, &[&g.back], &[], &start, &end)),
        )
        .await);
    // Group newer. No clash. Screen outside.
    let group = id(&app
        .call_as(
            &o.le,
            "POST",
            "/v1/schedule",
            Some(daily(&lobby, &[], &[&g.group], &start, &end)),
        )
        .await);
    let r = app
        .call(
            "PATCH",
            &both,
            Some(json!({ "screen_ids": [g.front, g.back] })),
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "membership changes never fail");
    for entry in [&own, &group] {
        assert_eq!(
            entry_of(app, entry).await.unwrap()["needs_resolution"],
            true
        );
    }
    assert!(app
        .call_as(&o.ke, "GET", "/v1/notices", None)
        .await
        .json()
        .to_string()
        .contains("schedule_conflict"));
    assert_eq!(
        holds(app, &g.back_token).await.1.as_deref(),
        Some(kitchen.as_str()),
        "naming the screen beats naming a group"
    );
    app.call("PATCH", &both, Some(json!({ "screen_ids": [g.front] })))
        .await;
    for entry in [&own, &group] {
        assert_eq!(
            entry_of(app, entry).await.unwrap()["needs_resolution"],
            false
        );
    }
}

#[tokio::test]
async fn operators_override_and_command_through_a_group() {
    let g = grouped().await;
    let (o, app) = (&g.o, &g.o.app);
    let (playlist, sha) = one_image(app, &o.le, &o.lobby, "Urgent").await;
    let body = json!({ "group_ids": [g.group], "playlist_id": playlist });
    // Outside Lobby can't name. Group reaches.
    let _r = app
        .call_as(
            &o.lo,
            "POST",
            "/v1/screens/overrides",
            Some(json!({ "screen_ids": [g.back], "playlist_id": playlist })),
        )
        .await
        .not_found();
    let r = app
        .call_as(&o.ke, "POST", "/v1/screens/overrides", Some(body.clone()))
        .await;
    assert_eq!(r.json()["reason"], "group_not_visible", "{:?}", r.body);
    let r = app
        .call_as(&o.lo, "POST", "/v1/screens/overrides", Some(body))
        .await
        .ok();
    assert_eq!(r.json()["warnings"], json!([]));
    assert_eq!(r.json()["screen_ids"].as_array().unwrap().len(), 2);
    assert_eq!(
        ids(&r.json()["screens"]),
        std::slice::from_ref(&g.front),
        "only the screens they can see come back in full"
    );
    for token in [&g.front_token, &g.back_token] {
        assert_eq!(
            holds(app, token).await.1.as_deref(),
            Some(playlist.as_str())
        );
    }
    assert_eq!(
        blob_status(app, &g.back_token, &sha).await,
        StatusCode::FOUND
    );
    let back = app
        .call("GET", &format!("/v1/screens/{}", g.back), None)
        .await
        .json();
    assert_eq!(back["override"]["group_id"], g.group.as_str());

    // Members. Group. Operator.
    let r = app
        .call_as(
            &o.lo,
            "POST",
            "/v1/screens/commands",
            Some(json!({ "group_ids": [g.group], "command": { "name": "next" } })),
        )
        .await;
    assert_eq!(
        r.json()["offline"].as_array().unwrap().len(),
        2,
        "{:?}",
        r.body
    );
    let _r = app
        .call_as(
            &o.lo,
            "POST",
            &format!("/v1/screens/{}/command", g.back),
            Some(json!({ "name": "next" })),
        )
        .await
        .not_found();

    // Leaving. Group override.
    let both = format!("/v1/screen-groups/{}", g.group);
    app.call("PATCH", &both, Some(json!({ "screen_ids": [g.front] })))
        .await;
    assert_eq!(
        blob_status(app, &g.back_token, &sha).await,
        StatusCode::NOT_FOUND
    );
    let back = app
        .call("GET", &format!("/v1/screens/{}", g.back), None)
        .await
        .json();
    assert!(back.get("override").is_none(), "{back}");
    let _r = app
        .call_as(
            &o.lo,
            "POST",
            "/v1/screens/overrides",
            Some(json!({ "group_ids": [g.group], "clear": true })),
        )
        .await
        .ok();
    assert!(holds(app, &g.front_token).await.1.is_none());
}

#[tokio::test]
async fn deleted_screens_and_spaces_leave_groups_tidy() {
    let g = grouped().await;
    let (o, app) = (&g.o, &g.o.app);
    let playlist = playlist_as(app, &o.le, &o.lobby, "P").await;
    let mut body = daily(&playlist, &[&g.front], &[&g.group], "09:00", "10:00");
    body["skip_screen_ids"] = json!([g.back]);
    let entry = id(&app.call("POST", "/v1/schedule", Some(body)).await);
    app.call("DELETE", &format!("/v1/screens/{}", g.back), None)
        .await;
    assert_eq!(
        entry_of(app, &entry).await.unwrap()["skip_screen_ids"],
        json!([])
    );
    app.call("DELETE", &format!("/v1/screens/{}", g.front), None)
        .await;
    let left = entry_of(app, &entry).await.unwrap();
    assert_eq!(left["screen_ids"], json!([]), "the group is still a target");

    // Space. Own group. No other space.
    app.call("DELETE", &format!("/v1/playlists/{playlist}"), None)
        .await;
    let extra = app.new_space(json!({ "name": "Extra" })).await;
    let group = id(&make_group(app, &app.token, "Only extra", &[&extra], &[]).await);
    let _r = app
        .call("DELETE", &format!("/v1/spaces/{extra}"), None)
        .await
        .no_content();
    for id in [group, format!("space:{extra}")] {
        let _r = app
            .call("GET", &format!("/v1/screen-groups/{id}"), None)
            .await
            .not_found();
    }
}

#[tokio::test]
async fn the_picker_counts_items_and_playlists() {
    let app = App::new().await;
    let g = app.space().await;
    let (image, _) = app.media(&g, "image", "image/png", b"count-1").await;
    let item = json!({ "kind": "image", "media_id": image });
    let folder = app
        .call(
            "POST",
            "/v1/playlist-folders",
            Some(json!({ "space_id": g, "name": "Sermons" })),
        )
        .await
        .created()
        .id();
    let mk = |name: &str, folder: Option<&str>, items: Value| {
        let mut b = json!({ "space_id": g, "name": name, "items": items });
        if let Some(f) = folder {
            b["folder_id"] = json!(f);
        }
        app.call("POST", "/v1/playlists", Some(b))
    };
    let _a = mk("A", Some(&folder), json!([item, item])).await.created();
    assert_eq!(
        mk("B", Some(&folder), json!([item])).await.status,
        StatusCode::CREATED
    );
    assert_eq!(mk("C", None, json!([])).await.status, StatusCode::CREATED);

    let (_screen, token) = pair_into(&app, "Front", json!([g])).await;
    let tree = app.get_as(&token, "/v1/device/playlists").await;
    let space = &tree[0];
    assert_eq!(space["kind"], "space");
    assert_eq!(space["playlist_count"], 3);
    assert!(space.get("item_count").is_none());
    let kids = space["children"].as_array().unwrap();
    let f = kids.iter().find(|k| k["kind"] == "folder").unwrap();
    assert_eq!(f["playlist_count"], 2);
    let count = |n: &Value, name: &str| {
        n["children"]
            .as_array()
            .unwrap()
            .iter()
            .find(|k| k["name"] == name)
            .unwrap()["item_count"]
            .clone()
    };
    assert_eq!(count(f, "A"), 2);
    assert_eq!(count(f, "B"), 1);
    assert_eq!(count(space, "C"), 0);
    assert!(f["children"][0].get("playlist_count").is_none());
    // Picker. Counts.
    let m = app
        .call_as(&token, "GET", "/v1/device/manifest", None)
        .await
        .json();
    assert_eq!(m["picker"][0]["playlist_count"], 3);
}

#[tokio::test]
async fn schedule_dates_stay_in_a_sane_range() {
    let app = App::new().await;
    let g = app.space().await;
    let (a, _) = pair(&app, &g, "Hall", None).await;
    let weekly = || {
        json!({
            "playlist_id": null, "screen_ids": [a], "kind": "weekly",
            "days": [1, 2, 3], "start_time": "08:00", "end_time": "09:00",
        })
    };
    let id = id(&app.call("POST", "/v1/schedule", Some(weekly())).await);
    let url = format!("/v1/schedule/{id}");
    let patch = |dates: Value| app.call("PATCH", &url, Some(json!({ "skip_add": dates })));
    for far in ["+262142-12-31", "2201-01-01", "1999-12-31"] {
        let r = patch(json!([far])).await;
        assert_eq!(r.unprocessable().error_code(), "invalid_schedule", "{far}");
    }
    patch(json!(["2200-12-31", "2000-01-01"])).await.ok();
    let mut body = weekly();
    body["starts_on"] = json!("9999-01-01");
    app.call("POST", "/v1/schedule", Some(body))
        .await
        .unprocessable();

    // A far-off date stored before this check is skipped; clash checks still run.
    sqlx::query("UPDATE schedule_entries SET skip_dates = '[\"+262142-12-31\"]' WHERE id = ?")
        .bind(&id)
        .execute(&app.state.db)
        .await
        .unwrap();
    app.call("POST", "/v1/schedule", Some(weekly()))
        .await
        .expect(StatusCode::CONFLICT);
    patch(json!(["2027-01-04"])).await.ok();

    // At most 500 skip dates stay on an entry.
    let start = chrono::NaiveDate::from_ymd_opt(2030, 1, 1).unwrap();
    let dates: Vec<String> = (0..501)
        .map(|n| {
            (start + chrono::Duration::days(n))
                .format("%Y-%m-%d")
                .to_string()
        })
        .collect();
    let r = patch(json!(dates)).await;
    assert_eq!(r.unprocessable().json()["reason"], "too_many_skip_dates");
}

#[tokio::test]
async fn a_screen_that_changes_spaces_leaves_the_groups_of_its_old_space() {
    let o = org().await;
    let app = &o.app;
    let (screen, _) = pair_into(app, "Hall", json!([o.lobby])).await;
    let group = |name: &str, spaces: Value| {
        let body = json!({ "name": name, "space_ids": spaces, "screen_ids": [screen] });
        async move { id(&app.call("POST", "/v1/screen-groups", Some(body)).await) }
    };
    let lobby_only = group("Lobby only", json!([o.lobby])).await;
    let both = group("Both", json!([o.lobby, o.kitchen])).await;
    app.put_screen(&screen, &[&o.kitchen]).await;
    let members: Vec<String> =
        sqlx::query_scalar("SELECT group_id FROM screen_group_screens WHERE screen_id = ?")
            .bind(&screen)
            .fetch_all(&app.state.db)
            .await
            .unwrap();
    assert_eq!(
        members,
        std::slice::from_ref(&both),
        "left {lobby_only}, kept the group that still has it"
    );
}

#[tokio::test]
async fn a_shared_screen_does_not_name_another_space_s_playlists() {
    let o = org().await;
    let app = &o.app;
    let (screen, _) = pair_into(app, "Shared", json!([o.lobby, o.kitchen])).await;
    let (secret, _) = one_image(app, &app.token, &o.kitchen, "Layoffs").await;
    let (mine, _) = one_image(app, &o.le, &o.lobby, "Welcome").await;
    let (start, end) = around_now();
    app.call(
        "POST",
        "/v1/schedule",
        Some(daily(&secret, &[&screen], &[], &start, &end)),
    )
    .await
    .created();

    let now = chrono::Utc::now();
    let z = |d: chrono::DateTime<chrono::Utc>| d.format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let timeline = format!(
        "/v1/schedule/timeline?from={}&to={}",
        z(now),
        z(now + chrono::Duration::days(1))
    );
    for path in ["/v1/schedule", timeline.as_str()] {
        let seen = app.get_as(&o.le, path).await.to_string();
        assert!(!seen.contains("Layoffs"), "{path}: {seen}");
        assert!(
            app.get(path).await.to_string().contains("Layoffs"),
            "{path}"
        );
    }
    let entry = daily(&mine, &[&screen], &[], &start, &end);
    for (path, status) in [
        ("/v1/schedule", StatusCode::CONFLICT),
        ("/v1/schedule/preview", StatusCode::OK),
    ] {
        let r = app.call_as(&o.le, "POST", path, Some(entry.clone())).await;
        assert_eq!(r.status, status, "{:?}", r.body);
        assert_eq!(r.json()["conflicts"][0]["screen_ids"], json!([screen]));
        assert!(!r.json().to_string().contains("Layoffs"), "{:?}", r.body);
    }

    let mut long = entry;
    long["title"] = json!("t".repeat(201));
    long["resolution"] = json!("replace");
    let r = app
        .call("POST", "/v1/schedule", Some(long))
        .await
        .unprocessable();
    assert_eq!(r.json()["reason"], "title_too_long");
}
