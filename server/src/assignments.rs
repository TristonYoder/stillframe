//! Per-output jobs, device modes, validation, and the side effects of changing them.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{FromRow, Sqlite, Transaction};

use crate::{
    auth::Principal,
    error::{ApiError, ApiResult},
    models::{NodeRow, Output, OutputKind, OutputRole},
    state::AppState,
    util::now,
};

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Player,
    Controller,
    Stage,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Player => "player",
            Mode::Controller => "controller",
            Mode::Stage => "stage",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "controller" => Mode::Controller,
            "stage" => Mode::Stage,
            _ => Mode::Player,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Hash, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Job {
    Program,
    Control,
    Confidence,
    Mirror,
    Off,
}

impl Job {
    pub fn as_str(self) -> &'static str {
        match self {
            Job::Program => "program",
            Job::Control => "control",
            Job::Confidence => "confidence",
            Job::Mirror => "mirror",
            Job::Off => "off",
        }
    }

    fn parse(s: &str) -> Self {
        match s {
            "program" => Job::Program,
            "control" => Job::Control,
            "confidence" => Job::Confidence,
            "mirror" => Job::Mirror,
            _ => Job::Off,
        }
    }

    fn role(self) -> OutputRole {
        match self {
            Job::Program => OutputRole::Program,
            Job::Control => OutputRole::Control,
            Job::Confidence => OutputRole::Confidence,
            Job::Mirror => OutputRole::Mirror,
            Job::Off => OutputRole::None,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct AudioSettings {
    pub enabled: bool,
    /// A device id from the node's `audio_devices`, or "default". Ignored for NDI. A DeckLink output
    /// without one sends the sound with its picture.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
    /// Plays the sound this much later, 0 to 500.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_ms: Option<u16>,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum View {
    Remote,
    Operator,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum ShowAs {
    FullScreen,
    Window,
}

/// A value this server does not know counts as absent (a window). It must not refuse the set, or lose the
/// output's other settings.
fn known_show_as<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<ShowAs>, D::Error> {
    let value = serde_json::Value::deserialize(d)?;
    Ok(ShowAs::deserialize(value).ok())
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct AssignmentSettings {
    /// Mac display outputs only; absent = window.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "known_show_as"
    )]
    pub show_as: Option<ShowAs>,
    /// Absent on a program job = on, see `fill_default_audio`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<AudioSettings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<View>,
    /// 12 or 24.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// Shared hardware output (DeckLink); only opened while true; absent = off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// DeckLink `v210` (10-bit), `2vuy` (8-bit), `BGRA`; absent = node default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pixel_format: Option<String>,
    /// DeckLink and NDI idle `black`/`hold`/`off`; absent = the device's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle: Option<String>,
    /// NDI source name and comma-separated groups; absent = unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ndi_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ndi_groups: Option<String>,
}

impl AssignmentSettings {
    fn audio_on(&self) -> bool {
        self.audio.as_ref().is_some_and(|a| a.enabled)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Assignment {
    pub output_key: String,
    pub job: Job,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_id: Option<String>,
    /// The screen this output mirrors (job `mirror`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mirror_of: Option<String>,
    #[serde(default)]
    pub settings: AssignmentSettings,
    /// Server-set; ignored on input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_by: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

impl Assignment {
    pub fn off(output_key: &str) -> Self {
        Self {
            output_key: output_key.to_string(),
            job: Job::Off,
            screen_id: None,
            mirror_of: None,
            settings: AssignmentSettings::default(),
            updated_by: None,
            updated_at: None,
        }
    }

    /// The screen this assignment shows or watches (mirror uses `mirror_of`).
    pub fn target_screen(&self) -> Option<&str> {
        match self.job {
            Job::Mirror => self.mirror_of.as_deref().or(self.screen_id.as_deref()),
            Job::Off => None,
            _ => self.screen_id.as_deref(),
        }
    }
}

/// A program output that says nothing about audio plays it, unless another output already plays
/// that screen's. A mirror or confidence output never gets it by default, and an "off" on one is
/// dropped: kept, it would outlast a change to the program job.
pub fn normalize_audio(set: &mut [Assignment]) {
    for audio in set.iter_mut().filter_map(|a| a.settings.audio.as_mut()) {
        audio.delay_ms = audio.delay_ms.map(|ms| ms.min(500)).filter(|ms| *ms > 0);
    }
    for a in set.iter_mut().filter(|a| a.job != Job::Program) {
        let off = |x: &AudioSettings| !x.enabled && x.device.is_none();
        if a.settings.audio.as_ref().is_some_and(off) {
            a.settings.audio = None;
        }
    }
    let mut taken: HashSet<String> = set
        .iter()
        .filter(|a| a.settings.audio_on())
        .filter_map(|a| a.target_screen().map(String::from))
        .collect();
    // By output key, not by the order sent, so saving the same jobs again never moves the audio.
    let mut by_key: Vec<&mut Assignment> = set.iter_mut().collect();
    by_key.sort_by(|a, b| a.output_key.cmp(&b.output_key));
    for a in by_key {
        if a.job != Job::Program || a.settings.audio.is_some() {
            continue;
        }
        let Some(screen) = a.screen_id.clone() else {
            continue;
        };
        a.settings.audio = Some(AudioSettings {
            enabled: taken.insert(screen),
            device: None,
            delay_ms: None,
        });
    }
}

/// The hardware family a device reports. Unknown values are rejected when the body is parsed.
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Platform {
    #[serde(rename = "tvos")]
    Tvos,
    #[serde(rename = "ios")]
    Ios,
    #[serde(rename = "ipados")]
    Ipados,
    #[serde(rename = "macos")]
    Macos,
    #[serde(rename = "other")]
    Other,
}

impl Platform {
    pub fn as_str(self) -> &'static str {
        match self {
            Platform::Tvos => "tvos",
            Platform::Ios => "ios",
            Platform::Ipados => "ipados",
            Platform::Macos => "macos",
            Platform::Other => "other",
        }
    }
}

/// What a device says it can do. `off` is always available and is therefore not listed in `jobs`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Capabilities {
    pub platform: Platform,
    pub jobs: Vec<Job>,
    pub max_virtual_outputs: i64,
    /// NDI outputs this device can run; absent = it can't.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub max_ndi_outputs: i64,
    /// Sound devices plugged into the device, for Studio's picker.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audio_devices: Vec<AudioDevice>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct AudioDevice {
    pub id: String,
    pub name: String,
}

fn is_zero(n: &i64) -> bool {
    *n == 0
}

impl Capabilities {
    fn supports(&self, job: Job) -> bool {
        job == Job::Off || self.jobs.contains(&job)
    }
}

#[derive(Deserialize)]
pub struct CapabilitiesInput {
    pub platform: Platform,
    pub jobs: Vec<Job>,
    pub max_virtual_outputs: i64,
    #[serde(default)]
    pub max_ndi_outputs: i64,
    #[serde(default)]
    pub audio_devices: Vec<AudioDevice>,
}

/// Validates a device capabilities report before it is stored.
/// This checks the allowed jobs and the virtual output limit.
pub fn checked_capabilities(input: CapabilitiesInput) -> ApiResult<Capabilities> {
    let mut seen = HashSet::new();
    for job in &input.jobs {
        if *job == Job::Off || !seen.insert(*job) {
            return Err(ApiError::unprocessable(
                "invalid_capabilities",
                "The device reported its features wrongly. Update the app and reconnect it.",
            )
            .because("capabilities_invalid")
            .with("field", "jobs"));
        }
    }
    if !(0..=16).contains(&input.max_virtual_outputs) {
        return Err(ApiError::unprocessable(
            "invalid_capabilities",
            "The device reported too many virtual outputs. Update the app and reconnect it.",
        )
        .because("capabilities_invalid")
        .with("field", "max_virtual_outputs")
        .with("max", 16));
    }
    if !(0..=16).contains(&input.max_ndi_outputs) {
        return Err(ApiError::unprocessable(
            "invalid_capabilities",
            "The device reported too many NDI outputs. Update the app and reconnect it.",
        )
        .because("capabilities_invalid")
        .with("field", "max_ndi_outputs")
        .with("max", 16));
    }
    let mut audio_devices = input.audio_devices;
    // A list too long or oddly named is trimmed rather than refusing the whole report.
    audio_devices.truncate(32);
    for device in &mut audio_devices {
        device.id = device.id.chars().take(200).collect();
        device.name = device.name.chars().take(100).collect();
    }
    Ok(Capabilities {
        audio_devices,
        max_ndi_outputs: input.max_ndi_outputs,
        platform: input.platform,
        jobs: input.jobs,
        max_virtual_outputs: input.max_virtual_outputs,
    })
}

/// Nodes without readable capabilities allow every job.
pub fn capabilities_of(node: &NodeRow) -> Option<Capabilities> {
    node.capabilities
        .as_deref()
        .and_then(|v| serde_json::from_str(v).ok())
}

fn check_capabilities(node: &NodeRow, set: &[Assignment]) -> ApiResult<()> {
    let Some(caps) = capabilities_of(node) else {
        return Ok(());
    };
    for a in set {
        if !caps.supports(a.job) {
            return Err(invalid(format!(
                "The {} job isn't supported on {}. Pick a different job.",
                a.job.as_str(),
                caps.platform.as_str()
            ))
            .because("job_not_supported")
            .with("job", a.job.as_str())
            .with("output", &a.output_key)
            .with("platform", caps.platform.as_str()));
        }
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct AssignmentsInput {
    pub base_version: i64,
    pub assignments: Vec<Assignment>,
}

#[derive(FromRow)]
struct AssignmentRow {
    output_key: String,
    job: String,
    screen_id: Option<String>,
    settings: String,
    updated_by: Option<String>,
    updated_at: String,
}

fn to_assignment(r: AssignmentRow) -> Assignment {
    let job = Job::parse(&r.job);
    let mirror_of = if job == Job::Mirror {
        r.screen_id.clone()
    } else {
        None
    };
    Assignment {
        output_key: r.output_key,
        job,
        screen_id: r.screen_id,
        mirror_of,
        settings: serde_json::from_str(&r.settings).unwrap_or_default(),
        updated_by: r.updated_by,
        updated_at: Some(r.updated_at),
    }
}

const COLUMNS: &str = "output_key, job, screen_id, settings, updated_by, updated_at";

pub async fn load(s: &AppState, node_id: &str) -> ApiResult<Vec<Assignment>> {
    let rows: Vec<AssignmentRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM assignments WHERE node_id = ? ORDER BY output_key"
    )))
    .bind(node_id)
    .fetch_all(&s.db)
    .await?;
    let mut set: Vec<Assignment> = rows.into_iter().map(to_assignment).collect();
    normalize_audio(&mut set);
    Ok(set)
}

pub async fn snapshot(s: &AppState, node: &NodeRow) -> ApiResult<serde_json::Value> {
    let fresh = crate::routes::nodes::fetch_row(s, &node.id).await?;
    Ok(json!({
        "version": fresh.assignments_version,
        "mode": fresh.mode,
        "assignments": load(s, &node.id).await?,
        "wanted_outputs": crate::ndi::parse(&fresh.wanted_outputs),
    }))
}

/// Whether `node_id` targets `screen_id`; `read` also accepts confidence.
pub async fn targets(s: &AppState, node_id: &str, screen_id: &str, read: bool) -> ApiResult<bool> {
    let jobs = if read {
        "('control', 'confidence')"
    } else {
        "('control')"
    };
    let found: Option<i64> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT 1 FROM assignments WHERE node_id = ? AND screen_id = ? AND job IN {jobs} LIMIT 1"
    )))
    .bind(node_id)
    .bind(screen_id)
    .fetch_optional(&s.db)
    .await?;
    Ok(found.is_some())
}

