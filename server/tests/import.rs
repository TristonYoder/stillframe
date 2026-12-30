//! Loading a downloaded copy into an empty organization: the round trip, and hostile archives.

mod common;
use common::*;

use std::{
    collections::BTreeMap,
    io::{Cursor, Read, Write},
};

use screen_server::{export, import};
use zip::{write::SimpleFileOptions, ZipWriter};

fn small_parts(c: &mut Config) {
    c.export_min_part = 1024;
    c.import_min_part = 64 * 1024;
}

type Files = BTreeMap<String, Vec<u8>>;

struct Source {
    org: Org,
    zip: Vec<u8>,
    poster: Vec<u8>,
    video: Vec<u8>,
    screen: String,
    playlist: String,
    poster_id: String,
}

async fn source() -> Source {
    let org = org_with(small_parts).await;
    let app = &org.app;
    let folder = app.folder(&org.lobby).await;
    let thumb = app.upload_bucket(b"a small preview").await;
    let logo = app.upload_bucket(b"\x89PNG\r\n\x1a\n a logo").await;
    let poster = b"the poster".to_vec();
    let sha = app.put_file(&folder, "Poster.png", &poster).await;
    let poster_id = app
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
    let video: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    let (clip, _) = app.media(&org.kitchen, "video", "video/mp4", &video).await;
    let (song, _) = app.media(&org.lobby, "audio", "audio/mp4", b"a song").await;
    let soundtrack = app
        .call(
            "POST",
            "/v1/soundtracks",
            Some(json!({ "space_id": org.lobby, "name": "Calm", "tracks": [song] })),
        )
        .await
        .created()
        .id();
    let playlist = app
        .playlist(
            &app.token,
            &org.lobby,
            "Welcome",
            json!([{ "kind": "image", "media_id": poster_id,
                     "soundtrack": { "mode": "set", "soundtrack_id": soundtrack } }]),
        )
        .await;
    app.playlist(
        &app.token,
        &org.kitchen,
        "Menu",
        json!([{ "kind": "video", "media_id": clip }]),
    )
    .await;
    let (screen, _) = pair(app, &org.lobby, "Front door", Some(&playlist)).await;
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
    app.call(
        "POST",
        "/v1/screen-groups",
        Some(json!({ "name": "Entrances", "screen_ids": [screen], "space_ids": [org.lobby] })),
    )
    .await
    .created();
    app.call(
        "PATCH",
        "/v1/settings",
        Some(json!({ "timezone": "America/Chicago", "logo_light_sha256": logo })),
    )
    .await
    .ok();
    app.call(
        "POST",
        "/v1/api-keys",
        Some(json!({ "name": "deck", "role": "admin" })),
    )
    .await
    .created();

    sqlx::query("INSERT OR REPLACE INTO users (subject, email, last_seen_at) VALUES ('u-lobby', 'lobby@example.org', '2026-01-01T00:00:00.000Z')")
        .execute(&app.state.db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO users (subject, display_name, email, last_seen_at, idp_groups) VALUES ('u-boss', 'Pat Admin', 'Boss@Example.org', '2026-01-01T00:00:00.000Z', '[\"admins\"]')")
        .execute(&app.state.db)
        .await
        .unwrap();
    for sql in [
        "INSERT INTO space_members (space_id, subject, role, created_at) VALUES (?, 'u-boss', 'editor', '2026-01-01T00:00:00.000Z')",
        "INSERT INTO space_invites (id, space_id, email, role, created_by, created_at) VALUES ('i-1', ?, 'new@example.org', 'operator', 'u-boss', '2026-01-01T00:00:00.000Z')",
    ] {
        sqlx::query(sql)
            .bind(&org.lobby)
            .execute(&app.state.db)
            .await
            .unwrap();
    }
    let made = app
        .call("POST", "/v1/exports", Some(json!({})))
        .await
        .created()
        .json();
    while export::run_once(&app.state).await {}
    let link = app
        .get(&format!(
            "/v1/exports/{}/download",
            made["id"].as_str().unwrap()
        ))
        .await;
    let zip = reqwest::get(link["url"].as_str().unwrap())
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap()
        .to_vec();
    Source {
        org,
        zip,
        poster,
        video,
        screen,
        playlist,
        poster_id,
    }
}

fn unpack(zip: &[u8]) -> Files {
    let mut archive = zip::ZipArchive::new(Cursor::new(zip)).unwrap();
    (0..archive.len())
        .map(|i| {
            let mut entry = archive.by_index(i).unwrap();
            let mut data = vec![];
            entry.read_to_end(&mut data).unwrap();
            (entry.name().unwrap().into_owned(), data)
        })
        .collect()
}

/// Zipped again the way a desktop would: deflated, under a folder of its own.
fn pack(files: &Files, folder: &str) -> Vec<u8> {
    let mut out = ZipWriter::new(Cursor::new(vec![]));
    for (name, data) in files {
        out.start_file(format!("{folder}{name}"), SimpleFileOptions::default())
            .unwrap();
        out.write_all(data).unwrap();
    }
    out.finish().unwrap().into_inner()
}

fn rows(files: &Files, name: &str) -> Vec<Value> {
    serde_json::from_slice(&files[&format!("data/{name}.json")]).unwrap()
}

fn set_rows(files: &mut Files, name: &str, rows: &[Value]) {
    files.insert(
        format!("data/{name}.json"),
        serde_json::to_vec(rows).unwrap(),
    );
}

async fn send_part(app: &App, id: &str, number: usize, data: &[u8]) -> Resp {
    app.send(
        "PUT",
        &format!("/v1/imports/{id}/parts/{number}"),
        Some(&app.token),
        CURRENT_APP,
        Body::from(data.to_vec()),
        false,
    )
    .await
}

/// Uploads the zip and asks for it to be imported.
async fn upload(app: &App, zip: &[u8]) -> String {
    let made = app
        .call(
            "POST",
            "/v1/imports",
            Some(json!({ "size_bytes": zip.len() })),
        )
        .await
        .created()
        .json();
    let id = made["id"].as_str().unwrap().to_string();
    let part = made["part_size"].as_u64().unwrap() as usize;
    for (i, chunk) in zip.chunks(part).enumerate() {
        send_part(app, &id, i + 1, chunk).await.no_content();
    }
    app.call("POST", &format!("/v1/imports/{id}/start"), None)
        .await
        .expect(StatusCode::ACCEPTED);
    id
}

async fn run(app: &App) {
    while import::run_once(&app.state).await {}
    import::sweep(&app.state, chrono::Utc::now()).await;
}

async fn load(app: &App, zip: &[u8]) -> Value {
    let id = upload(app, zip).await;
    run(app).await;
    app.get(&format!("/v1/imports/{id}")).await
}

fn keys(app: &App, holding: &str) -> Vec<String> {
    let store = app.store.lock().unwrap();
    store
        .keys()
        .filter(|k| k.contains(holding))
        .cloned()
        .collect()
}

async fn count(app: &App, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(&app.state.db)
        .await
        .unwrap()
}

/// Nothing was added, and nothing was left in storage.
async fn untouched(app: &App) {
    for sql in [
        "SELECT COUNT(*) FROM media",
        "SELECT COUNT(*) FROM media_folders",
        "SELECT COUNT(*) FROM playlists",
        "SELECT COUNT(*) FROM screens",
        "SELECT COUNT(*) FROM bucket_blobs",
        "SELECT COUNT(*) FROM import_objects",
    ] {
        assert_eq!(count(app, sql).await, 0, "{sql}");
    }
    assert_eq!(count(app, "SELECT COUNT(*) FROM spaces").await, 1);
    assert_eq!(keys(app, "spaces/"), Vec::<String>::new());
    assert_eq!(keys(app, ".stillframe/"), Vec::<String>::new());
}

#[tokio::test]
async fn a_copy_loads_into_an_empty_server() {
    let s = source().await;
    let app = App::with(small_parts).await;
    assert_eq!(app.get("/v1/imports").await["empty"], true);
    let done = load(&app, &s.zip).await;
    assert_eq!(done["status"], "done", "{done}");
    let result = &done["result"];
    assert_eq!(result["files"], 3, "{result}");
    assert_eq!(result["playlists"], 2);
    assert_eq!(result["screens"], 1);
    assert_eq!(result["schedules"], 1);
    assert_eq!(result["missing_files"], json!([]));
    assert_eq!(result["people"], 3, "{result}");
    assert_eq!(done["bytes_done"], done["bytes_total"]);

    // The same content, and every id new.
    let media = app.get("/v1/media").await;
    let media = media.as_array().unwrap();
    assert_eq!(media.len(), 3, "{media:?}");
    assert!(media.iter().all(|m| m["id"] != s.poster_id.as_str()));
    let playlists = app.get("/v1/playlists").await;
    let welcome = playlists
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["name"] == "Welcome")
        .unwrap();
    assert_ne!(welcome["id"], s.playlist.as_str());
    let screens = app.get("/v1/screens").await;
    assert_eq!(screens[0]["name"], "Front door");
    assert_ne!(screens[0]["id"], s.screen.as_str());
    assert_eq!(
        count(
            &app,
            "SELECT COUNT(*) FROM screens WHERE node_id IS NOT NULL"
        )
        .await,
        0
    );
    assert_eq!(app.get("/v1/schedule").await["timezone"], "America/Chicago");

    // Nobody gets access, and no key, pairing or device comes along.
    for sql in [
        "SELECT COUNT(*) FROM space_members",
        "SELECT COUNT(*) FROM space_invites",
        "SELECT COUNT(*) FROM users WHERE subject LIKE 'u-%'",
        "SELECT COUNT(*) FROM api_keys",
        "SELECT COUNT(*) FROM nodes",
        "SELECT COUNT(*) FROM pairings",
        "SELECT COUNT(*) FROM import_objects",
    ] {
        assert_eq!(count(&app, sql).await, 0, "{sql}");
    }
    assert_eq!(keys(&app, ".stillframe/imports/"), Vec::<String>::new());

    // A screen paired onto the imported one plays the same bytes.
    let screen = screens[0]["id"].as_str().unwrap();
    let pairing = start_pairing(&app, None).await;
    app.call(
        "POST",
        "/v1/pairing/claim",
        Some(json!({ "code": pairing["code"], "replace_screen_id": screen })),
    )
    .await
    .created();
    let token = app
        .send(
            "GET",
            &format!("/v1/pairing/{}", pairing["pairing_id"].as_str().unwrap()),
            None,
            &[("x-pairing-secret", pairing["secret"].as_str().unwrap())],
            Body::empty(),
            false,
        )
        .await
        .ok()
        .json()["device_token"]
        .as_str()
        .unwrap()
        .to_string();
    let manifest = app.get_as(&token, "/v1/device/manifest").await;
    let text = manifest.to_string();
    assert!(text.contains(&sha256_hex(&s.poster)), "{text}");
    let store = app.store.lock().unwrap().clone();
    for bytes in [&s.poster, &s.video] {
        assert!(store.values().any(|v| v == bytes));
    }
    drop(s.org);
}

