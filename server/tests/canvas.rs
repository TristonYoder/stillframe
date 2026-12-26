//! Sections, slides, trim, templates and brand: kept by every rewrite, checked, and counted.

mod common;
use common::*;

use std::io::{Cursor, Read};

use axum::{
    body::Body,
    http::{header, Request, StatusCode},
};
use screen_server::export;

/// A PNG header of this colour type (6 has alpha, 2 hasn't). `n` makes each file different.
fn png(color_type: u8, n: u8) -> Vec<u8> {
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    out.extend([0, 0, 0, 13]);
    out.extend(b"IHDR");
    out.extend([0, 0, 0, 1, 0, 0, 0, 1, 8, color_type, 0, 0, 0, 0, 0, 0, 0]);
    out.extend([0, 0, 0, 1]);
    out.extend(b"IDAT");
    out.extend([n, 0, 0, 0, 0]);
    out
}

const SECTION: &str = "11111111-1111-4111-8111-111111111111";
const SLIDE: &str = "22222222-2222-4222-8222-222222222222";
const TITLED: &str = "33333333-3333-4333-8333-333333333333";
const CLIP: &str = "44444444-4444-4444-8444-444444444444";

struct Files {
    composite: String,
    uhd: String,
    hd: String,
    video: String,
    backdrop: String,
    /// Named only by a layer of a slide's source.
    layer: String,
}

async fn image(app: &App, space: &str, data: &[u8]) -> String {
    app.media(space, "image", "image/png", data).await.0
}

async fn video(app: &App, space: &str, data: &[u8]) -> String {
    let folder = app.folder(space).await;
    let name = sha256_hex(data)[..12].to_string();
    let sha = app.put_file(&folder, &name, data).await;
    app.call(
        "POST",
        "/v1/media",
        Some(
            json!({ "folder_id": folder, "name": name, "kind": "video", "sha256": sha,
            "mime": "video/mp4", "duration_ms": 30_000 }),
        ),
    )
    .await
    .created()
    .id()
}

async fn files(app: &App, space: &str) -> Files {
    Files {
        composite: image(app, space, &png(2, 1)).await,
        uhd: image(app, space, &png(6, 2)).await,
        hd: image(app, space, &png(6, 3)).await,
        video: video(app, space, b"slide video").await,
        backdrop: video(app, space, b"ocean").await,
        layer: image(app, space, &png(2, 4)).await,
    }
}

fn sections(f: &Files) -> Value {
    json!([{ "id": SECTION, "name": "Announcements",
        "backdrop": { "media_id": f.backdrop, "audio": "mute", "shade": "left", "fit": "fill" } }])
}

/// A slide over the backdrop, a slide with its own video, and a trimmed video.
fn items(f: &Files) -> Value {
    json!([
        { "id": SLIDE, "kind": "image", "media_id": f.composite, "section_id": SECTION,
          "notes": "Point to the table",
          "slide": { "overlay": { "2160": f.uhd, "1080": f.hd }, "theme_rev": 3, "renderer_version": 1,
              "source": { "template_id": "t1", "layers": [
                  { "id": "l1", "type": "image", "media_id": f.layer },
                  { "id": "l2", "type": "text", "text": "Community Dinner", "future": { "x": 1 } }] } } },
        { "id": TITLED, "kind": "image", "media_id": f.composite, "trim_in_ms": 1000,
          "slide": { "overlay": { "2160": f.uhd }, "video": f.video } },
        { "id": CLIP, "kind": "video", "media_id": f.video,
          "trim_in_ms": 2000, "trim_out_ms": 20_000, "poster_ms": 5000 },
    ])
}

async fn make(app: &App, space: &str, f: &Files) -> String {
    app.call(
        "POST",
        "/v1/playlists",
        Some(json!({ "space_id": space, "name": "Sunday", "items": items(f), "sections": sections(f) })),
    )
    .await
    .created()
    .id()
}

async fn put(app: &App, token: &str, id: &str, items: Value, sections: Option<Value>) -> Resp {
    let current = app.get(&format!("/v1/playlists/{id}")).await;
    let mut body = json!({
        "base_version": current["version"],
        "name": current["name"],
        "loop": current["loop"],
        "defaults": current["defaults"],
        "items": items,
    });
    if let Some(s) = sections {
        body["sections"] = s;
    }
    app.call_as(token, "PUT", &format!("/v1/playlists/{id}"), Some(body))
        .await
}

