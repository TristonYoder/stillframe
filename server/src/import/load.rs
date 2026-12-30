//! Turns the data files of an export into rows for this organization: every value checked,
//! every id new, and nothing that gives anyone access.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{de::DeserializeOwned, Deserialize, Deserializer};
use serde_json::{value::RawValue, Value};
use sha2::{Digest, Sha256};
use sqlx::SqliteConnection;
use uuid::Uuid;

use crate::{
    alerts,
    auth::SpaceRole,
    canvas, library, limits,
    models::{CueMode, ItemKind, PlaylistDefaults, PlaylistItem, Section, SoundtrackCue},
    routes, schedule, show_dates,
    util::{self, is_sha256},
};

/// The data files read, in `data/`.
pub const FILES: &[&str] = &[
    "settings",
    "quality-profiles",
    "spaces",
    "people",
    "space-members",
    "space-invites",
    "media-folders",
    "media",
    "playlists",
    "soundtracks",
    "templates",
    "floor-plans",
    "screens",
    "screen-spaces",
    "screen-groups",
    "screen-group-spaces",
    "screen-group-screens",
    "schedules",
    "blobs",
];

const MAX_SOUNDTRACKS: usize = 5000;
const MAX_TEMPLATES: usize = 5000;
const MAX_FLOOR_PLANS: usize = 500;
const MAX_PROFILES: usize = 100;
/// The largest one row may be: a playlist full of slide designs.
const MAX_ROW: usize = 16 * 1024 * 1024;
const MAX_IMAGE_SIDE: i64 = 100_000;

/// Why the copy can't be loaded, in words for the admin.
#[derive(Debug)]
pub struct Bad(pub String);

type R<T> = Result<T, Bad>;

fn bad(file: &str, why: impl std::fmt::Display) -> Bad {
    Bad(format!(
        "That copy can't be loaded: {file} holds something this server doesn't accept ({why}). Nothing was added."
    ))
}

fn ensure(ok: bool, file: &str, why: &str) -> R<()> {
    ok.then_some(()).ok_or_else(|| bad(file, why))
}

/// SQLite writes booleans as 0 and 1.
fn flag<'de, D: Deserializer<'de>>(d: D) -> Result<bool, D::Error> {
    Ok(maybe_flag(d)?.unwrap_or(false))
}

fn maybe_flag<'de, D: Deserializer<'de>>(d: D) -> Result<Option<bool>, D::Error> {
    match Option::<Value>::deserialize(d)? {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(b)),
        Some(v) if v == 0 => Ok(Some(false)),
        Some(v) if v == 1 => Ok(Some(true)),
        Some(_) => Err(serde::de::Error::custom("expected 0 or 1")),
    }
}

#[derive(Deserialize)]
struct SettingRow {
    key: String,
    value: String,
}

#[derive(Deserialize, Clone)]
pub struct ProfileRow {
    id: String,
    name: String,
    max_long_edge: Option<i64>,
    video_bitrate_bps: i64,
    codec: String,
    #[serde(default, deserialize_with = "flag")]
    reencode_within_limits: bool,
    #[serde(default, deserialize_with = "flag")]
    is_default: bool,
    #[serde(default, deserialize_with = "flag")]
    keep_original: bool,
    created_at: Option<String>,
    updated_at: Option<String>,
}

impl ProfileRow {
    /// A profile every organization once started with, settings and name as they were.
    fn is_old_seed(&self) -> bool {
        let (name, edge, bitrate) = match self.id.as_str() {
            "standard-1080p" => ("Standard (1080p)", 1920, 12_000_000),
            "high-4k" => ("High (4K)", 3840, 40_000_000),
            _ => return false,
        };
        self.name == name
            && self.max_long_edge == Some(edge)
            && self.video_bitrate_bps == bitrate
            && self.codec == "hevc"
            && !self.reencode_within_limits
    }

    /// The old default, never edited or picked again: nobody chose it.
    fn is_untouched_old_default(&self) -> bool {
        self.id == "standard-1080p" && self.is_old_seed() && self.created_at == self.updated_at
    }
}

#[derive(Deserialize)]
struct SpaceRow {
    id: String,
    name: String,
    #[serde(default, deserialize_with = "flag")]
    everyone: bool,
    quota_bytes: Option<i64>,
    #[serde(default)]
    position: i64,
    logo_light_sha256: Option<String>,
    logo_dark_sha256: Option<String>,
    #[serde(default, deserialize_with = "maybe_flag")]
    guest_remote_enabled: Option<bool>,
    guest_remote_duration_minutes: Option<i64>,
    theme: Option<String>,
    quality_profile_id: Option<String>,
}

#[derive(Deserialize)]
struct PersonRow {
    subject: Option<String>,
    display_name: Option<String>,
    email: Option<String>,
    org_role: Option<String>,
}

#[derive(Deserialize)]
struct SpaceMemberRow {
    space_id: String,
    subject: Option<String>,
    email: Option<String>,
    role: String,
}

/// One person to invite, keyed by address.
#[derive(Default)]
struct Member {
    name: Option<String>,
    org_role: Option<SpaceRole>,
    spaces: BTreeMap<String, SpaceRole>,
}

const MAX_PEOPLE: usize = 5000;

/// The address as the invitation will use it, or nothing when it isn't one mailbox.
fn address(email: Option<&str>) -> Option<String> {
    let e = email?.trim().to_lowercase();
    let (a, b) = e.split_once('@')?;
    let odd = |c: char| c.is_whitespace() || c.is_control() || ",;<>\"()".contains(c);
    (!a.is_empty() && b.contains('.') && !b.contains('@') && e.len() <= 254 && !e.contains(odd))
        .then_some(e)
}

#[derive(Deserialize)]
struct FolderRow {
    #[serde(default, deserialize_with = "maybe_flag")]
    slide_renders: Option<bool>,
    id: String,
    space_id: String,
    parent_id: Option<String>,
    name: String,
    #[serde(default)]
    position: i64,
}

#[derive(Deserialize)]
struct MediaRow {
    #[serde(default, deserialize_with = "maybe_flag")]
    slide_render: Option<bool>,
    id: String,
    space_id: String,
    folder_id: Option<String>,
    name: String,
    path: String,
    object_key: String,
    kind: String,
    sha256: String,
    mime: String,
    width: Option<i64>,
    height: Option<i64>,
    duration_ms: Option<i64>,
    codec: Option<String>,
    #[serde(default, deserialize_with = "maybe_flag")]
    hdr: Option<bool>,
    frame_rate: Option<f64>,
    source_filename: Option<String>,
    source_sha256: Option<String>,
    thumbnail_sha256: Option<String>,
    size: i64,
    missing_at: Option<String>,
    created_at: Option<String>,
    source_fingerprint: Option<String>,
    /// Where its bytes are in the zip.
    file: Option<String>,
}

#[derive(Deserialize)]
struct PlaylistRow {
    id: String,
    space_id: String,
    folder_id: Option<String>,
    name: String,
    version: i64,
    #[serde(rename = "loop", default, deserialize_with = "flag")]
    looping: bool,
    #[serde(default)]
    defaults: PlaylistDefaults,
    #[serde(default)]
    items: Vec<PlaylistItem>,
    #[serde(default)]
    sections: Vec<Section>,
    soundtrack: Option<SoundtrackCue>,
    updated_at: Option<String>,
}

