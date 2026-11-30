use crate::error::ApiQuery;
use std::collections::{HashMap, HashSet};

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::{
    access,
    auth::Principal,
    error::{ApiError, ApiJson, ApiResult},
    models::{
        Bed, ItemKind, Playlist, PlaylistDefaults, PlaylistInput, PlaylistItem, PlaylistRow,
        PlaylistUpdate, PLAYLIST_COLUMNS,
    },
    reach::{self, World},
    schedule,
    state::AppState,
    util::{new_id, now},
};

#[derive(Deserialize)]
pub struct ListQuery {
    team_id: Option<String>,
    scope: Option<String>,
}

#[derive(Serialize)]
pub struct Summary {
    id: String,
    team_ids: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    folder_id: Option<String>,
    content_group_ids: Vec<String>,
    name: String,
    version: i64,
    item_count: i64,
    total_bytes: i64,
    updated_at: String,
}

pub async fn list(
    State(s): State<AppState>,
    p: Principal,
    ApiQuery(q): ApiQuery<ListQuery>,
) -> ApiResult<Json<Vec<Summary>>> {
    let all = summaries(&s, q.team_id.as_deref()).await?;
    let wide = match q.scope.as_deref() {
        None | Some("mine") => false,
        Some("visible") => true,
        Some(_) => {
            return Err(
                ApiError::bad_request("scope must be mine or visible").because("scope_invalid")
            )
        }
    };
    let w = if wide {
        Some(World::load(&s).await?)
    } else {
        None
    };
    Ok(Json(
        all.into_iter()
            .filter(|r| {
                access::can_view_playlist_teams(&p, &r.team_ids)
                    || w.as_ref()
                        .is_some_and(|w| access::can_see_playlist(&p, w, &r.id))
            })
            .collect(),
    ))
}

async fn content_group_ids(s: &AppState, playlist: &str) -> ApiResult<Vec<String>> {
    let rows: Vec<(String,)> =
        sqlx::query_as("SELECT content_group_id FROM playlist_content_groups WHERE playlist_id = ? ORDER BY content_group_id").bind(playlist).fetch_all(&s.db).await?;
    Ok(rows.into_iter().map(|(t,)| t).collect())
}

async fn team_ids(s: &AppState, playlist: &str) -> ApiResult<Vec<String>> {
    let rows: Vec<(String,)> =
        sqlx::query_as("SELECT team_id FROM playlist_teams WHERE playlist_id = ? ORDER BY team_id")
            .bind(playlist)
            .fetch_all(&s.db)
            .await?;
    Ok(rows.into_iter().map(|(t,)| t).collect())
}

pub async fn summaries(s: &AppState, team_id: Option<&str>) -> ApiResult<Vec<Summary>> {
    let rows: Vec<(String, String, Option<String>, String, i64, i64, i64, String, Option<String>)> = sqlx::query_as(
        "SELECT p.id, (SELECT json_group_array(team_id) FROM (SELECT team_id FROM playlist_teams WHERE playlist_id = p.id ORDER BY team_id)),
                p.folder_id, p.name, p.version, json_array_length(p.items),
                COALESCE((SELECT SUM(m.size) FROM playlist_media pm JOIN media m ON m.id = pm.media_id
                          WHERE pm.playlist_id = p.id), 0),
                p.updated_at,
                (SELECT json_group_array(content_group_id) FROM (SELECT content_group_id FROM playlist_content_groups WHERE playlist_id = p.id ORDER BY content_group_id))
         FROM playlists p WHERE (?1 IS NULL OR EXISTS (SELECT 1 FROM playlist_teams pt WHERE pt.playlist_id = p.id AND pt.team_id = ?1))
         ORDER BY p.name",
    )
    .bind(team_id)
    .fetch_all(&s.db)
    .await?;
    Ok(rows
        .into_iter()
        .map(
            |(
                id,
                teams,
                folder_id,
                name,
                version,
                item_count,
                total_bytes,
                updated_at,
                content_groups,
            )| Summary {
                id,
                team_ids: serde_json::from_str(&teams).unwrap_or_default(),
                folder_id,
                content_group_ids: content_groups
                    .and_then(|t| serde_json::from_str(&t).ok())
                    .unwrap_or_default(),
                name,
                version,
                item_count,
                total_bytes,
                updated_at,
            },
        )
        .collect())
}

