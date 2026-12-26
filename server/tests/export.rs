//! Downloading a copy of the organization, and loading it into a new server.

mod common;
use common::*;

use std::io::{Cursor, Read};

use screen_server::export;

type Zip = zip::ZipArchive<Cursor<Vec<u8>>>;

fn small_parts(c: &mut Config) {
    c.export_min_part = 1024;
}

async fn build(app: &App) {
    while export::run_once(&app.state).await {}
}

async fn exports(app: &App) -> Vec<Value> {
    app.get("/v1/exports").await["exports"]
        .as_array()
        .unwrap()
        .clone()
}

/// Asks for a copy, builds it and downloads it.
async fn make(app: &App, body: Value) -> (Value, Zip) {
    let made = app
        .call("POST", "/v1/exports", Some(body))
        .await
        .created()
        .json();
    assert_eq!(made["status"], "queued");
    build(app).await;
    let id = made["id"].as_str().unwrap().to_string();
    let row = exports(app).await.remove(0);
    assert_eq!(
        (row["id"].as_str(), row["status"].as_str()),
        (Some(&*id), Some("ready")),
        "{row}"
    );
    let link = app.get(&format!("/v1/exports/{id}/download")).await;
    assert!(link["filename"].as_str().unwrap().ends_with(".zip"));
    let url = link["url"].as_str().unwrap();
    assert!(
        url.contains("response-content-disposition=attachment"),
        "{url}"
    );
    let bytes = reqwest::get(url).await.unwrap().bytes().await.unwrap();
    assert_eq!(row["size_bytes"].as_u64().unwrap(), bytes.len() as u64);
    (
        row,
        zip::ZipArchive::new(Cursor::new(bytes.to_vec())).unwrap(),
    )
}

fn names(zip: &Zip) -> Vec<String> {
    let mut names: Vec<String> = zip.file_names().map(String::from).collect();
    names.sort();
    names
}

fn read(zip: &mut Zip, name: &str) -> Vec<u8> {
    let mut out = vec![];
    zip.by_name(name)
        .unwrap_or_else(|e| panic!("{name}: {e}"))
        .read_to_end(&mut out)
        .unwrap();
    out
}

fn data(zip: &mut Zip, file: &str) -> Vec<Value> {
    serde_json::from_slice(&read(zip, &format!("data/{file}.json"))).unwrap()
}

struct Sample {
    org: Org,
    poster: String,
    video: Vec<u8>,
    playlist: String,
    screen: String,
    device: String,
    api_key: String,
    thumb: String,
}

/// Two spaces with files, a playlist on a schedule and a screen, and things deleted.
async fn sample() -> Sample {
    let org = org_with(small_parts).await;
    let app = &org.app;
    let folder = app.folder(&org.lobby).await;
    let thumb = app.upload_bucket(b"a small preview").await;
    let poster_data = b"the poster".to_vec();
    let sha = app.put_file(&folder, "Poster.png", &poster_data).await;
    let poster = app
        .call(
            "POST",
            "/v1/media",
            Some(
                json!({ "folder_id": folder, "name": "Poster.png", "kind": "image", "sha256": sha,
                "mime": "image/png", "thumbnail_sha256": thumb }),
            ),
        )
        .await
        .created()
        .id();
    // Larger than several parts, so the upload is split.
    let video: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    let (clip, _) = app.media(&org.kitchen, "video", "video/mp4", &video).await;
    let (binned, _) = app
        .media(&org.lobby, "image", "image/png", b"thrown away")
        .await;
    let (used, _) = app
        .media(&org.lobby, "image", "image/png", b"deleted but used")
        .await;

    let playlist = app
        .playlist(
            &app.token,
            &org.lobby,
            "Welcome",
            json!([{ "kind": "image", "media_id": poster }, { "kind": "image", "media_id": used }]),
        )
        .await;
    app.playlist(
        &app.token,
        &org.kitchen,
        "Menu",
        json!([{ "kind": "video", "media_id": clip }]),
    )
    .await;
    let old = app
        .playlist(&app.token, &org.lobby, "Old playlist", json!([]))
        .await;
    app.call("DELETE", &format!("/v1/playlists/{old}"), None)
        .await
        .no_content();
    for gone in [&binned, &used] {
        app.call("DELETE", &format!("/v1/media/{gone}"), None)
            .await
            .no_content();
    }
    let (screen, device) = pair(app, &org.lobby, "Front door", Some(&playlist)).await;
    app.call(
        "POST",
        "/v1/schedule",
        Some(
            json!({ "playlist_id": playlist, "screen_ids": [screen], "kind": "weekly",
            "days": [1], "start_time": "09:00", "end_time": "10:00" }),
        ),
    )
    .await
    .created();
    let api_key = app
        .call(
            "POST",
            "/v1/api-keys",
            Some(json!({ "name": "deck", "role": "admin" })),
        )
        .await
        .created()
        .json()["token"]
        .as_str()
        .unwrap()
        .to_string();
    // A backup copy in the same bucket, as an organization's own storage has.
    app.store.lock().unwrap().insert(
        "signage/backups/media/spaces/x/y/secret.png".into(),
        b"backup copy".to_vec(),
    );
    Sample {
        org,
        poster,
        video,
        playlist,
        screen,
        device,
        api_key,
        thumb,
    }
}

