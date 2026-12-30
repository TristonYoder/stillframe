use serde::{Deserialize, Deserializer, Serialize};
use sqlx::FromRow;
use uuid::Uuid;

use crate::assignments::Capabilities;
use crate::auth::SpaceRole;

pub fn double_option<'de, D, T>(d: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(d).map(Some)
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum MediaKind {
    Video,
    Image,
    Audio,
}

impl MediaKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Image => "image",
            Self::Audio => "audio",
        }
    }
}

#[derive(Deserialize)]
pub struct MediaInput {
    pub folder_id: String,
    pub name: String,
    pub kind: MediaKind,
    pub sha256: String,
    pub mime: String,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub duration_ms: Option<i64>,
    pub codec: Option<String>,
    pub hdr: Option<bool>,
    pub frame_rate: Option<f64>,
    pub source_filename: Option<String>,
    pub source_sha256: Option<String>,
    pub source_fingerprint: Option<String>,
    pub thumbnail_sha256: Option<String>,
    /// A slide's picture, made by the editor: served to players, never listed.
    #[serde(default)]
    pub slide_render: bool,
}

#[derive(Deserialize)]
pub struct MediaPatch {
    pub name: Option<String>,
    pub folder_id: Option<String>,
}

#[derive(Serialize, FromRow, Clone, Debug)]
pub struct Media {
    pub id: String,
    pub space_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<String>,
    pub name: String,
    /// Where the file sits in its space's folders, for display.
    pub path: String,
    /// The bucket key. Never changes for an upload; shared only by copies.
    #[serde(skip)]
    pub object_key: String,
    pub kind: String,
    pub sha256: String,
    pub mime: String,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub duration_ms: Option<i64>,
    pub codec: Option<String>,
    pub hdr: Option<bool>,
    pub frame_rate: Option<f64>,
    pub source_filename: Option<String>,
    pub source_sha256: Option<String>,
    pub source_fingerprint: Option<String>,
    pub thumbnail_sha256: Option<String>,
    pub size: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing_at: Option<String>,
    pub created_by: Option<String>,
    pub created_at: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub slide_render: bool,
    #[sqlx(skip)]
    pub missing: bool,
    #[sqlx(skip)]
    pub access: &'static str,
}

impl Media {
    pub fn with_access(mut self, access: &'static str) -> Self {
        self.missing = self.missing_at.is_some();
        self.access = access;
        self
    }
}

pub const MEDIA_COLUMNS: &str = "id, space_id, folder_id, name, path, object_key, kind, sha256, mime, width, height, duration_ms, codec, hdr, frame_rate, source_filename, source_sha256, source_fingerprint, thumbnail_sha256, size, missing_at, created_by, created_at, slide_render";

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum TransitionType {
    Cut,
    Dissolve,
    Push,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Transition {
    #[serde(rename = "type")]
    pub kind: TransitionType,
    pub duration_ms: u32,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug)]
#[serde(rename_all = "snake_case")]
pub enum DefaultThen {
    Auto,
    Hold,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug)]
#[serde(rename_all = "snake_case")]
pub enum DefaultWaiting {
    HoldLastFrame,
    Loop,
    Black,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug)]
#[serde(rename_all = "snake_case")]
pub enum DefaultClipAudio {
    Mute,
    Play,
    DuckBed,
    PauseBed,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(default)]
pub struct PlaylistDefaults {
    pub then: DefaultThen,
    pub while_waiting: DefaultWaiting,
    pub transition: Transition,
    pub image_duration_ms: u64,
    pub clip_audio: DefaultClipAudio,
}

impl PlaylistDefaults {
    /// Defaults for a newly created playlist.
    pub fn for_new_playlist() -> Self {
        Self {
            then: DefaultThen::Hold,
            ..Self::default()
        }
    }
}

impl Default for PlaylistDefaults {
    fn default() -> Self {
        Self {
            then: DefaultThen::Auto,
            while_waiting: DefaultWaiting::HoldLastFrame,
            transition: Transition {
                kind: TransitionType::Dissolve,
                duration_ms: 1000,
            },
            image_duration_ms: 10000,
            clip_audio: DefaultClipAudio::DuckBed,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    Video,
    Image,
    Sequence,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug)]
#[serde(rename_all = "snake_case")]
pub enum AdvanceMode {
    Inherit,
    Auto,
    Hold,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug)]
