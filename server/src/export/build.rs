//! Builds the zip: a snapshot of the database, then every file, straight into storage.

use std::{collections::HashSet, path::Path, time::Instant};

use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};
use tokio::io::AsyncReadExt;

use super::{
    data, discard, forget, spool::Spool, upload, zip, Row, FORMAT, KEEP_DAYS, PREFIX,
    SAVE_EVERY_BYTES,
};
use crate::{
    error::ApiError,
    notices,
    state::AppState,
    storage::S3,
    util::{new_id, now, stamp},
};

pub(super) enum Stop {
    Cancelled,
    /// What to tell the admin, and what to log.
    Failed(String, String),
}

const STORAGE_FAILED: &str = "File storage couldn't be reached. Try again.";
const FAILED: &str = "Something went wrong while preparing it. Try again.";

impl From<ApiError> for Stop {
    fn from(e: ApiError) -> Self {
        let message = match e.code {
            "storage_unreachable" | "upload_incomplete" => STORAGE_FAILED,
            _ => FAILED,
        };
        Stop::Failed(message.into(), e.message)
    }
}

impl From<sqlx::Error> for Stop {
    fn from(e: sqlx::Error) -> Self {
        Stop::Failed(FAILED.into(), e.to_string())
    }
}

impl From<&'static str> for Stop {
    fn from(e: &'static str) -> Self {
        Stop::Failed(FAILED.into(), e.to_string())
    }
}

/// A notice to whoever asked for the copy.
async fn tell(s: &AppState, row: &Row, kind: &str, detail: Value) {
    let to = Some(row.requested_by.as_str());
    if let Err(e) = notices::create(s, to, kind, None, None, detail).await {
        tracing::warn!("export notice: {}", e.message);
    }
}

/// Replaces the older copy and tells whoever asked.
pub(super) async fn announce(s: &AppState, row: &Row, size: u64, expires: &str) {
    // One copy is kept: the newest.
    let older: Result<Vec<String>, _> = sqlx::query_scalar(
        "SELECT id FROM exports WHERE id != ? AND status IN ('ready', 'failed')",
    )
    .bind(&row.id)
    .fetch_all(&s.db)
    .await;
    for old in older.unwrap_or_default() {
        if let Err(e) = forget(s, &old).await {
            tracing::warn!("removing the previous export: {}", e.message);
        }
    }
    let detail = json!({ "export_id": row.id, "expires_at": expires });
    tell(s, row, "export_ready", detail).await;
    // Only a hosting gateway collects mail.
    if crate::alerts::email_available(s) {
        let payload = json!({
            "export_id": row.id, "requested_by": row.requested_by,
            "size_bytes": size, "expires_at": expires,
        });
        let queued = async {
            let mut conn = s.db.acquire().await?;
            crate::alerts::enqueue_mail(&mut conn, "export_ready", &payload, Utc::now()).await
        }
        .await;
        if let Err(e) = queued {
            tracing::warn!("queueing the export email: {e}");
        }
    }
}

pub(super) async fn fail(s: &AppState, row: &Row, message: &str) {
    let done = sqlx::query(
        "UPDATE exports SET status = 'failed', finished_at = ?, error = ?, upload_id = NULL,
             object_key = NULL WHERE id = ?",
    )
    .bind(now())
    .bind(message)
    .bind(&row.id)
    .execute(&s.db)
    .await;
    if done.map_or(0, |r| r.rows_affected()) == 0 {
        return;
    }
    let detail = json!({ "export_id": row.id, "error": message });
    tell(s, row, "export_failed", detail).await;
}