#[tokio::test]
async fn a_copy_holds_the_organization_and_nothing_secret() {
    let s = sample().await;
    let app = &s.org.app;
    let estimate = app.get("/v1/exports").await["media"].clone();
    assert_eq!(estimate["files"], 2);
    let used_before = app.get("/v1/settings").await["storage"]["used_bytes"].clone();
    let (row, mut zip) = make(app, json!({})).await;
    assert_eq!(row["files"], 2);
    assert_eq!(row["missing_files"], 0);
    assert!(row["expires_at"].as_str().unwrap() > row["finished_at"].as_str().unwrap());
    // The copy counts toward nothing.
    assert_eq!(
        app.get("/v1/settings").await["storage"]["used_bytes"],
        used_before
    );

    let all = names(&zip);
    let media: Vec<&String> = all.iter().filter(|n| n.starts_with("media/")).collect();
    let kitchen = format!("media/Kitchen/f-{}/file 0.mp4", s.org.kitchen);
    let lobby = format!("media/Lobby/f-{}/Poster.png", s.org.lobby);
    assert_eq!(media, [&kitchen, &lobby]);
    assert_eq!(read(&mut zip, &kitchen), s.video);
    assert_eq!(read(&mut zip, &lobby), b"the poster");
    assert_eq!(
        read(&mut zip, &format!("blobs/{}", s.thumb)),
        b"a small preview"
    );

    let playlists = data(&mut zip, "playlists");
    let mut called: Vec<&str> = playlists
        .iter()
        .map(|p| p["name"].as_str().unwrap())
        .collect();
    called.sort_unstable();
    assert_eq!(called, ["Menu", "Welcome"]);
    let welcome = playlists.iter().find(|p| p["id"] == s.playlist).unwrap();
    assert_eq!(welcome["items"][0]["media_id"], s.poster);
    assert_eq!(
        data(&mut zip, "schedules")[0]["screen_ids"],
        json!([s.screen])
    );
    assert_eq!(data(&mut zip, "screens")[0]["name"], "Front door");
    let rows = data(&mut zip, "media");
    assert_eq!(
        rows.len(),
        3,
        "the deleted file a playlist uses stays listed"
    );
    let used = rows.iter().find(|r| !r["missing_at"].is_null()).unwrap();
    assert!(used.get("file").is_none());

    let readme = String::from_utf8(read(&mut zip, "README.txt")).unwrap();
    assert!(readme.contains("Recently Deleted"), "{readme}");
    assert!(readme.contains("screen-server import") || readme.contains("-server import"));

    let hash = sha256_hex(s.device.as_bytes());
    let key_hash = sha256_hex(s.api_key.as_bytes());
    for name in all {
        let text = String::from_utf8_lossy(&read(&mut zip, &name)).into_owned();
        for secret in [
            s.device.as_str(),
            &s.api_key,
            &hash,
            &key_hash,
            "SECRET",
            "thrown away",
            "deleted but used",
            "backup copy",
            "Old playlist",
        ] {
            // The audit log names what was deleted; nothing else may.
            let audit = secret == "Old playlist" && name == "data/audit-log.json";
            assert!(audit || !text.contains(secret), "{secret} in {name}");
        }
    }

    let log = app.get("/v1/audit-log").await.to_string();
    assert!(
        log.contains("export.requested") && log.contains("export.downloaded"),
        "{log}"
    );
    let notices = app.get("/v1/notices").await;
    assert!(notices.to_string().contains("export_ready"), "{notices}");
}

