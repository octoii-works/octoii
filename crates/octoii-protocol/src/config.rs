//! Pure application configuration and declarative policy contracts.

use std::{
    collections::{BTreeMap, BTreeSet},
    str::FromStr,
};

use octoii_core::{
    AccessMode, HostId, ProcId, ProcInstance, SessionId,
    schedule::{MIN_AGENT_INTERVAL_MS, MisfirePolicy, ScheduleEvent, Trigger},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::tools::{MAX_TOOL_ID_BYTES, McpServerId, ToolId, valid_identifier};

pub const CONFIG_VERSION: u8 = 1;
pub const MAX_CONFIG_BYTES: usize = 256 * 1024;
pub const MAX_MCP_SERVERS: usize = 32;
pub const MAX_TRIGGERS: usize = 32;
pub const MAX_SHORTCUTS: usize = 128;
pub const MAX_CHORD_SEGMENTS: usize = 3;
pub const JSON_SCHEMA: &str = include_str!("../octoii.schema.json");

const MAX_ARGS: usize = 128;
const MAX_ARG_BYTES: usize = 4096;
const MAX_SECRET_FIELDS: usize = 64;
const MAX_SECRET_KEY_BYTES: usize = 128;
const MAX_POLICY_RULES: usize = 128;
const MAX_GLOB_BYTES: usize = 256;
const MAX_PATH_BYTES: usize = 4096;
const MAX_CHORD_BYTES: usize = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum ValidationError {
    #[error("unsupported configuration version")]
    Version,
    #[error("configuration value exceeds its limit")]
    Limit,
    #[error("invalid configuration metadata")]
    Metadata,
    #[error("invalid MCP server specification")]
    Mcp,
    #[error("invalid secret reference")]
    SecretReference,
    #[error("invalid trigger specification")]
    Trigger,
    #[error("duplicate trigger identifier")]
    DuplicateTrigger,
    #[error("invalid key chord")]
    Chord,
    #[error("duplicate key chord")]
    DuplicateChord,
    #[error("one shortcut is a prefix of another")]
    ChordPrefix,
    #[error("an unbound shortcut cannot supply arguments")]
    ShortcutArguments,
    #[error("invalid tool pattern")]
    ToolPattern,
    #[error("invalid path glob")]
    PathGlob,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OctoiiConfig {
    #[serde(rename = "$schema", default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    pub version: u8,
    #[serde(default)]
    pub mcp: BTreeMap<McpServerId, McpServer>,
    #[serde(default)]
    pub triggers: Vec<TriggerSpec>,
    #[serde(default)]
    pub shortcuts: Vec<Shortcut>,
    #[serde(default)]
    pub policy: PolicyRules,
}

impl Default for OctoiiConfig {
    fn default() -> Self {
        Self {
            schema: None,
            version: CONFIG_VERSION,
            mcp: BTreeMap::new(),
            triggers: Vec::new(),
            shortcuts: Vec::new(),
            policy: PolicyRules::default(),
        }
    }
}

impl OctoiiConfig {
    pub fn validate(&self) -> Result<(), ValidationError> {
        if self.version != CONFIG_VERSION {
            return Err(ValidationError::Version);
        }
        if self
            .schema
            .as_ref()
            .is_some_and(|schema| !valid_text(schema, MAX_ARG_BYTES))
        {
            return Err(ValidationError::Metadata);
        }
        if self.mcp.len() > MAX_MCP_SERVERS || self.triggers.len() > MAX_TRIGGERS {
            return Err(ValidationError::Limit);
        }
        for server in self.mcp.values() {
            server.validate()?;
        }
        let mut ids = BTreeSet::new();
        for trigger in &self.triggers {
            trigger.validate()?;
            if !ids.insert(&trigger.id) {
                return Err(ValidationError::DuplicateTrigger);
            }
        }
        validate_shortcuts(&self.shortcuts)?;
        self.policy.validate()
    }
}

/// A reference to an existing secret in the resident credential store.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct SecretRef(String);

impl SecretRef {
    pub fn key(&self) -> &str {
        &self.0
    }
}

impl FromStr for SecretRef {
    type Err = ValidationError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let key = value
            .strip_prefix("secret-ref:")
            .ok_or(ValidationError::SecretReference)?;
        if key.is_empty()
            || key.len() > MAX_SECRET_KEY_BYTES
            || !key.as_bytes()[0].is_ascii_alphanumeric()
            || !key
                .bytes()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'.' | b'_' | b'-'))
        {
            return Err(ValidationError::SecretReference);
        }
        Ok(Self(key.to_owned()))
    }
}