#[serde(rename_all = "snake_case")]
pub enum WaitingDisplay {
    Inherit,
    HoldLastFrame,
    Loop,
    Black,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum ClipAudio {
    Inherit,
    Mute,
    Play,
    DuckBed,
    PauseBed,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct PlaylistItem {
    pub id: Option<Uuid>,
    pub kind: ItemKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub media_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pages: Option<Vec<Uuid>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub play_count: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub then: Option<AdvanceMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub while_waiting: Option<WaitingDisplay>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub transition: Option<Transition>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub clip_audio: Option<ClipAudio>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume: Option<f64>,
    #[serde(default, skip_serializing_if = "is_inherit")]
    pub soundtrack: Option<SoundtrackCue>,
    /// Show dates, see `show_dates`. An update that leaves a key out keeps the stored value;
    /// null clears it.
    #[serde(
        default,
        deserialize_with = "double_option",
        skip_serializing_if = "unset"
    )]
    pub show_from: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "double_option",
        skip_serializing_if = "unset"
    )]
    pub show_until: Option<Option<String>>,
    /// The canvas fields follow the show dates' rule: left out keeps, null clears.
    #[serde(
        default,
        deserialize_with = "double_option",
        skip_serializing_if = "unset"
    )]
    pub section_id: Option<Option<Uuid>>,
    #[serde(
        default,
        deserialize_with = "double_option",
        skip_serializing_if = "unset"
    )]
    pub trim_in_ms: Option<Option<u64>>,
    #[serde(
        default,
        deserialize_with = "double_option",
        skip_serializing_if = "unset"
    )]
    pub trim_out_ms: Option<Option<u64>>,
    #[serde(
        default,
        deserialize_with = "double_option",
        skip_serializing_if = "unset"
    )]
    pub poster_ms: Option<Option<u64>>,
    #[serde(
        default,
        deserialize_with = "double_option",
        skip_serializing_if = "unset"
    )]
    pub notes: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "double_option",
        skip_serializing_if = "unset"
    )]
    pub slide: Option<Option<Slide>>,
}

fn unset<T>(value: &Option<Option<T>>) -> bool {
    matches!(value, None | Some(None))
}

impl PlaylistItem {
    pub fn show_from(&self) -> Option<&str> {
        self.show_from.as_ref()?.as_deref()
    }

    pub fn show_until(&self) -> Option<&str> {
        self.show_until.as_ref()?.as_deref()
    }

    pub fn section_id(&self) -> Option<Uuid> {
        self.section_id.flatten()
    }

    pub fn trim_in_ms(&self) -> Option<u64> {
        self.trim_in_ms.flatten()
    }

    pub fn trim_out_ms(&self) -> Option<u64> {
        self.trim_out_ms.flatten()
    }

    pub fn poster_ms(&self) -> Option<u64> {
        self.poster_ms.flatten()
    }

    pub fn notes(&self) -> Option<&str> {
        self.notes.as_ref()?.as_deref()
    }

    pub fn slide(&self) -> Option<&Slide> {
        self.slide.as_ref()?.as_ref()
    }

    pub fn slide_mut(&mut self) -> Option<&mut Slide> {
        self.slide.as_mut()?.as_mut()
    }
}

/// A run of items that may share a backdrop.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Section {
    pub id: Uuid,
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backdrop: Option<Backdrop>,
}

/// A video that keeps playing under the slides of its section.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Backdrop {
    pub media_id: Uuid,
    #[serde(default = "muted")]
    pub audio: ClipAudio,
    #[serde(default)]
    pub shade: Shade,
    #[serde(default)]
    pub fit: Fit,
}

fn muted() -> ClipAudio {
    ClipAudio::Mute
}

/// Where the player darkens a backdrop, under the overlay.
#[derive(Serialize, Deserialize, Clone, Copy, Default, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Shade {
    #[default]
    None,
    Left,
    Right,
    Top,
    Bottom,
    Full,
}

#[derive(Serialize, Deserialize, Clone, Copy, Default, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Fit {
    #[default]
    Fill,
    Fit,
}

