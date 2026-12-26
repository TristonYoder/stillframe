//! A copy of the whole organization as one zip: built in the background straight from file
//! storage into file storage, so nothing is held on this server's disk. Kept for 7 days.

mod data;
mod import;
pub mod upload;
mod zip;

use std::{collections::HashSet, time::Instant};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use serde_json::{json, Map, Value};
use sqlx::FromRow;

pub use import::{import, Imported};

use crate::{
    auth::Principal,
    error::{ApiError, ApiResult},
    notices,
    state::AppState,
    storage::S3,
    util::{new_id, now},
};

pub const KEEP_DAYS: i64 = 7;
/// Under the storage prefix. Neither reconciliation nor the file backups read it.
const PREFIX: &str = ".stillframe/exports/";
/// The layout `export.json` names; an import refuses others.
pub const FORMAT: i64 = 1;
const PER_DAY: i64 = 6;
/// A build cut short this often by restarts is given up on.
const MAX_ATTEMPTS: i64 = 3;
const LINK_TTL: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);
const SAVE_EVERY_BYTES: u64 = 16 * 1024 * 1024;
const SWEEP_EVERY: std::time::Duration = std::time::Duration::from_secs(10 * 60);

#[derive(FromRow, Clone)]
struct Row {
    id: String,
    requested_by: String,
    requested_by_name: Option<String>,
    created_at: String,
    include_media: bool,
    include_audit_log: bool,
    status: String,
    attempts: i64,
    finished_at: Option<String>,
    expires_at: Option<String>,
    object_key: Option<String>,
    upload_id: Option<String>,
    storage: Option<String>,
    size: i64,
    bytes_done: i64,
    bytes_total: i64,
    files: i64,
    missing_files: i64,
    error: Option<String>,
}

const COLUMNS: &str = "id, requested_by, requested_by_name, created_at, include_media,
    include_audit_log, status, attempts, finished_at, expires_at, object_key, upload_id, storage,
    size, bytes_done, bytes_total, files, missing_files, error";

#[derive(Serialize)]
pub struct Export {
    pub id: String,
    /// `queued`, `building`, `ready` or `failed`.
    pub status: String,
    pub include_media: bool,
    pub include_audit_log: bool,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_by_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    pub size_bytes: i64,
    /// Bytes of files copied, of `bytes_total`, while building.
    pub bytes_done: i64,
    pub bytes_total: i64,
    pub files: i64,
    pub missing_files: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl From<Row> for Export {
    fn from(r: Row) -> Self {
        Export {
            id: r.id,
            status: r.status,
            include_media: r.include_media,
            include_audit_log: r.include_audit_log,
            created_at: r.created_at,
            requested_by_name: r.requested_by_name,
            finished_at: r.finished_at,
            expires_at: r.expires_at,
            size_bytes: r.size,
            bytes_done: r.bytes_done,
            bytes_total: r.bytes_total,
            files: r.files,
            missing_files: r.missing_files,
            error: r.error,
        }
    }
}

/// What a copy with media would hold now.
#[derive(Serialize)]
pub struct Estimate {
    pub files: i64,
    pub bytes: i64,
}

#[derive(Serialize)]
pub struct Download {
    pub url: String,
    pub filename: String,
}

fn stamp(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn gone() -> ApiError {
    ApiError::missing("That copy has expired or was removed. Prepare a new one.")
}

async fn find(s: &AppState, id: &str) -> ApiResult<Option<Row>> {
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM exports WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(&s.db)
    .await?)
}

pub async fn list(s: &AppState) -> ApiResult<(Vec<Export>, Estimate)> {
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM exports WHERE expires_at IS NULL OR expires_at > ?
         ORDER BY created_at DESC, rowid DESC"
    )))
    .bind(now())
    .fetch_all(&s.db)
    .await?;
    let (files, bytes): (i64, i64) = sqlx::query_as(
        "SELECT COUNT(*), COALESCE(SUM(size), 0) FROM media
         WHERE missing_at IS NULL AND trash_id IS NULL",
    )
    .fetch_one(&s.db)
    .await?;
    Ok((
        rows.into_iter().map(Export::from).collect(),
        Estimate { files, bytes },
    ))
}

