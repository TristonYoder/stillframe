use crate::error::ApiQuery;
use std::collections::{HashMap, HashSet};

use axum::{
    extract::{Path, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{
    access,
    auth::Principal,
    error::{ApiError, ApiJson, ApiResult},
    models::{
        CueMode, ItemKind, Media, Output, Playlist, Screen, ScreenRow, Soundtrack, MEDIA_COLUMNS,
        SCREEN_COLUMNS,
    },
    notices::Actor,
    reach::World,
    schedule,
    state::AppState,
    util::{new_id, now, sha256_hex},
};

pub(super) fn device_node(p: &Principal) -> ApiResult<&str> {
    match (&p.node_id, p.is_device()) {
        (Some(id), true) => Ok(id),
        _ => Err(ApiError::unauthorized()),
    }
}

/// Screen for a device call. `screen_id` defaults to the node's only screen.
/// Explicit `screen_id` must match an allowed screen. Guests can access only theirs.
async fn device_screen(
    s: &AppState,
    p: &Principal,
    explicit: Option<&str>,
) -> ApiResult<ScreenRow> {
    if let Some(gid) = &p.guest_screen_id {
        let id = explicit.unwrap_or(gid.as_str());
        if id != gid {
            return Err(ApiError::not_found());
        }
        return super::screens::fetch_row(s, id).await;
    }
    let node_id = device_node(p)?;
    if let Some(id) = explicit {
        let row = super::screens::fetch_row(s, id).await?;
        return if row.node_id.as_deref() == Some(node_id) {
            Ok(row)
        } else {
            Err(ApiError::not_found())
        };
    }
    let mut rows: Vec<ScreenRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {SCREEN_COLUMNS} FROM screens WHERE node_id = ? LIMIT 2"
    )))
    .bind(node_id)
    .fetch_all(&s.db)
    .await?;
    if rows.len() == 1 {
        Ok(rows.remove(0))
    } else {
        Err(ApiError::unprocessable(
            "screen_id_required",
            "screen_id is required unless the node has exactly one screen",
        ))
    }
}

/// Like `device_screen`, plus screens with `control`. Confidence-only targets are 403.
/// Unrelated screens are 404. Guests can access only their one screen.
async fn controlled_screen(
    s: &AppState,
    p: &Principal,
    explicit: Option<&str>,
) -> ApiResult<ScreenRow> {
    if let Some(gid) = &p.guest_screen_id {
        let id = explicit.unwrap_or(gid.as_str());
        if id != gid {
            return Err(ApiError::not_found());
        }
        return super::screens::fetch_row(s, id).await;
    }
    let node_id = device_node(p)?;
    if let Some(id) = explicit {
        let row = super::screens::fetch_row(s, id).await?;
        if row.node_id.as_deref() == Some(node_id)
            || crate::assignments::targets(s, node_id, id, false).await?
        {
            return Ok(row);
        }
        return Err(
            if crate::assignments::targets(s, node_id, id, true).await? {
                ApiError::forbidden()
            } else {
                ApiError::not_found()
            },
        );
    }
    device_screen(s, p, None).await
}

/// A logo pair as the apps read it. Only sides that are set are included.
fn logo_pair(light: Option<&String>, dark: Option<&String>) -> Option<serde_json::Value> {
    if light.is_none() && dark.is_none() {
        return None;
    }
    let mut v = serde_json::Map::new();
    if let Some(sha) = light {
        v.insert("light".into(), json!(sha));
    }
    if let Some(sha) = dark {
        v.insert("dark".into(), json!(sha));
    }
    Some(serde_json::Value::Object(v))
}

/// Theme for a screen. One space uses its own if set. Several spaces use the org's.
pub async fn theme_for(s: &AppState, space_ids: &[String]) -> ApiResult<String> {
    if let [only] = space_ids {
        let own: Option<Option<String>> =
            sqlx::query_scalar("SELECT theme FROM spaces WHERE id = ?")
                .bind(only)
                .fetch_optional(&s.db)
                .await?;
        if let Some(theme) = own.flatten() {
            return Ok(theme);
        }
    }
    Ok(s.org_theme())
}

/// Returns org and per-space logo pairs with `light`/`dark` shas, omitting unset logos.
/// Sha values can be fetched from `/v1/blobs/{sha}`. The Player chooses which to show.
pub async fn logos_json(s: &AppState, space_ids: &[String]) -> ApiResult<serde_json::Value> {
    let (light, dark) = s.org_logos();
    let rows: Vec<(String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT id, logo_light_sha256, logo_dark_sha256 FROM spaces
         WHERE id IN (SELECT value FROM json_each(?)) ORDER BY id",
    )
    .bind(serde_json::to_string(space_ids)?)
    .fetch_all(&s.db)
    .await?;
    let mut spaces = serde_json::Map::new();
    for (id, light, dark) in &rows {
        if let Some(pair) = logo_pair(light.as_ref(), dark.as_ref()) {
            spaces.insert(id.clone(), pair);
        }
    }
    let mut out = serde_json::Map::new();
    if let Some(pair) = logo_pair(light.as_ref(), dark.as_ref()) {
        out.insert("org".into(), pair);
    }
    out.insert("spaces".into(), serde_json::Value::Object(spaces));
    Ok(serde_json::Value::Object(out))
}

#[derive(Deserialize)]
pub struct ScreenQuery {
    screen_id: Option<String>,
}

#[derive(Serialize)]
pub struct PickerNode {
    kind: &'static str,
    id: String,
    name: String,
    /// Playlists: the number of items.
    #[serde(skip_serializing_if = "Option::is_none")]
    item_count: Option<i64>,
    /// Folders and spaces: every playlist below, at any depth.
    #[serde(skip_serializing_if = "Option::is_none")]
    playlist_count: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    children: Option<Vec<PickerNode>>,
}

