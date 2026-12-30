//! Upgrading older databases.

mod common;
use common::*;

#[tokio::test]
async fn the_spaces_migration_keeps_screens_and_drops_content() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = || {
        let mut c = Config::defaults(dir.path().to_path_buf());
        c.bonjour = false;
        c
    };
    let db = database_at(dir.path(), 21).await;
    for sql in [
        "INSERT INTO teams (id, name, created_at) VALUES ('t', 'T', 'now')",
        "INSERT INTO media_folders (id, library_id, name, created_at) VALUES ('k', 'managed', 'Kept', 'now')",
        "INSERT INTO media (id, library_id, folder_id, name, path, kind, sha256, mime, size, created_at) VALUES ('n', 'managed', 'k', 'b', 'Kept/b', 'image', 'y', 'image/png', 1, 'now')",
        "INSERT INTO playlists (id, home_team_id, name, items, beds, version, loop, defaults, updated_at) VALUES ('p', 't', 'P', '[]', '[]', 1, 1, '{}', 'now')",
        "INSERT INTO playlist_media (playlist_id, media_id) VALUES ('p', 'n')",
        "INSERT INTO nodes (id, name, token_hash, created_at) VALUES ('node', 'N', 'hash', 'now')",
        "INSERT INTO screens (id, name, fallback_playlist_id, node_id, override_set, override_team_id, created_at) VALUES ('s', 'Hall', 'p', 'node', 1, 't', 'now')",
        "INSERT INTO schedule_entries (id, team_id, playlist_id, kind, created_at, updated_at) VALUES ('e', 't', 'p', 'once', 'now', 'now')",
        "INSERT INTO floor_plans (id, name, image_sha256, position, created_at) VALUES ('f', 'Ground', 'abc', 0, 'now')",
        "INSERT INTO api_keys (id, name, token_hash, role, created_by, created_at) VALUES ('key', 'k', 'h', 'editor', 'u', 'now')",
        "INSERT INTO settings (key, value) VALUES ('org_image', 'abc')",
    ] {
        sqlx::query(sql)
            .execute(&db)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    db.close().await;
    let db = build_state(cfg()).await.unwrap().db.clone();
    let column = |sql: &'static str| {
        let db = db.clone();
        async move {
            sqlx::query_scalar::<_, String>(sql)
                .fetch_all(&db)
                .await
                .unwrap()
        }
    };
    assert_eq!(column("SELECT name FROM spaces").await, ["Main"]);
    assert_eq!(column("SELECT id FROM screens").await, ["s"]);
    assert_eq!(column("SELECT id FROM nodes").await, ["node"]);
    assert_eq!(
        column("SELECT kind FROM notices").await,
        ["spaceless_screen"]
    );
    for empty in [
        "SELECT id FROM media",
        "SELECT id FROM playlists",
        "SELECT id FROM media_folders",
        "SELECT id FROM schedule_entries",
        "SELECT id FROM api_keys",
        "SELECT value FROM settings WHERE key = 'org_image'",
        "SELECT id FROM screens WHERE fallback_playlist_id IS NOT NULL OR override_set",
        "SELECT id FROM floor_plans WHERE image_sha256 IS NOT NULL",
        "SELECT name FROM sqlite_master WHERE name IN ('teams', 'libraries', 'content_groups', 'playlist_teams')",
    ] {
        assert!(column(empty).await.is_empty(), "{empty}");
    }
    assert!(column("SELECT 'bad' FROM pragma_foreign_key_check")
        .await
        .is_empty());
}

#[tokio::test]
async fn the_groups_migration_keeps_schedules() {
    let dir = tempfile::tempdir().unwrap();
    let db = database_at(dir.path(), 22).await;
    for sql in [
        "INSERT INTO screens (id, name, created_at) VALUES ('s', 'Hall', 'now')",
        "INSERT INTO playlists (id, space_id, name, items, beds, version, loop, defaults, updated_at) VALUES ('p', 'main', 'P', '[]', '[]', 1, 1, '{}', 'now')",
        "INSERT INTO schedule_entries (id, playlist_id, screen_ids, kind, created_at, updated_at) VALUES ('e', 'p', '[\"s\"]', 'weekly', 'now', 'now')",
    ] {
        sqlx::query(sql).execute(&db).await.unwrap();
    }
    db.close().await;
    let mut c = Config::defaults(dir.path().to_path_buf());
    c.bonjour = false;
    let db = build_state(c).await.unwrap().db.clone();
    let row: (String, String, String) =
        sqlx::query_as("SELECT screen_ids, group_ids, skip_screen_ids FROM schedule_entries")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(row, ("[\"s\"]".into(), "[]".into(), "[]".into()));
}