pub async fn request(
    s: &AppState,
    p: &Principal,
    include_media: bool,
    include_audit_log: bool,
) -> ApiResult<Export> {
    // Fails here, not later, when no storage is set up.
    s.storage()?;
    let id = new_id();
    let mut tx = crate::auth::begin_org_admin(s, p).await?;
    let running: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM exports WHERE status IN ('queued', 'building'))",
    )
    .fetch_one(&mut *tx)
    .await?;
    if running {
        return Err(ApiError::conflict(
            "export_in_progress",
            "A copy is already being prepared. Wait for it to finish.",
        ));
    }
    let today: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM audit_log WHERE action = 'export.requested' AND at > ?",
    )
    .bind(crate::limits::days_ago(1))
    .fetch_one(&mut *tx)
    .await?;
    if today >= PER_DAY {
        return Err(ApiError::new(
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            "too_many_exports",
            "Enough copies were prepared today. Try again tomorrow.",
        ));
    }
    sqlx::query(
        "INSERT INTO exports (id, requested_by, requested_by_name, created_at, include_media,
            include_audit_log, status) VALUES (?, ?, ?, ?, ?, ?, 'queued')",
    )
    .bind(&id)
    .bind(&p.subject)
    .bind(&p.display_name)
    .bind(now())
    .bind(include_media)
    .bind(include_audit_log)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let detail = json!({ "include_media": include_media, "include_audit_log": include_audit_log });
    crate::audit::record(s, Some(p), "export.requested", Some(&id), detail).await;
    s.export_wake.notify_one();
    Ok(find(s, &id).await?.ok_or_else(gone)?.into())
}

/// A signed link to a ready copy, good for a few hours.
pub async fn download(s: &AppState, p: &Principal, id: &str) -> ApiResult<Download> {
    let row = find(s, id).await?.ok_or_else(gone)?;
    let live = row.status == "ready" && row.expires_at.as_deref().is_some_and(|e| *e > *now());
    let (true, Some(key)) = (live, row.object_key.as_deref()) else {
        return Err(gone());
    };
    let s3 = s.storage()?;
    if row.storage.as_deref() != Some(s3.location().as_str()) || s3.head(key).await?.is_none() {
        return Err(gone());
    }
    let made = row.finished_at.as_deref().unwrap_or(&row.created_at);
    let day = made.get(..10).unwrap_or_default();
    let filename = format!(
        "{} export {day}.zip",
        data::safe_name(&s.org_name(), "Organization")
    );
    crate::audit::record(s, Some(p), "export.downloaded", Some(id), json!({})).await;
    Ok(Download {
        url: s3.download_url(key, &filename, LINK_TTL),
        filename,
    })
}

/// Removes a copy, or cancels one being prepared.
pub async fn delete(s: &AppState, p: &Principal, id: &str) -> ApiResult<()> {
    crate::auth::begin_org_admin(s, p).await?.commit().await?;
    let row = find(s, id).await?.ok_or_else(gone)?;
    if row.status == "building" {
        // The builder sees its row is gone and stops.
        sqlx::query("DELETE FROM exports WHERE id = ?")
            .bind(id)
            .execute(&s.db)
            .await?;
    } else {
        remove(s, &row).await?;
    }
    crate::audit::record(s, Some(p), "export.deleted", Some(id), json!({})).await;
    Ok(())
}

/// Deletes a finished copy's file and row. The row stays, to try again, if storage refuses.
async fn remove(s: &AppState, row: &Row) -> ApiResult<()> {
    if let Some(key) = &row.object_key {
        let s3 = s.storage()?;
        // Left in a bucket the organization has moved away from, it isn't ours to reach.
        if row.storage.as_deref() == Some(s3.location().as_str()) {
            s3.delete(key).await?;
        }
    }
    sqlx::query("DELETE FROM exports WHERE id = ?")
        .bind(&row.id)
        .execute(&s.db)
        .await?;
    sqlx::query(
        "UPDATE notices SET resolved_at = ? WHERE resolved_at IS NULL
           AND kind IN ('export_ready', 'export_failed')
           AND json_extract(detail, '$.export_id') = ?",
    )
    .bind(now())
    .bind(&row.id)
    .execute(&s.db)
    .await?;
    Ok(())
}

