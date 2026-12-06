use std::collections::{BTreeMap, BTreeSet};

use super::{Capability, DirectProvider, DriverKind};
use crate::{AccessMode, ProcBudget, ProcIsolation};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum SubmitMode {
    #[default]
    Enter,
    None,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum StopMode {
    #[default]
    Interrupt,
    Terminate,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AgentProfile {
    pub name: String,
    pub description: Option<String>,
    pub driver: DriverKind,
    pub command: Option<String>,
    pub submit: SubmitMode,
    pub stop: StopMode,
    pub requested_caps: BTreeSet<Capability>,
    pub sync_snapshot: bool,
    pub model: Option<String>,
    pub access_mode: Option<AccessMode>,
    pub budget: Option<ProcBudget>,
    pub isolation: Option<ProcIsolation>,
    pub tags: Vec<String>,
    pub prompt: String,
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum AgentProfileError {
    #[error("the profile filename is not a valid agent name")]
    InvalidName,
    #[error("expected an agent frontmatter block delimited by ---")]
    MissingFrontmatter,
    #[error("invalid profile field: {0}")]
    InvalidField(String),
    #[error("a profile must specify exactly one command or structured driver")]
    DriverSelection,
}

impl AgentProfile {
    /// The role format accepts one scalar per line and bracketed or multiline
    /// lists for requested capabilities. The Markdown body is preserved verbatim.
    pub fn parse(name: &str, text: &str) -> Result<Self, AgentProfileError> {
        if name.is_empty()
            || name.len() > 128
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err(AgentProfileError::InvalidName);
        }
        let (frontmatter, prompt) = split_frontmatter(text)?;
        let mut fields = parse_fields(frontmatter)?;
        let command = fields
            .remove("command")
            .map(|value| scalar("command", &value))
            .transpose()?;
        let driver = match (&command, fields.remove("driver").as_deref()) {
            (Some(command), None) if !command.trim().is_empty() => DriverKind::Pty {
                agent: Some(name.into()),
            },
            (None, Some(driver)) => parse_driver(&scalar("driver", driver)?)?,
            _ => return Err(AgentProfileError::DriverSelection),
        };
        let description = fields
            .remove("description")
            .map(|value| scalar("description", &value))
            .transpose()?;
        let submit = match fields.remove("submit").as_deref() {
            None | Some("enter") => SubmitMode::Enter,
            Some("none") => SubmitMode::None,
            _ => return Err(invalid("submit")),
        };
        let stop = match fields.remove("stop").as_deref() {
            None | Some("interrupt") => StopMode::Interrupt,
            Some("terminate") => StopMode::Terminate,
            _ => return Err(invalid("stop")),
        };
        let sync_snapshot = match fields.remove("sync_snapshot").as_deref() {
            None | Some("false") => false,
            Some("true") => true,
            _ => return Err(invalid("sync_snapshot")),
        };
        let requested_caps = fields
            .remove("requested_caps")
            .map(|list| parse_requested_caps(&list))
            .transpose()?
            .unwrap_or_default();
        let model = fields
            .remove("model")
            .map(|value| scalar("model", &value))
            .transpose()?;
        if model.as_deref().is_some_and(|value| {
            value.len() > 160
                || value
                    .chars()
                    .any(|ch| ch.is_control() || ch.is_whitespace())
                || value
                    .split_once('/')
                    .is_none_or(|(provider, name)| provider.is_empty() || name.is_empty())
        }) {
            return Err(invalid("model"));
        }
        let access_mode = match fields.remove("access_mode").as_deref() {
            None => None,
            Some("read-only" | "read_only") => Some(AccessMode::ReadOnly),
            Some("ask") => Some(AccessMode::Ask),
            Some("auto") => Some(AccessMode::Auto),
            Some("full") => Some(AccessMode::Full),
            _ => return Err(invalid("access_mode")),
        };
        let budget = fields
            .remove("budget")
            .map(|value| parse_budget(&value))
            .transpose()?;
        let isolation = match fields.remove("isolation").as_deref() {
            None => None,
            Some("shared") => Some(ProcIsolation::Shared),
            Some("worktree") => Some(ProcIsolation::Worktree { base_ref: None }),
            _ => return Err(invalid("isolation")),
        };
        let tags = fields
            .remove("tags")
            .map(|value| parse_tags(&value))
            .transpose()?
            .unwrap_or_default();
        if let Some((unexpected, _)) = fields.first_key_value() {
            return Err(invalid(unexpected));
        }
        Ok(Self {
            name: name.into(),
            description,
            driver,
            command,
            submit,
            stop,
            requested_caps,
            sync_snapshot,
            model,
            access_mode,
            budget,
            isolation,
            tags,
            prompt: prompt.into(),
        })
    }

    pub fn authorized_capabilities(
        &self,
        grants: &BTreeSet<Capability>,
        access: AccessMode,
    ) -> BTreeSet<Capability> {
        self.requested_caps
            .intersection(grants)
            .copied()
            .filter(|capability| access != AccessMode::ReadOnly || !capability.is_mutating())
            .collect()
    }

    pub fn allows_snapshot_sync(&self, host_authorized: bool) -> bool {
        self.sync_snapshot && host_authorized
    }
}

fn split_frontmatter(text: &str) -> Result<(&str, &str), AgentProfileError> {
    let fields = text
        .strip_prefix("---\n")
        .or_else(|| text.strip_prefix("---\r\n"))
        .ok_or(AgentProfileError::MissingFrontmatter)?;
    let mut offset = 0;
    for line in fields.split_inclusive('\n') {
        if matches!(line, "---" | "---\n" | "---\r\n") {
            return Ok((&fields[..offset], &fields[offset + line.len()..]));
        }
        offset += line.len();
    }
    Err(AgentProfileError::MissingFrontmatter)
}

fn parse_fields(frontmatter: &str) -> Result<BTreeMap<String, String>, AgentProfileError> {
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    let mut section = None;
    for raw in frontmatter.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(key) = section {
            if matches!(key, "requested_caps" | "tags")
                && let Some(item) = line.strip_prefix("- ")
            {
                let list = fields.get_mut(key).ok_or_else(|| invalid(key))?;
                if !list.is_empty() {
                    list.push(',');
                }
                list.push_str(item.trim());
                continue;
            }
            if key == "budget" && raw.starts_with(char::is_whitespace) {
                let budget = fields.get_mut(key).ok_or_else(|| invalid(key))?;
                budget.push_str(line);
                budget.push('\n');
                continue;
            }
        }
        let (key, value) = line.split_once(':').ok_or_else(|| invalid(line))?;
        let key = key.trim();
        let value = value.trim();
        section = (matches!(key, "budget" | "requested_caps" | "tags") && value.is_empty())
            .then_some(key);
        if fields.insert(key.into(), value.into()).is_some() {
            return Err(invalid(key));
        }
    }
    Ok(fields)
}

fn parse_budget(text: &str) -> Result<ProcBudget, AgentProfileError> {
    let budget: ProcBudget = if text.starts_with('{') {
        serde_json::from_str(text).map_err(|_| invalid("budget"))?
    } else {
        let mut object = serde_json::Map::new();
        for row in text.lines() {
            let (key, value) = row.split_once(':').ok_or_else(|| invalid("budget"))?;
            let value = serde_json::from_str(value.trim()).map_err(|_| invalid("budget"))?;
            if object.insert(key.trim().into(), value).is_some() {
                return Err(invalid("budget"));
            }
        }
        serde_json::from_value(serde_json::Value::Object(object)).map_err(|_| invalid("budget"))?
    };
    if budget.max_depth > ProcBudget::DEPTH_LIMIT {
        return Err(invalid("budget.max_depth"));
    }
    Ok(budget)
}

fn parse_tags(text: &str) -> Result<Vec<String>, AgentProfileError> {
    let text = if let Some(rest) = text.strip_prefix('[') {
        rest.strip_suffix(']').ok_or_else(|| invalid("tags"))?
    } else {
        text
    };
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let tags = text
        .split(',')
        .map(|tag| scalar("tags", tag.trim()))
        .collect::<Result<Vec<_>, _>>()?;
    if tags.len() > 16
        || tags
            .iter()
            .any(|tag| tag.is_empty() || tag.len() > 48 || tag.chars().any(char::is_control))
    {
        return Err(invalid("tags"));
    }
    Ok(tags)
}

fn scalar(field: &str, value: &str) -> Result<String, AgentProfileError> {
    if value.starts_with('"') {
        serde_json::from_str(value).map_err(|_| invalid(field))
    } else if let Some(value) = value.strip_prefix('\'') {
        value
            .strip_suffix('\'')
            .map(|value| value.replace("''", "'"))
            .ok_or_else(|| invalid(field))
    } else {
        Ok(value.into())
    }
}

fn parse_requested_caps(list: &str) -> Result<BTreeSet<Capability>, AgentProfileError> {
    let list = if let Some(list) = list.strip_prefix('[') {
        list.strip_suffix(']')
            .ok_or_else(|| invalid("requested_caps"))?
    } else {
        list
    };
    if list.trim().is_empty() {
        return Ok(BTreeSet::new());
    }
    list.split(',')
        .map(|raw| {
            let name = scalar("requested_caps", raw.trim())?;
            match name.as_str() {
                "proc.read" => Ok(Capability::ReadProcess),
                "proc.spawn" => Ok(Capability::Spawn),
                "proc.send" => Ok(Capability::SendInput),
                "proc.control" => Ok(Capability::ControlTerminal),
                "proc.kill" => Ok(Capability::KillProcess),
                "proc.configure" => Ok(Capability::Configure),
                "proc.agents" => Ok(Capability::ReadProfiles),
                "session.read" => Ok(Capability::ReadSession),
                "artifact.read" => Ok(Capability::ReadArtifact),
                "artifact.write" => Ok(Capability::WriteArtifact),
                "ui.open" => Ok(Capability::OpenView),
                "ui.shot" => Ok(Capability::CaptureView),
                "terminal:capture" => Ok(Capability::CaptureTerminal),
                "browser.open" => Ok(Capability::BrowserOpen),
                "browser.read" => Ok(Capability::BrowserRead),
                "browser.act" => Ok(Capability::BrowserAct),
                "preview:capture" => Ok(Capability::CapturePreview),
                "memory.read" => Ok(Capability::ReadMemory),
                "memory.write" => Ok(Capability::WriteMemory),
                "schedule.create" => Ok(Capability::Schedule),
                "script.change" => Ok(Capability::RequestScriptChange),
                _ => Err(invalid("requested_caps")),
            }
        })
        .collect()
}

fn parse_driver(value: &str) -> Result<DriverKind, AgentProfileError> {
    match value {
        "codex" => Ok(DriverKind::Direct {
            provider: DirectProvider::Codex,
        }),
        "claude" => Ok(DriverKind::Direct {
            provider: DirectProvider::Claude,
        }),
        "builtin" => Ok(DriverKind::Builtin),
        value => {
            let extension_id = value
                .strip_prefix("acp:")
                .filter(|id| {
                    !id.is_empty()
                        && id
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
                })
                .ok_or_else(|| invalid("driver"))?;
            Ok(DriverKind::Acp {
                extension_id: extension_id.into(),
            })
        }
    }
}

fn invalid(field: &str) -> AgentProfileError {
    AgentProfileError::InvalidField(field.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn role_declarations_are_intersected_with_host_grants_and_access() {
        let profile = AgentProfile::parse("local", "---\ncommand: 'tool --mode review'\nrequested_caps:\n  - proc.spawn\n  - artifact.read\n  - memory.read\nsync_snapshot: true\n---\nInspect the change.\n").unwrap();
        let grants = BTreeSet::from([Capability::Spawn, Capability::ReadArtifact]);
        assert_eq!(profile.command.as_deref(), Some("tool --mode review"));
        assert_eq!(profile.prompt, "Inspect the change.\n");
        assert_eq!(
            profile.authorized_capabilities(&grants, AccessMode::ReadOnly),
            BTreeSet::from([Capability::ReadArtifact])
        );
        assert!(!profile.allows_snapshot_sync(false));
    }

    #[test]
    fn roles_cannot_declare_driver_verification_or_two_drivers() {
        assert_eq!(
            AgentProfile::parse(
                "test",
                "---\ncommand: agent\nblocks_native_subagents: true\n---\n"
            ),
            Err(invalid("blocks_native_subagents"))
        );
        assert_eq!(
            AgentProfile::parse("test", "---\ncommand: agent\ndriver: builtin\n---\n"),
            Err(AgentProfileError::DriverSelection)
        );
    }
}