#[derive(Deserialize)]
struct SoundtrackRow {
    id: String,
    space_id: String,
    folder_id: Option<String>,
    name: String,
    version: i64,
    #[serde(default, deserialize_with = "flag")]
    shuffle: bool,
    volume: f64,
    duck_volume: f64,
    fade_ms: i64,
    #[serde(default)]
    tracks: Vec<String>,
    updated_at: Option<String>,
}

#[derive(Deserialize)]
struct TemplateRow {
    id: String,
    space_id: String,
    name: String,
    version: i64,
    source: Value,
    updated_at: Option<String>,
}

#[derive(Deserialize)]
struct FloorPlanRow {
    id: String,
    name: String,
    image_sha256: Option<String>,
    image_width: Option<i64>,
    image_height: Option<i64>,
    #[serde(default)]
    position: i64,
    created_at: Option<String>,
}

#[derive(Deserialize)]
struct ScreenRow {
    id: String,
    name: String,
    fallback_playlist_id: Option<String>,
    timezone: Option<String>,
    created_at: Option<String>,
    placement_plan_id: Option<String>,
    placement_x: Option<f64>,
    placement_y: Option<f64>,
    placement_width: Option<f64>,
    placement_style: Option<String>,
}

#[derive(Deserialize)]
struct ScreenSpaceRow {
    screen_id: String,
    space_id: String,
}

#[derive(Deserialize)]
struct GroupRow {
    id: String,
    name: String,
    fallback_playlist_id: Option<String>,
    #[serde(default)]
    fallback_skip_screen_ids: Vec<String>,
    fallback_set_at: Option<String>,
    created_at: Option<String>,
}

#[derive(Deserialize)]
struct GroupSpaceRow {
    group_id: String,
    space_id: String,
}

#[derive(Deserialize)]
struct GroupScreenRow {
    group_id: String,
    screen_id: String,
}

#[derive(Deserialize)]
struct ScheduleRow {
    id: String,
    playlist_id: Option<String>,
    title: Option<String>,
    #[serde(default)]
    screen_ids: Vec<String>,
    kind: String,
    #[serde(default, deserialize_with = "flag")]
    enabled: bool,
    #[serde(default)]
    days: Vec<u8>,
    start_time: Option<String>,
    end_time: Option<String>,
    starts_on: Option<String>,
    ends_on: Option<String>,
    #[serde(default)]
    skip_dates: Vec<String>,
    starts_at: Option<String>,
    ends_at: Option<String>,
    created_at: Option<String>,
    updated_at: Option<String>,
    #[serde(default)]
    group_ids: Vec<String>,
    #[serde(default)]
    skip_screen_ids: Vec<String>,
    #[serde(default, deserialize_with = "flag")]
    needs_resolution: bool,
}

#[derive(Deserialize)]
struct BlobRow {
    sha256: String,
    space_id: Option<String>,
    file: Option<String>,
}

fn rows<T: DeserializeOwned>(
    data: &HashMap<&str, Vec<u8>>,
    file: &str,
    max: usize,
    check: bool,
) -> R<Vec<T>> {
    let Some(bytes) = data.get(file) else {
        return Ok(vec![]);
    };
    let raw: Vec<&RawValue> = serde_json::from_slice(bytes).map_err(|e| bad(file, e))?;
    ensure(raw.len() <= max, file, "too many rows")?;
    raw.into_iter()
        .map(|r| {
            let text = r.get().as_bytes();
            ensure(text.len() <= MAX_ROW, file, "a row is too large")?;
            if check {
                limits::check_json(text).map_err(|e| bad(file, e.message))?;
            }
            serde_json::from_slice(text).map_err(|e| bad(file, e))
        })
        .collect()
}

/// Ids in the copy and the new ones they become. The same copy loaded by the same import gets
/// the same ids, so a resumed import finds the files it already stored.
struct Ids {
    import: String,
    maps: HashMap<&'static str, HashMap<String, String>>,
}

impl Ids {
    fn fresh(&self, kind: &str, old: &str) -> Uuid {
        let mut hash = Sha256::new();
        for part in [self.import.as_str(), kind, old] {
            hash.update((part.len() as u64).to_le_bytes());
            hash.update(part.as_bytes());
        }
        let mut bytes = [0; 16];
        bytes.copy_from_slice(&hash.finalize()[..16]);
        uuid::Builder::from_random_bytes(bytes).into_uuid()
    }

    fn add(&mut self, kind: &'static str, old: &str, file: &str) -> R<String> {
        ensure(!old.is_empty() && old.len() <= 100, file, "a bad id")?;
        let new = self.fresh(kind, old).to_string();
        let seen = self
            .maps
            .entry(kind)
            .or_default()
            .insert(old.to_string(), new.clone());
        ensure(seen.is_none(), file, "an id appears twice")?;
        Ok(new)
    }

    fn get(&self, kind: &str, old: &str) -> Option<String> {
        self.maps.get(kind)?.get(old).cloned()
    }

    fn opt(&self, kind: &str, old: Option<&str>) -> Option<String> {
        old.and_then(|o| self.get(kind, o))
    }

    fn need(&self, kind: &str, old: &str, file: &str) -> R<String> {
        self.get(kind, old)
            .ok_or_else(|| bad(file, format!("it names a {kind} that isn't in the copy")))
    }

    fn uuid(&self, kind: &str, old: Uuid) -> Option<Uuid> {
        self.get(kind, &old.to_string())?.parse().ok()
    }

    fn list(&self, kind: &str, old: &[String]) -> Vec<String> {
        old.iter().filter_map(|o| self.get(kind, o)).collect()
    }
}

/// One object to store, and the entry that holds its bytes.
#[derive(Clone)]
pub struct FileCopy {
    pub entry: String,
    pub key: String,
    pub sha: String,
    pub size: u64,
    /// Only slides' pictures, which aren't counted as files.
    pub render: bool,
}

#[derive(Clone)]
pub struct Blob {
    pub entry: String,
    pub sha: String,
    pub size: u64,
    pub space: Option<String>,
    /// Shown as a logo, so it must be a small PNG or JPEG.
    pub logo: bool,
}

#[derive(serde::Serialize, Default)]
pub struct Summary {
    pub spaces: usize,
    pub files: usize,
    pub playlists: usize,
    pub screens: usize,
    pub schedules: usize,
    pub people: usize,
    pub missing_files: Vec<String>,
}

/// What this organization already has that the copy lands in.
pub struct Dest {
    /// The one space a new organization starts with.
    pub space_id: String,
    pub has_everyone: bool,
    /// (id, name)
    pub profiles: Vec<(String, String)>,
}

enum Cell {
    Text(Option<String>),
    Int(Option<i64>),
    Real(Option<f64>),
}