#[tokio::test]
async fn a_zip_made_again_loads_and_one_with_changed_bytes_says_so() {
    let s = source().await;
    let mut files = unpack(&s.zip);
    let video = files.keys().find(|k| files[*k] == s.video).unwrap().clone();
    files.get_mut(&video).unwrap()[7] ^= 1;
    files.insert(
        "data/api-keys.json".into(),
        b"[{\"token_hash\":\"x\"}]".to_vec(),
    );
    let mut settings = rows(&files, "settings");
    settings.push(json!({ "key": "server_id", "value": "stolen" }));
    settings.push(json!({ "key": "org_name", "value": "Someone Else" }));
    set_rows(&mut files, "settings", &settings);
    let app = App::with(small_parts).await;
    let before = app.state.org_name();
    let done = load(&app, &pack(&files, "My copy/")).await;
    assert_eq!(done["status"], "done", "{done}");
    assert_eq!(done["result"]["files"], 2, "{done}");
    assert_eq!(done["result"]["missing_files"].as_array().unwrap().len(), 1);
    assert_eq!(
        count(
            &app,
            "SELECT COUNT(*) FROM media WHERE missing_at IS NOT NULL"
        )
        .await,
        1
    );
    assert_eq!(keys(&app, "spaces/").len(), 2);
    assert_eq!(app.state.org_name(), before);
    assert_eq!(
        count(&app, "SELECT COUNT(*) FROM settings WHERE value = 'stolen'").await,
        0
    );
}