impl PickerNode {
    fn branch(kind: &'static str, id: String, name: String, children: Vec<PickerNode>) -> Self {
        let playlist_count = children
            .iter()
            .map(|c| {
                if c.kind == "playlist" {
                    1
                } else {
                    c.playlist_count.unwrap_or(0)
                }
            })
            .sum();
        PickerNode {
            kind,
            id,
            name,
            item_count: None,
            playlist_count: Some(playlist_count),
            children: Some(children),
        }
    }
}

/// Space → folder → playlist tree. Only non-empty branches. Spaces stay top.
/// Single-child folders collapse.
pub async fn picker(s: &AppState, w: &World, screen_id: &str) -> ApiResult<Vec<PickerNode>> {
    let available: HashSet<String> = w.available_on(screen_id).into_iter().collect();
    if available.is_empty() {
        return Ok(vec![]);
    }
    let spaces = w.spaces_of(screen_id);
    let space_json = serde_json::to_string(&spaces)?;
    let playlists: Vec<(String, String, Option<String>, String, i64)> = sqlx::query_as(
        "SELECT id, space_id, folder_id, name, json_array_length(items) FROM playlists WHERE space_id IN (SELECT value FROM json_each(?1)) ORDER BY name, id",
    )
    .bind(&space_json)
    .fetch_all(&s.db)
    .await?;
    let playlists: Vec<_> = playlists
        .into_iter()
        .filter(|p| available.contains(&p.0))
        .collect();
    let folders: Vec<(String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT id, space_id, parent_id, name FROM media_folders WHERE space_id IN (SELECT value FROM json_each(?1)) ORDER BY position, name, id",
    )
    .bind(&space_json)
    .fetch_all(&s.db)
    .await?;

    fn level(
        space: &str,
        parent: Option<&str>,
        folders: &[(String, String, Option<String>, String)],
        playlists: &[(String, String, Option<String>, String, i64)],
        depth: usize,
    ) -> Vec<PickerNode> {
        let mut out = vec![];
        if depth < 32 {
            for f in folders
                .iter()
                .filter(|f| f.1 == space && f.2.as_deref() == parent)
            {
                let mut children = level(space, Some(&f.0), folders, playlists, depth + 1);
                match children.len() {
                    0 => {}
                    1 => out.push(children.remove(0)),
                    _ => out.push(PickerNode::branch(
                        "folder",
                        f.0.clone(),
                        f.3.clone(),
                        children,
                    )),
                }
            }
        }
        for p in playlists
            .iter()
            .filter(|p| p.1 == space && p.2.as_deref() == parent)
        {
            out.push(PickerNode {
                kind: "playlist",
                id: p.0.clone(),
                name: p.3.clone(),
                item_count: Some(p.4),
                playlist_count: None,
                children: None,
            });
        }
        out
    }

    let mut spaces: Vec<_> = w
        .spaces
        .iter()
        .filter(|(id, _)| playlists.iter().any(|p| &p.1 == *id))
        .collect();
    spaces.sort_by(|a, b| (a.1.position, &a.1.name, a.0).cmp(&(b.1.position, &b.1.name, b.0)));
    Ok(spaces
        .into_iter()
        .map(|(id, space)| {
            // A playlist whose folder is gone or belongs elsewhere sits at the space root.
            let fixed: Vec<_> = playlists
                .iter()
                .filter(|p| &p.1 == id)
                .map(|p| {
                    let ok =
                        p.2.as_ref()
                            .is_some_and(|f| folders.iter().any(|x| &x.0 == f && &x.1 == id));
                    (
                        p.0.clone(),
                        p.1.clone(),
                        if ok { p.2.clone() } else { None },
                        p.3.clone(),
                        p.4,
                    )
                })
                .collect();
            PickerNode::branch(
                "space",
                id.clone(),
                space.name.clone(),
                level(id, None, &folders, &fixed, 0),
            )
        })
        .collect())
}

pub async fn playlists(
    State(s): State<AppState>,
    p: Principal,
    ApiQuery(q): ApiQuery<ScreenQuery>,
) -> ApiResult<Json<Vec<PickerNode>>> {
    let screen = controlled_screen(&s, &p, q.screen_id.as_deref()).await?;
    let w = World::load(&s).await?;
    Ok(Json(picker(&s, &w, &screen.id).await?))
}

#[derive(Deserialize)]
pub struct Selection {
    screen_id: Option<String>,
    playlist_id: Option<String>,
}

