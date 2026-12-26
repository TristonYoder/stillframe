//! What a playlist save is checked against.

use std::collections::{HashMap, HashSet};

use uuid::Uuid;

use crate::{
    access, canvas,
    error::{ApiError, ApiResult},
    models::{CueMode, ItemKind, Overlay, PlaylistDefaults, PlaylistItem, Section, SoundtrackCue},
    show_dates,
    state::AppState,
};

const MAX_ITEMS: usize = 1000;
const MAX_DURATION_MS: u64 = 24 * 60 * 60 * 1000;

fn invalid(msg: impl Into<String>) -> ApiError {
    ApiError::unprocessable("invalid_playlist", msg)
}

/// Checks a cue against the playlist's space.
fn check_cue(
    space_id: &str,
    cue: &SoundtrackCue,
    known: &HashMap<String, String>,
    item: Option<usize>,
) -> ApiResult<()> {
    let bad = |e: ApiError| {
        if let Some(i) = item {
            e.with("item", i)
        } else {
            e
        }
    };
    if let Some(v) = cue.volume {
        if !(0.0..=1.0).contains(&v) {
            return Err(bad(invalid(
                "Cue volume must be between 0 and 1. Change it and save.",
            )
            .because("soundtrack_cue_volume")));
        }
    }
    match cue.mode {
        CueMode::Set => {
            let id = cue.soundtrack_id.ok_or_else(|| {
                bad(invalid("A soundtrack cue needs a soundtrack. Choose one.")
                    .because("soundtrack_cue_invalid"))
            })?;
            let key = id.to_string();
            match known.get(&key) {
                None => Err(bad(invalid(
                    "A cue uses a soundtrack that doesn't exist. Pick another.",
                )
                .because("soundtrack_unknown")
                .with("soundtrack", id))),
                Some(space) if space == space_id => Ok(()),
                Some(_) => Err(bad(invalid(
                    "A cue uses a soundtrack from another space. Pick one from this space.",
                )
                .because("soundtrack_wrong_space")
                .with("soundtrack", id))),
            }
        }
        CueMode::Inherit | CueMode::Off => {
            if cue.soundtrack_id.is_some() || cue.volume.is_some() {
                return Err(bad(invalid(
                    "An inherit or off cue can't set a soundtrack or volume. Remove them and save.",
                )
                .because("soundtrack_cue_invalid")));
            }
            Ok(())
        }
    }
}

/// A playlist as sent, to be checked.
pub(super) struct Draft<'a> {
    pub(super) space_id: &'a str,
    /// Media the playlist already holds.
    pub(super) existing: &'a HashSet<String>,
    /// Its items as stored.
    pub(super) stored: &'a [PlaylistItem],
    pub(super) defaults: &'a PlaylistDefaults,
    pub(super) items: &'a mut [PlaylistItem],
    pub(super) sections: &'a [Section],
    pub(super) soundtrack: &'a Option<SoundtrackCue>,
}

/// The files a playlist holds: those it plays, and those only its designs name.
pub(super) struct Held {
    pub(super) played: HashSet<String>,
    pub(super) designed: HashSet<String>,
}