#[tokio::test]
async fn an_import_cut_short_carries_on_without_doubling() {
    let s = source().await;
    let app = App::with(small_parts).await;
    let id = upload(&app, &s.zip).await;
    // As a restart would: the run stops after its first file.
    app.state.shutdown.send_replace(true);
    assert!(import::run_once(&app.state).await);
    assert_eq!(
        app.get(&format!("/v1/imports/{id}")).await["status"],
        "running"
    );
    assert_eq!(count(&app, "SELECT COUNT(*) FROM media").await, 0);
    app.state.shutdown.send_replace(false);
    import::recover(&app.state).await;
    run(&app).await;
    assert_eq!(
        app.get(&format!("/v1/imports/{id}")).await["status"],
        "done"
    );
    assert_eq!(count(&app, "SELECT COUNT(*) FROM media").await, 3);
    assert_eq!(keys(&app, "spaces/").len(), 3);
    assert_eq!(count(&app, "SELECT COUNT(*) FROM import_objects").await, 0);
    // Asking again does nothing more.
    app.call("POST", &format!("/v1/imports/{id}/start"), None)
        .await
        .expect(StatusCode::CONFLICT);
}

#[tokio::test]
async fn an_upload_carries_on_and_a_cancelled_one_leaves_nothing() {
    let s = source().await;
    let app = App::with(small_parts).await;
    let body = json!({ "size_bytes": s.zip.len() });
    let made = app
        .call("POST", "/v1/imports", Some(body.clone()))
        .await
        .created()
        .json();
    let id = made["id"].as_str().unwrap().to_string();
    let part = made["part_size"].as_u64().unwrap() as usize;
    send_part(&app, &id, 1, &s.zip[..part]).await.no_content();
    send_part(&app, &id, 2, b"short")
        .await
        .expect(StatusCode::BAD_REQUEST);
    let again = app
        .call("POST", "/v1/imports", Some(body))
        .await
        .ok()
        .json();
    assert_eq!(
        (again["id"].as_str(), &again["received_parts"]),
        (Some(&*id), &json!([1]))
    );
    app.call("POST", &format!("/v1/imports/{id}/start"), None)
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY);
    app.call("DELETE", &format!("/v1/imports/{id}"), None)
        .await
        .no_content();
    run(&app).await;
    untouched(&app).await;
}

