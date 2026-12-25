//! Recently Deleted: soft delete, restore, Delete Now and the 30 day purge.

mod common;
use common::*;

async fn items(app: &App) -> Vec<Value> {
    app.get("/v1/trash").await.as_array().unwrap().clone()
}

async fn object_key(app: &App, media: &str) -> String {
    sqlx::query_scalar("SELECT object_key FROM media WHERE id = ?")
        .bind(media)
        .fetch_one(&app.state.db)
        .await
        .unwrap()
}

fn has(app: &App, key: &str) -> bool {
    app.store.lock().unwrap().keys().any(|k| k.ends_with(key))
}

async fn restore(app: &App, item: &Value) -> Value {
    let id = item["id"].as_str().unwrap();
    app.call("POST", &format!("/v1/trash/{id}/restore"), None)
        .await
        .ok()
        .json()
}

/// Ages everything in Recently Deleted and runs the hourly sweep.
async fn age(app: &App, days: i64) {
    let at = (chrono::Utc::now() - chrono::Duration::days(days))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    sqlx::query("UPDATE trash SET deleted_at = ?")
        .bind(at)
        .execute(&app.state.db)
        .await
        .unwrap();
    screen_server::routes::sweep_uploads_once(&app.state).await;
}

#[tokio::test]
async fn a_deleted_file_keeps_its_bytes_and_comes_back() {
    let app = App::new().await;
    let g = app.space().await;
    let (media, sha) = app.media(&g, "image", "image/png", b"holiday").await;
    let key = object_key(&app, &media).await;
    let pid = app
        .playlist(
            &app.token,
            &g,
            "P",
            json!([{ "kind": "image", "media_id": media }]),
        )
        .await;
    let before = app.get(&format!("/v1/media/{media}")).await;

    app.call("DELETE", &format!("/v1/media/{media}"), None)
        .await
        .no_content();
    app.call("GET", &format!("/v1/media/{media}"), None)
        .await
        .not_found();
    app.call("DELETE", &format!("/v1/media/{media}"), None)
        .await
        .not_found();
    assert_eq!(app.get("/v1/media").await, json!([]));
    assert_eq!(app.blob(&sha).await, None);
    assert!(has(&app, &key), "bytes are kept");
    let list = items(&app).await;
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["kind"], "file");
    assert_eq!(list[0]["size"], 7);
    assert_eq!(list[0]["playlist_count"], 1);
    // Still counted against storage.
    assert_eq!(
        screen_server::library::used_bytes(&app.state, &g)
            .await
            .unwrap(),
        7
    );
    // A playlist save while it is deleted keeps the item.
    let pl = app.get(&format!("/v1/playlists/{pid}")).await;
    let mut body = pl.clone();
    body["base_version"] = pl["version"].clone();
    app.call("PUT", &format!("/v1/playlists/{pid}"), Some(body))
        .await
        .ok();

    restore(&app, &list[0]).await;
    let after = app.get(&format!("/v1/media/{media}")).await;
    assert_eq!(after["folder_id"], before["folder_id"]);
    assert_eq!(after["path"], before["path"]);
    assert_eq!(after["missing"], before["missing"]);
    assert_eq!(app.blob(&sha).await.unwrap(), b"holiday");
    assert!(items(&app).await.is_empty());
}

#[tokio::test]
async fn delete_now_and_the_30_day_purge_remove_the_bytes() {
    let app = App::new().await;
    let g = app.space().await;
    let (used, _) = app.media(&g, "image", "image/png", b"used").await;
    let used_key = object_key(&app, &used).await;
    app.playlist(
        &app.token,
        &g,
        "P",
        json!([{ "kind": "image", "media_id": used }]),
    )
    .await;
    app.call("DELETE", &format!("/v1/media/{used}"), None)
        .await
        .no_content();
    age(&app, 29).await;
    assert_eq!(items(&app).await.len(), 1);
    assert!(has(&app, &used_key));
    age(&app, 31).await;
    assert!(items(&app).await.is_empty());
    assert!(!has(&app, &used_key));
    // A playlist still names it, so the record stays as missing.
    assert_eq!(app.get(&format!("/v1/media/{used}")).await["missing"], true);

    let (spare, _) = app.media(&g, "image", "image/png", b"spare").await;
    let spare_key = object_key(&app, &spare).await;
    app.call("DELETE", &format!("/v1/media/{spare}"), None)
        .await
        .no_content();
    app.empty_trash().await;
    assert!(!has(&app, &spare_key));
    app.call("GET", &format!("/v1/media/{spare}"), None)
        .await
        .not_found();
    let actions: Vec<String> = sqlx::query_scalar(
        "SELECT action FROM audit_log WHERE action LIKE 'content.%' ORDER BY rowid",
    )
    .fetch_all(&app.state.db)
    .await
    .unwrap();
    assert_eq!(
        actions,
        [
            "content.deleted",
            "content.purged",
            "content.deleted",
            "content.purged"
        ]
    );
}

