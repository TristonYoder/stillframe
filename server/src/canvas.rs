//! The canvas fields of playlists and templates: what files they name, what is allowed in them,
//! and what of them a player gets. See `docs/canvas-model.md`.

use std::collections::{HashMap, HashSet};

use serde_json::Value;
use uuid::Uuid;

use crate::{
    error::{ApiError, ApiResult},
    models::{ClipAudio, ItemKind, Overlay, Playlist, PlaylistItem, Section},
    state::AppState,
};

/// The version of the canvas fields in the device manifest.
pub const MANIFEST_VERSION: u32 = 1;
pub const MAX_NOTES_CHARS: usize = 4000;
pub const MAX_SECTIONS: usize = 200;
pub const MAX_ITEMS: usize = 1000;
pub const MAX_DURATION_MS: u64 = 24 * 60 * 60 * 1000;
pub const MAX_SLIDE_SOURCE_BYTES: usize = 256 * 1024;
pub const MAX_TEMPLATE_SOURCE_BYTES: usize = 1024 * 1024;
/// A playlist's items and sections together, as stored.
pub const MAX_PLAYLIST_BYTES: usize = 12 * 1024 * 1024;
/// A playlist request body.
pub const MAX_PLAYLIST_BODY: usize = 16 * 1024 * 1024;

/// The files a player needs for one item.
pub fn item_files(item: &PlaylistItem) -> Vec<Uuid> {
    let mut out = Vec::new();
    match item.kind {
        ItemKind::Video | ItemKind::Image => out.extend(item.media_id),
        ItemKind::Sequence => out.extend(item.pages.iter().flatten()),
    }
    if let Some(slide) = item.slide() {
        out.extend(slide.overlay.iter().flat_map(Overlay::ids));
        out.extend(slide.video);
    }
    out
}

/// The backdrop file of the section `item` is in.
pub fn backdrop_file(sections: &[Section], item: &PlaylistItem) -> Option<Uuid> {
    let id = item.section_id()?;
    let section = sections.iter().find(|s| s.id == id)?;
    section.backdrop.as_ref().map(|b| b.media_id)
}

/// The files items and section backdrops show.
pub fn files_of(items: &[PlaylistItem], sections: &[Section]) -> HashSet<String> {
    let backdrops = sections
        .iter()
        .filter_map(|s| s.backdrop.as_ref())
        .map(|b| b.media_id);
    items
        .iter()
        .flat_map(item_files)
        .chain(backdrops)
        .map(|id| id.to_string())
        .collect()
}

/// Every string in `value` that reads as an id. The editor's source names files this way.
pub fn ids_in(value: &Value, out: &mut HashSet<String>) {
    match value {
        Value::String(s) if s.len() == 36 && Uuid::parse_str(s).is_ok() => {
            out.insert(s.clone());
        }
        Value::Array(a) => a.iter().for_each(|v| ids_in(v, out)),
        Value::Object(o) => o.values().for_each(|v| ids_in(v, out)),
        _ => {}
    }
}

/// Ids the editor's sources name; those that are files count as used.
pub fn source_files(items: &[PlaylistItem]) -> HashSet<String> {
    let mut out = HashSet::new();
    for source in items.iter().filter_map(|i| i.slide()?.source.as_ref()) {
        ids_in(source, &mut out);
    }
    out
}