impl From<String> for Cell {
    fn from(v: String) -> Self {
        Cell::Text(Some(v))
    }
}
impl From<&str> for Cell {
    fn from(v: &str) -> Self {
        Cell::Text(Some(v.to_string()))
    }
}
impl From<Option<String>> for Cell {
    fn from(v: Option<String>) -> Self {
        Cell::Text(v)
    }
}
impl From<i64> for Cell {
    fn from(v: i64) -> Self {
        Cell::Int(Some(v))
    }
}
impl From<Option<i64>> for Cell {
    fn from(v: Option<i64>) -> Self {
        Cell::Int(v)
    }
}
impl From<bool> for Cell {
    fn from(v: bool) -> Self {
        Cell::Int(Some(v.into()))
    }
}
impl From<Option<bool>> for Cell {
    fn from(v: Option<bool>) -> Self {
        Cell::Int(v.map(Into::into))
    }
}
impl From<Option<f64>> for Cell {
    fn from(v: Option<f64>) -> Self {
        Cell::Real(v)
    }
}
impl From<f64> for Cell {
    fn from(v: f64) -> Self {
        Cell::Real(Some(v))
    }
}

/// One statement, its values, and the file or image it depends on.
struct Insert {
    sql: &'static str,
    values: Vec<Cell>,
}

/// Everything an import will do, decided before anything is stored.
pub struct Plan {
    pub files: Vec<FileCopy>,
    pub blobs: Vec<Blob>,
    pub summary: Summary,
    /// Rows that need no file, in insert order.
    rows: Vec<Insert>,
    media: Vec<Media>,
}

struct Media {
    row: MediaRow,
    id: String,
    space: String,
    folder: Option<String>,
    key: String,
}

macro_rules! insert {
    ($rows:expr, $sql:expr, $($value:expr),+ $(,)?) => {
        $rows.push(Insert { sql: $sql, values: vec![$(Cell::from($value)),+] })
    };
}

fn name(file: &str, value: &str) -> R<String> {
    let name = util::clean_name(value).map_err(|e| bad(file, e.message))?;
    ensure(name.len() <= 1024, file, "a name is too long")?;
    Ok(name)
}

fn file_name(file: &str, value: &str) -> R<String> {
    library::check_name(value).map_err(|e| bad(file, e.message))
}

/// A stored time, or now when there is none.
fn time(file: &str, value: Option<&str>) -> R<String> {
    match value {
        None => Ok(util::now()),
        Some(v) => {
            let at = chrono::DateTime::parse_from_rfc3339(v).map_err(|e| bad(file, e))?;
            Ok(util::stamp(at.to_utc()))
        }
    }
}

fn zone(value: Option<String>) -> Option<String> {
    value.filter(|z| z.parse::<chrono_tz::Tz>().is_ok())
}

fn theme(value: Option<String>) -> Option<String> {
    value.filter(|t| routes::THEMES.contains(&t.as_str()))
}

fn duration(file: &str, minutes: Option<i64>) -> R<Option<i64>> {
    if let Some(m) = minutes {
        util::check_guest_remote_duration(m).map_err(|e| bad(file, e.message))?;
    }
    Ok(minutes)
}

fn unit(value: f64) -> bool {
    (0.0..=1.0).contains(&value)
}

/// An organization-wide setting, checked. None for those that stay as they are here.
fn setting(key: &str, value: &str, images: &HashMap<String, Blob>) -> R<Option<String>> {
    const FILE: &str = "settings";
    Ok(match key {
        "org_timezone" => zone(Some(value.to_string())),
        "org_theme" => theme(Some(value.to_string())),
        "org_logo_light" | "org_logo_dark" | "org_icon_light" | "org_icon_dark" => {
            images.contains_key(value).then(|| value.to_string())
        }
        "guest_remote_enabled" => matches!(value, "true" | "false").then(|| value.to_string()),
        "guest_remote_duration_minutes" => {
            duration(FILE, value.parse().ok())?.map(|m| m.to_string())
        }
        "screen_alerts" => {
            let v: alerts::Settings = serde_json::from_str(value).map_err(|e| bad(FILE, e))?;
            let ok = alerts::WAIT_CHOICES.contains(&v.wait_minutes)
                && schedule::parse_time(&v.quiet_from).is_some()
                && schedule::parse_time(&v.quiet_to).is_some();
            ensure(ok, FILE, "screen alert settings")?;
            Some(serde_json::to_string(&v).map_err(|e| bad(FILE, e))?)
        }
        "org_brand" => {
            let mut brand: routes::Brand = serde_json::from_str(value).map_err(|e| bad(FILE, e))?;
            brand.logos.retain(|l| images.contains_key(&l.sha256));
            routes::check_brand(&brand).map_err(|e| bad(FILE, e.message))?;
            brand.version = brand.version.clamp(1, i64::from(u32::MAX));
            Some(serde_json::to_string(&brand).map_err(|e| bad(FILE, e))?)
        }
        _ => None,
    })
}