/// What an app from before the canvas sends back: only the fields it knows.
fn old_app(items: &Value) -> Value {
    let known = ["id", "kind", "media_id", "label", "duration_ms", "volume"];
    items
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            let mut o = i.as_object().unwrap().clone();
            o.retain(|k, _| known.contains(&k.as_str()));
            Value::Object(o)
        })
        .collect()
}

#[track_caller]
fn assert_same(got: &Value, items: &Value, sections: &Value) {
    assert_eq!(&got["sections"], sections);
    for (i, item) in items.as_array().unwrap().iter().enumerate() {
        for (key, value) in item.as_object().unwrap() {
            if key != "id" {
                assert_eq!(&got["items"][i][key], value, "item {i} {key}");
            }
        }
    }
}

#[tokio::test]
async fn an_older_app_and_an_api_key_keep_what_they_do_not_send() {
    let app = App::new().await;
    let space = app.space().await;
    let f = files(&app, &space).await;
    let id = make(&app, &space, &f).await;
    let made = app.get(&format!("/v1/playlists/{id}")).await;
    assert_same(&made, &items(&f), &sections(&f));

    let key = make_key(
        &app,
        &app.token,
        json!({ "name": "deck", "role": "editor" }),
    )
    .await;
    for token in [app.token.clone(), key] {
        let now = app.get(&format!("/v1/playlists/{id}")).await;
        let mut sent = old_app(&now["items"]);
        sent[0]["label"] = json!("Renamed");
        let kept = put(&app, &token, &id, sent, None).await.ok().json();
        assert_eq!(kept["items"][0]["label"], "Renamed");
        assert_same(&kept, &items(&f), &sections(&f));
    }

    // Reordering and moving to a folder lose nothing.
    let now = app.get(&format!("/v1/playlists/{id}")).await;
    let mut reversed = old_app(&now["items"]).as_array().unwrap().clone();
    reversed.reverse();
    let got = put(&app, &app.token, &id, json!(reversed), None)
        .await
        .ok()
        .json();
    assert_eq!(got["items"][2]["id"], SLIDE);
    assert_eq!(got["items"][2]["slide"], items(&f)[0]["slide"]);
    assert_eq!(got["items"][0]["trim_out_ms"], 20_000);
    let patched = app
        .call(
            "PATCH",
            &format!("/v1/playlists/{id}"),
            Some(json!({ "folder_id": null })),
        )
        .await
        .ok()
        .json();
    assert_eq!(patched["sections"], sections(&f));

    // A different picture leaves the old one's slide behind; the section and notes stay.
    let other = image(&app, &space, &png(2, 9)).await;
    let mut sent = old_app(&patched["items"]);
    sent[2]["media_id"] = json!(other);
    let got = put(&app, &app.token, &id, sent, None).await.ok().json();
    assert!(got["items"][2].get("slide").is_none());
    assert_eq!(got["items"][2]["section_id"], SECTION);
    assert_eq!(got["items"][2]["notes"], "Point to the table");

    // Null clears, and removing a section takes its items out of it.
    let mut sent = got["items"].clone();
    sent[2].as_object_mut().unwrap().remove("section_id");
    sent[2]["notes"] = Value::Null;
    sent[0]["trim_in_ms"] = Value::Null;
    let got = put(&app, &app.token, &id, sent, Some(json!([])))
        .await
        .ok()
        .json();
    assert!(got.get("sections").is_none());
    assert!(got["items"][2].get("section_id").is_none());
    assert!(got["items"][2].get("notes").is_none());
    assert!(got["items"][0].get("trim_in_ms").is_none());
}