pub async fn fetch(s: &AppState, id: &str) -> ApiResult<Playlist> {
    let row: Option<PlaylistRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {PLAYLIST_COLUMNS} FROM playlists WHERE id = ?"
    )))
    .bind(id)
    .fetch_optional(&s.db)
    .await?;
    let row = row.ok_or_else(ApiError::not_found)?;
    let content_groups = content_group_ids(s, id).await?;
    let teams = team_ids(s, id).await?;
    Ok(row.into_playlist(content_groups, teams)?)
}

pub async fn get(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<Json<Playlist>> {
    let pl = fetch(&s, &id).await?;
    if !access::can_view_playlist_teams(&p, &pl.team_ids) {
        let w = World::load(&s).await?;
        if !access::can_see_playlist(&p, &w, &pl.id) {
            return Err(access::playlist_not_visible(&pl.id));
        }
    }
    Ok(Json(pl))
}

/// A playlist's folder is one of its teams' folders.
async fn check_folder(s: &AppState, team_ids: &[String], folder: Option<&str>) -> ApiResult<()> {
    let Some(f) = folder else { return Ok(()) };
    let found: Option<(String,)> =
        sqlx::query_as("SELECT team_id FROM playlist_folders WHERE id = ?")
            .bind(f)
            .fetch_optional(&s.db)
            .await?;
    match found {
        Some((team,)) if team_ids.contains(&team) => Ok(()),
        _ => Err(
            ApiError::unprocessable("invalid_folder", "folder does not exist in the team")
                .because("folder_unknown"),
        ),
    }
}

#[derive(Deserialize)]
pub struct PlaylistPatch {
    folder_id: Option<String>,
}

pub async fn patch(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<PlaylistPatch>,
) -> ApiResult<Json<Playlist>> {
    let current = fetch(&s, &id).await?;
    access::require_edit_playlist_teams(&p, &current.team_ids, Some(&id))?;
    check_folder(&s, &current.team_ids, input.folder_id.as_deref()).await?;
    sqlx::query("UPDATE playlists SET folder_id = ? WHERE id = ?")
        .bind(&input.folder_id)
        .bind(&id)
        .execute(&s.db)
        .await?;
    s.notify_screens_for_playlist(&id, current.version).await;
    Ok(Json(fetch(&s, &id).await?))
}

#[derive(Deserialize)]
pub struct ContentGroupIds {
    content_group_ids: Vec<String>,
}

pub async fn put_content_groups(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<ContentGroupIds>,
) -> ApiResult<Json<Value>> {
    let current = fetch(&s, &id).await?;
    access::require_edit_playlist_teams(&p, &current.team_ids, Some(&id))?;
    let content_groups = reach::check_content_groups(&s, &input.content_group_ids).await?;
    let w = World::load(&s).await?;
    if !p.server_admin {
        if let Some(t) = content_groups
            .iter()
            .find(|t| !current.team_ids.iter().any(|team| w.team_holds(team, t)))
        {
            return Err(ApiError::unprocessable(
                "invalid_content_group",
                format!("content group {t} is not held by any of the playlist's teams"),
            )
            .because("content_group_not_held")
            .with("content_group", t));
        }
    }
    let before = w.playlist_screens(&id);
    let mut tx = s.db.begin().await?;
    sqlx::query("DELETE FROM playlist_content_groups WHERE playlist_id = ?")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    for t in &content_groups {
        sqlx::query(
            "INSERT INTO playlist_content_groups (playlist_id, content_group_id) VALUES (?, ?)",
        )
        .bind(&id)
        .bind(t)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    let clashes = schedule::refresh_clashes(&s, Some(&p)).await?;
    let w = World::load(&s).await?;
    let mut warnings = vec![];
    let mut touched: Vec<String> = before;
    touched.extend(w.playlist_screens(&id));
    touched.sort();
    touched.dedup();
    for screen in &touched {
        let row = super::screens::fetch_row(&s, screen).await?;
        if row.fallback_playlist_id.as_deref() == Some(id.as_str())
            || row.override_playlist_id.as_deref() == Some(id.as_str())
        {
            warnings.extend(super::screens::availability_warnings(&w, &row));
        }
        s.notify_manifest(row.node_id.as_deref(), &row.id, current.version);
    }
    s.schedule_wake.notify_one();
    Ok(Json(
        json!({ "playlist": fetch(&s, &id).await?, "clashes": clashes, "warnings": warnings }),
    ))
}

/// Loads the known teams, then applies the sharing decision. Returned in the order given, without repeats.
async fn check_teams(
    s: &AppState,
    p: &Principal,
    ids: &[String],
    keep_own: bool,
    playlist: Option<&str>,
) -> ApiResult<Vec<String>> {
    let rows: Vec<(String,)> = sqlx::query_as("SELECT id FROM teams")
        .fetch_all(&s.db)
        .await?;
    let known: HashSet<String> = rows.into_iter().map(|(id,)| id).collect();
    access::check_playlist_teams(p, ids, &known, keep_own, playlist)
}

#[derive(Deserialize)]
pub struct TeamIdsBody {
    team_ids: Vec<String>,
}

/// Replaces the teams a playlist is shared with. The caller must edit one of the playlist's current teams and one of
/// the new ones, and the last team cannot be removed.
pub async fn put_teams(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(input): ApiJson<TeamIdsBody>,
) -> ApiResult<Json<Playlist>> {
    let current = fetch(&s, &id).await?;
    access::require_edit_playlist_teams(&p, &current.team_ids, Some(&id))?;
    let teams = check_teams(&s, &p, &input.team_ids, true, Some(&id)).await?;
    let mut tx = s.db.begin().await?;
    sqlx::query("DELETE FROM playlist_teams WHERE playlist_id = ?")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    for team in &teams {
        sqlx::query("INSERT INTO playlist_teams (playlist_id, team_id) VALUES (?, ?)")
            .bind(&id)
            .bind(team)
            .execute(&mut *tx)
            .await?;
    }
    // The folder belongs to one team: keep it only while that team is still on the playlist.
    let folder_team: Option<(String,)> = sqlx::query_as("SELECT f.team_id FROM playlists p JOIN playlist_folders f ON f.id = p.folder_id WHERE p.id = ?")
        .bind(&id)
        .fetch_optional(&mut *tx)
        .await?;
    if folder_team.is_some_and(|(t,)| !teams.contains(&t)) {
        sqlx::query("UPDATE playlists SET folder_id = NULL WHERE id = ?")
            .bind(&id)
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("UPDATE playlists SET home_team_id = ? WHERE id = ?")
        .bind(&teams[0])
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    for team in current.team_ids.iter().chain(teams.iter()) {
        schedule::broadcast_changed(&s, team);
    }
    Ok(Json(fetch(&s, &id).await?))
}

fn invalid(msg: impl Into<String>) -> ApiError {
    ApiError::unprocessable("invalid_playlist", msg)
}

async fn validate(
    s: &AppState,
    team_ids: &[String],
    existing: &HashSet<String>,
    defaults: &PlaylistDefaults,
    items: &mut [PlaylistItem],
    beds: &mut [Bed],
) -> ApiResult<()> {
    // Media already in the playlist always stays; adding media needs one of the playlist's teams on the media's library.
    let mut usable = HashSet::new();
    for team in team_ids {
        usable.extend(super::media::usable_by_team(s, team).await?);
    }
    let rows: Vec<(String, String, String, String)> = sqlx::query_as(
        "SELECT m.id, m.kind, m.library_id, l.name FROM media m JOIN libraries l ON l.id = m.library_id",
    )
    .fetch_all(&s.db)
    .await?;
    let library_of: HashMap<String, (String, String)> = rows
        .iter()
        .map(|(id, _, lib, name)| (id.clone(), (lib.clone(), name.clone())))
        .collect();
    let media: HashMap<String, (String, String)> = rows
        .into_iter()
        .filter(|(id, _, _, _)| usable.contains(id) || existing.contains(id))
        .map(|(id, kind, library_id, _)| (id, (kind, library_id)))
        .collect();
    let check = |id: &Uuid, kind: &str| -> ApiResult<()> {
        let key = id.to_string();
        match media.get(&key) {
            None => {
                let (library_id, library_name) = library_of.get(&key).cloned().unwrap_or_default();
                Err(access::media_not_addable(
                    &key,
                    &library_id,
                    &library_name,
                    team_ids,
                ))
            }
            Some((k, _)) if k == kind => Ok(()),
            Some((k, _)) => Err(invalid(format!("media {id} is {k}, expected {kind}"))
                .because("media_kind")
                .with("media", id)
                .with("kind", k)
                .with("expected", kind)),
        }
    };

    if defaults.transition.duration_ms > 10000 {
        return Err(
            invalid("transition duration_ms must be <= 10000").because("transition_too_long")
        );
    }
    let mut index: HashMap<Uuid, usize> = HashMap::new();
    for (i, item) in items.iter_mut().enumerate() {
        let id = *item.id.get_or_insert_with(Uuid::new_v4);
        if index.insert(id, i).is_some() {
            return Err(invalid(format!("duplicate item id {id}"))
                .because("item_repeated")
                .with("item_id", id));
        }
        match item.kind {
            ItemKind::Video | ItemKind::Image => {
                let m = item.media_id.as_ref().ok_or_else(|| {
                    invalid(format!("item {i} requires media_id"))
                        .because("item_needs_media")
                        .with("item", i)
                })?;
                check(
                    m,
                    if item.kind == ItemKind::Video {
                        "video"
                    } else {
                        "image"
                    },
                )?;
                if item.pages.is_some() {
                    return Err(invalid(format!("item {i} must not have pages"))
                        .because("item_has_pages")
                        .with("item", i));
                }
            }
            ItemKind::Sequence => {
                let pages = item.pages.as_ref().filter(|p| !p.is_empty());
                let pages = pages.ok_or_else(|| {
                    invalid(format!("item {i} requires pages"))
                        .because("item_needs_pages")
                        .with("item", i)
                })?;
                for m in pages {
                    check(m, "image")?;
                }
            }
        }
        if item.volume.is_some_and(|v| !(0.0..=1.0).contains(&v)) {
            return Err(invalid(format!("item {i} volume must be within 0..1"))
                .because("item_volume")
                .with("item", i));
        }
        if item
            .transition
            .as_ref()
            .is_some_and(|t| t.duration_ms > 10000)
        {
            return Err(
                invalid(format!("item {i} transition duration_ms must be <= 10000"))
                    .because("item_transition_too_long")
                    .with("item", i),
            );
        }
    }

    let mut ranges: Vec<(usize, usize)> = vec![];
    for (b, bed) in beds.iter_mut().enumerate() {
        bed.id.get_or_insert_with(Uuid::new_v4);
        if bed.tracks.is_empty() {
            return Err(invalid(format!("bed {b} requires at least one track"))
                .because("bed_needs_track")
                .with("bed", b));
        }
        for t in &bed.tracks {
            check(t, "audio")?;
        }
        for v in [bed.volume, bed.duck_volume] {
            if !(0.0..=1.0).contains(&v) {
                return Err(invalid(format!("bed {b} volumes must be within 0..1"))
                    .because("bed_volume")
                    .with("bed", b));
            }
        }
        let start = *index.get(&bed.start_item_id).ok_or_else(|| {
            invalid(format!("bed {b} start item unknown"))
                .because("bed_start_unknown")
                .with("bed", b)
        })?;
        let end = *index.get(&bed.end_item_id).ok_or_else(|| {
            invalid(format!("bed {b} end item unknown"))
                .because("bed_end_unknown")
                .with("bed", b)
        })?;
        if start > end {
            return Err(invalid(format!("bed {b} start item comes after end item"))
                .because("bed_reversed")
                .with("bed", b));
        }
        ranges.push((start, end));
    }
    ranges.sort();
    if ranges.windows(2).any(|w| w[1].0 <= w[0].1) {
        return Err(invalid("bed ranges overlap").because("beds_overlap"));
    }
    Ok(())
}

fn referenced_media(items: &[PlaylistItem], beds: &[Bed]) -> HashSet<String> {
    let mut set = HashSet::new();
    for item in items {
        set.extend(item.media_id.iter().map(|m| m.to_string()));
        set.extend(item.pages.iter().flatten().map(|m| m.to_string()));
    }
    for bed in beds {
        set.extend(bed.tracks.iter().map(|m| m.to_string()));
    }
    set
}

pub async fn create(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(mut input): ApiJson<PlaylistInput>,
) -> ApiResult<(StatusCode, Json<Playlist>)> {
    let teams = check_teams(&s, &p, &input.team_ids, false, None).await?;
    crate::limits::quota(
        &s,
        "SELECT COUNT(*) FROM playlists",
        crate::limits::MAX_PLAYLISTS,
        "playlists",
    )
    .await?;
    for team in &teams {
        crate::limits::quota_for_team(
            &s,
            &p,
            "SELECT COUNT(*) FROM playlist_teams WHERE team_id = ?",
            team,
            s.cfg.max_playlists_per_team,
            "playlists",
        )
        .await?;
    }
    if input.name.trim().is_empty() {
        return Err(ApiError::bad_request("name must not be empty").because("name_empty"));
    }
    let content_groups = reach::check_content_groups(&s, &input.content_group_ids).await?;
    let w = World::load(&s).await?;
    if !p.server_admin {
        if let Some(t) = content_groups
            .iter()
            .find(|t| !teams.iter().any(|team| w.team_holds(team, t)))
        {
            return Err(ApiError::unprocessable(
                "invalid_content_group",
                format!("content group {t} is not held by any of the playlist's teams"),
            )
            .because("content_group_not_held")
            .with("content_group", t));
        }
    }
    let defaults = input.defaults.take().unwrap_or_default();
    validate(
        &s,
        &teams,
        &HashSet::new(),
        &defaults,
        &mut input.items,
        &mut input.beds,
    )
    .await?;
    check_folder(&s, &teams, input.folder_id.as_deref()).await?;
    let id = new_id();
    let mut tx = s.db.begin().await?;
    sqlx::query(
        "INSERT INTO playlists (id, home_team_id, folder_id, name, version, loop, defaults, items, beds, updated_at, updated_by)
         VALUES (?, ?, ?, ?, 1, ?, ?, ?, ?, ?, ?)",
    )
    .bind(&id)
    .bind(&teams[0])
    .bind(&input.folder_id)
    .bind(input.name.trim())
    .bind(input.looping.unwrap_or(true))
    .bind(serde_json::to_string(&defaults)?)
    .bind(serde_json::to_string(&input.items)?)
    .bind(serde_json::to_string(&input.beds)?)
    .bind(now())
    .bind(&p.subject)
    .execute(&mut *tx)
    .await?;
    for team in &teams {
        sqlx::query("INSERT INTO playlist_teams (playlist_id, team_id) VALUES (?, ?)")
            .bind(&id)
            .bind(team)
            .execute(&mut *tx)
            .await?;
    }
    for content_group in &content_groups {
        sqlx::query(
            "INSERT INTO playlist_content_groups (playlist_id, content_group_id) VALUES (?, ?)",
        )
        .bind(&id)
        .bind(content_group)
        .execute(&mut *tx)
        .await?;
    }
    for m in referenced_media(&input.items, &input.beds) {
        sqlx::query("INSERT INTO playlist_media (playlist_id, media_id) VALUES (?, ?)")
            .bind(&id)
            .bind(m)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(fetch(&s, &id).await?)))
}

pub async fn update(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
    ApiJson(mut input): ApiJson<PlaylistUpdate>,
) -> ApiResult<Json<Playlist>> {
    let current = fetch(&s, &id).await?;
    access::require_edit_playlist_teams(&p, &current.team_ids, Some(&id))?;
    let conflict = |cur: &Playlist| -> ApiError {
        let mut e = ApiError::conflict(
            "version_conflict",
            "playlist was modified; base_version is stale",
        )
        .because("playlist");
        e.current = serde_json::to_value(cur).ok();
        e
    };
    if input.base_version != current.version {
        return Err(conflict(&current));
    }
    if input.name.trim().is_empty() {
        return Err(ApiError::bad_request("name must not be empty").because("name_empty"));
    }
    let existing: Vec<(String,)> =
        sqlx::query_as("SELECT media_id FROM playlist_media WHERE playlist_id = ?")
            .bind(&id)
            .fetch_all(&s.db)
            .await?;
    let existing: HashSet<String> = existing.into_iter().map(|(m,)| m).collect();
    validate(
        &s,
        &current.team_ids,
        &existing,
        &input.defaults,
        &mut input.items,
        &mut input.beds,
    )
    .await?;

    let mut tx = s.db.begin().await?;
    let res = sqlx::query(
        "UPDATE playlists SET name = ?, loop = ?, defaults = ?, items = ?, beds = ?, version = version + 1,
            updated_at = ?, updated_by = ? WHERE id = ? AND version = ?",
    )
    .bind(input.name.trim())
    .bind(input.looping)
    .bind(serde_json::to_string(&input.defaults)?)
    .bind(serde_json::to_string(&input.items)?)
    .bind(serde_json::to_string(&input.beds)?)
    .bind(now())
    .bind(&p.subject)
    .bind(&id)
    .bind(input.base_version)
    .execute(&mut *tx)
    .await?;
    if res.rows_affected() == 0 {
        drop(tx);
        return Err(conflict(&fetch(&s, &id).await?));
    }
    sqlx::query("DELETE FROM playlist_media WHERE playlist_id = ?")
        .bind(&id)
        .execute(&mut *tx)
        .await?;
    for m in referenced_media(&input.items, &input.beds) {
        sqlx::query("INSERT INTO playlist_media (playlist_id, media_id) VALUES (?, ?)")
            .bind(&id)
            .bind(m)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    crate::library::sweep_missing(&s).await?;
    let updated = fetch(&s, &id).await?;
    s.notify_screens_for_playlist(&updated.id, updated.version)
        .await;
    Ok(Json(updated))
}

pub async fn delete(
    State(s): State<AppState>,
    p: Principal,
    Path(id): Path<String>,
) -> ApiResult<StatusCode> {
    let current = fetch(&s, &id).await?;
    access::require_edit_playlist_teams(&p, &current.team_ids, Some(&id))?;
    let w = World::load(&s).await?;
    let affected = w.playlist_screens(&id);
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "UPDATE screens SET {} WHERE override_playlist_id = ?",
        schedule::CLEAR_OVERRIDE
    )))
    .bind(&id)
    .execute(&s.db)
    .await?;
    sqlx::query("DELETE FROM playlists WHERE id = ?")
        .bind(&id)
        .execute(&s.db)
        .await?;
    crate::library::sweep_missing(&s).await?;
    schedule::refresh_clashes(&s, Some(&p)).await?;
    schedule::notify_screens(&s).await;
    for team in &current.team_ids {
        schedule::broadcast_changed(&s, team);
    }
    for screen in affected {
        super::screens::broadcast_updated(&s, &screen).await;
    }
    Ok(StatusCode::NO_CONTENT)
}