/// Checks items, sections and cues. Returns every file the playlist uses.
pub(super) async fn validate(s: &AppState, draft: Draft<'_>) -> ApiResult<Held> {
    let Draft {
        space_id,
        existing,
        stored,
        defaults,
        items,
        sections,
        soundtrack,
    } = draft;
    let rows: Vec<canvas::FileInfo> = sqlx::query_as(canvas::FILE_INFO).fetch_all(&s.db).await?;
    let media: HashMap<String, canvas::FileInfo> = rows
        .into_iter()
        .filter(|m| {
            let held = existing.contains(&m.id);
            access::media_usable(space_id, &m.space_id, held) && (held || !m.missing)
        })
        .map(|m| (m.id.clone(), m))
        .collect();
    let check = |id: &Uuid, kind: &str| -> ApiResult<()> {
        let key = id.to_string();
        match media.get(&key).map(|m| m.kind.as_str()) {
            None => Err(access::media_not_addable(&key, space_id)),
            Some(k) if k == kind => Ok(()),
            Some(k) => Err(invalid(format!(
                "Media {id} is {k}, but this needs {kind}. Pick a matching file."
            ))
            .because("media_kind")
            .with("media", id)
            .with("kind", k)
            .with("expected", kind)),
        }
    };
    canvas::check_sections(sections)?;
    for backdrop in sections.iter().filter_map(|s| s.backdrop.as_ref()) {
        check(&backdrop.media_id, "video")?;
    }
    let section_ids: HashSet<Uuid> = sections.iter().map(|s| s.id).collect();
    let before: HashMap<Uuid, &PlaylistItem> = stored
        .iter()
        .filter_map(|item| Some((item.id?, item)))
        .collect();

    if defaults.transition.duration_ms > 10000 {
        return Err(
            invalid("Transitions can be 10 seconds at most. Shorten it and save.")
                .because("transition_too_long"),
        );
    }
    if items.len() > MAX_ITEMS {
        return Err(invalid(format!(
            "A playlist can have {MAX_ITEMS} items at most. Remove some and save."
        ))
        .because("too_many_items")
        .with("max", MAX_ITEMS));
    }
    let too_long = |ms: u64| {
        (ms > MAX_DURATION_MS).then(|| {
            invalid("An item can show for 24 hours at most. Shorten it and save.")
                .because("duration_too_long")
                .with("max_ms", MAX_DURATION_MS)
        })
    };
    if let Some(e) = too_long(defaults.image_duration_ms) {
        return Err(e);
    }
    let mut ids: HashSet<Uuid> = HashSet::new();
    for (i, item) in items.iter_mut().enumerate() {
        let id = *item.id.get_or_insert_with(Uuid::new_v4);
        if !ids.insert(id) {
            return Err(
                invalid(format!("Item {id} appears twice. Remove one and save."))
                    .because("item_repeated")
                    .with("item_id", id),
            );
        }
        match item.kind {
            ItemKind::Video | ItemKind::Image => {
                let m = item.media_id.as_ref().ok_or_else(|| {
                    invalid(format!("Item {i} needs a file. Pick one."))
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
                    return Err(invalid(format!(
                        "Item {i} can't have pages. Remove them and save."
                    ))
                    .because("item_has_pages")
                    .with("item", i));
                }
            }
            ItemKind::Sequence => {
                if item.media_id.is_some() {
                    return Err(invalid(format!(
                        "Item {i} can't have a file of its own. Remove it and save."
                    ))
                    .because("item_has_media")
                    .with("item", i));
                }
                let pages = item.pages.as_ref().filter(|p| !p.is_empty());
                let pages = pages.ok_or_else(|| {
                    invalid(format!("Item {i} needs pages. Add at least one."))
                        .because("item_needs_pages")
                        .with("item", i)
                })?;
                for m in pages {
                    check(m, "image")?;
                }
            }
        }
        canvas::check_item(
            i,
            item,
            before.get(&id).copied(),
            &section_ids,
            &media,
            check,
        )?;
        if let Some(e) = item.duration_ms.and_then(too_long) {
            return Err(e.with("item", i));
        }
        check_show_dates(item).map_err(|e| e.with("item", i))?;
        if item.volume.is_some_and(|v| !(0.0..=1.0).contains(&v)) {
            return Err(invalid(format!(
                "Item {i} volume must be between 0 and 1. Change it and save."
            ))
            .because("item_volume")
            .with("item", i));
        }
        if item
            .transition
            .as_ref()
            .is_some_and(|t| t.duration_ms > 10000)
        {
            return Err(invalid(format!(
                "Item {i} transition can be 10 seconds at most. Shorten it and save."
            ))
            .because("item_transition_too_long")
            .with("item", i));
        }
    }

    let cue_rows: Vec<(String, String)> = sqlx::query_as("SELECT id, space_id FROM soundtracks")
        .fetch_all(&s.db)
        .await?;
    let known: HashMap<String, String> = cue_rows.into_iter().collect();
    if let Some(c) = soundtrack {
        check_cue(space_id, c, &known, None)?;
    }
    for (i, item) in items.iter().enumerate() {
        if let Some(c) = &item.soundtrack {
            check_cue(space_id, c, &known, Some(i))?;
        }
    }
    check_size(items, sections)?;
    check_overlays(s, items, stored, &media).await?;
    let played = canvas::files_of(items, sections);
    let designed = canvas::source_files(items)
        .into_iter()
        .filter(|id| media.contains_key(id) && !played.contains(id))
        .collect();
    Ok(Held { played, designed })
}

fn overlays(items: &[PlaylistItem]) -> impl Iterator<Item = Uuid> + '_ {
    items
        .iter()
        .filter_map(|i| i.slide()?.overlay.as_ref())
        .flat_map(Overlay::ids)
}

/// Reads each overlay the playlist didn't have before: a file that was fine stays fine.
async fn check_overlays(
    s: &AppState,
    items: &[PlaylistItem],
    stored: &[PlaylistItem],
    media: &HashMap<String, canvas::FileInfo>,
) -> ApiResult<()> {
    let mut seen: HashSet<Uuid> = overlays(stored).collect();
    for id in overlays(items) {
        if let Some(file) = media.get(&id.to_string()).filter(|_| seen.insert(id)) {
            canvas::check_overlay(s, file).await?;
        }
    }
    Ok(())
}

fn check_size(items: &[PlaylistItem], sections: &[Section]) -> ApiResult<()> {
    let size = serde_json::to_vec(items)?.len() + serde_json::to_vec(sections)?.len();
    if size > canvas::MAX_PLAYLIST_BYTES {
        return Err(
            invalid("This playlist's designs are too large. Split it into two playlists.")
                .because("playlist_too_large")
                .with("max_bytes", canvas::MAX_PLAYLIST_BYTES),
        );
    }
    Ok(())
}

/// Show dates are well formed and leave some time to show.
fn check_show_dates(item: &PlaylistItem) -> ApiResult<()> {
    let bad = || {
        invalid("An item's show dates are wrong. The end must be after the start.")
            .because("item_show_dates")
    };
    let read = |v: Option<&str>| v.map(|v| show_dates::parse(v).ok_or_else(bad)).transpose();
    match (read(item.show_from())?, read(item.show_until())?) {
        (Some(from), Some(until)) if until <= from => Err(bad()),
        _ => Ok(()),
    }
}