#[tokio::test]
async fn the_unified_folders_migration_merges_playlist_folders_into_media_folders() {
    let dir = tempfile::tempdir().unwrap();
    let db = database_at(dir.path(), 29).await;
    for sql in [
        "INSERT INTO spaces (id, name, everyone, oidc_bindings, position, created_at) VALUES ('b', 'B', 0, '[]', 1, 'now')",
        // Media folders in space main
        "INSERT INTO media_folders (id, space_id, parent_id, name, created_at) VALUES ('mroot', 'main', NULL, 'Root', 'now')",
        "INSERT INTO media_folders (id, space_id, parent_id, name, created_at) VALUES ('mchild', 'main', 'mroot', 'Child', 'now')",
        "INSERT INTO media_folders (id, space_id, parent_id, name, created_at) VALUES ('monly', 'main', NULL, 'MediaOnly', 'now')",
        // Media folder in space b with same path name as main
        "INSERT INTO media_folders (id, space_id, parent_id, name, created_at) VALUES ('mbroot', 'b', NULL, 'Root', 'now')",
        // Playlist folders: same path as media (differing case/whitespace) -> merge
        "INSERT INTO playlist_folders (id, space_id, parent_id, name, position, created_at) VALUES ('proot', 'main', NULL, ' root ', 7, 'now')",
        "INSERT INTO playlist_folders (id, space_id, parent_id, name, position, created_at) VALUES ('pchild', 'main', 'proot', 'CHILD', 3, 'now')",
        // Playlist-only nested chain: parent no match, child no match
        "INSERT INTO playlist_folders (id, space_id, parent_id, name, position, created_at) VALUES ('ponly', 'main', NULL, 'PlayOnly', 2, 'now')",
        "INSERT INTO playlist_folders (id, space_id, parent_id, name, position, created_at) VALUES ('ponly_child', 'main', 'ponly', 'Inner', 1, 'now')",
        // Parent matches a media folder; child is playlist-only.
        "INSERT INTO playlist_folders (id, space_id, parent_id, name, position, created_at) VALUES ('pchild2', 'main', 'proot', 'NewKid', 5, 'now')",
        // Same path in space b must not merge with main
        "INSERT INTO playlist_folders (id, space_id, parent_id, name, position, created_at) VALUES ('pbroot', 'b', NULL, 'Root', 1, 'now')",
        // Playlists pointing at playlist folders (some merged, some only-playlist)
        "INSERT INTO playlists (id, space_id, folder_id, name, version, loop, defaults, items, beds, updated_at) VALUES ('pl1', 'main', 'proot', 'P1', 1, 1, '{}', '[]', '[]', 'now')",
        "INSERT INTO playlists (id, space_id, folder_id, name, version, loop, defaults, items, beds, updated_at) VALUES ('pl2', 'main', 'pchild', 'P2', 1, 1, '{}', '[]', '[]', 'now')",
        "INSERT INTO playlists (id, space_id, folder_id, name, version, loop, defaults, items, beds, updated_at) VALUES ('pl3', 'main', 'ponly_child', 'P3', 1, 1, '{}', '[]', '[]', 'now')",
        "INSERT INTO playlists (id, space_id, folder_id, name, version, loop, defaults, items, beds, updated_at) VALUES ('plb', 'b', 'pbroot', 'PB', 1, 1, '{}', '[]', '[]', 'now')",
        // playlist_media must remain intact
        "INSERT INTO media (id, space_id, folder_id, name, path, object_key, kind, sha256, mime, size, created_at) VALUES ('med1', 'main', 'mroot', 'a.png', 'Root/a.png', 'k1', 'image', 's1', 'image/png', 1, 'now')",
        "INSERT INTO playlist_media (playlist_id, media_id) VALUES ('pl1', 'med1')",
    ] {
        sqlx::query(sql).execute(&db).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    db.close().await;
    let mut c = Config::defaults(dir.path().to_path_buf());
    c.bonjour = false;
    let db = build_state(c).await.unwrap().db.clone();

    // playlist_folders table is gone.
    let gone: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type='table' AND name='playlist_folders'",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert!(gone.is_empty());

    // Media-only folder stayed.
    let (name,): (String,) = sqlx::query_as("SELECT name FROM media_folders WHERE id='monly'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(name, "MediaOnly");

    // Playlist-only root was inserted into media_folders keeping its id/position.
    let row: (String, Option<String>, i64) =
        sqlx::query_as("SELECT name, parent_id, position FROM media_folders WHERE id='ponly'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(row, ("PlayOnly".to_string(), None, 2));

    // Playlist-only child kept id and its parent mapped to itself (also inserted).
    let row: (String, Option<String>, i64) = sqlx::query_as(
        "SELECT name, parent_id, position FROM media_folders WHERE id='ponly_child'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(row, ("Inner".to_string(), Some("ponly".to_string()), 1));

    // Merged root: playlist folder mapped to existing media folder (differing case/whitespace).
    // The merged playlist folder id should NOT exist as a separate row; media folder keeps its id.
    let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM media_folders WHERE id='proot'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(count.0, 0);
    let (name,): (String,) = sqlx::query_as("SELECT name FROM media_folders WHERE id='mroot'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(name, "Root");

    // Merged child (case difference) mapped to existing media child.
    let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM media_folders WHERE id='pchild'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(count.0, 0);

    // Playlist-only child under a matched parent got inserted with mapped parent.
    let row: (String, Option<String>) =
        sqlx::query_as("SELECT name, parent_id FROM media_folders WHERE id='pchild2'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(row, ("NewKid".to_string(), Some("mroot".to_string())));

    // Same path in different spaces: not merged. space b got its own row.
    let row: (String, String) =
        sqlx::query_as("SELECT id, space_id FROM media_folders WHERE id='mbroot'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(row, ("mbroot".to_string(), "b".to_string()));
    // playlist folder pbroot in space b had same path "Root" but different space -> merged into mbroot
    let count: (i64,) = sqlx::query_as("SELECT COUNT(*) FROM media_folders WHERE id='pbroot'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(count.0, 0);

    // Playlists now reference surviving folder ids.
    let f: (Option<String>,) = sqlx::query_as("SELECT folder_id FROM playlists WHERE id='pl1'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(f.0.as_deref(), Some("mroot")); // proot merged into mroot
    let f: (Option<String>,) = sqlx::query_as("SELECT folder_id FROM playlists WHERE id='pl2'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(f.0.as_deref(), Some("mchild")); // pchild merged into mchild
    let f: (Option<String>,) = sqlx::query_as("SELECT folder_id FROM playlists WHERE id='pl3'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(f.0.as_deref(), Some("ponly_child")); // kept
    let f: (Option<String>,) = sqlx::query_as("SELECT folder_id FROM playlists WHERE id='plb'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(f.0.as_deref(), Some("mbroot")); // pbroot merged into mbroot in space b

    // playlist_media untouched.
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT playlist_id, media_id FROM playlist_media ORDER BY playlist_id")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(rows, vec![("pl1".to_string(), "med1".to_string())]);

    // Unique index respected (no duplicates for same space/parent/name).
    let bad: Vec<String> = sqlx::query_scalar(
        "SELECT space_id || ':' || COALESCE(parent_id,'') || ':' || lower(name)
         FROM media_folders GROUP BY space_id, COALESCE(parent_id,''), lower(name) HAVING COUNT(*) > 1",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert!(bad.is_empty(), "duplicates: {bad:?}");

    // FK integrity holds.
    let fk: Vec<String> = sqlx::query_scalar("SELECT 'bad' FROM pragma_foreign_key_check")
        .fetch_all(&db)
        .await
        .unwrap();
    assert!(fk.is_empty());

    // playlists.folder_id now references media_folders.
    let sql: String =
        sqlx::query_scalar("SELECT sql FROM sqlite_master WHERE type='table' AND name='playlists'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert!(sql.contains("REFERENCES media_folders"), "{sql}");
    assert!(!sql.contains("playlist_folders"), "{sql}");
}

/// Database as server left it at schema `version`.
async fn database_at(dir: &std::path::Path, version: usize) -> sqlx::SqlitePool {
    let db = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new()
            .filename(dir.join("db.sqlite"))
            .create_if_missing(true),
    )
    .await
    .unwrap();
    let mut files: Vec<_> =
        std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/migrations/legacy"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
    files.sort();
    for file in files.iter().take(version) {
        let sql = std::fs::read_to_string(file).unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&db)
            .await
            .unwrap_or_else(|e| panic!("{file:?}: {e}"));
    }
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "PRAGMA user_version = {version}"
    )))
    .execute(&db)
    .await
    .unwrap();
    db
}

#[tokio::test]
async fn the_server_refuses_a_newer_database_and_snapshots_before_migrating() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let cfg = || {
        let mut c = Config::defaults(dir.path().to_path_buf());
        c.bonjour = false;
        c
    };
    let db = database_at(dir.path(), 10).await;
    db.close().await;
    let again = build_state(cfg()).await.unwrap();
    let snaps: Vec<_> = std::fs::read_dir(dir.path().join("backups"))
        .unwrap()
        .map(|e| e.unwrap())
        .collect();
    assert_eq!(snaps.len(), 1);
    let mode = std::fs::metadata(dir.path().join("db.sqlite"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "the database is owner-only");
    assert!(snaps[0]
        .file_name()
        .to_string_lossy()
        .starts_with("pre-migrate-v10-to-v58-"));
    assert_eq!(
        snaps[0].metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
    let v: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(&again.db)
        .await
        .unwrap();
    assert_eq!(v, 58);

    // Newer database refused. Left alone.
    sqlx::query("PRAGMA user_version = 99")
        .execute(&again.db)
        .await
        .unwrap();
    again.db.close().await;
    drop(again);
    let err = build_state(cfg())
        .await
        .err()
        .expect("must refuse")
        .to_string();
    assert!(err.contains("newer server"), "{err}");
}

/// id, name, max_long_edge, video_bitrate_bps, codec, reencode_within_limits, is_default
type ProfileRow = (String, String, Option<i64>, i64, String, i64, i64);

#[tokio::test]
async fn migrating_keeps_rows_and_seeds_quality_profiles() {
    let dir = tempfile::tempdir().unwrap();
    let db = database_at(dir.path(), 30).await;
    sqlx::query(
        "INSERT INTO spaces (id, name, everyone, oidc_bindings, position, created_at) VALUES ('s1', 'S1', 0, '[]', 1, 'now')",
    )
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO media_folders (id, space_id, parent_id, name, position, created_at)
         VALUES ('f1', 's1', NULL, 'F', 0, 'now')",
    )
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO media (id, space_id, folder_id, name, path, object_key, kind, sha256, mime, size, created_at)
         VALUES ('m1', 's1', 'f1', 'a.mov', 'F/a.mov', 'k1', 'video', 'aa', 'video/mp4', 1, 'now')",
    )
    .execute(&db)
    .await
    .unwrap();
    db.close().await;
    let mut c = Config::defaults(dir.path().to_path_buf());
    c.bonjour = false;
    let db = build_state(c).await.unwrap().db.clone();

    let rows: Vec<ProfileRow> = sqlx::query_as(
        "SELECT id, name, max_long_edge, video_bitrate_bps, codec, reencode_within_limits, is_default
         FROM quality_profiles ORDER BY id",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows[0],
        (
            "high-4k".to_string(),
            "4K".to_string(),
            Some(3840),
            40_000_000,
            "hevc".to_string(),
            0,
            0
        )
    );
    assert_eq!(
        rows[1],
        (
            "keep-original".to_string(),
            "Keep original".to_string(),
            None,
            80_000_000,
            "hevc".to_string(),
            0,
            1
        )
    );
    assert_eq!(
        rows[2],
        (
            "standard-1080p".to_string(),
            "1080p (save storage)".to_string(),
            Some(1920),
            12_000_000,
            "hevc".to_string(),
            0,
            0
        )
    );
    let qp: Option<Option<String>> =
        sqlx::query_scalar("SELECT quality_profile_id FROM spaces WHERE id='s1'")
            .fetch_optional(&db)
            .await
            .unwrap();
    assert_eq!(qp, Some(None));

    // Existing media gains a writable source fingerprint.
    let (fp,): (Option<String>,) =
        sqlx::query_as("SELECT source_fingerprint FROM media WHERE id = 'm1'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(fp, None);

    // column is writable
    let fpv = "f".repeat(64);
    sqlx::query("UPDATE media SET source_fingerprint = ? WHERE id = 'm1'")
        .bind(&fpv)
        .execute(&db)
        .await
        .unwrap();
    let (got,): (Option<String>,) =
        sqlx::query_as("SELECT source_fingerprint FROM media WHERE id = 'm1'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(got.as_deref(), Some(fpv.as_str()));
}

#[tokio::test]
async fn beds_migration_converts_to_soundtracks_and_cues() {
    let dir = tempfile::tempdir().unwrap();
    let db = database_at(dir.path(), 34).await;
    let items4 = serde_json::json!([
        { "id": "i1", "kind": "image", "media_id": "img1", "label": "one" },
        { "id": "i2", "kind": "image", "media_id": "img2" },
        { "id": "i3", "kind": "image", "media_id": "img1" },
        { "id": "i4", "kind": "image", "media_id": "img2", "label": "four" }
    ]);
    let beds_p1 = serde_json::json!([
        { "label": "Intro", "start_item_id": "i1", "end_item_id": "i2", "tracks": ["aud1"], "shuffle": true, "volume": 0.5, "duck_volume": 0.1, "fade_ms": 500 },
        { "start_item_id": "i3", "end_item_id": "i3", "tracks": ["aud1"] }
    ]);
    let items2 = serde_json::json!([
        { "id": "j1", "kind": "image", "media_id": "img1" },
        { "id": "j2", "kind": "image", "media_id": "img2" }
    ]);
    let beds_p2 = serde_json::json!([
        { "label": "Full", "start_item_id": "j1", "end_item_id": "j2", "tracks": ["aud1"] }
    ]);
    let items_plain = serde_json::json!([
        { "id": "k1", "kind": "image", "media_id": "img1" }
    ]);
    for sql in [
        "INSERT INTO spaces (id, name, everyone, oidc_bindings, position, created_at) VALUES ('sp', 'S', 0, '[]', 0, 'now')",
        "INSERT INTO media_folders (id, space_id, parent_id, name, created_at) VALUES ('fold', 'sp', NULL, 'F', 'now')",
        "INSERT INTO media (id, space_id, folder_id, name, path, object_key, kind, sha256, mime, size, created_at) VALUES ('aud1', 'sp', 'fold', 'a.mp3', 'F/a.mp3', 'o1', 'audio', 's1', 'audio/mpeg', 1, 'now')",
        "INSERT INTO media (id, space_id, folder_id, name, path, object_key, kind, sha256, mime, size, created_at) VALUES ('img1', 'sp', 'fold', '1.png', 'F/1.png', 'o2', 'image', 's2', 'image/png', 1, 'now')",
        "INSERT INTO media (id, space_id, folder_id, name, path, object_key, kind, sha256, mime, size, created_at) VALUES ('img2', 'sp', 'fold', '2.png', 'F/2.png', 'o3', 'image', 's3', 'image/png', 1, 'now')",
    ] {
        sqlx::query(sql).execute(&db).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    sqlx::query(
        "INSERT INTO playlists (id, space_id, folder_id, name, version, loop, defaults, items, beds, updated_at, updated_by, soundtrack)
         VALUES ('p1', 'sp', 'fold', 'Show', 3, 1, '{}', ?, ?, 'then', 'u1', NULL)",
    )
    .bind(items4.to_string())
    .bind(beds_p1.to_string())
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO playlists (id, space_id, folder_id, name, version, loop, defaults, items, beds, updated_at, updated_by, soundtrack)
         VALUES ('p2', 'sp', 'fold', 'Edge', 1, 0, '{}', ?, ?, 't2', NULL, NULL)",
    )
    .bind(items2.to_string())
    .bind(beds_p2.to_string())
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO playlists (id, space_id, folder_id, name, version, loop, defaults, items, beds, updated_at, updated_by, soundtrack)
         VALUES ('p3', 'sp', 'fold', 'Plain', 2, 1, '{\"x\":1}', ?, '[]', 't3', 'u3', NULL)",
    )
    .bind(items_plain.to_string())
    .execute(&db)
    .await
    .unwrap();
    db.close().await;

    let mut c = Config::defaults(dir.path().to_path_buf());
    c.bonjour = false;
    let db = build_state(c).await.unwrap().db.clone();

    type SoundtrackRowTuple = (
        String,
        String,
        String,
        Option<String>,
        i64,
        i64,
        f64,
        f64,
        i64,
        String,
        String,
        Option<String>,
    );
    let sts: Vec<SoundtrackRowTuple> =
        sqlx::query_as("SELECT id, space_id, name, folder_id, version, shuffle, volume, duck_volume, fade_ms, tracks, updated_at, updated_by FROM soundtracks ORDER BY name")
            .fetch_all(&db).await.unwrap();
    assert_eq!(sts.len(), 3);
    assert_eq!(sts[0].1, "sp");
    assert_eq!(sts[0].2, "Full");
    assert_eq!(sts[0].3.as_deref(), Some("fold"));
    assert_eq!(sts[0].4, 1);
    assert_eq!(sts[0].5, 0);
    assert!((sts[0].6 - 0.8).abs() < 1e-6);
    assert!((sts[0].7 - 0.2).abs() < 1e-6);
    assert_eq!(sts[0].8, 1500);
    assert_eq!(sts[0].9, "[\"aud1\"]");
    assert_eq!(sts[0].10, "t2");
    assert_eq!(sts[1].2, "Intro");
    assert_eq!(sts[1].5, 1);
    assert!((sts[1].6 - 0.5).abs() < 1e-6);
    assert!((sts[1].7 - 0.1).abs() < 1e-6);
    assert_eq!(sts[1].8, 500);
    assert_eq!(sts[1].9, "[\"aud1\"]");
    assert_eq!(sts[1].10, "then");
    assert_eq!(sts[1].11.as_deref(), Some("u1"));
    assert_eq!(sts[2].2, "Show music");
    assert_eq!(sts[2].5, 0);
    assert!((sts[2].6 - 0.8).abs() < 1e-6);
    assert_eq!(sts[2].9, "[\"aud1\"]");

    let id_full = &sts[0].0;
    let id_intro = &sts[1].0;
    let id_music = &sts[2].0;
    for id in [id_full, id_intro, id_music] {
        assert_eq!(id.len(), 36);
        assert_eq!(id.chars().nth(14), Some('4'));
        assert!(id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'));
    }

    let sm: Vec<(String, String)> = sqlx::query_as(
        "SELECT soundtrack_id, media_id FROM soundtrack_media ORDER BY soundtrack_id, media_id",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert!(sm.contains(&(id_full.clone(), "aud1".into())));
    assert!(sm.contains(&(id_intro.clone(), "aud1".into())));
    assert!(sm.contains(&(id_music.clone(), "aud1".into())));

    let p1: (String, Option<String>) =
        sqlx::query_as("SELECT items, soundtrack FROM playlists WHERE id = 'p1'")
            .fetch_one(&db)
            .await
            .unwrap();
    let p1_items: Vec<serde_json::Value> = serde_json::from_str(&p1.0).unwrap();
    let orig4 = items4.as_array().unwrap();
    assert_eq!(p1_items.len(), 4);
    assert_eq!(p1_items[0]["id"], "i1");
    assert_eq!(p1_items[0]["kind"], "image");
    assert_eq!(p1_items[0]["media_id"], "img1");
    assert_eq!(p1_items[0]["label"], "one");
    assert_eq!(
        p1_items[0]["soundtrack"],
        serde_json::json!({"mode":"set","soundtrack_id": id_intro})
    );
    assert_eq!(p1_items[1], orig4[1]);
    assert_eq!(p1_items[2]["id"], "i3");
    assert_eq!(p1_items[2]["kind"], "image");
    assert_eq!(p1_items[2]["media_id"], "img1");
    assert_eq!(
        p1_items[2]["soundtrack"],
        serde_json::json!({"mode":"set","soundtrack_id": id_music})
    );
    assert_eq!(p1_items[3]["id"], "i4");
    assert_eq!(p1_items[3]["label"], "four");
    assert_eq!(p1_items[3]["kind"], "image");
    assert_eq!(p1_items[3]["media_id"], "img2");
    assert_eq!(p1_items[3]["soundtrack"], serde_json::json!({"mode":"off"}));
    let p1_st: serde_json::Value = serde_json::from_str(p1.1.as_deref().unwrap()).unwrap();
    assert_eq!(
        p1_st,
        serde_json::json!({"mode":"set","soundtrack_id": id_intro})
    );

    let p2: (String, Option<String>) =
        sqlx::query_as("SELECT items, soundtrack FROM playlists WHERE id = 'p2'")
            .fetch_one(&db)
            .await
            .unwrap();
    let p2_items: Vec<serde_json::Value> = serde_json::from_str(&p2.0).unwrap();
    let orig2 = items2.as_array().unwrap();
    assert_eq!(p2_items[0]["id"], "j1");
    assert_eq!(
        p2_items[0]["soundtrack"],
        serde_json::json!({"mode":"set","soundtrack_id": id_full})
    );
    assert_eq!(p2_items[1], orig2[1]);
    let p2_st: serde_json::Value = serde_json::from_str(p2.1.as_deref().unwrap()).unwrap();
    assert_eq!(
        p2_st,
        serde_json::json!({"mode":"set","soundtrack_id": id_full})
    );

    let refs: Vec<(String, String)> = sqlx::query_as(
        "SELECT playlist_id, soundtrack_id FROM playlist_soundtracks ORDER BY playlist_id, soundtrack_id",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    assert!(refs.contains(&("p1".into(), id_intro.clone())));
    assert!(refs.contains(&("p1".into(), id_music.clone())));
    assert!(refs.contains(&("p2".into(), id_full.clone())));
    assert!(!refs.iter().any(|(p, _)| p == "p3"));

    let p3: (String, Option<String>, String, Option<String>, i64) = sqlx::query_as(
        "SELECT items, soundtrack, defaults, updated_by, version FROM playlists WHERE id = 'p3'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&p3.0).unwrap(),
        items_plain
    );
    assert_eq!(p3.1, None);
    assert_eq!(p3.2, "{\"x\":1}");
    assert_eq!(p3.3.as_deref(), Some("u3"));
    assert_eq!(p3.4, 2);

    let cols: Vec<String> = sqlx::query_scalar("SELECT name FROM pragma_table_info('playlists')")
        .fetch_all(&db)
        .await
        .unwrap();
    assert!(!cols.iter().any(|c| c == "beds"));

    let fk: Vec<String> = sqlx::query_scalar("SELECT 'bad' FROM pragma_foreign_key_check")
        .fetch_all(&db)
        .await
        .unwrap();
    assert!(fk.is_empty());
}

#[tokio::test]
async fn migration_37_marks_existing_multipart_sized_files_unverified() {
    let dir = tempfile::tempdir().unwrap();
    let db = database_at(dir.path(), 36).await;
    for sql in [
        "INSERT INTO spaces (id, name, everyone, oidc_bindings, position, created_at) VALUES ('sp', 'S', 0, '[]', 0, 'now')",
        "INSERT INTO media_folders (id, space_id, parent_id, name, created_at) VALUES ('f', 'sp', NULL, 'F', 'now')",
        "INSERT INTO media (id, space_id, folder_id, name, path, object_key, kind, sha256, mime, size, created_at) VALUES ('small', 'sp', 'f', 's.png', 'F/s.png', 'o1', 'image', 'a', 'image/png', 5242880, 'now')",
        "INSERT INTO media (id, space_id, folder_id, name, path, object_key, kind, sha256, mime, size, created_at) VALUES ('big', 'sp', 'f', 'b.mov', 'F/b.mov', 'o2', 'video', 'b', 'video/quicktime', 5242881, 'now')",
    ] {
        sqlx::query(sql).execute(&db).await.unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    db.close().await;
    let mut cfg = Config::defaults(dir.path().to_path_buf());
    cfg.bonjour = false;
    let db = build_state(cfg).await.unwrap().db.clone();
    let rows: Vec<(String, bool)> =
        sqlx::query_as("SELECT id, sha_verified FROM media ORDER BY id")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(rows, [("big".into(), false), ("small".into(), true)]);
}

#[tokio::test]
async fn migration_38_marks_known_org_level_history() {
    let dir = tempfile::tempdir().unwrap();
    let db = database_at(dir.path(), 37).await;
    sqlx::raw_sql(
        r#"INSERT INTO audit_log (id, at, actor, action, detail, org_level) VALUES
           ('system', '2026-01-01T00:00:00.000Z', NULL, 'node.deleted', '{}', 0),
           ('bootstrap', '2026-01-01T00:00:00.000Z', 'bootstrap', 'space.invited', '{}', 0),
           ('space-deleted', '2026-01-01T00:00:00.000Z', 'u-a', 'space.deleted', '{}', 0),
           ('monitor-key', '2026-01-01T00:00:00.000Z', 'u-a', 'api_key.created', '{"role":"monitor","space_ids":null}', 0),
           ('org-admin-key', '2026-01-01T00:00:00.000Z', 'u-a', 'api_key.created', '{"role":"admin","space_ids":null}', 0),
           ('space-admin-key', '2026-01-01T00:00:00.000Z', 'u-b', 'api_key.created', '{"role":"admin","space_ids":["s"]}', 0),
           ('editor-key', '2026-01-01T00:00:00.000Z', 'u-b', 'api_key.created', '{"role":"editor","space_ids":null}', 0),
           ('invite', '2026-01-01T00:00:00.000Z', 'u-b', 'space.invited', '{}', 0),
           ('not-json', '2026-01-01T00:00:00.000Z', 'u-b', 'api_key.created', 'oops', 0)"#,
    )
    .execute(&db)
    .await
    .unwrap();
    db.close().await;
    let mut cfg = Config::defaults(dir.path().to_path_buf());
    cfg.bonjour = false;
    let db = build_state(cfg).await.unwrap().db.clone();
    let org: Vec<String> =
        sqlx::query_scalar("SELECT id FROM audit_log WHERE org_level = 1 ORDER BY id")
            .fetch_all(&db)
            .await
            .unwrap();
    assert_eq!(
        org,
        [
            "bootstrap",
            "monitor-key",
            "org-admin-key",
            "space-deleted",
            "system"
        ]
    );
}

/// Every row `sql` returns, as one string per row.
async fn lines(db: &sqlx::SqlitePool, sql: &str) -> Vec<String> {
    sqlx::query_scalar(sqlx::AssertSqlSafe(sql))
        .fetch_all(db)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
}

/// SQL text without comments, quoted names or layout.
fn plain(sql: &str) -> String {
    let code: Vec<&str> = sql
        .lines()
        .map(|l| l.split("--").next().unwrap_or(""))
        .collect();
    let mut s = code.join(" ").replace('"', "");
    s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    for (from, to) in [("( ", "("), (" )", ")"), (" (", "("), (" ,", ",")] {
        s = s.replace(from, to);
    }
    s
}

/// Tables, columns, keys, indexes, triggers and views.
async fn schema(db: &sqlx::SqlitePool) -> Vec<String> {
    let mut out: Vec<String> = lines(
        db,
        "SELECT type || ' ' || name || ' ' || coalesce(sql, '') FROM sqlite_master ORDER BY type, name",
    )
    .await
    .iter()
    .map(|s| plain(s))
    .collect();
    for sql in [
        "SELECT concat_ws('|', 'column', m.name, c.cid, c.name, c.type, c.\"notnull\", c.dflt_value, c.pk, c.hidden)
         FROM sqlite_master m, pragma_table_xinfo(m.name) c WHERE m.type = 'table' ORDER BY m.name, c.cid",
        "SELECT concat_ws('|', 'key', m.name, k.\"table\", k.seq, k.\"from\", k.\"to\", k.on_update, k.on_delete, k.\"match\")
         FROM sqlite_master m, pragma_foreign_key_list(m.name) k WHERE m.type = 'table' ORDER BY 1",
        "SELECT concat_ws('|', 'index', m.name, i.name, i.\"unique\", i.origin, i.partial, c.seqno, c.cid, c.name, c.\"desc\", c.coll, c.key)
         FROM sqlite_master m, pragma_index_list(m.name) i, pragma_index_xinfo(i.name) c WHERE m.type = 'table' ORDER BY m.name, i.name, c.seqno",
    ] {
        out.extend(lines(db, sql).await);
    }
    out
}

/// Every row of every table, with well-formed seed timestamps masked.
async fn rows(db: &sqlx::SqlitePool) -> Vec<String> {
    let tables = lines(
        db,
        "SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name",
    )
    .await;
    let mut out = Vec::new();
    for table in tables {
        let columns: Vec<String> = lines(
            db,
            &format!("SELECT name FROM pragma_table_info('{table}')"),
        )
        .await
        .iter()
        .map(|c| match c.as_str() {
            "created_at" | "updated_at" => {
                format!("iif(\"{c}\" GLOB '????-??-??T??:??:??.???Z', 'time', quote(\"{c}\"))")
            }
            // `server_id` is made at start-up.
            "value" => "iif(key = 'server_id', 'id', quote(value))".into(),
            _ => format!("quote(\"{c}\")"),
        })
        .collect();
        let sql = format!(
            "SELECT concat_ws('|', '{table}', {}) FROM \"{table}\" ORDER BY rowid",
            columns.join(", ")
        );
        out.extend(lines(db, &sql).await);
    }
    out
}

async fn started(dir: &std::path::Path) -> sqlx::SqlitePool {
    let mut c = Config::defaults(dir.to_path_buf());
    c.bonjour = false;
    build_state(c).await.unwrap().db.clone()
}

async fn version(db: &sqlx::SqlitePool) -> i64 {
    sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(db)
        .await
        .unwrap()
}

#[tokio::test]
async fn a_new_database_matches_one_built_by_the_legacy_chain() {
    let (old, new) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    database_at(old.path(), 39).await.close().await;
    let old = started(old.path()).await;
    let fresh = started(new.path()).await;
    assert_eq!(version(&fresh).await, 58);
    assert_eq!(schema(&fresh).await, schema(&old).await);
    let seeded = rows(&fresh).await;
    assert_eq!(
        seeded.len(),
        5,
        "space, three profiles, server id: {seeded:?}"
    );
    assert_eq!(seeded, rows(&old).await);
    assert!(!new.path().join("backups").exists());

    // At the baseline's version by the old steps: only the later ones run.
    let current = tempfile::tempdir().unwrap();
    database_at(current.path(), 47).await.close().await;
    let db = started(current.path()).await;
    assert_eq!(version(&db).await, 58);
    assert_eq!(schema(&db).await, schema(&fresh).await);
    assert!(current.path().join("backups").exists());
}

#[tokio::test]
async fn a_version_39_database_loses_its_space_bindings_and_keeps_everything_else() {
    let dir = tempfile::tempdir().unwrap();
    let db = database_at(dir.path(), 39).await;
    for sql in [
        "INSERT INTO settings (key, value) VALUES ('server_id', 'mine')",
        "INSERT INTO screens (id, name, created_at) VALUES ('s', 'Hall', 'now')",
        r#"INSERT INTO spaces (id, name, everyone, oidc_bindings, quota_bytes, position, created_at) VALUES ('sp', 'S', 0, '[{"claim_value":"a","role":"admin"}]', 100, 1, 'now')"#,
        "INSERT INTO space_members (space_id, subject, role, created_at) VALUES ('sp', 'u', 'editor', 'now')",
    ] {
        sqlx::query(sql).execute(&db).await.unwrap();
    }
    db.close().await;
    let db = started(dir.path()).await;
    assert_eq!(version(&db).await, 58);
    let columns = lines(&db, "SELECT name FROM pragma_table_info('spaces')").await;
    assert!(!columns.iter().any(|c| c == "oidc_bindings"), "{columns:?}");
    assert_eq!(
        lines(
            &db,
            "SELECT id || ' ' || name || ' ' || quota_bytes || ' ' || position FROM spaces WHERE id = 'sp'"
        )
        .await,
        ["sp S 100 1"]
    );
    assert_eq!(
        lines(
            &db,
            "SELECT subject || ' ' || role FROM space_members WHERE space_id = 'sp'"
        )
        .await,
        ["u editor"]
    );
    assert_eq!(
        lines(&db, "SELECT name FROM screens WHERE id = 's'").await,
        ["Hall"]
    );
    let new = tempfile::tempdir().unwrap();
    assert_eq!(schema(&db).await, schema(&started(new.path()).await).await);
    assert!(dir.path().join("backups").exists());
}

#[tokio::test]
async fn the_audio_default_migration_makes_affected_devices_read_their_jobs_again() {
    let dir = tempfile::tempdir().unwrap();
    let db = database_at(dir.path(), 39).await;
    for sql in [
        "INSERT INTO nodes (id, name, token_hash, assignments_version, created_at) VALUES ('unset', 'A', 'a', 3, 'now'), ('saved', 'B', 'b', 3, 'now'), ('watching', 'C', 'c', 3, 'now')",
        r#"INSERT INTO assignments (node_id, output_key, job, settings, updated_at) VALUES ('unset', 'a', 'program', '{}', 'now'), ('unset', 'b', 'program', '{"clock":12}', 'now'), ('saved', 'a', 'program', '{"audio":{"enabled":false}}', 'now'), ('watching', 'a', 'confidence', '{}', 'now')"#,
    ] {
        sqlx::query(sql).execute(&db).await.unwrap();
    }
    db.close().await;
    let db = started(dir.path()).await;
    assert_eq!(
        lines(
            &db,
            "SELECT id || ' ' || assignments_version FROM nodes ORDER BY id"
        )
        .await,
        ["saved 3", "unset 4", "watching 3"]
    );
}

#[tokio::test]
async fn every_old_version_upgrades_to_the_current_schema() {
    let new = tempfile::tempdir().unwrap();
    let want = schema(&started(new.path()).await).await;
    for from in 1..47 {
        let old = tempfile::tempdir().unwrap();
        database_at(old.path(), from).await.close().await;
        let db = started(old.path()).await;
        assert_eq!(version(&db).await, 58, "from {from}");
        assert_eq!(schema(&db).await, want, "from {from}");
    }
}

#[tokio::test]
async fn decklink_outputs_from_before_keep_their_mac_audio_device() {
    let dir = tempfile::tempdir().unwrap();
    let db = database_at(dir.path(), 48).await;
    let row = |key: &str, job: &str, settings: &str| {
        format!("INSERT INTO assignments (node_id, output_key, job, settings, updated_at) VALUES ('node', '{key}', '{job}', '{settings}', 'now')")
    };
    for sql in [
        "INSERT INTO nodes (id, name, token_hash, created_at) VALUES ('node', 'N', 'hash', 'now')"
            .to_string(),
        row("decklink-on", "program", r#"{"audio":{"enabled":true}}"#),
        row(
            "decklink-chosen",
            "program",
            r#"{"audio":{"enabled":true,"device":"dante"}}"#,
        ),
        row("decklink-mirror", "mirror", r#"{"audio":{"enabled":true}}"#),
        row("decklink-off", "off", "{}"),
        row("display-1", "program", r#"{"audio":{"enabled":true}}"#),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .execute(&db)
            .await
            .unwrap();
    }
    db.close().await;
    let mut cfg = Config::defaults(dir.path().to_path_buf());
    cfg.bonjour = false;
    let db = build_state(cfg).await.unwrap().db.clone();
    let audio: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT output_key, json_extract(settings, '$.audio') FROM assignments ORDER BY output_key",
    )
    .fetch_all(&db)
    .await
    .unwrap();
    let audio: Vec<(&str, Option<serde_json::Value>)> = audio
        .iter()
        .map(|(k, a)| {
            (
                k.as_str(),
                a.as_deref().map(|a| serde_json::from_str(a).unwrap()),
            )
        })
        .collect();
    let json = |enabled: bool, device: Option<&str>| {
        Some(match device {
            Some(d) => serde_json::json!({ "enabled": enabled, "device": d }),
            None => serde_json::json!({ "enabled": enabled }),
        })
    };
    assert_eq!(
        audio,
        [
            ("decklink-chosen", json(true, Some("dante"))),
            ("decklink-mirror", json(false, Some("default"))),
            ("decklink-off", None),
            ("decklink-on", json(true, Some("default"))),
            ("display-1", json(true, None)),
        ]
    );
    let version: i64 = sqlx::query_scalar("SELECT assignments_version FROM nodes")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(version, 1, "the device reads the change");
}

#[tokio::test]
async fn the_single_organization_picture_becomes_the_light_logo_and_its_file_stays() {
    // (light logo already there, settings afterwards)
    for (light, want) in [
        (None, vec!["org_logo_light picture"]),
        (
            Some("mine"),
            vec!["org_logo_light mine", "retired_org_image picture"],
        ),
        (Some("picture"), vec!["org_logo_light picture"]),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let db = database_at(dir.path(), 47).await;
        sqlx::query("INSERT INTO settings (key, value) VALUES ('org_image', 'picture')")
            .execute(&db)
            .await
            .unwrap();
        if let Some(light) = light {
            sqlx::query("INSERT INTO settings (key, value) VALUES ('org_logo_light', ?)")
                .bind(light)
                .execute(&db)
                .await
                .unwrap();
        }
        sqlx::query("INSERT INTO bucket_blobs (sha256, size, created_at) VALUES ('picture', 1, '2000-01-01T00:00:00Z'), ('mine', 1, '2000-01-01T00:00:00Z')")
            .execute(&db)
            .await
            .unwrap();
        db.close().await;
        let mut cfg = Config::defaults(dir.path().to_path_buf());
        cfg.bonjour = false;
        let state = build_state(cfg).await.unwrap();
        assert_eq!(
            lines(
                &state.db,
                "SELECT key || ' ' || value FROM settings WHERE key IN ('org_image', 'org_logo_light', 'retired_org_image') ORDER BY key"
            )
            .await,
            want
        );
        screen_server::library::sweep_bucket_blobs_once(&state).await;
        let kept = lines(&state.db, "SELECT sha256 FROM bucket_blobs ORDER BY sha256").await;
        assert!(kept.iter().any(|s| s == "picture"), "{light:?}: {kept:?}");
    }
}

/// A version 51 database with `change` applied, then upgraded: (name of the default, space profile).
async fn default_after_upgrade(change: &str) -> (String, Option<String>) {
    let dir = tempfile::tempdir().unwrap();
    let db = started(dir.path()).await;
    // Back to version 51.
    for sql in [
        "ALTER TABLE media DROP COLUMN slide_render",
        "ALTER TABLE media DROP COLUMN render_unused_at",
        "ALTER TABLE media_folders DROP COLUMN slide_renders",
        "DROP TABLE imported_people",
        "DROP TABLE imported_screens",
        "DROP TABLE node_moves",
        "DROP TABLE node_apps",
        "DROP TABLE node_updates",
        "DELETE FROM quality_profiles WHERE id = 'keep-original'",
        "ALTER TABLE quality_profiles DROP COLUMN keep_original",
        "UPDATE quality_profiles SET name = 'Standard (1080p)', is_default = 1, updated_at = created_at WHERE id = 'standard-1080p'",
        "UPDATE quality_profiles SET name = 'High (4K)' WHERE id = 'high-4k'",
        "INSERT INTO media (id, space_id, name, path, object_key, kind, sha256, mime, size, created_at)
         VALUES ('m', 'main', 'a.mp4', 'a.mp4', 'k', 'video', 'aa', 'video/mp4', 7, 'then')",
        "PRAGMA user_version = 51",
        change,
    ] {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_string()))
            .execute(&db)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    db.close().await;
    let db = started(dir.path()).await;
    assert_eq!(version(&db).await, 58);
    let default = sqlx::query_scalar("SELECT name FROM quality_profiles WHERE is_default = 1")
        .fetch_one(&db)
        .await
        .unwrap();
    let space = sqlx::query_scalar("SELECT quality_profile_id FROM spaces WHERE id = 'main'")
        .fetch_one(&db)
        .await
        .unwrap();
    let media: (String, i64, String) =
        sqlx::query_as("SELECT sha256, size, object_key FROM media WHERE id = 'm'")
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(media, ("aa".into(), 7, "k".into()), "stored files are left");
    (default, space)
}

#[tokio::test]
async fn keep_original_becomes_the_default_only_where_nobody_chose() {
    let (default, space) = default_after_upgrade("SELECT 1").await;
    assert_eq!((default.as_str(), space), ("Keep original", None));
    // A space that picked a profile keeps it.
    let (default, space) = default_after_upgrade(
        "UPDATE spaces SET quality_profile_id = 'standard-1080p' WHERE id = 'main'",
    )
    .await;
    assert_eq!(default, "Keep original");
    assert_eq!(space.as_deref(), Some("standard-1080p"));
    for (change, kept) in [
        // Another default.
        (
            "UPDATE quality_profiles SET is_default = (id = 'high-4k')",
            "4K",
        ),
        // The seeded one, edited.
        (
            "UPDATE quality_profiles SET video_bitrate_bps = 20000000, updated_at = 'later' WHERE id = 'standard-1080p'",
            "1080p (save storage)",
        ),
        // Switched away and back.
        (
            "UPDATE quality_profiles SET updated_at = 'later' WHERE id = 'standard-1080p'",
            "1080p (save storage)",
        ),
    ] {
        assert_eq!(default_after_upgrade(change).await.0, kept, "{change}");
    }
    // A profile already called that keeps its settings under another name.
    let (default, _) = default_after_upgrade(
        "INSERT INTO quality_profiles (id, name, video_bitrate_bps, codec, is_default, created_at, updated_at)
         VALUES ('mine', 'keep Original', 5000000, 'h264', 0, 'a', 'a')",
    )
    .await;
    assert_eq!(default, "Keep original");
}
