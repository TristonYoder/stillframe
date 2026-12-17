use crate::error::ApiQuery;
use std::collections::{HashMap, HashSet};

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    access,
    auth::{Principal, SpaceRole},
    error::{ApiError, ApiJson, ApiResult},
    library::{self, Tree},
    models::{
        Media, Soundtrack, SoundtrackInput, SoundtrackPatch, SoundtrackRow, SoundtrackUpdate,
        MEDIA_COLUMNS, SOUNDTRACK_COLUMNS,
    },
    schedule,
    state::AppState,
    util::{clean_name, new_id, now},
};

#[derive(Serialize, sqlx::FromRow)]
pub struct Summary {
    pub(super) id: String,
    space_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    folder_id: Option<String>,
    name: String,
    pub(super) version: i64,
    track_count: i64,
    updated_at: String,
    #[sqlx(skip)]
    access: &'static str,
}

pub(super) async fn summaries_for(s: &AppState, space_ids: &[String]) -> ApiResult<Vec<Summary>> {
    if space_ids.is_empty() {
        return Ok(vec![]);
    }
    let mut rows: Vec<Summary> = sqlx::query_as(
        "SELECT id, space_id, folder_id, name, version, json_array_length(tracks) AS track_count, updated_at
         FROM soundtracks WHERE space_id IN (SELECT value FROM json_each(?)) ORDER BY name",
    )
    .bind(serde_json::to_string(space_ids)?)
    .fetch_all(&s.db)
    .await?;
    for r in &mut rows {
        r.access = "view";
    }
    Ok(rows)
}

pub async fn list(
    State(s): State<AppState>,
    p: Principal,
    ApiQuery(q): ApiQuery<super::ListQuery>,
) -> ApiResult<Json<Vec<Summary>>> {
    super::assignments::require_user(&p)?;
    if let Some(space) = &q.space_id {
        access::require_space(&p, space, SpaceRole::Operator)?;
    }
    let mut rows: Vec<Summary> = sqlx::query_as(
        "SELECT id, space_id, folder_id, name, version, json_array_length(tracks) AS track_count, updated_at
         FROM soundtracks WHERE (?1 IS NULL OR space_id = ?1) ORDER BY name",
    )
    .bind(&q.space_id)
    .fetch_all(&s.db)
    .await?;
    rows.retain(|r| access::can_see_space(&p, &r.space_id));
    for r in &mut rows {
        r.access = access::content_access(&p, &r.space_id).as_str();
    }
    Ok(Json(rows))
}

pub async fn fetch(s: &AppState, id: &str) -> ApiResult<Soundtrack> {
    let row: Option<SoundtrackRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {SOUNDTRACK_COLUMNS} FROM soundtracks WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(&s.db)
    .await?;
    let row = row.ok_or_else(ApiError::not_found)?;
    Ok(row.into_soundtrack()?)
}

fn for_caller(p: &Principal, mut st: Soundtrack) -> Soundtrack {
    st.access = access::content_access(p, &st.space_id).as_str();
    st
}

/// A soundtrack the caller can see. Otherwise `soundtrack_not_visible`.
async fn visible(s: &AppState, p: &Principal, id: &str) -> ApiResult<Soundtrack> {
    super::assignments::require_user(p)?;
    match fetch(s, id).await {
        Ok(st) if access::can_see_space(p, &st.space_id) => Ok(for_caller(p, st)),
        Ok(_) => Err(access::soundtrack_not_visible(id)),
        Err(e) if e.status == StatusCode::NOT_FOUND => Err(access::soundtrack_not_visible(id)),
        Err(e) => Err(e),
    }
}

async fn editable(s: &AppState, p: &Principal, id: &str) -> ApiResult<Soundtrack> {
    let st = visible(s, p, id).await?;
    access::require_edit_soundtrack(p, &st.space_id, id)?;
    Ok(st)
}