impl Plan {
    /// `data` holds each of [`FILES`]; `sizes` says how large each zip entry is.
    pub fn new(
        import: &str,
        data: &HashMap<&str, Vec<u8>>,
        sizes: &dyn Fn(&str) -> Option<u64>,
        manifest_zone: Option<String>,
        dest: &Dest,
    ) -> R<Plan> {
        let mut ids = Ids {
            import: import.to_string(),
            maps: HashMap::new(),
        };
        let mut out: Vec<Insert> = vec![];
        let mut summary = Summary::default();

        // Images the copy supplies, by hash; only those something names are stored.
        let mut images: HashMap<String, Blob> = HashMap::new();
        let blob_rows: Vec<BlobRow> = rows(data, "blobs", 500_000, true)?;
        let mut blob_spaces = vec![];
        for b in blob_rows {
            ensure(is_sha256(&b.sha256), "blobs", "a bad checksum")?;
            let Some(entry) = b.file else { continue };
            let Some(size) = sizes(&entry) else { continue };
            ensure(size <= 25 * 1024 * 1024, "blobs", "an image is too large")?;
            blob_spaces.push((b.sha256.clone(), b.space_id));
            images.insert(
                b.sha256.clone(),
                Blob {
                    entry,
                    sha: b.sha256,
                    size,
                    space: None,
                    logo: false,
                },
            );
        }

        let profiles: Vec<ProfileRow> = rows(data, "quality-profiles", MAX_PROFILES, true)?;
        let here: HashMap<String, &str> = dest
            .profiles
            .iter()
            .map(|(id, name)| (name.to_lowercase(), id.as_str()))
            .collect();
        let mut names = HashSet::new();
        for p in &profiles {
            const FILE: &str = "quality-profiles";
            let title = name(FILE, &p.name)?;
            ensure(
                title.chars().count() <= 60
                    && p.max_long_edge.is_none_or(|v| (240..=7680).contains(&v))
                    && (500_000..=200_000_000).contains(&p.video_bitrate_bps)
                    && matches!(p.codec.as_str(), "hevc" | "h264")
                    && names.insert(title.to_lowercase()),
                FILE,
                "a quality profile",
            )?;
            let at = util::now();
            // A copy from before "Keep original" that never chose one leaves the choice here.
            let untouched = p.is_untouched_old_default();
            let chosen = p.is_default && !untouched;
            if chosen {
                out.push(Insert {
                    sql: "UPDATE quality_profiles SET is_default = 0",
                    values: vec![],
                });
            }
            // Built-in rows are found by id, since their names have changed.
            let built_in = dest
                .profiles
                .iter()
                .map(|(id, _)| id.as_str())
                .find(|id| *id == p.id && (p.keep_original || p.is_old_seed()));
            match built_in.or_else(|| here.get(&title.to_lowercase()).copied()) {
                Some(id) => {
                    ids.maps
                        .entry("profile")
                        .or_default()
                        .insert(p.id.clone(), id.to_string());
                    if p.keep_original || id == "keep-original" || p.is_old_seed() {
                        if chosen {
                            insert!(
                                out,
                                "UPDATE quality_profiles SET is_default = 1, updated_at = ? WHERE id = ?",
                                at,
                                id,
                            );
                        }
                        continue;
                    }
                    insert!(
                        out,
                        "UPDATE quality_profiles SET max_long_edge = ?, video_bitrate_bps = ?, codec = ?,
                         reencode_within_limits = ?, is_default = MAX(is_default, ?), updated_at = ? WHERE id = ?",
                        p.max_long_edge,
                        p.video_bitrate_bps,
                        p.codec.as_str(),
                        p.reencode_within_limits,
                        chosen,
                        at,
                        id,
                    );
                }
                None => {
                    let id = ids.add("profile", &p.id, FILE)?;
                    insert!(
                        out,
                        "INSERT INTO quality_profiles (id, name, max_long_edge, video_bitrate_bps, codec,
                         reencode_within_limits, is_default, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                        id,
                        title,
                        p.max_long_edge,
                        p.video_bitrate_bps,
                        p.codec.as_str(),
                        p.reencode_within_limits,
                        chosen,
                        at.clone(),
                        at,
                    );
                }
            }
        }

        let spaces: Vec<SpaceRow> = rows(data, "spaces", limits::MAX_SPACES as usize, true)?;
        ensure(!spaces.is_empty(), "spaces", "there is no space in it")?;
        // The copy's first space takes the place of the one this organization starts with.
        let first = spaces
            .iter()
            .position(|s| s.id == "main")
            .or_else(|| {
                (0..spaces.len())
                    .filter(|&i| !spaces[i].everyone)
                    .min_by_key(|&i| spaces[i].position)
            })
            .unwrap_or(0);
        let mut everyone = dest.has_everyone;
        for (i, s) in spaces.iter().enumerate() {
            const FILE: &str = "spaces";
            let id = if i == first {
                ids.maps
                    .entry("space")
                    .or_default()
                    .insert(s.id.clone(), dest.space_id.clone());
                dest.space_id.clone()
            } else {
                ids.add("space", &s.id, FILE)?
            };
            let title = name(FILE, &s.name)?;
            ensure(
                s.quota_bytes.is_none_or(|q| q >= 0),
                FILE,
                "a space's limit",
            )?;
            let mut logo = |sha: &Option<String>| {
                let sha = sha.as_ref()?;
                images.get_mut(sha)?.logo = true;
                Some(sha.clone())
            };
            let (light, dark) = (logo(&s.logo_light_sha256), logo(&s.logo_dark_sha256));
            let guest = duration(FILE, s.guest_remote_duration_minutes)?;
            let profile = ids.opt("profile", s.quality_profile_id.as_deref());
            if i == first {
                insert!(
                    out,
                    "UPDATE spaces SET name = ?, quota_bytes = ?, position = ?, logo_light_sha256 = ?,
                     logo_dark_sha256 = ?, guest_remote_enabled = ?, guest_remote_duration_minutes = ?,
                     theme = ?, quality_profile_id = ? WHERE id = ?",
                    title,
                    s.quota_bytes,
                    s.position,
                    light,
                    dark,
                    s.guest_remote_enabled,
                    guest,
                    theme(s.theme.clone()),
                    profile,
                    id,
                );
            } else {
                let all = s.everyone && !std::mem::replace(&mut everyone, true);
                insert!(
                    out,
                    "INSERT INTO spaces (id, name, everyone, quota_bytes, position, created_at, logo_light_sha256,
                     logo_dark_sha256, guest_remote_enabled, guest_remote_duration_minutes, theme, quality_profile_id)
                     VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                    id,
                    title,
                    all,
                    s.quota_bytes,
                    s.position,
                    util::now(),
                    light,
                    dark,
                    s.guest_remote_enabled,
                    guest,
                    theme(s.theme.clone()),
                    profile,
                );
            }
        }
        summary.spaces = spaces.len();
        for (sha, space) in blob_spaces {
            if let Some(b) = images.get_mut(&sha) {
                b.space = ids.opt("space", space.as_deref());
            }
        }

        let people: Vec<PersonRow> = rows(data, "people", MAX_PEOPLE, false)?;
        let joined: Vec<SpaceMemberRow> = rows(data, "space-members", 100_000, false)?;
        let invited: Vec<SpaceMemberRow> = rows(data, "space-invites", 100_000, false)?;
        let mut members: BTreeMap<String, Member> = BTreeMap::new();
        let mut by_subject: HashMap<&str, String> = HashMap::new();
        for p in &people {
            let Some(email) = address(p.email.as_deref()) else {
                continue;
            };
            if let Some(subject) = p.subject.as_deref() {
                by_subject.insert(subject, email.clone());
            }
            let m = members.entry(email).or_default();
            let shown = p.display_name.as_deref().map(str::trim);
            m.name = m.name.take().or_else(|| {
                shown
                    .filter(|n| !n.is_empty())
                    .map(|n| n.chars().take(100).collect())
            });
            let role = p.org_role.as_deref().and_then(SpaceRole::parse);
            m.org_role = m.org_role.max(role.filter(|r| *r != SpaceRole::Operator));
        }
        for r in joined.iter().chain(&invited) {
            let email = match r.subject.as_deref() {
                Some(subject) => by_subject.get(subject).cloned(),
                None => address(r.email.as_deref()),
            };
            let (Some(email), Some(role)) = (email, SpaceRole::parse(&r.role)) else {
                continue;
            };
            let Some(space) = ids.opt("space", Some(&r.space_id)) else {
                continue;
            };
            let held = members
                .entry(email)
                .or_default()
                .spaces
                .entry(space)
                .or_insert(role);
            *held = (*held).max(role);
        }
        ensure(members.len() <= MAX_PEOPLE, "people", "too many rows")?;
        summary.people = members.len();
        for (email, m) in members {
            let spaces: Vec<_> = m
                .spaces
                .iter()
                .map(|(id, role)| serde_json::json!({ "space_id": id, "role": role.as_str() }))
                .collect();
            insert!(
                out,
                "INSERT OR REPLACE INTO imported_people (email, name, org_role, spaces) VALUES (?, ?, ?, ?)",
                email,
                m.name,
                m.org_role.map(|r| r.as_str().to_string()),
                serde_json::Value::from(spaces).to_string(),
            );
        }

