//! Loading a downloaded copy into an empty organization: the zip is uploaded into file storage,
//! checked, its files copied and verified, and its rows added in one transaction.

mod load;
mod zip;

use std::collections::{HashMap, HashSet};

use axum::body::Body;
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{FromRow, SqliteConnection};

use crate::{
    auth::Principal,
    error::{ApiError, ApiResult},
    export::{upload, FORMAT},
    library,
    state::AppState,
    storage::S3,
    util::{new_id, now, stamp},
};

use load::{Dest, Plan};
use zip::{Archive, ZipError};

/// Under the storage prefix. Neither reconciliation nor the file backups read it.
const PREFIX: &str = ".stillframe/imports/";
const MIB: u64 = 1024 * 1024;
pub const MIN_PART: u64 = 8 * MIB;
/// The most one uploaded part, held in memory, may be.
const MAX_PART: u64 = 64 * MIB;
const PARTS_PLANNED: u64 = 9_000;
/// What a zip holds besides the files' own bytes.
const OVERHEAD: u64 = 512 * MIB;
const MAX_DATA_FILE: u64 = 32 * MIB;
const MAX_DATA: u64 = 64 * MIB;
/// A run that meets a passing fault this often is given up on.
const MAX_ATTEMPTS: i64 = 20;
/// Fewer when the server itself keeps stopping: the copy may be what stops it.
const MAX_RESTARTS: i64 = 5;
const IDLE_UPLOAD_HOURS: i64 = 24;
const KEEP_DAYS: i64 = 7;
const SAVE_EVERY_BYTES: u64 = 8 * MIB;
const RETRY_AFTER: std::time::Duration = std::time::Duration::from_secs(30);
const SWEEP_EVERY: std::time::Duration = std::time::Duration::from_secs(10 * 60);
const PART_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10 * 60);

const NOT_EMPTY: &str = "This organization already has content. Import into a new organization.";
const UNREACHABLE: &str = "File storage couldn't be reached. Try again.";

#[derive(FromRow, Clone)]
struct Row {
    id: String,
    requested_by_name: Option<String>,
    created_at: String,
    status: String,
    attempts: i64,
    size: i64,
    part_size: i64,
    storage: String,
    bytes_done: i64,
    bytes_total: i64,
    finished_at: Option<String>,
    error: Option<String>,
    result: Option<String>,
}

impl Row {
    fn part_count(&self) -> i64 {
        (self.size + self.part_size - 1) / self.part_size
    }

    fn key(&self) -> String {
        archive_key(&self.id)
    }
}

fn archive_key(id: &str) -> String {
    format!("{PREFIX}{id}.zip")
}

const COLUMNS: &str = "id, requested_by_name, created_at, status, attempts, size, part_size,
    storage, bytes_done, bytes_total, finished_at, error, result";

#[derive(Serialize)]
pub struct Import {
    pub id: String,
    /// `uploading`, `queued`, `running`, `done` or `failed`.
    pub status: String,
    pub size_bytes: i64,
    pub part_size: i64,
    pub part_count: i64,
    pub received_parts: Vec<i64>,
    pub created_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_by_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<String>,
    pub bytes_done: i64,
    pub bytes_total: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
}

async fn view(s: &AppState, r: Row) -> ApiResult<Import> {
    let received_parts = if r.status == "uploading" {
        sqlx::query_scalar("SELECT number FROM import_parts WHERE import_id = ? ORDER BY number")
            .bind(&r.id)
            .fetch_all(&s.db)
            .await?
    } else {
        vec![]
    };
    Ok(Import {
        part_count: r.part_count(),
        received_parts,
        result: r.result.and_then(|v| serde_json::from_str(&v).ok()),
        id: r.id,
        status: r.status,
        size_bytes: r.size,
        part_size: r.part_size,
        created_at: r.created_at,
        requested_by_name: r.requested_by_name,
        finished_at: r.finished_at,
        bytes_done: r.bytes_done,
        bytes_total: r.bytes_total,
        error: r.error,
    })
}

fn gone() -> ApiError {
    ApiError::missing("That import was cancelled or has expired. Choose the file again.")
}

async fn row(s: &AppState, id: &str) -> ApiResult<Row> {
    sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM imports WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(&s.db)
    .await?
    .ok_or_else(gone)
}

pub async fn get(s: &AppState, id: &str) -> ApiResult<Import> {
    view(s, row(s, id).await?).await
}