#[tokio::test]
async fn copies_and_recently_deleted_keep_slides() {
    let app = App::new().await;
    let space = app.space().await;
    let other = app.space().await;
    let f = files(&app, &space).await;
    let id = make(&app, &space, &f).await;

    let copy = app
        .call(
            "POST",
            &format!("/v1/playlists/{id}/copy"),
            Some(json!({ "space_id": other })),
        )
        .await
        .created()
        .json();
    // Every file it names is the other space's own copy, the source layer's included.
    let text = copy.to_string();
    for old in [&f.composite, &f.uhd, &f.hd, &f.video, &f.backdrop, &f.layer] {
        assert!(!text.contains(old.as_str()), "{old} in {text}");
    }
    let layer = copy["items"][0]["slide"]["source"]["layers"][0]["media_id"]
        .as_str()
        .unwrap();
    assert_eq!(
        app.get(&format!("/v1/media/{layer}")).await["space_id"],
        other
    );
    assert_eq!(copy["sections"][0]["id"], SECTION);
    assert_eq!(copy["items"][0]["section_id"], SECTION);
    assert_eq!(copy["items"][2]["trim_out_ms"], 20_000);

    app.call("DELETE", &format!("/v1/playlists/{id}"), None)
        .await
        .no_content();
    let entry = app.get("/v1/trash").await[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    app.call("POST", &format!("/v1/trash/{entry}/restore"), None)
        .await
        .ok();
    let back = app.get(&format!("/v1/playlists/{id}")).await;
    assert_same(&back, &items(&f), &sections(&f));
}

#[tokio::test]
async fn wrong_files_trims_and_sections_are_refused() {
    let app = App::new().await;
    let space = app.space().await;
    let f = files(&app, &space).await;
    let refused = |item: Value| {
        let (app, space) = (&app, space.clone());
        async move {
            app.call(
                "POST",
                "/v1/playlists",
                Some(json!({ "space_id": space, "name": "P", "items": [item] })),
            )
            .await
            .unprocessable()
            .json()["reason"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        }
    };
    let slide = |slide: Value| json!({ "kind": "image", "media_id": f.composite, "slide": slide });
    let clip = |extra: Value| {
        let mut v = json!({ "kind": "video", "media_id": f.video });
        v.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        v
    };
    let jpeg = app.media(&space, "image", "image/jpeg", b"jpeg").await.0;
    for (item, reason) in [
        (
            slide(json!({ "overlay": { "2160": f.composite } })),
            "overlay_not_png",
        ),
        (
            slide(json!({ "overlay": { "1080": jpeg } })),
            "overlay_not_png",
        ),
        (
            slide(json!({ "overlay": { "2160": f.video } })),
            "media_kind",
        ),
        (slide(json!({ "video": f.uhd })), "media_kind"),
        (slide(json!({ "source": [1] })), "source_invalid"),
        (
            slide(json!({ "source": { "big": vec!["x".repeat(2000); 140] } })),
            "source_too_large",
        ),
        (clip(json!({ "slide": {} })), "slide_kind"),
        (
            clip(json!({ "trim_in_ms": 5000, "trim_out_ms": 5000 })),
            "trim_order",
        ),
        (clip(json!({ "trim_out_ms": 30_001 })), "trim_past_end"),
        (clip(json!({ "poster_ms": 31_000 })), "trim_past_end"),
        (
            json!({ "kind": "image", "media_id": f.composite, "trim_in_ms": 1 }),
            "trim_without_video",
        ),
        (clip(json!({ "section_id": SECTION })), "item_section"),
    ] {
        assert_eq!(refused(item.clone()).await, reason, "{item}");
    }
    let r = app
        .call(
            "POST",
            "/v1/playlists",
            Some(json!({ "space_id": space, "name": "P", "sections": [
                { "id": SECTION, "name": "A", "backdrop": { "media_id": f.uhd } }] })),
        )
        .await
        .unprocessable()
        .json();
    assert_eq!(r["reason"], "media_kind");

    // Larger than the usual 2 MiB body, within the playlist's own limit.
    let big: Vec<Value> = (0..20)
        .map(|_| slide(json!({ "source": { "t": vec!["x".repeat(2000); 100] } })))
        .collect();
    app.call(
        "POST",
        "/v1/playlists",
        Some(json!({ "space_id": space, "name": "Big", "items": big })),
    )
    .await
    .created();
}

#[tokio::test]
async fn players_get_what_they_play_and_no_design() {
    let app = App::new().await;
    let space = app.space().await;
    let f = files(&app, &space).await;
    let id = make(&app, &space, &f).await;
    let (_, token) = pair(&app, &space, "Lobby", Some(&id)).await;

    let manifest = app.get_as(&token, "/v1/device/manifest").await;
    assert_eq!(manifest["canvas_version"], 1);
    let pl = &manifest["playlists"][0];
    assert_eq!(pl["sections"], sections(&f));
    assert_eq!(
        pl["items"][0]["slide"],
        json!({ "overlay": { "2160": f.uhd, "1080": f.hd } })
    );
    assert_eq!(pl["items"][1]["slide"]["video"], f.video);
    assert_eq!(pl["items"][1]["trim_in_ms"], 1000);
    assert_eq!(pl["items"][2]["poster_ms"], 5000);
    let text = manifest["playlists"].to_string() + &manifest["playlist"].to_string();
    for hidden in [
        "\"source\"",
        "notes",
        "theme_rev",
        "Community Dinner",
        &f.layer,
    ] {
        assert!(!text.contains(hidden), "{hidden} in {text}");
    }
    let listed: Vec<&str> = manifest["media"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    let mut wanted = vec![&f.composite, &f.uhd, &f.hd, &f.video, &f.backdrop];
    wanted.sort();
    let mut got = listed.clone();
    got.sort();
    assert_eq!(got, wanted);
    assert_eq!(manifest["assets"].as_array().unwrap().len(), 5);
    for asset in manifest["assets"].as_array().unwrap() {
        let path = asset["path"].as_str().unwrap();
        app.call_as(&token, "GET", path, None).await.found();
    }

    // The files count as used, and one that goes is reported and left out.
    let usage = app.get(&format!("/v1/media/{}/usage", f.backdrop)).await;
    assert_eq!(usage["playlists"][0]["items"], 1);
    let usage = app.get(&format!("/v1/media/{}/usage", f.uhd)).await;
    assert_eq!(usage["playlists"][0]["items"], 2);
    let usage = app.get(&format!("/v1/media/{}/usage", f.layer)).await;
    assert_eq!(usage["playlists"][0]["items"], 1);
    let other = app.space().await;
    let folder = app.folder(&other).await;
    let r = app
        .call(
            "PATCH",
            &format!("/v1/media/{}", f.backdrop),
            Some(json!({ "folder_id": folder })),
        )
        .await
        .conflict();
    assert_eq!(r.error_code(), "media_in_use");

    for gone in [&f.backdrop, &f.uhd, &f.hd] {
        app.call("DELETE", &format!("/v1/media/{gone}"), None)
            .await
            .no_content();
    }
    app.empty_trash().await;
    let manifest = app.get_as(&token, "/v1/device/manifest").await;
    let pl = &manifest["playlists"][0];
    assert!(pl["sections"][0].get("backdrop").is_none());
    // With no overlay left a slide plays as its flat picture.
    assert!(pl["items"][0].get("slide").is_none());
    assert!(pl["items"][1].get("slide").is_none());
    assert_eq!(manifest["assets"].as_array().unwrap().len(), 2);
    // Studio still has the whole design, and can save it.
    let stored = app.get(&format!("/v1/playlists/{id}")).await;
    assert_eq!(stored["items"][0]["slide"], items(&f)[0]["slide"]);
    put(&app, &app.token, &id, old_app(&stored["items"]), None)
        .await
        .ok();
}

#[tokio::test]
async fn templates_follow_space_roles_and_hold_their_files() {
    let o = org().await;
    let app = &o.app;
    let picture = image(app, &o.lobby, &png(2, 7)).await;
    let source =
        json!({ "layers": [{ "type": "image", "media_id": picture }], "keeps": ["layout"] });
    let body = json!({ "space_id": o.lobby, "name": "Weekly Event", "source": source });
    for token in [&o.lo, &o.ke] {
        app.call_as(token, "POST", "/v1/templates", Some(body.clone()))
            .await
            .forbidden_or_not_found();
    }
    let made = app
        .call_as(&o.le, "POST", "/v1/templates", Some(body.clone()))
        .await
        .created()
        .json();
    let id = made["id"].as_str().unwrap();
    let url = format!("/v1/templates/{id}");

    let read = app.get_as(&o.lo, &url).await;
    assert_eq!(
        (&read["source"], read["access"].as_str()),
        (&source, Some("view"))
    );
    let list = app.get_as(&o.lo, "/v1/templates").await;
    assert_eq!(list[0]["name"], "Weekly Event");
    assert!(list[0].get("source").is_none());
    assert_eq!(app.get_as(&o.ke, "/v1/templates").await, json!([]));
    app.call_as(&o.ke, "GET", &url, None).await.not_found();
    let update = json!({ "base_version": 1, "name": "Event", "source": source });
    app.call_as(&o.lo, "PUT", &url, Some(update.clone()))
        .await
        .forbidden();
    app.call_as(&o.lo, "DELETE", &url, None).await.forbidden();
    let saved = app
        .call_as(&o.le, "PUT", &url, Some(update.clone()))
        .await
        .ok()
        .json();
    assert_eq!(
        (&saved["version"], &saved["name"]),
        (&json!(2), &json!("Event"))
    );
    app.call_as(&o.le, "PUT", &url, Some(update))
        .await
        .conflict();

    let big = json!({ "space_id": o.lobby, "name": "Big",
        "source": { "t": vec!["x".repeat(2000); 530] } });
    let r = app
        .call_as(&o.le, "POST", "/v1/templates", Some(big))
        .await
        .unprocessable()
        .json();
    assert_eq!(r["reason"], "source_too_large");

    let usage = app.get(&format!("/v1/media/{picture}/usage")).await;
    assert_eq!(usage["templates"][0]["id"], id);
    let r = app
        .call("DELETE", &format!("/v1/spaces/{}", o.lobby), None)
        .await
        .conflict()
        .json();
    assert_eq!(r["params"]["templates"], 1, "{r}");
    // The file is still listed as missing until the template lets go of it.
    app.call("DELETE", &format!("/v1/media/{picture}"), None)
        .await
        .no_content();
    app.empty_trash().await;
    let count = || async {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM media WHERE id = ?")
            .bind(&picture)
            .fetch_one(&app.state.db)
            .await
            .unwrap()
    };
    assert_eq!(count().await, 1);
    app.call_as(&o.le, "DELETE", &url, None).await.no_content();
    assert_eq!(count().await, 0);
}

#[tokio::test]
async fn members_read_the_brand_and_admins_write_it() {
    let o = org().await;
    let app = &o.app;
    let logo = app.upload_bucket(b"a logo").await;
    let brand = json!({
        "colors": { "primary": "#112233", "ground": "#FFFFFF" },
        "fonts": [{ "role": "headline", "family": "Inter" }],
        "logos": [{ "name": "Mark", "sha256": logo }],
    });
    for token in [&o.le, &o.lo] {
        app.call_as(token, "PUT", "/v1/brand", Some(brand.clone()))
            .await
            .forbidden();
    }
    app.call("PUT", "/v1/brand", Some(brand.clone())).await.ok();
    let brand = versioned(brand, 1);
    for token in [&o.le, &o.lo, &o.ke] {
        assert_eq!(app.get_as(token, "/v1/brand").await, brand);
        app.call_as(token, "GET", &format!("/v1/blobs/{logo}"), None)
            .await
            .found();
    }
    let (_, device) = pair_into(app, "Door", json!([o.lobby])).await;
    app.call_as(&device, "GET", "/v1/brand", None)
        .await
        .forbidden();

    let r = app
        .call(
            "PUT",
            "/v1/brand",
            Some(json!({ "colors": { "a": "red" } })),
        )
        .await
        .unprocessable()
        .json();
    assert_eq!(r["reason"], "brand_color");
    // A part left out stays; a logo nothing names is removed.
    let kept = app
        .call("PUT", "/v1/brand", Some(json!({ "colors": {} })))
        .await
        .ok()
        .json();
    assert_eq!(kept["logos"], brand["logos"]);
    screen_server::library::sweep_bucket_blobs_once(&app.state).await;
    assert!(app.blob(&logo).await.is_some());
    // A stale client, or one that doesn't say what it saw, can't drop the logo.
    for body in [
        json!({ "logos": [] }),
        json!({ "version": 1, "logos": [] }),
        json!({ "version": 1, "colors": {} }),
    ] {
        let r = app.call("PUT", "/v1/brand", Some(body)).await;
        assert_eq!(
            r.expect(StatusCode::CONFLICT).json()["reason"],
            "brand_version"
        );
    }
    assert!(app.blob(&logo).await.is_some());
    app.call(
        "PUT",
        "/v1/brand",
        Some(json!({ "version": kept["version"], "logos": [] })),
    )
    .await
    .ok();
    app.call("GET", &format!("/v1/blobs/{logo}"), None)
        .await
        .not_found();
}

fn versioned(mut brand: Value, version: i64) -> Value {
    brand["version"] = json!(version);
    brand
}

async fn send_logo(app: &App, token: &str, kind: &str, data: Vec<u8>) -> Resp {
    app.send(
        "POST",
        "/v1/brand/logos",
        Some(token),
        &[("content-type", kind)],
        Body::from(data),
        false,
    )
    .await
}

#[tokio::test]
async fn the_server_stores_brand_logos_from_admins() {
    let o = org().await;
    let app = &o.app;
    let admin = app.token.clone();
    for token in [&o.le, &o.lo, &o.ke] {
        send_logo(app, token, "image/png", png(6, 1))
            .await
            .forbidden();
    }
    let jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3];
    for (kind, data) in [("image/png", png(6, 1)), ("image/jpeg", jpeg.clone())] {
        let sha = send_logo(app, &admin, kind, data.clone()).await.ok().json()["sha256"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(sha, sha256_hex(&data));
        app.call(
            "PUT",
            "/v1/brand",
            Some(json!({ "version": app.get("/v1/brand").await["version"],
                "logos": [{ "name": "Mark", "sha256": sha }] })),
        )
        .await
        .ok();
        assert_eq!(app.blob(&sha).await.unwrap(), data);
    }
    // The bytes decide, whatever the header says.
    let svg = b"<svg xmlns='http://www.w3.org/2000/svg'><script/></svg>".to_vec();
    for (kind, data) in [
        ("image/svg+xml", svg.clone()),
        ("image/png", svg),
        ("image/png", jpeg),
        ("text/html", png(6, 1)),
    ] {
        let r = send_logo(app, &admin, kind, data).await;
        assert_eq!(r.unprocessable().json()["reason"], "logo_type");
    }
    let mut big = png(6, 1);
    big.resize(1024 * 1024, 0);
    send_logo(app, &admin, "image/png", big.clone()).await.ok();
    big.push(0);
    let r = send_logo(app, &admin, "image/png", big).await;
    r.expect(StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn a_copy_of_the_organization_brings_slides_templates_and_brand() {
    let app = App::with(|c| c.export_min_part = 1024).await;
    let space = app.space().await;
    let f = files(&app, &space).await;
    let id = make(&app, &space, &f).await;
    let loose = image(&app, &space, &png(2, 8)).await;
    let template = app
        .call(
            "POST",
            "/v1/templates",
            Some(json!({ "space_id": space, "name": "Event",
                "source": { "layers": [{ "type": "image", "media_id": loose }] } })),
        )
        .await
        .created()
        .id();
    // Deleted while in use: it travels as a record, without its file.
    app.call("DELETE", &format!("/v1/media/{loose}"), None)
        .await
        .no_content();
    let logo = app.upload_bucket(b"a logo").await;
    let brand = json!({ "colors": { "primary": "#112233" }, "fonts": [],
        "logos": [{ "name": "Mark", "sha256": logo }] });
    app.call("PUT", "/v1/brand", Some(brand.clone())).await.ok();

    let made = app
        .call("POST", "/v1/exports", Some(json!({})))
        .await
        .created()
        .id();
    while export::run_once(&app.state).await {}
    let url = app.get(&format!("/v1/exports/{made}/download")).await["url"]
        .as_str()
        .unwrap()
        .to_string();
    let bytes = reqwest::get(url).await.unwrap().bytes().await.unwrap();
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes.to_vec())).unwrap();
    let dir = tempfile::tempdir().unwrap();
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).unwrap();
        let path = dir.path().join(entry.enclosed_name().unwrap());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut data = vec![];
        entry.read_to_end(&mut data).unwrap();
        std::fs::write(path, data).unwrap();
    }

    let new = App::new().await;
    let done = export::import(&new.state, dir.path()).await.unwrap();
    assert!(done.missing.is_empty(), "{:?}", done.missing);
    let got = new.get(&format!("/v1/playlists/{id}")).await;
    assert_same(&got, &items(&f), &sections(&f));
    let got = new.get(&format!("/v1/templates/{template}")).await;
    assert_eq!(got["source"]["layers"][0]["media_id"], loose);
    assert_eq!(new.get("/v1/brand").await, versioned(brand, 1));
    assert_eq!(new.blob(&logo).await.unwrap(), b"a logo");
    let usage = new.get(&format!("/v1/media/{}/usage", f.backdrop)).await;
    assert_eq!(usage["playlists"][0]["id"], id);
}

#[tokio::test]
async fn a_large_save_from_a_viewer_is_refused_unread() {
    let o = org().await;
    let app = &o.app;
    let id = app.playlist(&o.le, &o.lobby, "P", json!([])).await;
    // Not even JSON: an answer about rights, not about the body, shows it was never parsed.
    let body = "x".repeat(10 * 1024 * 1024);
    for (method, url) in [
        ("PUT", format!("/v1/playlists/{id}")),
        ("POST", "/v1/playlists".to_string()),
    ] {
        let send = |token: String| {
            let (url, body) = (url.clone(), body.clone());
            async move {
                let request = Request::builder()
                    .method(method)
                    .uri(url)
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap();
                app.router.clone().oneshot(request).await.unwrap().status()
            }
        };
        assert_eq!(send(o.lo.clone()).await, StatusCode::FORBIDDEN, "{method}");
        assert_eq!(
            send(o.le.clone()).await,
            StatusCode::BAD_REQUEST,
            "{method}"
        );
    }
}

#[tokio::test]
async fn an_overlay_is_only_replaced_by_one_that_is_see_through() {
    let app = App::new().await;
    let space = app.space().await;
    let f = files(&app, &space).await;
    let id = make(&app, &space, &f).await;
    let replace = |media: String, mime: &'static str, data: Vec<u8>| {
        let app = &app;
        async move {
            let now = app.get(&format!("/v1/media/{media}")).await;
            let folder = now["folder_id"].as_str().unwrap();
            let sha = sha256_hex(&data);
            let up = app
                .call(
                    "POST",
                    "/v1/media/uploads",
                    Some(json!({ "folder_id": folder, "name": "next", "sha256": sha,
                        "size": data.len(), "mime": mime, "replaces": media })),
                )
                .await;
            assert!(s3_put(&up.json(), &data).await.status().is_success());
            app.call(
                "POST",
                &format!("/v1/media/{media}/replace"),
                Some(json!({ "name": now["name"], "kind": "image", "sha256": sha, "mime": mime })),
            )
            .await
        }
    };
    for (mime, data) in [("image/png", png(2, 20)), ("image/jpeg", png(6, 21))] {
        let r = replace(f.uhd.clone(), mime, data).await.unprocessable();
        assert_eq!(r.error_code(), "overlay_not_png");
    }
    replace(f.uhd.clone(), "image/png", png(6, 22)).await.ok();
    // A picture no slide uses as an overlay is free to change.
    replace(f.composite.clone(), "image/jpeg", b"jpeg".to_vec())
        .await
        .ok();
    // Still held to it from Recently Deleted.
    app.call("DELETE", &format!("/v1/playlists/{id}"), None)
        .await
        .no_content();
    replace(f.hd.clone(), "image/png", png(2, 23))
        .await
        .unprocessable();
}