pub async fn select_playlist(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(selection): ApiJson<Selection>,
) -> ApiResult<StatusCode> {
    let screen = controlled_screen(&s, &p, selection.screen_id.as_deref()).await?;
    let w = World::load(&s).await?;
    if let Some(pl) = selection
        .playlist_id
        .as_deref()
        .filter(|pl| !access::playlist_available(&w, pl, &screen.id))
    {
        return Err(access::playlist_unavailable(
            &w,
            pl,
            &screen.id,
            "not_on_screen",
        ));
    }
    let base = schedule::base_timeline(&s, &screen, Utc::now()).await?;
    let scheduled = base.len() > 1
        || base
            .first()
            .is_some_and(|g| g.source != schedule::Source::Default);
    // A guest's choice is a passing override that ends with their link at the latest; only
    // people and devices change the screen's lasting default.
    let guest_until = match p.is_guest() {
        true => Some(super::guest_links::link_end(&s, &p).await?),
        false => None,
    };
    if scheduled || guest_until.is_some() {
        let until = match (schedule::next_change(&base), guest_until) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        super::screens::set_override_row(
            &s,
            &w,
            &p,
            &screen,
            selection.playlist_id.as_deref(),
            until,
            None,
        )
        .await?;
    } else {
        sqlx::query("UPDATE screens SET fallback_playlist_id = ? WHERE id = ?")
            .bind(&selection.playlist_id)
            .bind(&screen.id)
            .execute(&s.db)
            .await?;
        crate::notices::log(
            &s,
            &screen.id,
            "fallback",
            &Actor::of(&p, &w, &screen.id),
            json!({ "playlist_id": selection.playlist_id }),
        )
        .await;
        if screen.override_set {
            super::screens::clear_override_row(&s, &w, &p, &screen).await?;
        } else {
            super::screens::notify_screen_changed(&s, &screen, 0).await;
        }
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Serialize)]
pub struct PreviewItem {
    id: Option<String>,
    kind: String,
    name: String,
    media_id: Option<String>,
    duration_ms: Option<i64>,
    thumbnail_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    page_count: Option<usize>,
}

#[derive(Serialize)]
pub struct PlaylistPreview {
    id: String,
    name: String,
    #[serde(rename = "loop")]
    looping: bool,
    default_then: String,
    item_count: usize,
    total_duration_ms: Option<i64>,
    items: Vec<PreviewItem>,
    preview_media_ids: Vec<String>,
    preview_thumbnails: Vec<String>,
}

#[derive(Serialize, sqlx::FromRow)]
struct MediaInfo {
    id: String,
    name: String,
    kind: String,
    duration_ms: Option<i64>,
    thumbnail_sha256: Option<String>,
    missing: bool,
}

pub async fn playlist_preview(
    State(s): State<AppState>,
    p: Principal,
    Path(playlist_id): Path<String>,
    ApiQuery(q): ApiQuery<ScreenQuery>,
) -> ApiResult<Json<PlaylistPreview>> {
    let screen = controlled_screen(&s, &p, q.screen_id.as_deref()).await?;
    let w = World::load(&s).await?;
    let pl = super::playlists::fetch(&s, &playlist_id).await?;
    if !access::playlist_available(&w, &pl.id, &screen.id) {
        return Err(access::playlist_unavailable(
            &w,
            &pl.id,
            &screen.id,
            "not_on_screen",
        ));
    }

    let mut ids: Vec<String> = Vec::new();
    for item in &pl.items {
        match item.kind {
            ItemKind::Video | ItemKind::Image => {
                if let Some(m) = &item.media_id {
                    let id = m.to_string();
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                }
            }
            ItemKind::Sequence => {
                for m in item.pages.iter().flatten() {
                    let id = m.to_string();
                    if !ids.contains(&id) {
                        ids.push(id);
                    }
                }
            }
        }
    }

    let mut by_id: HashMap<String, MediaInfo> = HashMap::new();
    if !ids.is_empty() {
        let rows: Vec<MediaInfo> = sqlx::query_as(
            "SELECT id, name, kind, duration_ms, thumbnail_sha256, missing_at IS NOT NULL as missing
             FROM media WHERE id IN (SELECT value FROM json_each(?))",
        )
        .bind(serde_json::to_string(&ids)?)
        .fetch_all(&s.db)
        .await?;
        for row in rows {
            by_id.insert(row.id.clone(), row);
        }
    }

    let mut items: Vec<PreviewItem> = Vec::with_capacity(pl.items.len());
    let mut total: Option<i64> = Some(0);
    for item in &pl.items {
        let kind = match item.kind {
            ItemKind::Video => "video",
            ItemKind::Image => "image",
            ItemKind::Sequence => "sequence",
        }
        .to_string();
        let (name, media_id, duration_ms, thumbnail_sha256, page_count) = match item.kind {
            ItemKind::Video | ItemKind::Image => {
                let media_id = item.media_id.map(|m| m.to_string());
                let info = media_id.as_ref().and_then(|id| by_id.get(id));
                let missing = info.is_none_or(|m| m.missing);
                let name = info
                    .map(|m| m.name.clone())
                    .unwrap_or_else(|| "Unknown".to_string());
                let duration_ms = if missing {
                    None
                } else if item.kind == ItemKind::Image {
                    Some(
                        item.duration_ms
                            .map(|d| d as i64)
                            .unwrap_or(pl.defaults.image_duration_ms as i64),
                    )
                } else {
                    info.and_then(|m| m.duration_ms)
                };
                let thumb = if missing {
                    None
                } else {
                    info.and_then(|m| m.thumbnail_sha256.clone())
                };
                (name, media_id, duration_ms, thumb, None)
            }
            ItemKind::Sequence => {
                let pages = item.pages.clone().unwrap_or_default();
                let first = pages.first().map(|m| m.to_string());
                let info = first.as_ref().and_then(|id| by_id.get(id));
                let missing = info.is_none_or(|m| m.missing);
                let name = info
                    .map(|m| m.name.clone())
                    .unwrap_or_else(|| "Sequence".to_string());
                let thumb = if missing {
                    None
                } else {
                    info.and_then(|m| m.thumbnail_sha256.clone())
                };
                (name, None, None, thumb, Some(pages.len()))
            }
        };
        match (total, duration_ms) {
            (Some(t), Some(d)) => total = Some(t + d),
            _ => total = None,
        }
        items.push(PreviewItem {
            id: item.id.map(|id| id.to_string()),
            kind,
            name,
            media_id,
            duration_ms,
            thumbnail_sha256,
            page_count,
        });
    }

    let mut preview_media_ids: Vec<String> = Vec::new();
    'outer: for item in &pl.items {
        match item.kind {
            ItemKind::Video | ItemKind::Image => {
                if let Some(m) = &item.media_id {
                    let id = m.to_string();
                    if let Some(info) = by_id.get(&id) {
                        if !info.missing && !preview_media_ids.iter().any(|x| x == &id) {
                            preview_media_ids.push(id);
                        }
                    }
                }
            }
            ItemKind::Sequence => {
                for m in item.pages.iter().flatten() {
                    let id = m.to_string();
                    if let Some(info) = by_id.get(&id) {
                        if !info.missing && !preview_media_ids.iter().any(|x| x == &id) {
                            preview_media_ids.push(id);
                            if preview_media_ids.len() == 4 {
                                break 'outer;
                            }
                        }
                    }
                }
            }
        }
        if preview_media_ids.len() == 4 {
            break;
        }
    }
    let preview_thumbnails: Vec<String> = preview_media_ids
        .iter()
        .filter_map(|id| by_id.get(id).and_then(|m| m.thumbnail_sha256.clone()))
        .collect();

    let default_then = match pl.defaults.then {
        crate::models::DefaultThen::Auto => "auto",
        crate::models::DefaultThen::Hold => "hold",
    }
    .to_string();

    Ok(Json(PlaylistPreview {
        id: pl.id,
        name: pl.name,
        looping: pl.looping,
        default_then,
        item_count: items.len(),
        total_duration_ms: total,
        items,
        preview_media_ids,
        preview_thumbnails,
    }))
}