pub async fn get(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<Json<Soundtrack>> {
    Ok(Json(visible(&s, &p, &id).await?))
}

/// A soundtrack's folder is one of its space's folders.
async fn check_folder(s: &AppState, space_id: &str, folder: Option<&str>) -> ApiResult<()> {
    let Some(f) = folder else { return Ok(()) };
    let found: Option<String> =
        sqlx::query_scalar("SELECT space_id FROM media_folders WHERE id = ?")
            .bind(f)
            .fetch_optional(&s.db)
            .await?;
    match found {
        Some(space) if space == space_id => Ok(()),
        _ => Err(
            ApiError::unprocessable("invalid_folder", "folder does not exist in the space")
                .because("folder_unknown"),
        ),
    }
}

fn invalid(msg: impl Into<String>) -> ApiError {
    ApiError::unprocessable("invalid_soundtrack", msg)
}

fn check_numbers(volume: f64, duck_volume: f64, fade_ms: i64) -> ApiResult<()> {
    if !(0.0..=1.0).contains(&volume) || !(0.0..=1.0).contains(&duck_volume) {
        return Err(
            invalid("volume and duck_volume must be within 0..1").because("soundtrack_volume")
        );
    }
    if !(0..=60000).contains(&fade_ms) {
        return Err(invalid("fade_ms must be within 0..60000").because("soundtrack_fade"));
    }
    Ok(())
}

/// Validates tracks are audio media available in `space_id`. `existing` are ids already held.
async fn validate_tracks(
    s: &AppState,
    space_id: &str,
    existing: &HashSet<String>,
    tracks: &[Uuid],
) -> ApiResult<()> {
    if tracks.is_empty() {
        return Err(
            invalid("soundtrack requires at least one track").because("soundtrack_needs_track")
        );
    }
    let rows: Vec<(String, String, String, bool)> =
        sqlx::query_as("SELECT id, kind, space_id, missing_at IS NOT NULL FROM media")
            .fetch_all(&s.db)
            .await?;
    let media: HashMap<String, (String, String)> = rows
        .into_iter()
        .filter(|(id, _, space, missing)| {
            let held = existing.contains(id);
            access::media_usable(space_id, space, held) && (held || !missing)
        })
        .map(|(id, kind, space, _)| (id, (kind, space)))
        .collect();
    for (i, t) in tracks.iter().enumerate() {
        let key = t.to_string();
        match media.get(&key) {
            None => {
                return Err(ApiError::unprocessable(
                    "invalid_soundtrack",
                    format!("track {i} is not available in the soundtrack's space"),
                )
                .because("soundtrack_track_invalid")
                .with("track", i)
                .with("media", *t));
            }
            Some((kind, _)) if kind == "audio" => {}
            Some((kind, _)) => {
                return Err(ApiError::unprocessable(
                    "invalid_soundtrack",
                    format!("track {i} must be audio"),
                )
                .because("soundtrack_track_invalid")
                .with("track", i)
                .with("media", *t)
                .with("kind", kind));
            }
        }
    }
    Ok(())
}

fn referenced_media(tracks: &[Uuid]) -> HashSet<String> {
    tracks.iter().map(|m| m.to_string()).collect()
}

struct NewSoundtrack<'a> {
    space_id: &'a str,
    folder_id: Option<&'a str>,
    name: &'a str,
    shuffle: bool,
    volume: f64,
    duck_volume: f64,
    fade_ms: i64,
    tracks: &'a [Uuid],
}