#[tokio::test]
async fn media_and_the_audit_log_can_be_left_out() {
    let s = sample().await;
    let (row, mut zip) = make(
        &s.org.app,
        json!({ "include_media": false, "include_audit_log": false }),
    )
    .await;
    assert_eq!(row["files"], 0);
    let all = names(&zip);
    assert!(
        !all.iter()
            .any(|n| n.starts_with("media/") || n == "data/audit-log.json"),
        "{all:?}"
    );
    assert!(data(&mut zip, "media")
        .iter()
        .all(|r| r.get("file").is_none()));
    let readme = String::from_utf8(read(&mut zip, "README.txt")).unwrap();
    assert!(readme.contains("You left them out"), "{readme}");
}

#[tokio::test]
async fn only_signed_in_organization_admins_and_one_at_a_time() {
    let s = sample().await;
    let app = &s.org.app;
    for token in [&s.org.le, &s.org.lo, &s.api_key, &s.device] {
        app.call_as(token, "GET", "/v1/exports", None)
            .await
            .forbidden();
        app.call_as(token, "POST", "/v1/exports", Some(json!({})))
            .await
            .forbidden();
    }
    let first = app
        .call("POST", "/v1/exports", Some(json!({})))
        .await
        .created()
        .id();
    let r = app
        .call("POST", "/v1/exports", Some(json!({})))
        .await
        .conflict();
    assert_eq!(r.error_code(), "export_in_progress");
    app.call("GET", &format!("/v1/exports/{first}/download"), None)
        .await
        .not_found();
    build(app).await;
    for token in [&s.org.le, &s.api_key] {
        app.call_as(token, "GET", &format!("/v1/exports/{first}/download"), None)
            .await
            .forbidden();
        app.call_as(token, "DELETE", &format!("/v1/exports/{first}"), None)
            .await
            .forbidden();
    }
}

#[tokio::test]
async fn copies_are_replaced_deleted_and_expired() {
    let s = sample().await;
    let app = &s.org.app;
    let count = || {
        app.store
            .lock()
            .unwrap()
            .keys()
            .filter(|k| k.starts_with("signage/.stillframe/exports/"))
            .count()
    };
    let (first, _) = make(app, json!({})).await;
    let (second, _) = make(app, json!({})).await;
    assert_eq!(exports(app).await.len(), 1, "one copy is kept");
    assert_eq!(count(), 1);
    app.call(
        "GET",
        &format!("/v1/exports/{}/download", first["id"].as_str().unwrap()),
        None,
    )
    .await
    .not_found();

    export::sweep(&app.state, chrono::Utc::now() + chrono::Duration::days(6)).await;
    assert_eq!(count(), 1);
    export::sweep(&app.state, chrono::Utc::now() + chrono::Duration::days(8)).await;
    assert_eq!(count(), 0);
    assert!(exports(app).await.is_empty());
    app.call(
        "GET",
        &format!("/v1/exports/{}/download", second["id"].as_str().unwrap()),
        None,
    )
    .await
    .not_found();

    let (third, _) = make(app, json!({})).await;
    app.call(
        "DELETE",
        &format!("/v1/exports/{}", third["id"].as_str().unwrap()),
        None,
    )
    .await
    .no_content();
    assert_eq!(count(), 0);
}