/// Nothing made yet: no files, playlists, screens or anything else, and the one first space.
async fn is_empty(conn: &mut SqliteConnection) -> sqlx::Result<bool> {
    let used: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM media WHERE trash_id IS NULL)
             OR EXISTS (SELECT 1 FROM media_folders) OR EXISTS (SELECT 1 FROM playlists)
             OR EXISTS (SELECT 1 FROM soundtracks) OR EXISTS (SELECT 1 FROM screens)
             OR EXISTS (SELECT 1 FROM schedule_entries) OR EXISTS (SELECT 1 FROM floor_plans)
             OR EXISTS (SELECT 1 FROM screen_groups) OR EXISTS (SELECT 1 FROM templates)
             OR (SELECT COUNT(*) FROM spaces) > 1",
    )
    .fetch_one(conn)
    .await?;
    Ok(!used)
}

fn not_empty() -> ApiError {
    ApiError::conflict("organization_not_empty", NOT_EMPTY)
}

fn busy() -> ApiError {
    ApiError::conflict(
        "import_in_progress",
        "An import is already running. Wait for it to finish, or cancel it.",
    )
}

pub async fn list(s: &AppState) -> ApiResult<(Vec<Import>, bool)> {
    let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM imports ORDER BY created_at DESC, rowid DESC LIMIT 5"
    )))
    .fetch_all(&s.db)
    .await?;
    let mut out = vec![];
    for r in rows {
        out.push(view(s, r).await?);
    }
    let empty = is_empty(&mut *s.db.acquire().await?).await?;
    Ok((out, empty))
}

/// "1.4 GB", as storage is shown.
fn size_words(bytes: u64) -> String {
    let gb = bytes as f64 / 1e9;
    if gb >= 1.0 {
        format!("{gb:.1} GB")
    } else {
        format!("{:.0} MB", bytes as f64 / 1e6)
    }
}

async fn free_bytes(s: &AppState) -> ApiResult<Option<u64>> {
    let Some(max) = s.cfg.max_storage_bytes else {
        return Ok(None);
    };
    let used = library::server_used_bytes(s, None).await?;
    let max = max.max(s.cfg.import_max_bytes.unwrap_or(0));
    Ok(Some(u64::try_from(max - used).unwrap_or(0)))
}

fn part_size(size: u64, min: u64) -> Option<u64> {
    let need = size.div_ceil(PARTS_PLANNED);
    let step = MIB.min(min);
    (need <= MAX_PART).then(|| need.max(min).div_ceil(step) * step)
}

/// Starts an upload, or gives back the one already under way for this size. True when new.
pub async fn create(s: &AppState, p: &Principal, size: i64) -> ApiResult<(Import, bool)> {
    let s3 = s.storage()?;
    let bytes = u64::try_from(size).ok().filter(|n| *n > 0).ok_or_else(|| {
        ApiError::unprocessable("invalid_import", zip::NOT_ZIP).because("too_large")
    })?;
    let free = free_bytes(s).await?;
    if let Some(free) = free.filter(|f| bytes > f.saturating_add(OVERHEAD)) {
        let mut e = library::insufficient(free as i64).because("organization");
        e.message = format!(
            "That file is {}, and this organization has room for {}. Add storage, then import it again.",
            size_words(bytes),
            size_words(free)
        );
        return Err(e);
    }
    let part = part_size(bytes, s.cfg.import_min_part).ok_or_else(|| {
        ApiError::unprocessable("invalid_import", "That file is too large to import.")
            .because("too_large")
    })?;
    let id = new_id();
    let mut tx = crate::auth::begin_org_admin(s, p).await?;
    if !is_empty(&mut tx).await? {
        return Err(not_empty());
    }
    let open: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT id, status, size FROM imports WHERE status IN ('uploading', 'queued', 'running')",
    )
    .fetch_all(&mut *tx)
    .await?;
    for (old, status, old_size) in open {
        if status != "uploading" {
            return Err(busy());
        }
        if old_size == size {
            tx.commit().await?;
            return Ok((get(s, &old).await?, false));
        }
        // Another file was chosen.
        sqlx::query("DELETE FROM imports WHERE id = ?")
            .bind(&old)
            .execute(&mut *tx)
            .await?;
    }
    let at = now();
    sqlx::query(
        "INSERT INTO imports (id, requested_by, requested_by_name, created_at, updated_at, status,
            size, part_size, storage) VALUES (?, ?, ?, ?, ?, 'uploading', ?, ?, ?)",
    )
    .bind(&id)
    .bind(&p.subject)
    .bind(&p.display_name)
    .bind(&at)
    .bind(&at)
    .bind(size)
    .bind(part as i64)
    .bind(s3.location())
    .execute(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO import_objects (object_key, import_id) VALUES (?, ?)")
        .bind(archive_key(&id))
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let started = s3
        .create_multipart_typed(&archive_key(&id), "application/zip")
        .await;
    match started {
        Ok(upload) => {
            sqlx::query("UPDATE import_objects SET upload_id = ? WHERE object_key = ?")
                .bind(upload)
                .bind(archive_key(&id))
                .execute(&s.db)
                .await?;
        }
        Err(e) => {
            sqlx::query("DELETE FROM imports WHERE id = ?")
                .bind(&id)
                .execute(&s.db)
                .await?;
            return Err(e);
        }
    }
    s.import_wake.notify_one();
    crate::audit::record(
        s,
        Some(p),
        "import.started",
        Some(&id),
        json!({ "bytes": size }),
    )
    .await;
    Ok((get(s, &id).await?, true))
}