#[tokio::test]
async fn files_only_a_design_names_are_held_but_not_played() {
    let app = App::new().await;
    let space = app.space().await;
    let f = files(&app, &space).await;
    let id = make(&app, &space, &f).await;
    let size = |m: String| {
        let app = &app;
        async move {
            app.get(&format!("/v1/media/{m}")).await["size"]
                .as_i64()
                .unwrap()
        }
    };
    let mut played = 0;
    for m in [&f.composite, &f.uhd, &f.hd, &f.video, &f.backdrop] {
        played += size(m.clone()).await;
    }
    assert_eq!(app.get("/v1/playlists").await[0]["total_bytes"], played);
    let (_, token) = pair(&app, &space, "Lobby", Some(&id)).await;
    let sha = app.get(&format!("/v1/media/{}", f.layer)).await["sha256"]
        .as_str()
        .unwrap()
        .to_string();
    app.call_as(&token, "GET", &format!("/v1/blobs/{sha}"), None)
        .await
        .not_found();

    // Deleted, its record stays while the design names it, here and after a restore.
    app.call("DELETE", &format!("/v1/media/{}", f.layer), None)
        .await
        .no_content();
    app.empty_trash().await;
    app.call("DELETE", &format!("/v1/playlists/{id}"), None)
        .await
        .no_content();
    let entry = app.get("/v1/trash").await[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    app.call("POST", &format!("/v1/trash/{entry}/restore"), None)
        .await
        .ok();
    let usage = app.get(&format!("/v1/media/{}/usage", f.layer)).await;
    assert_eq!(usage["playlists"][0]["id"], id);
    let designed: Vec<String> =
        sqlx::query_scalar("SELECT media_id FROM playlist_source_media WHERE playlist_id = ?")
            .bind(&id)
            .fetch_all(&app.state.db)
            .await
            .unwrap();
    assert_eq!(designed, std::slice::from_ref(&f.layer));
}

#[tokio::test]
async fn an_item_sent_without_an_id_keeps_its_slide_only_in_place_with_the_same_picture() {
    let app = App::new().await;
    let space = app.space().await;
    let f = files(&app, &space).await;
    let id = make(&app, &space, &f).await;
    let mut sent = old_app(&app.get(&format!("/v1/playlists/{id}")).await["items"]);
    for item in sent.as_array_mut().unwrap() {
        item.as_object_mut().unwrap().remove("id");
    }
    let got = put(&app, &app.token, &id, sent.clone(), None)
        .await
        .ok()
        .json();
    assert_same(&got, &items(&f), &sections(&f));
    assert_eq!(got["items"][0]["id"], SLIDE);

    // Moved to another place: a new item.
    sent.as_array_mut().unwrap().rotate_left(1);
    let got = put(&app, &app.token, &id, sent, None).await.ok().json();
    assert!(got["items"][2].get("slide").is_none());
}

#[tokio::test]
async fn a_picture_a_deleted_playlist_shows_is_still_in_use() {
    let app = App::new().await;
    let space = app.space().await;
    let shared = image(&app, &space, &png(2, 1)).await;
    let other = image(&app, &space, &png(2, 2)).await;
    let item = |m: &str| json!([{ "kind": "image", "media_id": m }]);
    let make = |name: &'static str| {
        let (app, space) = (&app, &space);
        async move {
            app.call(
                "POST",
                "/v1/playlists",
                Some(json!({ "space_id": space, "name": name })),
            )
            .await
            .created()
            .id()
        }
    };
    let (a, b) = (make("A").await, make("B").await);
    put(&app, &app.token, &a, item(&shared), None).await.ok();
    put(&app, &app.token, &b, item(&shared), None).await.ok();
    app.call("DELETE", &format!("/v1/playlists/{b}"), None)
        .await
        .no_content();
    put(&app, &app.token, &a, item(&other), None).await.ok();

    let usage = app.get(&format!("/v1/media/{shared}/usage")).await;
    assert_eq!(usage["playlists"].as_array().unwrap().len(), 1);
    assert_eq!(usage["playlists"][0]["id"], b.as_str());
    assert_eq!(usage["playlists"][0]["deleted"], true);
    assert_eq!(usage["playlists"][0]["items"], 1);

    let entry = app.get("/v1/trash").await[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    app.call("POST", &format!("/v1/trash/{entry}/restore"), None)
        .await
        .ok();
    let restored = app.get(&format!("/v1/playlists/{b}")).await;
    assert_eq!(restored["items"][0]["media_id"], shared.as_str());
    assert!(app.get(&format!("/v1/media/{shared}")).await["missing_at"].is_null());
    let usage = app.get(&format!("/v1/media/{shared}/usage")).await;
    assert_eq!(usage["playlists"][0]["deleted"], false);
}