/// One composed picture. The item's `media_id` is the flat composite.
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct Slide {
    /// Transparent pictures shown over a video.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overlay: Option<Overlay>,
    /// The slide's own video, when it isn't in a section with a backdrop.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video: Option<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme_rev: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub renderer_version: Option<i64>,
    /// The editor's layers. Kept as sent; players never get it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<serde_json::Value>,
}

/// One overlay per output height.
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct Overlay {
    #[serde(default, rename = "2160", skip_serializing_if = "Option::is_none")]
    pub uhd: Option<Uuid>,
    #[serde(default, rename = "1080", skip_serializing_if = "Option::is_none")]
    pub hd: Option<Uuid>,
}

impl Overlay {
    pub fn ids(&self) -> impl Iterator<Item = Uuid> {
        [self.uhd, self.hd].into_iter().flatten()
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum CueMode {
    Inherit,
    Set,
    Off,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SoundtrackCue {
    pub mode: CueMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub soundtrack_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume: Option<f64>,
}

fn is_inherit(cue: &Option<SoundtrackCue>) -> bool {
    matches!(
        cue,
        None | Some(SoundtrackCue {
            mode: CueMode::Inherit,
            soundtrack_id: None,
            volume: None,
        })
    )
}

#[derive(Deserialize)]
pub struct PlaylistInput {
    pub space_id: String,
    pub name: String,
    #[serde(default)]
    pub folder_id: Option<String>,
    #[serde(rename = "loop")]
    pub looping: Option<bool>,
    pub defaults: Option<PlaylistDefaults>,
    #[serde(default)]
    pub items: Vec<PlaylistItem>,
    #[serde(default)]
    pub sections: Vec<Section>,
    #[serde(default)]
    pub soundtrack: Option<SoundtrackCue>,
}

#[derive(Deserialize)]
pub struct PlaylistUpdate {
    pub base_version: i64,
    pub name: String,
    #[serde(rename = "loop")]
    pub looping: bool,
    pub defaults: PlaylistDefaults,
    pub items: Vec<PlaylistItem>,
    /// Left out keeps the stored sections.
    #[serde(default)]
    pub sections: Option<Vec<Section>>,
    #[serde(default)]
    pub soundtrack: Option<SoundtrackCue>,
}

#[derive(Serialize, Clone, Debug)]
pub struct Playlist {
    pub id: String,
    pub space_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<String>,
    pub name: String,
    pub version: i64,
    #[serde(rename = "loop")]
    pub looping: bool,
    pub defaults: PlaylistDefaults,
    pub items: Vec<PlaylistItem>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub sections: Vec<Section>,
    #[serde(default, skip_serializing_if = "is_inherit")]
    pub soundtrack: Option<SoundtrackCue>,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_by: Option<String>,
    /// What the caller may do: `edit` or `view`.
    pub access: &'static str,
    /// The organization's time zone, which item show dates are written in.
    pub timezone: String,
}

#[derive(FromRow)]
pub struct PlaylistRow {
    pub id: String,
    pub space_id: String,
    pub folder_id: Option<String>,
    pub name: String,
    pub version: i64,
    #[sqlx(rename = "loop")]
    pub looping: bool,
    pub defaults: String,
    pub items: String,
    pub sections: String,
    pub soundtrack: Option<String>,
    pub updated_at: String,
    pub updated_by: Option<String>,
}

pub const PLAYLIST_COLUMNS: &str =
    "id, space_id, folder_id, name, version, loop, defaults, items, sections, soundtrack, updated_at, updated_by";

impl PlaylistRow {
    pub fn into_playlist(self) -> Result<Playlist, serde_json::Error> {
        Ok(Playlist {
            id: self.id,
            space_id: self.space_id,
            folder_id: self.folder_id,
            name: self.name,
            version: self.version,
            looping: self.looping,
            defaults: serde_json::from_str(&self.defaults)?,
            items: serde_json::from_str(&self.items)?,
            sections: serde_json::from_str(&self.sections)?,
            soundtrack: match &self.soundtrack {
                Some(s) => Some(serde_json::from_str(s)?),
                None => None,
            },
            updated_at: self.updated_at,
            updated_by: self.updated_by,
            access: "view",
            timezone: String::new(),
        })
    }
}

#[derive(Deserialize)]
pub struct SoundtrackInput {
    pub space_id: String,
    pub name: String,
    #[serde(default)]
    pub folder_id: Option<String>,
    #[serde(default)]
    pub shuffle: bool,
    pub volume: Option<f64>,
    pub duck_volume: Option<f64>,
    pub fade_ms: Option<i64>,
    #[serde(default)]
    pub tracks: Vec<Uuid>,
}

#[derive(Deserialize)]
pub struct SoundtrackUpdate {
    pub base_version: i64,
    pub name: String,
    #[serde(default)]
    pub shuffle: bool,
    pub volume: f64,
    pub duck_volume: f64,
    pub fade_ms: i64,
    pub tracks: Vec<Uuid>,
}

#[derive(Deserialize)]
pub struct SoundtrackPatch {
    pub folder_id: Option<String>,
}

#[derive(Serialize, Clone, Debug)]
pub struct Soundtrack {
    pub id: String,
    pub space_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub folder_id: Option<String>,
    pub name: String,
    pub version: i64,
    pub shuffle: bool,
    pub volume: f64,
    pub duck_volume: f64,
    pub fade_ms: i64,
    pub tracks: Vec<Uuid>,
    pub updated_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_by: Option<String>,
    /// What the caller may do: `edit` or `view`.
    pub access: &'static str,
}

#[derive(FromRow)]
pub struct SoundtrackRow {
    pub id: String,
    pub space_id: String,
    pub folder_id: Option<String>,
    pub name: String,
    pub version: i64,
    pub shuffle: bool,
    pub volume: f64,
    pub duck_volume: f64,
    pub fade_ms: i64,
    pub tracks: String,
    pub updated_at: String,
    pub updated_by: Option<String>,
}

pub const SOUNDTRACK_COLUMNS: &str =
    "id, space_id, folder_id, name, version, shuffle, volume, duck_volume, fade_ms, tracks, updated_at, updated_by";

impl SoundtrackRow {
    pub fn into_soundtrack(self) -> Result<Soundtrack, serde_json::Error> {
        Ok(Soundtrack {
            id: self.id,
            space_id: self.space_id,
            folder_id: self.folder_id,
            name: self.name,
            version: self.version,
            shuffle: self.shuffle,
            volume: self.volume,
            duck_volume: self.duck_volume,
            fade_ms: self.fade_ms,
            tracks: serde_json::from_str(&self.tracks)?,
            updated_at: self.updated_at,
            updated_by: self.updated_by,
            access: "view",
        })
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum ScreenState {
    Offline,
    Idle,
    Caching,
    Playing,
    Holding,
    Blackout,
    Error,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct CacheProgress {
    pub ready: i64,
    pub total: i64,
    pub bytes_ready: i64,
    pub bytes_total: i64,
    /// Hashes not saved yet, at most `MAX_MISSING`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing: Option<Vec<String>>,
    /// When the download last moved. Server-set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progressed_at: Option<String>,
}

pub const MAX_MISSING: usize = 200;

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ScreenStatus {
    pub state: ScreenState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub playlist_version: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_index: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holding: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<CacheProgress>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_index: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_count: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_count: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blackout: Option<bool>,
    /// Confidence: current/next video, next duration, last, next title; omitted if unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_video: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_is_video: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_video_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_last: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

/// Max device-supplied text; untrusted output is stored + broadcast.
pub const MAX_DEVICE_TEXT: usize = 256;

fn clip(s: &mut Option<String>) {
    if let Some(t) = s {
        if t.chars().count() > MAX_DEVICE_TEXT {
            *t = t.chars().take(MAX_DEVICE_TEXT).collect();
        }
    }
}

impl ScreenStatus {
    /// Cuts every free-text field to `MAX_DEVICE_TEXT`.
    pub fn clip(&mut self) {
        for f in [
            &mut self.item_id,
            &mut self.app_version,
            &mut self.os_version,
            &mut self.model,
            &mut self.message,
            &mut self.next_title,
        ] {
            clip(f);
        }
        if let Some(missing) = self.cache.as_mut().and_then(|c| c.missing.as_mut()) {
            missing.truncate(MAX_MISSING);
            missing.retain(|sha| sha.len() == 64);
        }
    }

    /// Stamps an unfinished download with when its counts last changed; the device's value is ignored.
    pub fn stamp_progress(&mut self, previous: Option<&ScreenStatus>, now: String) {
        let Some(cache) = self.cache.as_mut() else {
            return;
        };
        let held = previous
            .and_then(|p| p.cache.as_ref())
            .filter(|p| {
                (p.ready, p.total, p.bytes_ready) == (cache.ready, cache.total, cache.bytes_ready)
            })
            .and_then(|p| p.progressed_at.clone());
        cache.progressed_at = (cache.ready < cache.total).then(|| held.unwrap_or(now));
    }

    pub fn simple(state: ScreenState) -> Self {
        Self {
            state,
            playlist_version: None,
            item_id: None,
            item_index: None,
            holding: None,
            cache: None,
            app_version: None,
            os_version: None,
            model: None,
            message: None,
            step_index: None,
            step_count: None,
            item_count: None,
            position_ms: None,
            duration_ms: None,
            blackout: None,
            is_video: None,
            next_is_video: None,
            next_video_ms: None,
            is_last: None,
            next_title: None,
            updated_at: None,
        }
    }
}

#[derive(Serialize)]
pub struct Screen {
    /// Set while screen's own device is busy; nothing plays.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monitoring: Option<ScreenMonitoring>,
    pub id: String,
    pub name: String,
    /// Every space the screen is in, Everyone spaces included.
    pub space_ids: Vec<String>,
    /// Screen groups the caller can see that hold this screen.
    pub group_ids: Vec<String>,
    /// The caller's role on this screen (absent for devices).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<SpaceRole>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fallback_playlist_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
    #[serde(rename = "override", skip_serializing_if = "Option::is_none")]
    pub override_: Option<ScreenOverride>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub placement: Option<ScreenPlacement>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub node_id: Option<String>,
    pub output_keys: Vec<String>,
    pub online: bool,
    pub status: ScreenStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<String>,
    pub created_at: String,
}

#[derive(FromRow)]
pub struct ScreenRow {
    pub id: String,
    pub name: String,
    pub fallback_playlist_id: Option<String>,
    pub timezone: Option<String>,
    pub last_seen_at: Option<String>,
    pub created_at: String,
    pub override_set: bool,
    pub override_playlist_id: Option<String>,
    pub override_until: Option<String>,
    pub override_set_at: Option<String>,
    pub override_set_by: Option<String>,
    pub override_set_by_name: Option<String>,
    pub override_space_id: Option<String>,
    pub override_group_id: Option<String>,
    pub placement_plan_id: Option<String>,
    pub placement_x: Option<f64>,
    pub placement_y: Option<f64>,
    pub placement_width: Option<f64>,
    pub placement_style: Option<String>,
    pub node_id: Option<String>,
}

#[derive(Serialize, Clone, Debug)]
pub struct ScreenMonitoring {
    pub node_id: String,
    /// `confidence` or `control`.
    pub job: String,
    /// The screen it is watching, when the caller can see that screen.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screen_id: Option<String>,
    pub online: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ScreenPlacement {
    pub floor_plan_id: String,
    pub x: f64,
    pub y: f64,
    /// The preview's width as a fraction of the plan's width. Kept while shown as an icon.
    #[serde(default = "default_placement_width")]
    pub width: f64,
    #[serde(default)]
    pub style: PlacementStyle,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PlacementStyle {
    #[default]
    Preview,
    Icon,
}

impl PlacementStyle {
    pub fn as_str(self) -> &'static str {
        match self {
            PlacementStyle::Preview => "preview",
            PlacementStyle::Icon => "icon",
        }
    }
}

pub const MIN_PLACEMENT_WIDTH: f64 = 0.04;
pub const MAX_PLACEMENT_WIDTH: f64 = 0.6;

pub fn default_placement_width() -> f64 {
    0.16
}

pub const SCREEN_COLUMNS: &str = "id, name, fallback_playlist_id, timezone, last_seen_at, created_at, override_set, \
     override_playlist_id, override_until, override_set_at, override_set_by, override_set_by_name, override_space_id, override_group_id, \
     placement_plan_id, placement_x, placement_y, placement_width, placement_style, node_id";

#[derive(Serialize, Clone, Debug)]
pub struct ScreenOverride {
    pub playlist_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    pub set_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub set_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub set_by_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub space_id: Option<String>,
    /// The group it was set through.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_id: Option<String>,
}

#[derive(Deserialize)]
pub struct ScreenOverrideInput {
    pub playlist_id: Option<String>,
    #[serde(default)]
    pub until: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default)]
    pub until_next_change: bool,
}

#[derive(Deserialize)]
pub struct ScreenPatch {
    pub name: Option<String>,
    #[serde(default, deserialize_with = "double_option")]
    pub fallback_playlist_id: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    pub timezone: Option<Option<String>>,
    #[serde(default, deserialize_with = "double_option")]
    pub placement: Option<Option<ScreenPlacement>>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug)]
#[serde(rename_all = "snake_case")]
pub enum CommandName {
    Go,
    Next,
    Prev,
    Blackout,
    Reload,
    Identify,
    Jump,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ScreenCommand {
    pub name: CommandName,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_index: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_index: Option<i64>,
    /// With `blackout`, desired state; send only if reported differs; not forwarded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on: Option<bool>,
    /// With `jump`, the target plays its time and moves on instead of holding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<bool>,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum OutputKind {
    Display,
    External,
    BuiltIn,
    Decklink,
    Virtual,
    Ndi,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "snake_case")]
pub enum OutputRole {
    Program,
    Control,
    Confidence,
    Mirror,
    #[default]
    None,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Output {
    pub key: String,
    pub kind: OutputKind,
    pub name: String,
    /// Copy of the output's assignment job; hardware reports may omit it.
    #[serde(default)]
    pub role: OutputRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_device: Option<String>,
    /// Hardware display modes (e.g. "1920x1080@59.94"); node labels; absent if unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supported_formats: Option<Vec<String>>,
}

#[derive(FromRow)]
pub struct NodeRow {
    pub id: String,
    pub name: String,
    pub model: Option<String>,
    pub os_version: Option<String>,
    pub app_version: Option<String>,
    pub outputs: String,
    pub single: bool,
    pub created_at: String,
    pub last_seen_at: Option<String>,
    pub mode: String,
    pub assignments_version: i64,
    pub applied_assignments_version: i64,
    /// JSON `Capabilities`, or NULL for a device that has not reported any.
    pub capabilities: Option<String>,
    pub max_screens: i64,
    /// JSON list of `ndi::WantedOutput`.
    pub wanted_outputs: String,
}

pub const NODE_COLUMNS: &str = "id, name, model, os_version, app_version, outputs, single, created_at, last_seen_at, mode, assignments_version, applied_assignments_version, capabilities, max_screens, wanted_outputs";

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct OutputStatus {
    pub key: String,
    pub connected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_device: Option<String>,
    /// `no_sound`, `decode_failed` or `device_missing`; absent when fine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped_frames: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub late_frames: Option<i64>,
    /// Receivers connected (NDI).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connections: Option<i64>,
    /// Frames the sender was too busy to take (NDI).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slow_sends: Option<i64>,
    /// A receiver has the output on program or preview (NDI tally).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_program: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_preview: Option<bool>,
    /// The device says it keeps missing frames on this output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overloaded: Option<bool>,
    /// Last output problem in plain words; absent when healthy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl OutputStatus {
    pub fn clip(&mut self) {
        if self.key.chars().count() > MAX_DEVICE_TEXT {
            self.key = self.key.chars().take(MAX_DEVICE_TEXT).collect();
        }
        clip(&mut self.format);
        clip(&mut self.audio_device);
        clip(&mut self.audio_state);
        clip(&mut self.error);
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct NodeStatus {
    pub outputs: Vec<OutputStatus>,
    pub updated_at: String,
}

#[derive(Serialize)]
pub struct Node {
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
    pub outputs: Vec<Output>,
    pub screen_ids: Vec<String>,
    /// Spaces that screens this device creates later start in.
    pub space_ids: Vec<String>,
    pub mode: String,
    pub assignments_version: i64,
    pub applied_assignments_version: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<Capabilities>,
    pub max_screens: i64,
    /// A one-screen player such as an Apple TV.
    pub single: bool,
    pub online: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<NodeStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_seen_at: Option<String>,
    pub created_at: String,
    /// The name of the person who paired the device, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paired_by: Option<String>,
    pub app: NodeApp,
}

/// The app a device runs, and where an update of it stands.
#[derive(Serialize)]
pub struct NodeApp {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build: Option<i64>,
    /// The newer version there is for this device.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update_available: Option<String>,
    pub below_minimum: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimum: Option<String>,
    /// The device can be updated from here.
    pub can_update: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocker: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update: Option<NodeUpdate>,
}

#[derive(Serialize)]
pub struct NodeUpdate {
    pub version: String,
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_at: Option<String>,
    pub updated_at: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_text_is_cut_to_a_sane_length() {
        let long = "x".repeat(10_000);
        let mut st = ScreenStatus::simple(ScreenState::Playing);
        st.model = Some(long.clone());
        st.message = Some("é".repeat(1000));
        st.item_id = Some("ok".into());
        st.clip();
        assert_eq!(st.model.as_ref().unwrap().chars().count(), MAX_DEVICE_TEXT);
        assert_eq!(
            st.message.as_ref().unwrap().chars().count(),
            MAX_DEVICE_TEXT
        );
        assert_eq!(st.item_id.as_deref(), Some("ok"));
        let mut o = OutputStatus {
            key: long.clone(),
            connected: true,
            format: Some(long.clone()),
            audio_device: None,
            audio_state: None,
            dropped_frames: None,
            late_frames: None,
            connections: None,
            slow_sends: None,
            on_program: None,
            on_preview: None,
            overloaded: None,
            error: Some(long.clone()),
        };
        o.clip();
        assert_eq!(o.error.as_ref().unwrap().chars().count(), MAX_DEVICE_TEXT);
        assert_eq!(o.key.chars().count(), MAX_DEVICE_TEXT);
        assert_eq!(o.format.unwrap().chars().count(), MAX_DEVICE_TEXT);
    }

    #[test]
    fn download_progress_is_stamped_only_when_it_moves() {
        let status = |ready: i64, bytes: i64| -> ScreenStatus {
            serde_json::from_value(serde_json::json!({
                "state": "caching",
                "cache": { "ready": ready, "total": 2, "bytes_ready": bytes, "bytes_total": 20,
                           "missing": ["a".repeat(64), "short"], "progressed_at": "device" },
            }))
            .unwrap()
        };
        let at = |s: &ScreenStatus| s.cache.as_ref().unwrap().progressed_at.clone();
        let mut first = status(0, 5);
        first.clip();
        first.stamp_progress(None, "t1".into());
        assert_eq!(at(&first).as_deref(), Some("t1"));
        assert_eq!(
            first.cache.as_ref().unwrap().missing,
            Some(vec!["a".repeat(64)])
        );
        let mut same = status(0, 5);
        same.stamp_progress(Some(&first), "t2".into());
        assert_eq!(at(&same).as_deref(), Some("t1"));
        let mut moved = status(0, 9);
        moved.stamp_progress(Some(&same), "t3".into());
        assert_eq!(at(&moved).as_deref(), Some("t3"));
        let mut done = status(2, 20);
        done.stamp_progress(Some(&moved), "t4".into());
        assert_eq!(at(&done), None);
    }

    #[test]
    fn confidence_monitor_fields_pass_through_and_are_clipped() {
        let raw = serde_json::json!({
            "state": "playing", "position_ms": 1200, "duration_ms": 90000,
            "is_video": true, "next_is_video": true, "next_video_ms": 45000, "is_last": false,
            "next_title": "t".repeat(10_000),
        });
        let mut st: ScreenStatus = serde_json::from_value(raw).unwrap();
        st.clip();
        let out = serde_json::to_value(&st).unwrap();
        assert_eq!(out["is_video"], true);
        assert_eq!(out["next_is_video"], true);
        assert_eq!(out["next_video_ms"], 45000);
        assert_eq!(out["is_last"], false);
        assert_eq!(
            out["position_ms"], 1200,
            "existing fields are not duplicated"
        );
        assert_eq!(
            out["next_title"].as_str().unwrap().chars().count(),
            MAX_DEVICE_TEXT
        );
        // A player that does not report them leaves them out.
        let old: ScreenStatus =
            serde_json::from_value(serde_json::json!({ "state": "idle" })).unwrap();
        let out = serde_json::to_value(&old).unwrap();
        for k in [
            "is_video",
            "next_is_video",
            "next_video_ms",
            "is_last",
            "next_title",
        ] {
            assert!(out.get(k).is_none(), "{k}");
        }
    }
}