/// Assignments one node may hold (one per output, and outputs are capped at 64).
const MAX_ASSIGNMENTS: usize = 64;

fn invalid(msg: impl Into<String>) -> ApiError {
    ApiError::unprocessable("invalid_assignments", msg)
}

fn unknown_screen() -> ApiError {
    ApiError::unprocessable(
        "unknown_screen",
        "That screen no longer exists. Refresh and pick another.",
    )
}

/// `None` if no screen `id`; inner `None` if it plays no node.
async fn screen_owner(s: &AppState, id: &str) -> Result<Option<Option<String>>, sqlx::Error> {
    sqlx::query_scalar("SELECT node_id FROM screens WHERE id = ?")
        .bind(id)
        .fetch_optional(&s.db)
        .await
}

/// Validates a full assignment set for device and editor endpoints.
pub async fn validate(s: &AppState, node: &NodeRow, set: &[Assignment]) -> ApiResult<()> {
    check(s, node, set, &[], &HashSet::new()).await
}

/// Validates an assignment set during a screen move.
pub async fn validate_move(
    s: &AppState,
    node: &NodeRow,
    set: &[Assignment],
    ignore_nodes: &[&str],
    releasing: &HashSet<&str>,
) -> ApiResult<()> {
    check(s, node, set, ignore_nodes, releasing).await
}