impl TryFrom<String> for SecretRef {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<SecretRef> for String {
    fn from(value: SecretRef) -> Self {
        format!("secret-ref:{}", value.0)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(tag = "transport", rename_all = "snake_case", deny_unknown_fields)]
pub enum McpServer {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, SecretRef>,
        #[serde(default)]
        sandbox: McpSandbox,
        #[serde(default = "enabled_by_default")]
        enabled: bool,
    },
    StreamableHttp {
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, SecretRef>,
        #[serde(default = "enabled_by_default")]
        enabled: bool,
    },
}

const fn enabled_by_default() -> bool {
    true
}

impl McpServer {
    pub fn enabled(&self) -> bool {
        match self {
            Self::Stdio { enabled, .. } | Self::StreamableHttp { enabled, .. } => *enabled,
        }
    }

    pub fn validate(&self) -> Result<(), ValidationError> {
        match self {
            Self::Stdio {
                command, args, env, ..
            } => {
                if !valid_command(command)
                    || !valid_args(args)
                    || env.len() > MAX_SECRET_FIELDS
                    || env.keys().any(|key| !valid_env_name(key))
                {
                    return Err(ValidationError::Mcp);
                }
            }
            Self::StreamableHttp { url, headers, .. } => {
                if !valid_text(url, MAX_ARG_BYTES) || headers.len() > MAX_SECRET_FIELDS {
                    return Err(ValidationError::Mcp);
                }
                let (_, rest) = url.split_once("://").ok_or(ValidationError::Mcp)?;
                if rest.split(['/', '?', '#']).next().is_none_or(|authority| {
                    authority.is_empty()
                        || authority.contains(['@', '\\'])
                        || authority.chars().any(char::is_whitespace)
                }) || url.trim() != url
                {
                    return Err(ValidationError::Mcp);
                }
                let parsed = url::Url::parse(url).map_err(|_| ValidationError::Mcp)?;
                if !matches!(parsed.scheme(), "http" | "https")
                    || !parsed.has_host()
                    || !parsed.username().is_empty()
                    || parsed.password().is_some()
                    || parsed.fragment().is_some()
                {
                    return Err(ValidationError::Mcp);
                }
                let mut seen = BTreeSet::new();
                for key in headers.keys() {
                    if !valid_header_name(key) || !seen.insert(key.to_ascii_lowercase()) {
                        return Err(ValidationError::Mcp);
                    }
                }
            }
        }
        Ok(())
    }
}

fn valid_env_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && (name.as_bytes()[0].is_ascii_alphabetic() || name.starts_with('_'))
        && name
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == b'_')
}

fn valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || b"!#$%&'*+-.^`_|~".contains(&ch))
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct McpSandbox {
    pub network: bool,
    pub workspace_access: WorkspaceAccess,
}

#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceAccess {
    #[default]
    None,
    ReadOnly,
    ReadWrite,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TriggerSpec {
    pub id: String,
    pub on: TriggerSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tz: Option<String>,
    #[serde(default, with = "misfire", skip_serializing_if = "Option::is_none")]
    pub misfire: Option<MisfirePolicy>,
    #[serde(default)]
    pub overlap: TriggerOverlap,
    pub proc: TriggerProc,
    #[serde(
        default,
        deserialize_with = "strict_proc_instance",
        skip_serializing_if = "Option::is_none"
    )]
    pub target: Option<ProcInstance>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionId>,
}

fn strict_proc_instance<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ProcInstance>, D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Exact {
        proc_id: ProcId,
        instance_gen: u64,
    }
    Ok(Option::<Exact>::deserialize(deserializer)?.map(
        |Exact {
             proc_id,
             instance_gen,
         }| ProcInstance {
            proc_id,
            instance_gen,
        },
    ))
}

impl TriggerSpec {
    pub fn validate(&self) -> Result<(), ValidationError> {
        if !valid_identifier(&self.id)
            || self
                .tz
                .as_ref()
                .is_some_and(|tz| !matches!(self.on, TriggerSource::Cron(_)) || !valid_text(tz, 80))
            || self.target.is_some()
                && !matches!(
                    self.on,
                    TriggerSource::ProcDone | TriggerSource::ProcBlocked
                )
            || matches!(
                self.misfire,
                Some(MisfirePolicy::CoalesceOnce { max_age_ms: 0 })
            )
        {
            return Err(ValidationError::Trigger);
        }
        self.proc.validate()?;
        match &self.on {
            TriggerSource::Interval { every_ms } if *every_ms < MIN_AGENT_INTERVAL_MS => {
                Err(ValidationError::Trigger)
            }
            TriggerSource::Once { at_ms } if timestamp(*at_ms).is_none() => {
                Err(ValidationError::Trigger)
            }
            TriggerSource::Webhook { signer }
                if !signer.verifying_key().is_ok_and(|key| !key.is_weak()) =>
            {
                Err(ValidationError::Trigger)
            }
            TriggerSource::Cron(cron) if !valid_text(cron, 128) => Err(ValidationError::Trigger),
            _ => {
                if let Some(trigger) = self.core_trigger() {
                    trigger.first_due(0).map_err(|_| ValidationError::Trigger)?;
                }
                Ok(())
            }
        }
    }

