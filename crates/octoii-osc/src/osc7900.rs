//! RFC-0001 §2: `OSC 7900` Program Semantics Protocol (`badge`, `region`, `prompt`).

use serde::{Deserialize, Serialize};

use crate::{
    decode_b64url_bytes, decode_b64url_utf8, encode_b64url, is_valid_ascii_id, parse_rfc_pairs,
    unwrap_osc_frame, wrap_osc_frame, OscError, MAX_OSC_FRAME_BYTES,
};

pub const MAX_ACTIVE_BADGES: usize = 8;
pub const MAX_REGION_DEPTH: usize = 8;
pub const MAX_PROMPT_ITEMS: usize = 6;
pub const MAX_PROMPT_SEND_BYTES: usize = 64;
pub const MAX_PROMPT_SUBMIT_BYTES: usize = 4;

/// Parsed `OSC 7900` frame payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Osc7900Frame {
    Badge(BadgePayload),
    Region(RegionPayload),
    Prompt(PromptPayload),
    /// Forward-compatible variant for unknown `t=` values (silently ignored per RFC-0001).
    Unknown { kind: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BadgeOp {
    #[default]
    Set,
    Del,
    Clear,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BadgeScope {
    #[default]
    Cmd,
    Shell,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BadgeTone {
    #[default]
    Neutral,
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BadgePayload {
    pub op: BadgeOp,
    /// Badge identifier (`k` or `id`; empty only when clearing all badges).
    pub id: String,
    pub scope: BadgeScope,
    pub tone: BadgeTone,
    /// Optional value decoded from `v=` (Base64url UTF-8).
    pub value: Option<String>,
    /// Optional label decoded from `label=` (Base64url UTF-8).
    pub label: Option<String>,
}

impl BadgePayload {
    /// Returns the human-readable badge text (`label` if set, otherwise `value`).
    pub fn display_text(&self) -> Option<&str> {
        self.label.as_deref().or(self.value.as_deref())
    }
}

/// Bounded active badge state tracker (max 8 active badges, evicting oldest).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BadgeTracker {
    badges: Vec<BadgePayload>,
}

impl BadgeTracker {
    pub fn new() -> Self {
        Self { badges: Vec::new() }
    }

    pub fn badges(&self) -> &[BadgePayload] {
        &self.badges
    }

    pub fn apply(&mut self, payload: BadgePayload) {
        match payload.op {
            BadgeOp::Set => {
                if let Some(pos) = self.badges.iter().position(|b| b.id == payload.id) {
                    self.badges[pos] = payload;
                } else {
                    if self.badges.len() >= MAX_ACTIVE_BADGES {
                        self.badges.remove(0);
                    }
                    self.badges.push(payload);
                }
            }
            BadgeOp::Del => {
                self.badges.retain(|b| b.id != payload.id);
            }
            BadgeOp::Clear => {
                if payload.id.is_empty() {
                    self.badges.retain(|b| b.scope != payload.scope);
                } else {
                    self.badges.retain(|b| b.id != payload.id);
                }
            }
        }
    }

    /// Clears all `scope=cmd` badges (called on `OSC 133;A`, `OSC 133;D`, or process exit).
    pub fn clear_command_scoped(&mut self) {
        self.badges.retain(|b| b.scope != BadgeScope::Cmd);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegionOp {
    Start,
    End,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegionKind {
    Turn,
    Tool,
    Diff,
    Log,
    Code,
    Note,
    Test,
    Build,
    Sql,
    Other(String),
}

impl RegionKind {
    pub fn parse(raw: &str) -> Result<Self, OscError> {
        if !is_valid_ascii_id(raw) {
            return Err(OscError::InvalidField {
                field: "kind",
                reason: "must be non-empty ASCII identifier",
            });
        }
        Ok(match raw {
            "turn" => Self::Turn,
            "tool" => Self::Tool,
            "diff" => Self::Diff,
            "log" => Self::Log,
            "code" => Self::Code,
            "note" => Self::Note,
            "test" => Self::Test,
            "build" => Self::Build,
            "sql" => Self::Sql,
            other => Self::Other(other.to_string()),
        })
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::Turn => "turn",
            Self::Tool => "tool",
            Self::Diff => "diff",
            Self::Log => "log",
            Self::Code => "code",
            Self::Note => "note",
            Self::Test => "test",
            Self::Build => "build",
            Self::Sql => "sql",
            Self::Other(s) => s.as_str(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegionStatus {
    Ok,
    Err,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegionPayload {
    pub op: RegionOp,
    pub id: String,
    pub kind: Option<RegionKind>,
    pub title: Option<String>,
    pub status: Option<RegionStatus>,
    pub reference: Option<String>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackedRegion {
    pub id: String,
    pub kind: Option<RegionKind>,
    pub title: Option<String>,
    pub reference: Option<String>,
    pub truncated: bool,
}

/// Nesting tracker for `OSC 7900 t=region` enforcing max depth 8 and truncation tracking.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegionTracker {
    stack: Vec<TrackedRegion>,
}

impl RegionTracker {
    pub fn new() -> Self {
        Self { stack: Vec::new() }
    }

    pub fn depth(&self) -> usize {
        self.stack.len()
    }

    pub fn stack(&self) -> &[TrackedRegion] {
        &self.stack
    }

    /// Applies a region start/end frame. Returns closed region(s) when `op=end` matches.
    pub fn apply(&mut self, payload: &RegionPayload) -> Result<Vec<TrackedRegion>, OscError> {
        match payload.op {
            RegionOp::Start => {
                if self.stack.len() >= MAX_REGION_DEPTH {
                    return Err(OscError::RegionDepthExceeded(MAX_REGION_DEPTH));
                }
                self.stack.push(TrackedRegion {
                    id: payload.id.clone(),
                    kind: payload.kind.clone(),
                    title: payload.title.clone(),
                    reference: payload.reference.clone(),
                    truncated: payload.truncated,
                });
                Ok(Vec::new())
            }
            RegionOp::End => {
                let Some(pos) = self.stack.iter().rposition(|r| r.id == payload.id) else {
                    return Ok(Vec::new());
                };
                let mut closed: Vec<TrackedRegion> = self.stack.drain(pos..).collect();
                if let Some(target) = closed.first_mut() {
                    if payload.truncated {
                        target.truncated = true;
                    }
                    if payload.reference.is_some() {
                        target.reference = payload.reference.clone();
                    }
                    if payload.title.is_some() {
                        target.title = payload.title.clone();
                    }
                    if payload.kind.is_some() {
                        target.kind = payload.kind.clone();
                    }
                }
                // Return innermost-first so callers see auto-closed children then target.
                closed.reverse();
                Ok(closed)
            }
        }
    }

    /// Marks all currently open regions as truncated (e.g. when scrollback ring drops lines).
    pub fn mark_scrollback_truncated(&mut self) {
        for region in &mut self.stack {
            region.truncated = true;
        }
    }

    /// Auto-closes all unclosed regions on `OSC 133;D` or process exit.
    pub fn close_all(&mut self) -> Vec<TrackedRegion> {
        let mut closed = Vec::new();
        while let Some(r) = self.stack.pop() {
            closed.push(r);
        }
        closed
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptOp {
    #[default]
    Set,
    Clear,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptInput {
    #[default]
    None,
    Text,
    Number,
    Secret,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptStyle {
    #[default]
    Default,
    Primary,
    Danger,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptMode {
    #[default]
    Send,
    Prefill,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptItem {
    pub label: String,
    pub send: Vec<u8>,
    pub style: PromptStyle,
    pub mode: PromptMode,
}

impl PromptItem {
    /// Formats raw `send` bytes into a transparent human-readable key badge (e.g. `"1↵"`, `"Esc"`, `"^C"`).
    pub fn key_display_label(&self) -> String {
        format_key_bytes(&self.send)
    }

    /// Formats the full anti-spoofing button caption (e.g. `"Allow [1↵]"`).
    pub fn button_display(&self) -> String {
        let key = self.key_display_label();
        if key.is_empty() {
            self.label.clone()
        } else {
            format!("{} [{}]", self.label, key)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptPayload {
    pub op: PromptOp,
    pub id: String,
    pub input: PromptInput,
    pub placeholder: Option<String>,
    pub submit: Vec<u8>,
    pub items: Vec<PromptItem>,
}

fn format_key_bytes(bytes: &[u8]) -> String {
    let mut out = String::new();
    for &b in bytes {
        match b {
            b'\r' | b'\n' => out.push('↵'),
            b'\t' => out.push('⇥'),
            0x1B => out.push_str("Esc"),
            0x7F => out.push('⌫'),
            0x01..=0x1A => {
                out.push('^');
                out.push((b + b'@') as char);
            }
            0x20..=0x7E => out.push(b as char),
            other => out.push_str(&format!("\\x{other:02x}")),
        }
    }
    out
}

/// Parses a complete `OSC 7900` frame (`ESC ] 7900 ; <payload> (ESC \ | BEL)`).
pub fn parse_osc7900_frame(frame: &[u8]) -> Result<Osc7900Frame, OscError> {
    let payload = unwrap_osc_frame(frame, 7900)?;
    parse_osc7900_payload(payload)
}

/// Parses an `OSC 7900` payload (the portion after `7900;` and before `ST`/`BEL`).
pub fn parse_osc7900_payload(payload: &str) -> Result<Osc7900Frame, OscError> {
    let pairs = parse_rfc_pairs(payload)?;

    let mut kind: Option<&str> = None;
    for &(k, v) in &pairs {
        if k == "t" {
            kind = Some(v);
        }
    }

    let Some(t) = kind else {
        return Err(OscError::MissingField("t"));
    };

    if t != "badge"
        && let Some(&(_, ver)) = pairs.iter().find(|&&(k, _)| k == "v")
        && ver != "1"
    {
        return Err(OscError::UnsupportedVersion(ver.to_string()));
    }

    match t {
        "badge" => parse_badge(&pairs).map(Osc7900Frame::Badge),
        "region" => parse_region(&pairs).map(Osc7900Frame::Region),
        "prompt" => parse_prompt(&pairs).map(Osc7900Frame::Prompt),
        other => {
            if !is_valid_ascii_id(other) {
                return Err(OscError::InvalidField {
                    field: "t",
                    reason: "must be valid ASCII identifier",
                });
            }
            Ok(Osc7900Frame::Unknown {
                kind: other.to_string(),
            })
        }
    }
}

fn parse_badge(pairs: &[(&str, &str)]) -> Result<BadgePayload, OscError> {
    let mut op: Option<BadgeOp> = None;
    let mut clear_flag = false;
    let mut k_val: Option<&str> = None;
    let mut id_val: Option<&str> = None;
    let mut scope = BadgeScope::Cmd;
    let mut tone = BadgeTone::Neutral;
    let mut value: Option<String> = None;
    let mut label: Option<String> = None;

    for &(key, val) in pairs {
        match key {
            "t" => {}
            "op" => {
                op = Some(match val {
                    "set" => BadgeOp::Set,
                    "del" => BadgeOp::Del,
                    "clear" => BadgeOp::Clear,
                    _ => {
                        return Err(OscError::InvalidField {
                            field: "op",
                            reason: "expected set|del|clear",
                        })
                    }
                });
            }
            "clear" => {
                if val == "1" || val == "true" {
                    clear_flag = true;
                } else if val != "0" && val != "false" {
                    return Err(OscError::InvalidField {
                        field: "clear",
                        reason: "expected 1|0|true|false",
                    });
                }
            }
            "k" => {
                if !is_valid_ascii_id(val) {
                    return Err(OscError::InvalidField {
                        field: "k",
                        reason: "must be ASCII identifier",
                    });
                }
                k_val = Some(val);
            }
            "id" => {
                if !is_valid_ascii_id(val) {
                    return Err(OscError::InvalidField {
                        field: "id",
                        reason: "must be ASCII identifier",
                    });
                }
                id_val = Some(val);
            }
            "scope" => {
                scope = match val {
                    "cmd" => BadgeScope::Cmd,
                    "shell" => BadgeScope::Shell,
                    _ => {
                        return Err(OscError::InvalidField {
                            field: "scope",
                            reason: "expected cmd|shell",
                        })
                    }
                };
            }
            "tone" | "style" => {
                tone = match val {
                    "neutral" | "default" => BadgeTone::Neutral,
                    "info" => BadgeTone::Info,
                    "warn" => BadgeTone::Warn,
                    "error" | "err" => BadgeTone::Error,
                    _ => {
                        return Err(OscError::InvalidField {
                            field: "tone",
                            reason: "expected neutral|default|info|warn|error|err",
                        })
                    }
                };
            }
            "v" => {
                value = Some(decode_b64url_utf8(val, "v")?);
            }
            "label" => {
                label = Some(decode_b64url_utf8(val, "label")?);
            }
            _ => {}
        }
    }

    let resolved_id = k_val.or(id_val).unwrap_or("");
    let resolved_op = match (op, clear_flag) {
        (Some(explicit), _) => explicit,
        (None, true) => {
            if resolved_id.is_empty() {
                BadgeOp::Clear
            } else {
                BadgeOp::Del
            }
        }
        (None, false) => BadgeOp::Set,
    };

    match resolved_op {
        BadgeOp::Set => {
            if resolved_id.is_empty() {
                return Err(OscError::MissingField("k"));
            }
            if value.is_none() && label.is_none() {
                return Err(OscError::MissingField("v"));
            }
        }
        BadgeOp::Del => {
            if resolved_id.is_empty() {
                return Err(OscError::MissingField("k"));
            }
        }
        BadgeOp::Clear => {}
    }

    Ok(BadgePayload {
        op: resolved_op,
        id: resolved_id.to_string(),
        scope,
        tone,
        value,
        label,
    })
}

fn parse_region(pairs: &[(&str, &str)]) -> Result<RegionPayload, OscError> {
    let mut op: Option<RegionOp> = None;
    let mut id: Option<String> = None;
    let mut kind: Option<RegionKind> = None;
    let mut title: Option<String> = None;
    let mut status: Option<RegionStatus> = None;
    let mut reference: Option<String> = None;
    let mut truncated = false;

    for &(key, val) in pairs {
        match key {
            "t" | "v" => {}
            "op" => {
                op = Some(match val {
                    "start" => RegionOp::Start,
                    "end" => RegionOp::End,
                    _ => {
                        return Err(OscError::InvalidField {
                            field: "op",
                            reason: "expected start|end",
                        })
                    }
                });
            }
            "id" => {
                if !is_valid_ascii_id(val) {
                    return Err(OscError::InvalidField {
                        field: "id",
                        reason: "must be ASCII identifier",
                    });
                }
                id = Some(val.to_string());
            }
            "kind" => {
                kind = Some(RegionKind::parse(val)?);
            }
            "title" => {
                title = Some(decode_b64url_utf8(val, "title")?);
            }
            "status" => {
                status = Some(match val {
                    "ok" => RegionStatus::Ok,
                    "err" => RegionStatus::Err,
                    "cancel" => RegionStatus::Cancel,
                    _ => {
                        return Err(OscError::InvalidField {
                            field: "status",
                            reason: "expected ok|err|cancel",
                        })
                    }
                });
            }
            "ref" => {
                reference = Some(decode_b64url_utf8(val, "ref")?);
            }
            "truncated" => {
                truncated = match val {
                    "1" | "true" => true,
                    "0" | "false" => false,
                    _ => {
                        return Err(OscError::InvalidField {
                            field: "truncated",
                            reason: "expected 1|0|true|false",
                        })
                    }
                };
            }
            _ => {}
        }
    }

    let op = op.ok_or(OscError::MissingField("op"))?;
    let id = id.ok_or(OscError::MissingField("id"))?;
    if op == RegionOp::Start && status.is_some() {
        return Err(OscError::InvalidField {
            field: "status",
            reason: "status is only valid when op=end",
        });
    }
    if op == RegionOp::Start && kind.is_none() {
        return Err(OscError::MissingField("kind"));
    }

    Ok(RegionPayload {
        op,
        id,
        kind,
        title,
        status,
        reference,
        truncated,
    })
}

fn parse_prompt(pairs: &[(&str, &str)]) -> Result<PromptPayload, OscError> {
    let mut op: Option<PromptOp> = None;
    let mut clear_flag = false;
    let mut id: Option<String> = None;
    let mut input = PromptInput::None;
    let mut placeholder: Option<String> = None;
    let mut submit: Option<Vec<u8>> = None;
    let mut items: Vec<PromptItem> = Vec::new();

    for &(key, val) in pairs {
        match key {
            "t" | "v" => {}
            "op" => {
                op = Some(match val {
                    "set" => PromptOp::Set,
                    "clear" => PromptOp::Clear,
                    _ => {
                        return Err(OscError::InvalidField {
                            field: "op",
                            reason: "expected set|clear",
                        })
                    }
                });
            }
            "clear" => {
                if val == "1" || val == "true" {
                    clear_flag = true;
                } else if val != "0" && val != "false" {
                    return Err(OscError::InvalidField {
                        field: "clear",
                        reason: "expected 1|0|true|false",
                    });
                }
            }
            "id" => {
                if !is_valid_ascii_id(val) {
                    return Err(OscError::InvalidField {
                        field: "id",
                        reason: "must be ASCII identifier",
                    });
                }
                id = Some(val.to_string());
            }
            "input" => {
                input = match val {
                    "none" => PromptInput::None,
                    "text" => PromptInput::Text,
                    "number" => PromptInput::Number,
                    "secret" => PromptInput::Secret,
                    _ => {
                        return Err(OscError::InvalidField {
                            field: "input",
                            reason: "expected none|text|number|secret",
                        })
                    }
                };
            }
            "ph" => {
                placeholder = Some(decode_b64url_utf8(val, "ph")?);
            }
            "submit" => {
                let bytes = decode_b64url_bytes(val, "submit")?;
                if bytes.len() > MAX_PROMPT_SUBMIT_BYTES {
                    return Err(OscError::InvalidField {
                        field: "submit",
                        reason: "exceeds 4-byte limit",
                    });
                }
                submit = Some(bytes);
            }
            "items" => {
                for raw_item in val.split(',') {
                    if items.len() >= MAX_PROMPT_ITEMS {
                        return Err(OscError::InvalidField {
                            field: "items",
                            reason: "exceeds maximum of 6 items",
                        });
                    }
                    if raw_item.is_empty() {
                        return Err(OscError::InvalidField {
                            field: "items",
                            reason: "empty prompt item",
                        });
                    }
                    let parts: Vec<&str> = raw_item.split(';').collect();
                    if parts.len() < 2 || parts.len() > 4 {
                        return Err(OscError::InvalidField {
                            field: "items",
                            reason: "expected <label_b64>;<send_b64>[;<style>[;<mode>]]",
                        });
                    }
                    let label = decode_b64url_utf8(parts[0], "items.label")?;
                    if label.is_empty() {
                        return Err(OscError::InvalidField {
                            field: "items",
                            reason: "item label cannot be empty",
                        });
                    }
                    let send = decode_b64url_bytes(parts[1], "items.send")?;
                    if send.len() > MAX_PROMPT_SEND_BYTES {
                        return Err(OscError::InvalidField {
                            field: "items",
                            reason: "item send exceeds 64-byte limit",
                        });
                    }
                    let style = if parts.len() >= 3 && !parts[2].is_empty() {
                        match parts[2] {
                            "default" => PromptStyle::Default,
                            "primary" => PromptStyle::Primary,
                            "danger" => PromptStyle::Danger,
                            _ => {
                                return Err(OscError::InvalidField {
                                    field: "items",
                                    reason: "item style expected default|primary|danger",
                                })
                            }
                        }
                    } else {
                        PromptStyle::Default
                    };
                    let mode = if parts.len() == 4 && !parts[3].is_empty() {
                        match parts[3] {
                            "send" => PromptMode::Send,
                            "prefill" => PromptMode::Prefill,
                            _ => {
                                return Err(OscError::InvalidField {
                                    field: "items",
                                    reason: "item mode expected send|prefill",
                                })
                            }
                        }
                    } else {
                        PromptMode::Send
                    };
                    items.push(PromptItem {
                        label,
                        send,
                        style,
                        mode,
                    });
                }
            }
            _ => {}
        }
    }

    let resolved_op = match (op, clear_flag) {
        (Some(explicit), _) => explicit,
        (None, true) => PromptOp::Clear,
        (None, false) => PromptOp::Set,
    };

    let resolved_id = match (resolved_op, id) {
        (PromptOp::Set, None) => return Err(OscError::MissingField("id")),
        (PromptOp::Clear, None) => String::new(),
        (_, Some(s)) => s,
    };

    Ok(PromptPayload {
        op: resolved_op,
        id: resolved_id,
        input,
        placeholder,
        submit: submit.unwrap_or_else(|| vec![b'\r']),
        items,
    })
}

/// Encodes an `Osc7900Frame` to its canonical RFC-0001 payload string (without `ESC ] 7900 ; ... ST`).
pub fn encode_osc7900_payload(frame: &Osc7900Frame) -> Result<String, OscError> {
    let payload = match frame {
        Osc7900Frame::Badge(b) => encode_badge(b)?,
        Osc7900Frame::Region(r) => encode_region(r)?,
        Osc7900Frame::Prompt(p) => encode_prompt(p)?,
        Osc7900Frame::Unknown { kind } => {
            if !is_valid_ascii_id(kind) {
                return Err(OscError::InvalidField {
                    field: "t",
                    reason: "must be ASCII identifier",
                });
            }
            format!("t={kind}")
        }
    };
    if payload.len() > MAX_OSC_FRAME_BYTES {
        return Err(OscError::FrameTooLarge);
    }
    Ok(payload)
}

/// Encodes an `Osc7900Frame` into a complete `ESC ] 7900 ; <payload> ESC \` sequence.
pub fn encode_osc7900_frame(frame: &Osc7900Frame) -> Result<String, OscError> {
    let payload = encode_osc7900_payload(frame)?;
    wrap_osc_frame(7900, &payload)
}

fn encode_badge(b: &BadgePayload) -> Result<String, OscError> {
    let mut parts = vec!["t=badge".to_string()];
    match b.op {
        BadgeOp::Set => {
            if !is_valid_ascii_id(&b.id) {
                return Err(OscError::InvalidField {
                    field: "k",
                    reason: "must be non-empty ASCII identifier",
                });
            }
            if b.value.is_none() && b.label.is_none() {
                return Err(OscError::MissingField("v"));
            }
            parts.push("op=set".to_string());
            parts.push(format!("k={}", b.id));
        }
        BadgeOp::Del => {
            if !is_valid_ascii_id(&b.id) {
                return Err(OscError::InvalidField {
                    field: "k",
                    reason: "must be non-empty ASCII identifier",
                });
            }
            parts.push("op=del".to_string());
            parts.push(format!("k={}", b.id));
        }
        BadgeOp::Clear => {
            parts.push("op=clear".to_string());
            if !b.id.is_empty() {
                if !is_valid_ascii_id(&b.id) {
                    return Err(OscError::InvalidField {
                        field: "k",
                        reason: "must be ASCII identifier",
                    });
                }
                parts.push(format!("k={}", b.id));
            }
        }
    }
    if let Some(val) = &b.value {
        parts.push(format!("v={}", encode_b64url(val.as_bytes())));
    }
    if let Some(lbl) = &b.label {
        parts.push(format!("label={}", encode_b64url(lbl.as_bytes())));
    }
    parts.push(format!(
        "scope={}",
        match b.scope {
            BadgeScope::Cmd => "cmd",
            BadgeScope::Shell => "shell",
        }
    ));
    if b.tone != BadgeTone::Neutral {
        parts.push(format!(
            "tone={}",
            match b.tone {
                BadgeTone::Neutral => "neutral",
                BadgeTone::Info => "info",
                BadgeTone::Warn => "warn",
                BadgeTone::Error => "error",
            }
        ));
    }
    Ok(parts.join(":"))
}

fn encode_region(r: &RegionPayload) -> Result<String, OscError> {
    if !is_valid_ascii_id(&r.id) {
        return Err(OscError::InvalidField {
            field: "id",
            reason: "must be non-empty ASCII identifier",
        });
    }
    if r.op == RegionOp::Start && r.status.is_some() {
        return Err(OscError::InvalidField {
            field: "status",
            reason: "status is only valid when op=end",
        });
    }
    if r.op == RegionOp::Start && r.kind.is_none() {
        return Err(OscError::MissingField("kind"));
    }

    let mut parts = vec![
        "t=region".to_string(),
        format!(
            "op={}",
            match r.op {
                RegionOp::Start => "start",
                RegionOp::End => "end",
            }
        ),
        format!("id={}", r.id),
    ];
    if let Some(kind) = &r.kind {
        let s = kind.as_str();
        if !is_valid_ascii_id(s) {
            return Err(OscError::InvalidField {
                field: "kind",
                reason: "must be ASCII identifier",
            });
        }
        parts.push(format!("kind={s}"));
    }
    if let Some(title) = &r.title {
        parts.push(format!("title={}", encode_b64url(title.as_bytes())));
    }
    if let Some(status) = r.status {
        parts.push(format!(
            "status={}",
            match status {
                RegionStatus::Ok => "ok",
                RegionStatus::Err => "err",
                RegionStatus::Cancel => "cancel",
            }
        ));
    }
    if let Some(reference) = &r.reference {
        parts.push(format!("ref={}", encode_b64url(reference.as_bytes())));
    }
    if r.truncated {
        parts.push("truncated=1".to_string());
    }
    Ok(parts.join(":"))
}

fn encode_prompt(p: &PromptPayload) -> Result<String, OscError> {
    if p.submit.len() > MAX_PROMPT_SUBMIT_BYTES {
        return Err(OscError::InvalidField {
            field: "submit",
            reason: "exceeds 4-byte limit",
        });
    }
    if p.items.len() > MAX_PROMPT_ITEMS {
        return Err(OscError::InvalidField {
            field: "items",
            reason: "exceeds maximum of 6 items",
        });
    }

    let mut parts = vec!["t=prompt".to_string()];
    match p.op {
        PromptOp::Set => {
            if !is_valid_ascii_id(&p.id) {
                return Err(OscError::InvalidField {
                    field: "id",
                    reason: "must be non-empty ASCII identifier",
                });
            }
            parts.push(format!("id={}", p.id));
        }
        PromptOp::Clear => {
            parts.push("op=clear".to_string());
            if !p.id.is_empty() {
                if !is_valid_ascii_id(&p.id) {
                    return Err(OscError::InvalidField {
                        field: "id",
                        reason: "must be ASCII identifier",
                    });
                }
                parts.push(format!("id={}", p.id));
            }
        }
    }
    if p.op == PromptOp::Set || p.input != PromptInput::None {
        parts.push(format!(
            "input={}",
            match p.input {
                PromptInput::None => "none",
                PromptInput::Text => "text",
                PromptInput::Number => "number",
                PromptInput::Secret => "secret",
            }
        ));
    }
    if let Some(ph) = &p.placeholder {
        parts.push(format!("ph={}", encode_b64url(ph.as_bytes())));
    }
    if !p.submit.is_empty() {
        parts.push(format!("submit={}", encode_b64url(&p.submit)));
    }
    if !p.items.is_empty() {
        let mut encoded_items = Vec::with_capacity(p.items.len());
        for item in &p.items {
            if item.label.is_empty() {
                return Err(OscError::InvalidField {
                    field: "items",
                    reason: "item label cannot be empty",
                });
            }
            if item.send.len() > MAX_PROMPT_SEND_BYTES {
                return Err(OscError::InvalidField {
                    field: "items",
                    reason: "item send exceeds 64-byte limit",
                });
            }
            let style = match item.style {
                PromptStyle::Default => "default",
                PromptStyle::Primary => "primary",
                PromptStyle::Danger => "danger",
            };
            let mode = match item.mode {
                PromptMode::Send => "send",
                PromptMode::Prefill => "prefill",
            };
            encoded_items.push(format!(
                "{};{};{};{}",
                encode_b64url(item.label.as_bytes()),
                encode_b64url(&item.send),
                style,
                mode
            ));
        }
        parts.push(format!("items={}", encoded_items.join(",")));
    }
    Ok(parts.join(":"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc0001_test_vector_1_badge() {
        let frame = b"\x1b]7900;t=badge:k=model:v=b3B1cy00:scope=cmd\x1b\\";
        let parsed = parse_osc7900_frame(frame).unwrap();
        assert_eq!(
            parsed,
            Osc7900Frame::Badge(BadgePayload {
                op: BadgeOp::Set,
                id: "model".to_string(),
                scope: BadgeScope::Cmd,
                tone: BadgeTone::Neutral,
                value: Some("opus-4".to_string()),
                label: None,
            })
        );
    }

    #[test]
    fn rfc0001_test_vector_2_region_end() {
        let frame =
            b"\x1b]7900;t=region:op=end:id=d1:kind=diff:status=ok:ref=ZmlsZTovLy9zcmMvbWFpbi5ycw\x1b\\";
        let parsed = parse_osc7900_frame(frame).unwrap();
        assert_eq!(
            parsed,
            Osc7900Frame::Region(RegionPayload {
                op: RegionOp::End,
                id: "d1".to_string(),
                kind: Some(RegionKind::Diff),
                title: None,
                status: Some(RegionStatus::Ok),
                reference: Some("file:///src/main.rs".to_string()),
                truncated: false,
            })
        );
    }

    #[test]
    fn rfc0001_test_vector_3_prompt() {
        let frame = b"\x1b]7900;t=prompt:id=p1:input=text:ph=RW50ZXIgYnJhbmNoIG5hbWU:submit=DQ:items=QWxsb3c;MQ0;primary;send,RGVueQ;Mg0;danger;send\x1b\\";
        let parsed = parse_osc7900_frame(frame).unwrap();
        let Osc7900Frame::Prompt(prompt) = parsed else {
            panic!("expected prompt");
        };
        assert_eq!(prompt.op, PromptOp::Set);
        assert_eq!(prompt.id, "p1");
        assert_eq!(prompt.input, PromptInput::Text);
        assert_eq!(prompt.placeholder.as_deref(), Some("Enter branch name"));
        assert_eq!(prompt.submit, b"\r");
        assert_eq!(prompt.items.len(), 2);
        assert_eq!(prompt.items[0].label, "Allow");
        assert_eq!(prompt.items[0].send, b"1\r");
        assert_eq!(prompt.items[0].style, PromptStyle::Primary);
        assert_eq!(prompt.items[0].mode, PromptMode::Send);
        assert_eq!(prompt.items[0].key_display_label(), "1↵");
        assert_eq!(prompt.items[0].button_display(), "Allow [1↵]");
        assert_eq!(prompt.items[1].label, "Deny");
        assert_eq!(prompt.items[1].send, b"2\r");
        assert_eq!(prompt.items[1].style, PromptStyle::Danger);
        assert_eq!(prompt.items[1].button_display(), "Deny [2↵]");
    }

    #[test]
    fn badge_roundtrip_and_prompt_fields() {
        let payloads = [
            Osc7900Frame::Badge(BadgePayload {
                op: BadgeOp::Set,
                id: "ctx".to_string(),
                scope: BadgeScope::Shell,
                tone: BadgeTone::Warn,
                value: Some("92%".to_string()),
                label: Some("上下文".to_string()),
            }),
            Osc7900Frame::Badge(BadgePayload {
                op: BadgeOp::Del,
                id: "ctx".to_string(),
                scope: BadgeScope::Cmd,
                tone: BadgeTone::Neutral,
                value: None,
                label: None,
            }),
            Osc7900Frame::Badge(BadgePayload {
                op: BadgeOp::Clear,
                id: String::new(),
                scope: BadgeScope::Cmd,
                tone: BadgeTone::Neutral,
                value: None,
                label: None,
            }),
            Osc7900Frame::Region(RegionPayload {
                op: RegionOp::Start,
                id: "r1".to_string(),
                kind: Some(RegionKind::Tool),
                title: Some("Running tests".to_string()),
                status: None,
                reference: Some("https://example.com/log".to_string()),
                truncated: true,
            }),
            Osc7900Frame::Prompt(PromptPayload {
                op: PromptOp::Set,
                id: "ask_1".to_string(),
                input: PromptInput::Secret,
                placeholder: Some("API token".to_string()),
                submit: b"\r".to_vec(),
                items: vec![PromptItem {
                    label: "Edit".to_string(),
                    send: b"git status".to_vec(),
                    style: PromptStyle::Default,
                    mode: PromptMode::Prefill,
                }],
            }),
            Osc7900Frame::Prompt(PromptPayload {
                op: PromptOp::Clear,
                id: "ask_1".to_string(),
                input: PromptInput::None,
                placeholder: None,
                submit: b"\r".to_vec(),
                items: vec![],
            }),
        ];

        for item in payloads {
            let encoded = encode_osc7900_frame(&item).unwrap();
            let decoded = parse_osc7900_frame(encoded.as_bytes()).unwrap();
            assert_eq!(decoded, item);
        }
    }

    #[test]
    fn badge_and_region_trackers_enforce_limits() {
        let mut badges = BadgeTracker::new();
        for i in 0..10 {
            badges.apply(BadgePayload {
                op: BadgeOp::Set,
                id: format!("k{i}"),
                scope: if i % 2 == 0 {
                    BadgeScope::Cmd
                } else {
                    BadgeScope::Shell
                },
                tone: BadgeTone::Info,
                value: Some(format!("v{i}")),
                label: None,
            });
        }
        assert_eq!(badges.badges().len(), 8);
        assert_eq!(badges.badges()[0].id, "k2");
        badges.clear_command_scoped();
        assert!(badges.badges().iter().all(|b| b.scope == BadgeScope::Shell));

        let mut regions = RegionTracker::new();
        for i in 0..8 {
            regions
                .apply(&RegionPayload {
                    op: RegionOp::Start,
                    id: format!("r{i}"),
                    kind: Some(RegionKind::Log),
                    title: None,
                    status: None,
                    reference: None,
                    truncated: false,
                })
                .unwrap();
        }
        let err = regions
            .apply(&RegionPayload {
                op: RegionOp::Start,
                id: "r8".to_string(),
                kind: Some(RegionKind::Code),
                title: None,
                status: None,
                reference: None,
                truncated: false,
            })
            .unwrap_err();
        assert_eq!(err, OscError::RegionDepthExceeded(8));

        regions.mark_scrollback_truncated();
        let closed = regions
            .apply(&RegionPayload {
                op: RegionOp::End,
                id: "r5".to_string(),
                kind: None,
                title: None,
                status: Some(RegionStatus::Ok),
                reference: None,
                truncated: false,
            })
            .unwrap();
        assert_eq!(closed.len(), 3);
        assert_eq!(closed[0].id, "r7");
        assert_eq!(closed[2].id, "r5");
        assert!(closed[2].truncated);
        assert_eq!(regions.depth(), 5);
    }

    #[test]
    fn rejects_malformed_and_oversized_frames_safely() {
        // Oversized > 16 KiB
        let big = format!("t=badge:k=a:v={}", "A".repeat(MAX_OSC_FRAME_BYTES));
        assert_eq!(parse_osc7900_payload(&big), Err(OscError::FrameTooLarge));

        // Bad key uppercase / length / missing '='
        assert!(parse_osc7900_payload("T=badge:k=a:v=YQ").is_err());
        assert!(parse_osc7900_payload("t=badge:aaaaaaaaaaaaaaaaa=1").is_err());
        assert!(parse_osc7900_payload("t=badge:k").is_err());
        // Duplicate keys
        assert!(parse_osc7900_payload("t=badge:k=a:k=b:v=YQ").is_err());
        // Invalid base64 / UTF-8
        assert!(parse_osc7900_payload("t=badge:k=a:v=!!!").is_err());
        assert!(parse_osc7900_payload("t=badge:k=a:v=_w").is_err()); // 0xFF invalid UTF-8
        // Too many prompt items (> 6)
        let seven_items = (0..7)
            .map(|i| format!("{};MQ", encode_b64url(format!("B{i}").as_bytes())))
            .collect::<Vec<_>>()
            .join(",");
        assert!(parse_osc7900_payload(&format!("t=prompt:id=p:items={seven_items}")).is_err());
        // Unknown t= is silently ignored
        assert_eq!(
            parse_osc7900_payload("t=future:foo=bar").unwrap(),
            Osc7900Frame::Unknown {
                kind: "future".to_string()
            }
        );
        // Padded base64url accepted tolerantly ("YQ==" = "a", "YWI=" = "ab")
        assert!(parse_osc7900_payload("t=badge:k=a:v=YQ==").is_ok());
        assert!(parse_osc7900_payload("t=badge:k=a:v=YWI=").is_ok());
    }
}