async fn upload_of(s: &AppState, id: &str) -> ApiResult<String> {
    sqlx::query_scalar::<_, Option<String>>(
        "SELECT upload_id FROM import_objects WHERE object_key = ?",
    )
    .bind(archive_key(id))
    .fetch_optional(&s.db)
    .await?
    .flatten()
    .ok_or_else(gone)
}

pub async fn part(s: &AppState, id: &str, number: i64, body: Body) -> ApiResult<()> {
    let row = row(s, id).await?;
    if row.status != "uploading" {
        return Err(busy());
    }
    let count = row.part_count();
    let wrong = || {
        ApiError::bad_request("That part of the file didn't arrive whole. Try again.")
            .because("part_number_invalid")
    };
    if !(1..=count).contains(&number) {
        return Err(wrong());
    }
    let expected = if number == count {
        row.size - (count - 1) * row.part_size
    } else {
        row.part_size
    } as usize;
    let upload = upload_of(s, id).await?;
    let s3 = s.storage()?;
    let _one = s.import_parts.lock().await;
    let bytes = tokio::time::timeout(PART_TIMEOUT, axum::body::to_bytes(body, expected))
        .await
        .map_err(|_| wrong())?
        .map_err(|_| wrong())?;
    if bytes.len() != expected {
        return Err(wrong());
    }
    let etag = s3
        .put_part(&row.key(), &upload, number as u16, bytes)
        .await?;
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    let kept =
        sqlx::query("UPDATE imports SET updated_at = ? WHERE id = ? AND status = 'uploading'")
            .bind(now())
            .bind(id)
            .execute(&mut *tx)
            .await?;
    if kept.rows_affected() == 0 {
        return Err(gone());
    }
    sqlx::query(
        "INSERT OR REPLACE INTO import_parts (import_id, number, size, etag) VALUES (?, ?, ?, ?)",
    )
    .bind(id)
    .bind(number)
    .bind(expected as i64)
    .bind(etag)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(())
}

pub async fn start(s: &AppState, p: &Principal, id: &str) -> ApiResult<Import> {
    let mut tx = crate::auth::begin_org_admin(s, p).await?;
    if !is_empty(&mut tx).await? {
        return Err(not_empty());
    }
    tx.commit().await?;
    let row = row(s, id).await?;
    if row.status != "uploading" {
        return view(s, row).await;
    }
    let parts: Vec<(i64, String)> =
        sqlx::query_as("SELECT number, etag FROM import_parts WHERE import_id = ? ORDER BY number")
            .bind(id)
            .fetch_all(&s.db)
            .await?;
    let incomplete = || {
        ApiError::unprocessable(
            "upload_incomplete",
            "The file hasn't finished uploading. Choose it again to carry on.",
        )
        .because("parts_missing")
    };
    if parts.len() as i64 != row.part_count() {
        return Err(incomplete());
    }
    let upload = upload_of(s, id).await?;
    let s3 = s.storage()?;
    let parts: Vec<(u16, String)> = parts.into_iter().map(|(n, e)| (n as u16, e)).collect();
    s3.complete_multipart(&row.key(), &upload, &parts).await?;
    if s3.head(&row.key()).await?.map(|(n, _)| n) != Some(row.size) {
        return Err(incomplete());
    }
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    sqlx::query("UPDATE import_objects SET upload_id = NULL WHERE object_key = ?")
        .bind(row.key())
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "UPDATE imports SET status = 'queued', updated_at = ? WHERE id = ? AND status = 'uploading'",
    )
    .bind(now())
    .bind(id)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    s.import_wake.notify_one();
    get(s, id).await
}