    /// Translate sources already representable by core schedules. Filterless
    /// Proc events and Session idle are matched by the trigger consumer.
    pub fn core_trigger(&self) -> Option<Trigger> {
        Some(match &self.on {
            TriggerSource::Cron(cron) => Trigger::Calendar {
                cron: cron.clone(),
                timezone: self.tz.clone().unwrap_or_else(|| "UTC".into()),
            },
            TriggerSource::Interval { every_ms } => Trigger::Interval {
                every_ms: *every_ms,
            },
            TriggerSource::Once { at_ms } => Trigger::Once { at_ms: *at_ms },
            TriggerSource::ProcDone => Trigger::Event(ScheduleEvent::ProcDone {
                target: self.target?,
            }),
            TriggerSource::ProcBlocked => Trigger::Event(ScheduleEvent::ProcBlocked {
                target: self.target?,
            }),
            TriggerSource::SessionIdle => return None,
            TriggerSource::Webhook { signer } => {
                Trigger::Event(ScheduleEvent::Webhook { signer: *signer })
            }
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerOverlap {
    #[default]
    SkipIfRunning,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TriggerProc {
    Command {
        program: String,
        #[serde(default)]
        args: Vec<String>,
    },
    Agent {
        profile: String,
        prompt: String,
    },
}

impl TriggerProc {
    fn validate(&self) -> Result<(), ValidationError> {
        let valid = match self {
            Self::Command { program, args } => valid_command(program) && valid_args(args),
            Self::Agent { profile, prompt } => {
                valid_text(profile, 64)
                    && !prompt.trim().is_empty()
                    && prompt.len() <= 16 * 1024
                    && !prompt.contains('\0')
            }
        };
        if valid {
            Ok(())
        } else {
            Err(ValidationError::Trigger)
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize)]
#[serde(try_from = "String")]
pub enum TriggerSource {
    Cron(String),
    Interval { every_ms: u64 },
    Once { at_ms: u64 },
    ProcDone,
    ProcBlocked,
    SessionIdle,
    Webhook { signer: HostId },
}

impl TryFrom<String> for TriggerSource {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.as_str() {
            "proc.done" => Ok(Self::ProcDone),
            "proc.blocked" => Ok(Self::ProcBlocked),
            "session.idle" => Ok(Self::SessionIdle),
            _ => {
                let (kind, value) = value.split_once(':').ok_or(ValidationError::Trigger)?;
                match kind {
                    "cron" if valid_text(value, 128) => Ok(Self::Cron(value.into())),
                    "interval" => Ok(Self::Interval {
                        every_ms: interval(value)?,
                    }),
                    "once" => Ok(Self::Once {
                        at_ms: once(value)?,
                    }),
                    "webhook"
                        if value.len() == 64
                            && value
                                .bytes()
                                .all(|ch| matches!(ch, b'0'..=b'9' | b'a'..=b'f')) =>
                    {
                        Ok(Self::Webhook {
                            signer: value.parse().map_err(|_| ValidationError::Trigger)?,
                        })
                    }
                    _ => Err(ValidationError::Trigger),
                }
            }
        }
    }
}

impl Serialize for TriggerSource {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Cron(cron) => serializer.collect_str(&format_args!("cron:{cron}")),
            Self::Interval { every_ms } => {
                serializer.collect_str(&format_args!("interval:{every_ms}ms"))
            }
            Self::Once { at_ms } => {
                let time = timestamp(*at_ms)
                    .ok_or_else(|| serde::ser::Error::custom("invalid trigger time"))?;
                serializer.collect_str(&format_args!("once:{time}"))
            }
            Self::ProcDone => serializer.serialize_str("proc.done"),
            Self::ProcBlocked => serializer.serialize_str("proc.blocked"),
            Self::SessionIdle => serializer.serialize_str("session.idle"),
            Self::Webhook { signer } => serializer.collect_str(&format_args!("webhook:{signer}")),
        }
    }
}

fn timestamp(ms: u64) -> Option<jiff::Timestamp> {
    jiff::Timestamp::from_millisecond(i64::try_from(ms).ok()?).ok()
}

fn once(value: &str) -> Result<u64, ValidationError> {
    let bytes = value.as_bytes();
    if bytes.len() < 20
        || bytes[..4].iter().any(|ch| !ch.is_ascii_digit())
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't')
        || bytes[13] != b':'
        || bytes[16] != b':'
        || !matches!(bytes[17], b'0'..=b'5')
    {
        return Err(ValidationError::Trigger);
    }
    let end = if matches!(bytes.last(), Some(b'Z' | b'z')) {
        bytes.len() - 1
    } else {
        let zone = &bytes[bytes.len() - 6..];
        if !matches!(zone[0], b'+' | b'-') || zone[3] != b':' {
            return Err(ValidationError::Trigger);
        }
        bytes.len() - 6
    };
    if end != 19
        && (end < 21 || bytes[19] != b'.' || !bytes[20..end].iter().all(u8::is_ascii_digit))
    {
        return Err(ValidationError::Trigger);
    }
    let value = value
        .parse::<jiff::Timestamp>()
        .map_err(|_| ValidationError::Trigger)?;
    if value.as_second() < 0 || value.subsec_nanosecond() % 1_000_000 != 0 {
        return Err(ValidationError::Trigger);
    }
    u64::try_from(value.as_millisecond()).map_err(|_| ValidationError::Trigger)
}

fn interval(value: &str) -> Result<u64, ValidationError> {
    let split = value.bytes().take_while(u8::is_ascii_digit).count();
    let (count, unit) = value.split_at(split);
    let multiplier = match unit {
        "ms" => 1,
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return Err(ValidationError::Trigger),
    };
    count
        .parse::<u64>()
        .ok()
        .and_then(|count| count.checked_mul(multiplier))
        .filter(|&total| total >= MIN_AGENT_INTERVAL_MS)
        .ok_or(ValidationError::Trigger)
}

mod misfire {
    use super::*;
    use serde::{Deserializer, Serializer};

    #[derive(Clone, Copy, Deserialize, Serialize)]
    #[serde(rename_all = "snake_case", deny_unknown_fields)]
    enum ConfigMisfire {
        Skip,
        CoalesceOnce { max_age_ms: u64 },
        FireImmediately,
    }

    pub fn serialize<S: Serializer>(
        policy: &Option<MisfirePolicy>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        policy
            .map(|policy| match policy {
                MisfirePolicy::Skip => ConfigMisfire::Skip,
                MisfirePolicy::CoalesceOnce { max_age_ms } => {
                    ConfigMisfire::CoalesceOnce { max_age_ms }
                }
                MisfirePolicy::FireImmediately => ConfigMisfire::FireImmediately,
            })
            .serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<MisfirePolicy>, D::Error> {
        Ok(
            Option::<ConfigMisfire>::deserialize(deserializer)?.map(|policy| match policy {
                ConfigMisfire::Skip => MisfirePolicy::Skip,
                ConfigMisfire::CoalesceOnce { max_age_ms } => {
                    MisfirePolicy::CoalesceOnce { max_age_ms }
                }
                ConfigMisfire::FireImmediately => MisfirePolicy::FireImmediately,
            }),
        )
    }
}

fn valid_text(value: &str, max_bytes: usize) -> bool {
    !value.trim().is_empty() && value.len() <= max_bytes && !value.chars().any(char::is_control)
}

fn valid_command(value: &str) -> bool {
    valid_text(value, MAX_ARG_BYTES)
}

fn valid_args(args: &[String]) -> bool {
    args.len() <= MAX_ARGS
        && args
            .iter()
            .all(|arg| arg.len() <= MAX_ARG_BYTES && !arg.contains('\0'))
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Shortcut {
    pub chord: KeyChord,
    #[serde(deserialize_with = "required_tool")]
    pub tool: Option<ToolId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Value>,
}

fn required_tool<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ToolId>, D::Error> {
    Option::deserialize(deserializer)
}

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct KeyChord(String);

impl KeyChord {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn is_prefix_of(&self, other: &Self) -> bool {
        other
            .0
            .strip_prefix(&self.0)
            .is_some_and(|suffix| suffix.starts_with('>'))
    }
}

impl FromStr for KeyChord {
    type Err = ValidationError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.len() > MAX_CHORD_BYTES || !value.is_ascii() {
            return Err(ValidationError::Chord);
        }
        let value = value.to_ascii_lowercase();
        let mut canonical = String::with_capacity(value.len());
        let modifier_order = ["ctrl", "alt", "shift", "meta"];
        for (index, segment) in value.split('>').enumerate() {
            if index == MAX_CHORD_SEGMENTS {
                return Err(ValidationError::Chord);
            }
            let mut tokens = segment.rsplit('+');
            let key = tokens.next().ok_or(ValidationError::Chord)?;
            if !valid_key(key) {
                return Err(ValidationError::Chord);
            }
            let mut modifiers = [false; 4];
            for token in tokens {
                let modifier = modifier_order
                    .iter()
                    .position(|&name| name == token)
                    .ok_or(ValidationError::Chord)?;
                if std::mem::replace(&mut modifiers[modifier], true) {
                    return Err(ValidationError::Chord);
                }
            }
            if index != 0 {
                canonical.push('>');
            }
            for (name, present) in modifier_order.into_iter().zip(modifiers) {
                if present {
                    canonical.push_str(name);
                    canonical.push('+');
                }
            }
            canonical.push_str(key);
        }
        Ok(Self(canonical))
    }
}

fn valid_key(key: &str) -> bool {
    matches!(key.as_bytes(), [b'a'..=b'z' | b'0'..=b'9'])
        || matches!(
            key,
            "space"
                | "enter"
                | "escape"
                | "tab"
                | "backspace"
                | "delete"
                | "insert"
                | "home"
                | "end"
                | "pageup"
                | "pagedown"
                | "up"
                | "down"
                | "left"
                | "right"
        )
        || key.strip_prefix('f').is_some_and(|suffix| {
            !suffix.starts_with(['0', '+'])
                && suffix.parse::<u8>().is_ok_and(|n| (1..=24).contains(&n))
        })
}

impl TryFrom<String> for KeyChord {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<KeyChord> for String {
    fn from(value: KeyChord) -> Self {
        value.0
    }
}

pub fn validate_shortcuts(shortcuts: &[Shortcut]) -> Result<(), ValidationError> {
    if shortcuts.len() > MAX_SHORTCUTS {
        return Err(ValidationError::Limit);
    }
    let mut seen = BTreeSet::new();
    for shortcut in shortcuts {
        if !seen.insert(&shortcut.chord) {
            return Err(ValidationError::DuplicateChord);
        }
        if shortcut.tool.is_none() && shortcut.args.is_some() {
            return Err(ValidationError::ShortcutArguments);
        }
    }
    let bound = || {
        shortcuts
            .iter()
            .filter(|item| item.tool.is_some())
            .map(|item| &item.chord)
    };
    for chord in bound() {
        if bound().any(|other| chord.is_prefix_of(other)) {
            return Err(ValidationError::ChordPrefix);
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyRules {
    #[serde(default, with = "access_mode", skip_serializing_if = "Option::is_none")]
    pub max_access_mode: Option<AccessMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_children: Option<u16>,
    #[serde(default)]
    pub deny_tools: Vec<ToolRule>,
    #[serde(default)]
    pub require_approval: Vec<ToolRule>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum PolicyWidening {
    #[error("workspace policy raises the access mode ceiling")]
    AccessMode,
    #[error("workspace policy raises the concurrent child ceiling")]
    ConcurrentChildren,
    #[error("combined policy exceeds its rule limit")]
    Limit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PolicyDecision {
    Allow,
    RequireApproval,
    Deny,
}

impl PolicyRules {
    pub fn validate(&self) -> Result<(), ValidationError> {
        if self.deny_tools.len() > MAX_POLICY_RULES
            || self.require_approval.len() > MAX_POLICY_RULES
        {
            return Err(ValidationError::Limit);
        }
        Ok(())
    }

    /// Apply a workspace overlay. Omitted ceilings inherit and rules only accumulate.
    pub fn restrict(&self, overlay: &Self) -> Result<Self, PolicyWidening> {
        let max_access_mode = restrict_cap(self.max_access_mode, overlay.max_access_mode)
            .ok_or(PolicyWidening::AccessMode)?;
        let max_concurrent_children = restrict_cap(
            self.max_concurrent_children,
            overlay.max_concurrent_children,
        )
        .ok_or(PolicyWidening::ConcurrentChildren)?;
        let policy = Self {
            max_access_mode,
            max_concurrent_children,
            deny_tools: union_rules(&self.deny_tools, &overlay.deny_tools),
            require_approval: union_rules(&self.require_approval, &overlay.require_approval),
        };
        policy.validate().map_err(|_| PolicyWidening::Limit)?;
        Ok(policy)
    }

    pub fn cap_access_mode(&self, mode: AccessMode) -> AccessMode {
        self.max_access_mode.map_or(mode, |max| max.min(mode))
    }

    pub fn cap_concurrent_children(&self, limit: u16) -> u16 {
        self.max_concurrent_children
            .map_or(limit, |max| max.min(limit))
    }

    /// Evaluate against all path arguments supplied by the caller's trusted tool adapter.
    /// Malformed paths are treated as matches for rules scoped to an argument path.
    pub fn decision(&self, tool: &ToolId, paths: &[&str]) -> PolicyDecision {
        if self.deny_tools.iter().any(|rule| rule.matches(tool, paths)) {
            PolicyDecision::Deny
        } else if self
            .require_approval
            .iter()
            .any(|rule| rule.matches(tool, paths))
        {
            PolicyDecision::RequireApproval
        } else {
            PolicyDecision::Allow
        }
    }
}

fn restrict_cap<T: Copy + Ord>(base: Option<T>, overlay: Option<T>) -> Option<Option<T>> {
    if matches!((base, overlay), (Some(old), Some(new)) if new > old) {
        return None;
    }
    Some(overlay.or(base))
}

fn union_rules(base: &[ToolRule], overlay: &[ToolRule]) -> Vec<ToolRule> {
    let mut seen = BTreeSet::new();
    base.iter()
        .chain(overlay)
        .filter(|rule| seen.insert(*rule))
        .cloned()
        .collect()
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ToolRule {
    pub tool: ToolPattern,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_glob: Option<PathGlob>,
}

impl ToolRule {
    pub fn matches(&self, tool: &ToolId, paths: &[&str]) -> bool {
        self.tool.matches(tool)
            && self.path_glob.as_ref().is_none_or(|glob| {
                paths
                    .iter()
                    .any(|path| !valid_path(path) || glob.matches(path))
            })
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct ToolPattern(String);

impl ToolPattern {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn matches(&self, tool: &ToolId) -> bool {
        match_wildcards(&self.0, tool.as_str(), false)
    }
}

impl FromStr for ToolPattern {
    type Err = ValidationError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let valid = if value.contains('*') {
            value.len() <= MAX_TOOL_ID_BYTES
                && value.split('.').all(|part| {
                    !part.is_empty()
                        && part.len() <= 64
                        && matches!(part.as_bytes()[0], b'a'..=b'z' | b'*')
                        && part
                            .bytes()
                            .all(|ch| matches!(ch, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-' | b'*'))
                })
        } else {
            value.parse::<ToolId>().is_ok()
        };
        if valid {
            Ok(Self(value.to_owned()))
        } else {
            Err(ValidationError::ToolPattern)
        }
    }
}

impl TryFrom<String> for ToolPattern {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<ToolPattern> for String {
    fn from(value: ToolPattern) -> Self {
        value.0
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct PathGlob(String);

impl PathGlob {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Match a complete path. `*` and `?` stay in a component, and `**` spans components.
    /// Pass trusted resolved and workspace-relative paths when both are meaningful.
    pub fn matches(&self, path: &str) -> bool {
        valid_path(path)
            && (self.matches_components(path, false)
                || path.contains('\\') && self.matches_components(path, true))
    }

    fn matches_components(&self, path: &str, split_backslashes: bool) -> bool {
        let separator = |ch| ch == '/' || split_backslashes && ch == '\\';
        let absolute = path.starts_with(separator);
        let pattern = if let Some(pattern) = self.0.strip_prefix('/') {
            if !absolute {
                return false;
            }
            pattern
        } else {
            self.as_str()
        };
        let mut parts = Vec::new();
        for part in path.split(separator) {
            match part {
                "" | "." => {}
                ".." if parts.last().is_some_and(|&prior| prior != "..") => {
                    parts.pop();
                }
                ".." if absolute => {}
                _ => parts.push(part),
            }
        }
        let mut reachable = vec![false; parts.len() + 1];
        reachable[0] = true;
        for component in pattern.split('/') {
            if component == "**" {
                for index in 1..reachable.len() {
                    reachable[index] |= reachable[index - 1];
                }
            } else {
                for (index, part) in parts.iter().enumerate().rev() {
                    reachable[index + 1] =
                        reachable[index] && match_wildcards(component, part, true);
                }
                reachable[0] = false;
            }
        }
        reachable[parts.len()]
    }
}

fn valid_path(path: &str) -> bool {
    !path.is_empty() && path.len() <= MAX_PATH_BYTES && !path.contains('\0')
}

impl FromStr for PathGlob {
    type Err = ValidationError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let components = value.strip_prefix('/').unwrap_or(value);
        if !valid_text(value, MAX_GLOB_BYTES)
            || value.contains('\\')
            || components
                .split('/')
                .any(|part| matches!(part, "" | "." | "..") || part != "**" && part.contains("**"))
        {
            return Err(ValidationError::PathGlob);
        }
        Ok(Self(value.to_owned()))
    }
}

impl TryFrom<String> for PathGlob {
    type Error = ValidationError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<PathGlob> for String {
    fn from(value: PathGlob) -> Self {
        value.0
    }
}

/// Greedy wildcard matching with at most one retry position.
fn match_wildcards(mut pattern: &str, mut input: &str, question_mark: bool) -> bool {
    let mut star = None;
    while let Some(ch) = input.chars().next() {
        match pattern.chars().next() {
            Some('*') => {
                pattern = &pattern[1..];
                star = Some((pattern, input));
            }
            Some(token) if token == ch || question_mark && token == '?' => {
                pattern = &pattern[token.len_utf8()..];
                input = &input[ch.len_utf8()..];
            }
            _ => {
                let Some((next, retry)) = star else {
                    return false;
                };
                pattern = next;
                let mut characters = retry.chars();
                characters.next();
                input = characters.as_str();
                star = Some((pattern, input));
            }
        }
    }
    pattern.bytes().all(|ch| ch == b'*')
}

mod access_mode {
    use super::*;
    use serde::{Deserializer, Serializer};

    #[derive(Clone, Copy, Deserialize, Serialize)]
    #[serde(rename_all = "snake_case")]
    enum ConfigAccessMode {
        ReadOnly,
        Ask,
        Auto,
        Full,
    }

    pub fn serialize<S: Serializer>(
        mode: &Option<AccessMode>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        mode.map(|mode| match mode {
            AccessMode::ReadOnly => ConfigAccessMode::ReadOnly,
            AccessMode::Ask => ConfigAccessMode::Ask,
            AccessMode::Auto => ConfigAccessMode::Auto,
            AccessMode::Full => ConfigAccessMode::Full,
        })
        .serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<AccessMode>, D::Error> {
        Ok(
            Option::<ConfigAccessMode>::deserialize(deserializer)?.map(|mode| match mode {
                ConfigAccessMode::ReadOnly => AccessMode::ReadOnly,
                ConfigAccessMode::Ask => AccessMode::Ask,
                ConfigAccessMode::Auto => AccessMode::Auto,
                ConfigAccessMode::Full => AccessMode::Full,
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jsonc::parse_jsonc;

    #[test]
    fn schedule_sources_keep_core_timer_and_event_identity() {
        let config = parse_jsonc(r#"{
            "version":1,
            "triggers":[
                {"id":"morning-check","on":"cron:0 9 * * 1-5","tz":"Asia/Shanghai",
                 "proc":{"kind":"command","program":"cargo","args":["check"]}},
                {"id":"cadence","on":"interval:1m","proc":{"kind":"agent","profile":"helper","prompt":"Check status"}},
                {"id":"once","on":"once:1970-01-01T08:00:00.125+08:00","proc":{"kind":"command","program":"date"}},
                {"id":"done","on":"proc.done","target":{"proc_id":"10101010101010101010101010101010","instance_gen":7},
                 "misfire":{"coalesce_once":{"max_age_ms":1000}},"proc":{"kind":"command","program":"date"}},
                {"id":"idle","on":"session.idle","proc":{"kind":"command","program":"date"}}
            ]
        }"#).unwrap();
        let [cron, interval, once, done, idle] = config.triggers.as_slice() else {
            panic!("expected five sources");
        };
        assert_eq!(
            cron.core_trigger().unwrap().first_due(0).unwrap(),
            Some(3_600_000)
        );
        assert_eq!(
            interval.core_trigger(),
            Some(Trigger::Interval { every_ms: 60_000 })
        );
        assert_eq!(once.core_trigger(), Some(Trigger::Once { at_ms: 125 }));
        assert_eq!(
            done.core_trigger(),
            Some(Trigger::Event(ScheduleEvent::ProcDone {
                target: ProcInstance {
                    proc_id: ProcId([0x10; 16]),
                    instance_gen: 7
                },
            }))
        );
        assert_eq!(
            done.misfire,
            Some(MisfirePolicy::CoalesceOnce { max_age_ms: 1000 })
        );
        assert_eq!(idle.core_trigger(), None);
        let encoded = serde_json::to_vec(&config).unwrap();
        assert_eq!(parse_jsonc(encoded), Ok(config));
    }

    #[test]
    fn schedule_validation_checks_cadence_calendar_precision_and_exact_targets() {
        for source in [
            r#""on":"interval:59999ms""#,
            r#""on":"interval:9999999999999999999999999999d""#,
            r#""on":"cron:* * * * *","tz":"No/Such_Zone""#,
            r#""on":"cron:0 0 * * * *""#,
            r#""on":"once:1970-01-01T00:00:00.0001Z""#,
            r#""on":"once:2027-01-01 08:00:00Z""#,
            r#""on":"proc.blocked","tz":"UTC""#,
            r#""on":"proc.done","target":{"proc_id":"10101010101010101010101010101010","instance_gen":1,"other":1}"#,
        ] {
            let raw = format!(
                r#"{{"version":1,"triggers":[{{"id":"t",{source},"proc":{{"kind":"command","program":"date"}}}}]}}"#
            );
            assert!(parse_jsonc(raw).is_err(), "{source}");
        }
    }

    #[test]
    fn shortcut_chords_are_canonical_and_prefix_safe() {
        let config = parse_jsonc(
            r#"{"version":1,"shortcuts":[
            {"chord":"Shift+CTRL+space","tool":null},
            {"chord":"ctrl+shift+space>g>F24","tool":"proc.list","args":{"limit":5}}
        ]}"#,
        )
        .unwrap();
        assert_eq!(config.shortcuts[0].chord.as_str(), "ctrl+shift+space");
        assert_eq!(config.shortcuts[1].chord.as_str(), "ctrl+shift+space>g>f24");
        let mut shortcuts = config.shortcuts;
        shortcuts[0].tool = Some("proc.list".parse().unwrap());
        assert_eq!(
            validate_shortcuts(&shortcuts),
            Err(ValidationError::ChordPrefix)
        );
        shortcuts[0].chord = shortcuts[1].chord.clone();
        assert_eq!(
            validate_shortcuts(&shortcuts),
            Err(ValidationError::DuplicateChord)
        );
        for invalid in [
            "ctrl++a",
            "ctrl+CTRL+a",
            "ctrl+z>a>b>c",
            "ctrl+f25",
            "ctrl+f01",
            "ctrl+F+1",
            ">a",
        ] {
            assert_eq!(invalid.parse::<KeyChord>(), Err(ValidationError::Chord));
        }
        assert!(parse_jsonc(r#"{"version":1,"shortcuts":[{"chord":"a"}]}"#).is_err());
    }

    #[test]
    fn workspace_policy_is_monotone_and_deny_precedes_approval() {
        let policy = |raw| serde_json::from_str::<PolicyRules>(raw).unwrap();
        let base = policy(
            r#"{"max_access_mode":"auto","max_concurrent_children":6,
            "deny_tools":[{"tool":"*.read","path_glob":"**/.env*"}]}"#,
        );
        assert_eq!(
            base.restrict(&policy(r#"{"max_access_mode":"full"}"#)),
            Err(PolicyWidening::AccessMode)
        );
        assert_eq!(
            base.restrict(&policy(r#"{"max_concurrent_children":7}"#)),
            Err(PolicyWidening::ConcurrentChildren)
        );
        let rules = base
            .restrict(&policy(
                r#"{"max_access_mode":"ask","max_concurrent_children":0,
            "deny_tools":[{"tool":"*.read","path_glob":"**/.env*"}],
            "require_approval":[{"tool":"mcp.github.read"}]}"#,
            ))
            .unwrap();
        let tool = "mcp.github.read".parse().unwrap();
        assert_eq!(rules.deny_tools.len(), 1);
        assert_eq!(rules.cap_access_mode(AccessMode::Full), AccessMode::Ask);
        assert_eq!(
            rules.cap_access_mode(AccessMode::ReadOnly),
            AccessMode::ReadOnly
        );
        assert_eq!(rules.cap_concurrent_children(4), 0);
        assert_eq!(rules.decision(&tool, &[".env"]), PolicyDecision::Deny);
        assert_eq!(
            rules.decision(&tool, &[".env\\literal"]),
            PolicyDecision::Deny
        );
        assert_eq!(rules.decision(&tool, &["\0"]), PolicyDecision::Deny);
        assert_eq!(
            rules.decision(&tool, &["path/../repo/.env.local"]),
            PolicyDecision::Deny
        );
        assert_eq!(
            rules.decision(&tool, &["nested\\.env.local"]),
            PolicyDecision::Deny
        );
        assert_eq!(
            rules.decision(&tool, &["README.md"]),
            PolicyDecision::RequireApproval
        );
        assert_eq!(
            rules.decision(&"proc.read".parse().unwrap(), &["README.md"]),
            PolicyDecision::Allow
        );
        assert_eq!(
            rules.decision(&"proc.read".parse().unwrap(), &["/repo/.env"]),
            PolicyDecision::Deny
        );
        assert_eq!(
            rules.decision(&"proc.reader".parse().unwrap(), &[".env"]),
            PolicyDecision::Allow
        );
    }

    #[test]
    fn path_globs_span_components_only_with_globstar() {
        let single: PathGlob = "src/*/test?.rs".parse().unwrap();
        assert!(single.matches("src/core/test2.rs"));
        assert!(!single.matches("src/test2.rs"));
        assert!(!single.matches("src/a/core/test2.rs"));
        let nested: PathGlob = "src/**/test?.rs".parse().unwrap();
        assert!(nested.matches("src/test2.rs"));
        assert!(nested.matches("src/test文.rs"));
        assert!(nested.matches("src/a/core/test2.rs"));
        assert!(!nested.matches("src/a/core/test22.rs"));
        assert!(!nested.matches("src/a/core/test2.rs/sibling"));
        assert!("/src/**".parse::<PathGlob>().unwrap().matches("/src/a"));
        assert!(!"/src/**".parse::<PathGlob>().unwrap().matches("src/a"));
        assert!("src/../**".parse::<PathGlob>().is_err());
    }

    #[test]
    fn schema_metadata_and_limits_match_the_types() {
        let schema: Value = serde_json::from_str(JSON_SCHEMA).unwrap();
        assert_eq!(schema["additionalProperties"], false);
        assert_eq!(schema["required"], serde_json::json!(["version"]));
        let properties = schema["properties"].as_object().unwrap();
        assert_eq!(properties.len(), 6);
        assert_eq!(properties["version"]["const"], CONFIG_VERSION);
        assert_eq!(properties["mcp"]["maxProperties"], MAX_MCP_SERVERS);
        assert_eq!(properties["triggers"]["maxItems"], MAX_TRIGGERS);
        assert_eq!(properties["shortcuts"]["maxItems"], MAX_SHORTCUTS);
    }
}