/// Removes copies older than `KEEP_DAYS`, ready or failed.
pub async fn sweep(s: &AppState, at: DateTime<Utc>) {
    let old = stamp(at - chrono::Duration::days(KEEP_DAYS));
    let rows: Result<Vec<Row>, _> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM exports WHERE (status = 'ready' AND expires_at <= ?)
           OR (status = 'failed' AND finished_at <= ?)"
    )))
    .bind(stamp(at))
    .bind(old)
    .fetch_all(&s.db)
    .await;
    for row in rows.unwrap_or_default() {
        if let Err(e) = remove(s, &row).await {
            tracing::warn!("removing an expired export: {}", e.message);
        }
    }
}

/// Puts builds a restart cut short back in the queue, after clearing what they left.
pub async fn recover(s: &AppState) {
    let rows: Result<Vec<Row>, _> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM exports WHERE status = 'building'"
    )))
    .fetch_all(&s.db)
    .await;
    for row in rows.unwrap_or_default() {
        clear_partial(s, &row.id).await;
        if row.attempts >= MAX_ATTEMPTS {
            fail(
                s,
                &row,
                "The server restarted while preparing it. Try again.",
            )
            .await;
        } else {
            let queued = sqlx::query("UPDATE exports SET status = 'queued' WHERE id = ?")
                .bind(&row.id)
                .execute(&s.db)
                .await;
            if let Err(e) = queued {
                tracing::warn!("queueing an export again: {e}");
            }
        }
    }
}

/// Drops an unfinished upload, and the object if it got as far as that.
async fn clear_partial(s: &AppState, id: &str) {
    let Ok(Some(row)) = find(s, id).await else {
        return;
    };
    drop_upload(s, row.object_key.as_deref(), row.upload_id.as_deref()).await;
}

async fn drop_upload(s: &AppState, key: Option<&str>, upload_id: Option<&str>) {
    let (Some(key), Ok(s3)) = (key, s.storage()) else {
        return;
    };
    if let Some(upload) = upload_id {
        if let Err(e) = s3.abort_multipart(key, upload).await {
            tracing::warn!("aborting an export upload: {}", e.message);
        }
    }
    if let Err(e) = s3.delete(key).await {
        tracing::warn!("removing an unfinished export: {}", e.message);
    }
}

/// Builds what is queued, one at a time, and removes what has expired.
pub async fn run(s: AppState) {
    let mut shutdown = s.shutdown.subscribe();
    recover(&s).await;
    loop {
        tokio::select! {
            () = async { while run_once(&s).await {} } => {}
            _ = shutdown.changed() => return,
        }
        sweep(&s, Utc::now()).await;
        tokio::select! {
            () = s.export_wake.notified() => {}
            () = tokio::time::sleep(SWEEP_EVERY) => {}
            _ = shutdown.changed() => return,
        }
    }
}

/// Builds the oldest queued export. False when there was none.
pub async fn run_once(s: &AppState) -> bool {
    let claimed: Result<Option<Row>, _> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "UPDATE exports SET status = 'building', attempts = attempts + 1, bytes_done = 0
         WHERE id = (SELECT id FROM exports WHERE status = 'queued' ORDER BY created_at, rowid LIMIT 1)
         RETURNING {COLUMNS}"
    )))
    .fetch_optional(&s.db)
    .await;
    let row = match claimed {
        Ok(Some(row)) => row,
        Ok(None) => return false,
        Err(e) => {
            tracing::warn!("reading queued exports: {e}");
            return false;
        }
    };
    match build(s, &row).await {
        Ok(()) => ready(s, &row).await,
        Err(Stop::Cancelled) => tracing::info!("export {} was cancelled", row.id),
        Err(Stop::Failed(message, cause)) => {
            tracing::warn!("export {} failed: {cause}", row.id);
            clear_partial(s, &row.id).await;
            fail(s, &row, &message).await;
        }
    }
    true
}