async fn check(
    s: &AppState,
    node: &NodeRow,
    set: &[Assignment],
    ignore_nodes: &[&str],
    releasing: &HashSet<&str>,
) -> ApiResult<()> {
    let mode = Mode::parse(&node.mode);
    let outputs = crate::routes::nodes::outputs_of(node);
    check_capabilities(node, set)?;

    // Limit untrusted input size. Even off assignments need a size cap.
    if set.len() > MAX_ASSIGNMENTS {
        return Err(
            invalid("Too many jobs for one device. Remove some and save again.")
                .because("too_many_assignments")
                .with("max", MAX_ASSIGNMENTS),
        );
    }
    let too_long = |text: &str| text.chars().count() > crate::models::MAX_DEVICE_TEXT;
    if set.iter().any(|a| {
        too_long(&a.output_key)
            || a.settings.format.as_deref().is_some_and(too_long)
            || a.settings.ndi_name.as_deref().is_some_and(too_long)
            || a.settings.ndi_groups.as_deref().is_some_and(too_long)
            || a.settings
                .audio
                .as_ref()
                .and_then(|audio| audio.device.as_deref())
                .is_some_and(too_long)
    }) {
        return Err(
            invalid("Part of a job is too long. Shorten it and save again.")
                .because("assignment_too_long")
                .with("max", crate::models::MAX_DEVICE_TEXT),
        );
    }

    let mut keys = HashSet::new();
    let mut kept_confidence: Option<HashSet<String>> = None;
    for a in set {
        if a.output_key.trim().is_empty() {
            return Err(
                invalid("A job is missing its output. Pick an output and save again.")
                    .because("output_key_empty"),
            );
        }
        if !keys.insert(a.output_key.as_str()) {
            return Err(invalid(format!(
                "Output {} has two jobs. Keep one and save again.",
                a.output_key
            ))
            .because("output_repeated")
            .with("output", &a.output_key));
        }
        if a.settings.clock.is_some_and(|c| c != 12 && c != 24) {
            return Err(invalid("The clock style must be 12 or 24 hour. Pick one.")
                .because("clock_invalid"));
        }
        if a.settings
            .pixel_format
            .as_deref()
            .is_some_and(|f| !matches!(f, "v210" | "2vuy" | "BGRA"))
        {
            return Err(
                invalid("That pixel format is not supported. Choose v210, 2vuy or BGRA.")
                    .because("pixel_format_invalid"),
            );
        }
        if a.settings
            .idle
            .as_deref()
            .is_some_and(|i| !matches!(i, "black" | "hold" | "off"))
        {
            return Err(
                invalid("The idle setting must be black, hold or off. Pick one.")
                    .because("idle_invalid"),
            );
        }
        if mode != Mode::Player && !matches!(a.job, Job::Control | Job::Confidence | Job::Off) {
            return Err(ApiError::unprocessable(
                "job_not_allowed_in_mode",
                format!(
                    "A device in {} mode can only use control, confidence or off. Pick one of those.",
                    mode.as_str()
                ),
            )
            .because("mode_jobs")
            .with("mode", mode.as_str()));
        }
        if a.job == Job::Off {
            continue;
        }
        let Some(output) = outputs.iter().find(|o| o.key == a.output_key) else {
            return Err(ApiError::unprocessable(
                "unknown_output",
                format!(
                    "The device doesn't report output {}. Refresh and pick another output.",
                    a.output_key
                ),
            )
            .with("output", &a.output_key));
        };
        if a.job == Job::Control
            && matches!(
                output.kind,
                OutputKind::Decklink | OutputKind::Virtual | OutputKind::Ndi
            )
        {
            return Err(ApiError::unprocessable(
                "control_needs_input",
                format!(
                    "Output {} can't take input. Pick an output that can.",
                    output.key
                ),
            )
            .with("output", &output.key));
        }
        if a.job == Job::Confidence && output.kind == OutputKind::Ndi {
            return Err(invalid(
                "An NDI output can play a screen or mirror one. Pick another job.",
            )
            .because("job_not_supported")
            .with("job", a.job.as_str())
            .with("output", &output.key));
        }
        if a.job == Job::Mirror {
            let Some(target) = a.mirror_of.as_deref() else {
                return Err(ApiError::unprocessable(
                    "screen_required",
                    "A mirror needs a screen to copy. Choose one.",
                ));
            };
            let Some(owner) = screen_owner(s, target).await? else {
                return Err(unknown_screen());
            };
            let claimed_here = set
                .iter()
                .any(|x| x.job == Job::Program && x.screen_id.as_deref() == Some(target));
            if owner.as_deref() != Some(&node.id) && !claimed_here && !releasing.contains(target) {
                return Err(ApiError::unprocessable(
                    "screen_must_be_local",
                    "A mirror can only copy a screen this device plays. Pick one of its screens.",
                ));
            }
            continue;
        }
        let Some(screen_id) = a.screen_id.as_deref() else {
            if a.job == Job::Program {
                continue; // device creates screen through POST /v1/device/screens
            }
            return Err(ApiError::unprocessable(
                "screen_required",
                "This job needs a screen. Choose one.",
            ));
        };
        let Some(owner) = screen_owner(s, screen_id).await? else {
            return Err(unknown_screen());
        };
        // A confidence output watches a screen some output plays; it doesn't make one of its own.
        if a.job == Job::Confidence {
            let played_here = set
                .iter()
                .any(|x| x.job == Job::Program && x.screen_id.as_deref() == Some(screen_id));
            let played_elsewhere = owner.as_deref().is_some_and(|o| o != node.id);
            if !played_here && !played_elsewhere && !releasing.contains(screen_id) {
                // A confidence output kept from before stays, so other edits to the node still save.
                if kept_confidence.is_none() {
                    kept_confidence = Some(
                        load(s, &node.id)
                            .await?
                            .into_iter()
                            .filter(|x| x.job == Job::Confidence)
                            .filter_map(|x| x.screen_id)
                            .collect(),
                    );
                }
                if !kept_confidence
                    .as_ref()
                    .is_some_and(|k| k.contains(screen_id))
                {
                    return Err(ApiError::unprocessable(
                        "screen_not_played",
                        "That screen has no device playing it. Pick a screen with a device, or pair one.",
                    )
                    .because("confidence_needs_program")
                    .with("screen", screen_id));
                }
            }
        }
        // Every program output of a screen is on one node.
        if a.job == Job::Program
            && owner.as_deref().is_some_and(|o| o != node.id)
            && !releasing.contains(screen_id)
        {
            return Err(ApiError::unprocessable(
                "screen_must_be_local",
                "Another device plays that screen. Move the screen to this device instead.",
            ));
        }
    }

    // NDI can't have two sources of one name on a machine.
    let mut names = HashSet::new();
    for w in crate::ndi::parse(&node.wanted_outputs) {
        let name = set
            .iter()
            .find(|a| a.output_key == w.key)
            .and_then(|a| a.settings.ndi_name.as_deref())
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .unwrap_or(&w.ndi_name);
        if !names.insert(name.to_lowercase()) {
            return Err(
                invalid("Two NDI outputs have the same name. Give each its own.")
                    .because("ndi_name_taken"),
            );
        }
    }

    // One device plays a screen's audio; any number of its outputs may.
    let audio: HashSet<&str> = set
        .iter()
        .filter(|a| a.settings.audio_on())
        .filter_map(|a| a.target_screen())
        .collect();
    if !audio.is_empty() {
        let others: Vec<(Option<String>, String, String)> = sqlx::query_as(
            "SELECT screen_id, settings, node_id FROM assignments WHERE node_id != ? AND screen_id IS NOT NULL AND job != 'off'",
        )
        .bind(&node.id)
        .fetch_all(&s.db)
        .await?;
        for (screen_id, settings, other_node) in others {
            if ignore_nodes.contains(&other_node.as_str()) {
                continue;
            }
            let audio_enabled = serde_json::from_str::<AssignmentSettings>(&settings)
                .is_ok_and(|value| value.audio_on());
            if audio_enabled && screen_id.as_deref().is_some_and(|id| audio.contains(id)) {
                return Err(ApiError::unprocessable(
                    "audio_conflict",
                    "Another device already plays audio for that screen. Turn it off there first.",
                )
                .because("other_device"));
            }
        }
    }
    Ok(())
}