pub async fn manifest(
    State(s): State<AppState>,
    p: Principal,
    ApiQuery(q): ApiQuery<ScreenQuery>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let _heavy = crate::limits::heavy(&s, &p).await?;
    // Read-only access also covers screens this node watches through control or confidence assignments.
    let screen = if let Some(gid) = &p.guest_screen_id {
        let id = q.screen_id.as_deref().unwrap_or(gid.as_str());
        if id != gid {
            return Err(ApiError::not_found());
        }
        super::screens::fetch_row(&s, id).await?
    } else {
        match q.screen_id.as_deref() {
            Some(id) if crate::assignments::targets(&s, device_node(&p)?, id, true).await? => {
                super::screens::fetch_row(&s, id).await?
            }
            other => device_screen(&s, &p, other).await?,
        }
    };
    let now = Utc::now();
    let w = World::load(&s).await?;
    let screen_group_ids: Vec<String> = w
        .groups
        .iter()
        .filter(|(_, g)| g.screens.contains(&screen.id))
        .map(|(id, _)| id.clone())
        .collect();
    let entries = schedule::entries_for_screen(&s, &screen.id, &screen_group_ids).await?;
    let org = s.org_tz();
    let timeline = schedule::screen_segments(
        &w,
        &screen,
        &entries,
        &org,
        true,
        now,
        now + schedule::DEVICE_HORIZON,
    );
    // The screen's own playlists plus any brought in by groups.
    let available = schedule::playable(&w, &screen, &entries, &org, now);

    // Timeline playlists first, then other available playlists (capped). This keeps the
    // manifest small while still including playlists a screen can switch to.
    const MAX_MANIFEST_PLAYLISTS: usize = 200;
    const MAX_MANIFEST_BYTES: usize = 8 * 1024 * 1024;
    // Items and pages make playlists the bulk of the manifest. Keep half the budget for
    // media, assets, soundtracks, the timeline and the rest of the body.
    const MANIFEST_PLAYLIST_BUDGET: usize = MAX_MANIFEST_BYTES / 2;
    // What one referenced file adds to the manifest (its media object and asset entry), on the
    // generous side, so optional playlists that pull in thousands of files are trimmed too.
    const MEDIA_ESTIMATE: usize = 1200;
    let mut wanted: Vec<String> = vec![];
    let mut seen: HashSet<String> = HashSet::new();
    for seg in &timeline {
        if let Some(id) = &seg.playlist_id {
            if seen.insert(id.clone()) {
                wanted.push(id.clone());
            }
        }
    }
    let mut rest_available = available.clone();
    rest_available.sort();
    // Fetch while counting bytes, so optional playlists are trimmed as the manifest is
    // built (the timeline is always kept). A guest remote only needs the timeline; the
    // picker already lists what it can choose.
    let mut playlists: Vec<Playlist> = vec![];
    let mut playlist_bytes = 0usize;
    // Files already charged to the budget, so one shared by several playlists counts once.
    let mut charged: HashSet<String> = HashSet::new();
    let manifest_too_large = || {
        ApiError::bad_request("the manifest is too large for this screen")
            .because("manifest_too_large")
    };
    for id in &wanted {
        if let Ok(mut pl) = super::playlists::fetch(&s, id).await {
            if p.is_guest() {
                // Who edited what isn't a guest's business.
                pl.updated_by = None;
            }
            playlist_bytes += serde_json::to_vec(&pl)?.len();
            if playlist_bytes > MAX_MANIFEST_BYTES {
                // The timeline alone is over the budget; there is nothing left to trim.
                return Err(manifest_too_large());
            }
            // Charged after the hard check: an estimate never refuses what is scheduled, it
            // only leaves less room for optional playlists.
            for m in media_refs(&pl) {
                if charged.insert(m) {
                    playlist_bytes += MEDIA_ESTIMATE;
                }
            }
            playlists.push(pl);
        }
    }
    if !p.is_guest() {
        for id in rest_available {
            if wanted.len() >= MAX_MANIFEST_PLAYLISTS {
                break;
            }
            if seen.contains(&id) {
                continue;
            }
            let Ok(pl) = super::playlists::fetch(&s, &id).await else {
                continue;
            };
            let new_media: Vec<String> = media_refs(&pl)
                .into_iter()
                .filter(|m| !charged.contains(m))
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            let size = serde_json::to_vec(&pl)?.len() + new_media.len() * MEDIA_ESTIMATE;
            if playlist_bytes + size > MANIFEST_PLAYLIST_BUDGET {
                break;
            }
            playlist_bytes += size;
            charged.extend(new_media);
            seen.insert(id.clone());
            wanted.push(id);
            playlists.push(pl);
        }
    }
    let missing: HashSet<String> =
        sqlx::query_scalar("SELECT id FROM media WHERE missing_at IS NOT NULL")
            .fetch_all(&s.db)
            .await?
            .into_iter()
            .collect();
    if !missing.is_empty() {
        for pl in playlists.iter_mut() {
            prune_missing(pl, &missing);
        }
    }
    // Download order: timeline playlists by start, then the rest by name.
    let on_timeline = |id: &str| {
        timeline
            .iter()
            .position(|g| g.playlist_id.as_deref() == Some(id))
    };
    playlists.sort_by(|a, b| match (on_timeline(&a.id), on_timeline(&b.id)) {
        (Some(x), Some(y)) => x.cmp(&y),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.name.cmp(&b.name).then(a.id.cmp(&b.id)),
    });
    let active = timeline
        .first()
        .and_then(|g| g.playlist_id.as_ref())
        .and_then(|id| playlists.iter().find(|pl| &pl.id == id));

    let mut spaces: Vec<serde_json::Value> = {
        let mut ids = w.spaces_of(&screen.id);
        ids.sort_by_key(|id| w.spaces.get(id).map(|s| (s.position, s.name.clone())));
        ids.iter()
            .filter_map(|id| {
                w.spaces
                    .get(id)
                    .map(|s| json!({ "id": id, "name": s.name }))
            })
            .collect()
    };
    let picker = picker(&s, &w, &screen.id).await?;
    let tz = schedule::screen_tz(&screen, &org);

    let org_name = s.org_name();
    let space_ids: Vec<String> = spaces
        .iter()
        .filter_map(|v| v["id"].as_str().map(String::from))
        .collect();
    let theme = theme_for(&s, &space_ids).await?;
    // Each space's own theme, so the screen can show it when that space is chosen.
    let own_themes: std::collections::HashMap<String, String> =
        sqlx::query_as::<_, (String, String)>(
            "SELECT id, theme FROM spaces WHERE theme IS NOT NULL",
        )
        .fetch_all(&s.db)
        .await?
        .into_iter()
        .collect();
    for space in &mut spaces {
        let own = space["id"]
            .as_str()
            .and_then(|id| own_themes.get(id))
            .cloned();
        if let (Some(theme), Some(obj)) = (own, space.as_object_mut()) {
            obj.insert("theme".into(), json!(theme));
        }
    }
    let logos = logos_json(&s, &space_ids).await?;
    let guest_remote_enabled = super::guest_links::enabled_for_screen(&s, &screen.id).await?;
    let soundtrack_refs = referenced_soundtracks(&playlists);
    let mut embedded: Vec<Soundtrack> = Vec::new();
    let mut soundtrack_first: HashMap<String, (String, usize)> = HashMap::new();
    for (sid, pl_id, first) in &soundtrack_refs {
        soundtrack_first
            .entry(sid.clone())
            .or_insert((pl_id.clone(), *first));
        match super::soundtracks::fetch(&s, sid).await {
            Ok(mut st) => {
                prune_soundtrack(&mut st, &missing);
                if p.is_guest() {
                    st.updated_by = None;
                }
                embedded.push(st);
            }
            Err(e) if e.status == StatusCode::NOT_FOUND => {}
            Err(e) => return Err(e),
        }
    }
    let fingerprint = json!({
        "theme": theme,
        "logos": logos,
        "segments": timeline.iter().enumerate().map(|(i, g)| json!([
            g.playlist_id, g.source, g.display, g.entry_id, (i + 1 < timeline.len()).then_some(g.ends_at),
        ])).collect::<Vec<_>>(),
        "playlists": playlists.iter().map(|pl| json!([pl.id, pl.version])).collect::<Vec<_>>(),
        "soundtracks": embedded.iter().map(|st| json!([st.id, st.version])).collect::<Vec<_>>(),
        "name": screen.name,
        "org": org_name,
        "spaces": spaces,
        "picker": picker,
        "tz": tz.name(),
        "guest_remote": guest_remote_enabled,
    });
    let etag = format!(
        "\"{}\"",
        &sha256_hex(fingerprint.to_string().as_bytes())[..20]
    );
    let not_modified = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .any(|t| t.trim().trim_start_matches("W/") == etag)
        });
    let etag_value = HeaderValue::from_str(&etag).map_err(ApiError::internal)?;
    if not_modified {
        return Ok((StatusCode::NOT_MODIFIED, [(header::ETAG, etag_value)]).into_response());
    }

    let mut media: Vec<Media> = vec![];
    let mut assets = vec![];
    let mut needed: Vec<String> = Vec::new();
    let mut needed_seen: HashSet<String> = HashSet::new();
    let mut push_need = |id: String| {
        if needed_seen.insert(id.clone()) {
            needed.push(id);
        }
    };
    for pl in &playlists {
        for item in &pl.items {
            match item.kind {
                ItemKind::Video | ItemKind::Image => {
                    if let Some(m) = &item.media_id {
                        push_need(m.to_string());
                    }
                }
                ItemKind::Sequence => {
                    for m in item.pages.iter().flatten() {
                        push_need(m.to_string());
                    }
                }
            }
        }
    }
    for st in &embedded {
        for m in &st.tracks {
            push_need(m.to_string());
        }
    }
    if !needed.is_empty() {
        let all: Vec<Media> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT {MEDIA_COLUMNS} FROM media WHERE missing_at IS NULL AND id IN (SELECT value FROM json_each(?))"
        )))
        .bind(serde_json::to_string(&needed)?)
        .fetch_all(&s.db)
        .await?;
        let guest = p.is_guest();
        let by_id: HashMap<String, Media> = all
            .into_iter()
            .map(|mut m| {
                if guest {
                    // A guest's remote needs names, not who uploaded a file or what it was called
                    // on their computer.
                    m.created_by = None;
                    m.source_filename = None;
                }
                (m.id.clone(), m.with_access("view"))
            })
            .collect();
        let mut seen_media: HashSet<String> = HashSet::new();
        let mut seen_blob: HashSet<String> = HashSet::new();
        let mut add = |id: &str,
                       index: usize,
                       media: &mut Vec<Media>,
                       assets: &mut Vec<serde_json::Value>| {
            let Some(m) = by_id.get(id) else { return };
            if seen_media.insert(m.id.clone()) {
                media.push(m.clone());
            }
            if seen_blob.insert(m.sha256.clone()) {
                assets.push(json!({
                    "sha256": m.sha256,
                    "size": m.size,
                    "mime": m.mime,
                    "path": format!("/v1/blobs/{}", m.sha256),
                    "first_use_index": index,
                }));
            }
        };
        for pl in &playlists {
            let mut added_st: HashSet<String> = HashSet::new();
            for st in &embedded {
                let first_here = soundtrack_first
                    .get(&st.id)
                    .is_some_and(|(pid, idx)| pid == &pl.id && *idx == 0);
                if first_here && added_st.insert(st.id.clone()) {
                    for m in &st.tracks {
                        add(&m.to_string(), 0, &mut media, &mut assets);
                    }
                }
            }
            for (index, item) in pl.items.iter().enumerate() {
                for st in &embedded {
                    let first_here = soundtrack_first
                        .get(&st.id)
                        .is_some_and(|(pid, idx)| pid == &pl.id && *idx == index && index != 0);
                    if first_here && added_st.insert(st.id.clone()) {
                        for m in &st.tracks {
                            add(&m.to_string(), index, &mut media, &mut assets);
                        }
                    }
                }
                match item.kind {
                    ItemKind::Video | ItemKind::Image => {
                        if let Some(m) = &item.media_id {
                            add(&m.to_string(), index, &mut media, &mut assets);
                        }
                    }
                    ItemKind::Sequence => {
                        for m in item.pages.iter().flatten() {
                            add(&m.to_string(), index, &mut media, &mut assets);
                        }
                    }
                }
            }
        }
    }
    let soundtracks: Vec<serde_json::Value> = embedded
        .iter()
        .map(soundtrack_json)
        .collect::<ApiResult<_>>()?;

    let mut body = json!({
        "screen_id": screen.id,
        "screen_name": screen.name,
        "organization_id": s.org_id(),
        "organization_name": org_name,
        "theme": theme,
        "logos": logos,
        "timezone": tz.name(),
        "spaces": spaces,
        "available_playlist_ids": available,
        "picker": picker,
        "timeline": timeline,
        "playlists": playlists,
        "soundtracks": soundtracks,
        "media": media,
        "assets": assets,
        "guest_remote_enabled": guest_remote_enabled,
    });
    if let Some(pl) = active {
        body["playlist"] = serde_json::to_value(pl)?;
    }
    let bytes = serde_json::to_vec(&body)?;
    if bytes.len() > MAX_MANIFEST_BYTES {
        return Err(
            ApiError::bad_request("the manifest is too large for this screen")
                .because("manifest_too_large"),
        );
    }
    Ok((
        [
            (header::ETAG, etag_value),
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            ),
        ],
        bytes,
    )
        .into_response())
}