enum Stop {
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

async fn ready(s: &AppState, row: &Row) {
    let expires = stamp(Utc::now() + chrono::Duration::days(KEEP_DAYS));
    let done = sqlx::query(
        "UPDATE exports SET status = 'ready', finished_at = ?, expires_at = ?, upload_id = NULL
         WHERE id = ?",
    )
    .bind(now())
    .bind(&expires)
    .bind(&row.id)
    .execute(&s.db)
    .await;
    if done.map_or(0, |r| r.rows_affected()) == 0 {
        return;
    }
    // One copy is kept: the newest.
    let older: Result<Vec<Row>, _> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM exports WHERE id != ? AND status IN ('ready', 'failed')"
    )))
    .bind(&row.id)
    .fetch_all(&s.db)
    .await;
    for old in older.unwrap_or_default() {
        if let Err(e) = remove(s, &old).await {
            tracing::warn!("removing the previous export: {}", e.message);
        }
    }
    let size = find(s, &row.id).await.ok().flatten().map_or(0, |r| r.size);
    let detail = json!({ "export_id": row.id, "expires_at": expires });
    if let Err(e) = notices::create(
        s,
        Some(&row.requested_by),
        "export_ready",
        None,
        None,
        detail,
    )
    .await
    {
        tracing::warn!("export notice: {}", e.message);
    }
    // Only a hosting gateway collects mail.
    if crate::alerts::email_available(s) {
        let payload = json!({
            "export_id": row.id, "requested_by": row.requested_by,
            "size_bytes": size, "expires_at": expires,
        });
        let queued = sqlx::query(
            "INSERT INTO alert_outbox (id, kind, payload, created_at) VALUES (?, 'export_ready', ?, ?)",
        )
        .bind(new_id())
        .bind(payload.to_string())
        .bind(now())
        .execute(&s.db)
        .await;
        if let Err(e) = queued {
            tracing::warn!("queueing the export email: {e}");
        }
    }
}

async fn fail(s: &AppState, row: &Row, message: &str) {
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
    if let Err(e) = notices::create(
        s,
        Some(&row.requested_by),
        "export_failed",
        None,
        None,
        detail,
    )
    .await
    {
        tracing::warn!("export notice: {}", e.message);
    }
}