#[tokio::test]
async fn a_file_storage_lost_is_named_and_a_broken_build_says_so() {
    let s = sample().await;
    let app = &s.org.app;
    app.store.lock().unwrap().retain(|_, v| v != b"the poster");
    let (row, mut zip) = make(app, json!({})).await;
    assert_eq!(row["missing_files"], 1);
    let readme = String::from_utf8(read(&mut zip, "README.txt")).unwrap();
    assert!(readme.contains("Poster.png"), "{readme}");

    // Storage that answers nothing.
    let gone = DefaultStorage {
        s3: S3Settings {
            endpoint: Some("http://127.0.0.1:1".into()),
            ..default_storage("").s3
        },
        secret: "SECRET".into(),
    };
    let mut cfg = app.state.cfg.clone();
    cfg.default_storage = Some(gone);
    app.call("POST", "/v1/exports", Some(json!({})))
        .await
        .created();
    app.state.db.close().await;
    let broken = build_state(cfg).await.unwrap();
    assert!(export::run_once(&broken).await);
    let (status, error): (String, String) =
        sqlx::query_as("SELECT status, error FROM exports WHERE status = 'failed'")
            .fetch_one(&broken.db)
            .await
            .unwrap();
    assert_eq!(status, "failed");
    assert_eq!(error, "File storage couldn't be reached. Try again.");
}

#[tokio::test]
async fn a_build_cut_short_by_a_restart_starts_again() {
    let s = sample().await;
    let app = &s.org.app;
    app.call("POST", "/v1/exports", Some(json!({})))
        .await
        .created();
    sqlx::query("UPDATE exports SET status = 'building', attempts = 1, object_key = '.stillframe/exports/x.zip', upload_id = 'u'")
        .execute(&app.state.db)
        .await
        .unwrap();
    export::recover(&app.state).await;
    assert_eq!(exports(app).await[0]["status"], "queued");
    build(app).await;
    assert_eq!(exports(app).await[0]["status"], "ready");
}

/// Mail is queued only where a hosting gateway collects it.
#[tokio::test]
async fn hosted_queues_an_email_and_self_hosted_does_not() {
    for hosted in [false, true] {
        let org = org_with(|c| {
            small_parts(c);
            c.domain_members = hosted;
        })
        .await;
        make(&org.app, json!({})).await;
        let mail: Vec<String> =
            sqlx::query_scalar("SELECT payload FROM alert_outbox WHERE kind = 'export_ready'")
                .fetch_all(&org.app.state.db)
                .await
                .unwrap();
        assert_eq!(mail.len(), usize::from(hosted));
        if hosted {
            assert!(mail[0].contains("u-admin"), "{}", mail[0]);
        }
    }
}

fn unzip(zip: &mut Zip, to: &std::path::Path) {
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).unwrap();
        let path = to.join(entry.enclosed_name().unwrap());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::io::copy(&mut entry, &mut std::fs::File::create(path).unwrap()).unwrap();
    }
}