/// Replaces ids in a copied slide's source.
pub fn swap_ids(value: &mut Value, map: &HashMap<String, String>) {
    match value {
        Value::String(s) => {
            if let Some(new) = map.get(s) {
                s.clone_from(new);
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|v| swap_ids(v, map)),
        Value::Object(o) => o.values_mut().for_each(|v| swap_ids(v, map)),
        _ => {}
    }
}

/// Drops items whose file is gone, and the parts of a slide or section that are.
pub fn prune_missing(pl: &mut Playlist, missing: &HashSet<String>) {
    let gone = |m: &Uuid| missing.contains(&m.to_string());
    pl.items.retain_mut(|item| {
        if let Some(slide) = item.slide_mut() {
            let had_overlay = slide.overlay.is_some();
            if let Some(o) = slide.overlay.as_mut() {
                o.uhd = o.uhd.filter(|m| !gone(m));
                o.hd = o.hd.filter(|m| !gone(m));
                if o.ids().next().is_none() {
                    slide.overlay = None;
                }
            }
            // Without all of its parts the slide shows as its flat picture.
            if slide.video.as_ref().is_some_and(gone) || (had_overlay && slide.overlay.is_none()) {
                slide.video = None;
                slide.overlay = None;
            }
            if slide.overlay.is_none() && slide.video.is_none() && slide.source.is_none() {
                item.slide = None;
            }
        }
        match item.kind {
            ItemKind::Video | ItemKind::Image => !item.media_id.as_ref().is_some_and(gone),
            ItemKind::Sequence => {
                if let Some(pages) = item.pages.as_mut() {
                    pages.retain(|m| !gone(m));
                }
                item.pages.as_ref().is_some_and(|p| !p.is_empty())
            }
        }
    });
    for section in &mut pl.sections {
        if section.backdrop.as_ref().is_some_and(|b| gone(&b.media_id)) {
            section.backdrop = None;
        }
    }
}

/// Removes what only an editor reads.
pub fn strip_for_player(pl: &mut Playlist) {
    for item in &mut pl.items {
        item.notes = None;
        if let Some(slide) = item.slide_mut() {
            slide.source = None;
            slide.theme_rev = None;
            slide.renderer_version = None;
            if slide.overlay.is_none() && slide.video.is_none() {
                item.slide = None;
            }
        }
    }
    let used: HashSet<Uuid> = pl
        .items
        .iter()
        .filter_map(PlaylistItem::section_id)
        .collect();
    pl.sections.retain(|s| used.contains(&s.id));
}

/// An item sent without an id is the stored one at its place, if that one shows the same files
/// and no other item claims it.
fn adopt_ids(
    items: &mut [PlaylistItem],
    stored: &HashMap<Uuid, &PlaylistItem>,
    by_position: &[PlaylistItem],
) {
    let mut claimed: HashSet<Uuid> = items.iter().filter_map(|i| i.id).collect();
    for (item, old) in items.iter_mut().zip(by_position) {
        let same =
            item.kind == old.kind && item.media_id == old.media_id && item.pages == old.pages;
        let Some(id) = old.id.filter(|id| same && stored.contains_key(id)) else {
            continue;
        };
        if item.id.is_none() && claimed.insert(id) {
            item.id = Some(id);
        }
    }
}

/// Older apps don't send the canvas fields: an item keeps the ones it has unless the update
/// names them. What belongs to the picture is kept only while the item shows the same one.
pub fn keep_fields(items: &mut [PlaylistItem], sections: &[Section], stored: &[PlaylistItem]) {
    let by_position = stored;
    let mut stored: HashMap<Uuid, &PlaylistItem> = stored
        .iter()
        .filter_map(|item| Some((item.id?, item)))
        .collect();
    let known: HashSet<Uuid> = sections.iter().map(|s| s.id).collect();
    adopt_ids(items, &stored, by_position);
    for item in items {
        // Taken once: this runs before repeated ids are refused, and a slide can be large.
        let Some(old) = item.id.and_then(|id| stored.remove(&id)) else {
            continue;
        };
        if item.show_from.is_none() {
            item.show_from.clone_from(&old.show_from);
        }
        if item.show_until.is_none() {
            item.show_until.clone_from(&old.show_until);
        }
        if item.section_id.is_none() && old.section_id().is_some_and(|s| known.contains(&s)) {
            item.section_id = old.section_id;
        }
        if item.notes.is_none() {
            item.notes.clone_from(&old.notes);
        }
        if item.kind != old.kind || item.media_id != old.media_id {
            continue;
        }
        if item.slide.is_none() {
            item.slide.clone_from(&old.slide);
        }
        if item.trim_in_ms.is_none() {
            item.trim_in_ms = old.trim_in_ms;
        }
        if item.trim_out_ms.is_none() {
            item.trim_out_ms = old.trim_out_ms;
        }
        if item.poster_ms.is_none() {
            item.poster_ms = old.poster_ms;
        }
    }
}

/// One of the server's files, as far as a playlist's checks care.
#[derive(sqlx::FromRow)]
pub struct FileInfo {
    pub id: String,
    pub kind: String,
    pub space_id: String,
    pub missing: bool,
    pub mime: String,
    pub duration_ms: Option<i64>,
    pub object_key: String,
}

pub const FILE_INFO: &str =
    "SELECT id, kind, space_id, missing_at IS NOT NULL AS missing, mime, duration_ms, object_key
     FROM media";

fn invalid(reason: &'static str, msg: impl Into<String>) -> ApiError {
    ApiError::unprocessable("invalid_playlist", msg).because(reason)
}

pub fn check_sections(sections: &[Section]) -> ApiResult<()> {
    if sections.len() > MAX_SECTIONS {
        return Err(invalid(
            "too_many_sections",
            format!("A playlist can have {MAX_SECTIONS} sections at most. Remove some and save."),
        )
        .with("max", MAX_SECTIONS));
    }
    let mut seen = HashSet::new();
    for section in sections {
        if !seen.insert(section.id) {
            return Err(invalid(
                "section_repeated",
                "Two sections have the same id. Remove one and save.",
            )
            .with("section_id", section.id));
        }
        if section
            .backdrop
            .as_ref()
            .is_some_and(|b| b.audio == ClipAudio::Inherit)
        {
            return Err(invalid(
                "backdrop_audio",
                "Choose how the backdrop sounds and save.",
            ));
        }
    }
    Ok(())
}

/// Checks an editor's source: an object within `max` bytes whose layers, if it has any, each
/// say their type. Everything else in it is the editor's own.
pub fn check_source(source: &Value, max: usize) -> Result<(), (&'static str, String)> {
    let bad = |m: &str| ("source_invalid", m.to_string());
    let Some(object) = source.as_object() else {
        return Err(bad(
            "The design couldn't be read. Update the app and save again.",
        ));
    };
    if let Some(layers) = object.get("layers") {
        let ok = layers.as_array().is_some_and(|l| {
            l.iter()
                .all(|v| v.get("type").is_some_and(Value::is_string))
        });
        if !ok {
            return Err(bad(
                "A layer couldn't be read. Update the app and save again.",
            ));
        }
    }
    if serde_json::to_vec(source).map_or(usize::MAX, |b| b.len()) > max {
        return Err((
            "source_too_large",
            format!(
                "This design is over {} KB. Remove some layers or text and save.",
                max / 1024
            ),
        ));
    }
    Ok(())
}

/// Whether this item's trim or poster differs from what was stored, or shows another video.
fn timing_changed(item: &PlaylistItem, old: Option<&PlaylistItem>) -> bool {
    old.is_none_or(|o| {
        (item.trim_in_ms(), item.trim_out_ms(), item.poster_ms())
            != (o.trim_in_ms(), o.trim_out_ms(), o.poster_ms())
            || video_of(item) != video_of(o)
    })
}

/// The video an item's trim applies to.
pub fn video_of(item: &PlaylistItem) -> Option<Uuid> {
    match item.kind {
        ItemKind::Video => item.media_id,
        _ => item.slide().and_then(|s| s.video),
    }
}

/// Checks one item's canvas fields. `check` refuses a file that isn't usable here or isn't of
/// the kind asked for. Trim is checked only when it changes, so a file replaced by a shorter
/// one never blocks an unrelated save.
pub fn check_item(
    i: usize,
    item: &PlaylistItem,
    old: Option<&PlaylistItem>,
    sections: &HashSet<Uuid>,
    files: &HashMap<String, FileInfo>,
    check: impl Fn(&Uuid, &str) -> ApiResult<()>,
) -> ApiResult<()> {
    let at = |e: ApiError| e.with("item", i);
    if item.section_id().is_some_and(|s| !sections.contains(&s)) {
        return Err(at(invalid(
            "item_section",
            format!("Item {i} is in a section that isn't in this playlist. Move it and save."),
        )));
    }
    if item
        .notes()
        .is_some_and(|n| n.chars().count() > MAX_NOTES_CHARS)
    {
        return Err(at(invalid(
            "notes_too_long",
            format!("Notes can be {MAX_NOTES_CHARS} characters at most. Shorten them and save."),
        )));
    }
    if let Some(slide) = item.slide() {
        if item.kind != ItemKind::Image {
            return Err(at(invalid(
                "slide_kind",
                format!("Item {i} can't be a slide. A slide needs a picture."),
            )));
        }
        for m in slide.overlay.iter().flat_map(Overlay::ids) {
            check(&m, "image").map_err(at)?;
        }
        if let Some(m) = &slide.video {
            check(m, "video").map_err(at)?;
        }
        if let Some(source) = &slide.source {
            check_source(source, MAX_SLIDE_SOURCE_BYTES)
                .map_err(|(reason, m)| at(invalid(reason, m)))?;
        }
    }
    if !timing_changed(item, old) {
        return Ok(());
    }
    let (from, to, poster) = (item.trim_in_ms(), item.trim_out_ms(), item.poster_ms());
    if from.is_none() && to.is_none() && poster.is_none() {
        return Ok(());
    }
    let Some(video) = video_of(item) else {
        // Kept from a video the item no longer has.
        if old.is_some() && (from, to, poster) == old.map_or((None, None, None), timing) {
            return Ok(());
        }
        return Err(at(invalid(
            "trim_without_video",
            format!("Item {i} has no video to trim. Remove the trim and save."),
        )));
    };
    let duration = files
        .get(&video.to_string())
        .and_then(|f| u64::try_from(f.duration_ms?).ok());
    let order = from.zip(to).is_some_and(|(a, b)| a >= b);
    let past = duration.is_some_and(|d| {
        from.is_some_and(|a| a >= d) || to.is_some_and(|b| b > d) || poster.is_some_and(|p| p > d)
    });
    if order || to == Some(0) {
        return Err(at(invalid(
            "trim_order",
            format!("Item {i} must end after it starts. Change the trim and save."),
        )));
    }
    if past {
        return Err(at(invalid(
            "trim_past_end",
            format!("Item {i} is trimmed past the end of its video. Change the trim and save."),
        )
        .with("duration_ms", duration.unwrap_or(0))));
    }
    Ok(())
}

fn timing(item: &PlaylistItem) -> (Option<u64>, Option<u64>, Option<u64>) {
    (item.trim_in_ms(), item.trim_out_ms(), item.poster_ms())
}

pub const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";

/// Whether the bytes start a PNG that can be see-through: an alpha channel, or a `tRNS` chunk.
fn png_has_alpha(head: &[u8]) -> bool {
    if !head.starts_with(PNG_SIGNATURE) {
        return false;
    }
    let mut at = 8;
    while let Some(chunk) = head.get(at..at + 8) {
        let len = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) as usize;
        match &chunk[4..8] {
            // Colour type 4 is grey with alpha, 6 is colour with alpha.
            b"IHDR" => {
                if matches!(head.get(at + 17), Some(4 | 6)) {
                    return true;
                }
            }
            b"tRNS" => return true,
            b"IDAT" => return false,
            _ => {}
        }
        at = at.saturating_add(len).saturating_add(12);
    }
    false
}