/// Everything read from the database, as of one moment.
struct Snapshot {
    tables: Vec<(&'static data::Table, Vec<Map<String, Value>>)>,
    blobs: Vec<Map<String, Value>>,
}

impl Snapshot {
    fn table(&self, name: &str) -> &[Map<String, Value>] {
        self.tables
            .iter()
            .find(|(t, _)| t.name == name)
            .map_or(&[], |(_, r)| r.as_slice())
    }
}

async fn snapshot(s: &AppState, row: &Row) -> Result<Snapshot, Stop> {
    let mut tx = s.db.begin().await?;
    let mut tables = vec![];
    for table in data::TABLES {
        tables.push((table, data::rows(&mut tx, table).await?));
    }
    if row.include_audit_log {
        tables.push((&data::AUDIT, data::rows(&mut tx, &data::AUDIT).await?));
    }
    let blobs = data::rows(&mut tx, &data::BLOBS).await?;
    drop(tx);
    let mut snapshot = Snapshot { tables, blobs };
    let mut wanted = HashSet::new();
    for (table, rows) in &mut snapshot.tables {
        for r in rows.iter_mut() {
            // A file without its bytes brings no preview either.
            if table.name == "media" && !r["missing_at"].is_null() {
                r.insert("thumbnail_sha256".into(), Value::Null);
            }
            let columns: &[&str] = match table.name {
                "spaces" => &["logo_light_sha256", "logo_dark_sha256"],
                "floor_plans" => &["image_sha256"],
                "media" if row.include_media => &["thumbnail_sha256"],
                "settings"
                    if matches!(
                        data::text(r, "key"),
                        "org_image" | "org_logo_light" | "org_logo_dark"
                    ) =>
                {
                    &["value"]
                }
                _ => &[],
            };
            for c in columns {
                wanted.extend(r.get(*c).and_then(Value::as_str).map(String::from));
            }
        }
    }
    snapshot
        .blobs
        .retain(|b| wanted.contains(data::text(b, "sha256")));
    Ok(snapshot)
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

async fn build(s: &AppState, row: &Row) -> Result<(), Stop> {
    let s3 = s.storage()?;
    let mut snapshot = snapshot(s, row).await?;
    let size = |r: &Map<String, Value>| r.get("size").and_then(Value::as_u64).unwrap_or(0);
    let media_bytes: u64 = match row.include_media {
        true => snapshot
            .table("media")
            .iter()
            .filter(|r| r["missing_at"].is_null())
            .map(size)
            .sum(),
        false => 0,
    };
    let rows: usize = snapshot.tables.iter().map(|(_, r)| r.len()).sum();
    let estimate = media_bytes + snapshot.blobs.iter().map(size).sum::<u64>() + rows as u64 * 1024;
    let smallest = s.cfg.export_min_part;
    let part = upload::part_size(estimate + estimate / 50, smallest).ok_or_else(|| {
        Stop::Failed(
            "Your files are too large for one copy. Leave out media files and try again.".into(),
            format!("{estimate} bytes is over the largest export"),
        )
    })?;

    let key = format!("{PREFIX}{}.zip", row.id);
    let upload_id = s3.create_multipart_typed(&key, "application/zip").await?;
    let noted = sqlx::query(
        "UPDATE exports SET object_key = ?, upload_id = ?, storage = ?, bytes_total = ?
         WHERE id = ?",
    )
    .bind(&key)
    .bind(&upload_id)
    .bind(s3.location())
    .bind(media_bytes as i64)
    .bind(&row.id)
    .execute(&s.db)
    .await?;
    if noted.rows_affected() == 0 {
        drop_upload(s, Some(&key), Some(&upload_id)).await;
        return Err(Stop::Cancelled);
    }
    let started = Utc::now();
    let mut w = Writer {
        s,
        s3: &s3,
        id: &row.id,
        zip: zip::Zip::new(started.with_timezone(&s.org_tz()).naive_local()),
        upload: upload::Upload::new(&s3, &key, upload_id.clone(), part),
        out: Vec::new(),
        copied: 0,
        saved: 0,
        saved_at: Instant::now(),
    };
    let built = write(&mut w, row, &mut snapshot, started).await;
    let (files, missing) = match built {
        Ok(counts) => counts,
        Err(e) => {
            // A cancelled export has no row left to say what to clear.
            drop_upload(s, Some(&key), Some(&upload_id)).await;
            return Err(e);
        }
    };
    let Writer {
        zip,
        mut upload,
        mut out,
        ..
    } = w;
    zip.finish(&mut out);
    upload.push(&out).await?;
    let size = upload.finish().await?;
    let done = sqlx::query(
        "UPDATE exports SET size = ?, files = ?, missing_files = ?, bytes_done = bytes_total
         WHERE id = ?",
    )
    .bind(size as i64)
    .bind(files)
    .bind(missing)
    .bind(&row.id)
    .execute(&s.db)
    .await?;
    if done.rows_affected() == 0 {
        drop_upload(s, Some(&key), None).await;
        return Err(Stop::Cancelled);
    }
    Ok(())
}

/// Every entry of the archive. Returns how many files went in and how many were gone.
async fn write(
    w: &mut Writer<'_>,
    row: &Row,
    snapshot: &mut Snapshot,
    started: DateTime<Utc>,
) -> Result<(i64, i64), Stop> {
    let mut names = data::Names::new(snapshot.table("spaces"), snapshot.table("media_folders"));
    let mut files = 0;
    let mut missing = vec![];
    w.progress(true).await?;
    if let Some((_, media)) = snapshot.tables.iter_mut().find(|(t, _)| t.name == "media") {
        for r in media
            .iter_mut()
            .filter(|r| row.include_media && r["missing_at"].is_null())
        {
            let name = names.media(r);
            let size = r.get("size").and_then(Value::as_u64).unwrap_or(0);
            let key = data::text(r, "object_key").to_string();
            if w.object(&key, &name, size).await? {
                files += 1;
                r.insert("file".into(), json!(name));
            } else {
                missing.push(name);
            }
        }
    }
    for blob in &mut snapshot.blobs {
        let sha = data::text(blob, "sha256").to_string();
        let name = format!("blobs/{sha}");
        let size = blob.get("size").and_then(Value::as_u64).unwrap_or(0);
        if w.object(&crate::library::bucket_blob_key(&sha), &name, size)
            .await?
        {
            blob.insert("file".into(), json!(name));
        }
    }
    for (table, rows) in &snapshot.tables {
        let name = format!("data/{}.json", table.file);
        w.file(&name, &data::to_json(rows)).await?;
        w.progress(false).await?;
    }
    let name = format!("data/{}.json", data::BLOBS.file);
    w.file(&name, &data::to_json(&snapshot.blobs)).await?;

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
