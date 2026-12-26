//! A copy of the whole organization as one zip: built in the background straight from file
//! storage into file storage. Only the database rows pass through this server's disk. Kept 7 days.

mod data;
mod import;
mod spool;
pub mod upload;
mod zip;

use std::{collections::HashSet, path::Path, time::Instant};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;
use serde_json::{json, Map, Value};
use spool::Spool;
use sqlx::{FromRow, SqliteConnection};
use tokio::io::AsyncReadExt;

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
pub const FORMAT: i64 = 2;
const PER_DAY: i64 = 6;
/// A build cut short this often by restarts is given up on.
const MAX_ATTEMPTS: i64 = 3;
const LINK_TTL: std::time::Duration = std::time::Duration::from_secs(15 * 60);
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

/// A signed link to a ready copy, good for 15 minutes.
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
    if !forget(s, id).await? {
        return Err(gone());
    }
    crate::audit::record(s, Some(p), "export.deleted", Some(id), json!({})).await;
    Ok(())
}

/// Removes a copy's row and then its file. A builder that finds the row gone stops. False when
/// there was no such copy.
async fn forget(s: &AppState, id: &str) -> ApiResult<bool> {
    // One transaction, so a build finishing now can't slip between the read and the delete.
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    let row: Option<(Option<String>, Option<String>, Option<String>)> =
        sqlx::query_as("SELECT object_key, upload_id, storage FROM exports WHERE id = ?")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
    let Some((key, upload_id, storage)) = row else {
        return Ok(false);
    };
    if let Some(key) = &key {
        let storage = storage.unwrap_or_default();
        leave(&mut tx, key, upload_id.as_deref(), &storage).await?;
    }
    sqlx::query("DELETE FROM exports WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE notices SET resolved_at = ? WHERE resolved_at IS NULL
           AND kind IN ('export_ready', 'export_failed')
           AND json_extract(detail, '$.export_id') = ?",
    )
    .bind(now())
    .bind(id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    if let Some(key) = key {
        try_leftover(s, &key, Utc::now()).await;
    }
    Ok(true)
}

/// Notes a file to delete, so it survives until storage has let it go.
async fn leave(
    conn: &mut SqliteConnection,
    key: &str,
    upload_id: Option<&str>,
    storage: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO export_leftovers (object_key, upload_id, storage, retry_at)
         VALUES (?, ?, ?, ?) ON CONFLICT (object_key) DO UPDATE SET
           upload_id = COALESCE(excluded.upload_id, upload_id), retry_at = excluded.retry_at",
    )
    .bind(key)
    .bind(upload_id)
    .bind(storage)
    .bind(now())
    .execute(conn)
    .await?;
    Ok(())
}

/// Aborts and deletes one noted file, or puts the next try further off.
async fn try_leftover(s: &AppState, key: &str, at: DateTime<Utc>) {
    let found: Result<Option<(Option<String>, String, i64)>, _> = sqlx::query_as(
        "SELECT upload_id, storage, tries FROM export_leftovers WHERE object_key = ?",
    )
    .bind(key)
    .fetch_optional(&s.db)
    .await;
    let Ok(Some((upload_id, storage, tries))) = found else {
        return;
    };
    let dropped = async {
        let s3 = s.storage()?;
        // In a bucket the organization has moved away from, it isn't ours to reach.
        if storage != s3.location() {
            return Err(ApiError::internal("it is in other storage"));
        }
        if let Some(upload) = &upload_id {
            s3.abort_multipart(key, upload).await?;
        }
        s3.delete(key).await
    };
    let noted = match dropped.await {
        Ok(()) => {
            sqlx::query("DELETE FROM export_leftovers WHERE object_key = ?")
                .bind(key)
                .execute(&s.db)
                .await
        }
        Err(e) => {
            tracing::warn!("removing an export file, will try again: {}", e.message);
            let minutes: i64 = (10 << tries.clamp(0, 8)).min(24 * 60);
            sqlx::query(
                "UPDATE export_leftovers SET tries = tries + 1, retry_at = ? WHERE object_key = ?",
            )
            .bind(stamp(at + chrono::Duration::minutes(minutes)))
            .bind(key)
            .execute(&s.db)
            .await
        }
    };
    if let Err(e) = noted {
        tracing::warn!("noting an export file: {e}");
    }
}

/// Deletes a file no row will name again.
async fn discard(s: &AppState, key: &str, upload_id: Option<&str>, storage: &str) {
    let noted = async { leave(&mut *s.db.acquire().await?, key, upload_id, storage).await };
    if let Err(e) = noted.await {
        tracing::warn!("noting an export file: {e}");
    }
    try_leftover(s, key, Utc::now()).await;
}

/// Removes copies older than `KEEP_DAYS`, ready or failed, and retries deletions that are due.
pub async fn sweep(s: &AppState, at: DateTime<Utc>) {
    let old = stamp(at - chrono::Duration::days(KEEP_DAYS));
    let expired: Result<Vec<String>, _> = sqlx::query_scalar(
        "SELECT id FROM exports WHERE (status = 'ready' AND expires_at <= ?)
           OR (status = 'failed' AND finished_at <= ?)",
    )
    .bind(stamp(at))
    .bind(old)
    .fetch_all(&s.db)
    .await;
    for id in expired.unwrap_or_default() {
        if let Err(e) = forget(s, &id).await {
            tracing::warn!("removing an expired export: {}", e.message);
        }
    }
    let due: Result<Vec<String>, _> =
        sqlx::query_scalar("SELECT object_key FROM export_leftovers WHERE retry_at <= ?")
            .bind(stamp(at))
            .fetch_all(&s.db)
            .await;
    for key in due.unwrap_or_default() {
        try_leftover(s, &key, at).await;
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
            let queued = sqlx::query(
                "UPDATE exports SET status = 'queued', object_key = NULL, upload_id = NULL
                 WHERE id = ?",
            )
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
    if let Some(key) = &row.object_key {
        let storage = row.storage.unwrap_or_default();
        discard(s, key, row.upload_id.as_deref(), &storage).await;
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
        Ok((size, expires)) => announce(s, &row, size, &expires).await,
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

/// Replaces the older copy and tells whoever asked.
async fn announce(s: &AppState, row: &Row, size: u64, expires: &str) {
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
                "org_image" | "org_logo_light" | "org_logo_dark"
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
async fn build(s: &AppState, row: &Row) -> Result<(u64, String), Stop> {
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