        let folders: Vec<FolderRow> = rows(
            data,
            "media-folders",
            limits::MAX_MEDIA_FOLDERS as usize,
            true,
        )?;
        for f in &folders {
            ids.add("folder", &f.id, "media-folders")?;
        }
        let folder_space: HashMap<&str, (&str, Option<&str>)> = folders
            .iter()
            .map(|f| (f.id.as_str(), (f.space_id.as_str(), f.parent_id.as_deref())))
            .collect();
        for f in &folders {
            const FILE: &str = "media-folders";
            // Parents stay in the space and never loop.
            let mut at = f.parent_id.as_deref();
            for depth in 0.. {
                let Some(parent) = at else { break };
                let found = folder_space.get(parent);
                ensure(
                    depth < 64 && found.is_some_and(|(s, _)| *s == f.space_id),
                    FILE,
                    "a folder inside itself or in another space",
                )?;
                at = found.and_then(|(_, p)| *p);
            }
            insert!(
                out,
                "INSERT INTO media_folders (id, space_id, parent_id, name, created_at, position, slide_renders) VALUES (?, ?, ?, ?, ?, ?, ?)",
                ids.need("folder", &f.id, FILE)?,
                ids.need("space", &f.space_id, FILE)?,
                ids.opt("folder", f.parent_id.as_deref()),
                file_name(FILE, &f.name)?,
                util::now(),
                f.position,
                i64::from(f.slide_renders.unwrap_or(false)),
            );
        }
        // A folder an item may sit in: known, and in that space.
        let folder_in = |ids: &Ids, folder: Option<&str>, space: &str| {
            folder
                .filter(|f| folder_space.get(f).is_some_and(|(s, _)| *s == space))
                .and_then(|f| ids.get("folder", f))
        };

        let media_rows: Vec<MediaRow> = rows(data, "media", limits::MAX_MEDIA as usize, true)?;
        let mut media = vec![];
        let mut kinds: HashMap<String, String> = HashMap::new();
        // Copies of a file share one object, as they did where they came from.
        let mut objects: HashMap<String, (usize, Vec<String>)> = HashMap::new();
        let mut files: Vec<FileCopy> = vec![];
        for mut r in media_rows {
            const FILE: &str = "media";
            let id = ids.add("media", &r.id, FILE)?;
            let space = ids.need("space", &r.space_id, FILE)?;
            r.name = file_name(FILE, &r.name)?;
            ensure(
                matches!(r.kind.as_str(), "video" | "image" | "audio")
                    && is_sha256(&r.sha256)
                    && r.mime.len() <= 100
                    && r.mime.bytes().all(|b| b.is_ascii_graphic())
                    && !r.path.contains('\0')
                    && r.size >= 0
                    && [r.width, r.height]
                        .iter()
                        .all(|v| v.is_none_or(|v| (0..=MAX_IMAGE_SIDE).contains(&v)))
                    && r.duration_ms.is_none_or(|v| v >= 0)
                    && r.frame_rate.is_none_or(|v| (0.0..=1000.0).contains(&v))
                    && r.source_fingerprint.as_ref().is_none_or(|v| v.len() <= 256),
                FILE,
                "a file's details",
            )?;
            r.source_sha256 = r.source_sha256.filter(|s| is_sha256(s));
            r.thumbnail_sha256 = r.thumbnail_sha256.filter(|s| images.contains_key(s));
            let folder = folder_in(&ids, r.folder_id.as_deref(), &r.space_id);
            kinds.insert(id.clone(), r.kind.clone());
            let size = r.file.as_deref().and_then(sizes);
            let mut key = format!(
                "spaces/{space}/{}/{}",
                ids.fresh("object", &r.object_key),
                r.name
            );
            if r.missing_at.is_none() {
                match size {
                    Some(size) => {
                        let entry = r.file.clone().unwrap_or_default();
                        match objects.get(&r.object_key) {
                            Some((at, _)) => {
                                ensure(
                                    files[*at].sha == r.sha256 && files[*at].size == size,
                                    FILE,
                                    "copies of a file that differ",
                                )?;
                                key = files[*at].key.clone();
                                files[*at].render &= r.slide_render == Some(true);
                            }
                            None => {
                                objects.insert(r.object_key.clone(), (files.len(), vec![]));
                                files.push(FileCopy {
                                    entry,
                                    key: key.clone(),
                                    sha: r.sha256.clone(),
                                    size,
                                    render: r.slide_render == Some(true),
                                });
                            }
                        }
                        r.size = i64::try_from(size).map_err(|e| bad(FILE, e))?;
                    }
                    None => summary.missing_files.push(r.path.clone()),
                }
            }
            if let Some(t) = &r.thumbnail_sha256 {
                if let Some(b) = images.get_mut(t) {
                    b.space.get_or_insert_with(|| space.clone());
                }
            }
            media.push(Media {
                row: r,
                id,
                space,
                folder,
                key,
            });
        }
        summary.files = files.iter().filter(|f| !f.render).count();

        // Playlists name soundtracks and soundtracks name files, so ids come first.
        let soundtracks: Vec<SoundtrackRow> = rows(data, "soundtracks", MAX_SOUNDTRACKS, true)?;
        let mut soundtrack_space = HashMap::new();
        for t in &soundtracks {
            let id = ids.add("soundtrack", &t.id, "soundtracks")?;
            soundtrack_space.insert(id, ids.need("space", &t.space_id, "soundtracks")?);
        }
        let playlists: Vec<PlaylistRow> =
            rows(data, "playlists", limits::MAX_PLAYLISTS as usize, true)?;
        for p in &playlists {
            ids.add("playlist", &p.id, "playlists")?;
        }