/// Drops items with missing files.
pub(super) fn prune_missing(pl: &mut Playlist, missing: &HashSet<String>) {
    let gone = |m: &uuid::Uuid| missing.contains(&m.to_string());
    pl.items.retain_mut(|item| match item.kind {
        ItemKind::Video | ItemKind::Image => !item.media_id.as_ref().is_some_and(gone),
        ItemKind::Sequence => {
            if let Some(pages) = item.pages.as_mut() {
                pages.retain(|m| !gone(m));
            }
            item.pages.as_ref().is_some_and(|p| !p.is_empty())
        }
    });
}

/// Referenced soundtrack ids with first-use playlist and item index.
fn referenced_soundtracks(playlists: &[Playlist]) -> Vec<(String, String, usize)> {
    let mut out: Vec<(String, String, usize)> = Vec::new();
    for pl in playlists {
        let mut take = |id: &uuid::Uuid, index: usize| {
            let id = id.to_string();
            if !out.iter().any(|(x, _, _)| x == &id) {
                out.push((id, pl.id.clone(), index));
            }
        };
        if let Some(cue) = &pl.soundtrack {
            if cue.mode == CueMode::Set {
                if let Some(id) = &cue.soundtrack_id {
                    take(id, 0);
                }
            }
        }
        for (index, item) in pl.items.iter().enumerate() {
            if let Some(cue) = &item.soundtrack {
                if cue.mode == CueMode::Set {
                    if let Some(id) = &cue.soundtrack_id {
                        take(id, index);
                    }
                }
            }
        }
    }
    out
}