/// Cancels an import, or clears a finished one. What was imported stays.
pub async fn delete(s: &AppState, p: &Principal, id: &str) -> ApiResult<()> {
    let mut tx = crate::auth::begin_org_admin(s, p).await?;
    let done = sqlx::query("DELETE FROM imports WHERE id = ?")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    if done.rows_affected() == 0 {
        return Err(gone());
    }
    s.import_wake.notify_one();
    crate::audit::record(s, Some(p), "import.deleted", Some(id), json!({})).await;
    Ok(())
}

/// Deletes what an import wrote that nothing owns, once it is over.
async fn discard_objects(s: &AppState) {
    let rows: Result<Vec<(String, Option<String>)>, _> = sqlx::query_as(
        "SELECT object_key, upload_id FROM import_objects WHERE import_id NOT IN
         (SELECT id FROM imports WHERE status IN ('uploading', 'queued', 'running'))",
    )
    .fetch_all(&s.db)
    .await;
    let rows = rows.unwrap_or_default();
    if rows.is_empty() {
        return;
    }
    let Ok(s3) = s.storage() else { return };
    for (key, upload) in rows {
        let dropped = async {
            let blob = key.strip_prefix(".stillframe/blobs/").unwrap_or_default();
            let owned: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM media WHERE object_key = ?)
                     OR EXISTS (SELECT 1 FROM bucket_blobs WHERE sha256 = ?)",
            )
            .bind(&key)
            .bind(blob)
            .fetch_one(&s.db)
            .await?;
            if let Some(upload) = &upload {
                s3.abort_multipart(&key, upload).await?;
            }
            if !owned {
                s3.delete(&key).await?;
            }
            sqlx::query("DELETE FROM import_objects WHERE object_key = ?")
                .bind(&key)
                .execute(&s.db)
                .await?;
            Ok::<_, ApiError>(())
        };
        if let Err(e) = dropped.await {
            tracing::warn!("removing an import's file, will try again: {}", e.message);
        }
    }
}

/// Forgets abandoned uploads and old results, and removes what finished imports left.
pub async fn sweep(s: &AppState, at: DateTime<Utc>) {
    let idle = stamp(at - chrono::Duration::hours(IDLE_UPLOAD_HOURS));
    let old = stamp(at - chrono::Duration::days(KEEP_DAYS));
    let swept = sqlx::query(
        "DELETE FROM imports WHERE (status = 'uploading' AND updated_at < ?)
           OR (status IN ('done', 'failed') AND finished_at < ?)",
    )
    .bind(idle)
    .bind(old)
    .execute(&s.db)
    .await;
    if let Err(e) = swept {
        tracing::warn!("removing old imports: {e}");
    }
    discard_objects(s).await;
}

/// Puts runs a restart cut short back in the queue.
pub async fn recover(s: &AppState) {
    let given_up = sqlx::query(
        "UPDATE imports SET status = 'failed', error = 'The server restarted too often while importing. Try again.',
         finished_at = ? WHERE status = 'running' AND attempts >= ?",
    )
    .bind(now())
    .bind(MAX_RESTARTS)
    .execute(&s.db)
    .await;
    if let Err(e) = given_up {
        tracing::warn!("giving up on an import: {e}");
    }
    let queued = sqlx::query("UPDATE imports SET status = 'queued' WHERE status = 'running'")
        .execute(&s.db)
        .await;
    if let Err(e) = queued {
        tracing::warn!("queueing an import again: {e}");
    }
}

pub async fn run(s: AppState) {
    let mut shutdown = s.shutdown.subscribe();
    recover(&s).await;
    loop {
        tokio::select! {
            () = async { while run_once(&s).await {} } => {}
            _ = shutdown.changed() => return,
        }
        sweep(&s, Utc::now()).await;
        // One that stopped on a passing fault is tried again shortly.
        let waiting: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM imports WHERE status = 'queued')")
                .fetch_one(&s.db)
                .await
                .unwrap_or(false);
        let pause = if waiting { RETRY_AFTER } else { SWEEP_EVERY };
        tokio::select! {
            () = s.import_wake.notified() => {}
            () = tokio::time::sleep(pause) => {}
            _ = shutdown.changed() => return,
        }
    }
}