        // What a slide's design may name.
        let map: HashMap<String, String> = ["media", "soundtrack"]
            .iter()
            .filter_map(|kind| ids.maps.get(kind))
            .flatten()
            .map(|(a, b)| (a.clone(), b.clone()))
            .collect();
        for p in &playlists {
            const FILE: &str = "playlists";
            let id = ids.need("playlist", &p.id, FILE)?;
            let space = ids.need("space", &p.space_id, FILE)?;
            let mut defaults = p.defaults.clone();
            let mut items = p.items.clone();
            let mut sections = p.sections.clone();
            let mut soundtrack = p.soundtrack.clone();
            let file = |old: Uuid, kind: &str| {
                ids.uuid("media", old)
                    .filter(|new| kinds.get(&new.to_string()).is_some_and(|k| k == kind))
            };
            for s in &mut sections {
                s.name.truncate(s.name.floor_char_boundary(255));
                s.backdrop = s.backdrop.take().and_then(|mut b| {
                    b.media_id = file(b.media_id, "video")?;
                    Some(b)
                });
            }
            let section_ids: HashSet<Uuid> = sections.iter().map(|s| s.id).collect();
            let cue = |c: Option<SoundtrackCue>| -> R<Option<SoundtrackCue>> {
                let Some(mut c) = c else { return Ok(None) };
                ensure(c.volume.is_none_or(unit), FILE, "a cue's volume")?;
                if c.mode != CueMode::Set {
                    c.soundtrack_id = None;
                    c.volume = None;
                    return Ok(Some(c));
                }
                // Gone, or in another space: the cue goes.
                c.soundtrack_id = c
                    .soundtrack_id
                    .and_then(|old| ids.uuid("soundtrack", old))
                    .filter(|new| soundtrack_space.get(&new.to_string()) == Some(&space));
                Ok(c.soundtrack_id.is_some().then_some(c))
            };
            soundtrack = cue(soundtrack)?;
            ensure(items.len() <= canvas::MAX_ITEMS, FILE, "too many items")?;
            let mut kept = vec![];
            let mut item_ids = HashSet::new();
            for mut item in items.drain(..) {
                let item_id = *item.id.get_or_insert_with(Uuid::new_v4);
                ensure(item_ids.insert(item_id), FILE, "an item appears twice")?;
                match item.kind {
                    ItemKind::Video | ItemKind::Image => {
                        let kind = if item.kind == ItemKind::Video {
                            "video"
                        } else {
                            "image"
                        };
                        item.pages = None;
                        item.media_id = item.media_id.and_then(|m| file(m, kind));
                        if item.media_id.is_none() {
                            continue;
                        }
                    }
                    ItemKind::Sequence => {
                        item.media_id = None;
                        item.pages = item.pages.take().map(|pages| {
                            pages.into_iter().filter_map(|m| file(m, "image")).collect()
                        });
                        if item.pages.as_ref().is_none_or(Vec::is_empty) {
                            continue;
                        }
                    }
                }
                if item.section_id().is_some_and(|s| !section_ids.contains(&s)) {
                    item.section_id = None;
                }
                if let Some(slide) = item.slide_mut() {
                    if let Some(o) = slide.overlay.as_mut() {
                        o.uhd = o.uhd.and_then(|m| file(m, "image"));
                        o.hd = o.hd.and_then(|m| file(m, "image"));
                        if o.ids().next().is_none() {
                            slide.overlay = None;
                        }
                    }
                    slide.video = slide.video.and_then(|m| file(m, "video"));
                    if let Some(source) = slide.source.as_mut() {
                        canvas::swap_ids(source, &map);
                        canvas::check_source(source, canvas::MAX_SLIDE_SOURCE_BYTES)
                            .map_err(|(_, why)| bad(FILE, why))?;
                    }
                }
                item.soundtrack = cue(item.soundtrack.take())?;
                let date = |v: Option<&str>| v.is_none_or(|v| show_dates::parse(v).is_some());
                ensure(
                    item.duration_ms
                        .is_none_or(|v| v <= canvas::MAX_DURATION_MS)
                        && item.volume.is_none_or(unit)
                        && item
                            .transition
                            .as_ref()
                            .is_none_or(|t| t.duration_ms <= 10_000)
                        && item
                            .notes()
                            .is_none_or(|n| n.chars().count() <= canvas::MAX_NOTES_CHARS)
                        && date(item.show_from())
                        && date(item.show_until()),
                    FILE,
                    "an item's settings",
                )?;
                kept.push(item);
            }
            let items = kept;
            canvas::check_sections(&sections).map_err(|e| bad(FILE, e.message))?;
            defaults.transition.duration_ms = defaults.transition.duration_ms.min(10_000);
            defaults.image_duration_ms = defaults.image_duration_ms.min(canvas::MAX_DURATION_MS);
            let items_json = serde_json::to_string(&items).map_err(|e| bad(FILE, e))?;
            let sections_json = serde_json::to_string(&sections).map_err(|e| bad(FILE, e))?;
            ensure(
                items_json.len() + sections_json.len() <= canvas::MAX_PLAYLIST_BYTES,
                FILE,
                "a playlist that is too large",
            )?;
            let soundtrack_json = soundtrack
                .as_ref()
                .map(serde_json::to_string)
                .transpose()
                .map_err(|e| bad(FILE, e))?;
            insert!(
                out,
                "INSERT INTO playlists (id, space_id, folder_id, name, version, loop, defaults, items, sections,
                 soundtrack, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                id.clone(),
                space,
                folder_in(&ids, p.folder_id.as_deref(), &p.space_id),
                name(FILE, &p.name)?,
                p.version.clamp(1, i64::from(u32::MAX)),
                p.looping,
                serde_json::to_string(&defaults).map_err(|e| bad(FILE, e))?,
                items_json,
                sections_json,
                soundtrack_json,
                time(FILE, p.updated_at.as_deref())?,
            );
            let played = canvas::files_of(&items, &sections);
            let designed: Vec<String> = canvas::source_files(&items)
                .into_iter()
                .filter(|m| kinds.contains_key(m) && !played.contains(m))
                .collect();
            let mut media_rows = vec![];
            for m in &played {
                media_rows.push((
                    "INSERT INTO playlist_media (playlist_id, media_id) VALUES (?, ?)",
                    m.clone(),
                ));
            }
            for m in designed {
                media_rows.push((
                    "INSERT INTO playlist_source_media (playlist_id, media_id) VALUES (?, ?)",
                    m,
                ));
            }
            let cues: HashSet<String> = soundtrack
                .iter()
                .chain(items.iter().filter_map(|i| i.soundtrack.as_ref()))
                .filter_map(|c| c.soundtrack_id.map(|id| id.to_string()))
                .collect();
            for m in cues {
                media_rows.push((
                    "INSERT INTO playlist_soundtracks (playlist_id, soundtrack_id) VALUES (?, ?)",
                    m,
                ));
            }
            // These name rows added later; foreign keys are checked at the end.
            for (sql, other) in media_rows {
                insert!(out, sql, id.clone(), other);
            }
        }
        summary.playlists = playlists.len();

        for t in &soundtracks {
            const FILE: &str = "soundtracks";
            let id = ids.need("soundtrack", &t.id, FILE)?;
            let space = ids.need("space", &t.space_id, FILE)?;
            ensure(
                unit(t.volume) && unit(t.duck_volume) && (0..=60_000).contains(&t.fade_ms),
                FILE,
                "a volume or fade",
            )?;
            ensure(t.tracks.len() <= 1000, FILE, "too many tracks")?;
            let tracks: Vec<String> = ids
                .list("media", &t.tracks)
                .into_iter()
                .filter(|m| kinds.get(m).is_some_and(|k| k == "audio"))
                .collect();
            insert!(
                out,
                "INSERT INTO soundtracks (id, space_id, folder_id, name, version, shuffle, volume, duck_volume,
                 fade_ms, tracks, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                id.clone(),
                space,
                folder_in(&ids, t.folder_id.as_deref(), &t.space_id),
                name(FILE, &t.name)?,
                t.version.clamp(1, i64::from(u32::MAX)),
                t.shuffle,
                t.volume,
                t.duck_volume,
                t.fade_ms,
                serde_json::to_string(&tracks).map_err(|e| bad(FILE, e))?,
                time(FILE, t.updated_at.as_deref())?,
            );
            for m in tracks.iter().collect::<HashSet<_>>() {
                insert!(
                    out,
                    "INSERT INTO soundtrack_media (soundtrack_id, media_id) VALUES (?, ?)",
                    id.clone(),
                    m.clone(),
                );
            }
        }