fn prune_soundtrack(st: &mut Soundtrack, missing: &HashSet<String>) {
    st.tracks.retain(|m| !missing.contains(&m.to_string()));
}

fn soundtrack_json(st: &Soundtrack) -> ApiResult<serde_json::Value> {
    Ok(serde_json::to_value(st)?)
}

// MARK: Node

pub async fn node(State(s): State<AppState>, p: Principal) -> ApiResult<Json<serde_json::Value>> {
    let node_id = device_node(&p)?;
    let row = super::nodes::fetch_row(&s, node_id)
        .await
        .map_err(|_| ApiError::unauthorized())?;
    let rows: Vec<ScreenRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {SCREEN_COLUMNS} FROM screens WHERE node_id = ? ORDER BY name, id"
    )))
    .bind(node_id)
    .fetch_all(&s.db)
    .await?;
    let w = World::load(&s).await?;
    let screens: Vec<Screen> = super::screens::screens_from_rows(&s, &w, None, rows).await?;
    Ok(Json(
        json!({ "node": super::nodes::to_node(&s, row).await?, "screens": screens }),
    ))
}

/// Maximum outputs, and therefore screens, one device may have.
const MAX_OUTPUTS: usize = 64;
/// Display modes one output may list as supported.
const MAX_OUTPUT_FORMATS: usize = 128;