/// Whether the stored file at `key` is a PNG with alpha; `None` if nothing is there yet.
async fn object_has_alpha(s: &AppState, key: &str) -> ApiResult<Option<bool>> {
    let Some(mut response) = s.storage()?.open(key, 0).await? else {
        return Ok(None);
    };
    // The header and `tRNS` come before the picture data.
    let mut head = Vec::new();
    while head.len() < 64 * 1024 {
        match response.chunk().await.map_err(ApiError::internal)? {
            Some(chunk) => head.extend_from_slice(&chunk),
            None => break,
        }
    }
    Ok(Some(png_has_alpha(&head)))
}

/// Reads enough of an overlay to see that it is a PNG with alpha.
pub async fn check_overlay(s: &AppState, file: &FileInfo) -> ApiResult<()> {
    let refuse = || {
        invalid(
            "overlay_not_png",
            "An overlay must be a PNG with a see-through background. Make it again and save.",
        )
        .with("media", file.id.clone())
    };
    if file.mime != "image/png" {
        return Err(refuse());
    }
    match object_has_alpha(s, &file.object_key).await? {
        Some(true) => Ok(()),
        Some(false) => Err(refuse()),
        None => Err(invalid(
            "overlay_not_uploaded",
            "An overlay hasn't finished uploading. Upload it again, then save.",
        )
        .with("media", file.id.clone())),
    }
}

