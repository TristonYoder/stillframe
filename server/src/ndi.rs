//! NDI outputs a device is asked to run. An NDI output is software, so the server holds the list
//! (`nodes.wanted_outputs`); the device creates what is listed and removes what is not.

use serde::{Deserialize, Serialize};

use crate::{
    assignments::{Assignment, AssignmentSettings},
    error::{ApiError, ApiResult},
    models::{Output, OutputKind, OutputRole, MAX_DEVICE_TEXT},
};

/// Every NDI output key starts with this.
pub const KEY_PREFIX: &str = "ndi-";

pub fn is_key(key: &str) -> bool {
    key.starts_with(KEY_PREFIX)
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct WantedOutput {
    pub key: String,
    pub kind: OutputKind,
    /// Receivers show `MACHINE (name)`.
    pub ndi_name: String,
    /// Comma-separated; absent or empty = NDI's default group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ndi_groups: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
}

/// The body of both "add an NDI output" calls. `key` comes from the device only.
#[derive(Deserialize)]
pub struct NewOutput {
    #[serde(default)]
    pub key: Option<String>,
    pub name: String,
    #[serde(default)]
    pub groups: Option<String>,
    #[serde(default)]
    pub format: Option<String>,
}

impl NewOutput {
    pub fn checked(self, key: String) -> ApiResult<WantedOutput> {
        let name = self.name.trim().to_string();
        let invalid = |message: &str, field: &str| {
            Err(ApiError::unprocessable("invalid_outputs", message)
                .because("ndi_output_invalid")
                .with("field", field))
        };
        let long = |t: &str| t.chars().count() > MAX_DEVICE_TEXT;
        if name.is_empty() || long(&name) {
            return invalid("Give the NDI output a shorter name, or enter one.", "name");
        }
        if !is_key(&key) || long(&key) {
            return invalid("That is not an NDI output key.", "key");
        }
        if self.groups.as_deref().is_some_and(long) || self.format.as_deref().is_some_and(long) {
            return invalid("Part of the NDI output is too long. Shorten it.", "groups");
        }
        Ok(WantedOutput {
            key,
            kind: OutputKind::Ndi,
            ndi_name: name,
            ndi_groups: self.groups.filter(|g| !g.trim().is_empty()),
            format: self.format,
        })
    }
}

pub fn parse(json: &str) -> Vec<WantedOutput> {
    serde_json::from_str(json).unwrap_or_default()
}

/// Makes a set and the wanted list agree. A name, group or format in the set is an edit and is
/// kept in the list; one the set leaves out comes back from the list, so no save can lose it.
/// Every wanted output gets an entry, and none plays audio.
pub fn carry(wanted: &mut [WantedOutput], set: &mut Vec<Assignment>) {
    for a in set.iter_mut() {
        if is_key(&a.output_key) {
            a.settings.audio = None;
        } else {
            a.settings.ndi_name = None;
            a.settings.ndi_groups = None;
        }
    }
    for w in wanted {
        let index = match set.iter().position(|a| a.output_key == w.key) {
            Some(index) => index,
            None => {
                set.push(Assignment::off(&w.key));
                set.len() - 1
            }
        };
        let AssignmentSettings {
            ndi_name,
            ndi_groups,
            format,
            ..
        } = &mut set[index].settings;
        match ndi_name.as_deref().map(str::trim) {
            Some(name) if !name.is_empty() => w.ndi_name = name.to_string(),
            _ => *ndi_name = Some(w.ndi_name.clone()),
        }
        match ndi_groups {
            // Empty says "the default group".
            Some(groups) => w.ndi_groups = Some(groups.clone()).filter(|g| !g.trim().is_empty()),
            None => *ndi_groups = w.ndi_groups.clone(),
        }
        match format {
            Some(f) => w.format = Some(f.clone()),
            None => *format = w.format.clone(),
        }
    }
}

/// The reported outputs, with NDI ones limited to the wanted list: one the device has not made
/// yet stays listed, and one removed here is dropped even while the device still reports it.
pub fn reconcile_outputs(outputs: &mut Vec<Output>, wanted: &[WantedOutput]) {
    outputs.retain(|o| {
        (o.kind != OutputKind::Ndi && !is_key(&o.key)) || wanted.iter().any(|w| w.key == o.key)
    });
    for w in wanted {
        match outputs.iter_mut().find(|o| o.key == w.key) {
            Some(o) => {
                o.kind = OutputKind::Ndi;
                o.name = w.ndi_name.clone();
            }
            None => outputs.push(Output {
                key: w.key.clone(),
                kind: OutputKind::Ndi,
                name: w.ndi_name.clone(),
                role: OutputRole::None,
                screen_id: None,
                format: w.format.clone(),
                audio_device: None,
                supported_formats: None,
            }),
        }
    }
}