#[tokio::test]
async fn only_an_empty_organization_takes_a_copy() {
    let s = source().await;
    // The source itself has content.
    let refused = s
        .org
        .app
        .call("POST", "/v1/imports", Some(json!({ "size_bytes": 100 })))
        .await
        .expect(StatusCode::CONFLICT)
        .json();
    assert_eq!(refused["code"], "organization_not_empty");
    // Content made while the copy waits.
    let app = App::with(small_parts).await;
    let id = upload(&app, &s.zip).await;
    app.folder("main").await;
    run(&app).await;
    let failed = app.get(&format!("/v1/imports/{id}")).await;
    assert_eq!(failed["status"], "failed", "{failed}");
    assert!(failed["error"]
        .as_str()
        .unwrap()
        .contains("already has content"));
    assert_eq!(count(&app, "SELECT COUNT(*) FROM media").await, 0);
    assert_eq!(keys(&app, "spaces/"), Vec::<String>::new());
}

#[tokio::test]
async fn only_an_admin_signed_in_as_themselves_imports() {
    let s = source().await;
    let org = &s.org;
    let editor = org.idp.token("u-lobby", &["editors"]);
    for (method, uri) in [("GET", "/v1/imports"), ("DELETE", "/v1/imports/x")] {
        org.app
            .call_as(&editor, method, uri, None)
            .await
            .expect(StatusCode::FORBIDDEN);
    }
    let key = org
        .app
        .call(
            "POST",
            "/v1/api-keys",
            Some(json!({ "name": "other", "role": "admin" })),
        )
        .await
        .created()
        .json()["token"]
        .as_str()
        .unwrap()
        .to_string();
    org.app
        .call_as(
            &key,
            "POST",
            "/v1/imports",
            Some(json!({ "size_bytes": 100 })),
        )
        .await
        .expect(StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn a_copy_larger_than_the_storage_is_refused() {
    let s = source().await;
    let app = App::with(|c| {
        small_parts(c);
        c.max_storage_bytes = Some(1000);
    })
    .await;
    let done = load(&app, &s.zip).await;
    assert_eq!(done["status"], "failed", "{done}");
    assert!(
        done["error"].as_str().unwrap().contains("has room for"),
        "{done}"
    );
    untouched(&app).await;
    let big = app
        .call(
            "POST",
            "/v1/imports",
            Some(json!({ "size_bytes": 10u64 << 30 })),
        )
        .await
        .expect(StatusCode::INSUFFICIENT_STORAGE)
        .json();
    assert_eq!(big["code"], "insufficient_storage");
}

/// Replaces every `from` with `to`, which is as long.
fn patch(zip: &mut [u8], from: &[u8], to: &[u8]) {
    assert_eq!(from.len(), to.len());
    let mut found = 0;
    for i in 0..=zip.len() - from.len() {
        if &zip[i..i + from.len()] == from {
            zip[i..i + from.len()].copy_from_slice(to);
            found += 1;
        }
    }
    assert!(found > 0);
}

/// Sets the sizes and mode the central directory gives for `name`.
fn lie(zip: &mut [u8], name: &str, size: Option<u32>, mode: Option<u32>) {
    let at = (0..zip.len() - 46)
        .find(|&i| {
            zip[i..i + 4] == [0x50, 0x4b, 1, 2] && zip[i + 46..].starts_with(name.as_bytes())
        })
        .unwrap();
    if let Some(size) = size {
        zip[at + 24..at + 28].copy_from_slice(&size.to_le_bytes());
    }
    if let Some(mode) = mode {
        zip[at + 5] = 3;
        zip[at + 38..at + 42].copy_from_slice(&(mode << 16).to_le_bytes());
    }
}

#[tokio::test]
async fn a_hostile_zip_adds_nothing() {
    let s = source().await;
    let good = unpack(&s.zip);
    let with = |change: &dyn Fn(&mut Files)| {
        let mut files = good.clone();
        change(&mut files);
        pack(&files, "")
    };
    let row = |file: &'static str, key: &'static str, value: Value| {
        with(&move |f| {
            let mut r = rows(f, file);
            r[0][key] = value.clone();
            set_rows(f, file, &r);
        })
    };
    let mut cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "not a zip",
            b"just some text, long enough to look at".to_vec(),
        ),
        (
            "slip",
            with(&|f| {
                f.insert("../outside".into(), b"x".to_vec());
            }),
        ),
        (
            "absolute",
            with(&|f| {
                f.insert("/etc/passwd".into(), b"x".to_vec());
            }),
        ),
        (
            "backslash",
            with(&|f| {
                f.insert("data\\..\\x".into(), b"x".to_vec());
            }),
        ),
        (
            "no manifest",
            with(&|f| {
                f.remove("export.json");
            }),
        ),
        (
            "newer",
            with(&|f| {
                f.insert("export.json".into(), b"{\"format\":99}".to_vec());
            }),
        ),
        (
            "no media in it",
            with(&|f| {
                f.insert(
                    "export.json".into(),
                    b"{\"format\":2,\"include_media\":false}".to_vec(),
                );
            }),
        ),
        (
            "not json",
            with(&|f| {
                f.insert("data/playlists.json".into(), b"[{".to_vec());
            }),
        ),
        (
            "deep json",
            with(&|f| {
                let deep = format!("[{{\"id\":{}{}}}]", "[".repeat(60), "]".repeat(60));
                f.insert("data/templates.json".into(), deep.into_bytes());
            }),
        ),
        (
            "a file name with a path",
            row("media", "name", json!("../../x")),
        ),
        (
            "a bad checksum",
            row("media", "sha256", json!("../../../x")),
        ),
        (
            "an unknown space",
            row("media", "space_id", json!("nowhere")),
        ),
        ("a bad kind", row("media", "kind", json!("program"))),
        (
            "a huge name",
            row("screens", "name", json!("x".repeat(5000))),
        ),
        ("a bad time", row("schedules", "start_time", json!("25:99"))),
        ("a bad volume", row("soundtracks", "volume", json!(7.0))),
        (
            "an id twice",
            with(&|f| {
                let mut r = rows(f, "media");
                r.push(r[0].clone());
                set_rows(f, "media", &r);
            }),
        ),
        (
            "two files of one name",
            with(&|f| {
                let mut r = rows(f, "media-folders");
                let mut copy = r[0].clone();
                copy["id"] = json!("another");
                r.push(copy);
                set_rows(f, "media-folders", &r);
            }),
        ),
        (
            "a folder in itself",
            with(&|f| {
                let mut r = rows(f, "media-folders");
                r[0]["parent_id"] = r[0]["id"].clone();
                set_rows(f, "media-folders", &r);
            }),
        ),
    ];
    let mut link = pack(&good, "");
    lie(&mut link, "README.txt", None, Some(0o120_777));
    cases.push(("a link", link));
    let mut bomb = pack(&good, "");
    lie(&mut bomb, "data/playlists.json", Some(10), None);
    cases.push(("more than it says", bomb));
    let mut twice = with(&|f| {
        f.insert("twin-a".into(), b"x".to_vec());
        f.insert("twin-b".into(), b"y".to_vec());
    });
    patch(&mut twice, b"twin-b", b"twin-a");
    cases.push(("one name twice", twice));

    for (what, zip) in cases {
        let app = App::with(small_parts).await;
        let done = load(&app, &zip).await;
        assert_eq!(done["status"], "failed", "{what}: {done}");
        let error = done["error"].as_str().unwrap();
        println!("{what}: {error}");
        assert!(!error.contains("storage couldn't"), "{what}: {error}");
        untouched(&app).await;
    }
}