#[tokio::test]
async fn a_new_server_takes_the_copy() {
    let s = sample().await;
    sqlx::query("INSERT OR REPLACE INTO users (subject, email, last_seen_at) VALUES ('u-lobby', 'lobby@example.org', '2026-01-01T00:00:00.000Z')")
        .execute(&s.org.app.state.db)
        .await
        .unwrap();
    // An admin's invite for someone who is already a member, as well as the one an import adds.
    sqlx::query(
        "INSERT INTO space_invites (id, space_id, email, role, created_by, created_at)
         VALUES ('i-1', ?, 'lobby@example.org', 'viewer', 'u-admin', '2026-01-01T00:00:00.000Z')",
    )
    .bind(&s.org.lobby)
    .execute(&s.org.app.state.db)
    .await
    .unwrap();
    let (_, mut zip) = make(&s.org.app, json!({})).await;
    let dir = tempfile::tempdir().unwrap();
    unzip(&mut zip, dir.path());
    let path = dir.path().join("data/settings.json");
    let mut settings: Vec<Value> = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    settings.push(json!({ "key": "not_a_setting", "value": "x" }));
    std::fs::write(&path, serde_json::to_vec(&settings).unwrap()).unwrap();

    let new = App::new().await;
    let done = export::import(&new.state, dir.path()).await.unwrap();
    assert_eq!(
        (done.files, done.playlists, done.screens, done.schedules),
        (2, 2, 1, 1)
    );
    assert!(done.missing.is_empty(), "{:?}", done.missing);
    let invites: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, created_by FROM space_invites WHERE email = 'lobby@example.org'",
    )
    .fetch_all(&new.state.db)
    .await
    .unwrap();
    assert_eq!(invites.len(), 1, "{invites:?}");
    let unknown: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM settings WHERE key = 'not_a_setting'")
            .fetch_one(&new.state.db)
            .await
            .unwrap();
    assert_eq!(unknown, 0);

    let spaces = new.get("/v1/spaces").await.to_string();
    assert!(
        spaces.contains("Lobby") && spaces.contains("Kitchen"),
        "{spaces}"
    );
    let media = new.get(&format!("/v1/media/{}", s.poster)).await;
    assert_eq!(media["name"], "Poster.png");
    assert_eq!(
        new.blob(media["sha256"].as_str().unwrap()).await.unwrap(),
        b"the poster"
    );
    assert_eq!(new.blob(&s.thumb).await.unwrap(), b"a small preview");
    let playlist = new.get(&format!("/v1/playlists/{}", s.playlist)).await;
    assert_eq!(playlist["items"].as_array().unwrap().len(), 2);
    let screen = new.get(&format!("/v1/screens/{}", s.screen)).await;
    assert_eq!(screen["name"], "Front door");
    assert!(new
        .get("/v1/schedule")
        .await
        .to_string()
        .contains(&s.screen));
    // Settings are read at start, which the import command precedes.
    let restarted = build_state(new.state.cfg.clone()).await.unwrap();
    assert_eq!(restarted.org_tz().name(), "UTC");
    assert_eq!(new.get("/v1/trash").await, json!([]));

    // Only into an empty server.
    let again = export::import(&new.state, dir.path()).await.unwrap_err();
    assert!(again.to_string().contains("already has content"), "{again}");
}

#[tokio::test]
async fn an_import_reads_nothing_outside_its_folder() {
    let s = sample().await;
    let (_, mut zip) = make(&s.org.app, json!({})).await;
    let dir = tempfile::tempdir().unwrap();
    let inside = dir.path().join("export");
    unzip(&mut zip, &inside);
    std::fs::write(dir.path().join("outside"), b"private").unwrap();
    let path = inside.join("data/media.json");
    let mut rows: Vec<Value> = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    for r in rows.iter_mut().filter(|r| r.get("file").is_some()) {
        r["file"] = json!("../outside");
    }
    std::fs::write(&path, serde_json::to_vec(&rows).unwrap()).unwrap();
    let new = App::new().await;
    let err = export::import(&new.state, &inside).await.unwrap_err();
    assert!(err.to_string().contains("outside itself"), "{err}");
}

#[tokio::test]
async fn bad_data_stops_an_import_before_anything_is_uploaded() {
    let s = sample().await;
    let (_, mut zip) = make(&s.org.app, json!({})).await;
    let dir = tempfile::tempdir().unwrap();
    unzip(&mut zip, dir.path());
    let new = App::new().await;
    let broken = [
        // A column that may not be empty.
        ("screens", "name", Value::Null, "screens"),
        // A row naming something the export doesn't hold.
        (
            "playlist-media",
            "media_id",
            json!("nowhere"),
            "playlist_media",
        ),
    ];
    for (file, column, value, says) in broken {
        let path = dir.path().join(format!("data/{file}.json"));
        let good = std::fs::read(&path).unwrap();
        let mut rows: Vec<Value> = serde_json::from_slice(&good).unwrap();
        rows[0][column] = value;
        std::fs::write(&path, serde_json::to_vec(&rows).unwrap()).unwrap();
        let err = export::import(&new.state, dir.path()).await.unwrap_err();
        assert!(format!("{err:#}").contains(says), "{err:#}");
        assert!(new.store.lock().unwrap().is_empty());
        std::fs::write(&path, good).unwrap();
    }
    // The server is still new, so the mended export loads.
    export::import(&new.state, dir.path()).await.unwrap();
}

