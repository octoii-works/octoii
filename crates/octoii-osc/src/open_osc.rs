//! RFC-0000 Bucket B open terminal protocol parsers (`OSC 7577`, `7501`, `3008`, `133`/`633`, `7`, `9;9`, `0`/`2`, `9;4`, `9`/`777`/`99`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{
    compute_hmac_sha256_hex, decode_any_b64_utf8, is_valid_rfc_key, is_valid_rfc_value,
    verify_hmac_sha256_hex, wrap_osc_frame, OscError, MAX_OSC_FRAME_BYTES,
};

pub const OSC7577_HMAC_DOMAIN: &[u8] = b"osc7577-v1\x00";
pub const MAX_OSC7501_ID_BYTES: usize = 128;
pub const MAX_OSC7501_ID_DEPTH: usize = 8;

/// Verified `OSC 7577` signed program resume payload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Osc7577Payload {
    pub id: Option<String>,
    pub sandbox: Option<String>,
    pub cwd: Option<String>,
    pub cmd: Option<String>,
    pub fields: BTreeMap<String, String>,
}

/// Computes the canonical lowercase hex HMAC-SHA256 tag for `OSC 7577`.
pub fn compute_osc7577_mac(token: &[u8], prefix_before_mac: &[u8]) -> Result<String, OscError> {
    if token.is_empty() {
        return Err(OscError::MissingField("token"));
    }
    Ok(compute_hmac_sha256_hex(
        token,
        OSC7577_HMAC_DOMAIN,
        prefix_before_mac,
    ))
}

/// Parses and constant-time verifies an `OSC 7577` payload against `OSC7577_TOKEN`.
pub fn parse_osc7577_signed(payload: &str, token: &[u8]) -> Result<Osc7577Payload, OscError> {
    if payload.len() > MAX_OSC_FRAME_BYTES {
        return Err(OscError::FrameTooLarge);
    }
    if token.is_empty() {
        return Err(OscError::MissingField("token"));
    }

    let (sep, prefix, mac_hex) = if let Some((p, m)) = payload.rsplit_once(";mac=") {
        (';', p, m)
    } else if let Some((p, m)) = payload.rsplit_once(":mac=") {
        (':', p, m)
    } else if payload.starts_with("mac=") {
        return Err(OscError::InvalidSyntax("missing resume fields before mac"));
    } else {
        return Err(OscError::MissingMac);
    };

    verify_hmac_sha256_hex(token, OSC7577_HMAC_DOMAIN, prefix.as_bytes(), mac_hex)?;

    if prefix.is_empty() {
        return Err(OscError::InvalidSyntax("empty OSC 7577 payload"));
    }
    let mut fields = BTreeMap::new();
    for pair in prefix.split(sep) {
        if pair.is_empty() {
            return Err(OscError::InvalidSyntax("empty pair in OSC 7577"));
        }
        let Some((key, val)) = pair.split_once('=') else {
            return Err(OscError::InvalidSyntax("missing '=' in OSC 7577 pair"));
        };
        if !is_valid_rfc_key(key) || !is_valid_rfc_value(val) {
            return Err(OscError::InvalidSyntax("invalid key or value in OSC 7577"));
        }
        if key == "mac" {
            return Err(OscError::DuplicateKey("mac".to_string()));
        }
        if fields.insert(key.to_string(), val.to_string()).is_some() {
            return Err(OscError::DuplicateKey(key.to_string()));
        }
    }

    Ok(Osc7577Payload {
        id: fields.get("id").cloned(),
        sandbox: fields.get("sandbox").cloned(),
        cwd: fields.get("cwd").cloned(),
        cmd: fields.get("cmd").cloned(),
        fields,
    })
}

/// Encodes and signs an `OSC 7577` payload (`k=v;...;mac=<hex>`).
pub fn encode_osc7577_signed(
    fields: &BTreeMap<String, String>,
    token: &[u8],
) -> Result<String, OscError> {
    if fields.is_empty() {
        return Err(OscError::InvalidSyntax("empty OSC 7577 fields"));
    }
    let mut parts = Vec::with_capacity(fields.len());
    for (k, v) in fields {
        if k == "mac" {
            continue;
        }
        if !is_valid_rfc_key(k) || !is_valid_rfc_value(v) {
            return Err(OscError::InvalidSyntax("invalid key or value in OSC 7577"));
        }
        parts.push(format!("{k}={v}"));
    }
    if parts.is_empty() {
        return Err(OscError::InvalidSyntax("no non-mac fields in OSC 7577"));
    }
    let prefix = parts.join(";");
    let mac = compute_osc7577_mac(token, prefix.as_bytes())?;
    let payload = format!("{prefix};mac={mac}");
    if payload.len() > MAX_OSC_FRAME_BYTES {
        return Err(OscError::FrameTooLarge);
    }
    Ok(payload)
}