/// Everything read from the database, as of one moment, parked in temporary files.
struct Snapshot {
    /// Every table but the media, in the order an import reads them.
    tables: Vec<(&'static data::Table, Spool)>,
    media: Spool,
    blobs: Spool,
    spaces: Vec<Map<String, Value>>,
    folders: Vec<Map<String, Value>>,
    media_bytes: u64,
    blob_bytes: u64,
}

fn local(e: std::io::Error) -> Stop {
    Stop::Failed(FAILED.into(), format!("the temporary files: {e}"))
}

fn size_of(row: &Map<String, Value>) -> u64 {
    row.get("size").and_then(Value::as_u64).unwrap_or(0)
}

async fn snapshot(s: &AppState, row: &Row) -> Result<Snapshot, Stop> {
    let dir = s.cfg.data_dir.join("tmp");
    let mut tx = s.db.begin().await?;
    let mut wanted = HashSet::new();
    let mut tables = vec![];
    let (mut spaces, mut folders, mut media, mut media_bytes) = (vec![], vec![], None, 0);
    let audit = row.include_audit_log.then_some(&data::AUDIT);
    let roles = org_roles(&mut tx, s).await?;
    for table in data::TABLES.iter().chain(audit) {
        let mut spool = Spool::create(&dir, table.file).await.map_err(local)?;
        let mut after = 0;
        loop {
            let (rows, last) = data::page(&mut tx, table, after).await?;
            if rows.is_empty() {
                break;
            }
            after = last;
            for mut r in rows {
                if table.name == "media" {
                    // A file without its bytes brings no preview either.
                    if !r["missing_at"].is_null() {
                        r.insert("thumbnail_sha256".into(), Value::Null);
                    } else if row.include_media {
                        media_bytes += size_of(&r);
                    }
                }
                if table.name == "users" {
                    if let Some(role) = roles.get(data::text(&r, "subject")) {
                        r.insert("org_role".into(), json!(role));
                    }
                }
                want(&mut wanted, table.name, row.include_media, &r);
                match table.name {
                    "spaces" => spaces.push(r.clone()),
                    "media_folders" => folders.push(r.clone()),
                    _ => {}
                }
                spool.push(r).await.map_err(local)?;
            }
        }
        spool.close().await.map_err(local)?;
        match table.name {
            "media" => media = Some(spool),
            _ => tables.push((table, spool)),
        }
    }
    let mut blobs = Spool::create(&dir, "stored-blobs").await.map_err(local)?;
    let (mut after, mut blob_bytes) = (0, 0);
    loop {
        let (rows, last) = data::page(&mut tx, &data::BLOBS, after).await?;
        if rows.is_empty() {
            break;
        }
        after = last;
        for r in rows {
            if wanted.contains(data::text(&r, "sha256")) {
                blob_bytes += size_of(&r);
                blobs.push(r).await.map_err(local)?;
            }
        }
    }
    blobs.close().await.map_err(local)?;
    drop(tx);
    let media = media.ok_or("no media table")?;
    Ok(Snapshot {
        tables,
        media,
        blobs,
        spaces,
        folders,
        media_bytes,
        blob_bytes,
    })
}

/// Each person's organization role, as their sign-in groups last gave it.
async fn org_roles(
    conn: &mut sqlx::SqliteConnection,
    s: &AppState,
) -> Result<std::collections::HashMap<String, &'static str>, Stop> {
    let Some(oidc) = s.oidc.as_ref() else {
        return Ok(Default::default());
    };
    let rows: Vec<(String, String)> =
        sqlx::query_as("SELECT subject, idp_groups FROM users WHERE idp_groups IS NOT NULL")
            .fetch_all(conn)
            .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(subject, groups)| {
            let groups: Vec<String> = serde_json::from_str(&groups).ok()?;
            let role = match oidc.org_role_for(&groups)? {
                crate::auth::OrgRole::Admin => "admin",
                crate::auth::OrgRole::Editor => "editor",
            };
            Some((subject, role))
        })
        .collect())
}

/// Notes the stored images a row names.
fn want(wanted: &mut HashSet<String>, table: &str, media: bool, row: &Map<String, Value>) {
    if table == "settings" && data::text(row, "key") == "org_brand" {
        // The brand's extra logos are named inside its JSON.
        let brand: Value = serde_json::from_str(data::text(row, "value")).unwrap_or_default();
        let logos = brand["logos"].as_array().into_iter().flatten();
        wanted.extend(logos.filter_map(|l| l["sha256"].as_str()).map(String::from));
    }
    let columns: &[&str] = match table {
        "spaces" => &["logo_light_sha256", "logo_dark_sha256"],
        "floor_plans" => &["image_sha256"],
        "media" if media => &["thumbnail_sha256"],
        "settings"
            if matches!(
                data::text(row, "key"),
                "org_logo_light" | "org_logo_dark" | "org_icon_light" | "org_icon_dark"
            ) =>
        {
            &["value"]
        }
        _ => &[],
    };
    for c in columns {
        wanted.extend(row.get(*c).and_then(Value::as_str).map(String::from));
    }
}

/// Writes the archive into storage, one part in memory at a time.
struct Writer<'a> {
    s: &'a AppState,
    s3: &'a S3,
    id: &'a str,
    zip: zip::Zip,
    upload: upload::Upload<'a>,
    out: Vec<u8>,
    copied: u64,
    saved: u64,
    saved_at: Instant,
}