#[tokio::test]
async fn a_deleted_playlist_comes_back_with_its_schedule_and_background() {
    let app = App::new().await;
    let g = app.space().await;
    let (media, _) = app.media(&g, "image", "image/png", b"loop").await;
    let pid = app
        .playlist(
            &app.token,
            &g,
            "Welcome Loop",
            json!([{ "kind": "image", "media_id": media }]),
        )
        .await;
    let (screen, device) = pair(&app, &g, "Lobby", Some(&pid)).await;
    let entry = app
        .call(
            "POST",
            "/v1/schedule",
            Some(
                json!({ "playlist_id": pid, "screen_ids": [screen], "kind": "weekly",
                "days": [1], "start_time": "09:00", "end_time": "10:00" }),
            ),
        )
        .await
        .created()
        .id();

    app.call("DELETE", &format!("/v1/playlists/{pid}"), None)
        .await
        .no_content();
    app.call("GET", &format!("/v1/playlists/{pid}"), None)
        .await
        .not_found();
    assert!(!app.get("/v1/schedule").await.to_string().contains(&entry));
    let manifest = app.get_as(&device, "/v1/device/manifest").await;
    assert!(!manifest.to_string().contains(&pid), "{manifest}");
    let list = items(&app).await;
    assert_eq!(list[0]["kind"], "playlist");
    assert_eq!(list[0]["name"], "Welcome Loop");
    assert_eq!(list[0]["schedule_count"], 1);

    assert_eq!(
        restore(&app, &list[0]).await,
        json!({ "dropped_schedules": 0, "dropped_backgrounds": 0 })
    );
    let pl = app.get(&format!("/v1/playlists/{pid}")).await;
    assert_eq!(pl["items"].as_array().unwrap().len(), 1);
    let schedule = app.get("/v1/schedule").await.to_string();
    assert!(schedule.contains(&entry), "{schedule}");
    let manifest = app.get_as(&device, "/v1/device/manifest").await;
    assert!(manifest.to_string().contains(&pid), "{manifest}");
}

#[tokio::test]
async fn a_file_only_a_deleted_playlist_uses_is_kept_for_it() {
    let app = App::new().await;
    let g = app.space().await;
    let (media, _) = app.media(&g, "image", "image/png", b"slide").await;
    let pid = app
        .playlist(
            &app.token,
            &g,
            "P",
            json!([{ "kind": "image", "media_id": media }]),
        )
        .await;
    app.call("DELETE", &format!("/v1/playlists/{pid}"), None)
        .await
        .no_content();
    app.call("DELETE", &format!("/v1/media/{media}"), None)
        .await
        .no_content();
    // Delete Now on the file: the deleted playlist still names it.
    let file = items(&app)
        .await
        .into_iter()
        .find(|i| i["kind"] == "file")
        .unwrap();
    app.call(
        "DELETE",
        &format!("/v1/trash/{}", file["id"].as_str().unwrap()),
        None,
    )
    .await
    .no_content();
    let list = items(&app).await;
    restore(&app, &list[0]).await;
    assert_eq!(
        app.get(&format!("/v1/media/{media}")).await["missing"],
        true
    );
}

#[tokio::test]
async fn a_deleted_folder_is_one_item_and_is_made_again() {
    let app = App::new().await;
    let g = app.space().await;
    let folder = app.folder(&g).await;
    let sub = app
        .call(
            "POST",
            "/v1/media-folders",
            Some(json!({ "space_id": g, "parent_id": folder, "name": "Spring" })),
        )
        .await
        .created()
        .id();
    let a = app.put_file(&folder, "a.png", b"aa").await;
    let b = app.put_file(&sub, "b.png", b"bbb").await;
    for (f, name, data) in [(&folder, "a.png", &a), (&sub, "b.png", &b)] {
        app.call(
            "POST",
            "/v1/media",
            Some(json!({ "folder_id": f, "name": name, "kind": "image", "sha256": data, "mime": "image/png" })),
        )
        .await
        .created();
    }
    app.call("DELETE", &format!("/v1/media-folders/{folder}"), None)
        .await
        .no_content();
    let list = items(&app).await;
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["kind"], "folder");
    assert_eq!(list[0]["file_count"], 2);
    assert_eq!(list[0]["size"], 5);

    restore(&app, &list[0]).await;
    let mut paths: Vec<String> = app
        .get("/v1/media")
        .await
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["path"].as_str().unwrap().to_owned())
        .collect();
    paths.sort();
    assert_eq!(
        paths,
        [format!("f-{g}/Spring/b.png"), format!("f-{g}/a.png")]
    );
}

