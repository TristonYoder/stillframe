//! Per-output jobs (assignments), device modes, validation and the side effects of changing either.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::{FromRow, Sqlite, Transaction};

use crate::{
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum View {
    Remote,
    Operator,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct AssignmentSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<AudioSettings>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<View>,
    /// 12 or 24.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// Hardware outputs that are shared with other software (DeckLink): the output is only opened while this is true. Absent means off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// DeckLink: `v210` (10-bit), `2vuy` (8-bit) or `BGRA`. Absent means the node's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pixel_format: Option<String>,
    /// DeckLink, what the output shows when no job plays: `black`, `hold` or `off`. Absent means black.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle: Option<String>,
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
}

/// Checks the subset of jobs and the virtual-output cap before a device's report is stored.
pub fn checked_capabilities(input: CapabilitiesInput) -> ApiResult<Capabilities> {
    let mut seen = HashSet::new();
    for job in &input.jobs {
        if *job == Job::Off || !seen.insert(*job) {
            return Err(ApiError::unprocessable(
                "invalid_capabilities",
                "jobs must list program, control, confidence or mirror once each",
            )
            .because("capabilities_invalid")
            .with("field", "jobs"));
        }
    }
    if !(0..=16).contains(&input.max_virtual_outputs) {
        return Err(ApiError::unprocessable(
            "invalid_capabilities",
            "max_virtual_outputs must be between 0 and 16",
        )
        .because("capabilities_invalid")
        .with("field", "max_virtual_outputs")
        .with("max", 16));
    }
    Ok(Capabilities {
        platform: input.platform,
        jobs: input.jobs,
        max_virtual_outputs: input.max_virtual_outputs,
    })
}

/// A node that has not reported capabilities (or has an unreadable report) keeps allowing every job.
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
                "job {} is not supported on {}",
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
    Ok(rows.into_iter().map(to_assignment).collect())
}

pub async fn body(s: &AppState, node: &NodeRow) -> ApiResult<serde_json::Value> {
    let fresh = crate::routes::nodes::fetch_row(s, &node.id).await?;
    Ok(json!({
        "version": fresh.assignments_version,
        "mode": fresh.mode,
        "assignments": load(s, &node.id).await?,
    }))
}