#[tokio::test]
async fn a_long_audit_log_is_copied_whole_and_leaves_nothing_on_disk() {
    let org = org_with(small_parts).await;
    let app = &org.app;
    sqlx::query(
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1700)
         INSERT INTO audit_log (id, at, actor, actor_name, action, target, detail, org_level)
         SELECT 'row-' || printf('%05d', i), strftime('%Y-%m-%dT%H:%M:%fZ', 'now'), 'u-admin',
                'Admin', 'media.created', NULL, '{\"n\":1}', 0 FROM n",
    )
    .execute(&app.state.db)
    .await
    .unwrap();
    let (_, mut zip) = make(app, json!({})).await;
    let ids: Vec<String> = data(&mut zip, "audit-log")
        .iter()
        .filter_map(|r| r["id"].as_str())
        .filter(|id| id.starts_with("row-"))
        .map(String::from)
        .collect();
    let wanted: Vec<String> = (1..=1700).map(|i| format!("row-{i:05}")).collect();
    assert_eq!(ids, wanted);
    let left = std::fs::read_dir(app.state.cfg.data_dir.join("tmp"))
        .unwrap()
        .count();
    assert_eq!(left, 0);
}

#[tokio::test]
async fn a_file_storage_will_not_delete_is_tried_again() {
    let s = sample().await;
    let app = &s.org.app;
    let endpoint = app
        .state
        .cfg
        .default_storage
        .as_ref()
        .and_then(|d| d.s3.endpoint.clone())
        .unwrap();
    let held = || {
        app.store
            .lock()
            .unwrap()
            .keys()
            .filter(|k| k.starts_with("signage/.stillframe/exports/"))
            .count()
    };
    let noted = || async {
        sqlx::query_scalar::<_, i64>("SELECT tries FROM export_leftovers")
            .fetch_all(&app.state.db)
            .await
            .unwrap()
    };
    let (row, _) = make(app, json!({})).await;
    S3_REFUSE_DELETE.lock().unwrap().insert(endpoint.clone());
    app.call(
        "DELETE",
        &format!("/v1/exports/{}", row["id"].as_str().unwrap()),
        None,
    )
    .await
    .no_content();
    assert!(exports(app).await.is_empty());
    assert_eq!((held(), noted().await), (1, vec![1]));
    let at = |minutes| chrono::Utc::now() + chrono::Duration::minutes(minutes);
    // Not due yet, then due and refused again, which puts it further off.
    export::sweep(&app.state, at(1)).await;
    assert_eq!(noted().await, [1]);
    export::sweep(&app.state, at(11)).await;
    assert_eq!(noted().await, [2]);
    S3_REFUSE_DELETE.lock().unwrap().remove(&endpoint);
    export::sweep(&app.state, at(60)).await;
    assert_eq!((held(), noted().await), (0, vec![]));
}

#[tokio::test]
async fn cancelling_a_build_takes_its_file_with_it() {
    let s = sample().await;
    let app = &s.org.app;
    let (row, _) = make(app, json!({})).await;
    sqlx::query("UPDATE exports SET status = 'building'")
        .execute(&app.state.db)
        .await
        .unwrap();
    app.call(
        "DELETE",
        &format!("/v1/exports/{}", row["id"].as_str().unwrap()),
        None,
    )
    .await
    .no_content();
    let held = app
        .store
        .lock()
        .unwrap()
        .keys()
        .any(|k| k.contains("/exports/"));
    assert!(!held);
}

#[test]
fn one_process_at_a_time_holds_the_data_folder() {
    let dir = tempfile::tempdir().unwrap();
    let held = screen_server::lock_data_dir(dir.path()).unwrap();
    let err = screen_server::lock_data_dir(dir.path()).unwrap_err();
    assert!(err.to_string().contains("already using"), "{err}");
    drop(held);
    screen_server::lock_data_dir(dir.path()).unwrap();
}