async fn insert(s: &AppState, p: &Principal, new: NewSoundtrack<'_>) -> ApiResult<String> {
    let id = new_id();
    let mut tx = s.db.begin().await?;
    sqlx::query(
        "INSERT INTO soundtracks (id, space_id, folder_id, name, version, shuffle, volume, duck_volume, fade_ms, tracks, updated_at, updated_by)
         VALUES (?, ?, ?, ?, 1, ?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(new.space_id)
    .bind(new.folder_id)
    .bind(new.name)
    .bind(new.shuffle)
    .bind(new.volume)
    .bind(new.duck_volume)
    .bind(new.fade_ms)
    .bind(serde_json::to_string(new.tracks)?)
    .bind(now())
    .bind(&p.subject)
    .execute(&mut *tx)
    .await?;
    for m in referenced_media(new.tracks) {
        sqlx::query("INSERT INTO soundtrack_media (soundtrack_id, media_id) VALUES (?, ?)")
            .bind(&id)
            .bind(m)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(id)
}

pub async fn create(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<SoundtrackInput>,
) -> ApiResult<(StatusCode, Json<Soundtrack>)> {
    super::assignments::require_user(&p)?;
    access::require_space(&p, &input.space_id, SpaceRole::Editor)?;
    library::space(&s, &input.space_id).await?;
    let name = clean_name(&input.name)?;
    let volume = input.volume.unwrap_or(0.8);
    let duck_volume = input.duck_volume.unwrap_or(0.2);
    let fade_ms = input.fade_ms.unwrap_or(1500);
    check_numbers(volume, duck_volume, fade_ms)?;
    check_folder(&s, &input.space_id, input.folder_id.as_deref()).await?;
    let gate = s.media_gate.lock().await;
    validate_tracks(&s, &input.space_id, &HashSet::new(), &input.tracks).await?;
    let id = insert(
        &s,
        &p,
        NewSoundtrack {
            space_id: &input.space_id,
            folder_id: input.folder_id.as_deref(),
            name: &name,
            shuffle: input.shuffle,
            volume,
            duck_volume,
            fade_ms,
            tracks: &input.tracks,
        },
    )
    .await?;
    drop(gate);
    schedule::notify_screens(&s).await;
    Ok((
        StatusCode::CREATED,
        Json(for_caller(&p, fetch(&s, &id).await?)),
    ))
}

async fn in_use(s: &AppState, id: &str) -> ApiResult<()> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT p.id, p.name FROM playlist_soundtracks ps
         JOIN playlists p ON p.id = ps.playlist_id
         WHERE ps.soundtrack_id = ? ORDER BY p.name, p.id",
    )
    .bind(id)
    .fetch_all(&s.db)
    .await?;
    if rows.is_empty() {
        return Ok(());
    }
    let list: Vec<serde_json::Value> = rows
        .iter()
        .map(|(id, name)| serde_json::json!({"id": id, "name": name}))
        .collect();
    Err(ApiError::conflict(
        "soundtrack_in_use",
        "soundtrack is used by playlists",
    )
    .with("playlists", list))
}

pub async fn patch(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<SoundtrackPatch>,
) -> ApiResult<Json<Soundtrack>> {
    let current = editable(&s, &p, &id).await?;
    check_folder(&s, &current.space_id, input.folder_id.as_deref()).await?;
    // Moving across spaces is blocked while referenced.
    let dest_space: Option<String> = match &input.folder_id {
        Some(f) => sqlx::query_scalar("SELECT space_id FROM media_folders WHERE id = ?")
            .bind(f)
            .fetch_optional(&s.db)
            .await?,
        None => Some(current.space_id.clone()),
    };
    if dest_space.as_deref() != Some(&current.space_id) {
        in_use(&s, &id).await?;
    }
    sqlx::query("UPDATE soundtracks SET folder_id = ? WHERE id = ?")
        .bind(&input.folder_id)
        .bind(&id)
        .execute(&s.db)
        .await?;
    schedule::notify_screens(&s).await;
    Ok(Json(for_caller(&p, fetch(&s, &id).await?)))
}

pub async fn update(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<SoundtrackUpdate>,
) -> ApiResult<Json<Soundtrack>> {
    let current = editable(&s, &p, &id).await?;
    let conflict = |cur: &Soundtrack| -> ApiError {
        let mut e = ApiError::conflict(
            "version_conflict",
            "soundtrack was modified; base_version is stale",
        )
        .because("soundtrack");
        e.current = serde_json::to_value(cur).ok();
        e
    };
    if input.base_version != current.version {
        return Err(conflict(&current));
    }
    let name = clean_name(&input.name)?;
    check_numbers(input.volume, input.duck_volume, input.fade_ms)?;
    let gate = s.media_gate.lock().await;
    let existing: HashSet<String> =
        sqlx::query_scalar("SELECT media_id FROM soundtrack_media WHERE soundtrack_id = ?")
            .bind(&id)
            .fetch_all(&s.db)
            .await?
            .into_iter()
            .collect();
    validate_tracks(&s, &current.space_id, &existing, &input.tracks).await?;
    let mut tx = s.db.begin().await?;
    let res = sqlx::query(
        "UPDATE soundtracks SET name = ?, shuffle = ?, volume = ?, duck_volume = ?, fade_ms = ?, tracks = ?, version = version + 1,
            updated_at = ?, updated_by = ? WHERE id = ? AND version = ?",
    )
    .bind(&name)
    .bind(input.shuffle)
    .bind(input.volume)
    .bind(input.duck_volume)
    .bind(input.fade_ms)
    .bind(serde_json::to_string(&input.tracks)?)
    .bind(now())
    .bind(&p.subject)
    .bind(&id)
    .bind(input.base_version)
    .execute(&mut *tx)
    .await?;
    if res.rows_affected() == 0 {
        drop(tx);
        return Err(conflict(&for_caller(&p, fetch(&s, &id).await?)));
    }
    sqlx::query("DELETE FROM soundtrack_media WHERE soundtrack_id = ?")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    for m in referenced_media(&input.tracks) {
        sqlx::query("INSERT INTO soundtrack_media (soundtrack_id, media_id) VALUES (?, ?)")
            .bind(&id)
            .bind(m)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    drop(gate);
    library::sweep_missing(&s).await?;
    schedule::notify_screens(&s).await;
    Ok(Json(for_caller(&p, fetch(&s, &id).await?)))
}

#[derive(Deserialize)]
pub struct CopyInput {
    space_id: String,
    folder_id: Option<String>,
    name: Option<String>,
}

/// A folder name made from a soundtrack's name.
fn folder_name(name: &str) -> String {
    let mut n: String = name
        .replace(['/', '\\', '\0'], "-")
        .trim()
        .trim_start_matches('.')
        .to_string();
    let mut cut = n.len().min(200);
    while !n.is_char_boundary(cut) {
        cut -= 1;
    }
    n.truncate(cut);
    if library::check_name(&n).is_err() {
        return "Copied".into();
    }
    n.trim().to_string()
}

/// Top-level media folder with this name, created if it isn't there.
async fn landing_folder(s: &AppState, space_id: &str, name: &str) -> ApiResult<String> {
    let found: Option<String> = sqlx::query_scalar(
        "SELECT id FROM media_folders WHERE space_id = ? AND parent_id IS NULL AND name = ? COLLATE NOCASE",
    )
    .bind(space_id)
    .bind(name)
    .fetch_optional(&s.db)
    .await?;
    if let Some(id) = found {
        return Ok(id);
    }
    crate::limits::quota(
        s,
        "SELECT COUNT(*) FROM media_folders",
        crate::limits::MAX_MEDIA_FOLDERS,
        "media folders",
    )
    .await?;
    let id = new_id();
    sqlx::query("INSERT INTO media_folders (id, space_id, name, created_at) VALUES (?, ?, ?, ?)")
        .bind(&id)
        .bind(space_id)
        .bind(name)
        .bind(now())
        .execute(&s.db)
        .await?;
    Ok(id)
}

/// Copies a soundtrack's tracks into `dest_space`, reusing held objects.
async fn copy_tracks(
    s: &AppState,
    p: &Principal,
    source: &Soundtrack,
    dest_space: &crate::library::SpaceRow,
) -> ApiResult<Vec<Uuid>> {
    let used: Vec<Media> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {MEDIA_COLUMNS} FROM media WHERE id IN (SELECT media_id FROM soundtrack_media WHERE soundtrack_id = ?)
         ORDER BY path"
    )))
    .bind(&source.id)
    .fetch_all(&s.db)
    .await?;
    let missing: HashSet<String> = used
        .iter()
        .filter(|m| m.missing_at.is_some())
        .map(|m| m.id.clone())
        .collect();
    let mut map: HashMap<String, String> = HashMap::new();
    let mut to_copy: Vec<&Media> = vec![];
    let mut new_bytes: HashMap<&str, i64> = HashMap::new();
    for m in used.iter().filter(|m| m.missing_at.is_none()) {
        if !access::can_see_space(p, &m.space_id) {
            return Err(access::media_not_addable(&m.id, &dest_space.id));
        }
        let held: Option<String> = sqlx::query_scalar(
            "SELECT id FROM media WHERE space_id = ? AND object_key = ? AND missing_at IS NULL
             ORDER BY id != ?, created_at LIMIT 1",
        )
        .bind(&dest_space.id)
        .bind(&m.object_key)
        .bind(&m.id)
        .fetch_optional(&s.db)
        .await?;
        match held {
            Some(held) => {
                map.insert(m.id.clone(), held);
            }
            None => {
                new_bytes.insert(&m.object_key, m.size);
                to_copy.push(m);
            }
        }
    }
    if !to_copy.is_empty() {
        library::ensure_space(s, dest_space, new_bytes.values().sum()).await?;
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media")
            .fetch_one(&s.db)
            .await?;
        let mine: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM media WHERE created_by = ?")
            .bind(p.person())
            .fetch_one(&s.db)
            .await?;
        let adding = to_copy.len() as i64;
        let over = [
            (count, crate::limits::MAX_MEDIA),
            (mine, s.cfg.max_media_per_person),
        ]
        .into_iter()
        .find(|(held, max)| held + adding > *max);
        if let Some((_, max)) = over {
            return Err(ApiError::unprocessable(
                "quota_exceeded",
                "the copy would make too many media files",
            )
            .with("what", "media files")
            .with("max", max));
        }
        crate::limits::charge_rows(s, p, to_copy.len())?;
        let folder = landing_folder(s, &dest_space.id, &folder_name(&source.name)).await?;
        let tree = Tree::load(s).await?;
        let path = tree.path(&folder);
        let mut by_key: HashMap<&str, String> = HashMap::new();
        for m in to_copy {
            let new = match by_key.get(m.object_key.as_str()) {
                Some(new) => new.clone(),
                None => super::media::copy_row(s, p, m, &dest_space.id, &folder, &path).await?,
            };
            by_key.insert(&m.object_key, new.clone());
            map.insert(m.id.clone(), new);
        }
        library::notify_media_changed(s, &dest_space.id, Some(&folder));
    }
    let mut tracks = vec![];
    for t in &source.tracks {
        if missing.contains(&t.to_string()) {
            continue;
        }
        let new = map
            .get(&t.to_string())
            .and_then(|n| Uuid::parse_str(n).ok())
            .ok_or_else(|| access::media_not_addable(&t.to_string(), &dest_space.id))?;
        tracks.push(new);
    }
    Ok(tracks)
}

