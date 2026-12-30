//! Loads an unzipped export into a new server: files into storage, then rows into the database.

use std::{
    collections::{HashMap, HashSet},
    path::{Component, Path, PathBuf},
};

use anyhow::{bail, ensure, Context};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

use super::{data, upload, FORMAT};
use crate::{error::ApiError, state::AppState, storage::S3, util::now};

#[derive(Debug, Default)]
pub struct Imported {
    pub spaces: usize,
    pub files: usize,
    pub playlists: usize,
    pub screens: usize,
    pub schedules: usize,
    /// People who get their spaces back on signing in.
    pub invited: usize,
    /// Files the export listed that could not be loaded.
    pub missing: Vec<String>,
}

type Rows = Vec<Map<String, Value>>;

fn read_rows(dir: &Path, file: &str) -> anyhow::Result<Rows> {
    let path = dir.join(format!("data/{file}.json"));
    let text = std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_slice(&text).with_context(|| format!("{} isn't valid", path.display()))
}

/// `relative` inside `dir`; nothing may lead out of it.
fn inside(dir: &Path, relative: &str) -> anyhow::Result<PathBuf> {
    let path = Path::new(relative);
    ensure!(
        path.components().all(|c| matches!(c, Component::Normal(_))),
        "the export names a file outside itself: {relative}"
    );
    let full = dir.join(path).canonicalize()?;
    ensure!(
        full.starts_with(dir),
        "the export names a file outside itself: {relative}"
    );
    Ok(full)
}

fn plain_key(key: &str) -> bool {
    key.starts_with("spaces/")
        && !key
            .split('/')
            .any(|p| p.is_empty() || p == "." || p == "..")
}

fn plain(e: ApiError) -> anyhow::Error {
    anyhow::anyhow!("{}", e.message)
}

/// Uploads one file, checking its SHA-256 on the way. False when it isn't what was listed.
async fn put(s3: &S3, key: &str, path: &Path, sha: &str, check: bool) -> anyhow::Result<bool> {
    let mut file = tokio::fs::File::open(path).await?;
    let length = file.metadata().await?.len();
    let part = upload::part_size(length, upload::MIN_PART).context("a file is too large")?;
    let id = s3.create_multipart(key, sha).await.map_err(plain)?;
    let mut up = upload::Upload::new(s3, key, id.clone(), part);
    let mut hash = Sha256::new();
    let mut buf = vec![0; 1024 * 1024];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        up.push(&buf[..n]).await.map_err(plain)?;
    }
    if check && hex::encode(hash.finalize()) != sha {
        s3.abort_multipart(key, &id).await.map_err(plain)?;
        return Ok(false);
    }
    up.finish().await.map_err(plain)?;
    Ok(true)
}

async fn insert(
    conn: &mut sqlx::SqliteConnection,
    table: &data::Table,
    row: &Map<String, Value>,
    verb: &str,
) -> anyhow::Result<u64> {
    // Only listed columns, so nothing in the file reaches the SQL text.
    let columns: Vec<&str> = table
        .columns
        .iter()
        .copied()
        .filter(|c| row.contains_key(*c))
        .collect();
    ensure!(!columns.is_empty(), "an empty row in {}", table.file);
    let sql = format!(
        "{verb} INTO {} (\"{}\") VALUES ({})",
        table.name,
        columns.join("\", \""),
        vec!["?"; columns.len()].join(", ")
    );
    let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
    for c in &columns {
        query = match &row[*c] {
            Value::Null => query.bind(None::<String>),
            Value::Bool(b) => query.bind(*b),
            Value::Number(n) => match n.as_i64() {
                Some(i) => query.bind(i),
                None => query.bind(n.as_f64()),
            },
            Value::String(text) => query.bind(text.clone()),
            nested => query.bind(nested.to_string()),
        };
    }
    Ok(query
        .execute(conn)
        .await
        .with_context(|| format!("adding to {}", table.name))?
        .rows_affected())
}

