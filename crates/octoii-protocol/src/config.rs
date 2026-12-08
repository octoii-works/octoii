//! Pure configuration registration schema and validation.

use octoii_core::schedule::{SchedulePolicy, ScheduleSpec, ScheduleTarget, Trigger};
use serde::{Deserialize, Serialize};

pub const MAX_SOURCE_BYTES: usize = 64 * 1024;
const MAX_SHORTCUTS: usize = 16;
const MAX_PICKERS: usize = 8;
const MAX_PICKER_ITEMS: usize = 32;
const MAX_SCHEDULES: usize = 32;
pub const MAX_REGISTRATIONS: usize = MAX_SHORTCUTS + MAX_PICKERS + MAX_SCHEDULES;
pub const REGISTRATION_FUNCTIONS: &[&str] =
    &["config.shortcut", "config.picker", "config.schedule"];
const ACTIONS: &[&str] = &[
    "chrome.focus",
    "chrome.show_navigation",
    "chrome.sidebar",
    "chrome.toggle_layout",
    "pane.balance",
    "pane.focus_next",
    "pane.focus_prev",
    "pane.zoom",
    "peek.close",
    "radar.toggle",
    "session.overview",
];

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SourceLocation {
    pub path: String,
    pub line: usize,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ShortcutRegistration {
    pub chord: String,
    pub action: String,
    pub source: SourceLocation,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PickerItem {
    pub label: String,
    pub action: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PickerRegistration {
    pub id: String,
    pub title: String,
    pub items: Vec<PickerItem>,
    pub source: SourceLocation,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ScheduleRegistration {
    pub id: String,
    pub spec: ScheduleSpec,
    pub source: SourceLocation,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct CheckedConfig {
    pub digest: [u8; 32],
    pub shortcuts: Vec<ShortcutRegistration>,
    pub pickers: Vec<PickerRegistration>,
    pub schedules: Vec<ScheduleRegistration>,
}

/// The resident's last successfully published configuration.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ConfigSnapshot {
    pub approved: Option<PublishedConfig>,
}

/// Host-facing configuration data. Executable schedule bodies stay resident.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PublishedConfig {
    pub digest: [u8; 32],
    pub shortcuts: Vec<ShortcutRegistration>,
    pub pickers: Vec<PickerRegistration>,
    pub schedules: Vec<PublishedSchedule>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PublishedSchedule {
    pub id: String,
    pub title: String,
}

impl From<&CheckedConfig> for PublishedConfig {
    fn from(checked: &CheckedConfig) -> Self {
        Self {
            digest: checked.digest,
            shortcuts: checked.shortcuts.clone(),
            pickers: checked.pickers.clone(),
            schedules: checked
                .schedules
                .iter()
                .map(|schedule| PublishedSchedule {
                    id: schedule.id.clone(),
                    title: schedule.spec.title.clone(),
                })
                .collect(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize, thiserror::Error)]
pub enum ConfigDiagnostic {
    #[error("the candidate configuration failed validation")]
    InvalidCandidate,
    #[error("the candidate configuration changed after review")]
    StaleReview,
    #[error("the approved configuration could not be published")]
    PublicationFailed,
    #[error("the published configuration could not yet be reconciled")]
    ReconcileFailed,
}

/// Diagnostics are advisory and never replace the last published snapshot.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ConfigEvent {
    Snapshot(ConfigSnapshot),
    Diagnostic(ConfigDiagnostic),
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("{0}")]
pub struct ConfigError(String);

impl ConfigError {
    pub fn diagnostic(&self) -> String {
        self.0.clone()
    }

    pub fn new(message: impl AsRef<str>) -> Self {
        let safe: String = message
            .as_ref()
            .chars()
            .map(|ch| if unsafe_text(ch) { ' ' } else { ch })
            .take(280)
            .collect();
        Self(safe.split_whitespace().collect::<Vec<_>>().join(" "))
    }
}

fn unsafe_text(ch: char) -> bool {
    ch.is_control()
        || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

pub fn valid_module_component(part: &str) -> bool {
    !part.is_empty()
        && part != "."
        && part != ".."
        && part
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ShortcutInput {
    chord: String,
    action: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PickerInput {
    id: String,
    title: String,
    items: Vec<PickerItem>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScheduleInput {
    id: String,
    session: String,
    title: String,
    host: Option<String>,
    trigger: Trigger,
    target: ScheduleTarget,
    #[serde(default)]
    policy: SchedulePolicy,
}

impl CheckedConfig {
    pub fn register(
        &mut self,
        function: &str,
        arguments: &str,
        source: SourceLocation,
    ) -> Result<(), ConfigError> {
        let invalid =
            |reason| ConfigError::new(format!("{}:{} {reason}", source.path, source.line));
        match function {
            "config.shortcut" => {
                let input: ShortcutInput =
                    serde_json::from_str(arguments).map_err(|_| invalid("Invalid shortcut"))?;
                let key = input.chord.strip_prefix("mod+alt+").map(str::as_bytes);
                if !matches!(key, Some([key]) if key.is_ascii_lowercase()) {
                    return Err(invalid("Use mod+alt+ followed by a lowercase letter"));
                }
                if !ACTIONS.contains(&input.action.as_str())
                    || self
                        .shortcuts
                        .iter()
                        .any(|entry| entry.chord == input.chord)
                    || self.shortcuts.len() == MAX_SHORTCUTS
                {
                    return Err(invalid(
                        "Unsupported action, duplicate shortcut, or too many shortcuts",
                    ));
                }
                self.shortcuts.push(ShortcutRegistration {
                    chord: input.chord,
                    action: input.action,
                    source,
                });
            }
            "config.picker" => {
                let input: PickerInput =
                    serde_json::from_str(arguments).map_err(|_| invalid("Invalid picker"))?;
                if !valid_id(&input.id)
                    || !valid_label(&input.title)
                    || input.items.is_empty()
                    || input.items.len() > MAX_PICKER_ITEMS
                    || self.pickers.len() == MAX_PICKERS
                    || self.pickers.iter().any(|picker| picker.id == input.id)
                    || input.items.iter().any(|item| {
                        !valid_label(&item.label) || !ACTIONS.contains(&item.action.as_str())
                    })
                {
                    return Err(invalid(
                        "Invalid picker ID, duplicate picker, unsupported item, or picker limit exceeded",
                    ));
                }
                self.pickers.push(PickerRegistration {
                    id: input.id,
                    title: input.title,
                    items: input.items,
                    source,
                });
            }
            "config.schedule" => {
                let input: ScheduleInput =
                    serde_json::from_str(arguments).map_err(|_| invalid("Invalid schedule"))?;
                if !valid_id(&input.id)
                    || !valid_label(&input.title)
                    || self.schedules.len() == MAX_SCHEDULES
                    || self.schedules.iter().any(|entry| entry.id == input.id)
                {
                    return Err(invalid(
                        "Invalid or duplicate schedule ID or schedule limit exceeded",
                    ));
                }
                let spec = ScheduleSpec {
                    session: input
                        .session
                        .parse()
                        .map_err(|_| invalid("Expected a hex Session ID"))?,
                    title: input.title,
                    host: input
                        .host
                        .as_deref()
                        .map(str::parse)
                        .transpose()
                        .map_err(|_| invalid("Expected a hex Host ID"))?,
                    trigger: input.trigger,
                    target: input.target,
                    policy: input.policy,
                };
                spec.validate(0, false).map_err(|error| {
                    ConfigError::new(format!("{}:{} {error}", source.path, source.line))
                })?;
                self.schedules.push(ScheduleRegistration {
                    id: input.id,
                    spec,
                    source,
                });
            }
            _ => return Err(invalid("Unknown config registration")),
        }
        Ok(())
    }
}

fn valid_id(id: &str) -> bool {
    id.len() <= 48 && valid_module_component(id)
}

fn valid_label(text: &str) -> bool {
    !text.trim().is_empty() && text.len() <= 160 && !text.chars().any(unsafe_text)
}

/// TypeScript declarations for the configuration VM, also used by `config check`.
pub fn declarations() -> String {
    let actions = ACTIONS
        .iter()
        .map(|id| format!("\"{id}\""))
        .collect::<Vec<_>>()
        .join(" | ");
    include_str!("config.d.ts").replace("__ACTION_IDS__", &actions)
}

#[cfg(test)]
mod tests {
    use octoii_core::SessionId;

    use super::*;

    #[test]
    fn published_configuration_excludes_schedule_source() {
        let private = "private scheduled body";
        let checked = CheckedConfig {
            digest: [1; 32],
            schedules: vec![ScheduleRegistration {
                id: "daily-check".into(),
                spec: ScheduleSpec {
                    session: SessionId([2; 16]),
                    title: "Daily check".into(),
                    host: None,
                    trigger: Trigger::Interval { every_ms: 60_000 },
                    target: ScheduleTarget::Script {
                        source: private.into(),
                    },
                    policy: SchedulePolicy::default(),
                },
                source: SourceLocation {
                    path: "init.ts".into(),
                    line: 1,
                },
            }],
            ..Default::default()
        };
        let published = PublishedConfig::from(&checked);
        assert_eq!(published.digest, checked.digest);
        assert_eq!(published.schedules[0].id, "daily-check");
        assert_eq!(published.schedules[0].title, "Daily check");
        assert!(!serde_json::to_string(&published).unwrap().contains(private));
    }
}
