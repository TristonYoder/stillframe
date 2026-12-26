//! The manifest a device plays from.

use super::*;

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
            return Err(ApiError::missing(crate::error::missing::SCREEN));
        }
        crate::routes::screens::fetch_row(&s, id).await?
    } else {
        match q.screen_id.as_deref() {
            Some(id) if crate::assignments::targets(&s, device_node(&p)?, id, true).await? => {
                crate::routes::screens::fetch_row(&s, id).await?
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
        ApiError::bad_request(
            "This screen has too much to play. Shorten its playlists or schedule.",
        )
        .because("manifest_too_large")
    };
    for id in &wanted {
        if let Ok(mut pl) = crate::routes::playlists::fetch(&s, id).await {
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
            let Ok(pl) = crate::routes::playlists::fetch(&s, &id).await else {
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
    // A screen is only ever served files from the playing playlist's own space.
    for pl in playlists.iter_mut() {
        let mut gone = foreign_media(&s, &pl.space_id, &media_refs(pl)).await?;
        gone.extend(missing.iter().cloned());
        prune_missing(pl, &gone);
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
    let guest_remote_enabled =
        crate::routes::guest_links::enabled_for_screen(&s, &screen.id).await?;
    let soundtrack_refs = referenced_soundtracks(&playlists);
    let mut embedded: Vec<Soundtrack> = Vec::new();
    let mut soundtrack_first: HashMap<String, (String, usize)> = HashMap::new();
    for (sid, pl_id, first) in &soundtrack_refs {
        soundtrack_first
            .entry(sid.clone())
            .or_insert((pl_id.clone(), *first));
        match crate::routes::soundtracks::fetch(&s, sid).await {
            Ok(mut st) => {
                let tracks: Vec<String> = st.tracks.iter().map(ToString::to_string).collect();
                let mut gone = foreign_media(&s, &st.space_id, &tracks).await?;
                gone.extend(missing.iter().cloned());
                prune_soundtrack(&mut st, &gone);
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
        // Item show dates are in the organization's zone, which a screen's own zone can differ from.
        "org_tz": org.name(),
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
        return Err(ApiError::bad_request(
            "This screen has too much to play. Shorten its playlists or schedule.",
        )
        .because("manifest_too_large"));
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

/// Those of `ids` that belong to a space other than `space_id`.
async fn foreign_media(s: &AppState, space_id: &str, ids: &[String]) -> ApiResult<HashSet<String>> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM media WHERE space_id != ?1 AND id IN (SELECT value FROM json_each(?2))",
    )
    .bind(space_id)
    .bind(serde_json::to_string(ids)?)
    .fetch_all(&s.db)
    .await?
    .into_iter()
    .collect())
}

/// Drops items with missing files.
pub(in crate::routes) fn prune_missing(pl: &mut Playlist, missing: &HashSet<String>) {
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