/// Encodes and signs a complete `ESC ] 7577 ; <payload> ESC \` frame.
pub fn encode_osc7577_frame_signed(
    fields: &BTreeMap<String, String>,
    token: &[u8],
) -> Result<String, OscError> {
    let payload = encode_osc7577_signed(fields, token)?;
    wrap_osc_frame(7577, &payload)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Osc7501State {
    Idle,
    Working,
    Blocked,
    Done,
    Error,
    Clear,
}

impl Osc7501State {
    fn parse(raw: &str) -> Result<Self, OscError> {
        match raw {
            "idle" => Ok(Self::Idle),
            "working" => Ok(Self::Working),
            "blocked" => Ok(Self::Blocked),
            "done" => Ok(Self::Done),
            "error" => Ok(Self::Error),
            "clear" => Ok(Self::Clear),
            _ => Err(OscError::InvalidField {
                field: "state",
                reason: "expected idle|working|blocked|done|error|clear",
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Osc7501Kind {
    Permission,
    Question,
    Auth,
}

impl Osc7501Kind {
    fn parse(raw: &str) -> Result<Self, OscError> {
        match raw {
            "permission" => Ok(Self::Permission),
            "question" => Ok(Self::Question),
            "auth" => Ok(Self::Auth),
            _ => Err(OscError::InvalidField {
                field: "kind",
                reason: "expected permission|question|auth",
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Osc7501Payload {
    pub state: Osc7501State,
    pub kind: Option<Osc7501Kind>,
    pub progress: Option<u8>,
    pub app: Option<String>,
    pub msg: Option<String>,
    pub title: Option<String>,
    pub id: Option<String>,
}

/// Parses an `OSC 7501` Program Status payload.
/// Supports both RFC-0000 key-value form (`state=working;kind=permission;progress=50;...`)
/// and positional shorthand (`working;Status message`).
pub fn parse_osc7501(payload: &str) -> Result<Osc7501Payload, OscError> {
    if payload.len() > MAX_OSC_FRAME_BYTES {
        return Err(OscError::FrameTooLarge);
    }
    if payload.is_empty() {
        return Err(OscError::InvalidSyntax("empty OSC 7501 payload"));
    }

    let first_part = payload.split(';').next().unwrap_or("");
    if !first_part.contains('=') && !first_part.contains(':') {
        // Positional shorthand: `<state>[;<msg>]`
        let (state_str, msg_opt) = match payload.split_once(';') {
            Some((s, m)) => (s, (!m.is_empty()).then(|| m.to_string())),
            None => (payload, None),
        };
        return Ok(Osc7501Payload {
            state: Osc7501State::parse(state_str)?,
            kind: None,
            progress: None,
            app: None,
            msg: msg_opt,
            title: None,
            id: None,
        });
    }

    let sep = if payload.contains(';') { ';' } else { ':' };
    let mut state: Option<Osc7501State> = None;
    let mut kind: Option<Osc7501Kind> = None;
    let mut progress: Option<u8> = None;
    let mut app: Option<String> = None;
    let mut msg: Option<String> = None;
    let mut title: Option<String> = None;
    let mut id: Option<String> = None;

    for raw_pair in payload.split(sep) {
        if raw_pair.is_empty() {
            return Err(OscError::InvalidSyntax("empty pair in OSC 7501"));
        }
        let Some((key, val)) = raw_pair.split_once('=') else {
            return Err(OscError::InvalidSyntax("missing '=' in OSC 7501 pair"));
        };
        match key {
            "state" => state = Some(Osc7501State::parse(val)?),
            "kind" => kind = Some(Osc7501Kind::parse(val)?),
            "progress" => {
                let p: u8 = val.parse().map_err(|_| OscError::InvalidField {
                    field: "progress",
                    reason: "must be integer 0..=100",
                })?;
                if p > 100 {
                    return Err(OscError::InvalidField {
                        field: "progress",
                        reason: "must be <= 100",
                    });
                }
                progress = Some(p);
            }
            "app" => {
                if val.is_empty() {
                    return Err(OscError::InvalidField {
                        field: "app",
                        reason: "cannot be empty",
                    });
                }
                app = Some(val.to_string());
            }
            "msg" => msg = Some(decode_any_b64_utf8(val, "msg")?),
            "title" => title = Some(decode_any_b64_utf8(val, "title")?),
            "id" => {
                if val.is_empty() || val.len() > MAX_OSC7501_ID_BYTES {
                    return Err(OscError::InvalidField {
                        field: "id",
                        reason: "must be 1..=128 bytes",
                    });
                }
                let levels = val.split(['/', '.']).count();
                if levels > MAX_OSC7501_ID_DEPTH {
                    return Err(OscError::InvalidField {
                        field: "id",
                        reason: "exceeds max 8 hierarchy levels",
                    });
                }
                id = Some(val.to_string());
            }
            _ => {}
        }
    }

    let state = state.ok_or(OscError::MissingField("state"))?;
    Ok(Osc7501Payload {
        state,
        kind,
        progress,
        app,
        msg,
        title,
        id,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Osc3008Type {
    Shell,
    Command,
    Container,
    Elevate,
    Remote,
    Other(String),
}

impl Osc3008Type {
    fn parse(raw: &str) -> Self {
        match raw {
            "shell" => Self::Shell,
            "command" => Self::Command,
            "container" => Self::Container,
            "elevate" => Self::Elevate,
            "remote" => Self::Remote,
            other => Self::Other(other.to_string()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Osc3008Payload {
    pub start: Option<String>,
    pub end: Option<String>,
    pub context_type: Option<Osc3008Type>,
    pub user: Option<String>,
    pub cmdline: Option<String>,
    pub exit: Option<i32>,
    pub extra: BTreeMap<String, String>,
}

/// Parses an `OSC 3008` systemd hierarchical context payload.
pub fn parse_osc3008(payload: &str) -> Result<Osc3008Payload, OscError> {
    if payload.len() > MAX_OSC_FRAME_BYTES {
        return Err(OscError::FrameTooLarge);
    }
    if payload.is_empty() {
        return Err(OscError::InvalidSyntax("empty OSC 3008 payload"));
    }

    let mut start = None;
    let mut end = None;
    let mut context_type = None;
    let mut user = None;
    let mut cmdline = None;
    let mut exit = None;
    let mut extra = BTreeMap::new();

    for raw_pair in split_osc3008_pairs(payload) {
        if raw_pair.is_empty() {
            continue;
        }
        let Some((key, raw_val)) = raw_pair.split_once('=') else {
            return Err(OscError::InvalidSyntax("missing '=' in OSC 3008 pair"));
        };
        if key.is_empty() {
            return Err(OscError::InvalidSyntax("empty key in OSC 3008"));
        }
        let val = unescape_systemd_value(raw_val)?;
        match key {
            "start" => start = Some(val),
            "end" => end = Some(val),
            "type" => context_type = Some(Osc3008Type::parse(&val)),
            "user" => user = Some(val),
            "cmdline" => cmdline = Some(val),
            "exit" => {
                let parsed: i32 = val.parse().map_err(|_| OscError::InvalidField {
                    field: "exit",
                    reason: "expected integer exit status",
                })?;
                exit = Some(parsed);
            }
            other => {
                extra.insert(other.to_string(), val);
            }
        }
    }

    if start.is_none() && end.is_none() && context_type.is_none() && user.is_none() && cmdline.is_none()
        && extra.is_empty()
    {
        return Err(OscError::InvalidSyntax("no fields in OSC 3008"));
    }

    Ok(Osc3008Payload {
        start,
        end,
        context_type,
        user,
        cmdline,
        exit,
        extra,
    })
}

fn split_osc3008_pairs(payload: &str) -> Vec<&str> {
    let bytes = payload.as_bytes();
    let mut pairs = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b';' {
            pairs.push(&payload[start..i]);
            start = i + 1;
        }
        i += 1;
    }
    pairs.push(&payload[start..]);
    pairs
}

fn unescape_systemd_value(raw: &str) -> Result<String, OscError> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b'x' if i + 3 < bytes.len() => {
                    let hex_str = std::str::from_utf8(&bytes[i + 2..i + 4])
                        .map_err(|_| OscError::InvalidSyntax("invalid hex escape"))?;
                    if let Ok(b) = u8::from_str_radix(hex_str, 16) {
                        out.push(b);
                        i += 4;
                        continue;
                    }
                    out.push(bytes[i]);
                    i += 1;
                }
                b'\\' | b';' => {
                    out.push(bytes[i + 1]);
                    i += 2;
                }
                _ => {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| OscError::InvalidUtf8("osc3008"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Osc133Kind {
    /// `A`: Prompt start.
    PromptStart,
    /// `B`: Command input start (end of prompt).
    CommandStart,
    /// `C`: Pre-execution / command output start.
    CommandExecuted,
    /// `D`: Command finished (with optional exit code).
    CommandFinished,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Osc133Payload {
    pub kind: Osc133Kind,
    pub cmdline: Option<String>,
    pub exit_code: Option<i32>,
    pub from_osc633: bool,
}

/// Parses an `OSC 133` Semantic Shell Integration payload (`A`, `B`, `C`, `D`).
pub fn parse_osc133(payload: &str) -> Result<Osc133Payload, OscError> {
    parse_shell_integration(payload, false)?
        .ok_or(OscError::InvalidSyntax("unrecognized OSC 133 subcommand"))
}

/// Parses an `OSC 633` payload, mapping `A/B/C/D` aliases to `Osc133Payload`
/// and returning `Ok(None)` for ignored editor-private subcommands (`E`, `P`, etc.).
pub fn parse_osc633(payload: &str) -> Result<Option<Osc133Payload>, OscError> {
    parse_shell_integration(payload, true)
}

fn parse_shell_integration(
    payload: &str,
    is_633: bool,
) -> Result<Option<Osc133Payload>, OscError> {
    if payload.len() > MAX_OSC_FRAME_BYTES {
        return Err(OscError::FrameTooLarge);
    }
    if payload.is_empty() {
        return Err(OscError::InvalidSyntax("empty OSC 133/633 payload"));
    }
    let mut parts = payload.split(';');
    let op = parts.next().unwrap_or("");
    let kind = match op {
        "A" => Osc133Kind::PromptStart,
        "B" => Osc133Kind::CommandStart,
        "C" => Osc133Kind::CommandExecuted,
        "D" => Osc133Kind::CommandFinished,
        _ if is_633 => return Ok(None),
        _ => {
            return Err(OscError::InvalidField {
                field: "op",
                reason: "expected A|B|C|D",
            })
        }
    };

    let mut cmdline = None;
    let mut exit_code = None;
    let rest: Vec<&str> = parts.collect();

    match kind {
        Osc133Kind::CommandExecuted => {
            for seg in rest {
                if let Some(raw) = seg.strip_prefix("cmdline_url=") {
                    cmdline = Some(percent_decode_utf8(raw, "cmdline_url")?);
                } else if let Some(raw) = seg.strip_prefix("cmdline=") {
                    cmdline = Some(raw.to_string());
                }
            }
        }
        Osc133Kind::CommandFinished => {
            if let Some(first) = rest.first()
                && !first.is_empty()
                && !first.contains('=')
            {
                let code: i32 = first.parse().map_err(|_| OscError::InvalidField {
                    field: "exit_code",
                    reason: "expected integer exit code",
                })?;
                exit_code = Some(code);
            }
            for seg in rest {
                if let Some(raw) = seg.strip_prefix("err=")
                    && exit_code.is_none()
                    && let Ok(code) = raw.parse::<i32>()
                {
                    exit_code = Some(code);
                }
            }
        }
        Osc133Kind::PromptStart | Osc133Kind::CommandStart => {}
    }

    Ok(Some(Osc133Payload {
        kind,
        cmdline,
        exit_code,
        from_osc633: is_633,
    }))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CwdPayload {
    pub path: String,
    pub host: Option<String>,
}

/// Parses `OSC 7` (`file://[host]/path`) into a UTF-8 working directory.
pub fn parse_osc7(payload: &str) -> Result<CwdPayload, OscError> {
    if payload.len() > MAX_OSC_FRAME_BYTES {
        return Err(OscError::FrameTooLarge);
    }
    let after_scheme = payload
        .strip_prefix("file://")
        .ok_or(OscError::InvalidField {
            field: "uri",
            reason: "OSC 7 must start with file://",
        })?;
    let (host, raw_path) = match after_scheme.find('/') {
        Some(idx) => {
            let h = &after_scheme[..idx];
            let p = &after_scheme[idx..];
            ((!h.is_empty()).then(|| h.to_string()), p)
        }
        None => {
            if after_scheme.is_empty() {
                return Err(OscError::InvalidField {
                    field: "uri",
                    reason: "missing path in OSC 7",
                });
            }
            (None, after_scheme)
        }
    };
    let path = percent_decode_utf8(raw_path, "path")?;
    Ok(CwdPayload { path, host })
}

/// Parses `OSC 9;9` (`9;<path>`) CWD notification payload (the portion after `9;`).
pub fn parse_osc9_9_cwd(after_osc9: &str) -> Result<CwdPayload, OscError> {
    if after_osc9.len() > MAX_OSC_FRAME_BYTES {
        return Err(OscError::FrameTooLarge);
    }
    let raw = after_osc9
        .strip_prefix("9;")
        .ok_or(OscError::InvalidSyntax("expected OSC 9;9;<path>"))?;
    let trimmed = raw
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(raw);
    if trimmed.is_empty() {
        return Err(OscError::InvalidField {
            field: "path",
            reason: "empty CWD path",
        });
    }
    Ok(CwdPayload {
        path: trimmed.to_string(),
        host: None,
    })
}

/// Parses `OSC 0` or `OSC 2` window title payload.
pub fn parse_osc_title(payload: &str) -> Result<String, OscError> {
    if payload.len() > MAX_OSC_FRAME_BYTES {
        return Err(OscError::FrameTooLarge);
    }
    Ok(payload.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressState {
    Clear,
    Normal,
    Error,
    Indeterminate,
    Paused,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgressPayload {
    pub state: ProgressState,
    pub percent: Option<u8>,
}

/// Parses `OSC 9;4;<state>[;<progress>]` payload (the portion after `9;`).
pub fn parse_osc9_4_progress(after_osc9: &str) -> Result<ProgressPayload, OscError> {
    if after_osc9.len() > MAX_OSC_FRAME_BYTES {
        return Err(OscError::FrameTooLarge);
    }
    let rest = if let Some(r) = after_osc9.strip_prefix("4;") {
        r
    } else if after_osc9 == "4" {
        return Err(OscError::MissingField("state"));
    } else {
        return Err(OscError::InvalidSyntax("expected OSC 9;4;<state>"));
    };

    let mut parts = rest.split(';');
    let state_str = parts.next().unwrap_or("");
    let state = match state_str {
        "0" => ProgressState::Clear,
        "1" => ProgressState::Normal,
        "2" => ProgressState::Error,
        "3" => ProgressState::Indeterminate,
        "4" => ProgressState::Paused,
        _ => {
            return Err(OscError::InvalidField {
                field: "state",
                reason: "expected 0..=4",
            })
        }
    };
    let percent = match parts.next() {
        Some(p) if !p.is_empty() => {
            let val: u8 = p.parse().map_err(|_| OscError::InvalidField {
                field: "progress",
                reason: "expected integer 0..=100",
            })?;
            if val > 100 {
                return Err(OscError::InvalidField {
                    field: "progress",
                    reason: "must be <= 100",
                });
            }
            Some(val)
        }
        _ => None,
    };
    Ok(ProgressPayload { state, percent })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotifySource {
    Osc9,
    Osc777,
    Osc99,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotifyPayload {
    pub source: NotifySource,
    pub id: Option<String>,
    pub title: Option<String>,
    pub body: String,
    pub urgency: Option<u8>,
}

/// Parses `OSC 9;<message>` notification (caller must dispatch `9;4;` and `9;9;` first).
pub fn parse_osc9_notify(payload: &str) -> Result<NotifyPayload, OscError> {
    if payload.len() > MAX_OSC_FRAME_BYTES {
        return Err(OscError::FrameTooLarge);
    }
    Ok(NotifyPayload {
        source: NotifySource::Osc9,
        id: None,
        title: None,
        body: payload.to_string(),
        urgency: None,
    })
}

/// Parses `OSC 777;notify;<title>;<body>`.
pub fn parse_osc777_notify(payload: &str) -> Result<Option<NotifyPayload>, OscError> {
    if payload.len() > MAX_OSC_FRAME_BYTES {
        return Err(OscError::FrameTooLarge);
    }
    let mut parts = payload.splitn(4, ';');
    let cmd = parts.next().unwrap_or("");
    if cmd != "notify" {
        return Ok(None);
    }
    let title = parts.next().ok_or(OscError::MissingField("title"))?;
    let body = parts.next().unwrap_or("");
    Ok(Some(NotifyPayload {
        source: NotifySource::Osc777,
        id: None,
        title: (!title.is_empty()).then(|| title.to_string()),
        body: body.to_string(),
        urgency: None,
    }))
}

/// Parses Kitty `OSC 99;<metadata>;<payload>`.
pub fn parse_osc99_notify(payload: &str) -> Result<NotifyPayload, OscError> {
    if payload.len() > MAX_OSC_FRAME_BYTES {
        return Err(OscError::FrameTooLarge);
    }
    let (meta_str, raw_body) = payload
        .split_once(';')
        .ok_or(OscError::InvalidSyntax("expected OSC 99;<meta>;<payload>"))?;

    let mut id = None;
    let mut part = "title";
    let mut encoded_b64 = false;
    let mut urgency = None;

    if !meta_str.is_empty() {
        for kv in meta_str.split(':') {
            if kv.is_empty() {
                continue;
            }
            let Some((k, v)) = kv.split_once('=') else {
                return Err(OscError::InvalidSyntax("missing '=' in OSC 99 metadata"));
            };
            match k {
                "i" => id = Some(v.to_string()),
                "p" => part = v,
                "e" => encoded_b64 = v == "1",
                "u" => {
                    urgency = v.parse::<u8>().ok();
                }
                _ => {}
            }
        }
    }

    let text = if encoded_b64 {
        decode_any_b64_utf8(raw_body, "payload")?
    } else {
        raw_body.to_string()
    };

    let (title, body) = match part {
        "title" => (Some(text), String::new()),
        _ => (None, text),
    };

    Ok(NotifyPayload {
        source: NotifySource::Osc99,
        id,
        title,
        body,
        urgency,
    })
}

fn percent_decode_utf8(input: &str, field: &'static str) -> Result<String, OscError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex_str = std::str::from_utf8(&bytes[i + 1..i + 3])
                .map_err(|_| OscError::InvalidSyntax("invalid percent-encoding"))?;
            if let Ok(b) = u8::from_str_radix(hex_str, 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).map_err(|_| OscError::InvalidUtf8(field))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osc7577_sign_verify_and_reject_tamper() {
        let token = b"resume-secret-token";
        let mut fields = BTreeMap::new();
        fields.insert("id".to_string(), "proc_1".to_string());
        fields.insert("sandbox".to_string(), "strict".to_string());
        fields.insert("cwd".to_string(), "L3RtcA".to_string());

        let payload = encode_osc7577_signed(&fields, token).unwrap();
        let parsed = parse_osc7577_signed(&payload, token).unwrap();
        assert_eq!(parsed.id.as_deref(), Some("proc_1"));
        assert_eq!(parsed.sandbox.as_deref(), Some("strict"));
        assert_eq!(parsed.cwd.as_deref(), Some("L3RtcA"));

        // Tamper 1 byte -> rejected
        let mut bad = payload.as_bytes().to_vec();
        bad[0] = b'x';
        assert_eq!(
            parse_osc7577_signed(std::str::from_utf8(&bad).unwrap(), token),
            Err(OscError::MacMismatch)
        );
        // Missing mac -> rejected
        assert_eq!(
            parse_osc7577_signed("id=proc_1;sandbox=strict", token),
            Err(OscError::MissingMac)
        );
    }

    #[test]
    fn osc7501_parses_kv_and_positional_formats() {
        let kv = parse_osc7501(
            "state=blocked;kind=permission;progress=65;app=claude;msg=QXBwcm92ZSBydW4;title=VG9vbA;id=root/sub1",
        )
        .unwrap();
        assert_eq!(kv.state, Osc7501State::Blocked);
        assert_eq!(kv.kind, Some(Osc7501Kind::Permission));
        assert_eq!(kv.progress, Some(65));
        assert_eq!(kv.app.as_deref(), Some("claude"));
        assert_eq!(kv.msg.as_deref(), Some("Approve run"));
        assert_eq!(kv.title.as_deref(), Some("Tool"));
        assert_eq!(kv.id.as_deref(), Some("root/sub1"));

        let pos = parse_osc7501("blocked;Explicit program state").unwrap();
        assert_eq!(pos.state, Osc7501State::Blocked);
        assert_eq!(pos.msg.as_deref(), Some("Explicit program state"));

        // > 8 levels or > 100 progress rejected
        assert!(parse_osc7501("state=working;progress=101").is_err());
        assert!(parse_osc7501("state=working;id=1/2/3/4/5/6/7/8/9").is_err());
        assert!(parse_osc7501(&format!("state=working;id={}", "a".repeat(129))).is_err());
    }

    #[test]
    fn osc3008_parses_context_and_escapes() {
        let p = parse_osc3008(
            "start=ctx1;type=command;user=alice;cmdline=echo\\x20hi\\;ls;exit=0",
        )
        .unwrap();
        assert_eq!(p.start.as_deref(), Some("ctx1"));
        assert_eq!(p.context_type, Some(Osc3008Type::Command));
        assert_eq!(p.user.as_deref(), Some("alice"));
        assert_eq!(p.cmdline.as_deref(), Some("echo hi;ls"));
        assert_eq!(p.exit, Some(0));
    }

    #[test]
    fn osc133_and_633_compatibility() {
        assert_eq!(
            parse_osc133("A").unwrap().kind,
            Osc133Kind::PromptStart
        );
        let c = parse_osc133("C;cmdline_url=cargo%20test%20-p%20octoii-osc").unwrap();
        assert_eq!(c.kind, Osc133Kind::CommandExecuted);
        assert_eq!(c.cmdline.as_deref(), Some("cargo test -p octoii-osc"));

        let d = parse_osc133("D;7").unwrap();
        assert_eq!(d.kind, Osc133Kind::CommandFinished);
        assert_eq!(d.exit_code, Some(7));

        let alias_d = parse_osc633("D;0").unwrap().unwrap();
        assert!(alias_d.from_osc633);
        assert_eq!(alias_d.kind, Osc133Kind::CommandFinished);
        assert_eq!(alias_d.exit_code, Some(0));
        assert_eq!(parse_osc633("P;HasRichOutput=True").unwrap(), None);
    }

    #[test]
    fn osc7_9_0_2_777_99_parsers() {
        assert_eq!(
            parse_osc7("file://localhost/Users/dev/my%20repo").unwrap(),
            CwdPayload {
                path: "/Users/dev/my repo".to_string(),
                host: Some("localhost".to_string()),
            }
        );
        assert_eq!(
            parse_osc9_9_cwd("9;/tmp/work").unwrap(),
            CwdPayload {
                path: "/tmp/work".to_string(),
                host: None,
            }
        );
        assert_eq!(parse_osc_title("octoii — zsh").unwrap(), "octoii — zsh");
        assert_eq!(
            parse_osc9_4_progress("4;1;42").unwrap(),
            ProgressPayload {
                state: ProgressState::Normal,
                percent: Some(42),
            }
        );
        assert_eq!(
            parse_osc9_4_progress("4;3").unwrap(),
            ProgressPayload {
                state: ProgressState::Indeterminate,
                percent: None,
            }
        );
        assert_eq!(
            parse_osc9_notify("First notification").unwrap().body,
            "First notification"
        );
        let n777 = parse_osc777_notify("notify;Build;Job finished")
            .unwrap()
            .unwrap();
        assert_eq!(n777.title.as_deref(), Some("Build"));
        assert_eq!(n777.body, "Job finished");

        let n99 = parse_osc99_notify("i=n1:p=body:e=1:u=2;SGVsbG8").unwrap();
        assert_eq!(n99.source, NotifySource::Osc99);
        assert_eq!(n99.id.as_deref(), Some("n1"));
        assert_eq!(n99.body, "Hello");
        assert_eq!(n99.urgency, Some(2));
    }
}