/// Copies a soundtrack into another space for playlist copy. Reuses `cache`.
pub async fn copy_for_playlist(
    s: &AppState,
    p: &Principal,
    soundtrack_id: &str,
    dest_space_id: &str,
    cache: &mut HashMap<String, String>,
) -> ApiResult<String> {
    if let Some(id) = cache.get(soundtrack_id) {
        return Ok(id.clone());
    }
    let source = visible(s, p, soundtrack_id).await?;
    if source.space_id == dest_space_id {
        cache.insert(soundtrack_id.to_string(), soundtrack_id.to_string());
        return Ok(soundtrack_id.to_string());
    }
    let space = library::space(s, dest_space_id).await?;
    let tracks = copy_tracks(s, p, &source, &space).await?;
    validate_tracks(s, &space.id, &HashSet::new(), &tracks).await?;
    let new = insert(
        s,
        p,
        NewSoundtrack {
            space_id: &space.id,
            folder_id: None,
            name: &source.name,
            shuffle: source.shuffle,
            volume: source.volume,
            duck_volume: source.duck_volume,
            fade_ms: source.fade_ms,
            tracks: &tracks,
        },
    )
    .await?;
    cache.insert(soundtrack_id.to_string(), new.clone());
    Ok(new)
}

/// Copies a soundtrack and its audio files, reusing objects the destination holds.
pub async fn copy(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<CopyInput>,
) -> ApiResult<(StatusCode, Json<Soundtrack>)> {
    visible(&s, &p, &id).await?;
    access::require_space(&p, &input.space_id, SpaceRole::Editor)?;
    let space = library::space(&s, &input.space_id).await?;
    check_folder(&s, &space.id, input.folder_id.as_deref()).await?;
    let name = match &input.name {
        Some(n) => clean_name(n)?,
        None => visible(&s, &p, &id).await?.name,
    };
    let gate = s.media_gate.lock().await;
    let source = visible(&s, &p, &id).await?;
    let tracks = copy_tracks(&s, &p, &source, &space).await?;
    validate_tracks(&s, &space.id, &HashSet::new(), &tracks).await?;
    let new = insert(
        &s,
        &p,
        NewSoundtrack {
            space_id: &space.id,
            folder_id: input.folder_id.as_deref(),
            name: &name,
            shuffle: source.shuffle,
            volume: source.volume,
            duck_volume: source.duck_volume,
            fade_ms: source.fade_ms,
            tracks: &tracks,
        },
    )
    .await?;
    drop(gate);
    schedule::notify_screens(&s).await;
    Ok((
        StatusCode::CREATED,
        Json(for_caller(&p, fetch(&s, &new).await?)),
    ))
}

pub async fn delete(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    editable(&s, &p, &id).await?;
    in_use(&s, &id).await?;
    sqlx::query("DELETE FROM soundtracks WHERE id = ?")
        .bind(&id)
        .execute(&s.db)
        .await?;
    library::sweep_missing(&s).await?;
    schedule::notify_screens(&s).await;
    Ok(StatusCode::NO_CONTENT)
}