enum Stop {
    Cancelled,
    /// The copy or the organization is at fault; the words are for the admin.
    Refused(String),
    /// Something that may work another time.
    Retry(String),
}

impl From<ApiError> for Stop {
    fn from(e: ApiError) -> Self {
        Stop::Retry(e.message)
    }
}

impl From<sqlx::Error> for Stop {
    fn from(e: sqlx::Error) -> Self {
        match e.as_database_error() {
            // The copy's rows break a rule, such as two files of one name in a folder.
            Some(d) if !matches!(d.kind(), sqlx::error::ErrorKind::Other) => Stop::Refused(
                "That copy can't be loaded: it holds rows that clash with each other. Nothing was added.".into(),
            ),
            _ => Stop::Retry(e.to_string()),
        }
    }
}

impl From<ZipError> for Stop {
    fn from(e: ZipError) -> Self {
        match e {
            ZipError::Bad(why) => Stop::Refused(why.into()),
            ZipError::Storage(e) => e.into(),
        }
    }
}

impl From<load::Bad> for Stop {
    fn from(e: load::Bad) -> Self {
        Stop::Refused(e.0)
    }
}

/// Runs the oldest queued import. False when there was none, or it is to be tried later.
pub async fn run_once(s: &AppState) -> bool {
    let claimed: Result<Option<Row>, _> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "UPDATE imports SET status = 'running', attempts = attempts + 1, bytes_done = 0
         WHERE id = (SELECT id FROM imports WHERE status = 'queued' ORDER BY created_at, rowid LIMIT 1)
         RETURNING {COLUMNS}"
    )))
    .fetch_optional(&s.db)
    .await;
    let row = match claimed {
        Ok(Some(row)) => row,
        Ok(None) => return false,
        Err(e) => {
            tracing::warn!("reading queued imports: {e}");
            return false;
        }
    };
    let failed = match load_copy(s, &row).await {
        Ok(()) | Err(Stop::Cancelled) => return true,
        Err(Stop::Refused(message)) => message,
        Err(Stop::Retry(cause)) => {
            tracing::warn!("import {} stopped: {cause}", row.id);
            if row.attempts < MAX_ATTEMPTS {
                let _ = sqlx::query(
                    "UPDATE imports SET status = 'queued' WHERE id = ? AND status = 'running'",
                )
                .bind(&row.id)
                .execute(&s.db)
                .await;
                return false;
            }
            UNREACHABLE.into()
        }
    };
    let noted = sqlx::query(
        "UPDATE imports SET status = 'failed', error = ?, finished_at = ? WHERE id = ? AND status = 'running'",
    )
    .bind(&failed)
    .bind(now())
    .bind(&row.id)
    .execute(&s.db)
    .await;
    if let Err(e) = noted {
        tracing::warn!("noting a failed import: {e}");
    }
    true
}

/// Stops the run once an admin has cancelled it.
async fn still_wanted(s: &AppState, id: &str, done: u64) -> Result<(), Stop> {
    let kept = sqlx::query(
        "UPDATE imports SET bytes_done = ?, updated_at = ? WHERE id = ? AND status = 'running'",
    )
    .bind(done as i64)
    .bind(now())
    .bind(id)
    .execute(&s.db)
    .await?;
    if kept.rows_affected() == 0 || *s.shutdown.borrow() {
        return Err(Stop::Cancelled);
    }
    Ok(())
}

async fn destination(conn: &mut SqliteConnection) -> Result<Dest, Stop> {
    if !is_empty(conn).await? {
        return Err(Stop::Refused(NOT_EMPTY.into()));
    }
    let (space_id, has_everyone): (String, bool) =
        sqlx::query_as("SELECT id, everyone FROM spaces LIMIT 1")
            .fetch_one(&mut *conn)
            .await?;
    let profiles = sqlx::query_as("SELECT id, name FROM quality_profiles")
        .fetch_all(conn)
        .await?;
    Ok(Dest {
        space_id,
        has_everyone,
        profiles,
    })
}

