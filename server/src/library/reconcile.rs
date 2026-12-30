//! Deleted-object tombstones, bucket reconciliation and bucket blob sweeps.

use super::*;

/// How long after a delete a presigned PUT for the key may still work, with an hour's room for
/// clock skew and a slow upload that began just before the URL expired.
fn tombstone_ttl() -> chrono::Duration {
    chrono::Duration::from_std(crate::storage::PRESIGN_TTL).unwrap_or_default()
        + chrono::Duration::hours(1)
}

/// Records that `object_key` was deleted while a URL signed for it may still be live.
pub async fn remember_deleted(s: &AppState, object_key: &str) -> ApiResult<()> {
    let expires = crate::util::stamp(chrono::Utc::now() + tombstone_ttl());
    sqlx::query(
        "INSERT INTO object_tombstones (object_key, expires_at) VALUES (?, ?)
         ON CONFLICT (object_key) DO UPDATE SET expires_at = MAX(expires_at, excluded.expires_at)",
    )
    .bind(object_key)
    .bind(expires)
    .execute(&s.db)
    .await?;
    Ok(())
}

/// Deletes an object now and again once every URL signed for it has expired.
pub async fn delete_object(s: &AppState, object_key: &str) -> ApiResult<()> {
    remember_deleted(s, object_key).await?;
    s.storage()?.delete(object_key).await
}

/// Deletes tombstoned keys whose signed URLs have expired, unless a row owns the key again.
pub async fn sweep_tombstones_once(s: &AppState) {
    let due: Vec<String> =
        match sqlx::query_scalar("SELECT object_key FROM object_tombstones WHERE expires_at < ?")
            .bind(now())
            .fetch_all(&s.db)
            .await
        {
            Ok(rows) => rows,
            Err(_) => return,
        };
    for key in due {
        let _gate = s.media_gate.lock().await;
        let blob = key
            .strip_prefix(".stillframe/blobs/")
            .unwrap_or_default()
            .to_string();
        let owned: bool = match sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM media WHERE object_key = ?1 AND (missing_at IS NULL OR trash_id IS NOT NULL))
                 OR EXISTS (SELECT 1 FROM media_upload_targets WHERE object_key = ?1)
                 OR EXISTS (SELECT 1 FROM media_uploads WHERE object_key = ?1)
                 OR EXISTS (SELECT 1 FROM bucket_blobs WHERE sha256 = ?2)",
        )
        .bind(&key)
        .bind(&blob)
        .fetch_one(&s.db)
        .await
        {
            Ok(v) => v,
            Err(_) => continue,
        };
        if !owned {
            let Ok(b) = s.storage() else { continue };
            if let Err(e) = b.delete(&key).await {
                tracing::warn!("deleting tombstoned object {key}: {}", e.message);
                continue;
            }
        }
        let _ = sqlx::query("DELETE FROM object_tombstones WHERE object_key = ?")
            .bind(&key)
            .execute(&s.db)
            .await;
    }
}

/// Bucket listing pages one reconciliation reads under each prefix, at most.
const RECONCILE_MAX_PAGES: usize = 100;
const RECONCILE_PAGE: usize = 1000;
/// A run stops, moving nothing, when it finds more candidates than this...
const RECONCILE_MAX_CANDIDATES: usize = 50;
/// ...or more than this percentage of the objects it listed.
const RECONCILE_MAX_PERCENT: usize = 5;
/// A file kept as missing (deleted while a playlist or soundtrack still names it) had its object
/// deleted then. For this long its key still counts as owned, in case that delete raced an upload.
const MISSING_OWNS_DAYS: i64 = 30;
/// Quarantined objects are deleted after this long.
pub const TRASH_DAYS: i64 = 14;
/// CopyObject's limit: larger unowned objects are left for a person to remove.
const COPY_MAX_BYTES: u64 = 5 * 1024 * 1024 * 1024;

/// Under the storage prefix: which server and which state of its database last reconciled it.
pub const OWNER_MARKER: &str = ".stillframe/owner.json";
/// Under the storage prefix: where reconciliation moves objects nothing owns.
pub const TRASH_PREFIX: &str = ".stillframe/trash/";
/// The prefixes reconciliation compares with the database.
const RECONCILED_PREFIXES: [&str; 2] = ["spaces/", ".stillframe/blobs/"];

/// What one reconciliation did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reconciled {
    /// No storage is configured, or listing or the marker failed: nothing changed.
    Failed,
    /// The prefix had no ownership marker. One was written; nothing else happened.
    MarkerWritten,
    /// The marker names another server, or another state of this database (a restored copy):
    /// nothing changed, and nothing will until a person removes the marker.
    MarkerMismatch,
    /// Too many objects looked unowned: nothing changed.
    TooMany { candidates: usize, listed: usize },
    /// `quarantined` objects moved to the trash; `purged` trash objects deleted.
    Done { quarantined: usize, purged: usize },
}