/// Puts every row in. `stored` is the set of media keys whose files are in storage.
async fn load(
    conn: &mut sqlx::SqliteConnection,
    tables: &[(&data::Table, Rows)],
    blobs: &[Map<String, Value>],
    manifest: &Value,
    stored: &HashSet<String>,
    out: &mut Imported,
) -> anyhow::Result<()> {
    let emails: HashMap<String, String> = tables
        .iter()
        .find(|(t, _)| t.name == "users")
        .into_iter()
        .flat_map(|(_, rows)| rows)
        .filter_map(|r| {
            let email = data::text(r, "email").trim().to_lowercase();
            (!email.is_empty()).then(|| (data::text(r, "subject").to_string(), email))
        })
        .collect();
    let at = now();
    // Folders may come before their parents.
    sqlx::query("PRAGMA defer_foreign_keys = ON")
        .execute(&mut *conn)
        .await?;
    // What a new server starts with gives way to the export's own.
    sqlx::query("DELETE FROM spaces")
        .execute(&mut *conn)
        .await?;
    sqlx::query("DELETE FROM quality_profiles")
        .execute(&mut *conn)
        .await?;
    let mut invited = HashSet::new();
    for (table, rows) in tables {
        for row in rows {
            let mut row = row.clone();
            match table.name {
                "users" => {
                    let columns = "INSERT OR IGNORE INTO users
                        (subject, display_name, email, timezone, last_seen_at) VALUES (?, ?, ?, ?, ?)";
                    let get = |k: &str| row.get(k).and_then(Value::as_str).map(String::from);
                    sqlx::query(columns)
                        .bind(get("subject"))
                        .bind(get("display_name"))
                        .bind(get("email"))
                        .bind(get("timezone"))
                        .bind(&at)
                        .execute(&mut *conn)
                        .await
                        .context("adding to users")?;
                    continue;
                }
                "media"
                    if !stored.contains(data::text(&row, "object_key"))
                        && row.get("missing_at").is_none_or(Value::is_null) =>
                {
                    row.insert("missing_at".into(), Value::String(at.clone()));
                }
                _ => {}
            }
            let verb = match table.name {
                "settings" => "INSERT OR REPLACE",
                // A member's own invite, added just above, may already stand for this one.
                "space_invites" => "INSERT OR IGNORE",
                _ => "INSERT",
            };
            insert(conn, table, &row, verb).await?;
            match table.name {
                "spaces" => out.spaces += 1,
                "playlists" => out.playlists += 1,
                "screens" => out.screens += 1,
                "schedule_entries" => out.schedules += 1,
                // Sign-in ids differ between providers; an address finds the person again.
                "space_members" => {
                    let Some(email) = emails.get(data::text(&row, "subject")) else {
                        continue;
                    };
                    let added = sqlx::query(
                        "INSERT OR IGNORE INTO space_invites (id, space_id, email, role, created_by, created_at)
                         VALUES (?, ?, ?, ?, 'bootstrap', ?)",
                    )
                    .bind(crate::util::new_id())
                    .bind(data::text(&row, "space_id"))
                    .bind(email)
                    .bind(data::text(&row, "role"))
                    .bind(&at)
                    .execute(&mut *conn)
                    .await
                    .context("adding to space_invites")?;
                    if added.rows_affected() > 0 {
                        invited.insert(email.clone());
                    }
                }
                _ => {}
            }
        }
    }
    for b in blobs {
        insert(conn, &data::BLOBS, b, "INSERT OR IGNORE").await?;
    }
    add_keep_original(conn).await?;
    crate::library::tag_slide_renders(conn).await?;
    // A name or zone set in the old server's configuration isn't among its settings.
    for (key, field) in [("org_name", "name"), ("org_timezone", "timezone")] {
        if let Some(value) = manifest["organization"][field].as_str() {
            sqlx::query("INSERT OR IGNORE INTO settings (key, value) VALUES (?, ?)")
                .bind(key)
                .bind(value)
                .execute(&mut *conn)
                .await?;
        }
    }
    out.invited = invited.len();
    Ok(())
}

/// An export from before the built-in profile gets it, by the rule its migration follows.
async fn add_keep_original(conn: &mut sqlx::SqliteConnection) -> anyhow::Result<()> {
    let has: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM quality_profiles WHERE keep_original = 1)",
    )
    .fetch_one(&mut *conn)
    .await?;
    if !has {
        // Everything after the first line, which adds the column this database already has.
        let sql = include_str!("../../migrations/0052_keep_original.sql");
        let (_, rows) = sql.split_once('\n').context("the migration is one line")?;
        sqlx::raw_sql(rows).execute(conn).await?;
    }
    Ok(())
}

/// Loads the rows and takes them out again, so bad data stops an import before any upload.
async fn check(
    s: &AppState,
    tables: &[(&data::Table, Rows)],
    blobs: &[Map<String, Value>],
    manifest: &Value,
) -> anyhow::Result<()> {
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    let stored = HashSet::new();
    load(
        &mut tx,
        tables,
        blobs,
        manifest,
        &stored,
        &mut Imported::default(),
    )
    .await?;
    let broken: Option<String> =
        sqlx::query_scalar("SELECT \"table\" FROM pragma_foreign_key_check LIMIT 1")
            .fetch_optional(&mut *tx)
            .await?;
    tx.rollback().await?;
    if let Some(table) = broken {
        bail!("the export's {table} rows name something that isn't in it");
    }
    Ok(())
}