        let templates: Vec<TemplateRow> = rows(data, "templates", MAX_TEMPLATES, true)?;
        for t in &templates {
            const FILE: &str = "templates";
            let id = ids.add("template", &t.id, FILE)?;
            let mut source = t.source.clone();
            if let Some(m) = ids.maps.get("media") {
                canvas::swap_ids(&mut source, m);
            }
            canvas::check_source(&source, canvas::MAX_TEMPLATE_SOURCE_BYTES)
                .map_err(|(_, why)| bad(FILE, why))?;
            insert!(
                out,
                "INSERT INTO templates (id, space_id, name, version, source, updated_at) VALUES (?, ?, ?, ?, ?, ?)",
                id.clone(),
                ids.need("space", &t.space_id, FILE)?,
                name(FILE, &t.name)?,
                t.version.clamp(1, i64::from(u32::MAX)),
                source.to_string(),
                time(FILE, t.updated_at.as_deref())?,
            );
            let mut named = HashSet::new();
            canvas::ids_in(&source, &mut named);
            for m in named.into_iter().filter(|m| kinds.contains_key(m)) {
                insert!(
                    out,
                    "INSERT INTO template_media (template_id, media_id) VALUES (?, ?)",
                    id.clone(),
                    m,
                );
            }
        }

        let plans: Vec<FloorPlanRow> = rows(data, "floor-plans", MAX_FLOOR_PLANS, true)?;
        for f in &plans {
            const FILE: &str = "floor-plans";
            let side = |v: Option<i64>| v.is_none_or(|v| (1..=MAX_IMAGE_SIDE).contains(&v));
            ensure(
                side(f.image_width) && side(f.image_height),
                FILE,
                "an image size",
            )?;
            let image = f.image_sha256.clone().filter(|s| images.contains_key(s));
            insert!(
                out,
                "INSERT INTO floor_plans (id, name, image_sha256, image_width, image_height, position, created_at)
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
                ids.add("plan", &f.id, FILE)?,
                name(FILE, &f.name)?,
                image,
                f.image_width,
                f.image_height,
                f.position,
                time(FILE, f.created_at.as_deref())?,
            );
        }