/// Does `node_id` hold a control assignment targeting `screen_id`? (`read` also accepts confidence.)
pub async fn targets(s: &AppState, node_id: &str, screen_id: &str, read: bool) -> ApiResult<bool> {
    let jobs = if read {
        "('control', 'confidence')"
    } else {
        "('control')"
    };
    let found: Option<(i64,)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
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

/// The rules shared by the device and editor endpoints. `set` is the complete new assignment list.
pub async fn validate(s: &AppState, node: &NodeRow, set: &[Assignment]) -> ApiResult<()> {
    check(s, node, set, &[], &HashSet::new()).await
}

/// Like `validate`, for a move that releases `releasing` and replaces `ignore_nodes` in the same transaction.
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

    // Bounded input: a player is untrusted, and these lists are stored and sent to every viewer. Off entries need no
    // matching output, so without limits they would take any amount of data.
    if set.len() > MAX_ASSIGNMENTS {
        return Err(invalid("too many assignments")
            .because("too_many_assignments")
            .with("max", MAX_ASSIGNMENTS));
    }
    let long = |t: &str| t.chars().count() > crate::models::MAX_DEVICE_TEXT;
    if set.iter().any(|a| {
        long(&a.output_key)
            || a.settings.format.as_deref().is_some_and(long)
            || a.settings
                .audio
                .as_ref()
                .and_then(|x| x.device.as_deref())
                .is_some_and(long)
    }) {
        return Err(invalid("an assignment field is too long")
            .because("assignment_too_long")
            .with("max", crate::models::MAX_DEVICE_TEXT));
    }

    let mut keys = HashSet::new();
    for a in set {
        if a.output_key.trim().is_empty() {
            return Err(invalid("output_key must not be empty").because("output_key_empty"));
        }
        if !keys.insert(a.output_key.as_str()) {
            return Err(
                invalid(format!("duplicate assignment for output {}", a.output_key))
                    .because("output_repeated")
                    .with("output", &a.output_key),
            );
        }
        if a.settings.clock.is_some_and(|c| c != 12 && c != 24) {
            return Err(invalid("clock must be 12 or 24").because("clock_invalid"));
        }
        if a.settings
            .pixel_format
            .as_deref()
            .is_some_and(|f| !matches!(f, "v210" | "2vuy" | "BGRA"))
        {
            return Err(
                invalid("pixel_format must be v210, 2vuy or BGRA").because("pixel_format_invalid")
            );
        }
        if a.settings
            .idle
            .as_deref()
            .is_some_and(|i| !matches!(i, "black" | "hold" | "off"))
        {
            return Err(invalid("idle must be black, hold or off").because("idle_invalid"));
        }
        if mode != Mode::Player && !matches!(a.job, Job::Control | Job::Confidence | Job::Off) {
            return Err(ApiError::unprocessable(
                "job_not_allowed_in_mode",
                format!(
                    "{} devices can only use control, confidence or off",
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
                    "output {} is not in the node's reported outputs",
                    a.output_key
                ),
            )
            .with("output", &a.output_key));
        };
        if a.job == Job::Control
            && matches!(output.kind, OutputKind::Decklink | OutputKind::Virtual)
        {
            return Err(ApiError::unprocessable(
                "control_needs_input",
                format!("output {} cannot take input", output.key),
            )
            .with("output", &output.key));
        }
        if a.job == Job::Mirror {
            let Some(target) = a.mirror_of.as_deref() else {
                return Err(ApiError::unprocessable(
                    "screen_required",
                    "mirror_of is required for a mirror job",
                ));
            };
            let row: Option<(Option<String>,)> =
                sqlx::query_as("SELECT node_id FROM screens WHERE id = ?")
                    .bind(target)
                    .fetch_optional(&s.db)
                    .await?;
            let Some((owner,)) = row else {
                return Err(ApiError::unprocessable(
                    "unknown_screen",
                    "screen does not exist",
                ));
            };
            let claimed_here = set.iter().any(|x| {
                x.job == Job::Program && x.screen_id.as_deref() == Some(target)
            });
            if owner.as_deref() != Some(&node.id) && !claimed_here && !releasing.contains(target)
            {
                return Err(ApiError::unprocessable(
                    "screen_must_be_local",
                    "a mirror can only show a screen played by this node",
                ));
            }
            continue;
        }
        let Some(screen_id) = a.screen_id.as_deref() else {
            if a.job == Job::Program {
                continue; // the device creates the screen through POST /v1/device/screens
            }
            return Err(ApiError::unprocessable(
                "screen_required",
                "screen_id is required for this job",
            ));
        };
        let row: Option<(Option<String>,)> =
            sqlx::query_as("SELECT node_id FROM screens WHERE id = ?")
                .bind(screen_id)
                .fetch_optional(&s.db)
                .await?;
        let Some((owner,)) = row else {
            return Err(ApiError::unprocessable(
                "unknown_screen",
                "screen does not exist",
            ));
        };
        // Every program output of a screen is on one node.
        if a.job == Job::Program
            && owner.as_deref().is_some_and(|o| o != node.id)
            && !releasing.contains(screen_id)
        {
            return Err(ApiError::unprocessable(
                "screen_must_be_local",
                "that screen is played by another node; move it instead",
            ));
        }
    }

    // One audio-enabled assignment per screen, across the org.
    let mut audio: HashMap<&str, usize> = HashMap::new();
    for a in set.iter().filter(|a| a.settings.audio_on()) {
        if let Some(id) = a.target_screen() {
            *audio.entry(id).or_default() += 1;
        }
    }
    if audio.values().any(|n| *n > 1) {
        return Err(ApiError::unprocessable(
            "audio_conflict",
            "a screen can play audio on one output only",
        )
        .because("one_output"));
    }
    if !audio.is_empty() {
        let others: Vec<(Option<String>, String, String)> = sqlx::query_as(
            "SELECT screen_id, settings, node_id FROM assignments WHERE node_id != ? AND screen_id IS NOT NULL AND job != 'off'",
        )
        .bind(&node.id)
        .fetch_all(&s.db)
        .await?;
        for (id, settings, other_node) in others {
            if ignore_nodes.contains(&other_node.as_str()) {
                continue;
            }
            let on =
                serde_json::from_str::<AssignmentSettings>(&settings).is_ok_and(|x| x.audio_on());
            if on && id.as_deref().is_some_and(|id| audio.contains_key(id)) {
                return Err(ApiError::unprocessable(
                    "audio_conflict",
                    "another device already plays audio for that screen",
                )
                .because("other_device"));
            }
        }
    }
    Ok(())
}

/// The outputs whose job, screen or settings differ between `old` and `new`, each with every screen it
/// targeted before or after.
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

/// Screens a node is assigned to (any job): all a change made on the device may reference.
pub async fn assigned_screens(s: &AppState, node_id: &str) -> ApiResult<HashSet<String>> {
    let rows: Vec<(String,)> = sqlx::query_as(
        "SELECT screen_id FROM assignments WHERE node_id = ?1 AND screen_id IS NOT NULL AND job != 'off' \
         UNION SELECT id FROM screens WHERE node_id = ?1",
    )
    .bind(node_id)
    .fetch_all(&s.db)
    .await?;
    Ok(rows.into_iter().map(|(id,)| id).collect())
}

/// Copies each output's job and screen onto the reported hardware. Client-sent role and screen_id are ignored.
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