/// Outputs changed between `old`/`new`, with every screen targeted before/after.
pub fn changes(old: &[Assignment], new: &[Assignment]) -> Vec<(String, HashSet<String>)> {
    let shape = |a: Option<&Assignment>| {
        a.filter(|a| a.job != Job::Off).map(|a| {
            (
                a.job,
                a.screen_id.clone(),
                a.mirror_of.clone(),
                serde_json::to_value(&a.settings).unwrap_or_default(),
            )
        })
    };
    let mut keys: Vec<&str> = old
        .iter()
        .chain(new)
        .map(|a| a.output_key.as_str())
        .collect();
    keys.sort();
    keys.dedup();
    let mut out = vec![];
    for key in keys {
        let (o, n) = (
            old.iter().find(|a| a.output_key == key),
            new.iter().find(|a| a.output_key == key),
        );
        if shape(o) == shape(n) {
            continue;
        }
        let screens = [o, n]
            .into_iter()
            .flatten()
            .filter(|a| a.job != Job::Off)
            .filter_map(|a| a.target_screen().map(String::from))
            .collect();
        out.push((key.to_string(), screens));
    }
    out
}

/// A screen `new` gives more control over than `old` did: control needs control or program
/// there before, and program needs program. Confidence and mirror only watch.
pub fn raised_job(old: &[Assignment], new: &[Assignment]) -> Option<String> {
    let held = |screen: &str, jobs: &[Job]| {
        old.iter()
            .any(|a| jobs.contains(&a.job) && a.screen_id.as_deref() == Some(screen))
    };
    new.iter()
        .filter_map(|a| Some((a.job, a.screen_id.as_deref()?)))
        .find(|(job, screen)| match job {
            Job::Program => !held(screen, &[Job::Program]),
            Job::Control => !held(screen, &[Job::Program, Job::Control]),
            _ => false,
        })
        .map(|(_, screen)| screen.to_string())
}