async fn ensure_new(s: &AppState) -> anyhow::Result<()> {
    let used: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM media) OR EXISTS (SELECT 1 FROM media_folders)
             OR EXISTS (SELECT 1 FROM playlists) OR EXISTS (SELECT 1 FROM soundtracks)
             OR EXISTS (SELECT 1 FROM screens) OR EXISTS (SELECT 1 FROM schedule_entries)
             OR EXISTS (SELECT 1 FROM floor_plans) OR EXISTS (SELECT 1 FROM screen_groups)
             OR EXISTS (SELECT 1 FROM templates)
             OR EXISTS (SELECT 1 FROM spaces WHERE id != 'main')",
    )
    .fetch_one(&s.db)
    .await?;
    ensure!(
        !used,
        "this server already has content. An export loads only into a new one."
    );
    Ok(())
}

/// `dir` is the unzipped export. The server must be new and not running.
pub async fn import(s: &AppState, dir: &Path) -> anyhow::Result<Imported> {
    let dir = dir
        .canonicalize()
        .with_context(|| format!("there is no folder at {}", dir.display()))?;
    ensure!(
        dir.is_dir(),
        "unzip the export first, then point at the folder"
    );
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(dir.join("export.json"))
            .context("this folder has no export.json; point at the unzipped export")?,
    )?;
    let format = manifest["format"].as_i64().unwrap_or(0);
    if !(1..=FORMAT).contains(&format) {
        bail!("this export is from a newer server; update this one first");
    }
    ensure_new(s).await?;

    let mut tables = vec![];
    for table in data::TABLES.iter().filter(|t| t.imported) {
        // Format 1 is from before templates and slides.
        if format < 2
            && (table.name.starts_with("template") || table.name == "playlist_source_media")
        {
            continue;
        }
        let mut rows = read_rows(&dir, table.file)?;
        if table.name == "settings" {
            rows.retain(|r| {
                let key = data::text(r, "key");
                let known = data::SETTING_KEYS.contains(&key);
                if !known {
                    tracing::warn!("leaving out the unknown setting {key:?}");
                }
                known
            });
        }
        tables.push((table, rows));
    }
    if manifest["include_audit_log"] == true {
        tables.push((&data::AUDIT, read_rows(&dir, data::AUDIT.file)?));
    }
    let blobs = read_rows(&dir, data::BLOBS.file)?;
    let media = tables
        .iter()
        .find(|(t, _)| t.name == "media")
        .map_or(&[][..], |(_, r)| r.as_slice());
    for r in media {
        let key = data::text(r, "object_key");
        ensure!(
            plain_key(key),
            "the export has an unusual storage key: {key}"
        );
    }
    // A named file must stay inside the export; one that simply isn't there is reported later.
    for name in media.iter().chain(&blobs).map(|r| data::text(r, "file")) {
        if !name.is_empty() {
            if let Err(e) = inside(&dir, name) {
                if Path::new(name)
                    .components()
                    .any(|c| !matches!(c, Component::Normal(_)))
                    || dir.join(name).exists()
                {
                    return Err(e);
                }
            }
        }
    }
    check(s, &tables, &blobs, &manifest).await?;

    let mut out = Imported::default();
    let mut stored = HashSet::new();
    let mut kept_blobs = vec![];
    if media.iter().any(|r| r.contains_key("file")) || blobs.iter().any(|b| b.contains_key("file"))
    {
        let s3 = s.storage().map_err(plain)?;
        for r in media.iter().filter(|r| r.contains_key("file")) {
            let (name, key) = (data::text(r, "file"), data::text(r, "object_key"));
            if stored.contains(key) {
                continue;
            }
            let check = r.get("sha_verified").and_then(Value::as_i64) != Some(0);
            let loaded = match inside(&dir, name) {
                Ok(path) => put(&s3, key, &path, data::text(r, "sha256"), check).await?,
                Err(_) => false,
            };
            if loaded {
                stored.insert(key.to_string());
                if r.get("slide_render").and_then(Value::as_i64) != Some(1) {
                    out.files += 1;
                }
            } else {
                out.missing.push(name.to_string());
            }
        }
        for b in &blobs {
            let sha = data::text(b, "sha256");
            let name = data::text(b, "file");
            if !crate::util::is_sha256(sha) || name.is_empty() {
                continue;
            }
            let loaded = match inside(&dir, name) {
                Ok(path) => {
                    put(&s3, &crate::library::bucket_blob_key(sha), &path, sha, true).await?
                }
                Err(_) => false,
            };
            if loaded {
                kept_blobs.push(b.clone());
            } else {
                out.missing.push(name.to_string());
            }
        }
    }

    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    load(&mut tx, &tables, &kept_blobs, &manifest, &stored, &mut out).await?;
    tx.commit().await.context("saving the database")?;
    crate::audit::record(
        s,
        None,
        "export.imported",
        None,
        serde_json::json!({ "files": out.files, "missing": out.missing.len() }),
    )
    .await;
    Ok(out)
}
