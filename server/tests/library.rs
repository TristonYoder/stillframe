//! Media, folders, uploads, storage, playlists, soundtracks and reconciliation.

mod common;
use common::*;

#[tokio::test]
async fn blobs_are_served_by_signed_redirect_and_never_accepted() {
    let app = App::new().await;
    let g = app.space().await;
    let data: Vec<u8> = (0..=255u8).cycle().take(1000).collect();
    let (_, sha) = app.media(&g, "image", "image/png", &data).await;
    let uri = format!("/v1/blobs/{sha}");

    for method in ["GET", "HEAD"] {
        let r = app.call(method, &uri, None).await.found();
        assert_eq!(r.headers[header::CACHE_CONTROL], "no-store");
        let url = r.headers[header::LOCATION].to_str().unwrap();
        assert!(url.starts_with(&app.endpoint) && url.contains("X-Amz-Signature"));
    }
    assert_eq!(app.blob(&sha).await.unwrap(), data);
    assert_eq!(app.blob(&"0".repeat(64)).await, None);

    let _r = app
        .send(
            "GET",
            &format!("{uri}?token={}", app.token),
            None,
            &[],
            Body::empty(),
            false,
        )
        .await
        .found();
    let _r = app.public("GET", &uri).await.unauthorized();

    // The server takes no bytes.
    let _r = app
        .send(
            "PUT",
            &uri,
            Some(&app.token),
            &[],
            Body::from(data.clone()),
            false,
        )
        .await
        .expect(StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn media_lifecycle_and_delete_conflict() {
    let app = App::new().await;
    let g = app.space().await;
    let folder = app.folder(&g).await;

    let missing = "a".repeat(64);
    let r = app
        .call("POST", "/v1/media", Some(json!({ "folder_id": folder, "name": "x.mp4", "kind": "video", "sha256": missing, "mime": "video/mp4" })))
        .await.unprocessable();
    assert_eq!(r.json()["code"], "blob_missing");

    let (media_id, sha) = app.media(&g, "video", "video/mp4", b"video-bytes").await;
    assert_eq!(app.blob(&sha).await.unwrap(), b"video-bytes");
    let r = app
        .call(
            "PATCH",
            &format!("/v1/media/{media_id}"),
            Some(json!({ "name": "Renamed.mp4" })),
        )
        .await;
    assert_eq!(r.json()["name"], "Renamed.mp4");
    assert_eq!(r.json()["path"], format!("f-{g}/Renamed.mp4"));
    assert_eq!(r.json()["size"], 11);
    let r = app
        .call("GET", &format!("/v1/media?space_id={g}&kind=video"), None)
        .await;
    assert_eq!(r.json().as_array().unwrap().len(), 1);

    let pid = app
        .call("POST", "/v1/playlists", Some(json!({ "space_id": g, "name": "P", "items": [{ "kind": "video", "media_id": media_id }] })))
        .await.created().id();

    let r = app
        .call("GET", &format!("/v1/media/{media_id}/usage"), None)
        .await;
    assert_eq!(r.json()["playlists"][0]["id"], pid.as_str());
    assert_eq!(r.json()["playlists"][0]["items"], 1);

    // Deleting a file in use keeps it as missing. The playlist keeps the item.
    let _r = app
        .call("DELETE", &format!("/v1/media/{media_id}"), None)
        .await
        .no_content();
    app.empty_trash().await;
    let r = app
        .call("GET", &format!("/v1/media/{media_id}"), None)
        .await;
    assert_eq!(r.json()["missing"], true);
    assert!(r.json().get("folder_id").is_none());
    assert_eq!(app.blob(&sha).await, None);
    assert!(app.store.lock().unwrap().is_empty());
    let r = app.call("GET", &format!("/v1/playlists/{pid}"), None).await;
    assert_eq!(r.json()["version"], 2);
    let r = app
        .call("DELETE", &format!("/v1/media/{media_id}"), None)
        .await;
    assert_eq!(r.json()["code"], "media_missing");

    // Once no playlist uses it, the record goes too.
    app.call("DELETE", &format!("/v1/playlists/{pid}"), None)
        .await;
    app.empty_trash().await;
    let _r = app
        .call("GET", &format!("/v1/media/{media_id}"), None)
        .await
        .not_found();
}

#[tokio::test]
async fn playlists_are_validated_versioned_and_deleted() {
    let app = App::new().await;
    let g = app.space().await;
    let (v1, _) = app.media(&g, "video", "video/mp4", b"v1").await;
    let (v2, _) = app.media(&g, "video", "video/mp4", b"v2").await;
    let (img, _) = app.media(&g, "image", "image/png", b"i1").await;
    let (aud, _) = app.media(&g, "audio", "audio/mp4", b"a1").await;

    let pl = app
        .call(
            "POST",
            "/v1/playlists",
            Some(json!({ "space_id": g, "name": "P", "items": [
                { "kind": "video", "media_id": v1 },
                { "kind": "image", "media_id": img },
            ]})),
        )
        .await
        .created()
        .json();
    assert_eq!(pl["version"], 1);
    assert_eq!(pl["loop"], true);
    assert_eq!(pl["defaults"]["then"], "hold");
    assert_eq!(pl["defaults"]["while_waiting"], "hold_last_frame");
    assert_eq!(
        pl["defaults"]["transition"],
        json!({ "type": "dissolve", "duration_ms": 1000 })
    );
    assert_eq!(pl["defaults"]["image_duration_ms"], 10000);
    assert_eq!(pl["defaults"]["clip_audio"], "duck_bed");
    let pid = pl["id"].as_str().unwrap();
    let ids: Vec<String> = pl["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ids.len(), 2);

    // A soundtrack in the same space for cue tests.
    let st = app
        .call(
            "POST",
            "/v1/soundtracks",
            Some(json!({
                "space_id": g, "name": "Lobby", "tracks": [aud], "volume": 0.7
            })),
        )
        .await
        .created()
        .json();
    let sid = st["id"].as_str().unwrap();

    let update = |base: i64, items: Value, soundtrack: Value| {
        json!({
            "base_version": base, "name": "P2", "loop": false,
            "defaults": pl["defaults"], "items": items, "soundtrack": soundtrack
        })
    };
    let items = json!([
        { "id": ids[0], "kind": "video", "media_id": v1, "soundtrack": { "mode": "set", "soundtrack_id": sid, "volume": 0.5 } },
        { "id": ids[1], "kind": "image", "media_id": img },
        { "kind": "video", "media_id": v2, "soundtrack": { "mode": "off" } },
    ]);
    let v = app
        .call(
            "PUT",
            &format!("/v1/playlists/{pid}"),
            Some(update(
                1,
                items.clone(),
                json!({ "mode": "set", "soundtrack_id": sid }),
            )),
        )
        .await
        .ok()
        .json();
    assert_eq!(v["version"], 2);
    assert_eq!(v["loop"], false);
    assert_eq!(v["items"][0]["id"], ids[0]);
    assert!(v["items"][2]["id"].is_string());
    assert_eq!(v["soundtrack"]["mode"], "set");
    assert_eq!(v["soundtrack"]["soundtrack_id"], sid);
    assert_eq!(v["items"][0]["soundtrack"]["volume"], 0.5);
    assert_eq!(v["items"][2]["soundtrack"]["mode"], "off");

    let e = app
        .call(
            "PUT",
            &format!("/v1/playlists/{pid}"),
            Some(update(
                1,
                items.clone(),
                json!({ "mode": "set", "soundtrack_id": sid }),
            )),
        )
        .await
        .conflict()
        .json();
    assert_eq!(e["code"], "version_conflict");
    assert_eq!(e["current"]["version"], 2);

    let bad_kind = json!([{ "kind": "image", "media_id": v1 }]);
    let r = app
        .call(
            "PUT",
            &format!("/v1/playlists/{pid}"),
            Some(update(
                2,
                bad_kind,
                json!({ "mode": "set", "soundtrack_id": sid }),
            )),
        )
        .await
        .unprocessable();
    assert_eq!(r.json()["reason"], "media_kind");
    assert_eq!(r.json()["params"]["expected"], "image");

    let r = app
        .call("GET", &format!("/v1/playlists?space_id={g}"), None)
        .await;
    assert_eq!(r.json()[0]["item_count"], 3);
    assert!(r.json()[0]["total_bytes"].as_i64().unwrap() > 0);
}

#[tokio::test]
async fn playlist_previews_list_the_first_four_distinct_images_and_videos() {
    let app = App::new().await;
    let g = app.space().await;
    let (mut i, mut v) = (vec![], vec![]);
    for n in 0..6 {
        let data = format!("i{n}");
        i.push(app.media(&g, "image", "image/png", data.as_bytes()).await.0);
    }
    for n in 0..3 {
        let data = format!("v{n}");
        v.push(app.media(&g, "video", "video/mp4", data.as_bytes()).await.0);
    }
    let (gone, _) = app.media(&g, "image", "image/png", b"pg").await;
    let video = |n: usize| json!({ "kind": "video", "media_id": v[n] });
    let image = |n: usize| json!({ "kind": "image", "media_id": i[n] });
    let lost = json!({ "kind": "image", "media_id": gone });
    let pages = |p: &[&String]| json!({ "kind": "sequence", "pages": p });

    let cases = [
        ("no items", json!([]), vec![]),
        ("one item", json!([video(0)]), vec![&v[0]]),
        (
            "three items",
            json!([video(0), image(1), video(2)]),
            vec![&v[0], &i[1], &v[2]],
        ),
        (
            "capped at four, in order",
            json!([video(0), image(0), video(1), image(1), video(2), image(2)]),
            vec![&v[0], &i[0], &v[1], &i[1]],
        ),
        (
            "repeats appear once",
            json!([video(0), image(0), video(0), pages(&[&i[0]]), image(1)]),
            vec![&v[0], &i[0], &i[1]],
        ),
        (
            "missing media is skipped",
            json!([image(0), lost, image(1)]),
            vec![&i[0], &i[1]],
        ),
        (
            "a sequence gives its first pages",
            json!([pages(&[&i[0], &i[1], &i[2], &i[3], &i[4], &i[5]])]),
            vec![&i[0], &i[1], &i[2], &i[3]],
        ),
        (
            "a video then a sequence",
            json!([video(0), pages(&[&i[0], &i[1], &i[2], &i[3]])]),
            vec![&v[0], &i[0], &i[1], &i[2]],
        ),
        (
            "a missing page is skipped",
            json!([pages(&[&i[0], &gone, &i[1], &i[2], &i[3]])]),
            vec![&i[0], &i[1], &i[2], &i[3]],
        ),
        (
            "repeats across sequences appear once",
            json!([
                image(0),
                pages(&[&i[0], &i[1], &i[2]]),
                video(0),
                pages(&[&i[1], &i[3]])
            ]),
            vec![&i[0], &i[1], &i[2], &v[0]],
        ),
    ];
    let mut made = vec![];
    for (name, items, want) in cases {
        let id = app.playlist(&app.token, &g, name, items).await;
        made.push((id, name, json!(want)));
    }
    app.call("DELETE", &format!("/v1/media/{gone}"), None)
        .await
        .no_content();

    let list = app.get(&format!("/v1/playlists?space_id={g}")).await;
    let list = list.as_array().unwrap();
    for (id, name, want) in &made {
        let p = list.iter().find(|p| p["id"] == *id).expect(name);
        assert_eq!(&p["preview_media_ids"], want, "{name}");
    }
}

#[tokio::test]
async fn playlist_soundtrack_cues() {
    let o = org().await;
    let app = &o.app;
    let (img, _) = app.media(&o.lobby, "image", "image/png", b"img").await;
    let (aud, _) = app.media(&o.lobby, "audio", "audio/mp4", b"aud").await;
    let st = app
        .call_as(
            &o.le,
            "POST",
            "/v1/soundtracks",
            Some(json!({
                "space_id": o.lobby, "name": "Lobby music", "tracks": [aud]
            })),
        )
        .await
        .created()
        .json();
    let sid = st["id"].as_str().unwrap().to_string();

    // create with playlist-level and item-level cues
    let pl = app.call_as(&o.le, "POST", "/v1/playlists", Some(json!({
        "space_id": o.lobby, "name": "Cue", "soundtrack": { "mode": "set", "soundtrack_id": sid, "volume": 0.4 },
        "items": [
            { "kind": "image", "media_id": img, "soundtrack": { "mode": "off" } },
            { "kind": "image", "media_id": img, "soundtrack": { "mode": "inherit" } }
        ]
    }))).await.created().json();
    let pid = pl["id"].as_str().unwrap().to_string();
    assert_eq!(pl["soundtrack"]["soundtrack_id"], sid);
    assert_eq!(pl["items"][0]["soundtrack"]["mode"], "off");
    // inherit is the default and is omitted from responses.
    assert!(pl["items"][1].get("soundtrack").is_none());

    // update keeps version bump
    let upd = app
        .call_as(
            &o.le,
            "PUT",
            &format!("/v1/playlists/{pid}"),
            Some(json!({
                "base_version": 1, "name": "Cue", "loop": true, "defaults": pl["defaults"],
                "items": pl["items"], "soundtrack": { "mode": "set", "soundtrack_id": sid }
            })),
        )
        .await
        .ok()
        .json();
    assert_eq!(upd["version"], 2);

    // unknown soundtrack
    let r = app.call_as(&o.le, "POST", "/v1/playlists", Some(json!({
        "space_id": o.lobby, "name": "Bad", "soundtrack": { "mode": "set", "soundtrack_id": "00000000-0000-4000-8000-000000000099" },
        "items": [{ "kind": "image", "media_id": img }]
    }))).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(r.json()["reason"], "soundtrack_unknown");

    // other-space soundtrack
    let (aud2, _) = app.media(&o.kitchen, "audio", "audio/mp4", b"aud2").await;
    let other = app
        .call_as(
            &o.ke,
            "POST",
            "/v1/soundtracks",
            Some(json!({
                "space_id": o.kitchen, "name": "Kitchen music", "tracks": [aud2]
            })),
        )
        .await
        .created()
        .json();
    let r = app.call_as(&o.le, "POST", "/v1/playlists", Some(json!({
        "space_id": o.lobby, "name": "Bad2", "soundtrack": { "mode": "set", "soundtrack_id": other["id"] },
        "items": [{ "kind": "image", "media_id": img }]
    }))).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(r.json()["reason"], "soundtrack_wrong_space");

    // volume out of range
    let r = app.call_as(&o.le, "POST", "/v1/playlists", Some(json!({
        "space_id": o.lobby, "name": "Bad3", "soundtrack": { "mode": "set", "soundtrack_id": sid, "volume": 2.0 },
        "items": [{ "kind": "image", "media_id": img }]
    }))).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(r.json()["reason"], "soundtrack_cue_volume");

    // inherit with an id
    let r = app.call_as(&o.le, "POST", "/v1/playlists", Some(json!({
        "space_id": o.lobby, "name": "Bad4",
        "items": [{ "kind": "image", "media_id": img, "soundtrack": { "mode": "inherit", "soundtrack_id": sid } }]
    }))).await;
    assert_eq!(r.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(r.json()["reason"], "soundtrack_cue_invalid");

    // delete referenced soundtrack gives 409 with playlists listed
    let r = app
        .call_as(&o.le, "DELETE", &format!("/v1/soundtracks/{sid}"), None)
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    let e = r.json();
    assert_eq!(e["code"], "soundtrack_in_use");
    assert_eq!(e["params"]["playlists"][0]["id"], pid);

    // deleting the playlist first then succeeds
    let _r = app
        .call_as(&o.le, "DELETE", &format!("/v1/playlists/{pid}"), None)
        .await
        .no_content();
    let _r = app
        .call_as(&o.le, "DELETE", &format!("/v1/soundtracks/{sid}"), None)
        .await
        .no_content();
}

#[tokio::test]
async fn playlist_copy_soundtrack_cues() {
    let o = org().await;
    let app = &o.app;
    let (img, _) = app.media(&o.lobby, "image", "image/png", b"img").await;
    let (aud, _) = app.media(&o.lobby, "audio", "audio/mp4", b"aud").await;
    let st = app
        .call_as(
            &o.le,
            "POST",
            "/v1/soundtracks",
            Some(json!({
                "space_id": o.lobby, "name": "Lobby music", "tracks": [aud]
            })),
        )
        .await
        .created()
        .json();
    let sid = st["id"].as_str().unwrap().to_string();
    let pl = app.call_as(&o.le, "POST", "/v1/playlists", Some(json!({
        "space_id": o.lobby, "name": "Cue", "soundtrack": { "mode": "set", "soundtrack_id": sid },
        "items": [{ "kind": "image", "media_id": img }]
    }))).await.created().json();
    let pid = pl["id"].as_str().unwrap();

    // same-space copy keeps cue
    let same = app
        .call_as(
            &o.le,
            "POST",
            &format!("/v1/playlists/{pid}/copy"),
            Some(json!({
                "space_id": o.lobby, "name": "Cue copy"
            })),
        )
        .await
        .created()
        .json();
    assert_eq!(same["soundtrack"]["soundtrack_id"], sid);

    // cross-space copy duplicates soundtrack and rewrites cue
    let org_editor = o.idp.token("u-org-editor", &["editors"]);
    let cross = app
        .call_as(
            &org_editor,
            "POST",
            &format!("/v1/playlists/{pid}/copy"),
            Some(json!({
                "space_id": o.kitchen
            })),
        )
        .await
        .created()
        .json();
    let new_sid = cross["soundtrack"]["soundtrack_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(new_sid, sid);
    let new_st = app
        .get_as(&org_editor, &format!("/v1/soundtracks/{new_sid}"))
        .await;
    assert_eq!(new_st["space_id"], o.kitchen.as_str());
    assert_ne!(new_st["tracks"][0], aud);
}

#[tokio::test]
async fn media_stays_in_its_space_until_copied_or_moved() {
    let o = org().await;
    let app = &o.app;
    let org_editor = o.idp.token("u-org-editor", &["editors"]);

    let _r = folder_as(app, &o.le, &o.kitchen, None, "Mine")
        .await
        .not_found();
    let shared = id(&folder_as(app, &o.le, &o.lobby, None, "Shared").await);
    let loops = id(&folder_as(app, &o.le, &o.lobby, Some(&shared), "Loops").await);
    assert_eq!(
        folder_as(app, &o.lo, &o.lobby, Some(&shared), "Nope")
            .await
            .status,
        StatusCode::FORBIDDEN
    );
    let other = id(&folder_as(app, &o.ke, &o.kitchen, None, "Theirs").await);
    let r = folder_as(app, &app.token, &o.kitchen, Some(&shared), "Cross").await;
    assert_eq!(r.json()["reason"], "parent_other_space");
    let r = app
        .call_as(&o.lo, "GET", "/v1/media-folders", None)
        .await
        .json();
    let access: Vec<(&str, &str)> = r
        .as_array()
        .unwrap()
        .iter()
        .map(|f| (f["path"].as_str().unwrap(), f["access"].as_str().unwrap()))
        .collect();
    assert_eq!(access, vec![("Shared", "view"), ("Shared/Loops", "view")]);

    let r = file_as(app, &o.le, &loops, "Welcome.png", b"welcome").await;
    let media = id(&r);
    assert_eq!(r.json()["space_id"], o.lobby.as_str());
    assert!(r.json().get("object_key").is_none());
    let key = object_key(app, &media).await;
    assert!(
        key.starts_with(&format!("spaces/{}/", o.lobby)) && key.ends_with("/Welcome.png"),
        "{key}"
    );
    let r = file_as(app, &o.le, &loops, "welcome.PNG", b"other").await;
    assert_eq!(r.conflict().error_code(), "name_taken");
    for (method, path) in [
        ("GET", format!("/v1/media/{media}")),
        ("DELETE", format!("/v1/media/{media}")),
        ("GET", format!("/v1/media-folders/{loops}")),
    ] {
        let r = app.call_as(&o.ke, method, &path, None).await;
        assert_eq!(r.status, StatusCode::NOT_FOUND, "{path}");
    }
    let _r = app
        .call_as(&o.lo, "DELETE", &format!("/v1/media/{media}"), None)
        .await
        .forbidden();

    // Playlist uses only own-space media, even org admin.
    let item = json!([{ "kind": "image", "media_id": media }]);
    for token in [&o.ke, &app.token, &org_editor] {
        let r = app
            .call_as(
                token,
                "POST",
                "/v1/playlists",
                Some(json!({ "space_id": o.kitchen, "name": "No", "items": item })),
            )
            .await;
        assert_eq!(r.json()["reason"], "media_unreachable", "{:?}", r.body);
    }
    let lp = app
        .playlist(&o.le, &o.lobby, "Lobby loop", item.clone())
        .await;

    // Move refused while old-space playlists use file. Copy shares.
    let r = app
        .call(
            "PATCH",
            &format!("/v1/media/{media}"),
            Some(json!({ "folder_id": other })),
        )
        .await;
    assert_eq!(r.json()["code"], "media_in_use", "{:?}", r.body);
    assert_eq!(r.json()["params"]["playlist_ids"], json!([lp]));
    let copy = format!("/v1/media/{media}/copy");
    let into = Some(json!({ "folder_id": other }));
    let r = app.call_as(&o.le, "POST", &copy, into.clone()).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "no role in Kitchen");
    let r = app.call_as(&o.ke, "POST", &copy, into.clone()).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "can't see the file");
    let r = app
        .call_as(&org_editor, "POST", &copy, into.clone())
        .await
        .created();
    assert_eq!(r.json()["space_id"], o.kitchen.as_str());
    assert_eq!(r.json()["path"], "Theirs/Welcome.png");
    let copied = id(&r);
    assert_eq!(object_key(app, &copied).await, key);
    assert_eq!(app.store.lock().unwrap().len(), 1, "no new object");
    // Second copy in same folder gets another name.
    let r = app.call("POST", &copy, into).await;
    assert_eq!(r.json()["name"], "Welcome 2.png", "{:?}", r.body);
    let again = id(&r);
    for space in [&o.lobby, &o.kitchen] {
        let r = app.call("GET", &format!("/v1/spaces/{space}"), None).await;
        assert_eq!(
            r.json()["used_bytes"],
            7,
            "shared rows count once in a space"
        );
    }

    // Usage shows playlists.
    let u = app
        .call_as(
            &o.le,
            "GET",
            &format!("/v1/media-folders/{shared}/usage"),
            None,
        )
        .await
        .json();
    assert_eq!(u["media_count"], 1);
    assert_eq!(u["playlists"][0]["name"], "Lobby loop");
    assert_eq!(u["playlists"][0]["space_id"], o.lobby.as_str());
    assert_eq!(u["playlists"][0]["member"], true);

    // Folder rename/move changes display path, not object.
    let _r = app
        .call_as(
            &o.le,
            "PATCH",
            &format!("/v1/media-folders/{shared}"),
            Some(json!({ "name": "Common" })),
        )
        .await
        .ok();
    let r = app.call("GET", &format!("/v1/media/{media}"), None).await;
    assert_eq!(r.json()["path"], "Common/Loops/Welcome.png");
    assert_eq!(object_key(app, &media).await, key);
    assert!(stored(app, &key).is_some());
    let r = app
        .call(
            "PATCH",
            &format!("/v1/media-folders/{shared}"),
            Some(json!({ "parent_id": other })),
        )
        .await;
    assert_eq!(r.json()["reason"], "move_invalid");

    // Deleting Lobby folder. File missing there. Copies keep object.
    let _r = app
        .call_as(
            &org_editor,
            "DELETE",
            &format!("/v1/media-folders/{loops}"),
            None,
        )
        .await
        .no_content();
    app.empty_trash().await;
    assert_eq!(
        app.call_as(&o.le, "GET", &format!("/v1/media/{media}"), None)
            .await
            .json()["missing"],
        true
    );
    assert!(stored(app, &key).is_some(), "still shared");
    let n = app.call_as(&o.le, "GET", "/v1/notices", None).await.json();
    let n: Vec<&Value> = n
        .as_array()
        .unwrap()
        .iter()
        .filter(|n| n["kind"] == "media_missing")
        .collect();
    assert_eq!(n.len(), 1);
    assert_eq!(n[0]["detail"]["media_id"], media.as_str());
    let lv = app
        .call_as(&o.le, "GET", &format!("/v1/playlists/{lp}"), None)
        .await
        .json();
    assert_eq!(lv["items"].as_array().unwrap().len(), 1);
    app.call("DELETE", &format!("/v1/media/{copied}"), None)
        .await;
    app.empty_trash().await;
    assert!(stored(app, &key).is_some(), "one row still holds it");
    app.call("DELETE", &format!("/v1/media/{again}"), None)
        .await;
    app.empty_trash().await;
    assert!(stored(app, &key).is_none(), "the last row took it");

    // Nothing in Lobby uses new file. Can move to Kitchen.
    let r = file_as(app, &o.le, &shared, "Free.png", b"free").await;
    let free = id(&r);
    let key = object_key(app, &free).await;
    let r = app
        .call(
            "PATCH",
            &format!("/v1/media/{free}"),
            Some(json!({ "folder_id": other, "name": "Moved.png" })),
        )
        .await
        .ok();
    assert_eq!(r.json()["space_id"], o.kitchen.as_str());
    assert_eq!(object_key(app, &free).await, key);
    assert_eq!(
        app.call_as(&o.le, "GET", &format!("/v1/media/{free}"), None)
            .await
            .status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn manifest_leaves_out_missing_media() {
    let app = App::new().await;
    let g = app.space().await;
    let (a, _) = app.media(&g, "image", "image/png", b"a").await;
    let (b, sha_b) = app.media(&g, "image", "image/png", b"b").await;
    let ia = "00000000-0000-4000-8000-00000000000a";
    let ib = "00000000-0000-4000-8000-00000000000b";
    let r = app
        .call(
            "POST",
            "/v1/playlists",
            Some(json!({ "space_id": g, "name": "P", "items": [
                { "id": ia, "kind": "image", "media_id": a },
                { "id": ib, "kind": "image", "media_id": b },
            ] })),
        )
        .await;
    id(&r);
    let (_, token) = pair_into(&app, "Lobby", json!([g])).await;
    app.call("DELETE", &format!("/v1/media/{a}"), None).await;
    let m = app
        .call_as(&token, "GET", "/v1/device/manifest", None)
        .await
        .json();
    let p = &m["playlists"][0];
    assert_eq!(p["items"].as_array().unwrap().len(), 1);
    assert_eq!(p["items"][0]["media_id"], b.as_str());
    let shas: Vec<&str> = m["assets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["sha256"].as_str().unwrap())
        .collect();
    assert!(shas.contains(&sha_b.as_str()));
    assert!(m["media"]
        .as_array()
        .unwrap()
        .iter()
        .all(|x| x["id"] != a.as_str()));
}

#[tokio::test]
async fn files_go_to_the_configured_storage_under_keys_of_their_own() {
    let app = App::new().await;
    let r = app.call("GET", "/v1/settings", None).await;
    assert_eq!(r.json()["storage_configured"], true);
    assert!(!r.json().to_string().contains("SECRET"));
    let folder = id(&folder_as(&app, &app.token, "main", None, "Lobby").await);
    let r = file_as(&app, &app.token, &folder, "One.png", b"default storage")
        .await
        .created();
    let key = object_key(&app, &id(&r)).await;
    assert!(
        key.starts_with("spaces/main/") && key.ends_with("/One.png"),
        "{key}"
    );
    assert_eq!(stored(&app, &key).unwrap(), b"default storage");
}

/// Two people, or one twice, same name. No shared object key.
#[tokio::test]
async fn uploads_never_share_a_key() {
    let o = org().await;
    let app = &o.app;
    let folder = app.folder(&o.lobby).await;
    join(app, &o.lobby, "u-second", "editor").await;
    let other = o.idp.token("u-second", &[]);
    let sha = sha256_hex(b"same name");
    let input = json!({ "folder_id": folder, "name": "Same.png", "sha256": sha, "size": 9, "mime": "image/png" });
    let mut urls = vec![];
    for token in [&o.le, &other] {
        let up = app
            .call_as(token, "POST", "/v1/media/uploads", Some(input.clone()))
            .await
            .json();
        urls.push(
            up["url"]
                .as_str()
                .unwrap()
                .split('?')
                .next()
                .unwrap()
                .to_string(),
        );
    }
    assert_ne!(urls[0], urls[1]);
    // Same file again reuses key. Signature fixes bytes.
    let again = app
        .call_as(&o.le, "POST", "/v1/media/uploads", Some(input.clone()))
        .await
        .json();
    assert!(again["url"].as_str().unwrap().starts_with(&urls[0]));
    let mut different = input.clone();
    different["sha256"] = json!(sha256_hex(b"different"));
    let up = app
        .call_as(&o.le, "POST", "/v1/media/uploads", Some(different))
        .await
        .json();
    assert!(!up["url"].as_str().unwrap().starts_with(&urls[0]));

    // One person's upload isn't another's to register.
    let up = app
        .call_as(&o.le, "POST", "/v1/media/uploads", Some(input.clone()))
        .await
        .json();
    assert!(s3_put(&up, b"same name").await.status().is_success());
    let register = json!({ "folder_id": folder, "name": "Same.png", "kind": "image", "sha256": sha, "mime": "image/png" });
    let r = app
        .call_as(&other, "POST", "/v1/media", Some(register.clone()))
        .await;
    assert_eq!(r.unprocessable().error_code(), "blob_missing");
    let _r = app
        .call_as(&o.le, "POST", "/v1/media", Some(register))
        .await
        .created();
}

#[tokio::test]
async fn replacing_one_copy_leaves_the_other_its_bytes() {
    let app = App::new().await;
    let g = app.space().await;
    let h = app.space().await;
    let folder = app.folder(&g).await;
    let (media, old_sha) = app.media(&g, "image", "image/png", b"first").await;
    let copy = id(&app
        .call(
            "POST",
            &format!("/v1/media/{media}/copy"),
            Some(json!({ "folder_id": app.folder(&h).await })),
        )
        .await);
    let shared = object_key(&app, &media).await;
    let new_sha = sha256_hex(b"second");
    let up = app
        .call("POST", "/v1/media/uploads", Some(json!({ "folder_id": folder, "name": "New.png", "sha256": new_sha, "size": 6, "mime": "image/png", "replaces": media })))
        .await;
    assert!(s3_put(&up.json(), b"second").await.status().is_success());
    let _r = app
        .call(
            "POST",
            &format!("/v1/media/{media}/replace"),
            Some(json!({ "name": "New.png", "kind": "image", "sha256": new_sha, "mime": "image/png" })),
        )
        .await.ok();
    assert_ne!(object_key(&app, &media).await, shared);
    assert_eq!(object_key(&app, &copy).await, shared);
    assert_eq!(app.blob(&old_sha).await.unwrap(), b"first");
    assert_eq!(app.blob(&new_sha).await.unwrap(), b"second");
    let _r = app
        .call("DELETE", &format!("/v1/media/{copy}"), None)
        .await
        .no_content();
    app.empty_trash().await;
    assert!(stored(&app, &shared).is_none());
}

#[tokio::test]
async fn copying_a_playlist_brings_the_media_it_needs() {
    let o = org().await;
    let app = &o.app;
    let org_editor = o.idp.token("u-org-editor", &["editors"]);
    let (a, sha) = app.media(&o.lobby, "image", "image/png", b"first").await;
    let (b, _) = app.media(&o.lobby, "image", "image/png", b"second").await;
    let (track, _) = app.media(&o.lobby, "audio", "audio/mp4", b"track").await;
    // Kitchen already has second file, as copy.
    let theirs = app.folder(&o.kitchen).await;
    let held = id(&app
        .call(
            "POST",
            &format!("/v1/media/{b}/copy"),
            Some(json!({ "folder_id": theirs })),
        )
        .await);
    let ia = "00000000-0000-4000-8000-00000000000a";
    let ib = "00000000-0000-4000-8000-00000000000b";
    let st = app
        .call_as(
            &o.le,
            "POST",
            "/v1/soundtracks",
            Some(json!({
                "space_id": o.lobby, "name": "Lobby", "tracks": [track]
            })),
        )
        .await
        .created()
        .json();
    let sid = st["id"].as_str().unwrap().to_string();
    let r = app
        .call_as(
            &o.le,
            "POST",
            "/v1/playlists",
            Some(json!({ "space_id": o.lobby, "name": "Welcome", "items": [
                { "id": ia, "kind": "image", "media_id": a },
                { "id": ib, "kind": "sequence", "pages": [b, a] },
            ], "soundtrack": { "mode": "set", "soundtrack_id": sid } })),
        )
        .await;
    let source = id(&r);
    let copy = format!("/v1/playlists/{source}/copy");
    let into = json!({ "space_id": o.kitchen });
    let r = app.call_as(&o.ke, "POST", &copy, Some(into.clone())).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "can't see the source");
    let r = app.call_as(&o.le, "POST", &copy, Some(into.clone())).await;
    assert_eq!(r.status, StatusCode::NOT_FOUND, "no role in Kitchen");
    let objects = app.store.lock().unwrap().len();
    let pl = app
        .call_as(&org_editor, "POST", &copy, Some(into))
        .await
        .created()
        .json();
    assert_eq!(pl["space_id"], o.kitchen.as_str());
    assert_eq!(pl["name"], "Welcome");
    let new_a = pl["items"][0]["media_id"].as_str().unwrap().to_string();
    assert_ne!(new_a, a);
    assert_eq!(pl["items"][1]["pages"], json!([held, new_a]), "reused");
    let new_st = pl["soundtrack"]["soundtrack_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(new_st, sid);
    let new_st_obj = app
        .get_as(&org_editor, &format!("/v1/soundtracks/{new_st}"))
        .await;
    assert_eq!(new_st_obj["space_id"], o.kitchen.as_str());
    let new_track = new_st_obj["tracks"][0].as_str().unwrap().to_string();
    assert_ne!(new_track, track);
    assert_eq!(object_key(app, &new_a).await, object_key(app, &a).await);
    assert_eq!(app.store.lock().unwrap().len(), objects, "no new objects");
    let m = app
        .call("GET", &format!("/v1/media/{new_a}"), None)
        .await
        .json();
    assert_eq!(m["space_id"], o.kitchen.as_str());
    assert!(m["path"].as_str().unwrap().starts_with("Welcome/"), "{m}");
    assert_eq!(blob_status(app, &o.ke, &sha).await, StatusCode::FOUND);

    // Within space everything reused.
    let r = app
        .call_as(&o.le, "POST", &copy, Some(json!({ "space_id": o.lobby })))
        .await;
    assert_eq!(r.json()["items"][0]["media_id"], a.as_str(), "{:?}", r.body);

    // Destination without room refuses copy.
    let small = app
        .new_space(json!({ "name": "Small", "quota_bytes": 3 }))
        .await;
    let _r = app
        .call("POST", &copy, Some(json!({ "space_id": small })))
        .await
        .expect(StatusCode::INSUFFICIENT_STORAGE);
    let r = app
        .call("GET", &format!("/v1/playlists?space_id={small}"), None)
        .await;
    assert_eq!(r.json(), json!([]));
}

#[tokio::test]
async fn new_playlist_defaults_then_to_hold() {
    let app = App::new().await;
    let g = app.space().await;

    // Create without defaults gets then = hold.
    let pl = app
        .call(
            "POST",
            "/v1/playlists",
            Some(json!({ "space_id": g, "name": "No defaults" })),
        )
        .await
        .created()
        .json();
    assert_eq!(pl["defaults"]["then"], "hold");

    // Explicit then = auto is kept.
    let auto = app
        .call(
            "POST",
            "/v1/playlists",
            Some(json!({
                "space_id": g,
                "name": "Auto",
                "defaults": {
                    "then": "auto",
                    "while_waiting": "hold_last_frame",
                    "transition": { "type": "dissolve", "duration_ms": 1000 },
                    "image_duration_ms": 10000,
                    "clip_audio": "duck_bed"
                }
            })),
        )
        .await
        .created()
        .json();
    assert_eq!(auto["defaults"]["then"], "auto");

    // Old stored defaults missing `then` read back unchanged (as auto).
    let old_defaults = r#"{"while_waiting":"hold_last_frame","transition":{"type":"dissolve","duration_ms":1000},"image_duration_ms":10000,"clip_audio":"duck_bed"}"#;
    sqlx::query(
        "INSERT INTO playlists (id, space_id, name, version, loop, defaults, items, soundtrack, updated_at)
         VALUES ('oldpl', ?, 'Old', 1, 1, ?, '[]', NULL, 'now')",
    )
    .bind(&g)
    .bind(old_defaults)
    .execute(&app.state.db)
    .await
    .unwrap();
    let old = app.get("/v1/playlists/oldpl").await;
    assert_eq!(old["defaults"]["then"], "auto");
    assert_eq!(old["defaults"]["while_waiting"], "hold_last_frame");

    // Copy keeps the source's value.
    let copied = app
        .call(
            "POST",
            "/v1/playlists/oldpl/copy",
            Some(json!({ "space_id": g, "name": "Old copy" })),
        )
        .await
        .created()
        .json();
    assert_eq!(copied["defaults"]["then"], "auto");
    assert_eq!(copied["defaults"], old["defaults"]);
}

#[tokio::test]
async fn duplicating_a_playlist_makes_an_independent_one() {
    let o = org().await;
    let app = &o.app;
    let (a, _) = app.media(&o.lobby, "image", "image/png", b"first").await;
    let (track, _) = app.media(&o.lobby, "audio", "audio/mp4", b"track").await;
    let st = app
        .call_as(
            &o.le,
            "POST",
            "/v1/soundtracks",
            Some(json!({
                "space_id": o.lobby, "name": "Lounge", "tracks": [track], "volume": 0.5
            })),
        )
        .await
        .created()
        .json();
    let sid = st["id"].as_str().unwrap();
    let ia = "00000000-0000-4000-8000-00000000000a";
    let ib = "00000000-0000-4000-8000-00000000000b";
    let source = app
        .call_as(
            &o.le,
            "POST",
            "/v1/playlists",
            Some(json!({ "space_id": o.lobby, "name": "Welcome", "loop": false,
                "defaults": { "then": "hold", "while_waiting": "black",
                    "transition": { "type": "cut", "duration_ms": 0 }, "image_duration_ms": 4000,
                    "clip_audio": "mute" },
                "items": [
                    { "id": ia, "kind": "image", "media_id": a, "label": "Hello", "duration_ms": 2500,
                      "transition": { "type": "dissolve", "duration_ms": 300 } },
                    { "id": ib, "kind": "sequence", "pages": [a], "play_count": 3,
                      "soundtrack": { "mode": "set", "soundtrack_id": sid, "volume": 0.3 } },
                ],
                "soundtrack": { "mode": "set", "soundtrack_id": sid } })),
        )
        .await.created().json();
    let url = format!("/v1/playlists/{}", source["id"].as_str().unwrap());
    let copy = format!("{url}/copy");

    let _r = app
        .call_as(
            &o.le,
            "POST",
            &copy,
            Some(json!({ "space_id": o.lobby, "name": "  " })),
        )
        .await
        .bad_request();

    let made = app
        .call_as(
            &o.le,
            "POST",
            &copy,
            Some(json!({ "space_id": o.lobby, "name": "Welcome copy" })),
        )
        .await
        .created()
        .json();
    assert_eq!(made["name"], "Welcome copy");
    assert_ne!(made["id"], source["id"]);
    assert_eq!(made["loop"], false);
    assert_eq!(made["defaults"], source["defaults"]);
    let bare = |pl: &serde_json::Value, list: &str| {
        let mut v = pl[list].clone();
        for x in v.as_array_mut().unwrap() {
            x.as_object_mut().unwrap().remove("id");
        }
        v
    };
    assert_eq!(bare(&made, "items"), bare(&source, "items"));
    assert_eq!(made["soundtrack"], source["soundtrack"]);
    assert_ne!(made["items"][0]["id"], source["items"][0]["id"]);
    assert_ne!(made["items"][1]["id"], source["items"][1]["id"]);

    // Deleting source leaves copy whole.
    let _r = app.call_as(&o.le, "DELETE", &url, None).await.no_content();
    let r = app
        .call_as(
            &o.le,
            "GET",
            &format!("/v1/playlists/{}", made["id"].as_str().unwrap()),
            None,
        )
        .await;
    assert_eq!(r.json()["items"], made["items"]);
}

#[tokio::test]
async fn copying_a_playlist_never_hands_over_a_file_the_caller_cannot_see() {
    let o = org().await;
    let app = &o.app;
    let (a, _) = app.media(&o.lobby, "image", "image/png", b"first").await;
    let r = app
        .call_as(
            &o.le,
            "POST",
            "/v1/playlists",
            Some(json!({ "space_id": o.lobby, "name": "Welcome",
                "items": [{ "kind": "image", "media_id": a }] })),
        )
        .await;
    let source = id(&r);
    // No route leaves foreign file. Copy can't rely on it.
    sqlx::query("UPDATE media SET space_id = ? WHERE id = ?")
        .bind(&o.kitchen)
        .bind(&a)
        .execute(&app.state.db)
        .await
        .unwrap();
    let _r = app
        .call_as(
            &o.le,
            "POST",
            &format!("/v1/playlists/{source}/copy"),
            Some(json!({ "space_id": o.lobby })),
        )
        .await
        .unprocessable();
    let r = app
        .call("GET", &format!("/v1/playlists?space_id={}", o.lobby), None)
        .await;
    assert_eq!(r.json().as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn without_storage_uploads_are_refused() {
    let app = App::bare().await;
    let r = app.call("GET", "/v1/settings", None).await;
    assert_eq!(r.json()["storage_configured"], false);

    // Folders are records. They still work.
    let folder = id(&folder_as(&app, &app.token, "main", None, "Lobby").await);
    let _r = app
        .call(
            "PATCH",
            &format!("/v1/media-folders/{folder}"),
            Some(json!({ "name": "Foyer" })),
        )
        .await
        .ok();

    let sha = sha256_hex(b"x");
    let r = s3_target(&app, &folder, "One.png", &sha, 1).await;
    assert_eq!(r.unprocessable().error_code(), "storage_not_configured");
    let r = app
        .call(
            "POST",
            "/v1/media",
            Some(json!({ "folder_id": folder, "name": "One.png", "kind": "image", "sha256": sha, "mime": "image/png" })),
        )
        .await;
    assert_eq!(r.unprocessable().error_code(), "storage_not_configured");
    let r = app
        .call(
            "POST",
            "/v1/blobs/uploads",
            Some(json!({ "sha256": sha, "size": 1 })),
        )
        .await;
    assert_eq!(r.unprocessable().error_code(), "storage_not_configured");
    let _r = app
        .call("DELETE", &format!("/v1/media-folders/{folder}"), None)
        .await
        .no_content();
}

/// Endpoint, bucket, prefix, credentials. Media stays after copy.
#[tokio::test]
async fn default_storage_moves_with_the_configuration() {
    let app = App::new().await;
    let g = app.space().await;
    let (_, first) = app.media(&g, "image", "image/png", b"in the default").await;
    let (_, second) = app.media("main", "image", "image/png", b"in main").await;
    let thumb = app.upload_bucket(b"a thumbnail").await;
    let _r = app
        .call(
            "POST",
            "/v1/floor-plans",
            Some(json!({ "name": "Ground", "image_sha256": thumb })),
        )
        .await
        .created();

    let (endpoint, store) = fake_s3().await;
    for (key, data) in app.store.lock().unwrap().iter() {
        let key = key.replacen("signage/", "moved/here/", 1);
        store.lock().unwrap().insert(key, data.clone());
    }
    app.store.lock().unwrap().clear();
    let mut storage = default_storage(&endpoint);
    storage.s3.bucket = "elsewhere".into();
    storage.s3.prefix = "moved/here".into();
    storage.s3.access_key_id = "OTHERKEY".into();
    storage.secret = "OTHERSECRET".into();
    let app = app.restart(storage).await;

    for (sha, data) in [
        (&first, &b"in the default"[..]),
        (&second, b"in main"),
        (&thumb, b"a thumbnail"),
    ] {
        let r = app.call("GET", &format!("/v1/blobs/{sha}"), None).await;
        let url = r.headers[header::LOCATION].to_str().unwrap().to_string();
        assert!(
            url.starts_with(&format!("{endpoint}/elsewhere/moved/here/")),
            "{url}"
        );
        assert!(url.contains("OTHERKEY"), "{url}");
        assert_eq!(app.blob(sha).await.unwrap(), data);
    }
}

#[tokio::test]
async fn renames_moves_and_copies_never_touch_the_bucket() {
    let (endpoint, store, log) = fake_s3_logged().await;
    let app = App::with(|c| c.default_storage = Some(default_storage(&endpoint))).await;
    let g = app.space().await;
    let second = app.space().await;
    let to = app.folder(&second).await;
    let (media, sha) = app.media(&g, "image", "image/png", b"stays put").await;
    let (_, _) = app.media(&g, "image", "image/png", b"its neighbour").await;
    let before: Vec<String> = store.lock().unwrap().keys().cloned().collect();
    log.lock().unwrap().clear();

    for body in [json!({ "name": "Renamed.png" }), json!({ "folder_id": to })] {
        let _r = app
            .call("PATCH", &format!("/v1/media/{media}"), Some(body))
            .await
            .ok();
    }
    let _r = app
        .call(
            "PATCH",
            &format!("/v1/media-folders/{}", app.folder(&g).await),
            Some(json!({ "name": "Elsewhere" })),
        )
        .await
        .ok();
    let _r = app
        .call(
            "POST",
            &format!("/v1/media/{media}/copy"),
            Some(json!({ "folder_id": app.folder(&g).await })),
        )
        .await
        .created();
    assert!(log.lock().unwrap().is_empty(), "{:?}", log.lock().unwrap());
    let after: Vec<String> = store.lock().unwrap().keys().cloned().collect();
    assert_eq!(before.len(), after.len());
    assert!(before.iter().all(|k| after.contains(k)));
    assert_eq!(app.blob(&sha).await.unwrap(), b"stays put");

    // Destination quota applies to move.
    let full = app
        .new_space(json!({ "name": "Full", "quota_bytes": 3 }))
        .await;
    let r = app
        .call(
            "PATCH",
            &format!("/v1/media/{media}"),
            Some(json!({ "folder_id": app.folder(&full).await })),
        )
        .await
        .expect(StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(r.json()["free_bytes"], 3);
}

#[tokio::test]
async fn folder_names_clash_as_conflicts_not_server_errors() {
    let o = org().await;
    let app = &o.app;
    for path in ["/v1/folders", "/v1/playlist-folders"] {
        let name = format!("Clash{path}");
        let body = json!({ "space_id": o.lobby, "name": name });
        app.call_as(&o.le, "POST", path, Some(body.clone()))
            .await
            .created();
        let r = app.call_as(&o.le, "POST", path, Some(body)).await;
        assert_eq!(r.conflict().error_code(), "name_taken");
    }

    let a = app
        .call_as(
            &o.le,
            "POST",
            "/v1/folders",
            Some(json!({ "space_id": o.lobby, "name": "Alpha" })),
        )
        .await
        .created()
        .json();
    let b = app
        .call_as(
            &o.le,
            "POST",
            "/v1/folders",
            Some(json!({ "space_id": o.lobby, "name": "Beta" })),
        )
        .await
        .created()
        .json();
    let r = app
        .call_as(
            &o.le,
            "PATCH",
            &format!("/v1/folders/{}", b["id"].as_str().unwrap()),
            Some(json!({ "name": "alpha" })),
        )
        .await;
    assert_eq!(r.conflict().error_code(), "name_taken");

    // Deleting a folder whose child clashes with a name one level up is a conflict, and nothing is lost.
    let parent = app
        .call_as(
            &o.le,
            "POST",
            "/v1/folders",
            Some(json!({ "space_id": o.lobby, "name": "Holder" })),
        )
        .await
        .created()
        .json();
    let pid = parent["id"].as_str().unwrap();
    app.call_as(
        &o.le,
        "POST",
        "/v1/folders",
        Some(json!({ "space_id": o.lobby, "name": "Alpha", "parent_id": pid })),
    )
    .await
    .created();
    let r = app
        .call_as(&o.le, "DELETE", &format!("/v1/folders/{pid}"), None)
        .await;
    assert_eq!(r.conflict().error_code(), "name_taken");
    app.call_as(
        &o.le,
        "GET",
        &format!("/v1/folders?space_id={}", o.lobby),
        None,
    )
    .await
    .ok();
    assert_eq!(a["name"], "Alpha");
}

#[tokio::test]
async fn unified_folders_crud_delete_moves_up_and_aliases_match() {
    let o = org().await;
    let app = &o.app;

    // Create via /v1/folders
    let r = app
        .call_as(
            &o.le,
            "POST",
            "/v1/folders",
            Some(json!({ "space_id": o.lobby, "name": "Top" })),
        )
        .await
        .created();
    let top = r.json();
    let top_id = top["id"].as_str().unwrap().to_string();
    assert_eq!(top["name"], "Top");
    assert_eq!(top["space_id"], o.lobby);
    assert_eq!(top["position"], 0);
    assert!(top.get("parent_id").is_none());
    assert_eq!(top["access"], "edit");

    let r = app
        .call_as(
            &o.le,
            "POST",
            "/v1/folders",
            Some(json!({ "space_id": o.lobby, "name": "Child", "parent_id": top_id })),
        )
        .await
        .created();
    let child = r.json();
    let child_id = child["id"].as_str().unwrap().to_string();
    assert_eq!(child["parent_id"], top_id);

    // List
    let list = app
        .get_as(&o.le, &format!("/v1/folders?space_id={}", o.lobby))
        .await;
    let ids: Vec<String> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["id"].as_str().unwrap().to_string())
        .collect();
    assert!(ids.contains(&top_id) && ids.contains(&child_id));

    // Patch rename/reposition
    let r = app
        .call_as(
            &o.le,
            "PATCH",
            &format!("/v1/folders/{top_id}"),
            Some(json!({ "name": "Top2", "position": 5 })),
        )
        .await
        .ok();
    assert_eq!(r.json()["name"], "Top2");
    assert_eq!(r.json()["position"], 5);

    // A view-only caller (operator) can list but cannot create/patch/delete.
    let listed = app
        .get_as(&o.lo, &format!("/v1/folders?space_id={}", o.lobby))
        .await;
    assert_eq!(listed.as_array().unwrap()[0]["access"], "view");
    let _r = app
        .call_as(
            &o.lo,
            "POST",
            "/v1/folders",
            Some(json!({ "space_id": o.lobby, "name": "Nope" })),
        )
        .await
        .forbidden();
    let _r = app
        .call_as(
            &o.lo,
            "PATCH",
            &format!("/v1/folders/{top_id}"),
            Some(json!({ "name": "X" })),
        )
        .await
        .forbidden();
    let _r = app
        .call_as(&o.lo, "DELETE", &format!("/v1/folders/{top_id}"), None)
        .await
        .forbidden();

    // Put a playlist and media in the child folder, then delete child -> moved up to top.
    let pl = app
        .call_as(
            &o.le,
            "POST",
            "/v1/playlists",
            Some(json!({
                "space_id": o.lobby, "name": "P", "items": [], "folder_id": child_id
            })),
        )
        .await
        .created()
        .id();
    sqlx::query("INSERT INTO media (id, space_id, folder_id, name, path, object_key, kind, sha256, mime, size, created_at) VALUES ('m1', ?, ?, 'pic.png', 'Top2/Child/pic.png', 'k1', 'image', 's1', 'image/png', 1, 'now')")
        .bind(&o.lobby).bind(&child_id).execute(&app.state.db).await.unwrap();

    let _r = app
        .call_as(&o.le, "DELETE", &format!("/v1/folders/{child_id}"), None)
        .await
        .no_content();

    // Playlist moved up to top (child's parent).
    let plr = app.get_as(&o.le, &format!("/v1/playlists/{pl}")).await;
    assert_eq!(plr["folder_id"], top_id);
    // Media moved up to top and path rewritten.
    let row: (Option<String>, String) =
        sqlx::query_as("SELECT folder_id, path FROM media WHERE id='m1'")
            .fetch_one(&app.state.db)
            .await
            .unwrap();
    assert_eq!(row.0.as_deref(), Some(top_id.as_str()));
    assert_eq!(row.1, "Top2/pic.png");

    // Alias: /v1/playlist-folders returns same shape.
    let a = app
        .call_as(
            &o.le,
            "POST",
            "/v1/playlist-folders",
            Some(json!({ "space_id": o.lobby, "name": "Alias" })),
        )
        .await
        .created()
        .json();
    for key in ["id", "space_id", "name", "position", "created_at", "access"] {
        assert!(a.get(key).is_some(), "missing {key}");
    }
    let alist = app
        .get_as(&o.le, &format!("/v1/playlist-folders?space_id={}", o.lobby))
        .await;
    let first = &alist.as_array().unwrap()[0];
    for key in ["id", "space_id", "name", "position", "created_at", "access"] {
        assert!(first.get(key).is_some(), "missing {key}");
    }
    let aid = a["id"].as_str().unwrap();
    let patched = app
        .call_as(
            &o.le,
            "PATCH",
            &format!("/v1/playlist-folders/{aid}"),
            Some(json!({ "name": "Alias2" })),
        )
        .await
        .ok()
        .json();
    assert_eq!(patched["name"], "Alias2");
    let _r = app
        .call_as(
            &o.le,
            "DELETE",
            &format!("/v1/playlist-folders/{aid}"),
            None,
        )
        .await
        .no_content();

    // Media-folder alias routes still work (different shape/behavior).
    let m = app
        .call_as(
            &o.le,
            "POST",
            "/v1/media-folders",
            Some(json!({ "space_id": o.lobby, "name": "MF" })),
        )
        .await
        .created()
        .json();
    assert!(m.get("path").is_some());
    assert!(m.get("position").is_none());
    let mlist = app
        .get_as(&o.le, &format!("/v1/media-folders?space_id={}", o.lobby))
        .await;
    assert!(mlist.as_array().unwrap()[0].get("path").is_some());
}

/// Like R2. No `x-amz-checksum-sha256`. Refuses it on parts.
async fn fake_s3_r2() -> (
    String,
    std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>>,
) {
    fake_s3_with(true, false).await
}

/// Stored checksum returned even when metadata hash differs.
async fn fake_s3_bad_checksum() -> (
    String,
    std::sync::Arc<std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>>,
) {
    fake_s3_with(false, true).await
}

/// Fake S3 recording method and server-side copy.
async fn fake_s3_logged() -> (String, S3Store, S3Log) {
    let log = S3Log::default();
    let (endpoint, store) = fake_s3_serve(false, false, log.clone()).await;
    (endpoint, store, log)
}

/// Server using this fake S3. Folder in `Main`.
async fn app_on(storage: DefaultStorage) -> (App, String) {
    let app = App::with(|c| c.default_storage = Some(storage)).await;
    let folder = id(&folder_as(&app, &app.token, "main", None, "Lobby").await);
    (app, folder)
}

#[tokio::test]
async fn uploads_redirect_to_storage_and_deletes_reach_it() {
    let o = org().await;
    let app = &o.app;
    let top = app.folder(&o.lobby).await;
    let r = file_as(app, &o.le, &top, "Sky.png", b"sky bytes").await;
    let media = id(&r);
    let sha = r.json()["sha256"].as_str().unwrap().to_string();
    let key = object_key(app, &media).await;
    assert_eq!(stored(app, &key).unwrap(), b"sky bytes");

    // Wrong checksum refused by S3 before server records.
    let up = app
        .call_as(&o.le, "POST", "/v1/media/uploads", Some(json!({ "folder_id": top, "name": "Bad.png", "sha256": sha, "size": 3, "mime": "image/png" })))
        .await
        .json();
    assert_eq!(
        s3_put(&up, b"bad").await.status(),
        reqwest::StatusCode::BAD_REQUEST
    );

    // Players redirected to S3.
    let r = app
        .call("GET", &format!("/v1/blobs/{sha}"), None)
        .await
        .found();
    let loc = r.headers[header::LOCATION].to_str().unwrap().to_string();
    assert!(loc.starts_with(&app.endpoint) && loc.contains("X-Amz-Signature"));
    assert_eq!(
        &reqwest::get(&loc).await.unwrap().bytes().await.unwrap()[..],
        b"sky bytes"
    );
    app.call_as(&o.le, "DELETE", &format!("/v1/media-folders/{top}"), None)
        .await;
    app.empty_trash().await;
    assert!(app.store.lock().unwrap().is_empty());
}

#[tokio::test]
async fn s3_multipart_uploads_copies_and_moves() {
    // R2-like. SHA-256 on parts refused.
    let (endpoint, store) = fake_s3_r2().await;
    let mut storage = default_storage(&endpoint);
    storage.s3.part_size_mib = Some(5);
    storage.s3.prefix = String::new();
    let o = org_with(|c| c.default_storage = Some(storage)).await;
    let app = &o.app;
    let top = app.folder(&o.lobby).await;

    let mib = 1024 * 1024;
    let data: Vec<u8> = (0..11 * mib + 7).map(|i| (i % 251) as u8).collect();
    let sha = sha256_hex(&data);
    let input = json!({ "folder_id": top, "name": "Big.mov", "sha256": sha, "size": data.len(), "mime": "video/quicktime" });
    let up = app
        .call_as(&o.le, "POST", "/v1/media/uploads", Some(input.clone()))
        .await
        .json();
    assert_eq!(up["already_present"], false, "{up}");
    assert!(up.get("url").is_none());
    let mp = &up["multipart"];
    let (upload, part_size, count) = (
        mp["upload_id"].as_str().unwrap().to_string(),
        mp["part_size"].as_u64().unwrap() as usize,
        mp["part_count"].as_u64().unwrap(),
    );
    assert_eq!((part_size, count), (5 * mib, 3));

    // Only uploader can touch it.
    let _r = app
        .call(
            "POST",
            &format!("/v1/media/uploads/{upload}/parts"),
            Some(json!({ "parts": [{ "number": 1, "sha256": sha }] })),
        )
        .await
        .forbidden();
    let _r = app
        .call_as(
            &o.le,
            "POST",
            &format!("/v1/media/uploads/{upload}/parts"),
            Some(json!({ "parts": [{ "number": 4, "sha256": sha }] })),
        )
        .await
        .bad_request();

    let chunks: Vec<&[u8]> = data.chunks(part_size).collect();
    let parts: Vec<Value> = chunks
        .iter()
        .enumerate()
        .map(|(i, c)| json!({ "number": i + 1, "sha256": sha256_hex(c) }))
        .collect();
    let signed = app
        .call_as(
            &o.le,
            "POST",
            &format!("/v1/media/uploads/{upload}/parts"),
            Some(json!({ "parts": parts })),
        )
        .await
        .json();
    let mut etags = vec![];
    for (part, chunk) in signed.as_array().unwrap().iter().zip(&chunks) {
        let mut req = reqwest::Client::new()
            .put(part["url"].as_str().unwrap())
            .body(chunk.to_vec());
        for (k, v) in part["headers"].as_object().unwrap() {
            req = req.header(k.as_str(), v.as_str().unwrap());
        }
        let resp = req.send().await.unwrap();
        assert!(resp.status().is_success());
        etags.push(
            json!({ "number": part["number"], "etag": resp.headers()["etag"].to_str().unwrap() }),
        );
    }
    assert!(
        signed
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["headers"] == json!({})),
        "parts carry no checksum header: R2 refuses it"
    );

    let r = app
        .call_as(
            &o.le,
            "POST",
            &format!("/v1/media/uploads/{upload}/complete"),
            Some(json!({ "parts": &etags[..2] })),
        )
        .await;
    assert_eq!(r.unprocessable().error_code(), "upload_incomplete");
    let _r = app
        .call_as(
            &o.le,
            "POST",
            &format!("/v1/media/uploads/{upload}/complete"),
            Some(json!({ "parts": etags })),
        )
        .await
        .no_content();
    assert_eq!(store.lock().unwrap().len(), 1);
    assert_eq!(store.lock().unwrap().values().next().unwrap(), &data);
    let _r = app
        .call_as(
            &o.le,
            "POST",
            &format!("/v1/media/uploads/{upload}/complete"),
            Some(json!({ "parts": [] })),
        )
        .await
        .not_found();

    // Joined but unregistered. Request again finds it.
    let r = app
        .call_as(&o.le, "POST", "/v1/media/uploads", Some(input.clone()))
        .await;
    assert_eq!(r.json(), json!({ "already_present": true }));

    let r = app.call_as(&o.le, "POST", "/v1/media", Some(json!({ "folder_id": top, "name": "Big.mov", "kind": "video", "sha256": sha, "mime": "video/quicktime" }))).await.created();
    let media = id(&r);
    assert_eq!(r.json()["size"], data.len());
    let key = object_key(app, &media).await;
    assert_eq!(store.lock().unwrap().get(&key).unwrap(), &data);
    // S3 never checked a joined file's SHA-256, so the row says so.
    let verified: bool = sqlx::query_scalar("SELECT sha_verified FROM media WHERE id = ?")
        .bind(&media)
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert!(!verified);

    let r = app
        .call_as(&o.le, "POST", "/v1/media/uploads", Some(input.clone()))
        .await;
    assert_eq!(r.conflict().error_code(), "name_taken");

    // Aborting frees upload.
    let mut other = input.clone();
    other["name"] = json!("Other.mov");
    let up = app
        .call_as(&o.le, "POST", "/v1/media/uploads", Some(other))
        .await
        .json();
    let upload = up["multipart"]["upload_id"].as_str().unwrap().to_string();
    let _r = app
        .call_as(
            &o.le,
            "DELETE",
            &format!("/v1/media/uploads/{upload}"),
            None,
        )
        .await
        .no_content();
    let _r = app
        .call_as(
            &o.le,
            "DELETE",
            &format!("/v1/media/uploads/{upload}"),
            None,
        )
        .await
        .not_found();
}

#[tokio::test]
async fn s3_single_put_signs_size_and_metadata_hash() {
    use base64::Engine;
    let app = App::new().await;
    let store = app.store.clone();
    let folder = id(&folder_as(&app, &app.token, "main", None, "Lobby").await);

    let data = b"single put bytes";
    let sha = sha256_hex(data);
    let up = s3_target(&app, &folder, "One.png", &sha, data.len() as i64)
        .await
        .ok();
    let up = up.json();
    let headers = up["headers"].as_object().unwrap();
    assert_eq!(
        headers["x-amz-checksum-sha256"],
        json!(base64::engine::general_purpose::STANDARD.encode(Sha256::digest(data)))
    );
    assert_eq!(headers["x-amz-meta-sha256"], json!(&sha));
    assert!(
        !headers.contains_key("content-length"),
        "the client's HTTP stack sends it"
    );
    let url = up["url"].as_str().unwrap();
    assert!(
        url.contains("X-Amz-SignedHeaders=content-length%3B"),
        "{url}"
    );
    assert!(url.contains("x-amz-meta-sha256"), "{url}");

    let (key, row_sha, row_size): (String, String, i64) = sqlx::query_as(
        "SELECT object_key, sha256, size FROM media_upload_targets WHERE folder_id = ? AND name = ?",
    )
    .bind(&folder)
    .bind("One.png")
    .fetch_one(&app.state.db)
    .await
    .unwrap();
    assert_eq!(
        (row_sha.as_str(), row_size),
        (sha.as_str(), data.len() as i64)
    );

    assert!(s3_put(&up, data).await.status().is_success());
    assert_eq!(
        store
            .lock()
            .unwrap()
            .get(&format!("signage/{key}"))
            .unwrap(),
        data
    );

    let _r = app
        .call(
            "POST",
            "/v1/media",
            Some(json!({ "folder_id": folder, "name": "One.png", "kind": "image", "sha256": &sha, "mime": "image/png" })),
        )
        .await.created();
    let (n,): (i64,) = sqlx::query_as(
        "SELECT COUNT(*) FROM media_upload_targets WHERE folder_id = ? AND name = ?",
    )
    .bind(&folder)
    .bind("One.png")
    .fetch_one(&app.state.db)
    .await
    .unwrap();
    assert_eq!(n, 0, "registering removes the target");

    // Wrong body size refused. Store accepted PUT.
    let other = b"other bytes";
    let other_sha = sha256_hex(other);
    let up = s3_target(
        &app,
        &folder,
        "Wrong.png",
        &other_sha,
        other.len() as i64 + 5,
    )
    .await
    .json();
    let resp = reqwest::Client::new()
        .put(up["url"].as_str().unwrap())
        .body(other.to_vec())
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    let r = app
        .call(
            "POST",
            "/v1/media",
            Some(json!({ "folder_id": folder, "name": "Wrong.png", "kind": "image", "sha256": &other_sha, "mime": "image/png" })),
        )
        .await;
    assert_eq!(r.unprocessable().error_code(), "hash_mismatch");
}

#[tokio::test]
async fn s3_single_put_registers_from_metadata_and_rejects_conflicting_checksum() {
    let (r2_endpoint, r2_store) = fake_s3_r2().await;
    let (app, folder) = app_on(default_storage(&r2_endpoint)).await;

    let data = b"r2 metadata bytes";
    let sha = sha256_hex(data);
    let up = s3_target(&app, &folder, "R2.png", &sha, data.len() as i64)
        .await
        .json();
    assert!(s3_put(&up, data).await.status().is_success());
    let r = app
        .call(
            "POST",
            "/v1/media",
            Some(json!({ "folder_id": folder, "name": "R2.png", "kind": "image", "sha256": &sha, "mime": "image/png" })),
        )
        .await.created();
    assert_eq!(r.json()["sha256"], sha.as_str());
    let key = object_key(&app, &id(&r)).await;
    assert_eq!(
        r2_store
            .lock()
            .unwrap()
            .get(&format!("signage/{key}"))
            .unwrap(),
        data
    );

    // Store checksum disagrees with metadata.
    let (bad_endpoint, bad_store) = fake_s3_bad_checksum().await;
    let (app, folder) = app_on(default_storage(&bad_endpoint)).await;
    let declared = b"declared bytes";
    let wrong = b"different byte";
    assert_eq!(declared.len(), wrong.len());
    let sha = sha256_hex(declared);
    let up = s3_target(&app, &folder, "Bad.png", &sha, declared.len() as i64)
        .await
        .json();
    assert!(s3_put(&up, wrong).await.status().is_success());
    assert_eq!(bad_store.lock().unwrap().values().next().unwrap(), wrong);
    let r = app
        .call(
            "POST",
            "/v1/media",
            Some(json!({ "folder_id": folder, "name": "Bad.png", "kind": "image", "sha256": &sha, "mime": "image/png" })),
        )
        .await;
    assert_eq!(r.unprocessable().error_code(), "hash_mismatch");
}

#[tokio::test]
async fn s3_upload_quota_counts_outstanding_targets() {
    let app = App::new().await;
    let space = app
        .new_space(json!({ "name": "Q", "quota_bytes": 100 }))
        .await;
    let folder = app.folder(&space).await;
    let sha_a = sha256_hex(b"a");
    let sha_b = sha256_hex(b"b");
    let sha_c = sha256_hex(b"c");
    let sha_d = sha256_hex(b"d");

    let _r = s3_target(&app, &folder, "A.png", &sha_a, 60).await.ok();
    let r = s3_target(&app, &folder, "B.png", &sha_b, 60)
        .await
        .expect(StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(r.json()["free_bytes"], 40);

    // Reissue replaces target. Not counted twice.
    let _r = s3_target(&app, &folder, "A.png", &sha_a, 60).await.ok();
    let (n,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM media_upload_targets WHERE space_id = ?")
            .bind(&space)
            .fetch_one(&app.state.db)
            .await
            .unwrap();
    assert_eq!(n, 1);

    let _r = s3_target(&app, &folder, "C.png", &sha_c, 40).await.ok();
    let r = s3_target(&app, &folder, "D.png", &sha_d, 1)
        .await
        .expect(StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(r.json()["free_bytes"], 0);

    // Signed incomplete multipart rows count.
    let (endpoint, _store) = fake_s3().await;
    let mut storage = default_storage(&endpoint);
    storage.s3.part_size_mib = Some(5);
    let app = App::with(|c| c.default_storage = Some(storage)).await;
    let quota = 6 * 1024 * 1024;
    let space = app
        .new_space(json!({ "name": "Big", "quota_bytes": quota }))
        .await;
    let folder = app.folder(&space).await;
    let big_sha = sha256_hex(b"big");
    let r = s3_target(&app, &folder, "Big.mov", &big_sha, 5_500_000)
        .await
        .ok();
    assert!(r.json().get("multipart").is_some(), "{}", r.json());
    let r = s3_target(&app, &folder, "Later.png", &sha256_hex(b"later"), 1_000_000)
        .await
        .expect(StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(r.json()["free_bytes"], quota - 5_500_000);
}

#[tokio::test]
async fn s3_cleanup_removes_only_issued_objects_and_keeps_retryable_rows() {
    let app = App::new().await;
    let store = app.store.clone();
    let folder = id(&folder_as(&app, &app.token, "main", None, "Lobby").await);
    let key_of = |name: &'static str| {
        let db = app.state.db.clone();
        async move {
            let key: String =
                sqlx::query_scalar("SELECT object_key FROM media_upload_targets WHERE name = ?")
                    .bind(name)
                    .fetch_one(&db)
                    .await
                    .unwrap();
            format!("signage/{key}")
        }
    };
    let sign = |name: &'static str, data: &'static [u8]| {
        let (app, folder) = (&app, &folder);
        async move {
            let sha = sha256_hex(data);
            let r = s3_target(app, folder, name, &sha, data.len() as i64)
                .await
                .ok();
            r.json()
        }
    };

    // Uploaded target unregistered. One target never uploaded.
    let up = sign("Keep.png", b"keep bytes").await;
    assert!(s3_put(&up, b"keep bytes").await.status().is_success());
    let keep = key_of("Keep.png").await;
    sign("Missing.png", b"missing bytes").await;

    // Registered file still owns object.
    let up = sign("Registered.png", b"registered bytes").await;
    assert!(s3_put(&up, b"registered bytes").await.status().is_success());
    let registered_key = key_of("Registered.png").await;
    let registered_sha = sha256_hex(b"registered bytes");
    let r = app
        .call(
            "POST",
            "/v1/media",
            Some(json!({ "folder_id": folder, "name": "Registered.png", "kind": "image", "sha256": &registered_sha, "mime": "image/png" })),
        )
        .await.created();
    let media_key = object_key(&app, &id(&r)).await;
    // Insert stale row for key.
    sqlx::query(
        "INSERT INTO media_upload_targets (object_key, space_id, folder_id, name, sha256, size, created_by, created_at)
         VALUES (?, 'main', ?, 'Registered.png', ?, 16, 'u-admin', '2020-01-01T00:00:00.000Z')",
    )
    .bind(&media_key)
    .bind(&folder)
    .bind(&registered_sha)
    .execute(&app.state.db)
    .await
    .unwrap();

    // Bucket object with no server-issued target.
    store.lock().unwrap().insert(
        "signage/spaces/main/x/Stranger.png".into(),
        b"stranger".to_vec(),
    );

    let age = || {
        let db = app.state.db.clone();
        async move {
            sqlx::query("UPDATE media_upload_targets SET created_at = '2000-01-01T00:00:00.000Z'")
                .execute(&db)
                .await
                .unwrap();
        }
    };
    age().await;
    screen_server::routes::sweep_uploads_once(&app.state).await;

    {
        let store = store.lock().unwrap();
        assert!(!store.contains_key(&keep));
        assert_eq!(store.get(&registered_key).unwrap(), b"registered bytes");
        assert_eq!(
            store.get("signage/spaces/main/x/Stranger.png").unwrap(),
            b"stranger"
        );
    }
    let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM media_upload_targets")
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert_eq!(n, 0);

    // Unreachable bucket keeps row for next pass.
    let up = sign("Late.png", b"late bytes").await;
    assert!(s3_put(&up, b"late bytes").await.status().is_success());
    let late = key_of("Late.png").await;
    age().await;
    let app = app.restart(default_storage("http://127.0.0.1:1")).await;
    screen_server::routes::sweep_uploads_once(&app.state).await;
    let (n,): (i64,) =
        sqlx::query_as("SELECT COUNT(*) FROM media_upload_targets WHERE name = 'Late.png'")
            .fetch_one(&app.state.db)
            .await
            .unwrap();
    assert_eq!(n, 1, "an unreachable bucket keeps the row");
    assert!(store.lock().unwrap().contains_key(&late));
}

#[tokio::test]
async fn blob_uploads_use_the_default_bucket_and_serve_a_redirect() {
    let app = App::new().await;
    let (endpoint, store) = (app.endpoint.clone(), app.store.clone());
    let data = b"thumbnail bytes";
    let sha = sha256_hex(data);

    let up = app
        .call(
            "POST",
            "/v1/blobs/uploads",
            Some(json!({ "sha256": sha, "size": data.len() })),
        )
        .await
        .ok()
        .json();
    assert_eq!(up["already_present"], false);
    assert_eq!(up["method"], "PUT");
    assert!(up["expires_at"].is_string());
    let headers = up["headers"].as_object().unwrap();
    assert_eq!(headers["x-amz-meta-sha256"], json!(sha));
    assert!(headers.contains_key("x-amz-checksum-sha256"));
    assert!(
        !headers.contains_key("content-length"),
        "the client's HTTP stack sends it"
    );
    assert!(up["url"].as_str().unwrap().starts_with(&endpoint));

    let (row_sha, row_space, row_size): (String, Option<String>, i64) =
        sqlx::query_as("SELECT sha256, space_id, size FROM bucket_blobs WHERE sha256 = ?")
            .bind(&sha)
            .fetch_one(&app.state.db)
            .await
            .unwrap();
    assert_eq!(
        (row_sha.as_str(), row_space, row_size),
        (sha.as_str(), None, data.len() as i64)
    );

    assert!(s3_put(&up, data).await.status().is_success());
    let key = format!("signage/.stillframe/blobs/{sha}");
    assert_eq!(store.lock().unwrap().get(&key).unwrap(), data);

    // Media first. Bucket blobs next. GET and HEAD redirect.
    let r = app
        .call("GET", &format!("/v1/blobs/{sha}"), None)
        .await
        .found();
    let loc = r.headers[header::LOCATION].to_str().unwrap().to_string();
    assert!(loc.starts_with(&endpoint) && loc.contains("X-Amz-Signature"));
    assert_eq!(
        &reqwest::get(&loc).await.unwrap().bytes().await.unwrap()[..],
        data
    );
    let r = app
        .call("HEAD", &format!("/v1/blobs/{sha}"), None)
        .await
        .found();
    assert!(r.headers.contains_key(header::LOCATION));

    // Request again. Object already in bucket.
    let r = app
        .call(
            "POST",
            "/v1/blobs/uploads",
            Some(json!({ "sha256": sha, "size": data.len() })),
        )
        .await
        .ok();
    assert_eq!(r.json()["already_present"], true);

    // 25 MiB limit for an org admin's floor plans. Invalid hash refused.
    let _r = app
        .call(
            "POST",
            "/v1/blobs/uploads",
            Some(json!({ "sha256": sha, "size": 25 * 1024 * 1024 + 1 })),
        )
        .await
        .expect(StatusCode::PAYLOAD_TOO_LARGE);
    // A thumbnail is held to 5 MiB, even for an org admin.
    let g = app.space().await;
    let folder = app.folder(&g).await;
    let r = app
        .call(
            "POST",
            "/v1/blobs/uploads",
            Some(json!({ "sha256": sha, "size": 5 * 1024 * 1024 + 1, "folder_id": folder })),
        )
        .await
        .expect(StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(r.json()["params"]["max_bytes"], 5 * 1024 * 1024);
    let _r = app
        .call(
            "POST",
            "/v1/blobs/uploads",
            Some(json!({ "sha256": "nope", "size": 1 })),
        )
        .await
        .bad_request();

    // No storage. Nowhere to put blob.
    let app = App::bare().await;
    let r = app
        .call(
            "POST",
            "/v1/blobs/uploads",
            Some(json!({ "sha256": sha, "size": data.len() })),
        )
        .await;
    assert_eq!(r.unprocessable().error_code(), "storage_not_configured");
}

#[tokio::test]
async fn blob_uploads_for_a_folder_need_edit_there() {
    let o = org().await;
    let app = &o.app;
    let folder = app.folder(&o.lobby).await;

    // Operator can't sign. Kitchen can't use Lobby folder.
    let data = b"folder blob";
    let sha = sha256_hex(data);
    let body = json!({ "sha256": sha, "size": data.len(), "folder_id": folder });
    for (token, status) in [
        (&o.lo, StatusCode::FORBIDDEN),
        (&o.ke, StatusCode::NOT_FOUND),
    ] {
        let r = app
            .call_as(token, "POST", "/v1/blobs/uploads", Some(body.clone()))
            .await;
        assert_eq!(r.status, status);
    }

    let sha = app.upload_bucket_in(&o.le, Some(&folder), data).await;
    assert_eq!(
        stored(app, &format!(".stillframe/blobs/{sha}")).unwrap(),
        data
    );
    let (space,): (Option<String>,) =
        sqlx::query_as("SELECT space_id FROM bucket_blobs WHERE sha256 = ?")
            .bind(&sha)
            .fetch_one(&app.state.db)
            .await
            .unwrap();
    assert_eq!(space.as_deref(), Some(o.lobby.as_str()));
}

#[tokio::test]
async fn thumbnails_and_floor_plan_images_must_be_bucket_blobs() {
    let app = App::new().await;
    let store = app.store.clone();
    let g = app.space().await;
    let folder = app.folder(&g).await;

    let main = b"main bytes";
    let main_sha = sha256_hex(main);
    let up = s3_target(&app, &folder, "Main.png", &main_sha, main.len() as i64)
        .await
        .json();
    assert!(s3_put(&up, main).await.status().is_success());

    let body = |name: &str, thumbnail: &str| json!({ "folder_id": folder, "name": name, "kind": "image", "sha256": main_sha, "mime": "image/png", "thumbnail_sha256": thumbnail });

    // Media file isn't bucket blob.
    let r = app
        .call("POST", "/v1/media", Some(body("One.png", &main_sha)))
        .await;
    assert_eq!(r.unprocessable().error_code(), "blob_missing");

    // Signing insufficient. Object must exist at recorded size.
    let thumb = b"thumbnail bytes";
    let thumb_sha = sha256_hex(thumb);
    let sign = || {
        app.call(
            "POST",
            "/v1/blobs/uploads",
            Some(json!({ "sha256": thumb_sha, "size": thumb.len() })),
        )
    };
    let up = sign().await.json();
    let r = app
        .call("POST", "/v1/media", Some(body("One.png", &thumb_sha)))
        .await;
    assert_eq!(r.json()["reason"], "thumbnail");

    assert!(s3_put(&up, thumb).await.status().is_success());
    let r = app
        .call("POST", "/v1/media", Some(body("Main.png", &thumb_sha)))
        .await
        .created();
    let media = id(&r);
    assert_eq!(r.json()["thumbnail_sha256"], thumb_sha);
    let _r = app
        .call("GET", &format!("/v1/blobs/{thumb_sha}"), None)
        .await
        .found();

    // Replacement needs new thumbnail. Frees old.
    let new_thumb = b"new thumbnail";
    let new_thumb_sha = sha256_hex(new_thumb);
    let replace_url = format!("/v1/media/{media}/replace");
    let replace = |thumbnail: &str| {
        app.call(
            "POST",
            &replace_url,
            Some(json!({ "name": "Main.png", "kind": "image", "sha256": main_sha, "mime": "image/png", "thumbnail_sha256": thumbnail })),
        )
    };
    let r = replace(&new_thumb_sha).await;
    assert_eq!(r.unprocessable().error_code(), "blob_missing");
    let up = app
        .call(
            "POST",
            "/v1/blobs/uploads",
            Some(json!({ "sha256": new_thumb_sha, "size": new_thumb.len() })),
        )
        .await
        .json();
    assert!(s3_put(&up, new_thumb).await.status().is_success());
    assert_eq!(
        replace(&new_thumb_sha).await.ok().json()["thumbnail_sha256"],
        new_thumb_sha
    );
    let old_key = format!("signage/.stillframe/blobs/{thumb_sha}");
    assert!(!store.lock().unwrap().contains_key(&old_key));
    let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM bucket_blobs WHERE sha256 = ?")
        .bind(&thumb_sha)
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert_eq!(n, 0);

    // Floor plans follow same rule.
    let plan = b"plan image";
    let plan_sha = sha256_hex(plan);
    let plan_body = |sha: &str| json!({ "name": "Ground", "image_sha256": sha });
    let r = app
        .call("POST", "/v1/floor-plans", Some(plan_body(&plan_sha)))
        .await;
    assert_eq!(r.unprocessable().error_code(), "blob_missing");
    let up = app
        .call(
            "POST",
            "/v1/blobs/uploads",
            Some(json!({ "sha256": plan_sha, "size": plan.len() })),
        )
        .await
        .json();
    let r = app
        .call("POST", "/v1/floor-plans", Some(plan_body(&plan_sha)))
        .await;
    assert_eq!(r.unprocessable().error_code(), "blob_missing");
    assert!(s3_put(&up, plan).await.status().is_success());
    let r = app
        .call("POST", "/v1/floor-plans", Some(plan_body(&plan_sha)))
        .await
        .created();
    let plan_id = id(&r);

    let new_plan = b"new plan image";
    let new_plan_sha = sha256_hex(new_plan);
    let r = app
        .call(
            "PUT",
            &format!("/v1/floor-plans/{plan_id}"),
            Some(plan_body(&new_plan_sha)),
        )
        .await;
    assert_eq!(r.unprocessable().error_code(), "blob_missing");
    let up = app
        .call(
            "POST",
            "/v1/blobs/uploads",
            Some(json!({ "sha256": new_plan_sha, "size": new_plan.len() })),
        )
        .await
        .json();
    assert!(s3_put(&up, new_plan).await.status().is_success());
    let r = app
        .call(
            "PUT",
            &format!("/v1/floor-plans/{plan_id}"),
            Some(plan_body(&new_plan_sha)),
        )
        .await
        .ok();
    assert_eq!(r.json()["image_sha256"], new_plan_sha);
    let old_key = format!("signage/.stillframe/blobs/{plan_sha}");
    assert!(!store.lock().unwrap().contains_key(&old_key));

    // A wrongly recorded size is corrected from the stored object, whose hash vouches for it.
    let bad = b"bad plan image";
    let bad_sha = sha256_hex(bad);
    let up = app
        .call(
            "POST",
            "/v1/blobs/uploads",
            Some(json!({ "sha256": bad_sha, "size": bad.len() })),
        )
        .await
        .json();
    assert!(s3_put(&up, bad).await.status().is_success());
    sqlx::query("UPDATE bucket_blobs SET size = size + 1 WHERE sha256 = ?")
        .bind(&bad_sha)
        .execute(&app.state.db)
        .await
        .unwrap();
    app.call(
        "PUT",
        &format!("/v1/floor-plans/{plan_id}"),
        Some(plan_body(&bad_sha)),
    )
    .await
    .ok();
    let size: i64 = sqlx::query_scalar("SELECT size FROM bucket_blobs WHERE sha256 = ?")
        .bind(&bad_sha)
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert_eq!(size, bad.len() as i64);

    // Deleting plan frees image.
    let _r = app
        .call("DELETE", &format!("/v1/floor-plans/{plan_id}"), None)
        .await
        .no_content();
    let key = format!("signage/.stillframe/blobs/{bad_sha}");
    assert!(!store.lock().unwrap().contains_key(&key));
    let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM bucket_blobs WHERE sha256 = ?")
        .bind(&bad_sha)
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn bucket_blob_cleanup_removes_only_old_unreferenced_objects() {
    let app = App::new().await;
    let store = app.store.clone();
    let g = app.space().await;
    let folder = app.folder(&g).await;

    // Never referenced.
    let orphan = b"orphan blob";
    let orphan_sha = sha256_hex(orphan);
    let up = app
        .call(
            "POST",
            "/v1/blobs/uploads",
            Some(json!({ "sha256": orphan_sha, "size": orphan.len() })),
        )
        .await
        .json();
    assert!(s3_put(&up, orphan).await.status().is_success());

    // Referenced by media thumbnail.
    let thumb = b"kept thumbnail";
    let thumb_sha = app.upload_bucket(thumb).await;
    let main = b"cleanup main";
    let main_sha = sha256_hex(main);
    let up = s3_target(&app, &folder, "Main.png", &main_sha, main.len() as i64)
        .await
        .json();
    assert!(s3_put(&up, main).await.status().is_success());
    let _r = app
        .call(
            "POST",
            "/v1/media",
            Some(json!({ "folder_id": folder, "name": "Main.png", "kind": "image", "sha256": main_sha, "mime": "image/png", "thumbnail_sha256": thumb_sha })),
        )
        .await.created();

    sqlx::query("UPDATE bucket_blobs SET created_at = '2000-01-01T00:00:00.000Z'")
        .execute(&app.state.db)
        .await
        .unwrap();
    screen_server::routes::sweep_uploads_once(&app.state).await;

    let orphan_key = format!("signage/.stillframe/blobs/{orphan_sha}");
    let thumb_key = format!("signage/.stillframe/blobs/{thumb_sha}");
    {
        let store = store.lock().unwrap();
        assert!(!store.contains_key(&orphan_key));
        assert_eq!(store.get(&thumb_key).unwrap(), thumb);
    }
    let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM bucket_blobs WHERE sha256 = ?")
        .bind(&orphan_sha)
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert_eq!(n, 0);
    let (n,): (i64,) = sqlx::query_as("SELECT COUNT(*) FROM bucket_blobs WHERE sha256 = ?")
        .bind(&thumb_sha)
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert_eq!(n, 1);
}

#[tokio::test]
async fn media_is_looked_up_by_source_hash_and_fingerprint() {
    let app = App::new().await;
    let g = app.space().await;
    let folder = app.folder(&g).await;

    let (passthrough, sha) = app.media(&g, "image", "image/png", b"png-bytes").await;
    let r = app
        .call("GET", &format!("/v1/media?source_sha256={sha}"), None)
        .await;
    assert_eq!(r.json().as_array().unwrap().len(), 1);
    assert_eq!(r.json()[0]["id"], passthrough.as_str());
    assert_eq!(r.json()[0]["source_sha256"], sha.as_str());

    let original = sha256_hex(b"original-prores");
    let transcoded = app.put_file(&folder, "t.mov", b"hevc-bytes").await;
    let r = app
        .call(
            "POST",
            "/v1/media",
            Some(json!({ "folder_id": folder, "name": "t.mov", "kind": "video", "sha256": transcoded, "mime": "video/quicktime", "source_sha256": original })),
        )
        .await.created();
    assert_eq!(r.json()["source_sha256"], original.as_str());
    let r = app
        .call("GET", &format!("/v1/media?source_sha256={original}"), None)
        .await;
    assert_eq!(r.json().as_array().unwrap().len(), 1);
    assert_eq!(r.json()[0]["sha256"], transcoded.as_str());

    let r = app
        .call(
            "GET",
            &format!("/v1/media?source_sha256={}", "f".repeat(64)),
            None,
        )
        .await;
    assert!(r.json().as_array().unwrap().is_empty());
    let _r = app
        .call("GET", "/v1/media?source_sha256=nope", None)
        .await
        .bad_request();

    let fp = "a".repeat(64);
    let other_fp = "b".repeat(64);

    // old row without fingerprint is unaffected
    let (old_id, _) = app.media(&g, "image", "image/png", b"old-no-fp").await;
    let r = app.call("GET", &format!("/v1/media/{old_id}"), None).await;
    assert!(r.json()["source_fingerprint"].is_null());

    // stored and returned on create
    let original = sha256_hex(b"fp-original");
    let transcoded = app.put_file(&folder, "v.mov", b"fp-hevc").await;
    let r = app
        .call(
            "POST",
            "/v1/media",
            Some(json!({
                "folder_id": folder, "name": "v.mov", "kind": "video",
                "sha256": transcoded, "mime": "video/quicktime",
                "source_sha256": original, "source_fingerprint": fp
            })),
        )
        .await
        .created();
    let media_id = r.id();
    assert_eq!(r.json()["source_fingerprint"], fp.as_str());
    assert_eq!(r.json()["source_sha256"], original.as_str());

    // filter returns match
    let r = app
        .call("GET", &format!("/v1/media?source_fingerprint={fp}"), None)
        .await;
    let list = r.json().as_array().unwrap().clone();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["id"], media_id.as_str());

    // combined with source_sha256 filter
    let r = app
        .call(
            "GET",
            &format!("/v1/media?source_sha256={original}&source_fingerprint={fp}"),
            None,
        )
        .await;
    assert_eq!(r.json().as_array().unwrap().len(), 1);
    let r = app
        .call(
            "GET",
            &format!("/v1/media?source_sha256={original}&source_fingerprint={other_fp}"),
            None,
        )
        .await;
    assert!(r.json().as_array().unwrap().is_empty());

    // no matches
    let r = app
        .call(
            "GET",
            &format!("/v1/media?source_fingerprint={}", "c".repeat(64)),
            None,
        )
        .await;
    assert!(r.json().as_array().unwrap().is_empty());

    // invalid value rejected
    let _r = app
        .call("GET", "/v1/media?source_fingerprint=nope", None)
        .await
        .bad_request();
    let bad = app
        .call(
            "POST",
            "/v1/media",
            Some(json!({
                "folder_id": folder, "name": "bad.mov", "kind": "video",
                "sha256": transcoded, "mime": "video/quicktime",
                "source_fingerprint": "NOPE"
            })),
        )
        .await;
    assert_eq!(bad.status, 400);
}

#[tokio::test]
async fn media_source_fingerprint_scoped_to_visible_spaces() {
    let o = org().await;
    let app = &o.app;
    let folder = app.folder(&o.lobby).await;
    let fp = "e".repeat(64);
    let sha = app.put_file(&folder, "a.mov", b"fp-scope").await;
    let _ = app
        .call(
            "POST",
            "/v1/media",
            Some(json!({
                "folder_id": folder, "name": "a.mov", "kind": "video",
                "sha256": sha, "mime": "video/quicktime", "source_fingerprint": fp
            })),
        )
        .await
        .created();

    // lobby editor sees it, kitchen editor does not
    let r = app
        .call_as(
            &o.le,
            "GET",
            &format!("/v1/media?source_fingerprint={fp}"),
            None,
        )
        .await;
    assert_eq!(r.json().as_array().unwrap().len(), 1);
    let r = app
        .call_as(
            &o.ke,
            "GET",
            &format!("/v1/media?source_fingerprint={fp}"),
            None,
        )
        .await;
    assert!(r.json().as_array().unwrap().is_empty());
}

#[tokio::test]
async fn media_replace_keeps_id_and_bumps_playlists() {
    let app = App::new().await;
    let g = app.space().await;
    let folder = app.folder(&g).await;
    let (media_id, old_sha) = app.media(&g, "video", "video/mp4", b"first-cut").await;
    let (other, _) = app.media(&g, "video", "video/mp4", b"other").await;
    let other_name = app
        .call("GET", &format!("/v1/media/{other}"), None)
        .await
        .json()["name"]
        .as_str()
        .unwrap()
        .to_string();
    let r = app
        .call("POST", "/v1/playlists", Some(json!({ "space_id": g, "name": "P", "items": [{ "kind": "video", "media_id": media_id }] })))
        .await;
    let pid = r.id();

    let new_sha = sha256_hex(b"second-cut");
    let r = app
        .call("POST", "/v1/media/uploads", Some(json!({ "folder_id": folder, "name": "Cut.mov", "sha256": new_sha, "size": 10, "mime": "video/quicktime", "replaces": media_id })))
        .await.ok();
    assert!(s3_put(&r.json(), b"second-cut").await.status().is_success());

    let r = app
        .call("POST", &format!("/v1/media/{media_id}/replace"), Some(json!({ "name": "Cut.png", "kind": "image", "sha256": new_sha, "mime": "image/png" })))
        .await;
    assert_eq!(r.json()["code"], "kind_mismatch");
    let body = |name: &str| json!({ "name": name, "kind": "video", "sha256": new_sha, "mime": "video/quicktime", "duration_ms": 5000 });
    let _r = app
        .call(
            "POST",
            &format!("/v1/media/{media_id}/replace"),
            Some(body(&other_name)),
        )
        .await
        .conflict();

    let r = app
        .call(
            "POST",
            &format!("/v1/media/{media_id}/replace"),
            Some(body("Cut.mov")),
        )
        .await
        .ok();
    assert_eq!(r.json()["id"], media_id.as_str());
    assert_eq!(r.json()["sha256"], new_sha.as_str());
    assert_eq!(r.json()["name"], "Cut.mov");
    assert_eq!(r.json()["size"], 10);
    assert_eq!(r.json()["duration_ms"], 5000);
    assert!(r.json().get("width").is_none_or(serde_json::Value::is_null));

    assert_eq!(app.blob(&old_sha).await, None);
    assert_eq!(app.blob(&new_sha).await.unwrap(), b"second-cut");
    let r = app.call("GET", &format!("/v1/playlists/{pid}"), None).await;
    assert_eq!(r.json()["version"], 2);

    let _r = app
        .call("POST", "/v1/media/uploads", Some(json!({ "folder_id": app.folder(&app.space().await).await, "name": "x.mov", "sha256": new_sha, "size": 10, "mime": "video/quicktime", "replaces": media_id })))
        .await.bad_request();

    // A replace stores the new source fingerprint, and clears it when omitted.
    let fp = "d".repeat(64);
    let mut with = body("Cut.mov");
    with["source_fingerprint"] = json!(fp);
    for (input, want) in [(with, json!(fp)), (body("Cut.mov"), Value::Null)] {
        let r = app
            .call(
                "POST",
                &format!("/v1/media/{media_id}/replace"),
                Some(input),
            )
            .await
            .ok();
        assert_eq!(r.json()["source_fingerprint"], want);
        assert_eq!(r.json()["id"], media_id.as_str());
    }
}

#[tokio::test]
async fn quality_profiles_crud_and_space_assignment() {
    let o = org().await;
    let app = &o.app;

    // Seeds present.
    let r = app.call("GET", "/v1/quality-profiles", None).await.ok();
    let list = r.json().as_array().unwrap().clone();
    assert_eq!(list.len(), 3);
    let stdp = list.iter().find(|p| p["id"] == "standard-1080p").unwrap();
    assert_eq!(stdp["name"], "1080p (save storage)");
    assert_eq!(stdp["max_long_edge"], 1920);
    assert_eq!(stdp["video_bitrate_bps"], 12_000_000);
    assert_eq!(stdp["codec"], "hevc");
    assert_eq!(stdp["reencode_within_limits"], false);
    assert_eq!(stdp["is_default"], false);
    assert_eq!(stdp["keep_original"], false);
    let keep = list.iter().find(|p| p["id"] == "keep-original").unwrap();
    assert_eq!(keep["name"], "Keep original");
    assert_eq!(keep["keep_original"], true);
    assert_eq!(keep["is_default"], true);
    // Built in: it can be chosen, but not changed or deleted.
    for (method, body) in [
        ("PATCH", Some(json!({"name": "Mine"}))),
        ("PATCH", Some(json!({"max_long_edge": 1920}))),
        ("DELETE", None),
    ] {
        let r = app
            .call(method, "/v1/quality-profiles/keep-original", body)
            .await;
        assert_eq!(r.status, StatusCode::CONFLICT, "{method}");
        assert_eq!(r.json()["code"], "builtin_profile");
    }
    let high = list.iter().find(|p| p["id"] == "high-4k").unwrap();
    assert_eq!(high["is_default"], false);

    // Non-admin member can list but not mutate.
    let r = app
        .call_as(&o.le, "GET", "/v1/quality-profiles", None)
        .await;
    assert_eq!(r.status, StatusCode::OK);
    for (method, path, body) in [
        (
            "POST",
            "/v1/quality-profiles".to_string(),
            Some(
                json!({"name":"X","max_long_edge":1920,"video_bitrate_bps":1000000,"codec":"hevc"}),
            ),
        ),
        (
            "PATCH",
            "/v1/quality-profiles/standard-1080p".to_string(),
            Some(json!({"name":"Y"})),
        ),
        ("DELETE", "/v1/quality-profiles/high-4k".to_string(), None),
    ] {
        let r = app.call_as(&o.le, method, &path, body).await;
        assert_eq!(r.status, StatusCode::FORBIDDEN, "{method} {path}");
    }

    // Validation limits.
    for body in [
        json!({"name":"","max_long_edge":1920,"video_bitrate_bps":1000000,"codec":"hevc"}),
        json!({"name":"Ok","max_long_edge":100,"video_bitrate_bps":1000000,"codec":"hevc"}),
        json!({"name":"Ok","max_long_edge":8000,"video_bitrate_bps":1000000,"codec":"hevc"}),
        json!({"name":"Ok","max_long_edge":1920,"video_bitrate_bps":499999,"codec":"hevc"}),
        json!({"name":"Ok","max_long_edge":1920,"video_bitrate_bps":200000001,"codec":"hevc"}),
        json!({"name":"Ok","max_long_edge":1920,"video_bitrate_bps":1000000,"codec":"vp9"}),
    ] {
        let r = app
            .call("POST", "/v1/quality-profiles", Some(body.clone()))
            .await;
        assert_eq!(r.status, StatusCode::BAD_REQUEST, "{body}");
    }

    // Create as admin.
    let r = app
        .call(
            "POST",
            "/v1/quality-profiles",
            Some(json!({
                "name": "Low",
                "max_long_edge": 1280,
                "video_bitrate_bps": 5000000,
                "codec": "h264",
                "reencode_within_limits": true,
                "is_default": false
            })),
        )
        .await
        .created();
    let low = r.json();
    let low_id = low["id"].as_str().unwrap().to_string();
    assert_eq!(low["name"], "Low");
    assert_eq!(low["max_long_edge"], 1280);
    assert_eq!(low["codec"], "h264");
    assert_eq!(low["reencode_within_limits"], true);
    assert_eq!(low["is_default"], false);

    // Single default invariant: setting is_default clears others.
    let r = app
        .call(
            "PATCH",
            &format!("/v1/quality-profiles/{low_id}"),
            Some(json!({"is_default": true})),
        )
        .await
        .ok();
    assert_eq!(r.json()["is_default"], true);
    let list = app.get("/v1/quality-profiles").await;
    let defaults: Vec<_> = list
        .as_array()
        .unwrap()
        .iter()
        .filter(|p| p["is_default"] == true)
        .collect();
    assert_eq!(defaults.len(), 1);
    assert_eq!(defaults[0]["id"], low_id);

    // Cannot unset the only default.
    let r = app
        .call(
            "PATCH",
            &format!("/v1/quality-profiles/{low_id}"),
            Some(json!({"is_default": false})),
        )
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert_eq!(r.json()["reason"], "default_required");

    // Restore standard as default.
    let _r = app
        .call(
            "PATCH",
            "/v1/quality-profiles/standard-1080p",
            Some(json!({"is_default": true})),
        )
        .await
        .ok();

    // Delete default refused.
    let r = app
        .call("DELETE", "/v1/quality-profiles/standard-1080p", None)
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert_eq!(r.json()["reason"], "default_profile");

    // Space assignment and effective id fallback.
    let s = app.get(&format!("/v1/spaces/{}", o.lobby)).await;
    assert_eq!(s["quality_profile_id"], json!(null));
    assert_eq!(s["effective_quality_profile_id"], "standard-1080p");

    // Unknown profile rejected.
    let r = app
        .call(
            "PATCH",
            &format!("/v1/spaces/{}", o.lobby),
            Some(json!({"quality_profile_id": "nope"})),
        )
        .await;
    assert_eq!(r.status, StatusCode::BAD_REQUEST);
    assert_eq!(r.json()["reason"], "unknown_quality_profile");

    // Assign.
    let r = app
        .call(
            "PATCH",
            &format!("/v1/spaces/{}", o.lobby),
            Some(json!({"quality_profile_id": "high-4k"})),
        )
        .await
        .ok();
    assert_eq!(r.json()["quality_profile_id"], "high-4k");
    assert_eq!(r.json()["effective_quality_profile_id"], "high-4k");

    // Delete in-use refused (409).
    let r = app
        .call("DELETE", "/v1/quality-profiles/high-4k", None)
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert_eq!(r.json()["reason"], "profile_in_use");

    // Clear assignment.
    let r = app
        .call(
            "PATCH",
            &format!("/v1/spaces/{}", o.lobby),
            Some(json!({"quality_profile_id": null})),
        )
        .await
        .ok();
    assert_eq!(r.json()["quality_profile_id"], json!(null));
    assert_eq!(r.json()["effective_quality_profile_id"], "standard-1080p");

    // Now delete works.
    let r = app
        .call("DELETE", "/v1/quality-profiles/high-4k", None)
        .await;
    assert_eq!(r.status, StatusCode::NO_CONTENT);
    let list = app.get("/v1/quality-profiles").await;
    assert!(list
        .as_array()
        .unwrap()
        .iter()
        .all(|p| p["id"] != "high-4k"));

    // Duplicate name rejected.
    let r = app
        .call(
            "POST",
            "/v1/quality-profiles",
            Some(json!({"name":"keep original","max_long_edge":1920,"video_bitrate_bps":1000000,"codec":"hevc"})),
        )
        .await;
    assert_eq!(r.status, StatusCode::CONFLICT);
    assert_eq!(r.json()["reason"], "name_taken");
}

#[tokio::test]
async fn soundtracks_lifecycle() {
    let app = App::new().await;
    let g = app.space().await;
    let (a1, _) = app.media(&g, "audio", "audio/mp4", b"a1").await;
    let (a2, _) = app.media(&g, "audio", "audio/mp4", b"a2").await;

    let created = app
        .call(
            "POST",
            "/v1/soundtracks",
            Some(json!({
                "space_id": g, "name": "Music", "tracks": [a1.clone()],
                "shuffle": true, "volume": 0.5, "duck_volume": 0.3, "fade_ms": 2000,
            })),
        )
        .await
        .created()
        .json();
    let id = created["id"].as_str().unwrap();
    assert_eq!(created["space_id"], g.as_str());
    assert_eq!(created["version"], 1);
    assert_eq!(created["tracks"], json!([a1.clone()]));
    assert_eq!(created["shuffle"], true);
    assert_eq!(created["volume"], 0.5);
    assert_eq!(created["fade_ms"], 2000);
    assert_eq!(created["access"], "edit");
    assert!(created.get("folder_id").is_none());

    let list = app.get(&format!("/v1/soundtracks?space_id={g}")).await;
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["id"], id);
    assert_eq!(list[0]["track_count"], 1);
    assert_eq!(list[0]["access"], "edit");
    assert!(list[0].get("tracks").is_none());

    let got = app.get(&format!("/v1/soundtracks/{id}")).await;
    assert_eq!(got["name"], "Music");
    assert_eq!(got["tracks"], json!([a1.clone()]));

    let update = |base: i64, name: &str, tracks: Value| {
        json!({
            "base_version": base, "name": name, "shuffle": false,
            "volume": 0.8, "duck_volume": 0.2, "fade_ms": 1500, "tracks": tracks,
        })
    };
    let updated = app
        .call(
            "PUT",
            &format!("/v1/soundtracks/{id}"),
            Some(update(1, "Music 2", json!([a2.clone(), a1.clone()]))),
        )
        .await
        .ok()
        .json();
    assert_eq!(updated["version"], 2);
    assert_eq!(updated["name"], "Music 2");
    assert_eq!(updated["tracks"], json!([a2.clone(), a1.clone()]));

    let conflict = app
        .call(
            "PUT",
            &format!("/v1/soundtracks/{id}"),
            Some(update(1, "Stale", json!([a1.clone()]))),
        )
        .await
        .conflict()
        .json();
    assert_eq!(conflict["code"], "version_conflict");
    assert_eq!(conflict["reason"], "soundtrack");
    assert_eq!(conflict["current"]["version"], 2);

    let linked: Vec<(String,)> = sqlx::query_as(
        "SELECT media_id FROM soundtrack_media WHERE soundtrack_id = ? ORDER BY media_id",
    )
    .bind(id)
    .fetch_all(&app.state.db)
    .await
    .unwrap();
    assert_eq!(linked.len(), 2);

    let outer = app
        .call(
            "POST",
            "/v1/folders",
            Some(json!({ "space_id": g, "name": "Outer" })),
        )
        .await
        .created()
        .id();
    let inner = app
        .call(
            "POST",
            "/v1/folders",
            Some(json!({ "space_id": g, "parent_id": outer.clone(), "name": "Inner" })),
        )
        .await
        .created()
        .id();
    let moved = app
        .call(
            "PATCH",
            &format!("/v1/soundtracks/{id}"),
            Some(json!({ "folder_id": inner.clone() })),
        )
        .await
        .ok()
        .json();
    assert_eq!(moved["folder_id"], inner.as_str());
    assert_eq!(moved["version"], 2);

    let _r = app
        .call("DELETE", &format!("/v1/folders/{inner}"), None)
        .await
        .no_content();
    let reparented = app.get(&format!("/v1/soundtracks/{id}")).await;
    assert_eq!(reparented["folder_id"], outer.as_str());
    assert_eq!(reparented["version"], 2);

    let _r = app
        .call("DELETE", &format!("/v1/soundtracks/{id}"), None)
        .await
        .no_content();
    let gone = app
        .call("GET", &format!("/v1/soundtracks/{id}"), None)
        .await
        .not_found()
        .json();
    assert_eq!(gone["reason"], "soundtrack_not_visible");
}

#[tokio::test]
async fn soundtrack_validation() {
    let app = App::new().await;
    let g = app.space().await;
    let other = app.space().await;
    let (audio, _) = app.media(&g, "audio", "audio/mp4", b"a").await;
    let (video, _) = app.media(&g, "video", "video/mp4", b"v").await;
    let (foreign, _) = app.media(&other, "audio", "audio/mp4", b"f").await;
    let foreign_folder = app.folder(&other).await;

    let create = |body: Value| app.call("POST", "/v1/soundtracks", Some(body));

    let r = create(json!({ "space_id": g, "name": "Empty", "tracks": [] }))
        .await
        .unprocessable();
    assert_eq!(r.json()["code"], "invalid_soundtrack");
    assert_eq!(r.json()["reason"], "soundtrack_needs_track");

    let r = create(json!({ "space_id": g, "name": "Video", "tracks": [video.clone()] }))
        .await
        .unprocessable();
    assert_eq!(r.json()["reason"], "soundtrack_track_invalid");
    assert_eq!(r.json()["params"]["track"], 0);
    assert_eq!(r.json()["params"]["kind"], "video");

    let r =
        create(json!({ "space_id": g, "name": "Far", "tracks": [audio.clone(), foreign.clone()] }))
            .await
            .unprocessable();
    assert_eq!(r.json()["reason"], "soundtrack_track_invalid");
    assert_eq!(r.json()["params"]["track"], 1);
    assert_eq!(r.json()["params"]["media"], foreign.as_str());

    let r =
        create(json!({ "space_id": g, "name": "Loud", "volume": 1.1, "tracks": [audio.clone()] }))
            .await
            .unprocessable();
    assert_eq!(r.json()["reason"], "soundtrack_volume");
    let r = create(json!({ "space_id": g, "name": "Low duck", "duck_volume": -0.1, "tracks": [audio.clone()] }))
        .await
        .unprocessable();
    assert_eq!(r.json()["reason"], "soundtrack_volume");

    let r = create(
        json!({ "space_id": g, "name": "Long", "fade_ms": 60001, "tracks": [audio.clone()] }),
    )
    .await
    .unprocessable();
    assert_eq!(r.json()["reason"], "soundtrack_fade");
    let r = create(
        json!({ "space_id": g, "name": "Negative", "fade_ms": -1, "tracks": [audio.clone()] }),
    )
    .await
    .unprocessable();
    assert_eq!(r.json()["reason"], "soundtrack_fade");

    let r = create(json!({
        "space_id": g, "name": "Away", "folder_id": foreign_folder, "tracks": [audio.clone()],
    }))
    .await
    .unprocessable();
    assert_eq!(r.json()["code"], "invalid_folder");
    assert_eq!(r.json()["reason"], "folder_unknown");

    let r = create(json!({ "space_id": g, "name": "  ", "tracks": [audio.clone()] }))
        .await
        .bad_request();
    assert_eq!(r.json()["reason"], "name_empty");
}

#[tokio::test]
async fn soundtrack_roles_and_copy_permissions() {
    let o = org().await;
    let (audio, _) = o.app.media(&o.lobby, "audio", "audio/mp4", b"music").await;
    let created = o
        .app
        .call_as(
            &o.le,
            "POST",
            "/v1/soundtracks",
            Some(json!({
                "space_id": o.lobby, "name": "Lobby music", "tracks": [audio.clone()],
            })),
        )
        .await
        .created()
        .json();
    let id = created["id"].as_str().unwrap();

    let seen = o.app.get_as(&o.lo, &format!("/v1/soundtracks/{id}")).await;
    assert_eq!(seen["access"], "view");
    let list = o
        .app
        .get_as(&o.lo, &format!("/v1/soundtracks?space_id={}", o.lobby))
        .await;
    assert_eq!(list[0]["access"], "view");

    let update = json!({
        "base_version": 1, "name": "Changed", "shuffle": false,
        "volume": 0.8, "duck_volume": 0.2, "fade_ms": 1500, "tracks": [audio.clone()],
    });
    let r = o
        .app
        .call_as(&o.lo, "PUT", &format!("/v1/soundtracks/{id}"), Some(update))
        .await
        .forbidden();
    assert_eq!(r.json()["reason"], "soundtrack_edit_required");
    let r = o
        .app
        .call_as(
            &o.lo,
            "PATCH",
            &format!("/v1/soundtracks/{id}"),
            Some(json!({ "folder_id": null })),
        )
        .await
        .forbidden();
    assert_eq!(r.json()["reason"], "soundtrack_edit_required");
    let r = o
        .app
        .call_as(&o.lo, "DELETE", &format!("/v1/soundtracks/{id}"), None)
        .await
        .forbidden();
    assert_eq!(r.json()["reason"], "soundtrack_edit_required");

    let r = o
        .app
        .call_as(&o.ke, "GET", &format!("/v1/soundtracks/{id}"), None)
        .await
        .not_found();
    assert_eq!(r.json()["reason"], "soundtrack_not_visible");
    let r = o
        .app
        .call_as(
            &o.ke,
            "GET",
            &format!("/v1/soundtracks?space_id={}", o.lobby),
            None,
        )
        .await
        .not_found();
    assert_eq!(r.json()["code"], "not_found");

    let copy_uri = format!("/v1/soundtracks/{id}/copy");
    let copy_body = json!({ "space_id": o.kitchen });
    let r = o
        .app
        .call_as(&o.le, "POST", &copy_uri, Some(copy_body.clone()))
        .await
        .not_found();
    assert_eq!(r.json()["reason"], "space_not_visible");
    let r = o
        .app
        .call_as(&o.ke, "POST", &copy_uri, Some(copy_body.clone()))
        .await
        .not_found();
    assert_eq!(r.json()["reason"], "soundtrack_not_visible");

    let copied = o
        .app
        .call_as(&o.app.token, "POST", &copy_uri, Some(copy_body))
        .await
        .created()
        .json();
    assert_eq!(copied["space_id"], o.kitchen.as_str());
    assert_eq!(copied["name"], "Lobby music");
    assert_eq!(copied["version"], 1);
    assert_ne!(copied["id"], id);
}

#[tokio::test]
async fn soundtrack_copy_and_manifest_summary() {
    let app = App::new().await;
    let g = app.space().await;
    let folder = app
        .call(
            "POST",
            "/v1/folders",
            Some(json!({ "space_id": g, "name": "Tunes" })),
        )
        .await
        .created()
        .id();
    let (audio, _) = app.media(&g, "audio", "audio/mp4", b"music").await;
    let created = app
        .call(
            "POST",
            "/v1/soundtracks",
            Some(json!({
                "space_id": g, "folder_id": folder.clone(), "name": "Music",
                "tracks": [audio.clone()],
            })),
        )
        .await
        .created()
        .json();
    let id = created["id"].as_str().unwrap();
    let (img, _) = app.media(&g, "image", "image/png", b"img").await;
    let _pl = app
        .call(
            "POST",
            "/v1/playlists",
            Some(json!({
                "space_id": g, "name": "Show",
                "soundtrack": { "mode": "set", "soundtrack_id": id },
                "items": [{ "kind": "image", "media_id": img }]
            })),
        )
        .await
        .created();

    let (_screen, device) = pair(&app, &g, "Hall", None).await;
    let first = app
        .call_as(&device, "GET", "/v1/device/manifest", None)
        .await
        .ok();
    let etag = first.headers[header::ETAG].clone();
    let manifest = first.json();
    let sts = manifest["soundtracks"].as_array().unwrap();
    assert_eq!(sts.len(), 1);
    let st = &sts[0];
    assert_eq!(st["id"], id);
    assert_eq!(st["space_id"], g.as_str());
    assert_eq!(st["folder_id"], folder.as_str());
    assert_eq!(st["name"], "Music");
    assert_eq!(st["version"], 1);
    assert_eq!(st["tracks"][0], audio.as_str());
    assert_eq!(st["shuffle"], false);
    assert!(st.get("track_count").is_none());

    let update = json!({
        "base_version": 1, "name": "Music", "shuffle": false,
        "volume": 0.8, "duck_volume": 0.2, "fade_ms": 1500, "tracks": [audio.clone()],
    });
    let _r = app
        .call("PUT", &format!("/v1/soundtracks/{id}"), Some(update))
        .await
        .ok();
    let second = app
        .call_as(&device, "GET", "/v1/device/manifest", None)
        .await
        .ok();
    assert_ne!(second.headers[header::ETAG], etag);
    assert_eq!(second.json()["soundtracks"][0]["version"], 2);

    let dest = app.space().await;
    let copied = app
        .call(
            "POST",
            &format!("/v1/soundtracks/{id}/copy"),
            Some(json!({ "space_id": dest })),
        )
        .await
        .created()
        .json();
    assert_eq!(copied["space_id"], dest.as_str());
    assert_eq!(copied["name"], "Music");
    assert_eq!(copied["version"], 1);
    let copied_id = copied["id"].as_str().unwrap();
    let track = copied["tracks"][0].as_str().unwrap();
    assert_ne!(track, audio.as_str());
    let file = app.get(&format!("/v1/media/{track}")).await;
    assert_eq!(file["kind"], "audio");
    assert_eq!(file["space_id"], dest.as_str());
    let linked: Vec<(String,)> =
        sqlx::query_as("SELECT media_id FROM soundtrack_media WHERE soundtrack_id = ?")
            .bind(copied_id)
            .fetch_all(&app.state.db)
            .await
            .unwrap();
    assert_eq!(linked[0].0, track);

    let named = app
        .call(
            "POST",
            &format!("/v1/soundtracks/{id}/copy"),
            Some(json!({ "space_id": dest, "name": "Other" })),
        )
        .await
        .created()
        .json();
    assert_eq!(named["name"], "Other");
}

#[tokio::test]
async fn manifest_soundtracks_embed_and_prune() {
    let app = App::new().await;
    let g = app.space().await;
    let (aud1, sha1) = app.media(&g, "audio", "audio/mp4", b"aud-1").await;
    let (aud2, sha2) = app.media(&g, "audio", "audio/mp4", b"aud-2").await;
    let (img, _sha_img) = app.media(&g, "image", "image/png", b"img").await;
    let st1 = app
        .call(
            "POST",
            "/v1/soundtracks",
            Some(json!({ "space_id": g, "name": "Used", "tracks": [aud1.clone(), aud2.clone()] })),
        )
        .await
        .created()
        .json();
    let st1_id = st1["id"].as_str().unwrap().to_string();
    let _unused = app
        .call(
            "POST",
            "/v1/soundtracks",
            Some(json!({ "space_id": g, "name": "Unused", "tracks": [aud1.clone()] })),
        )
        .await
        .created();

    let pl1 = app
        .call(
            "POST",
            "/v1/playlists",
            Some(json!({
                "space_id": g, "name": "One",
                "soundtrack": { "mode": "set", "soundtrack_id": st1_id },
                "items": [{ "kind": "image", "media_id": img.clone() }]
            })),
        )
        .await
        .created()
        .json();
    let pl1_id = pl1["id"].as_str().unwrap().to_string();
    let pl2 = app
        .call(
            "POST",
            "/v1/playlists",
            Some(json!({
                "space_id": g, "name": "Two",
                "soundtrack": { "mode": "set", "soundtrack_id": st1_id },
                "items": [{ "kind": "image", "media_id": img.clone() }]
            })),
        )
        .await
        .created()
        .json();
    let pl2_id = pl2["id"].as_str().unwrap().to_string();

    let (_s1, dev1) = pair(&app, &g, "Hall", Some(&pl1_id)).await;
    let r = app
        .call_as(&dev1, "GET", "/v1/device/manifest", None)
        .await
        .ok();
    let etag = r.headers[header::ETAG].clone();
    let m = r.json();

    let sts = m["soundtracks"].as_array().unwrap();
    assert_eq!(sts.len(), 1, "only referenced soundtrack embedded");
    assert!(sts.iter().all(|s| s["name"] != "Unused"));
    assert_eq!(sts[0]["id"], st1_id);
    assert_eq!(sts[0]["tracks"].as_array().unwrap().len(), 2);
    assert_eq!(sts[0]["version"], 1);

    let asset_shas: Vec<String> = m["assets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["sha256"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(asset_shas.iter().filter(|s| *s == &sha1).count(), 1);
    assert_eq!(asset_shas.iter().filter(|s| *s == &sha2).count(), 1);
    let media_ids: Vec<String> = m["media"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(media_ids.iter().filter(|id| *id == &aud1).count(), 1);
    assert_eq!(media_ids.iter().filter(|id| *id == &aud2).count(), 1);

    // editing soundtrack changes etag
    let _r = app
        .call(
            "PUT",
            &format!("/v1/soundtracks/{st1_id}"),
            Some(json!({
                "base_version": 1, "name": "Used", "shuffle": false,
                "volume": 0.5, "duck_volume": 0.2, "fade_ms": 1500,
                "tracks": [aud1.clone(), aud2.clone()]
            })),
        )
        .await
        .ok();
    let r2 = app
        .call_as(&dev1, "GET", "/v1/device/manifest", None)
        .await
        .ok();
    assert_ne!(r2.headers[header::ETAG], etag);

    // second screen sharing the soundtrack gets it too
    let (_s2, dev2) = pair(&app, &g, "Hall 2", Some(&pl2_id)).await;
    let m2 = app.get_as(&dev2, "/v1/device/manifest").await;
    let sts2 = m2["soundtracks"].as_array().unwrap();
    assert_eq!(sts2.len(), 1);
    assert_eq!(sts2[0]["id"], st1_id);

    // missing track is dropped but soundtrack stays
    sqlx::query("UPDATE media SET missing_at = ? WHERE id = ?")
        .bind("2026-01-01T00:00:00Z")
        .bind(&aud2)
        .execute(&app.state.db)
        .await
        .unwrap();
    let m3 = app.get_as(&dev1, "/v1/device/manifest").await;
    let st = &m3["soundtracks"][0];
    let tracks: Vec<String> = st["tracks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(tracks, vec![aud1.clone()]);
    let asset_shas3: Vec<String> = m3["assets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["sha256"].as_str().unwrap().to_string())
        .collect();
    assert!(!asset_shas3.contains(&sha2));
}

#[tokio::test]
async fn soundtrack_media_use_and_sweeping() {
    let app = App::new().await;
    let g = app.space().await;
    let dest = app.space().await;
    let folder = app.folder(&g).await;
    let (audio, _) = app.media(&g, "audio", "audio/mp4", b"first").await;
    let created = app
        .call(
            "POST",
            "/v1/soundtracks",
            Some(json!({ "space_id": g, "name": "Music", "tracks": [audio.clone()] })),
        )
        .await
        .created()
        .json();
    let id = created["id"].as_str().unwrap();

    let usage = app.get(&format!("/v1/media/{audio}/usage")).await;
    assert_eq!(usage["soundtracks"][0]["id"], id);
    assert_eq!(usage["soundtracks"][0]["media_id"], audio.as_str());
    assert_eq!(usage["soundtracks"][0]["member"], true);

    let other_folder = app.folder(&dest).await;
    let r = app
        .call(
            "PATCH",
            &format!("/v1/media/{audio}"),
            Some(json!({ "folder_id": other_folder })),
        )
        .await
        .conflict();
    assert_eq!(r.json()["code"], "media_in_use");
    assert_eq!(r.json()["params"]["soundtrack_ids"][0], id);

    let new_sha = sha256_hex(b"second");
    let up = app
        .call(
            "POST",
            "/v1/media/uploads",
            Some(json!({
                "folder_id": folder, "name": "next.m4a", "sha256": new_sha,
                "size": 6, "mime": "audio/mp4", "replaces": audio,
            })),
        )
        .await
        .ok()
        .json();
    assert!(s3_put(&up, b"second").await.status().is_success());
    let _r = app
        .call(
            "POST",
            &format!("/v1/media/{audio}/replace"),
            Some(json!({
                "name": "next.m4a", "kind": "audio", "sha256": new_sha, "mime": "audio/mp4",
            })),
        )
        .await
        .ok();
    let bumped = app.get(&format!("/v1/soundtracks/{id}")).await;
    assert_eq!(bumped["version"], 2);

    let _r = app
        .call("DELETE", &format!("/v1/media/{audio}"), None)
        .await
        .no_content();
    app.empty_trash().await;
    let missing = app.get(&format!("/v1/media/{audio}")).await;
    assert_eq!(missing["missing"], true);
    let bumped = app.get(&format!("/v1/soundtracks/{id}")).await;
    assert_eq!(bumped["version"], 3);
    assert_eq!(bumped["tracks"], json!([audio.clone()]));

    let _r = app
        .call("DELETE", &format!("/v1/soundtracks/{id}"), None)
        .await
        .no_content();
    let _r = app
        .call("GET", &format!("/v1/media/{audio}"), None)
        .await
        .not_found();
}

#[tokio::test]
async fn soundtrack_blocks_space_delete() {
    let app = App::new().await;
    let space = app.space().await;
    let (audio, _) = app.media(&space, "audio", "audio/mp4", b"a").await;
    let created = app
        .call(
            "POST",
            "/v1/soundtracks",
            Some(json!({ "space_id": space, "name": "Music", "tracks": [audio.clone()] })),
        )
        .await
        .created()
        .json();
    let id = created["id"].as_str().unwrap();

    let r = app
        .call("DELETE", &format!("/v1/spaces/{space}"), None)
        .await
        .conflict();
    assert_eq!(r.json()["code"], "space_not_empty");
    assert_eq!(r.json()["params"]["soundtracks"], 1);

    let _r = app
        .call("DELETE", &format!("/v1/soundtracks/{id}"), None)
        .await
        .no_content();
    let _r = app
        .call("DELETE", &format!("/v1/media/{audio}"), None)
        .await
        .no_content();
    let _r = app
        .call("DELETE", &format!("/v1/spaces/{space}"), None)
        .await
        .no_content();
}

#[tokio::test]
async fn uploads_past_the_organization_or_space_cap_say_which() {
    let app = App::with(|c| c.max_storage_bytes = Some(100)).await;
    let space = app.space().await;
    let folder = app.folder(&space).await;
    s3_target(&app, &folder, "A.png", &sha256_hex(b"a"), 60)
        .await
        .ok();
    let r = s3_target(&app, &folder, "B.png", &sha256_hex(b"b"), 41)
        .await
        .expect(StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(r.error_code(), "insufficient_storage");
    assert_eq!(r.json()["reason"], "organization");
    assert_eq!(r.json()["free_bytes"], 40);
    // Asking again for the same file reuses its signed bytes.
    s3_target(&app, &folder, "A.png", &sha256_hex(b"a"), 60)
        .await
        .ok();
    s3_target(&app, &folder, "C.png", &sha256_hex(b"c"), 40)
        .await
        .ok();

    // A space quota inside a roomy organization.
    let app = App::with(|c| c.max_storage_bytes = Some(10_000)).await;
    let space = app
        .new_space(json!({ "name": "Q", "quota_bytes": 50 }))
        .await;
    let folder = app.folder(&space).await;
    let r = s3_target(&app, &folder, "Big.png", &sha256_hex(b"big"), 60)
        .await
        .expect(StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(r.json()["reason"], "space");
    assert_eq!(r.json()["free_bytes"], 50);
}

#[tokio::test]
async fn settings_report_the_storage_cap_and_count_a_shared_file_once() {
    let app = App::new().await;
    let v = app.get("/v1/settings").await;
    assert!(v["storage"]["limit_bytes"].is_null(), "{v}");
    assert_eq!(v["storage"]["used_bytes"], 0);

    let app = App::with(|c| c.max_storage_bytes = Some(500)).await;
    let space = app.space().await;
    app.media(&space, "image", "image/png", &[1u8; 30]).await;
    let folder = app.folder(&space).await;
    s3_target(&app, &folder, "Pending.png", &sha256_hex(b"p"), 20)
        .await
        .ok();
    let v = app.get("/v1/settings").await;
    assert_eq!(v["storage"]["limit_bytes"], 500);
    assert_eq!(v["storage"]["used_bytes"], 50, "{v}");

    let app = App::with(|c| c.max_storage_bytes = Some(100)).await;
    let first = app.space().await;
    let (media, _) = app.media(&first, "image", "image/png", &[7u8; 50]).await;
    let second = app.space().await;
    let folder = app.folder(&second).await;
    let r = app
        .call(
            "POST",
            &format!("/v1/media/{media}/copy"),
            Some(json!({ "folder_id": folder })),
        )
        .await;
    assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
    let v = app.get("/v1/settings").await;
    assert_eq!(v["storage"]["used_bytes"], 50, "{v}");
    s3_target(&app, &folder, "Rest.png", &sha256_hex(b"rest"), 50)
        .await
        .ok();
}

#[tokio::test]
async fn blobs_count_against_the_storage_cap() {
    let app = App::with(|c| c.max_storage_bytes = Some(100)).await;
    let first = vec![1u8; 60];
    let sha = app.upload_bucket(&first).await;
    let used = app.get("/v1/settings").await["storage"]["used_bytes"]
        .as_i64()
        .unwrap();
    assert_eq!(used, 60, "a blob takes storage like a file");

    // A second blob doesn't fit, whether or not its bytes were sent yet.
    let second = vec![2u8; 60];
    let r = app
        .call(
            "POST",
            "/v1/blobs/uploads",
            Some(json!({ "sha256": sha256_hex(&second), "size": second.len() })),
        )
        .await
        .expect(StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(r.json()["reason"], "organization");

    // Asking again for a blob already counted costs nothing, and keeps its first `created_at`.
    sqlx::query("UPDATE bucket_blobs SET created_at = '2001-01-01T00:00:00.000Z' WHERE sha256 = ?")
        .bind(&sha)
        .execute(&app.state.db)
        .await
        .unwrap();
    let r = app
        .call(
            "POST",
            "/v1/blobs/uploads",
            Some(json!({ "sha256": sha, "size": first.len() })),
        )
        .await
        .ok();
    assert_eq!(r.json()["already_present"], true);
    let created: String =
        sqlx::query_scalar("SELECT created_at FROM bucket_blobs WHERE sha256 = ?")
            .bind(&sha)
            .fetch_one(&app.state.db)
            .await
            .unwrap();
    assert_eq!(created, "2001-01-01T00:00:00.000Z");
    // So the unused blob is still swept on time.
    screen_server::routes::sweep_uploads_once(&app.state).await;
    assert!(stored(&app, &format!(".stillframe/blobs/{sha}")).is_none());
}

#[tokio::test]
async fn blobs_without_a_folder_are_for_admins() {
    let o = org().await;
    let app = &o.app;
    let data = b"a logo";
    let body = json!({ "sha256": sha256_hex(data), "size": data.len() });
    let r = app
        .call_as(&o.le, "POST", "/v1/blobs/uploads", Some(body.clone()))
        .await
        .forbidden();
    assert_eq!(r.json()["reason"], "admin_required");
    // A space admin sets space logos, up to 5 MiB.
    let admin = space_admin(&o).await;
    app.call_as(&admin, "POST", "/v1/blobs/uploads", Some(body))
        .await
        .ok();
    app.call_as(
        &admin,
        "POST",
        "/v1/blobs/uploads",
        Some(json!({ "sha256": sha256_hex(b"big"), "size": 5 * 1024 * 1024 + 1 })),
    )
    .await
    .expect(StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn deleted_objects_are_deleted_again_after_signed_urls_expire() {
    let app = App::new().await;
    let g = app.space().await;
    let folder = app.folder(&g).await;
    let expire = |app: &App| {
        let db = app.state.db.clone();
        async move {
            sqlx::query("UPDATE object_tombstones SET expires_at = '2001-01-01T00:00:00.000Z'")
                .execute(&db)
                .await
                .unwrap();
        }
    };

    // A file is registered and deleted, then its upload URL is replayed.
    let data = b"replayed file";
    let sha = sha256_hex(data);
    let up = s3_target(&app, &folder, "Replay.png", &sha, data.len() as i64)
        .await
        .ok()
        .json();
    assert!(s3_put(&up, data).await.status().is_success());
    let media = id(&app
        .call(
            "POST",
            "/v1/media",
            Some(json!({ "folder_id": folder, "name": "Replay.png", "kind": "image", "sha256": sha, "mime": "image/png" })),
        )
        .await);
    let key = object_key(&app, &media).await;
    app.call("DELETE", &format!("/v1/media/{media}"), None)
        .await
        .no_content();
    app.empty_trash().await;
    assert!(stored(&app, &key).is_none());
    assert!(s3_put(&up, data).await.status().is_success());
    assert!(stored(&app, &key).is_some());

    // Kept while the URL may still work, then deleted once it can't.
    screen_server::routes::sweep_uploads_once(&app.state).await;
    assert!(stored(&app, &key).is_some());
    expire(&app).await;
    screen_server::routes::sweep_uploads_once(&app.state).await;
    assert!(stored(&app, &key).is_none());
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM object_tombstones")
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert_eq!(left, 0);

    // A file kept as missing (a playlist still uses it) doesn't own its deleted bytes.
    let data = b"missing file";
    let sha = sha256_hex(data);
    let up = s3_target(&app, &folder, "Missing.png", &sha, data.len() as i64)
        .await
        .ok()
        .json();
    assert!(s3_put(&up, data).await.status().is_success());
    let media = id(&app
        .call(
            "POST",
            "/v1/media",
            Some(json!({ "folder_id": folder, "name": "Missing.png", "kind": "image", "sha256": sha, "mime": "image/png" })),
        )
        .await);
    app.playlist(
        &app.token,
        &g,
        "Uses it",
        json!([{ "kind": "image", "media_id": media }]),
    )
    .await;
    let key = object_key(&app, &media).await;
    app.call("DELETE", &format!("/v1/media/{media}"), None)
        .await
        .no_content();
    app.empty_trash().await;
    assert!(s3_put(&up, data).await.status().is_success());
    expire(&app).await;
    screen_server::routes::sweep_uploads_once(&app.state).await;
    assert!(stored(&app, &key).is_none());

    // The same for a swept blob.
    let blob = b"swept blob";
    let blob_sha = sha256_hex(blob);
    let up = app
        .call(
            "POST",
            "/v1/blobs/uploads",
            Some(json!({ "sha256": blob_sha, "size": blob.len() })),
        )
        .await
        .ok()
        .json();
    assert!(s3_put(&up, blob).await.status().is_success());
    let blob_key = format!(".stillframe/blobs/{blob_sha}");
    sqlx::query("UPDATE bucket_blobs SET created_at = '2001-01-01T00:00:00.000Z'")
        .execute(&app.state.db)
        .await
        .unwrap();
    screen_server::routes::sweep_uploads_once(&app.state).await;
    assert!(stored(&app, &blob_key).is_none());
    assert!(s3_put(&up, blob).await.status().is_success());
    assert!(stored(&app, &blob_key).is_some(), "the replay put it back");
    screen_server::routes::sweep_uploads_once(&app.state).await;
    assert!(stored(&app, &blob_key).is_some());
    expire(&app).await;
    screen_server::routes::sweep_uploads_once(&app.state).await;
    assert!(
        stored(&app, &blob_key).is_none(),
        "and the sweep took it again"
    );

    // A key someone owns again by the time its tombstone expires is kept.
    app.upload_bucket(blob).await;
    library_remember_deleted(&app, &blob_key).await;
    screen_server::routes::sweep_uploads_once(&app.state).await;
    assert!(stored(&app, &blob_key).is_some());
}

async fn library_remember_deleted(app: &App, key: &str) {
    sqlx::query("INSERT INTO object_tombstones (object_key, expires_at) VALUES (?, '2001-01-01T00:00:00.000Z')")
        .bind(key)
        .execute(&app.state.db)
        .await
        .unwrap();
}

#[tokio::test]
async fn parallel_uploads_cannot_all_pass_the_quota() {
    let app = App::with(|c| c.max_storage_bytes = Some(1000)).await;
    let g = app.space().await;
    let folder = app.folder(&g).await;
    let asks = (0..6).map(|n| {
        let name = format!("Big {n}.png");
        let sha = sha256_hex(name.as_bytes());
        let app = &app;
        let folder = folder.clone();
        async move { s3_target(app, &folder, &name, &sha, 600).await.status }
    });
    let statuses = futures_util::future::join_all(asks).await;
    let ok = statuses.iter().filter(|s| **s == StatusCode::OK).count();
    assert_eq!(ok, 1, "{statuses:?}");
    assert!(statuses
        .iter()
        .all(|s| *s == StatusCode::OK || *s == StatusCode::INSUFFICIENT_STORAGE));
}

#[tokio::test]
async fn a_multipart_reservation_goes_when_s3_refuses() {
    let mut storage = default_storage("http://127.0.0.1:1");
    storage.s3.part_size_mib = Some(5);
    let app = App::with(|c| c.default_storage = Some(storage)).await;
    let g = app.space().await;
    let folder = app.folder(&g).await;
    let r = s3_target(&app, &folder, "Big.mov", &sha256_hex(b"x"), 6 * 1024 * 1024)
        .await
        .unprocessable();
    assert_eq!(r.error_code(), "storage_unreachable");
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_uploads")
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert_eq!(left, 0);
}

#[tokio::test]
async fn an_unverified_hash_never_wins_over_a_checked_file_or_blob() {
    let app = App::new().await;
    let (a, b) = (app.space().await, app.space().await);
    let data = b"same bytes in two spaces";
    let (first, sha) = app.media(&a, "image", "image/png", data).await;
    let (second, _) = app.media(&b, "image", "image/png", data).await;
    let (first_key, second_key) = (
        object_key(&app, &first).await,
        object_key(&app, &second).await,
    );
    let url = format!("/v1/blobs/{sha}");
    let location = || async {
        let r = app.call("GET", &url, None).await.found();
        r.headers[header::LOCATION].to_str().unwrap().to_string()
    };
    let enc = |k: &str| k.replace(' ', "%20");
    assert!(location().await.contains(&enc(&first_key)), "oldest first");
    // The older file came from a multipart upload, so its hash is only a claim.
    sqlx::query("UPDATE media SET sha_verified = 0 WHERE id = ?")
        .bind(&first)
        .execute(&app.state.db)
        .await
        .unwrap();
    assert!(location().await.contains(&enc(&second_key)));

    let g = app.space().await;
    let blob = b"a real thumbnail";
    let sha = app.upload_bucket(blob).await;
    // A file whose hash is only a claim (multipart) names the blob's hash.
    let (planted, _) = app.media(&g, "image", "image/png", b"planted bytes").await;
    sqlx::query("UPDATE media SET sha256 = ?, sha_verified = 0 WHERE id = ?")
        .bind(&sha)
        .bind(&planted)
        .execute(&app.state.db)
        .await
        .unwrap();
    assert_eq!(app.blob(&sha).await.unwrap(), blob, "the blob wins");
    // With no blob, the unchecked file is still found.
    sqlx::query("DELETE FROM bucket_blobs")
        .execute(&app.state.db)
        .await
        .unwrap();
    assert_eq!(app.blob(&sha).await.unwrap(), b"planted bytes");
}

#[tokio::test]
async fn folder_cycles_cannot_hang_the_server() {
    let app = App::new().await;
    let g = app.space().await;
    let top = id(&app
        .call(
            "POST",
            "/v1/folders",
            Some(json!({ "space_id": g, "name": "Top" })),
        )
        .await);
    let child = id(&app
        .call(
            "POST",
            "/v1/folders",
            Some(json!({ "space_id": g, "name": "Child", "parent_id": top })),
        )
        .await);
    let other = id(&app
        .call(
            "POST",
            "/v1/folders",
            Some(json!({ "space_id": g, "name": "Other" })),
        )
        .await);
    // A cycle left by an older server.
    sqlx::query("UPDATE media_folders SET parent_id = ? WHERE id = ?")
        .bind(&child)
        .bind(&top)
        .execute(&app.state.db)
        .await
        .unwrap();
    let r = app
        .call(
            "PATCH",
            &format!("/v1/folders/{other}"),
            Some(json!({ "parent_id": child })),
        )
        .await;
    assert_eq!(r.unprocessable().json()["reason"], "folder_cycle");
    app.call("GET", "/v1/media-folders", None).await.ok();
    app.call("GET", &format!("/v1/media-folders/{top}/usage"), None)
        .await
        .ok();
}

#[tokio::test]
async fn deleting_a_top_level_folder_deletes_its_files() {
    let app = App::new().await;
    let g = app.space().await;
    let folder = app.folder(&g).await;
    let (media, _) = app.media(&g, "image", "image/png", b"top level file").await;
    let key = object_key(&app, &media).await;
    let sub = id(&app
        .call(
            "POST",
            "/v1/folders",
            Some(json!({ "space_id": g, "name": "Sub", "parent_id": folder })),
        )
        .await);
    let (kept, _) = app
        .media_in(&sub, "image", "image/png", b"nested file")
        .await;
    app.call("DELETE", &format!("/v1/folders/{folder}"), None)
        .await
        .no_content();
    app.call("GET", &format!("/v1/media/{media}"), None)
        .await
        .not_found();
    assert!(!app.store.lock().unwrap().contains_key(&key));
    // A subfolder moves up with its files.
    let m = app.get(&format!("/v1/media/{kept}")).await;
    assert_eq!(m["folder_id"], sub);
}

/// Starts a multipart upload of `data` as `token` and sends every part. Returns the upload id
/// and the parts' ETags, ready to join.
async fn multipart_parts(
    app: &App,
    token: &str,
    folder: &str,
    name: &str,
    data: &[u8],
) -> (String, Vec<(u16, String)>) {
    let sha = sha256_hex(data);
    let up = app
        .call_as(
            token,
            "POST",
            "/v1/media/uploads",
            Some(json!({ "folder_id": folder, "name": name, "sha256": sha, "size": data.len(), "mime": "video/quicktime" })),
        )
        .await
        .ok()
        .json();
    let mp = &up["multipart"];
    let upload = mp["upload_id"].as_str().unwrap().to_string();
    let part_size = mp["part_size"].as_u64().unwrap() as usize;
    let chunks: Vec<&[u8]> = data.chunks(part_size).collect();
    let parts: Vec<Value> = chunks
        .iter()
        .enumerate()
        .map(|(i, c)| json!({ "number": i + 1, "sha256": sha256_hex(c) }))
        .collect();
    let signed = app
        .call_as(
            token,
            "POST",
            &format!("/v1/media/uploads/{upload}/parts"),
            Some(json!({ "parts": parts })),
        )
        .await
        .ok()
        .json();
    let mut etags = vec![];
    for (part, chunk) in signed.as_array().unwrap().iter().zip(&chunks) {
        let resp = reqwest::Client::new()
            .put(part["url"].as_str().unwrap())
            .body(chunk.to_vec())
            .send()
            .await
            .unwrap();
        assert!(resp.status().is_success());
        etags.push((
            part["number"].as_u64().unwrap() as u16,
            resp.headers()["etag"].to_str().unwrap().to_string(),
        ));
    }
    (upload, etags)
}

#[tokio::test]
async fn a_joined_upload_nothing_recorded_is_deleted_on_abort_and_by_the_sweep() {
    let (endpoint, store) = fake_s3().await;
    let mut storage = default_storage(&endpoint);
    storage.s3.part_size_mib = Some(5);
    let o = org_with(|c| c.default_storage = Some(storage)).await;
    let app = &o.app;
    let top = app.folder(&o.lobby).await;
    let data: Vec<u8> = (0..6 * 1024 * 1024).map(|i| (i % 251) as u8).collect();
    let stored = |_: &App, key: &str| {
        store
            .lock()
            .unwrap()
            .get(&format!("signage/{key}"))
            .cloned()
    };
    // S3 joins the parts, but the client drops off before the server records it.
    let join = |upload: String, parts: Vec<(u16, String)>| async move {
        let (key, s3_id): (String, String) =
            sqlx::query_as("SELECT object_key, s3_upload_id FROM media_uploads WHERE id = ?")
                .bind(&upload)
                .fetch_one(&app.state.db)
                .await
                .unwrap();
        app.state
            .storage()
            .unwrap()
            .complete_multipart(&key, &s3_id, &parts)
            .await
            .unwrap();
        assert!(stored(app, &key).is_some());
        key
    };

    let (upload, parts) = multipart_parts(app, &o.le, &top, "One.mov", &data).await;
    let key = join(upload.clone(), parts).await;
    app.call_as(
        &o.le,
        "DELETE",
        &format!("/v1/media/uploads/{upload}"),
        None,
    )
    .await
    .no_content();
    assert!(
        stored(app, &key).is_none(),
        "aborting deletes the joined object"
    );

    let (upload, parts) = multipart_parts(app, &o.le, &top, "Two.mov", &data).await;
    let key = join(upload.clone(), parts).await;
    sqlx::query("UPDATE media_uploads SET created_at = '2001-01-01T00:00:00.000Z'")
        .execute(&app.state.db)
        .await
        .unwrap();
    screen_server::routes::sweep_uploads_once(&app.state).await;
    assert!(stored(app, &key).is_none(), "so does the sweep");
    assert!(store.lock().unwrap().is_empty());

    // A multipart reservation with no part signed for two hours goes; one being sent stays.
    let sha = sha256_hex(b"idle");
    let body = |name: &str| json!({ "folder_id": top, "name": name, "sha256": sha, "size": data.len(), "mime": "video/quicktime" });
    app.call_as(&o.le, "POST", "/v1/media/uploads", Some(body("Idle.mov")))
        .await
        .ok();
    let (busy, _) = multipart_parts(app, &o.le, &top, "Busy.mov", &data).await;
    sqlx::query("UPDATE media_uploads SET created_at = ?")
        .bind(
            (chrono::Utc::now() - chrono::Duration::hours(3))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        )
        .execute(&app.state.db)
        .await
        .unwrap();
    screen_server::routes::sweep_uploads_once(&app.state).await;
    let left: Vec<String> = sqlx::query_scalar("SELECT id FROM media_uploads")
        .fetch_all(&app.state.db)
        .await
        .unwrap();
    assert_eq!(left, [busy]);
}

#[tokio::test]
async fn thumbnails_count_against_their_space() {
    let app = App::new().await;
    let space = app
        .new_space(json!({ "name": "Q", "quota_bytes": 100 }))
        .await;
    let folder = app.folder(&space).await;
    let token = app.token.clone();
    app.upload_bucket_in(&token, Some(&folder), &[1u8; 60])
        .await;
    let v = app.get(&format!("/v1/spaces/{space}")).await;
    assert_eq!(v["used_bytes"], 60, "{v}");
    let second = [2u8; 60];
    let r = app
        .call(
            "POST",
            "/v1/blobs/uploads",
            Some(json!({ "sha256": sha256_hex(&second), "size": 60, "folder_id": folder })),
        )
        .await
        .expect(StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(r.json()["reason"], "space");
    // A blob with no folder (a floor plan, say) belongs to no space.
    app.upload_bucket(&second).await;
}

#[tokio::test]
async fn one_person_cannot_hold_every_upload_reservation() {
    let o = org_with(|c| c.max_storage_bytes = Some(1000)).await;
    let app = &o.app;
    let top = app.folder(&o.lobby).await;
    let target = |token: &str, name: &str, size: i64| {
        let token = token.to_string();
        let body = json!({ "folder_id": top, "name": name, "sha256": sha256_hex(name.as_bytes()), "size": size, "mime": "image/png" });
        async move {
            app.call_as(&token, "POST", "/v1/media/uploads", Some(body))
                .await
        }
    };
    // Half of what's left is the most one person's unfinished uploads may hold.
    target(&o.le, "a.png", 400).await.ok();
    let r = target(&o.le, "b.png", 200)
        .await
        .expect(StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(r.json()["reason"], "unfinished_uploads");
    assert_eq!(r.json()["free_bytes"], 100);
    // Asking again for the same file reuses its reservation.
    target(&o.le, "a.png", 400).await.ok();
    // Someone else still has room, and an org admin isn't held to it.
    join(app, &o.lobby, "u-lobby-2", "editor").await;
    target(&o.idp.token("u-lobby-2", &[]), "c.png", 200)
        .await
        .ok();
    target(&app.token, "d.png", 350).await.ok();

    // And at most twenty at a time.
    let o = org().await;
    let app = &o.app;
    let top = app.folder(&o.lobby).await;
    for n in 0..20 {
        let name = format!("{n}.png");
        let body = json!({ "folder_id": top, "name": name, "sha256": sha256_hex(name.as_bytes()), "size": 1, "mime": "image/png" });
        app.call_as(&o.le, "POST", "/v1/media/uploads", Some(body))
            .await
            .ok();
    }
    let body = json!({ "folder_id": top, "name": "21.png", "sha256": sha256_hex(b"21"), "size": 1, "mime": "image/png" });
    let r = app
        .call_as(&o.le, "POST", "/v1/media/uploads", Some(body.clone()))
        .await
        .unprocessable();
    assert_eq!(r.error_code(), "quota_exceeded");

    // A signed PUT whose object never came stops holding its place after two hours.
    sqlx::query("UPDATE media_upload_targets SET created_at = ?")
        .bind(
            (chrono::Utc::now() - chrono::Duration::hours(3))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        )
        .execute(&app.state.db)
        .await
        .unwrap();
    screen_server::routes::sweep_uploads_once(&app.state).await;
    let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media_upload_targets")
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert_eq!(left, 0);
    app.call_as(&o.le, "POST", "/v1/media/uploads", Some(body))
        .await
        .ok();
}

/// Puts `n` objects under `spaces/` that were written just now (so never candidates), to give a
/// listing enough objects for the 5% guard.
fn recent_objects(app: &App, space: &str, n: usize) {
    for i in 0..n {
        let key = format!("signage/spaces/{space}/recent-{i:03}/file.png");
        app.store.lock().unwrap().insert(key.clone(), vec![1]);
        set_s3_modified(&app.endpoint, &key, chrono::Utc::now());
    }
}

/// Puts an object written long ago straight into the bucket (`key` without the prefix).
fn old_object(app: &App, key: &str) {
    app.store
        .lock()
        .unwrap()
        .insert(format!("signage/{key}"), vec![7]);
}

#[test]
fn reconciliation_and_unknown_groups_default_to_safe_values() {
    let cfg = Config::defaults(std::path::PathBuf::from("/nonexistent"));
    assert!(!cfg.reconcile_bucket, "reconciliation is off unless asked");
    assert_eq!(
        cfg.unknown_groups,
        screen_server::config::UnknownGroups::Trust
    );
}

#[test]
fn reconciliation_compares_keys_decoded_and_normalised() {
    use screen_server::library::normalize_key;
    assert_eq!(normalize_key("a/My%20File.png"), "a/My File.png");
    assert_eq!(normalize_key("a/Cafe\u{301}.png"), "a/Caf\u{e9}.png");
    assert_eq!(normalize_key("a/100%.png"), "a/100%.png", "a lone % stays");
    assert_eq!(
        normalize_key("a/%ff.png"),
        "a/%ff.png",
        "not UTF-8 once decoded: kept"
    );
}

#[tokio::test]
async fn reconciliation_writes_its_marker_first_and_refuses_a_foreign_or_restored_one() {
    let app = App::new().await;
    let g = app.space().await;
    app.media(&g, "image", "image/png", b"kept file").await;
    recent_objects(&app, &g, 40);
    old_object(&app, &format!("spaces/{g}/lost/file.png"));
    let later = chrono::Utc::now() + chrono::Duration::days(2);

    // No marker yet: one is written, and nothing else happens.
    assert_eq!(
        reconcile_bucket_once(&app.state, later).await,
        Reconciled::MarkerWritten
    );
    let marker: Value =
        serde_json::from_slice(&stored(&app, ".stillframe/owner.json").unwrap()).unwrap();
    assert_eq!(marker["server_id"], app.state.server_id.as_str());
    assert_eq!(marker["epoch"], 1);
    assert!(stored(&app, &format!("spaces/{g}/lost/file.png")).is_some());

    // The next run compares, and moves the epoch on.
    assert_eq!(
        reconcile_bucket_once(&app.state, later).await,
        Reconciled::Done {
            quarantined: 1,
            purged: 0
        }
    );
    let marker: Value =
        serde_json::from_slice(&stored(&app, ".stillframe/owner.json").unwrap()).unwrap();
    assert_eq!(marker["epoch"], 2);

    // A database restored from before that run still says epoch 1: nothing happens.
    old_object(&app, &format!("spaces/{g}/lost-2/file.png"));
    sqlx::query("UPDATE settings SET value = '1' WHERE key = 'reconcile_epoch'")
        .execute(&app.state.db)
        .await
        .unwrap();
    assert_eq!(
        reconcile_bucket_once(&app.state, later).await,
        Reconciled::MarkerMismatch
    );
    // Nor for a marker another server wrote on the same prefix.
    sqlx::query("UPDATE settings SET value = '2' WHERE key = 'reconcile_epoch'")
        .execute(&app.state.db)
        .await
        .unwrap();
    app.store.lock().unwrap().insert(
        "signage/.stillframe/owner.json".into(),
        br#"{"server_id":"someone-else","epoch":2}"#.to_vec(),
    );
    assert_eq!(
        reconcile_bucket_once(&app.state, later).await,
        Reconciled::MarkerMismatch
    );
    assert!(stored(&app, &format!("spaces/{g}/lost-2/file.png")).is_some());

    // A person who removes the marker accepts this database: the next run writes it again.
    app.store
        .lock()
        .unwrap()
        .remove("signage/.stillframe/owner.json");
    assert_eq!(
        reconcile_bucket_once(&app.state, later).await,
        Reconciled::MarkerWritten
    );
}

#[tokio::test]
async fn reconciliation_quarantines_what_nothing_owns_and_empties_the_trash_later() {
    let app = App::new().await;
    let g = app.space().await;
    let (media, _) = app.media(&g, "image", "image/png", b"kept file").await;
    let file_key = object_key(&app, &media).await;
    let blob_sha = app.upload_bucket(b"kept blob").await;
    let folder = app.folder(&g).await;
    let pending = s3_target(&app, &folder, "Pending.png", &sha256_hex(b"pending"), 7)
        .await
        .ok()
        .json();
    assert!(s3_put(&pending, b"pending").await.status().is_success());
    let pending_key: String = sqlx::query_scalar("SELECT object_key FROM media_upload_targets")
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    recent_objects(&app, &g, 60);
    let lost = format!("spaces/{g}/lost/file.png");
    old_object(&app, &lost);
    old_object(&app, ".stillframe/blobs/lost");
    old_object(&app, "spaces/tombstoned");
    old_object(&app, "backups/not-ours");
    library_remember_deleted(&app, "spaces/tombstoned").await;
    let now = chrono::Utc::now();
    assert_eq!(
        reconcile_bucket_once(&app.state, now).await,
        Reconciled::MarkerWritten
    );

    // Objects written within the last day, or after the newest database row, are left alone.
    let later = now + chrono::Duration::days(2);
    assert_eq!(
        reconcile_bucket_once(&app.state, later).await,
        Reconciled::Done {
            quarantined: 2,
            purged: 0
        }
    );
    assert!(stored(&app, &lost).is_none());
    assert_eq!(
        stored(&app, &format!(".stillframe/trash/{lost}")),
        Some(vec![7])
    );
    assert!(stored(&app, ".stillframe/trash/.stillframe/blobs/lost").is_some());
    assert!(stored(&app, &file_key).is_some());
    assert!(stored(&app, &format!(".stillframe/blobs/{blob_sha}")).is_some());
    assert!(
        stored(&app, "spaces/tombstoned").is_some(),
        "its tombstone handles it"
    );
    assert!(
        stored(&app, "backups/not-ours").is_some(),
        "only our own prefixes"
    );
    assert!(
        stored(&app, &pending_key).is_some(),
        "an upload waiting to be registered"
    );
    assert_eq!(
        app.store
            .lock()
            .unwrap()
            .keys()
            .filter(|k| k.contains("/recent-") && !k.contains("trash"))
            .count(),
        60,
        "newer than any database row"
    );

    // Two weeks on, the trash is emptied.
    let much_later = now + chrono::Duration::days(15);
    assert_eq!(
        reconcile_bucket_once(&app.state, much_later).await,
        Reconciled::Done {
            quarantined: 0,
            purged: 2
        }
    );
    assert!(stored(&app, &format!(".stillframe/trash/{lost}")).is_none());
}

#[tokio::test]
async fn reconciliation_stops_when_too_much_looks_unowned() {
    let app = App::new().await;
    let g = app.space().await;
    app.media(&g, "image", "image/png", b"kept file").await;
    let later = chrono::Utc::now() + chrono::Duration::days(2);
    assert_eq!(
        reconcile_bucket_once(&app.state, later).await,
        Reconciled::MarkerWritten
    );

    // More than 5% of what was listed.
    old_object(&app, &format!("spaces/{g}/lost-a/file.png"));
    old_object(&app, &format!("spaces/{g}/lost-b/file.png"));
    assert_eq!(
        reconcile_bucket_once(&app.state, later).await,
        Reconciled::TooMany {
            candidates: 2,
            listed: 3
        }
    );
    // More than fifty, however much else there is.
    recent_objects(&app, &g, 2000);
    for n in 0..49 {
        old_object(&app, &format!("spaces/{g}/lost-{n:02}/file.png"));
    }
    assert_eq!(
        reconcile_bucket_once(&app.state, later).await,
        Reconciled::TooMany {
            candidates: 51,
            listed: 2052
        }
    );
    let lost = app
        .store
        .lock()
        .unwrap()
        .keys()
        .filter(|k| k.contains("/lost"))
        .count();
    assert_eq!(lost, 51, "nothing moved");
}

#[tokio::test]
async fn reconciliation_matches_encoded_and_unnormalised_keys_and_forgets_long_missing_files() {
    let app = App::new().await;
    let g = app.space().await;
    let (a, _) = app.media(&g, "image", "image/png", b"a").await;
    let (b, _) = app.media(&g, "image", "image/png", b"b").await;
    let (c, _) = app.media(&g, "image", "image/png", b"c").await;
    let (d, _) = app.media(&g, "image", "image/png", b"d").await;
    // The database names keys the way the app wrote them; the store lists them otherwise.
    let set_key = |id: String, key: String| {
        let db = app.state.db.clone();
        let store = app.store.clone();
        async move {
            let was: String = sqlx::query_scalar("SELECT object_key FROM media WHERE id = ?")
                .bind(&id)
                .fetch_one(&db)
                .await
                .unwrap();
            store.lock().unwrap().remove(&format!("signage/{was}"));
            sqlx::query("UPDATE media SET object_key = ? WHERE id = ?")
                .bind(key)
                .bind(id)
                .execute(&db)
                .await
                .unwrap();
        }
    };
    set_key(a, format!("spaces/{g}/a/My File.png")).await;
    set_key(b, format!("spaces/{g}/b/Caf\u{e9}.png")).await;
    old_object(&app, &format!("spaces/{g}/a/My%20File.png"));
    old_object(&app, &format!("spaces/{g}/a/My+File.png"));
    old_object(&app, &format!("spaces/{g}/b/Cafe\u{301}.png"));
    set_key(c.clone(), format!("spaces/{g}/c/gone.png")).await;
    set_key(d.clone(), format!("spaces/{g}/d/recently-gone.png")).await;
    old_object(&app, &format!("spaces/{g}/c/gone.png"));
    old_object(&app, &format!("spaces/{g}/d/recently-gone.png"));
    // Files kept as missing: their object was deleted when they went missing. A late upload to
    // one such key stays owned for 30 days, then counts as garbage.
    let ago = |days: i64| {
        (chrono::Utc::now() - chrono::Duration::days(days))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
    };
    for (id, when) in [(&c, ago(31)), (&d, ago(1))] {
        sqlx::query("UPDATE media SET missing_at = ? WHERE id = ?")
            .bind(when)
            .bind(id)
            .execute(&app.state.db)
            .await
            .unwrap();
    }
    recent_objects(&app, &g, 40);
    let later = chrono::Utc::now() + chrono::Duration::days(2);
    assert_eq!(
        reconcile_bucket_once(&app.state, later).await,
        Reconciled::MarkerWritten
    );
    assert_eq!(
        reconcile_bucket_once(&app.state, later).await,
        Reconciled::Done {
            quarantined: 1,
            purged: 0
        }
    );
    assert!(stored(&app, &format!("spaces/{g}/c/gone.png")).is_none());
    for kept in [
        format!("spaces/{g}/a/My%20File.png"),
        format!("spaces/{g}/a/My+File.png"),
        format!("spaces/{g}/b/Cafe\u{301}.png"),
        format!("spaces/{g}/d/recently-gone.png"),
    ] {
        assert!(stored(&app, &kept).is_some(), "{kept}");
    }
}

#[tokio::test]
async fn tombstones_outlast_a_signed_url_by_an_hour() {
    let app = App::new().await;
    let g = app.space().await;
    let (media, _) = app.media(&g, "image", "image/png", b"gone").await;
    app.call("DELETE", &format!("/v1/media/{media}"), None)
        .await
        .no_content();
    app.empty_trash().await;
    let expires: String = sqlx::query_scalar("SELECT expires_at FROM object_tombstones")
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    let expires = chrono::DateTime::parse_from_rfc3339(&expires).unwrap();
    let left = expires.with_timezone(&chrono::Utc) - chrono::Utc::now();
    assert!(left > chrono::Duration::minutes(119), "{left}");
}

#[tokio::test]
async fn blob_reservations_count_as_the_person_s_and_lapse_when_nothing_arrives() {
    let o = org().await;
    let app = &o.app;
    let space = app
        .new_space(json!({ "name": "Q", "quota_bytes": 1000 }))
        .await;
    let folder = app.folder(&space).await;
    join(app, &space, "u-q", "editor").await;
    let ed = o.idp.token("u-q", &[]);
    let reserve = |n: u8, size: i64| {
        let ed = ed.clone();
        let body = json!({ "sha256": sha256_hex(&[n]), "size": size, "folder_id": folder });
        async move {
            app.call_as(&ed, "POST", "/v1/blobs/uploads", Some(body))
                .await
        }
    };
    reserve(1, 400).await.ok();
    let (by, pending): (String, bool) =
        sqlx::query_as("SELECT created_by, pending FROM bucket_blobs WHERE sha256 = ?")
            .bind(sha256_hex(&[1]))
            .fetch_one(&app.state.db)
            .await
            .unwrap();
    assert_eq!((by.as_str(), pending), ("u-q", true));
    // Held reservations count: half of what's left, less what they hold, is nothing.
    let r = reserve(2, 200)
        .await
        .expect(StatusCode::INSUFFICIENT_STORAGE);
    assert_eq!(r.json()["reason"], "unfinished_uploads");
    // One that arrived stays when the sweep comes; one that didn't lapses after two hours.
    let arrived = app
        .upload_bucket_in(&app.token, Some(&folder), b"real thumbnail")
        .await;
    sqlx::query("UPDATE bucket_blobs SET created_at = ?")
        .bind(
            (chrono::Utc::now() - chrono::Duration::hours(3))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        )
        .execute(&app.state.db)
        .await
        .unwrap();
    screen_server::routes::sweep_uploads_once(&app.state).await;
    let rows: Vec<(String, bool)> = sqlx::query_as("SELECT sha256, pending FROM bucket_blobs")
        .fetch_all(&app.state.db)
        .await
        .unwrap();
    assert_eq!(rows, [(arrived, false)]);
    let tomb: bool =
        sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM object_tombstones WHERE object_key = ?)")
            .bind(format!(".stillframe/blobs/{}", sha256_hex(&[1])))
            .fetch_one(&app.state.db)
            .await
            .unwrap();
    assert!(tomb, "a URL still live can't leave bytes behind");
    reserve(2, 200).await.ok();
}

#[tokio::test]
async fn one_upload_may_take_all_that_is_left_only_if_nobody_else_is_uploading() {
    {
        let o = org_with(|c| c.max_storage_bytes = Some(1000)).await;
        let app = &o.app;
        let top = app.folder(&o.lobby).await;
        let target = |name: &str, size: i64| {
            let body = json!({ "folder_id": top, "name": name, "sha256": sha256_hex(name.as_bytes()), "size": size, "mime": "image/png" });
            let token = o.le.clone();
            async move {
                app.call_as(&token, "POST", "/v1/media/uploads", Some(body))
                    .await
            }
        };
        target("big.png", 900).await.ok();
        // With one open, the half rule applies to the next.
        let r = target("small.png", 10)
            .await
            .expect(StatusCode::INSUFFICIENT_STORAGE);
        assert_eq!(r.json()["reason"], "unfinished_uploads");
    }
    // With someone else holding a reservation.
    {
        let o = org_with(|c| c.max_storage_bytes = Some(1000)).await;
        let app = &o.app;
        let top = app.folder(&o.lobby).await;
        let target = |token: &str, name: &str, size: i64| {
            let token = token.to_string();
            let body = json!({ "folder_id": &top, "name": name, "sha256": sha256_hex(name.as_bytes()), "size": size, "mime": "image/png" });
            async move {
                app.call_as(&token, "POST", "/v1/media/uploads", Some(body))
                    .await
            }
        };
        // One person holds a reservation.
        target(&o.le, "held.png", 100).await.ok();
        // Another may not take everything that is left while it is held.
        join(app, &o.lobby, "u-lobby-2", "editor").await;
        let second = o.idp.token("u-lobby-2", &[]);
        let r = target(&second, "all.png", 900)
            .await
            .expect(StatusCode::INSUFFICIENT_STORAGE);
        assert_eq!(r.json()["reason"], "unfinished_uploads");
        // Half of what is left is fine.
        target(&second, "half.png", 450).await.ok();
    }
}

#[tokio::test]
async fn signing_parts_without_sending_them_does_not_keep_a_reservation() {
    let (endpoint, _store) = fake_s3().await;
    let mut storage = default_storage(&endpoint);
    storage.s3.part_size_mib = Some(5);
    let app = App::with(|c| c.default_storage = Some(storage)).await;
    let space = app.space().await;
    let folder = app.folder(&space).await;
    let data = vec![9u8; 5 * 1024 * 1024 + 1];
    let sha = sha256_hex(&data);
    let start = || {
        let body = json!({ "folder_id": &folder, "name": "Big.mov", "sha256": &sha, "size": data.len(), "mime": "video/quicktime" });
        app.call("POST", "/v1/media/uploads", Some(body))
    };
    let age = |hours: i64| {
        let stamp = (chrono::Utc::now() - chrono::Duration::hours(hours))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        sqlx::query("UPDATE media_uploads SET created_at = ?")
            .bind(stamp)
            .execute(&app.state.db)
    };
    let uploads = || sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM media_uploads");

    // Signing part 1 without sending it doesn't keep the reservation past the idle window.
    let up = start().await.json();
    let upload = up["multipart"]["upload_id"].as_str().unwrap().to_string();
    app.call(
        "POST",
        &format!("/v1/media/uploads/{upload}/parts"),
        Some(json!({ "parts": [{ "number": 1, "sha256": sha }] })),
    )
    .await
    .ok();
    age(3).await.unwrap();
    screen_server::routes::sweep_uploads_once(&app.state).await;
    assert_eq!(
        uploads().fetch_one(&app.state.db).await.unwrap(),
        0,
        "signed parts alone hold nothing"
    );

    // A part that actually arrived keeps the 24-hour lifetime.
    let up = start().await.json();
    let upload = up["multipart"]["upload_id"].as_str().unwrap().to_string();
    let signed = app
        .call(
            "POST",
            &format!("/v1/media/uploads/{upload}/parts"),
            Some(json!({ "parts": [{ "number": 1, "sha256": sha }] })),
        )
        .await
        .json();
    let resp = reqwest::Client::new()
        .put(signed[0]["url"].as_str().unwrap())
        .body(data[..5 * 1024 * 1024].to_vec())
        .send()
        .await
        .unwrap();
    assert!(resp.status().is_success());
    age(3).await.unwrap();
    screen_server::routes::sweep_uploads_once(&app.state).await;
    assert_eq!(uploads().fetch_one(&app.state.db).await.unwrap(), 1);

    // Past a day it goes anyway.
    age(25).await.unwrap();
    screen_server::routes::sweep_uploads_once(&app.state).await;
    assert_eq!(uploads().fetch_one(&app.state.db).await.unwrap(), 0);
}

#[tokio::test]
async fn space_admins_can_list_and_cancel_other_peoples_uploads() {
    let (endpoint, _store) = fake_s3().await;
    let mut storage = default_storage(&endpoint);
    storage.s3.part_size_mib = Some(5);
    let o = org_with(|c| c.default_storage = Some(storage)).await;
    let app = &o.app;
    let folder = app.folder(&o.lobby).await;
    let data = vec![4u8; 5 * 1024 * 1024 + 1];
    let sha = sha256_hex(&data);
    let up = app
        .call_as(
            &o.le,
            "POST",
            "/v1/media/uploads",
            Some(json!({ "folder_id": folder, "name": "Big.mov", "sha256": &sha, "size": data.len(), "mime": "video/quicktime" })),
        )
        .await
        .json();
    let upload = up["multipart"]["upload_id"].as_str().unwrap().to_string();
    // A kitchen editor can neither see nor cancel it.
    let rows = app.get_as(&o.ke, "/v1/media/uploads").await;
    assert!(rows.as_array().unwrap().is_empty());
    let _r = app
        .call_as(
            &o.ke,
            "DELETE",
            &format!("/v1/media/uploads/{upload}"),
            None,
        )
        .await
        .not_found();
    // The lobby admin sees it and cancels it.
    let la = space_admin(&o).await;
    let rows = app
        .get_as(&la, &format!("/v1/media/uploads?space_id={}", o.lobby))
        .await;
    assert_eq!(rows.as_array().unwrap().len(), 1);
    app.call_as(&la, "DELETE", &format!("/v1/media/uploads/{upload}"), None)
        .await
        .no_content();
    // The creator can no longer use it.
    let _r = app
        .call_as(
            &o.le,
            "POST",
            &format!("/v1/media/uploads/{upload}/parts"),
            Some(json!({ "parts": [{ "number": 1, "sha256": sha }] })),
        )
        .await
        .not_found();
}

#[tokio::test]
async fn dropping_all_access_drops_open_uploads() {
    let o = org().await;
    let app = &o.app;
    let folder = app.folder(&o.lobby).await;
    let targets = || async {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM media_upload_targets")
            .fetch_one(&app.state.db)
            .await
            .unwrap()
    };
    let org_editor = o.idp.token("u-org-editor", &["editors"]);
    let open = |name: &str, token: String| {
        let body = json!({ "folder_id": &folder, "name": format!("{name}.png"), "sha256": sha256_hex(name.as_bytes()), "size": 1, "mime": "image/png" });
        async move {
            app.call_as(&token, "POST", "/v1/media/uploads", Some(body))
                .await
                .ok();
        }
    };
    open("open", org_editor).await;
    assert_eq!(targets().await, 1);
    // Groups going to none drops the person's open uploads.
    gateway_access(&o, "u-org-editor", json!([])).await.ok();
    assert_eq!(targets().await, 0);

    // Removing a member drops their uploads in that space.
    open("again", o.le.clone()).await;
    assert_eq!(targets().await, 1);
    app.call(
        "DELETE",
        &format!("/v1/spaces/{}/members/u-lobby", o.lobby),
        None,
    )
    .await
    .no_content();
    assert_eq!(targets().await, 0);
}

#[tokio::test]
async fn folder_depth_and_path_length_are_capped_on_both_folder_routes() {
    let app = App::new().await;
    for route in ["/v1/media-folders", "/v1/folders"] {
        let g = app.space().await;
        let mut parent: Option<String> = None;
        for i in 0..32 {
            let body = json!({ "space_id": g, "parent_id": parent, "name": format!("d{i}") });
            let r = app.call("POST", route, Some(body)).await;
            assert_eq!(
                r.status,
                StatusCode::CREATED,
                "{route} depth {}: {:?}",
                i + 1,
                r.body
            );
            parent = Some(r.id());
        }
        let body = json!({ "space_id": g, "parent_id": parent, "name": "too-deep" });
        let r = app.call("POST", route, Some(body)).await;
        assert_eq!(
            r.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{route}: {:?}",
            r.body
        );
        assert_eq!(r.json()["reason"], "folder_too_deep", "{route}");

        // Moving a top-level folder under the deepest one is refused the same way.
        let body = json!({ "space_id": g, "name": "top" });
        let top = app.call("POST", route, Some(body)).await.json();
        let uri = format!("{route}/{}", top["id"].as_str().unwrap());
        let r = app
            .call("PATCH", &uri, Some(json!({ "parent_id": parent })))
            .await;
        assert_eq!(
            r.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{route}: {:?}",
            r.body
        );
        assert_eq!(r.json()["reason"], "folder_too_deep", "{route}");
    }
    let g = app.space().await;

    // Path length cap.
    let long = "a".repeat(250);
    let mut p2: Option<String> = None;
    let mut created = 0;
    for _ in 0..30 {
        let r = app
            .call(
                "POST",
                "/v1/media-folders",
                Some(json!({ "space_id": g, "parent_id": p2.clone(), "name": long.clone() })),
            )
            .await;
        if r.status == StatusCode::UNPROCESSABLE_ENTITY {
            assert_eq!(r.json()["reason"], "folder_path_too_long");
            break;
        }
        assert_eq!(r.status, StatusCode::CREATED, "{:?}", r.body);
        p2 = Some(r.id());
        created += 1;
    }
    assert!(
        created > 0 && created < 20,
        "should hit path length cap, created={created}"
    );
}

/// Bytes already signed for unfinished uploads are spoken for: copies and moves can't take them.
#[tokio::test]
async fn copies_and_moves_leave_room_reserved_by_uploads() {
    let app = App::new().await;
    let from = app.space().await;
    let (file, _) = app.media(&from, "image", "image/png", &[7u8; 50]).await;
    let playlist = app
        .playlist(
            &app.token,
            &from,
            "P",
            json!([{ "kind": "image", "media_id": file }]),
        )
        .await;
    let (loose, _) = app.media(&from, "image", "image/png", &[8u8; 50]).await;
    let to = app
        .new_space(json!({ "name": "Q", "quota_bytes": 100 }))
        .await;
    let folder = app.folder(&to).await;
    s3_target(&app, &folder, "Pending.png", &sha256_hex(b"p"), 60)
        .await
        .ok();

    for (method, uri, body) in [
        (
            "POST",
            format!("/v1/media/{file}/copy"),
            json!({ "folder_id": folder }),
        ),
        (
            "PATCH",
            format!("/v1/media/{loose}"),
            json!({ "folder_id": folder }),
        ),
        (
            "POST",
            format!("/v1/playlists/{playlist}/copy"),
            json!({ "space_id": to }),
        ),
    ] {
        let r = app.call(method, &uri, Some(body)).await;
        assert_eq!(
            r.status,
            StatusCode::INSUFFICIENT_STORAGE,
            "{method} {uri}: {:?}",
            r.body
        );
        assert_eq!(r.json()["reason"], "space");
    }
}

#[tokio::test]
async fn playlist_lengths_and_durations_are_bounded() {
    let app = App::new().await;
    let g = app.space().await;
    let (image, _) = app.media(&g, "image", "image/png", b"i").await;
    let item = json!({ "kind": "image", "media_id": image });
    let day = 24 * 60 * 60 * 1000u64;
    let mut long = item.clone();
    long["duration_ms"] = json!(day + 1);
    for (body, reason) in [
        (json!({ "items": [long] }), "duration_too_long"),
        (
            json!({ "items": [], "defaults": { "image_duration_ms": u64::MAX } }),
            "duration_too_long",
        ),
        (
            json!({ "items": many(1001, |_| item.clone()) }),
            "too_many_items",
        ),
    ] {
        let mut body = body;
        body["space_id"] = json!(g);
        body["name"] = json!("P");
        let r = app
            .call("POST", "/v1/playlists", Some(body))
            .await
            .unprocessable();
        assert_eq!(r.json()["reason"], reason);
    }
    let mut most = item.clone();
    most["duration_ms"] = json!(day);
    app.playlist(&app.token, &g, "Most", json!(many(1000, |_| most.clone())))
        .await;
}