        let screens: Vec<ScreenRow> = rows(data, "screens", limits::MAX_SCREENS as usize, true)?;
        for r in &screens {
            const FILE: &str = "screens";
            let id = ids.add("screen", &r.id, FILE)?;
            let plan = ids.opt("plan", r.placement_plan_id.as_deref());
            let at = |v: Option<f64>| v.filter(|v| plan.is_some() && unit(*v));
            let (x, y) = (at(r.placement_x), at(r.placement_y));
            let width = r
                .placement_width
                .filter(|v| plan.is_some() && *v > 0.0 && *v <= 1.0);
            let style = r
                .placement_style
                .clone()
                .filter(|s| plan.is_some() && matches!(s.as_str(), "preview" | "icon"));
            insert!(
                out,
                "INSERT INTO screens (id, name, fallback_playlist_id, timezone, created_at, placement_plan_id,
                 placement_x, placement_y, placement_width, placement_style) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                id,
                name(FILE, &r.name)?,
                ids.opt("playlist", r.fallback_playlist_id.as_deref()),
                zone(r.timezone.clone()),
                time(FILE, r.created_at.as_deref())?,
                plan.clone().filter(|_| x.is_some() && y.is_some()),
                x,
                y,
                width,
                style,
            );
        }
        for r in &screens {
            insert!(
                out,
                "INSERT OR REPLACE INTO imported_screens (source_id, screen_id) VALUES (?, ?)",
                r.id.chars().take(100).collect::<String>(),
                ids.need("screen", &r.id, "screens")?,
            );
        }
        summary.screens = screens.len();

        let links: Vec<ScreenSpaceRow> = rows(data, "screen-spaces", 100_000, true)?;
        let mut homed = HashSet::new();
        let mut pairs: BTreeMap<(String, String), ()> = BTreeMap::new();
        for l in &links {
            let screen = ids.need("screen", &l.screen_id, "screen-spaces")?;
            let space = ids.need("space", &l.space_id, "screen-spaces")?;
            homed.insert(screen.clone());
            pairs.insert((screen, space), ());
        }
        for r in &screens {
            let screen = ids.need("screen", &r.id, "screens")?;
            if !homed.contains(&screen) {
                pairs.insert((screen, dest.space_id.clone()), ());
            }
        }
        for ((screen, space), ()) in pairs {
            insert!(
                out,
                "INSERT INTO screen_spaces (screen_id, space_id) VALUES (?, ?)",
                screen,
                space,
            );
        }

        let groups: Vec<GroupRow> = rows(
            data,
            "screen-groups",
            limits::MAX_SCREEN_GROUPS as usize,
            true,
        )?;
        for g in &groups {
            const FILE: &str = "screen-groups";
            let set = g
                .fallback_set_at
                .as_deref()
                .map(|v| time(FILE, Some(v)))
                .transpose()?;
            insert!(
                out,
                "INSERT INTO screen_groups (id, name, fallback_playlist_id, fallback_skip_screen_ids, fallback_set_at,
                 created_at) VALUES (?, ?, ?, ?, ?, ?)",
                ids.add("group", &g.id, FILE)?,
                name(FILE, &g.name)?,
                ids.opt("playlist", g.fallback_playlist_id.as_deref()),
                serde_json::to_string(&ids.list("screen", &g.fallback_skip_screen_ids))
                    .map_err(|e| bad(FILE, e))?,
                set,
                time(FILE, g.created_at.as_deref())?,
            );
        }
        let group_spaces: Vec<GroupSpaceRow> = rows(data, "screen-group-spaces", 100_000, true)?;
        for l in &group_spaces {
            insert!(
                out,
                "INSERT INTO screen_group_spaces (group_id, space_id) VALUES (?, ?)",
                ids.need("group", &l.group_id, "screen-group-spaces")?,
                ids.need("space", &l.space_id, "screen-group-spaces")?,
            );
        }
        let members: Vec<GroupScreenRow> = rows(data, "screen-group-screens", 500_000, true)?;
        for l in &members {
            insert!(
                out,
                "INSERT INTO screen_group_screens (group_id, screen_id) VALUES (?, ?)",
                ids.need("group", &l.group_id, "screen-group-screens")?,
                ids.need("screen", &l.screen_id, "screen-group-screens")?,
            );
        }

        let entries: Vec<ScheduleRow> = rows(
            data,
            "schedules",
            limits::MAX_SCHEDULE_ENTRIES as usize,
            true,
        )?;
        for e in &entries {
            const FILE: &str = "schedules";
            let id = ids.add("schedule", &e.id, FILE)?;
            let playlist = ids.opt("playlist", e.playlist_id.as_deref());
            let screens = ids.list("screen", &e.screen_ids);
            let group_ids = ids.list("group", &e.group_ids);
            // Left with nothing to play, or nowhere to play it.
            if (e.playlist_id.is_some() && playlist.is_none())
                || (screens.is_empty() && group_ids.is_empty())
            {
                continue;
            }
            let date = |v: &Option<String>| {
                v.as_deref()
                    .is_none_or(|v| schedule::parse_date(v).is_some())
            };
            let clock = |v: &Option<String>| {
                v.as_deref()
                    .is_some_and(|v| schedule::parse_time(v).is_some())
            };
            let local = |v: &Option<String>| {
                v.as_deref()
                    .is_some_and(|v| schedule::parse_local(v).is_some())
            };
            let ok = match e.kind.as_str() {
                "weekly" => {
                    !e.days.is_empty()
                        && e.days.iter().all(|d| (1..=7).contains(d))
                        && clock(&e.start_time)
                        && clock(&e.end_time)
                }
                "once" => local(&e.starts_at) && local(&e.ends_at),
                _ => false,
            };
            ensure(
                ok && date(&e.starts_on)
                    && date(&e.ends_on)
                    && e.skip_dates.len() <= 500
                    && e.skip_dates
                        .iter()
                        .all(|d| schedule::parse_date(d).is_some())
                    && e.title.as_ref().is_none_or(|t| t.chars().count() <= 200),
                FILE,
                "a schedule's times",
            )?;
            let json = |v: &[String]| serde_json::to_string(v).map_err(|e| bad(FILE, e));
            insert!(
                out,
                "INSERT INTO schedule_entries (id, playlist_id, title, screen_ids, kind, enabled, days, start_time,
                 end_time, starts_on, ends_on, skip_dates, starts_at, ends_at, created_at, updated_at, group_ids,
                 skip_screen_ids, needs_resolution) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                id,
                playlist,
                e.title.clone(),
                json(&screens)?,
                e.kind.as_str(),
                e.enabled,
                serde_json::to_string(&e.days).map_err(|e| bad(FILE, e))?,
                e.start_time.clone(),
                e.end_time.clone(),
                e.starts_on.clone(),
                e.ends_on.clone(),
                json(&e.skip_dates)?,
                e.starts_at.clone(),
                e.ends_at.clone(),
                time(FILE, e.created_at.as_deref())?,
                time(FILE, e.updated_at.as_deref())?,
                json(&group_ids)?,
                json(&ids.list("screen", &e.skip_screen_ids))?,
                e.needs_resolution,
            );
            summary.schedules += 1;
        }

        let settings: Vec<SettingRow> = rows(data, "settings", 100, false)?;
        let mut stored = HashMap::new();
        for row in settings {
            ensure(
                row.value.len() <= 64 * 1024,
                "settings",
                "a value is too long",
            )?;
            if let Some(value) = setting(&row.key, &row.value, &images)? {
                if matches!(
                    row.key.as_str(),
                    "org_logo_light" | "org_logo_dark" | "org_icon_light" | "org_icon_dark"
                ) {
                    if let Some(b) = images.get_mut(&value) {
                        b.logo = true;
                    }
                }
                if row.key == "org_brand" {
                    let brand: routes::Brand =
                        serde_json::from_str(&value).map_err(|e| bad("settings", e))?;
                    for l in brand.logos {
                        if let Some(b) = images.get_mut(&l.sha256) {
                            b.logo = true;
                        }
                    }
                }
                stored.insert(row.key, value);
            }
        }
        // A zone set in the old server's configuration isn't among its settings.
        if let Some(z) = zone(manifest_zone) {
            stored.entry("org_timezone".into()).or_insert(z);
        }
        for (key, value) in stored {
            insert!(
                out,
                "INSERT OR REPLACE INTO settings (key, value) VALUES (?, ?)",
                key,
                value,
            );
        }

        // Only images something names.
        let mut wanted: HashSet<String> = HashSet::new();
        for i in &out {
            for v in &i.values {
                if let Cell::Text(Some(text)) = v {
                    if is_sha256(text) {
                        wanted.insert(text.clone());
                    }
                }
            }
        }
        wanted.extend(media.iter().filter_map(|m| m.row.thumbnail_sha256.clone()));
        let blobs = images
            .into_values()
            .filter(|b| b.logo || wanted.contains(&b.sha))
            .collect();

        Ok(Plan {
            files,
            blobs,
            summary,
            rows: out,
            media,
        })
    }

    /// Bytes the organization's storage will hold for this.
    pub fn bytes(&self) -> u64 {
        self.files
            .iter()
            .map(|f| f.size)
            .chain(self.blobs.iter().map(|b| b.size))
            .fold(0, u64::saturating_add)
    }

    /// Adds every row. `failed` are object keys and image hashes that could not be stored.
    pub async fn insert(
        &self,
        conn: &mut SqliteConnection,
        failed: &HashSet<String>,
    ) -> Result<(), sqlx::Error> {
        // Folders may come before their parents, and lists before their files.
        sqlx::query("PRAGMA defer_foreign_keys = ON")
            .execute(&mut *conn)
            .await?;
        let held: HashSet<&str> = self.files.iter().map(|f| f.key.as_str()).collect();
        for m in &self.media {
            let r = &m.row;
            let gone =
                r.missing_at.is_some() || !held.contains(m.key.as_str()) || failed.contains(&m.key);
            sqlx::query(
                "INSERT INTO media (id, space_id, folder_id, name, path, object_key, kind, sha256, mime, width,
                 height, duration_ms, codec, hdr, frame_rate, source_filename, source_sha256, thumbnail_sha256,
                 size, missing_at, created_at, source_fingerprint, slide_render) VALUES
                 (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(&m.id)
            .bind(&m.space)
            .bind(m.folder.as_ref().filter(|_| !gone))
            .bind(&r.name)
            .bind(&r.path)
            .bind(&m.key)
            .bind(&r.kind)
            .bind(&r.sha256)
            .bind(&r.mime)
            .bind(r.width)
            .bind(r.height)
            .bind(r.duration_ms)
            .bind(&r.codec)
            .bind(r.hdr)
            .bind(r.frame_rate)
            .bind(&r.source_filename)
            .bind(&r.source_sha256)
            .bind(r.thumbnail_sha256.as_ref().filter(|t| !failed.contains(*t)))
            .bind(r.size)
            .bind(gone.then(util::now))
            .bind(r.created_at.clone().unwrap_or_else(util::now))
            .bind(&r.source_fingerprint)
            .bind(r.slide_render.unwrap_or(false))
            .execute(&mut *conn)
            .await?;
        }
        for i in &self.rows {
            // A logo that couldn't be stored leaves no setting behind.
            let dropped = i.sql.starts_with("INSERT OR REPLACE INTO settings")
                && matches!(i.values.get(1), Some(Cell::Text(Some(v))) if failed.contains(v));
            if dropped {
                continue;
            }
            let mut query = sqlx::query(i.sql);
            for v in &i.values {
                query = match v {
                    Cell::Text(t) => {
                        query.bind(t.as_ref().filter(|t| !failed.contains(*t)).cloned())
                    }
                    Cell::Int(n) => query.bind(*n),
                    Cell::Real(n) => query.bind(*n),
                };
            }
            query.execute(&mut *conn).await?;
        }
        for b in &self.blobs {
            if failed.contains(&b.sha) {
                continue;
            }
            sqlx::query(
                "INSERT OR IGNORE INTO bucket_blobs (sha256, space_id, size, created_at) VALUES (?, ?, ?, ?)",
            )
            .bind(&b.sha)
            .bind(&b.space)
            .bind(i64::try_from(b.size).unwrap_or(i64::MAX))
            .bind(util::now())
            .execute(&mut *conn)
            .await?;
        }
        crate::library::tag_slide_renders(conn).await?;
        Ok(())
    }
}