#[derive(serde::Serialize, serde::Deserialize, PartialEq, Eq, Debug)]
struct OwnerMarker {
    server_id: String,
    epoch: i64,
}

/// An object key as compared with the database: percent-decoded (when that gives UTF-8) and in
/// Unicode NFC, so a store that encodes or normalises listed keys doesn't make files look unowned.
pub fn normalize_key(key: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    let bytes = key.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    let decoded = String::from_utf8(out).unwrap_or_else(|_| key.to_string());
    decoded.nfc().collect()
}

async fn reconcile_epoch(s: &AppState) -> ApiResult<i64> {
    sqlx::query("INSERT INTO settings (key, value) VALUES ('reconcile_epoch', '1') ON CONFLICT (key) DO NOTHING")
        .execute(&s.db)
        .await?;
    let v: String = sqlx::query_scalar("SELECT value FROM settings WHERE key = 'reconcile_epoch'")
        .fetch_one(&s.db)
        .await?;
    Ok(v.parse().unwrap_or(1))
}

fn marker_bytes(s: &AppState, epoch: i64) -> Vec<u8> {
    serde_json::to_vec(&OwnerMarker {
        server_id: s.server_id.clone(),
        epoch,
    })
    .unwrap_or_default()
}

/// Keys the database owns, normalised. A missing file owns its key for `MISSING_OWNS_DAYS`.
async fn owned_keys(s: &AppState) -> ApiResult<HashSet<String>> {
    let missing_since = crate::limits::days_ago(MISSING_OWNS_DAYS);
    let keys: Vec<String> = sqlx::query_scalar(
        "SELECT object_key FROM media WHERE missing_at IS NULL OR missing_at > ?1 OR trash_id IS NOT NULL
         UNION SELECT object_key FROM media_upload_targets WHERE object_key IS NOT NULL
         UNION SELECT object_key FROM media_uploads
         UNION SELECT object_key FROM object_tombstones
         UNION SELECT object_key FROM import_objects
         UNION SELECT '.stillframe/blobs/' || sha256 FROM bucket_blobs",
    )
    .bind(&missing_since)
    .fetch_all(&s.db)
    .await?;
    Ok(keys.iter().map(|k| normalize_key(k)).collect())
}

/// Whether the database owns exactly this key now. Call under the media gate.
async fn owns_exactly(s: &AppState, key: &str) -> ApiResult<bool> {
    let blob = key
        .strip_prefix(".stillframe/blobs/")
        .unwrap_or_default()
        .to_string();
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM media WHERE object_key = ?1 AND (missing_at IS NULL OR missing_at > ?3 OR trash_id IS NOT NULL))
             OR EXISTS (SELECT 1 FROM media_upload_targets WHERE object_key = ?1)
             OR EXISTS (SELECT 1 FROM media_uploads WHERE object_key = ?1)
             OR EXISTS (SELECT 1 FROM object_tombstones WHERE object_key = ?1)
             OR EXISTS (SELECT 1 FROM import_objects WHERE object_key = ?1)
             OR EXISTS (SELECT 1 FROM bucket_blobs WHERE sha256 = ?2)",
    )
    .bind(key)
    .bind(&blob)
    .bind(crate::limits::days_ago(MISSING_OWNS_DAYS))
    .fetch_one(&s.db)
    .await?)
}

/// The time of the newest row that names an object, or of the newest audit entry. A restored
/// database is older than what was uploaded after its restore point, so nothing newer is touched.
async fn newest_row(s: &AppState) -> ApiResult<Option<chrono::DateTime<chrono::Utc>>> {
    let newest: Option<String> = sqlx::query_scalar(
        "SELECT MAX(t) FROM (
             SELECT MAX(created_at) AS t FROM media
             UNION ALL SELECT MAX(created_at) FROM media_upload_targets
             UNION ALL SELECT MAX(created_at) FROM media_uploads
             UNION ALL SELECT MAX(created_at) FROM bucket_blobs
             UNION ALL SELECT MAX(at) FROM audit_log)",
    )
    .fetch_one(&s.db)
    .await?;
    Ok(newest
        .as_deref()
        .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
        .map(|t| t.with_timezone(&chrono::Utc)))
}

fn modified_before(modified: Option<&str>, cutoff: chrono::DateTime<chrono::Utc>) -> bool {
    // An object whose age isn't known is left alone.
    modified
        .and_then(|m| chrono::DateTime::parse_from_rfc3339(m).ok())
        .is_some_and(|m| m < cutoff)
}