pub async fn put_outputs(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(outputs): ApiJson<Vec<Output>>,
) -> ApiResult<Json<crate::models::Node>> {
    let node_id = device_node(&p)?;
    // Untrusted device reports are stored and shown to viewers. Apply socket limits.
    if outputs.len() > MAX_OUTPUTS {
        return Err(
            ApiError::unprocessable("invalid_outputs", "too many outputs")
                .because("too_many_outputs")
                .with("max", MAX_OUTPUTS),
        );
    }
    let long = |t: &str| t.chars().count() > crate::models::MAX_DEVICE_TEXT;
    if outputs.iter().any(|o| {
        long(&o.key)
            || long(&o.name)
            || o.format.as_deref().is_some_and(long)
            || o.audio_device.as_deref().is_some_and(long)
            || o.supported_formats.iter().flatten().any(|f| long(f))
    }) {
        return Err(
            ApiError::unprocessable("invalid_outputs", "an output field is too long")
                .because("output_too_long")
                .with("max", crate::models::MAX_DEVICE_TEXT),
        );
    }
    if outputs.iter().any(|o| {
        o.supported_formats
            .as_ref()
            .is_some_and(|f| f.len() > MAX_OUTPUT_FORMATS)
    }) {
        return Err(
            ApiError::unprocessable("invalid_outputs", "too many supported formats")
                .because("too_many_formats")
                .with("max", MAX_OUTPUT_FORMATS),
        );
    }
    let mut keys = HashSet::new();
    for o in &outputs {
        if o.key.trim().is_empty() || o.name.trim().is_empty() {
            return Err(ApiError::unprocessable(
                "invalid_outputs",
                "output key and name must not be empty",
            )
            .because("output_empty"));
        }
        if !keys.insert(o.key.as_str()) {
            return Err(ApiError::unprocessable(
                "invalid_outputs",
                format!("duplicate output key {}", o.key),
            )
            .because("output_repeated")
            .with("output", &o.key));
        }
    }
    // `role` and `screen_id` are copies of assignments. Hardware reports can't change them.
    let node = super::nodes::fetch_row(&s, node_id)
        .await
        .map_err(|_| ApiError::unauthorized())?;
    let set = crate::assignments::load(&s, node_id).await?;
    let mut stored = outputs;
    crate::assignments::overlay_outputs(&mut stored, &set);
    let res = sqlx::query("UPDATE nodes SET outputs = ? WHERE id = ?")
        .bind(serde_json::to_string(&stored)?)
        .bind(&node.id)
        .execute(&s.db)
        .await?;
    if res.rows_affected() == 0 {
        return Err(ApiError::unauthorized());
    }
    super::screens::node_updated(&s, node_id).await;
    Ok(Json(
        super::nodes::to_node(&s, super::nodes::fetch_row(&s, node_id).await?).await?,
    ))
}

/// A device reports which jobs it can perform. Until it does, every job is allowed.
pub async fn put_capabilities(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<crate::assignments::CapabilitiesInput>,
) -> ApiResult<Json<crate::models::Node>> {
    let node_id = device_node(&p)?;
    let caps = crate::assignments::checked_capabilities(input)?;
    let stored = serde_json::to_string(&caps)?;
    let node = super::nodes::fetch_row(&s, node_id)
        .await
        .map_err(|_| ApiError::unauthorized())?;
    if node.capabilities.as_deref() != Some(stored.as_str()) {
        sqlx::query("UPDATE nodes SET capabilities = ? WHERE id = ?")
            .bind(&stored)
            .bind(node_id)
            .execute(&s.db)
            .await?;
        super::screens::node_updated(&s, node_id).await;
    }
    Ok(Json(
        super::nodes::to_node(&s, super::nodes::fetch_row(&s, node_id).await?).await?,
    ))
}

#[derive(Deserialize)]
pub struct NewScreen {
    output_key: String,
    name: String,
}