async fn foreign_keys_hold(conn: &mut SqliteConnection) -> Result<(), Stop> {
    let broken: Option<String> =
        sqlx::query_scalar("SELECT \"table\" FROM pragma_foreign_key_check LIMIT 1")
            .fetch_optional(conn)
            .await?;
    match broken {
        None => Ok(()),
        Some(table) => Err(Stop::Refused(format!(
            "That copy can't be loaded: its {table} name something that isn't in it. Nothing was added."
        ))),
    }
}

/// Reads the copy and works out what loading it means.
async fn plan(s: &AppState, row: &Row, archive: &Archive<'_>) -> Result<Plan, Stop> {
    let not_ours = || {
        Stop::Refused(
            "That zip isn't a downloaded copy. Choose the file from Download a Copy.".into(),
        )
    };
    let root = archive.root().ok_or_else(not_ours)?;
    let manifest = archive
        .get(&format!("{root}export.json"))
        .ok_or_else(not_ours)?;
    let manifest: Value = serde_json::from_slice(&archive.whole(manifest, 64 * 1024).await?)
        .map_err(|_| not_ours())?;
    let format = manifest["format"].as_i64().unwrap_or(0);
    if format > FORMAT {
        return Err(Stop::Refused(
            "That copy is from a newer server. Import it after this one is updated.".into(),
        ));
    }
    if format < 1 {
        return Err(not_ours());
    }
    if manifest["include_media"] != true {
        return Err(Stop::Refused(
            "That copy has no media in it. Prepare a new copy that includes media.".into(),
        ));
    }
    let mut data = HashMap::new();
    let mut total = 0;
    for file in load::FILES {
        let Some(entry) = archive.get(&format!("{root}data/{file}.json")) else {
            if matches!(*file, "templates") && format < 2 {
                continue;
            }
            return Err(not_ours());
        };
        total += entry.size;
        if total > MAX_DATA {
            return Err(Stop::Refused("That copy is too large to load.".into()));
        }
        data.insert(*file, archive.whole(entry, MAX_DATA_FILE).await?);
    }
    let dest = destination(&mut *s.db.acquire().await?).await?;
    let sizes = |name: &str| archive.get(&format!("{root}{name}")).map(|e| e.size);
    let zone = manifest["organization"]["timezone"]
        .as_str()
        .map(String::from);
    let mut plan = Plan::new(&row.id, &data, &sizes, zone, &dest)?;
    for f in &mut plan.files {
        f.entry = format!("{root}{}", f.entry);
    }
    for b in &mut plan.blobs {
        b.entry = format!("{root}{}", b.entry);
    }
    Ok(plan)
}

/// A PNG or a JPEG, which is all a logo may be.
fn is_logo(start: &[u8]) -> bool {
    start.starts_with(b"\x89PNG\r\n\x1a\n") || start.starts_with(&[0xFF, 0xD8, 0xFF])
}

/// Copies one entry into storage, checking its SHA-256 on the way. False when it isn't what
/// was listed; nothing is left behind then.
async fn store(
    s: &AppState,
    s3: &S3,
    row: &Row,
    archive: &Archive<'_>,
    (entry, key, sha, logo): (&str, &str, &str, bool),
    done: &mut u64,
) -> Result<bool, Stop> {
    let entry = archive
        .get(entry)
        .ok_or_else(|| Stop::Refused(zip::NOT_ZIP.into()))?;
    if logo && entry.size > library::LOGO_MAX_BYTES as u64 {
        return Ok(false);
    }
    // Stored by an earlier run: a finished object was checked before it was joined.
    if s3
        .head(key)
        .await?
        .is_some_and(|(n, _)| n as u64 == entry.size)
    {
        *done += entry.size;
        still_wanted(s, &row.id, *done).await?;
        return Ok(true);
    }
    let part = upload::part_size(entry.size, s.cfg.export_min_part)
        .ok_or_else(|| Stop::Refused("A file in that copy is too large.".into()))?;
    let id = s3.create_multipart(key, sha).await?;
    sqlx::query(
        "INSERT OR REPLACE INTO import_objects (object_key, import_id, upload_id) VALUES (?, ?, ?)",
    )
    .bind(key)
    .bind(&row.id)
    .bind(&id)
    .execute(&s.db)
    .await?;
    let mut reader = archive.file(entry).await?;
    let mut up = upload::Upload::new(s3, key, id.clone(), part);
    let mut hash = Sha256::new();
    let (mut start, mut unsaved) = (vec![], 0);
    while let Some(chunk) = reader.next().await? {
        hash.update(&chunk);
        if start.len() < 8 {
            start.extend_from_slice(&chunk[..chunk.len().min(8)]);
        }
        up.push(&chunk).await?;
        *done += chunk.len() as u64;
        unsaved += chunk.len() as u64;
        if unsaved >= SAVE_EVERY_BYTES {
            unsaved = 0;
            still_wanted(s, &row.id, *done).await?;
        }
    }
    let good = hex::encode(hash.finalize()) == sha && (!logo || is_logo(&start));
    if good {
        up.finish().await?;
    } else {
        s3.abort_multipart(key, &id).await?;
    }
    sqlx::query("UPDATE import_objects SET upload_id = NULL WHERE object_key = ?")
        .bind(key)
        .execute(&s.db)
        .await?;
    still_wanted(s, &row.id, *done).await?;
    Ok(good)
}