/// Every object under `prefix`, at most `RECONCILE_MAX_PAGES` pages.
async fn list_all(b: &crate::storage::S3, prefix: &str) -> ApiResult<Vec<crate::storage::Listed>> {
    let mut all = vec![];
    let mut token: Option<String> = None;
    for _ in 0..RECONCILE_MAX_PAGES {
        let (objects, next) = b
            .list_page(prefix, token.as_deref(), RECONCILE_PAGE)
            .await?;
        all.extend(objects);
        // A store that hands back the same token again would loop forever.
        match next {
            Some(n) if token.as_deref() != Some(n.as_str()) => token = Some(n),
            _ => break,
        }
    }
    Ok(all)
}

/// Compares this server's own key prefixes with the database and quarantines what nothing owns
/// (no file, blob, upload, upload target or tombstone): it catches what a lost race left behind,
/// such as a slow signed PUT that landed after its tombstone was swept. Off unless
/// `<SLUG>_RECONCILE_BUCKET` is set. Guards, in order:
///
/// - An ownership marker (`OWNER_MARKER`) holds this server's id and its database epoch. With no
///   marker, the run writes one and stops. A marker for another server, or another epoch (the
///   database was restored from a copy older than the last run), stops every run until a person
///   removes it. Each completed run moves the epoch on.
/// - Only objects last written a day before `now`, and before the newest database row, count.
/// - More than `RECONCILE_MAX_CANDIDATES` candidates, or more than `RECONCILE_MAX_PERCENT` of the
///   objects listed, stops the run.
/// - Keys are compared after percent-decoding and NFC, and checked again exactly before moving.
/// - Nothing is deleted outright: a candidate is copied under `TRASH_PREFIX` and then removed,
///   and trash older than `TRASH_DAYS` is deleted by a later run.
pub async fn reconcile_bucket_once(s: &AppState, now: chrono::DateTime<chrono::Utc>) -> Reconciled {
    match reconcile(s, now).await {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("bucket reconciliation: {}", e.message);
            Reconciled::Failed
        }
    }
}

async fn reconcile(s: &AppState, now: chrono::DateTime<chrono::Utc>) -> ApiResult<Reconciled> {
    let b = s.storage()?;
    let epoch = reconcile_epoch(s).await?;
    let Some(found) = b.get_small(OWNER_MARKER, 64 * 1024).await? else {
        b.put_small(OWNER_MARKER, marker_bytes(s, epoch), "application/json")
            .await?;
        tracing::info!("bucket reconciliation: wrote the ownership marker; the next run compares");
        return Ok(Reconciled::MarkerWritten);
    };
    let ours = OwnerMarker {
        server_id: s.server_id.clone(),
        epoch,
    };
    if serde_json::from_slice::<OwnerMarker>(&found).ok().as_ref() != Some(&ours) {
        tracing::error!(
            "bucket reconciliation refused: {OWNER_MARKER} names another server or another state of this database (a restore, or a second server on the same prefix). Nothing was removed. If this database is the current one and alone on this prefix, delete {OWNER_MARKER}"
        );
        return Ok(Reconciled::MarkerMismatch);
    }

    // Trash past its time goes first; it is ours whatever the database says now.
    let trash_cutoff = now - chrono::Duration::days(TRASH_DAYS);
    let mut purged = 0;
    for o in list_all(&b, TRASH_PREFIX).await? {
        if modified_before(o.modified.as_deref(), trash_cutoff) {
            match b.delete(&o.path).await {
                Ok(()) => purged += 1,
                Err(e) => tracing::warn!("deleting trashed object {}: {}", o.path, e.message),
            }
        }
    }

    let Some(newest) = newest_row(s).await? else {
        // An empty database owns nothing it could compare: never treat the bucket as garbage.
        return Ok(Reconciled::Done {
            quarantined: 0,
            purged,
        });
    };
    let cutoff = (now - chrono::Duration::days(1)).min(newest);
    let owned = owned_keys(s).await?;
    let is_owned = |key: &str| {
        owned.contains(&normalize_key(key))
            || owned.contains(&normalize_key(&key.replace('+', " ")))
    };
    let mut listed = 0;
    let mut candidates = vec![];
    for prefix in RECONCILED_PREFIXES {
        let objects = list_all(&b, prefix).await?;
        listed += objects.len();
        candidates.extend(
            objects
                .into_iter()
                .filter(|o| modified_before(o.modified.as_deref(), cutoff) && !is_owned(&o.path)),
        );
    }
    if candidates.len() > RECONCILE_MAX_CANDIDATES
        || candidates.len() * 100 > listed * RECONCILE_MAX_PERCENT
    {
        tracing::warn!(
            "bucket reconciliation stopped: {} of {listed} objects look unowned, more than {RECONCILE_MAX_CANDIDATES} or {RECONCILE_MAX_PERCENT}%. Nothing was moved; check that this database is current and that no other server uses this prefix",
            candidates.len()
        );
        return Ok(Reconciled::TooMany {
            candidates: candidates.len(),
            listed,
        });
    }

    let mut quarantined = 0;
    for o in candidates {
        if o.size.is_none_or(|n| n > COPY_MAX_BYTES) {
            tracing::warn!(
                "unowned object {} is too large to quarantine; left in place",
                o.path
            );
            continue;
        }
        let _gate = s.media_gate.lock().await;
        if owns_exactly(s, &o.path).await? {
            continue;
        }
        let trash = format!("{TRASH_PREFIX}{}", o.path);
        // A key the store doesn't hold under this exact name fails to copy, and stays.
        if let Err(e) = b.copy(&o.path, &trash).await {
            tracing::warn!("quarantining unowned object {}: {}", o.path, e.message);
            continue;
        }
        match b.delete(&o.path).await {
            Ok(()) => {
                tracing::info!("quarantined unowned object {} to {trash}", o.path);
                quarantined += 1;
            }
            Err(e) => tracing::warn!("removing quarantined object {}: {}", o.path, e.message),
        }
    }

    // The marker moves first: if the database write then fails, runs stop rather than trust it.
    b.put_small(OWNER_MARKER, marker_bytes(s, epoch + 1), "application/json")
        .await?;
    sqlx::query("UPDATE settings SET value = ? WHERE key = 'reconcile_epoch'")
        .bind((epoch + 1).to_string())
        .execute(&s.db)
        .await?;
    Ok(Reconciled::Done {
        quarantined,
        purged,
    })
}