/// Whether a slide shows this file as an overlay, in a playlist or one in Recently Deleted.
pub async fn used_as_overlay(s: &AppState, media_id: &str) -> ApiResult<bool> {
    let (used,): (bool,) = sqlx::query_as(
        "SELECT EXISTS (
           SELECT 1 FROM (
               SELECT items FROM playlists
               UNION ALL SELECT data ->> '$.playlist.items' FROM trash WHERE kind = 'playlist') pl,
             json_each(pl.items) i
           WHERE i.value ->> '$.slide.overlay.\"2160\"' = ?1
              OR i.value ->> '$.slide.overlay.\"1080\"' = ?1)",
    )
    .bind(media_id)
    .fetch_one(&s.db)
    .await?;
    Ok(used)
}

/// Checks a new version of an overlay file. `key` is its upload, when the bytes change.
pub async fn check_overlay_replacement(
    s: &AppState,
    mime: &str,
    key: Option<&str>,
) -> ApiResult<()> {
    let see_through = match key {
        _ if mime != "image/png" => false,
        Some(key) => object_has_alpha(s, key).await? == Some(true),
        None => true,
    };
    see_through.then_some(()).ok_or_else(|| {
        ApiError::unprocessable(
            "overlay_not_png",
            "A slide uses this file as an overlay. Replace it with a PNG that has a see-through background.",
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(color_type: u8, extra: &[&[u8; 4]]) -> Vec<u8> {
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut chunk = |name: &[u8; 4], data: &[u8]| {
            out.extend((data.len() as u32).to_be_bytes());
            out.extend(name);
            out.extend(data);
            out.extend([0; 4]);
        };
        chunk(b"IHDR", &[0, 0, 0, 1, 0, 0, 0, 1, 8, color_type, 0, 0, 0]);
        for name in extra {
            chunk(name, &[0]);
        }
        chunk(b"IDAT", &[0]);
        out
    }

    #[test]
    fn only_pngs_that_can_be_see_through_have_alpha() {
        assert!(png_has_alpha(&png(6, &[])));
        assert!(png_has_alpha(&png(4, &[])));
        assert!(png_has_alpha(&png(3, &[b"tRNS"])));
        assert!(!png_has_alpha(&png(2, &[])));
        assert!(!png_has_alpha(&png(3, &[b"PLTE"])));
        assert!(!png_has_alpha(b"\x89PNG\r\n\x1a\n"));
        assert!(!png_has_alpha(b"\xff\xd8\xff"));
    }

    #[test]
    fn source_is_shape_checked_and_capped() {
        let ok = serde_json::json!({ "layers": [{ "type": "text", "anything": [1] }] });
        assert!(check_source(&ok, 1024).is_ok());
        for bad in [
            serde_json::json!([]),
            serde_json::json!({ "layers": {} }),
            serde_json::json!({ "layers": [{}] }),
        ] {
            assert_eq!(check_source(&bad, 1024).unwrap_err().0, "source_invalid");
        }
        assert_eq!(check_source(&ok, 10).unwrap_err().0, "source_too_large");
    }

    #[test]
    fn a_stored_slide_is_copied_into_one_item_only() {
        let id = Uuid::new_v4();
        let item = |extra: serde_json::Value| -> PlaylistItem {
            let mut v = serde_json::json!({ "id": id, "kind": "image" });
            for (k, x) in extra.as_object().unwrap() {
                v[k] = x.clone();
            }
            serde_json::from_value(v).unwrap()
        };
        let stored = vec![item(serde_json::json!({ "notes": "n".repeat(1000) }))];
        let mut sent = vec![item(serde_json::json!({})); 3];
        keep_fields(&mut sent, &[], &stored);
        let kept = sent.iter().filter(|i| i.notes.is_some()).count();
        assert_eq!(kept, 1);
    }
}
