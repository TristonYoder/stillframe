//! A copy of the whole organization as one zip: built in the background straight from file
//! storage into file storage. Only the database rows pass through this server's disk. Kept 7 days.

mod build;
mod data;
mod import;
mod spool;
pub mod upload;
mod zip;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::json;
use sqlx::{FromRow, SqliteConnection};

use build::{announce, build, fail, Stop};
pub use import::{import, Imported};

use crate::{
    auth::Principal,
    error::{ApiError, ApiResult},
    state::AppState,
    util::{new_id, now, stamp},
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
        "SELECT COUNT(*) FILTER (WHERE slide_render = 0), COALESCE(SUM(size), 0) FROM media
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