/// Removes a bucket blob when no record references it anymore.
pub async fn remove_unreferenced_bucket_blob(s: &AppState, sha: &str) -> ApiResult<()> {
    let n: i64 = sqlx::query_scalar(
        "SELECT (SELECT COUNT(*) FROM media WHERE thumbnail_sha256 = ?1)
              + (SELECT COUNT(*) FROM floor_plans WHERE image_sha256 = ?1)
              + (SELECT COUNT(*) FROM settings WHERE key IN ('retired_org_image', 'org_logo_light', 'org_logo_dark', 'org_icon_light', 'org_icon_dark') AND value = ?1)
              + (SELECT COUNT(*) FROM settings, json_each(settings.value, '$.logos') l
                  WHERE settings.key = 'org_brand' AND l.value ->> '$.sha256' = ?1)
              + (SELECT COUNT(*) FROM spaces WHERE logo_light_sha256 = ?1 OR logo_dark_sha256 = ?1)",
    )
    .bind(sha)
    .fetch_one(&s.db)
    .await?;
    if n == 0 && bucket_blob_known(s, sha).await? {
        delete_bucket_blob(s, sha).await?;
    }
    Ok(())
}

/// Remove unreferenced bucket blobs older than 24 hours.
pub async fn sweep_bucket_blobs_once(s: &AppState) {
    let cutoff = crate::limits::days_ago(1);
    let stale: Vec<String> = match sqlx::query_scalar(
        "SELECT b.sha256 FROM bucket_blobs b
         WHERE b.created_at < ?
           AND NOT EXISTS (SELECT 1 FROM media m WHERE m.thumbnail_sha256 = b.sha256)
           AND NOT EXISTS (SELECT 1 FROM floor_plans f WHERE f.image_sha256 = b.sha256)
           AND NOT EXISTS (SELECT 1 FROM settings WHERE key IN ('retired_org_image', 'org_logo_light', 'org_logo_dark', 'org_icon_light', 'org_icon_dark') AND value = b.sha256)
           AND NOT EXISTS (SELECT 1 FROM settings st, json_each(st.value, '$.logos') l
                           WHERE st.key = 'org_brand' AND l.value ->> '$.sha256' = b.sha256)
           AND NOT EXISTS (SELECT 1 FROM spaces sp WHERE sp.logo_light_sha256 = b.sha256 OR sp.logo_dark_sha256 = b.sha256)",
    )
    .bind(&cutoff)
    .fetch_all(&s.db)
    .await
    {
        Ok(rows) => rows,
        Err(_) => return,
    };
    for sha in stale {
        let _ = delete_bucket_blob(s, &sha).await;
    }
}