impl Writer<'_> {
    async fn drain(&mut self) -> Result<(), Stop> {
        self.upload.push(&self.out).await?;
        self.out.clear();
        Ok(())
    }

    /// Records how far this is, and notices a cancel.
    async fn progress(&mut self, now: bool) -> Result<(), Stop> {
        if !now
            && self.copied - self.saved < SAVE_EVERY_BYTES
            && self.saved_at.elapsed().as_secs() < 2
        {
            return Ok(());
        }
        let found = sqlx::query("UPDATE exports SET bytes_done = ? WHERE id = ?")
            .bind(self.copied as i64)
            .bind(self.id)
            .execute(&self.s.db)
            .await?;
        if found.rows_affected() == 0 {
            return Err(Stop::Cancelled);
        }
        self.saved = self.copied;
        self.saved_at = Instant::now();
        Ok(())
    }

    async fn file(&mut self, name: &str, bytes: &[u8]) -> Result<(), Stop> {
        self.zip.file(name, bytes, &mut self.out)?;
        self.drain().await
    }

    /// Copies a table parked on disk into the archive.
    async fn spool(&mut self, name: &str, spool: &Spool) -> Result<(), Stop> {
        let mut file = spool.open().await.map_err(local)?;
        let mut chunk = vec![0; 64 * 1024];
        self.zip.start(name, spool.bytes, &mut self.out);
        loop {
            let n = file.read(&mut chunk).await.map_err(local)?;
            if n == 0 {
                break;
            }
            self.zip.data(&chunk[..n], &mut self.out);
            self.drain().await?;
            self.progress(false).await?;
        }
        self.zip.end(&mut self.out)?;
        self.drain().await
    }

    /// Streams one stored object into the archive. False when storage no longer has it.
    async fn object(&mut self, key: &str, name: &str, size: u64) -> Result<bool, Stop> {
        let Some(mut response) = self.s3.open(key, 0).await? else {
            return Ok(false);
        };
        let length = response.content_length().unwrap_or(size);
        self.zip.start(name, length, &mut self.out);
        let mut got = 0;
        let mut failures = 0;
        while got < length {
            match response.chunk().await {
                Ok(Some(chunk)) => {
                    got += chunk.len() as u64;
                    self.copied += chunk.len() as u64;
                    self.zip.data(&chunk, &mut self.out);
                    self.drain().await?;
                    self.progress(false).await?;
                }
                // Cut off: ask for the rest.
                _ => {
                    failures += 1;
                    if failures > 5 {
                        return Err(Stop::Failed(
                            STORAGE_FAILED.into(),
                            format!("reading {key}"),
                        ));
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(failures)).await;
                    response = self.s3.open(key, got).await?.ok_or_else(|| {
                        Stop::Failed(STORAGE_FAILED.into(), format!("{key} vanished"))
                    })?;
                }
            }
        }
        self.zip.end(&mut self.out)?;
        self.drain().await?;
        self.progress(false).await?;
        Ok(true)
    }
}

/// Builds the zip and marks the copy ready. Returns its size and when it expires.
pub(super) async fn build(s: &AppState, row: &Row) -> Result<(u64, String), Stop> {
    let s3 = s.storage()?;
    let snapshot = snapshot(s, row).await?;
    let rows: u64 = snapshot.tables.iter().map(|(_, t)| t.bytes).sum();
    let estimate = snapshot.media_bytes + snapshot.blob_bytes + snapshot.media.bytes + rows;
    let smallest = s.cfg.export_min_part;
    let part = upload::part_size(estimate + estimate / 50, smallest).ok_or_else(|| {
        Stop::Failed(
            "Your files are too large for one copy. Leave out media files and try again.".into(),
            format!("{estimate} bytes is over the largest export"),
        )
    })?;

    // A new name for every try, so deleting an abandoned one never touches this one.
    let key = format!("{PREFIX}{}.zip", new_id());
    let storage = s3.location();
    // The name is noted before anything exists under it.
    let noted =
        sqlx::query("UPDATE exports SET object_key = ?, storage = ?, bytes_total = ? WHERE id = ?")
            .bind(&key)
            .bind(&storage)
            .bind(snapshot.media_bytes as i64)
            .bind(&row.id)
            .execute(&s.db)
            .await?;
    if noted.rows_affected() == 0 {
        return Err(Stop::Cancelled);
    }
    let upload_id = s3.create_multipart_typed(&key, "application/zip").await?;
    let built = async {
        let noted = sqlx::query("UPDATE exports SET upload_id = ? WHERE id = ?")
            .bind(&upload_id)
            .bind(&row.id)
            .execute(&s.db)
            .await?;
        if noted.rows_affected() == 0 {
            return Err(Stop::Cancelled);
        }
        send(s, &s3, row, &key, &upload_id, part, snapshot).await
    };
    match built.await {
        Ok(done) => Ok(done),
        Err(e) => {
            // A cancelled export has no row left to say what to clear.
            discard(s, &key, Some(&upload_id), &storage).await;
            Err(e)
        }
    }
}