/// Screens a node is assigned to (any job): all a change made on the device may reference.
pub async fn assigned_screens(s: &AppState, node_id: &str) -> ApiResult<HashSet<String>> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT screen_id FROM assignments WHERE node_id = ?1 AND screen_id IS NOT NULL AND job != 'off' \
         UNION SELECT id FROM screens WHERE node_id = ?1",
    )
    .bind(node_id)
    .fetch_all(&s.db)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Overlays assignment job/screen onto outputs; ignores client-reported role/screen.
pub fn overlay_outputs(outputs: &mut [Output], set: &[Assignment]) {
    for o in outputs {
        let a = set.iter().find(|a| a.output_key == o.key);
        o.role = a.map_or(OutputRole::None, |a| a.job.role());
        o.screen_id = a.and_then(|a| match a.job {
            Job::Program => a.screen_id.clone(),
            Job::Mirror => a.mirror_of.clone().or(a.screen_id.clone()),
            _ => None,
        });
    }
}

pub struct Applied {
    pub version: i64,
    pub released: Vec<String>,
    pub claimed: Vec<String>,
}

/// Replaces assignments; removed program screens are unplaced, not deleted.
pub async fn apply_set(
    tx: &mut Transaction<'_, Sqlite>,
    node: &NodeRow,
    set: &[Assignment],
    updated_by: &str,
    applied: bool,
) -> ApiResult<Applied> {
    let stamp = now();
    let before: Vec<String> = sqlx::query_scalar("SELECT id FROM screens WHERE node_id = ?")
        .bind(&node.id)
        .fetch_all(&mut **tx)
        .await?;
    sqlx::query("DELETE FROM assignments WHERE node_id = ?")
        .bind(&node.id)
        .execute(&mut **tx)
        .await?;
    sqlx::query("UPDATE screens SET last_node_id = node_id, node_id = NULL WHERE node_id = ?")
        .bind(&node.id)
        .execute(&mut **tx)
        .await?;
    let wanted_json: String = sqlx::query_scalar("SELECT wanted_outputs FROM nodes WHERE id = ?")
        .bind(&node.id)
        .fetch_one(&mut **tx)
        .await?;
    let mut wanted = crate::ndi::parse(&wanted_json);
    let mut set = set.to_vec();
    crate::ndi::carry(&mut wanted, &mut set);
    let set = set.as_slice();
    let mut claimed = vec![];
    for a in set {
        let mirror_of = a.mirror_of.as_deref().or(a.screen_id.as_deref());
        let screen_id = match a.job {
            Job::Off => None,
            Job::Mirror => mirror_of,
            _ => a.screen_id.as_deref(),
        };
        let mut store = a.clone();
        if a.job == Job::Mirror {
            store.mirror_of = mirror_of.map(String::from);
            store.screen_id = mirror_of.map(String::from);
        }
        if a.job == Job::Off {
            store.screen_id = None;
            store.mirror_of = None;
        }
        sqlx::query(
            "INSERT INTO assignments (node_id, output_key, job, screen_id, settings, updated_by, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&node.id)
        .bind(&store.output_key)
        .bind(store.job.as_str())
        .bind(screen_id)
        .bind(serde_json::to_string(&store.settings)?)
        .bind(updated_by)
        .bind(&stamp)
        .execute(&mut **tx)
        .await?;
        if let (Job::Program, Some(id)) = (store.job, screen_id) {
            // Only an unplaced screen, or one this node already released above, can be claimed.
            let res = sqlx::query(
                "UPDATE screens SET node_id = ? WHERE id = ? AND (node_id IS NULL OR node_id = ?)",
            )
            .bind(&node.id)
            .bind(id)
            .bind(&node.id)
            .execute(&mut **tx)
            .await?;
            if res.rows_affected() == 0 {
                return Err(ApiError::conflict(
                    "version_conflict",
                    "Someone else changed these screen jobs. Reload and make your change again.",
                )
                .because("assignments"));
            }
            if !claimed.iter().any(|c| c == id) {
                claimed.push(id.to_string());
            }
        }
    }
    let current: String = sqlx::query_scalar("SELECT outputs FROM nodes WHERE id = ?")
        .bind(&node.id)
        .fetch_one(&mut **tx)
        .await?;
    let mut outputs: Vec<Output> = serde_json::from_str(&current).unwrap_or_default();
    crate::ndi::reconcile_outputs(&mut outputs, &wanted);
    overlay_outputs(&mut outputs, set);
    let version: i64 = sqlx::query_scalar(
        "UPDATE nodes SET assignments_version = assignments_version + 1, outputs = ?, wanted_outputs = ?, \
         applied_assignments_version = CASE WHEN ? THEN assignments_version + 1 ELSE applied_assignments_version END \
         WHERE id = ? RETURNING assignments_version",
    )
    .bind(serde_json::to_string(&outputs)?)
    .bind(serde_json::to_string(&wanted)?)
    .bind(applied)
    .bind(&node.id)
    .fetch_one(&mut **tx)
    .await?;
    let released = before
        .into_iter()
        .filter(|id| !claimed.contains(id))
        .collect();
    Ok(Applied {
        version,
        released,
        claimed,
    })
}

/// Sends assignment and screen changes to the device, Studio, and watchers.
pub async fn announce(s: &AppState, node: &NodeRow, applied: &Applied) {
    s.hub.send_node(
        &node.id,
        &json!({ "type": "assignments_changed", "version": applied.version }),
    );
    s.broadcast_node(
        &node.id,
        &json!({ "type": "node_updated", "node_id": node.id }),
    )
    .await;
    for id in applied.released.iter().chain(&applied.claimed) {
        s.broadcast_screen(id, &json!({ "type": "screen_updated", "screen_id": id }))
            .await;
    }
    for id in &applied.released {
        let unplaced = screen_owner(s, id)
            .await
            .ok()
            .flatten()
            .is_none_or(|node_id| node_id.is_none());
        if unplaced {
            s.statuses.lock().remove(id);
            let msg = json!({ "type": "screen_offline", "screen_id": id });
            s.broadcast_screen(id, &msg).await;
            s.hub.send_subscribers(id, Some(&node.id), &msg);
        }
    }
    for id in &applied.claimed {
        s.notify_manifest(Some(&node.id), id, 0);
    }
    refresh_subscriptions(s, &node.id).await;
}

/// Recomputes which screens a node watches and sends it their current status.
pub async fn refresh_subscriptions(s: &AppState, node_id: &str) {
    let rows: Vec<String> = match sqlx::query_scalar(
        "SELECT DISTINCT screen_id FROM assignments WHERE node_id = ? AND job IN ('control', 'confidence') AND screen_id IS NOT NULL",
    )
    .bind(node_id)
    .fetch_all(&s.db)
    .await
    {
        Ok(rows) => rows,
        // Keep the watches the socket already has. An empty set would drop a live controller.
        Err(_) => return,
    };
    let set: HashSet<String> = rows.into_iter().collect();
    let Some(previous) = s.hub.set_subscriptions(node_id, set.clone()) else {
        return;
    };
    for id in set.difference(&previous) {
        let status = s.statuses.lock().get(id).cloned();
        if let Some(status) = status {
            s.hub.send_node(
                node_id,
                &json!({ "type": "screen_status", "screen_id": id, "status": status }),
            );
            continue;
        }
        let owner = screen_owner(s, id).await.ok().flatten();
        if owner.flatten().is_some_and(|n| s.hub.is_online(&n)) {
            s.hub.send_node(
                node_id,
                &json!({ "type": "screen_online", "screen_id": id }),
            );
        }
    }
}

/// Rewrites `nodes.outputs` role and screen_id from the assignments stored in `tx`.
pub async fn sync_reported_outputs(
    tx: &mut Transaction<'_, Sqlite>,
    node_id: &str,
) -> ApiResult<()> {
    let current: String = sqlx::query_scalar("SELECT outputs FROM nodes WHERE id = ?")
        .bind(node_id)
        .fetch_one(&mut **tx)
        .await?;
    let mut outputs: Vec<Output> = serde_json::from_str(&current).unwrap_or_default();
    let rows: Vec<AssignmentRow> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT {COLUMNS} FROM assignments WHERE node_id = ? ORDER BY output_key"
    )))
    .bind(node_id)
    .fetch_all(&mut **tx)
    .await?;
    let set: Vec<Assignment> = rows.into_iter().map(to_assignment).collect();
    overlay_outputs(&mut outputs, &set);
    sqlx::query("UPDATE nodes SET outputs = ? WHERE id = ?")
        .bind(serde_json::to_string(&outputs)?)
        .bind(node_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

pub fn version_conflict(current: serde_json::Value) -> ApiError {
    ApiError::version_conflict(
        "Someone else changed these screen jobs. Reload and make your change again.",
        "assignments",
        &current,
    )
}

/// Validated full replace used by device and editor endpoints.
pub async fn replace(
    s: &AppState,
    node: NodeRow,
    mut input: AssignmentsInput,
    updated_by: &str,
    by_device: bool,
) -> ApiResult<serde_json::Value> {
    if input.base_version != node.assignments_version {
        return Err(version_conflict(snapshot(s, &node).await?));
    }
    for a in &mut input.assignments {
        if a.job == Job::Off {
            a.screen_id = None;
            a.mirror_of = None;
        }
        if a.job == Job::Mirror {
            if a.mirror_of.is_none() {
                a.mirror_of = a.screen_id.clone();
            }
            a.screen_id = a.mirror_of.clone();
        }
    }
    normalize_audio(&mut input.assignments);
    validate(s, &node, &input.assignments).await?;
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    let current: i64 = sqlx::query_scalar("SELECT assignments_version FROM nodes WHERE id = ?")
        .bind(&node.id)
        .fetch_one(&mut *tx)
        .await?;
    if current != input.base_version {
        drop(tx);
        return Err(version_conflict(snapshot(s, &node).await?));
    }
    let applied = match apply_set(&mut tx, &node, &input.assignments, updated_by, by_device).await {
        Err(e) if e.code == "version_conflict" => {
            drop(tx);
            return Err(version_conflict(snapshot(s, &node).await?));
        }
        other => other?,
    };
    tx.commit().await?;
    announce(s, &node, &applied).await;
    snapshot(s, &node).await
}

/// Leaving player mode unplaces screens and removes program jobs.
pub async fn set_mode(
    s: &AppState,
    node: NodeRow,
    mode: Mode,
    p: &Principal,
    by_device: bool,
) -> ApiResult<()> {
    let updated_by = &p.subject;
    let version = node.assignments_version;
    let mut set = load(s, &node.id).await?;
    if mode != Mode::Player {
        set.retain(|a| matches!(a.job, Job::Control | Job::Confidence | Job::Off));
    }
    // Mode change re-saves kept jobs; reject unsupported, don't drop.
    check_capabilities(&node, &set)?;
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    if !by_device {
        crate::auth::require_fresh_org_admin_conn(&mut tx, s, p).await?;
    }
    let current: i64 = sqlx::query_scalar("SELECT assignments_version FROM nodes WHERE id = ?")
        .bind(&node.id)
        .fetch_one(&mut *tx)
        .await?;
    if current != version {
        drop(tx);
        return Err(version_conflict(snapshot(s, &node).await?));
    }
    sqlx::query("UPDATE nodes SET mode = ? WHERE id = ?")
        .bind(mode.as_str())
        .bind(&node.id)
        .execute(&mut *tx)
        .await?;
    let applied = match apply_set(&mut tx, &node, &set, updated_by, by_device).await {
        Err(e) if e.code == "version_conflict" => {
            drop(tx);
            return Err(version_conflict(snapshot(s, &node).await?));
        }
        other => other?,
    };
    tx.commit().await?;
    announce(s, &node, &applied).await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(key: &str, job: Job, screen: &str) -> Assignment {
        Assignment {
            output_key: key.into(),
            job,
            screen_id: Some(screen.into()),
            mirror_of: None,
            settings: AssignmentSettings::default(),
            updated_by: None,
            updated_at: None,
        }
    }

    #[test]
    fn a_device_keeps_or_lowers_its_jobs_but_never_raises_them() {
        let watching = [job("a", Job::Confidence, "s")];
        assert_eq!(
            raised_job(&watching, &[job("a", Job::Control, "s")]).as_deref(),
            Some("s")
        );
        assert_eq!(
            raised_job(&watching, &[job("b", Job::Program, "s")]).as_deref(),
            Some("s")
        );
        assert_eq!(
            raised_job(&watching, &[job("b", Job::Confidence, "s")]),
            None
        );
        let controlling = [job("a", Job::Control, "s")];
        assert_eq!(
            raised_job(&controlling, &[job("b", Job::Control, "s")]),
            None
        );
        assert!(raised_job(&controlling, &[job("a", Job::Program, "s")]).is_some());
        let playing = [job("a", Job::Program, "s")];
        assert_eq!(raised_job(&playing, &[job("b", Job::Program, "s")]), None);
        assert_eq!(raised_job(&playing, &[job("b", Job::Control, "s")]), None);
        assert!(raised_job(&playing, &[job("b", Job::Control, "t")]).is_some());
    }
}

#[cfg(test)]
mod show_as_tests {
    use super::{AssignmentSettings, ShowAs};

    #[test]
    fn unknown_show_as_counts_as_absent_and_keeps_the_other_settings() {
        for value in ["\"picture_in_picture\"", "7", "null"] {
            let json = format!(r#"{{"show_as":{value},"clock":24}}"#);
            let settings: AssignmentSettings = serde_json::from_str(&json).expect("settings parse");
            assert_eq!(settings.show_as, None);
            assert_eq!(settings.clock, Some(24));
        }
        let settings: AssignmentSettings =
            serde_json::from_str(r#"{"show_as":"window"}"#).expect("settings parse");
        assert_eq!(settings.show_as, Some(ShowAs::Window));
    }
}

#[cfg(test)]
mod default_audio_tests {
    use super::*;

    fn assignment(key: &str, job: Job, screen: &str, audio: Option<bool>) -> Assignment {
        let mut a = Assignment::off(key);
        a.job = job;
        a.screen_id = Some(screen.into());
        a.settings.audio = audio.map(|enabled| AudioSettings {
            enabled,
            device: None,
            delay_ms: None,
        });
        a
    }

    fn audio(set: &mut [Assignment]) -> Vec<Option<bool>> {
        normalize_audio(set);
        set.iter()
            .map(|a| a.settings.audio.as_ref().map(|x| x.enabled))
            .collect()
    }

    #[test]
    fn only_a_program_output_gets_audio_by_default() {
        let mut set = [
            assignment("a", Job::Mirror, "s", None),
            assignment("b", Job::Program, "s", None),
            assignment("c", Job::Confidence, "s", Some(false)),
            assignment("d", Job::Program, "t", None),
        ];
        assert_eq!(audio(&mut set), [None, Some(true), None, Some(true)]);
    }

    #[test]
    fn the_request_order_does_not_move_the_audio() {
        let mut set = [
            assignment("b", Job::Program, "s", None),
            assignment("a", Job::Program, "s", None),
        ];
        assert_eq!(audio(&mut set), [Some(false), Some(true)]);
    }

    #[test]
    fn a_screen_plays_on_one_output_and_a_saved_off_stays_off() {
        let mut set = [
            assignment("a", Job::Program, "s", None),
            assignment("b", Job::Program, "s", Some(true)),
            assignment("c", Job::Program, "t", Some(false)),
            assignment("d", Job::Program, "u", None),
            assignment("e", Job::Program, "u", None),
        ];
        assert_eq!(
            audio(&mut set),
            [
                Some(false),
                Some(true),
                Some(false),
                Some(true),
                Some(false)
            ]
        );
    }
}