/// Replaces a node's assignments inside `tx` and makes screen ownership follow the program jobs.
/// Screens the node no longer plays become unplaced; they are never deleted.
pub async fn apply_set(
    tx: &mut Transaction<'_, Sqlite>,
    node: &NodeRow,
    set: &[Assignment],
    updated_by: &str,
    applied: bool,
) -> ApiResult<Applied> {
    let stamp = now();
    let before: Vec<(String,)> = sqlx::query_as("SELECT id FROM screens WHERE node_id = ?")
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
                    "assignments were modified; base_version is stale",
                )
                .because("assignments"));
            }
            if !claimed.iter().any(|c| c == id) {
                claimed.push(id.to_string());
            }
        }
    }
    let current: (String,) = sqlx::query_as("SELECT outputs FROM nodes WHERE id = ?")
        .bind(&node.id)
        .fetch_one(&mut **tx)
        .await?;
    let mut outputs: Vec<Output> = serde_json::from_str(&current.0).unwrap_or_default();
    overlay_outputs(&mut outputs, set);
    let version: i64 = sqlx::query_scalar(
        "UPDATE nodes SET assignments_version = assignments_version + 1, outputs = ?, \
         applied_assignments_version = CASE WHEN ? THEN assignments_version + 1 ELSE applied_assignments_version END \
         WHERE id = ? RETURNING assignments_version",
    )
    .bind(serde_json::to_string(&outputs)?)
    .bind(applied)
    .bind(&node.id)
    .fetch_one(&mut **tx)
    .await?;
    let released = before
        .into_iter()
        .map(|(id,)| id)
        .filter(|id| !claimed.contains(id))
        .collect();
    Ok(Applied {
        version,
        released,
        claimed,
    })
}

/// Pushes the consequences of a committed change to the device, Studio and watching nodes.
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
        let owner: Option<(Option<String>,)> =
            sqlx::query_as("SELECT node_id FROM screens WHERE id = ?")
                .bind(id)
                .fetch_optional(&s.db)
                .await
                .ok()
                .flatten();
        let unplaced = match owner {
            Some((node_id,)) => node_id.is_none(),
            None => true,
        };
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
    let rows: Vec<(String,)> = match sqlx::query_as(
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
    let set: HashSet<String> = rows.into_iter().map(|(id,)| id).collect();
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
        let owner: Option<(Option<String>,)> =
            sqlx::query_as("SELECT node_id FROM screens WHERE id = ?")
                .bind(id)
                .fetch_optional(&s.db)
                .await
                .ok()
                .flatten();
        if owner
            .and_then(|(n,)| n)
            .is_some_and(|n| s.hub.is_online(&n))
        {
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
    let current: (String,) = sqlx::query_as("SELECT outputs FROM nodes WHERE id = ?")
        .bind(node_id)
        .fetch_one(&mut **tx)
        .await?;
    let mut outputs: Vec<Output> = serde_json::from_str(&current.0).unwrap_or_default();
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
    let mut e = ApiError::conflict(
        "version_conflict",
        "assignments were modified; base_version is stale",
    )
    .because("assignments");
    e.current = Some(current);
    e
}

/// Validated full replace, shared by the device and editor endpoints.
pub async fn replace(
    s: &AppState,
    node: NodeRow,
    mut input: AssignmentsInput,
    updated_by: &str,
    by_device: bool,
) -> ApiResult<serde_json::Value> {
    if input.base_version != node.assignments_version {
        return Err(version_conflict(body(s, &node).await?));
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
    validate(s, &node, &input.assignments).await?;
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    let current: (i64,) = sqlx::query_as("SELECT assignments_version FROM nodes WHERE id = ?")
        .bind(&node.id)
        .fetch_one(&mut *tx)
        .await?;
    if current.0 != input.base_version {
        drop(tx);
        return Err(version_conflict(body(s, &node).await?));
    }
    let applied = match apply_set(&mut tx, &node, &input.assignments, updated_by, by_device).await {
        Err(e) if e.code == "version_conflict" => {
            drop(tx);
            return Err(version_conflict(body(s, &node).await?));
        }
        other => other?,
    };
    tx.commit().await?;
    announce(s, &node, &applied).await;
    body(s, &node).await
}

/// Changes what a device is for. Leaving player releases its screens (unplaced) and drops its program jobs.
pub async fn set_mode(
    s: &AppState,
    node: NodeRow,
    mode: Mode,
    updated_by: &str,
    by_device: bool,
) -> ApiResult<()> {
    let version = node.assignments_version;
    let mut set = load(s, &node.id).await?;
    if mode != Mode::Player {
        set.retain(|a| matches!(a.job, Job::Control | Job::Confidence | Job::Off));
    }
    // A mode change re-saves every job it keeps; unsupported ones are refused rather than silently dropped.
    check_capabilities(&node, &set)?;
    let mut tx = s.db.begin_with("BEGIN IMMEDIATE").await?;
    let current: (i64,) = sqlx::query_as("SELECT assignments_version FROM nodes WHERE id = ?")
        .bind(&node.id)
        .fetch_one(&mut *tx)
        .await?;
    if current.0 != version {
        drop(tx);
        return Err(version_conflict(body(s, &node).await?));
    }
    sqlx::query("UPDATE nodes SET mode = ? WHERE id = ?")
        .bind(mode.as_str())
        .bind(&node.id)
        .execute(&mut *tx)
        .await?;
    let applied = match apply_set(&mut tx, &node, &set, updated_by, by_device).await {
        Err(e) if e.code == "version_conflict" => {
            drop(tx);
            return Err(version_conflict(body(s, &node).await?));
        }
        other => other?,
    };
    tx.commit().await?;
    announce(s, &node, &applied).await;
    Ok(())
}