/// The profile rows as a server from before "Keep original" wrote them.
fn old_profiles(rows: &[Value], default: &str) -> Vec<Value> {
    rows.iter()
        .filter(|p| p["id"] != "keep-original")
        .map(|p| {
            let mut p = p.clone();
            p.as_object_mut().unwrap().remove("keep_original");
            p["name"] = match p["id"].as_str() {
                Some("standard-1080p") => json!("Standard (1080p)"),
                _ => json!("High (4K)"),
            };
            p["is_default"] = json!(i64::from(p["id"] == default));
            if p["id"] != default || default == "standard-1080p" {
                p["updated_at"] = p["created_at"].clone();
            }
            p
        })
        .collect()
}

#[tokio::test]
async fn an_older_copy_keeps_only_a_profile_someone_chose() {
    let s = source().await;
    let files = unpack(&s.zip);
    for (default, expected) in [("standard-1080p", "Keep original"), ("high-4k", "4K")] {
        let mut files = files.clone();
        let profiles = old_profiles(&rows(&files, "quality-profiles"), default);
        set_rows(&mut files, "quality-profiles", &profiles);
        let app = App::with(small_parts).await;
        let done = load(&app, &pack(&files, "")).await;
        assert_eq!(done["status"], "done", "{done}");
        let list = app.get("/v1/quality-profiles").await;
        let list = list.as_array().unwrap();
        assert_eq!(list.len(), 3, "{list:?}");
        assert_eq!(list[0]["name"], expected, "{list:?}");
    }
}