#[tokio::test]
async fn an_emptied_space_can_be_removed_with_items_still_in_recently_deleted() {
    let app = App::new().await;
    let g = app.new_space(json!({ "name": "Temp" })).await;
    let (media, _) = app.media(&g, "image", "image/png", b"x").await;
    let key = object_key(&app, &media).await;
    let pid = app
        .playlist(
            &app.token,
            &g,
            "P",
            json!([{ "kind": "image", "media_id": media }]),
        )
        .await;
    app.call("DELETE", &format!("/v1/playlists/{pid}"), None)
        .await
        .no_content();
    app.call("DELETE", &format!("/v1/media/{media}"), None)
        .await
        .no_content();
    sqlx::query(
        "INSERT INTO notices (id, kind, media_id, created_at)
         VALUES ('n1', 'media_missing', ?, '2026-01-01T00:00:00.000Z')",
    )
    .bind(&media)
    .execute(&app.state.db)
    .await
    .unwrap();
    app.call("DELETE", &format!("/v1/spaces/{g}"), None)
        .await
        .no_content();
    assert!(items(&app).await.is_empty());
    assert!(!has(&app, &key));
    let open: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM notices WHERE resolved_at IS NULL")
        .fetch_one(&app.state.db)
        .await
        .unwrap();
    assert_eq!(open, 0);
}

#[tokio::test]
async fn a_restore_leaves_out_screens_that_left_the_space() {
    let o = org().await;
    let app = &o.app;
    let pid = app.playlist(&app.token, &o.lobby, "P", json!([])).await;
    let (screen, _) = pair(app, &o.lobby, "Door", Some(&pid)).await;
    app.call(
        "POST",
        "/v1/schedule",
        Some(
            json!({ "playlist_id": pid, "screen_ids": [screen], "kind": "weekly",
            "days": [1], "start_time": "09:00", "end_time": "10:00" }),
        ),
    )
    .await
    .created();
    app.call("DELETE", &format!("/v1/playlists/{pid}"), None)
        .await
        .no_content();
    app.put_screen(&screen, &[&o.kitchen]).await.ok();

    let list = items(app).await;
    assert_eq!(
        restore(app, &list[0]).await,
        json!({ "dropped_schedules": 1, "dropped_backgrounds": 1 })
    );
    assert_eq!(app.get("/v1/schedule").await["entries"], json!([]));
    let screen = app.get(&format!("/v1/screens/{screen}")).await;
    assert_eq!(screen["fallback_playlist_id"], Value::Null, "{screen}");
}

#[tokio::test]
async fn a_file_a_deleted_playlist_uses_stays_in_its_space() {
    let o = org().await;
    let app = &o.app;
    let (media, _) = app.media(&o.lobby, "image", "image/png", b"held").await;
    let pid = app
        .playlist(
            &app.token,
            &o.lobby,
            "P",
            json!([{ "kind": "image", "media_id": media }]),
        )
        .await;
    app.call("DELETE", &format!("/v1/playlists/{pid}"), None)
        .await
        .no_content();
    let elsewhere = app.folder(&o.kitchen).await;
    let refused = app
        .call(
            "PATCH",
            &format!("/v1/media/{media}"),
            Some(json!({ "folder_id": elsewhere })),
        )
        .await
        .conflict();
    assert_eq!(refused.error_code(), "media_in_use");
}

#[tokio::test]
async fn deleting_a_top_folder_brings_back_only_what_it_removed() {
    let app = App::new().await;
    let g = app.space().await;
    let folder = app.folder(&g).await;
    let sub = app
        .call(
            "POST",
            "/v1/media-folders",
            Some(json!({ "space_id": g, "parent_id": folder, "name": "Spring" })),
        )
        .await
        .created()
        .id();
    for (f, name, data) in [(&folder, "a.png", "aa"), (&sub, "b.png", "bbb")] {
        let sha = app.put_file(f, name, data.as_bytes()).await;
        app.call(
            "POST",
            "/v1/media",
            Some(json!({ "folder_id": f, "name": name, "kind": "image", "sha256": sha, "mime": "image/png" })),
        )
        .await
        .created();
    }
    // The subfolder moves up and stays.
    app.call("DELETE", &format!("/v1/folders/{folder}"), None)
        .await
        .no_content();
    let list = items(&app).await;
    assert_eq!(list[0]["file_count"], 1);
    restore(&app, &list[0]).await;
    let folders = app.get("/v1/media-folders").await;
    let mut paths: Vec<&str> = folders
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["path"].as_str().unwrap())
        .collect();
    paths.sort();
    assert_eq!(paths, ["Spring".to_owned(), format!("f-{g}")]);
}

#[tokio::test]
async fn deleting_an_empty_folder_is_still_audited() {
    let app = App::new().await;
    let g = app.space().await;
    let folder = app.folder(&g).await;
    app.call("DELETE", &format!("/v1/media-folders/{folder}"), None)
        .await
        .no_content();
    assert!(items(&app).await.is_empty());
    let n: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM audit_log WHERE action = 'content.deleted'")
            .fetch_one(&app.state.db)
            .await
            .unwrap();
    assert_eq!(n, 1);
}
