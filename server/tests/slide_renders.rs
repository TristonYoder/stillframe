//! Slides' pictures: served to players like any file, never listed, and removed with their slide.

mod common;
use common::*;

use chrono::{Duration, Utc};
use screen_server::{export, library};

fn png(n: u8) -> Vec<u8> {
    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    out.extend([0, 0, 0, 13]);
    out.extend(b"IHDR");
    out.extend([0, 0, 0, 1, 0, 0, 0, 1, 8, 6, 0, 0, 0, 0, 0, 0, 0]);
    out.extend([0, 0, 0, 1]);
    out.extend(b"IDAT");
    out.extend([n, 0, 0, 0, 0]);
    out
}

async fn slides_folder(app: &App, space: &str) -> String {
    let listed = app.get("/v1/media-folders?include_renders=true").await;
    if let Some(f) = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == "Slides")
    {
        return f["id"].as_str().unwrap().into();
    }
    app.call(
        "POST",
        "/v1/media-folders",
        Some(json!({ "space_id": space, "name": "Slides" })),
    )
    .await
    .created()
    .id()
}

/// Adds a picture to `folder` under `name`, as a render or as someone's file.
async fn add(app: &App, folder: &str, name: &str, n: u8, render: bool) -> String {
    let data = png(n);
    let sha = app.put_file(folder, name, &data).await;
    app.call(
        "POST",
        "/v1/media",
        Some(
            json!({ "folder_id": folder, "name": name, "kind": "image", "sha256": sha,
            "mime": "image/png", "width": 3840, "height": 2160, "slide_render": render }),
        ),
    )
    .await
    .created()
    .id()
}

fn slide(composite: &str, overlay: &str) -> Value {
    json!({ "id": "22222222-2222-4222-8222-222222222222", "kind": "image", "media_id": composite,
        "slide": { "overlay": { "2160": overlay }, "renderer_version": 1,
            "source": { "layers": [{ "id": "l1", "type": "text", "text": "Dinner" }] } } })
}

fn ids(list: &Value) -> Vec<&str> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect()
}

async fn exists(app: &App, id: &str) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM media WHERE id = ?)")
        .bind(id)
        .fetch_one(&app.state.db)
        .await
        .unwrap()
}

async fn sweep(app: &App, hours: i64) -> usize {
    library::sweep_renders(&app.state, Utc::now() + Duration::hours(hours))
        .await
        .unwrap()
}

#[tokio::test]
async fn renders_are_served_but_never_listed_or_managed() {
    let app = App::new().await;
    let space = app.space().await;
    let folder = slides_folder(&app, &space).await;
    let render = add(&app, &folder, "Dinner.png", 1, true).await;

    assert_eq!(app.get("/v1/media").await, json!([]));
    let all = app.get("/v1/media?include_renders=true").await;
    assert_eq!(ids(&all), [render.as_str()]);
    assert_eq!(all[0]["slide_render"], true);
    assert_eq!(app.get("/v1/media-folders").await, json!([]));
    assert_eq!(app.get("/v1/folders").await, json!([]));
    assert_eq!(
        app.get("/v1/folders?include_renders=true").await[0]["hidden"],
        true
    );
    let folders = app.get("/v1/media-folders?include_renders=true").await;
    assert_eq!(folders[0]["hidden"], true);
    assert_eq!(app.get(&format!("/v1/media/{render}")).await["id"], render);
    // Its bytes count.
    let spaces = app.get("/v1/spaces").await;
    let used = spaces
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == space.as_str())
        .unwrap()["used_bytes"]
        .as_i64();
    assert_eq!(used, Some(png(1).len() as i64));
    assert_eq!(
        app.get("/v1/getting-started").await.to_string(),
        App::new()
            .await
            .get("/v1/getting-started")
            .await
            .to_string()
    );

    for (method, uri, body) in [
        (
            "PATCH",
            format!("/v1/media/{render}"),
            Some(json!({ "name": "x" })),
        ),
        (
            "POST",
            format!("/v1/media/{render}/copy"),
            Some(json!({ "folder_id": folder })),
        ),
        ("DELETE", format!("/v1/media/{render}"), None),
    ] {
        let r = app.call(method, &uri, body).await;
        assert_eq!(r.status, 404, "{method} {uri}");
    }

    // A person can still make a folder of that name; the pictures stay out of sight in it.
    let made = app
        .call(
            "POST",
            "/v1/media-folders",
            Some(json!({ "space_id": space, "name": "slides" })),
        )
        .await
        .created()
        .id();
    assert_eq!(made, folder);
    assert_eq!(ids(&app.get("/v1/media-folders").await), [folder.as_str()]);
    assert_eq!(app.get("/v1/media").await, json!([]));
    assert_eq!(ids(&app.get("/v1/folders").await), [folder.as_str()]);
}