#[tokio::test]
async fn people_and_screen_ids_come_across_for_inviting_and_moving() {
    let s = source().await;
    let app = App::with(small_parts).await;
    let done = load(&app, &s.zip).await;
    assert_eq!(done["status"], "done", "{done}");
    let people = app.get("/v1/imported/people").await;
    let people = people["people"].as_array().unwrap();
    let by = |email: &str| {
        people
            .iter()
            .find(|p| p["email"] == email)
            .unwrap_or_else(|| panic!("{email} in {people:?}"))
    };
    let boss = by("boss@example.org");
    assert_eq!(boss["org_role"], "admin", "{boss}");
    assert_eq!(boss["name"], "Pat Admin");
    assert_eq!(boss["spaces"][0]["role"], "editor");
    assert_eq!(by("new@example.org")["spaces"][0]["role"], "operator");
    assert_eq!(by("new@example.org")["org_role"], Value::Null);
    assert_eq!(by("lobby@example.org")["org_role"], Value::Null);
    assert_eq!(done["result"]["people"], people.len());
    // Nothing is granted by importing.
    assert_eq!(count(&app, "SELECT COUNT(*) FROM space_invites").await, 0);
    assert_eq!(count(&app, "SELECT COUNT(*) FROM space_members").await, 0);
    let screens = app.get("/v1/imported/screens").await;
    assert_eq!(screens["screens"][0]["source_id"], s.screen);
    assert_eq!(screens["screens"][0]["has_device"], false);
    assert_ne!(screens["screens"][0]["screen_id"], s.screen);
}

#[tokio::test]
async fn a_first_import_may_go_over_the_storage_and_uploads_then_pause() {
    let s = source().await;
    let app = App::with(|c| {
        small_parts(c);
        c.max_storage_bytes = Some(1000);
        c.import_max_bytes = Some(50_000_000);
    })
    .await;
    let done = load(&app, &s.zip).await;
    assert_eq!(done["status"], "done", "{done}");
    let settings = app.get("/v1/settings").await;
    assert_eq!(settings["storage"]["limit_bytes"], 1000);
    assert!(settings["storage"]["used_bytes"].as_i64().unwrap() > 1000);
    let refused = app
        .call(
            "POST",
            "/v1/blobs/uploads",
            Some(json!({ "sha256": "a".repeat(64), "size": 10 })),
        )
        .await;
    assert_eq!(
        refused.status,
        StatusCode::INSUFFICIENT_STORAGE,
        "{:?}",
        refused.body
    );
}