async fn send(
    s: &AppState,
    s3: &S3,
    row: &Row,
    key: &str,
    upload_id: &str,
    part: u64,
    snapshot: Snapshot,
) -> Result<(u64, String), Stop> {
    let started = Utc::now();
    let mut w = Writer {
        s,
        s3,
        id: &row.id,
        zip: zip::Zip::new(started.with_timezone(&s.org_tz()).naive_local()),
        upload: upload::Upload::new(s3, key, upload_id.to_string(), part),
        out: Vec::new(),
        copied: 0,
        saved: 0,
        saved_at: Instant::now(),
    };
    let (files, missing) = write(&mut w, row, snapshot, started).await?;
    let Writer {
        zip,
        mut upload,
        mut out,
        ..
    } = w;
    zip.finish(&mut out);
    upload.push(&out).await?;
    let size = upload.finish().await?;
    let expires = stamp(Utc::now() + chrono::Duration::days(KEEP_DAYS));
    // Ready in one step: a cancel lands either before it, or on a finished copy.
    let done = sqlx::query(
        "UPDATE exports SET status = 'ready', size = ?, files = ?, missing_files = ?,
             bytes_done = bytes_total, finished_at = ?, expires_at = ?, upload_id = NULL
         WHERE id = ?",
    )
    .bind(size as i64)
    .bind(files)
    .bind(missing)
    .bind(now())
    .bind(&expires)
    .bind(&row.id)
    .execute(&s.db)
    .await?;
    if done.rows_affected() == 0 {
        return Err(Stop::Cancelled);
    }
    Ok((size, expires))
}

/// Every entry of the archive. Returns how many files went in and how many were gone.
async fn write(
    w: &mut Writer<'_>,
    row: &Row,
    snapshot: Snapshot,
    started: DateTime<Utc>,
) -> Result<(i64, i64), Stop> {
    let dir: &Path = &w.s.cfg.data_dir.join("tmp");
    let mut names = data::Names::new(&snapshot.spaces, &snapshot.folders);
    let mut files = 0;
    let mut missing = vec![];
    w.progress(true).await?;
    let mut media = Spool::create(dir, "media-written").await.map_err(local)?;
    let mut rows = snapshot.media.read().await.map_err(local)?;
    while let Some(mut r) = rows.next().await.map_err(local)? {
        if row.include_media && r["missing_at"].is_null() {
            let name = names.media(&r);
            let key = data::text(&r, "object_key").to_string();
            if w.object(&key, &name, size_of(&r)).await? {
                files += 1;
                r.insert("file".into(), json!(name));
            } else {
                missing.push(name);
            }
        }
        media.push(r).await.map_err(local)?;
    }
    media.close().await.map_err(local)?;
    let mut blobs = Spool::create(dir, "blobs-written").await.map_err(local)?;
    let mut rows = snapshot.blobs.read().await.map_err(local)?;
    while let Some(mut blob) = rows.next().await.map_err(local)? {
        let sha = data::text(&blob, "sha256").to_string();
        let name = format!("blobs/{sha}");
        if w.object(
            &crate::library::bucket_blob_key(&sha),
            &name,
            size_of(&blob),
        )
        .await?
        {
            blob.insert("file".into(), json!(name));
        }
        blobs.push(blob).await.map_err(local)?;
    }
    blobs.close().await.map_err(local)?;
    for (table, spool) in &snapshot.tables {
        w.spool(&format!("data/{}.json", table.file), spool).await?;
    }
    w.spool("data/media.json", &media).await?;
    w.spool(&format!("data/{}.json", data::BLOBS.file), &blobs)
        .await?;

    let org = w.s.org_name();
    let manifest = json!({
        "format": FORMAT,
        "server_version": env!("CARGO_PKG_VERSION"),
        "created_at": stamp(started),
        "organization": { "name": org, "timezone": w.s.org_tz().name() },
        "include_media": row.include_media,
        "include_audit_log": row.include_audit_log,
    });
    w.file("export.json", format!("{manifest:#}\n").as_bytes())
        .await?;
    let made = started
        .with_timezone(&w.s.org_tz())
        .format("%B %-d, %Y at %-I:%M %p %Z")
        .to_string();
    let readme = data::readme(&data::Readme {
        org: &org,
        made: &made,
        include_media: row.include_media,
        include_audit_log: row.include_audit_log,
        missing: &missing,
    });
    w.file("README.txt", readme.as_bytes()).await?;
    w.progress(true).await?;
    Ok((files, missing.len() as i64))
}