/// Creates a program screen on an output in paired spaces. Unpaired nodes await an org admin.
pub async fn create_screen(
    State(s): State<AppState>,
    p: Principal,
    ApiJson(input): ApiJson<NewScreen>,
) -> ApiResult<(StatusCode, Json<Screen>)> {
    let node_id = device_node(&p)?.to_string();
    let name = crate::util::clean_name(&input.name)?;
    if name.chars().count() > crate::models::MAX_DEVICE_TEXT {
        return Err(ApiError::bad_request("name is too long").because("name_too_long"));
    }
    let node = super::nodes::fetch_row(&s, &node_id)
        .await
        .map_err(|_| ApiError::unauthorized())?;
    if crate::assignments::Mode::parse(&node.mode) != crate::assignments::Mode::Player {
        return Err(ApiError::unprocessable(
            "job_not_allowed_in_mode",
            "only player devices own screens",
        )
        .because("screens_need_player"));
    }
    let mut outputs = super::nodes::outputs_of(&node);
    let Some(output) = outputs.iter_mut().find(|o| o.key == input.output_key) else {
        return Err(ApiError::unprocessable(
            "unknown_output",
            "output_key is not in the node's reported outputs",
        ));
    };
    let conflict = || ApiError::conflict("output_has_screen", "that output already has a screen");

    let id = new_id();
    output.screen_id = Some(id.clone());
    output.role = crate::models::OutputRole::Program;
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    // Count screens ever created in-transaction. Releasing, recreating, or racing can't bypass cap.
    let made: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM screens WHERE created_by_node = ? OR node_id = ?")
            .bind(&node_id)
            .bind(&node_id)
            .fetch_one(&mut *tx)
            .await?;
    let max_screens: i64 = sqlx::query_scalar("SELECT max_screens FROM nodes WHERE id = ?")
        .bind(&node_id)
        .fetch_one(&mut *tx)
        .await?;
    if made >= max_screens {
        return Err(ApiError::new(
            axum::http::StatusCode::CONFLICT,
            "screen_limit",
            "this device already has the maximum number of screens",
        )
        .because("screen_limit")
        .with("max", max_screens));
    }
    if made >= MAX_OUTPUTS as i64 {
        return Err(ApiError::unprocessable(
            "too_many_screens",
            "this device already has the maximum number of screens",
        )
        .with("max", MAX_OUTPUTS));
    }
    let total: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM screens")
        .fetch_one(&mut *tx)
        .await?;
    if total >= crate::limits::MAX_SCREENS {
        return Err(ApiError::unprocessable(
            "too_many_screens",
            "this organization already has the maximum number of screens",
        ));
    }
    let taken: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM assignments WHERE node_id = ? AND output_key = ? AND job = 'program' AND screen_id IS NOT NULL",
    )
    .bind(&node_id)
    .bind(&input.output_key)
    .fetch_optional(&mut *tx)
    .await?;
    if taken.is_some() {
        return Err(conflict());
    }
    let stamp = now();
    sqlx::query("INSERT INTO screens (id, name, node_id, created_by_node, created_at) VALUES (?, ?, ?, ?, ?)")
        .bind(&id)
        .bind(&name)
        .bind(&node_id)
        .bind(&node_id)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO screen_spaces (screen_id, space_id) SELECT ?, ns.space_id FROM node_spaces ns
         JOIN spaces sp ON sp.id = ns.space_id AND NOT sp.everyone WHERE ns.node_id = ?",
    )
    .bind(&id)
    .bind(&node_id)
    .execute(&mut *tx)
    .await?;
    // Set this output's program job. Keep any settings already stored.
    sqlx::query(
        "INSERT INTO assignments (node_id, output_key, job, screen_id, updated_by, updated_at) VALUES (?1, ?2, 'program', ?3, ?1, ?4) \
         ON CONFLICT (node_id, output_key) DO UPDATE SET job = 'program', screen_id = ?3, updated_by = ?1, updated_at = ?4",
    )
    .bind(&node_id)
    .bind(&input.output_key)
    .bind(&id)
    .bind(&stamp)
    .execute(&mut *tx)
    .await?;
    let version: i64 = sqlx::query_scalar(
        "UPDATE nodes SET outputs = ?, assignments_version = assignments_version + 1, \
         applied_assignments_version = assignments_version + 1 WHERE id = ? RETURNING assignments_version",
    )
    .bind(serde_json::to_string(&outputs)?)
    .bind(&node_id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    s.hub.send_node(
        &node_id,
        &json!({ "type": "assignments_changed", "version": version }),
    );

    let row = super::screens::fetch_row(&s, &id).await?;
    let actor = crate::notices::Actor {
        sub: node_id.clone(),
        name: Some(node.name.clone()),
        space_id: None,
    };
    crate::notices::log(
        &s,
        &id,
        "created",
        &actor,
        json!({ "name": name, "node_id": node_id }),
    )
    .await;
    crate::audit::record(
        &s,
        Some(&p),
        "screen.created_by_device",
        Some(&id),
        json!({ "name": name, "node_id": node_id, "output_key": input.output_key }),
    )
    .await;
    crate::notices::sync_spaceless(&s, &id).await?;
    // The new screen joins automatic groups and may match their schedules.
    schedule::refresh_clashes(&s, None).await?;
    super::screens::broadcast_screen_updated(&s, &id).await;
    super::screens::node_updated(&s, &node_id).await;
    if s.hub.is_online(&node_id) {
        s.broadcast_screen(&id, &json!({ "type": "screen_online", "screen_id": id }))
            .await;
    }
    Ok((
        StatusCode::CREATED,
        Json(super::screens::screen_from_row(&s, None, row).await?),
    ))
}

/// The files a playlist's items point at, as the manifest gathers them.
fn media_refs(pl: &Playlist) -> Vec<String> {
    let mut out = Vec::new();
    for item in &pl.items {
        match item.kind {
            ItemKind::Video | ItemKind::Image => {
                if let Some(m) = &item.media_id {
                    out.push(m.to_string());
                }
            }
            ItemKind::Sequence => {
                for m in item.pages.iter().flatten() {
                    out.push(m.to_string());
                }
            }
        }
    }
    out
}