async fn load_copy(s: &AppState, row: &Row) -> Result<(), Stop> {
    let s3 = s.storage()?;
    if s3.location() != row.storage {
        return Err(Stop::Refused(
            "Storage changed while this was waiting. Upload the file again.".into(),
        ));
    }
    let archive = Archive::open(&s3, &row.key(), row.size as u64).await?;
    let plan = plan(s, row, &archive).await?;
    let need = plan.bytes();
    if let Some(free) = free_bytes(s).await?.filter(|f| need > *f) {
        return Err(Stop::Refused(format!(
            "That copy holds {} of files, and this organization has room for {}. Add storage, then import it again.",
            size_words(need),
            size_words(free)
        )));
    }
    // Rows that can't go in are found before anything is copied.
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    plan.insert(&mut tx, &HashSet::new()).await?;
    foreign_keys_hold(&mut tx).await?;
    tx.rollback().await?;

    sqlx::query("UPDATE imports SET bytes_total = ? WHERE id = ?")
        .bind(need as i64)
        .bind(&row.id)
        .execute(&s.db)
        .await?;
    let mut done = 0;
    let mut failed = HashSet::new();
    let mut summary = json!(plan.summary);
    for f in &plan.files {
        let what = (f.entry.as_str(), f.key.as_str(), f.sha.as_str(), false);
        if !store(s, &s3, row, &archive, what, &mut done).await? {
            failed.insert(f.key.clone());
            if let Some(list) = summary["missing_files"].as_array_mut() {
                let name = f.key.rsplit('/').next().unwrap_or_default();
                list.push(json!(name));
            }
        }
    }
    for b in &plan.blobs {
        let held: bool =
            sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM bucket_blobs WHERE sha256 = ?)")
                .bind(&b.sha)
                .fetch_one(&s.db)
                .await?;
        if held {
            continue;
        }
        let key = library::bucket_blob_key(&b.sha);
        let what = (b.entry.as_str(), key.as_str(), b.sha.as_str(), b.logo);
        if !store(s, &s3, row, &archive, what, &mut done).await? {
            failed.insert(b.sha.clone());
        }
    }
    let files = plan
        .files
        .iter()
        .filter(|f| !f.render && !failed.contains(&f.key))
        .count();
    summary["files"] = json!(files);

    // Everything appears at once, or not at all.
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    let finished = sqlx::query(
        "UPDATE imports SET status = 'done', finished_at = ?, bytes_done = bytes_total, result = ?
         WHERE id = ? AND status = 'running'",
    )
    .bind(now())
    .bind(summary.to_string())
    .bind(&row.id)
    .execute(&mut *tx)
    .await?;
    if finished.rows_affected() == 0 {
        return Err(Stop::Cancelled);
    }
    if !is_empty(&mut tx).await? {
        return Err(Stop::Refused(NOT_EMPTY.into()));
    }
    plan.insert(&mut tx, &failed).await?;
    foreign_keys_hold(&mut tx).await?;
    // The rows own these now.
    sqlx::query("DELETE FROM import_objects WHERE import_id = ? AND object_key != ?")
        .bind(&row.id)
        .bind(row.key())
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    let org = crate::state::stored_org(&s.db).await?;
    *s.org.lock() = org;
    s.schedule_wake.notify_one();
    crate::schedule::notify_all(s).await;
    crate::audit::record(
        s,
        None,
        "export.imported",
        Some(&row.id),
        json!({ "files": files, "missing": summary["missing_files"].as_array().map_or(0, Vec::len) }),
    )
    .await;
    Ok(())
}