#[tokio::test]
async fn renders_go_a_day_after_nothing_uses_them() {
    let app = App::new().await;
    let space = app.space().await;
    let folder = slides_folder(&app, &space).await;
    let own = add(&app, &folder, "Poster.png", 1, false).await;
    let flat = add(&app, &folder, "Dinner.png", 2, true).await;
    let over = add(&app, &folder, "Dinner overlay.png", 3, true).await;
    let id = app
        .playlist(
            &app.token.clone(),
            &space,
            "Sunday",
            json!([slide(&flat, &over)]),
        )
        .await;
    assert_eq!(sweep(&app, 0).await, 0);
    assert_eq!(sweep(&app, 48).await, 0);

    // Deleted, the playlist can still come back, so its pictures stay.
    app.call("DELETE", &format!("/v1/playlists/{id}"), None)
        .await
        .no_content();
    assert_eq!(sweep(&app, 0).await, 0);
    assert_eq!(sweep(&app, 48).await, 0);
    app.empty_trash().await;
    assert_eq!(sweep(&app, 0).await, 0, "a day's grace");
    assert_eq!(sweep(&app, 25).await, 2);
    assert!(!exists(&app, &flat).await && !exists(&app, &over).await);
    // A person's own file in the same folder is never touched.
    assert!(exists(&app, &own).await);
    let keys: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media")
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert_eq!(keys, 1);
}

#[tokio::test]
async fn a_space_with_only_leftover_renders_can_be_removed() {
    let app = App::new().await;
    let space = app.new_space(json!({ "name": "Annex" })).await;
    let folder = slides_folder(&app, &space).await;
    let render = add(&app, &folder, "Dinner.png", 1, true).await;
    app.call("DELETE", &format!("/v1/spaces/{space}"), None)
        .await
        .no_content();
    assert!(!exists(&app, &render).await);
}

/// What the migration does with pictures made before they had a mark.
#[tokio::test]
async fn older_renders_are_found_by_their_slide_and_own_files_are_left() {
    let app = App::new().await;
    let space = app.space().await;
    let folder = slides_folder(&app, &space).await;
    let named = |base: &str, n: u8| format!("{base} {}.png", &sha256_hex(&png(n))[..8]);
    let own = add(&app, &folder, "Poster.png", 1, false).await;
    let flat = add(&app, &folder, &named("Dinner", 2), 2, false).await;
    let over = add(&app, &folder, &named("Dinner overlay 2160", 3), 3, false).await;
    let orphan = add(&app, &folder, &named("Old", 4), 4, false).await;
    // A slide not yet drawn points at the person's own picture.
    let undrawn = json!({ "id": "33333333-3333-4333-8333-333333333333", "kind": "image",
        "media_id": own, "slide": { "source": { "background": { "media_id": own } } } });
    app.playlist(
        &app.token.clone(),
        &space,
        "Sunday",
        json!([slide(&flat, &over), undrawn]),
    )
    .await;
    let mut conn = app.state.db.acquire().await.unwrap();
    library::tag_slide_renders(&mut conn).await.unwrap();
    drop(conn);

    assert_eq!(ids(&app.get("/v1/media").await), [own.as_str()]);
    // The leftover is kept a month, then removed.
    assert_eq!(sweep(&app, 24 * 28).await, 0);
    assert_eq!(sweep(&app, 24 * 31).await, 1);
    assert!(!exists(&app, &orphan).await);
    for id in [&own, &flat, &over] {
        assert!(exists(&app, id).await);
    }
}

#[tokio::test]
async fn a_copy_of_the_organization_carries_renders_out_of_sight() {
    let app = App::with(|c| c.export_min_part = 1024).await;
    let space = app.space().await;
    let folder = slides_folder(&app, &space).await;
    let flat = add(&app, &folder, "Dinner.png", 2, true).await;
    let over = add(&app, &folder, "Dinner overlay.png", 3, true).await;
    let unused = add(&app, &folder, "Old.png", 4, true).await;
    app.playlist(
        &app.token.clone(),
        &space,
        "Sunday",
        json!([slide(&flat, &over)]),
    )
    .await;
    let made = app
        .call("POST", "/v1/exports", Some(json!({})))
        .await
        .created()
        .id();
    while export::run_once(&app.state).await {}
    let mut zip = open_zip(&app.get(&format!("/v1/exports/{made}/download")).await).await;
    let dir = tempfile::tempdir().unwrap();
    unzip(&mut zip, dir.path());
    assert!(!dir.path().join("media").exists(), "no loose pictures");
    assert!(dir
        .path()
        .join(format!("data/slide-renders/{flat}.png"))
        .exists());

    let new = App::new().await;
    let done = export::import(&new.state, dir.path()).await.unwrap();
    assert!(done.missing.is_empty(), "{:?}", done.missing);
    assert_eq!(new.get("/v1/media").await, json!([]));
    assert_eq!(new.get("/v1/media-folders").await, json!([]));
    assert!(exists(&new, &flat).await && exists(&new, &over).await);
    assert!(!exists(&new, &unused).await);
}
