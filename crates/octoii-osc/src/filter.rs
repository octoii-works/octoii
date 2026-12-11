//! RFC-0000 §1: Four-bucket headless multiplexing PTY stream filter (`PtyStreamFilter`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::open_osc::{
    parse_osc133, parse_osc3008, parse_osc633, parse_osc7, parse_osc7501, parse_osc7577_signed,
    parse_osc777_notify, parse_osc99_notify, parse_osc9_4_progress, parse_osc9_9_cwd,
    parse_osc9_notify, parse_osc_title, CwdPayload, NotifyPayload, Osc133Payload, Osc3008Payload,
    Osc7501Payload, Osc7577Payload, ProgressPayload,
};
use crate::osc7900::{parse_osc7900_payload, Osc7900Frame};
use crate::osc7901::{parse_osc7901_signed, Osc7901Message};
use crate::MAX_OSC_FRAME_BYTES;

const MAX_CSI_BYTES: usize = 4 * 1024;

/// 16-bit per-channel RGB color used in xterm `OSC 4/10/11/12` queries and theme caching.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rgb16 {
    pub r: u16,
    pub g: u16,
    pub b: u16,
}

impl Rgb16 {
    pub const fn new(r: u16, g: u16, b: u16) -> Self {
        Self { r, g, b }
    }

    pub const fn from_rgb8(r: u8, g: u8, b: u8) -> Self {
        Self {
            r: (r as u16) * 0x0101,
            g: (g as u16) * 0x0101,
            b: (b as u16) * 0x0101,
        }
    }

    /// Formats as canonical xterm `rgb:rrrr/gggg/bbbb`.
    pub fn to_xterm_string(self) -> String {
        format!("rgb:{:04x}/{:04x}/{:04x}", self.r, self.g, self.b)
    }

    /// Parses `rgb:r/g/b` (1..=4 hex digits per channel) or `#rrggbb` / `#rrrrggggbbbb`.
    pub fn parse(spec: &str) -> Option<Self> {
        if let Some(rest) = spec.strip_prefix("rgb:") {
            let mut parts = rest.split('/');
            let r = parse_scaled_hex_channel(parts.next()?)?;
            let g = parse_scaled_hex_channel(parts.next()?)?;
            let b = parse_scaled_hex_channel(parts.next()?)?;
            if parts.next().is_some() {
                return None;
            }
            return Some(Self { r, g, b });
        }
        if let Some(hex) = spec.strip_prefix('#') {
            match hex.len() {
                6 => {
                    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
                    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
                    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
                    return Some(Self::from_rgb8(r, g, b));
                }
                12 => {
                    let r = u16::from_str_radix(&hex[0..4], 16).ok()?;
                    let g = u16::from_str_radix(&hex[4..8], 16).ok()?;
                    let b = u16::from_str_radix(&hex[8..12], 16).ok()?;
                    return Some(Self { r, g, b });
                }
                _ => return None,
            }
        }
        None
    }
}

fn parse_scaled_hex_channel(s: &str) -> Option<u16> {
    let v = u16::from_str_radix(s, 16).ok()?;
    match s.len() {
        1 => Some(v * 0x1111),
        2 => Some(v * 0x0101),
        3 => Some((v << 4) | (v >> 8)),
        4 => Some(v),
        _ => None,
    }
}

/// Cached theme & 256-color palette state for Bucket A queries (`OSC 4/10/11/12;?`)
/// and reset tracking (`OSC 104/110/111/112`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColorThemeCache {
    default_fg: Rgb16,
    default_bg: Rgb16,
    default_cursor: Rgb16,
    default_palette: Vec<Rgb16>,
    active_fg: Rgb16,
    active_bg: Rgb16,
    active_cursor: Rgb16,
    active_palette: Vec<Rgb16>,
}

impl Default for ColorThemeCache {
    fn default() -> Self {
        let palette = default_xterm_256_palette();
        // Default dark theme per RFC-0000 §1.A ("无端时默认暗色").
        let fg = Rgb16::from_rgb8(0xE5, 0xE7, 0xEB);
        let bg = Rgb16::from_rgb8(0x11, 0x13, 0x18);
        let cursor = Rgb16::from_rgb8(0xE5, 0xE7, 0xEB);
        Self {
            default_fg: fg,
            default_bg: bg,
            default_cursor: cursor,
            default_palette: palette.clone(),
            active_fg: fg,
            active_bg: bg,
            active_cursor: cursor,
            active_palette: palette,
        }
    }
}

impl ColorThemeCache {
    pub fn fg(&self) -> Rgb16 {
        self.active_fg
    }

    pub fn bg(&self) -> Rgb16 {
        self.active_bg
    }

    pub fn cursor(&self) -> Rgb16 {
        self.active_cursor
    }

    pub fn palette(&self, index: u8) -> Rgb16 {
        self.active_palette[index as usize]
    }

    /// Updates active and default theme colors (e.g. from `active_client` theme update).
    pub fn set_theme(&mut self, fg: Rgb16, bg: Rgb16, cursor: Rgb16) {
        self.default_fg = fg;
        self.default_bg = bg;
        self.default_cursor = cursor;
        self.active_fg = fg;
        self.active_bg = bg;
        self.active_cursor = cursor;
    }

    pub fn set_palette_default(&mut self, index: u8, color: Rgb16) {
        self.default_palette[index as usize] = color;
        self.active_palette[index as usize] = color;
    }

    pub fn set_active_fg(&mut self, color: Rgb16) {
        self.active_fg = color;
    }

    pub fn set_active_bg(&mut self, color: Rgb16) {
        self.active_bg = color;
    }

    pub fn set_active_cursor(&mut self, color: Rgb16) {
        self.active_cursor = color;
    }

    pub fn set_active_palette(&mut self, index: u8, color: Rgb16) {
        self.active_palette[index as usize] = color;
    }

    pub fn reset_fg(&mut self) {
        self.active_fg = self.default_fg;
    }

    pub fn reset_bg(&mut self) {
        self.active_bg = self.default_bg;
    }

    pub fn reset_cursor(&mut self) {
        self.active_cursor = self.default_cursor;
    }

    pub fn reset_palette(&mut self, indices: Option<&[u8]>) {
        match indices {
            None => self.active_palette.clone_from(&self.default_palette),
            Some(list) => {
                for &idx in list {
                    self.active_palette[idx as usize] = self.default_palette[idx as usize];
                }
            }
        }
    }
}

fn default_xterm_256_palette() -> Vec<Rgb16> {
    const ANSI16: [(u8, u8, u8); 16] = [
        (0x00, 0x00, 0x00),
        (0xCD, 0x00, 0x00),
        (0x00, 0xCD, 0x00),
        (0xCD, 0xCD, 0x00),
        (0x00, 0x00, 0xEE),
        (0xCD, 0x00, 0xCD),
        (0x00, 0xCD, 0xCD),
        (0xE5, 0xE5, 0xE5),
        (0x7F, 0x7F, 0x7F),
        (0xFF, 0x00, 0x00),
        (0x00, 0xFF, 0x00),
        (0xFF, 0xFF, 0x00),
        (0x5C, 0x5C, 0xFF),
        (0xFF, 0x00, 0xFF),
        (0x00, 0xFF, 0xFF),
        (0xFF, 0xFF, 0xFF),
    ];
    let mut palette = Vec::with_capacity(256);
    for (r, g, b) in ANSI16 {
        palette.push(Rgb16::from_rgb8(r, g, b));
    }
    const STEPS: [u8; 6] = [0x00, 0x5F, 0x87, 0xAF, 0xD7, 0xFF];
    for r in STEPS {
        for g in STEPS {
            for b in STEPS {
                palette.push(Rgb16::from_rgb8(r, g, b));
            }
        }
    }
    for i in 0..24u8 {
        let v = 8 + i * 10;
        palette.push(Rgb16::from_rgb8(v, v, v));
    }
    palette
}

/// DECRPM mode status code (`CSI ? Ps ; Pm $ y`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum DecModeState {
    NotRecognized = 0,
    Set = 1,
    Reset = 2,
    PermanentlySet = 3,
    PermanentlyReset = 4,
}

impl DecModeState {
    pub fn code(self) -> u8 {
        self as u8
    }
}

/// Configurable DEC private mode table for DECRQM/DECRPM and DECSET/DECRST tracking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecModeTable {
    modes: BTreeMap<u16, DecModeState>,
}

impl Default for DecModeTable {
    fn default() -> Self {
        let mut modes = BTreeMap::new();
        // RFC-0000 modes: alt-screen (47, 1047, 1049) + 1004, 1006, 2004, 2026, 2027, 2031, 2048
        for mode in [47, 1004, 1006, 1047, 1049, 2004, 2026, 2027, 2031, 2048] {
            modes.insert(mode, DecModeState::Reset);
        }
        Self { modes }
    }
}

impl DecModeTable {
    pub fn get(&self, mode: u16) -> DecModeState {
        self.modes
            .get(&mode)
            .copied()
            .unwrap_or(DecModeState::NotRecognized)
    }

    pub fn set(&mut self, mode: u16, state: DecModeState) {
        self.modes.insert(mode, state);
    }

    pub fn apply_decset(&mut self, mode: u16, enable: bool) {
        if let Some(entry) = self.modes.get_mut(&mode) {
            match *entry {
                DecModeState::Set | DecModeState::Reset => {
                    *entry = if enable {
                        DecModeState::Set
                    } else {
                        DecModeState::Reset
                    };
                }
                DecModeState::NotRecognized
                | DecModeState::PermanentlySet
                | DecModeState::PermanentlyReset => {}
            }
        }
    }
}

/// Configuration for [`PtyStreamFilter`].
#[derive(Debug, Clone)]
pub struct FilterConfig {
    pub osc7577_token: Option<Vec<u8>>,
    pub osc7901_token: Option<Vec<u8>>,
    pub version: String,
    pub da1_reply: Vec<u8>,
    pub da2_reply: Vec<u8>,
    pub kitty_keyboard_flags: u8,
    pub cursor_position: (u16, u16),
    pub dec_modes: DecModeTable,
    pub theme: ColorThemeCache,
}

impl Default for FilterConfig {
    fn default() -> Self {
        Self {
            osc7577_token: None,
            osc7901_token: None,
            version: env!("CARGO_PKG_VERSION").to_string(),
            da1_reply: b"\x1b[?62;22c".to_vec(),
            da2_reply: b"\x1b[>0;10;0c".to_vec(),
            kitty_keyboard_flags: 1,
            cursor_position: (1, 1),
            dec_modes: DecModeTable::default(),
            theme: ColorThemeCache::default(),
        }
    }
}

/// Strongly typed Bucket B events emitted by [`PtyStreamFilter`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StreamEvent {
    Osc7501(Osc7501Payload),
    Osc7577(Osc7577Payload),
    Osc3008(Osc3008Payload),
    Osc133(Osc133Payload),
    Osc7900(Osc7900Frame),
    Osc7901(Osc7901Message),
    Cwd(CwdPayload),
    Title(String),
    Progress(ProgressPayload),
    Notify(NotifyPayload),
    Bel,
}

/// Output produced by [`PtyStreamFilter::feed`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FilterOutput {
    /// Bytes safe to forward to clients / scrollback / headless VT engine.
    pub clean_output: Vec<u8>,
    /// Bucket A local replies to write directly back to PTY master.
    pub local_replies: Vec<u8>,
    /// Strongly typed Bucket B events observed in the stream.
    pub events: Vec<StreamEvent>,
}

#[derive(Debug, Clone)]
enum ParserState {
    Ground,
    Esc,
    Csi { buf: Vec<u8> },
    CsiOverflow,
    Osc { buf: Vec<u8>, esc_seen: bool },
    OscOverflow { esc_seen: bool },
    StringPassthrough { esc_seen: bool },
}

/// Stateful 4-bucket ECMA-48 PTY byte-stream filter supporting arbitrary chunk splits.
#[derive(Debug, Clone)]
pub struct PtyStreamFilter {
    config: FilterConfig,
    state: ParserState,
}

impl PtyStreamFilter {
    pub fn new(config: FilterConfig) -> Self {
        Self {
            config,
            state: ParserState::Ground,
        }
    }

    pub fn config(&self) -> &FilterConfig {
        &self.config
    }

    pub fn config_mut(&mut self) -> &mut FilterConfig {
        &mut self.config
    }

    pub fn set_cursor_position(&mut self, row: u16, col: u16) {
        self.config.cursor_position = (row.max(1), col.max(1));
    }

    pub fn theme_mut(&mut self) -> &mut ColorThemeCache {
        &mut self.config.theme
    }

    pub fn dec_modes(&self) -> &DecModeTable {
        &self.config.dec_modes
    }

    pub fn dec_modes_mut(&mut self) -> &mut DecModeTable {
        &mut self.config.dec_modes
    }

    /// Returns `true` when any Alternate Screen mode (`47`, `1047`, or `1049`) is active.
    pub fn in_alt_screen(&self) -> bool {
        [47, 1047, 1049]
            .into_iter()
            .any(|m| self.config.dec_modes.get(m) == DecModeState::Set)
    }

    /// Returns `true` when `DEC Mode 2004` (Bracketed Paste) is active.
    pub fn bracketed_paste(&self) -> bool {
        self.config.dec_modes.get(2004) == DecModeState::Set
    }

    /// Returns `true` when `DEC Mode 2026` (Synchronized Output) is active.
    pub fn sync_output(&self) -> bool {
        self.config.dec_modes.get(2026) == DecModeState::Set
    }

    /// Feeds an arbitrarily sliced PTY byte chunk through the 4-bucket filter.
    pub fn feed(&mut self, chunk: &[u8]) -> FilterOutput {
        let mut out = FilterOutput {
            clean_output: Vec::with_capacity(chunk.len()),
            local_replies: Vec::new(),
            events: Vec::new(),
        };
        for &byte in chunk {
            self.step_byte(byte, &mut out);
        }
        out
    }

    fn step_byte(&mut self, byte: u8, out: &mut FilterOutput) {
        let state = std::mem::replace(&mut self.state, ParserState::Ground);
        match state {
            ParserState::Ground => self.step_ground(byte, out),
            ParserState::Esc => self.step_esc(byte, out),
            ParserState::Csi { buf } => self.step_csi(byte, buf, out),
            ParserState::CsiOverflow => self.step_csi_overflow(byte),
            ParserState::Osc { buf, esc_seen } => self.step_osc(byte, buf, esc_seen, out),
            ParserState::OscOverflow { esc_seen } => self.step_osc_overflow(byte, esc_seen, out),
            ParserState::StringPassthrough { esc_seen } => {
                self.step_string_passthrough(byte, esc_seen, out)
            }
        }
    }

    fn step_ground(&mut self, byte: u8, out: &mut FilterOutput) {
        match byte {
            0x1B => {
                self.state = ParserState::Esc;
            }
            0x07 => {
                out.clean_output.push(0x07);
                out.events.push(StreamEvent::Bel);
            }
            other => {
                out.clean_output.push(other);
            }
        }
    }

    fn step_esc(&mut self, byte: u8, out: &mut FilterOutput) {
        match byte {
            b'[' => {
                let mut buf = Vec::with_capacity(32);
                buf.push(0x1B);
                buf.push(b'[');
                self.state = ParserState::Csi { buf };
            }
            b']' => {
                self.state = ParserState::Osc {
                    buf: Vec::new(),
                    esc_seen: false,
                };
            }
            b'P' | b'_' | b'X' | b'^' => {
                out.clean_output.push(0x1B);
                out.clean_output.push(byte);
                self.state = ParserState::StringPassthrough { esc_seen: false };
            }
            0x18 | 0x1A => {
                // ECMA-48 CAN / SUB aborts ESC sequence.
                self.state = ParserState::Ground;
            }
            0x1B => {
                out.clean_output.push(0x1B);
                self.state = ParserState::Esc;
            }
            other => {
                out.clean_output.push(0x1B);
                out.clean_output.push(other);
                self.state = ParserState::Ground;
            }
        }
    }

    fn step_string_passthrough(&mut self, byte: u8, esc_seen: bool, out: &mut FilterOutput) {
        out.clean_output.push(byte);
        if esc_seen {
            if byte == b'\\' {
                self.state = ParserState::Ground;
            } else if byte == 0x1B {
                self.state = ParserState::StringPassthrough { esc_seen: true };
            } else {
                self.state = ParserState::StringPassthrough { esc_seen: false };
            }
        } else if byte == 0x1B {
            self.state = ParserState::StringPassthrough { esc_seen: true };
        } else if byte == 0x18 || byte == 0x1A {
            self.state = ParserState::Ground;
        } else {
            self.state = ParserState::StringPassthrough { esc_seen: false };
        }
    }

    fn step_csi(&mut self, byte: u8, mut buf: Vec<u8>, out: &mut FilterOutput) {
        match byte {
            0x18 | 0x1A => {
                self.state = ParserState::Ground;
            }
            0x1B => {
                self.state = ParserState::Esc;
            }
            0x40..=0x7E => {
                buf.push(byte);
                self.dispatch_csi(&buf, out);
                self.state = ParserState::Ground;
            }
            other => {
                if buf.len() + 1 >= MAX_CSI_BYTES {
                    self.state = ParserState::CsiOverflow;
                } else {
                    buf.push(other);
                    self.state = ParserState::Csi { buf };
                }
            }
        }
    }

    fn step_csi_overflow(&mut self, byte: u8) {
        match byte {
            0x18 | 0x1A | 0x40..=0x7E => self.state = ParserState::Ground,
            0x1B => self.state = ParserState::Esc,
            _ => self.state = ParserState::CsiOverflow,
        }
    }

    fn step_osc(&mut self, byte: u8, mut buf: Vec<u8>, esc_seen: bool, out: &mut FilterOutput) {
        if esc_seen {
            if byte == b'\\' {
                // `ESC \` (ST) completes the OSC frame.
                // Frame total size = 2 ("ESC ]") + buf.len() + 2 ("ESC \").
                if 2 + buf.len() + 2 > MAX_OSC_FRAME_BYTES {
                    self.state = ParserState::Ground;
                    return;
                }
                self.dispatch_osc(&buf, b"\x1b\\", out);
                self.state = ParserState::Ground;
            } else {
                // Abnormal ESC inside OSC aborts previous frame and begins new ESC handling.
                self.step_esc(byte, out);
            }
            return;
        }

        match byte {
            0x07 => {
                // `BEL` completes the OSC frame. Total = 2 + buf.len() + 1.
                if 2 + buf.len() + 1 > MAX_OSC_FRAME_BYTES {
                    self.state = ParserState::Ground;
                    return;
                }
                self.dispatch_osc(&buf, b"\x07", out);
                self.state = ParserState::Ground;
            }
            0x1B => {
                self.state = ParserState::Osc {
                    buf,
                    esc_seen: true,
                };
            }
            0x18 | 0x1A => {
                // ECMA-48 CAN / SUB aborts the in-progress OSC frame.
                self.state = ParserState::Ground;
            }
            other => {
                // Reserve at least "ESC ]" (2) + 1 byte for this char + minimal 1-byte terminator (BEL).
                if 2 + buf.len() + 2 > MAX_OSC_FRAME_BYTES {
                    self.state = ParserState::OscOverflow { esc_seen: false };
                } else {
                    buf.push(other);
                    self.state = ParserState::Osc {
                        buf,
                        esc_seen: false,
                    };
                }
            }
        }
    }

    fn step_osc_overflow(&mut self, byte: u8, esc_seen: bool, out: &mut FilterOutput) {
        if esc_seen {
            if byte == b'\\' {
                self.state = ParserState::Ground;
            } else {
                // Abnormal ESC inside oversized unclosed OSC aborts overflow and starts new ESC sequence.
                self.step_esc(byte, out);
            }
            return;
        }
        match byte {
            0x07 | 0x18 | 0x1A => self.state = ParserState::Ground,
            0x1B => self.state = ParserState::OscOverflow { esc_seen: true },
            _ => self.state = ParserState::OscOverflow { esc_seen: false },
        }
    }

    fn dispatch_csi(&mut self, raw: &[u8], out: &mut FilterOutput) {
        // `raw` starts with `\x1b[` and ends with final byte `0x40..=0x7E`.
        let body = &raw[2..raw.len() - 1];
        let final_byte = raw[raw.len() - 1];

        let (prefix, rest) = match body.first().copied() {
            Some(b @ (b'?' | b'>' | b'<' | b'=')) => (Some(b), &body[1..]),
            _ => (None, body),
        };
        let split_idx = rest
            .iter()
            .position(|b| (0x20..=0x2F).contains(b))
            .unwrap_or(rest.len());
        let params = &rest[..split_idx];
        let intermediates = &rest[split_idx..];

        // Bucket A: local queries (reply to PTY, strip from clean_output).
        match (prefix, intermediates, final_byte) {
            // DA1: `CSI c` or `CSI 0 c`
            (None, b"", b'c') if params.is_empty() || params == b"0" => {
                out.local_replies.extend_from_slice(&self.config.da1_reply);
                return;
            }
            // DA2: `CSI > c` or `CSI > 0 c`
            (Some(b'>'), b"", b'c') if params.is_empty() || params == b"0" => {
                out.local_replies.extend_from_slice(&self.config.da2_reply);
                return;
            }
            // DSR: `CSI 5 n`
            (None, b"", b'n') if params == b"5" => {
                out.local_replies.extend_from_slice(b"\x1b[0n");
                return;
            }
            // DSR CPR: `CSI 6 n` or `CSI ? 6 n`
            (None, b"", b'n') if params == b"6" => {
                let (r, c) = self.config.cursor_position;
                out.local_replies
                    .extend_from_slice(format!("\x1b[{r};{c}R").as_bytes());
                return;
            }
            (Some(b'?'), b"", b'n') if params == b"6" => {
                let (r, c) = self.config.cursor_position;
                out.local_replies
                    .extend_from_slice(format!("\x1b[?{r};{c}R").as_bytes());
                return;
            }
            // Kitty keyboard query: `CSI ? u`
            (Some(b'?'), b"", b'u') if params.is_empty() => {
                out.local_replies.extend_from_slice(
                    format!("\x1b[?{}u", self.config.kitty_keyboard_flags).as_bytes(),
                );
                return;
            }
            // DECRQM: `CSI ? <Ps> $ p`
            (Some(b'?'), b"$", b'p') => {
                if let Ok(p_str) = std::str::from_utf8(params)
                    && let Ok(mode) = p_str.parse::<u16>()
                {
                    let pm = self.config.dec_modes.get(mode).code();
                    out.local_replies
                        .extend_from_slice(format!("\x1b[?{mode};{pm}$y").as_bytes());
                    return;
                }
            }
            // XTVERSION: `CSI > q` or `CSI > 0 q`
            (Some(b'>'), b"", b'q') if params.is_empty() || params == b"0" => {
                out.local_replies.extend_from_slice(
                    format!("\x1bP>|octoii {}\x1b\\", self.config.version).as_bytes(),
                );
                return;
            }
            // Track DECSET / DECRST while passing through verbatim (Bucket D).
            (Some(b'?'), b"", b'h' | b'l') => {
                let enable = final_byte == b'h';
                if let Ok(p_str) = std::str::from_utf8(params) {
                    for part in p_str.split(';') {
                        if let Ok(mode) = part.parse::<u16>() {
                            self.config.dec_modes.apply_decset(mode, enable);
                        }
                    }
                }
            }
            _ => {}
        }

        // Bucket D: 100% verbatim passthrough.
        out.clean_output.extend_from_slice(raw);
    }

    fn dispatch_osc(&mut self, body: &[u8], terminator: &[u8], out: &mut FilterOutput) {
        let Ok(body_str) = std::str::from_utf8(body) else {
            // Malformed non-UTF8 OSC frame -> Bucket C drop.
            return;
        };
        let (num_str, payload_opt) = match body_str.split_once(';') {
            Some((n, p)) => (n, Some(p)),
            None => (body_str, None),
        };
        let Ok(osc_num) = num_str.parse::<u16>() else {
            return;
        };

        match osc_num {
            // Bucket C + B: OSC 7577 (ALWAYS strip from clean_output; emit only if HMAC verified)
            7577 => {
                if let (Some(payload), Some(token)) =
                    (payload_opt, self.config.osc7577_token.as_deref())
                    && let Ok(parsed) = parse_osc7577_signed(payload, token)
                {
                    out.events.push(StreamEvent::Osc7577(parsed));
                }
            }
            // Bucket C + B: OSC 7901 (ALWAYS strip from clean_output; emit only if HMAC verified)
            7901 => {
                if let (Some(payload), Some(token)) =
                    (payload_opt, self.config.osc7901_token.as_deref())
                    && let Ok(parsed) = parse_osc7901_signed(payload, token)
                {
                    out.events.push(StreamEvent::Osc7901(parsed));
                }
            }
            // Bucket B: OSC 7900
            7900 => {
                let Some(payload) = payload_opt else { return };
                match parse_osc7900_payload(payload) {
                    Ok(frame) => {
                        if !matches!(frame, Osc7900Frame::Unknown { .. }) {
                            out.events.push(StreamEvent::Osc7900(frame));
                        }
                        emit_osc_verbatim(body, terminator, out);
                    }
                    Err(_) => {
                        // Bucket C: drop malformed OSC 7900 frame.
                    }
                }
            }
            // Bucket B: OSC 7501
            7501 => {
                let Some(payload) = payload_opt else { return };
                if let Ok(ev) = parse_osc7501(payload) {
                    out.events.push(StreamEvent::Osc7501(ev));
                    emit_osc_verbatim(body, terminator, out);
                }
            }
            // Bucket B: OSC 3008
            3008 => {
                let Some(payload) = payload_opt else { return };
                if let Ok(ev) = parse_osc3008(payload) {
                    out.events.push(StreamEvent::Osc3008(ev));
                    emit_osc_verbatim(body, terminator, out);
                }
            }
            // Bucket B: OSC 133 / 633
            133 => {
                let Some(payload) = payload_opt else { return };
                if let Ok(ev) = parse_osc133(payload) {
                    out.events.push(StreamEvent::Osc133(ev));
                    emit_osc_verbatim(body, terminator, out);
                }
            }
            633 => {
                let Some(payload) = payload_opt else { return };
                if let Ok(maybe_ev) = parse_osc633(payload) {
                    if let Some(ev) = maybe_ev {
                        out.events.push(StreamEvent::Osc133(ev));
                    }
                    emit_osc_verbatim(body, terminator, out);
                }
            }
            // Bucket B: OSC 7 (CWD)
            7 => {
                let Some(payload) = payload_opt else { return };
                if let Ok(cwd) = parse_osc7(payload) {
                    out.events.push(StreamEvent::Cwd(cwd));
                    emit_osc_verbatim(body, terminator, out);
                }
            }
            // Bucket B: OSC 9 (9;4 progress, 9;9 cwd, or 9;<msg> notify)
            9 => {
                let Some(payload) = payload_opt else { return };
                if payload == "4" || payload.starts_with("4;") {
                    if let Ok(progress) = parse_osc9_4_progress(payload) {
                        out.events.push(StreamEvent::Progress(progress));
                        emit_osc_verbatim(body, terminator, out);
                    }
                } else if payload.starts_with("9;") {
                    if let Ok(cwd) = parse_osc9_9_cwd(payload) {
                        out.events.push(StreamEvent::Cwd(cwd));
                        emit_osc_verbatim(body, terminator, out);
                    }
                } else if let Ok(notify) = parse_osc9_notify(payload) {
                    out.events.push(StreamEvent::Notify(notify));
                    emit_osc_verbatim(body, terminator, out);
                }
            }
            // Bucket B: OSC 777
            777 => {
                let Some(payload) = payload_opt else { return };
                if let Ok(maybe_notify) = parse_osc777_notify(payload) {
                    if let Some(notify) = maybe_notify {
                        out.events.push(StreamEvent::Notify(notify));
                    }
                    emit_osc_verbatim(body, terminator, out);
                }
            }
            // Bucket B: OSC 99
            99 => {
                let Some(payload) = payload_opt else { return };
                if let Ok(notify) = parse_osc99_notify(payload) {
                    out.events.push(StreamEvent::Notify(notify));
                    emit_osc_verbatim(body, terminator, out);
                }
            }
            // Bucket B: OSC 0 / 2 (title)
            0 | 2 => {
                let Some(payload) = payload_opt else { return };
                if let Ok(title) = parse_osc_title(payload) {
                    out.events.push(StreamEvent::Title(title));
                    emit_osc_verbatim(body, terminator, out);
                }
            }
            // Bucket C: OSC 52 clipboard read (`?`) drop
            52 => {
                let Some(payload) = payload_opt else { return };
                let is_query = payload == "?" || payload.split(';').any(|part| part.trim() == "?");
                if !is_query {
                    emit_osc_verbatim(body, terminator, out);
                }
            }
            // Bucket C: OSC 5522 unsolicited clipboard read request drop (allow paste/write events)
            5522 => {
                let Some(payload) = payload_opt else { return };
                let meta = payload.split(';').next().unwrap_or("");
                let is_read = meta
                    .split(':')
                    .any(|kv| matches!(kv, "type=read" | "type=read-request"));
                if !is_read {
                    emit_osc_verbatim(body, terminator, out);
                }
            }
            // Bucket A: OSC 4 palette query/update
            4 => {
                let Some(payload) = payload_opt else { return };
                let parts: Vec<&str> = payload.split(';').collect();
                if parts.len() >= 2 && parts.len().is_multiple_of(2) {
                    let mut all_queries = true;
                    let mut any_query = false;
                    for pair in parts.as_chunks::<2>().0 {
                        if let Ok(idx) = pair[0].parse::<u8>() {
                            if pair[1] == "?" {
                                any_query = true;
                                let rgb = self.config.theme.palette(idx).to_xterm_string();
                                out.local_replies
                                    .extend_from_slice(format!("\x1b]4;{idx};{rgb}\x1b\\").as_bytes());
                            } else {
                                all_queries = false;
                                if let Some(rgb) = Rgb16::parse(pair[1]) {
                                    self.config.theme.set_active_palette(idx, rgb);
                                }
                            }
                        } else {
                            all_queries = false;
                        }
                    }
                    if !any_query || !all_queries {
                        emit_osc_verbatim(body, terminator, out);
                    }
                } else {
                    emit_osc_verbatim(body, terminator, out);
                }
            }
            // Bucket A: OSC 10 / 11 / 12 dynamic color query/update
            10..=12 => {
                let Some(payload) = payload_opt else {
                    emit_osc_verbatim(body, terminator, out);
                    return;
                };
                if payload == "?" {
                    let rgb = match osc_num {
                        10 => self.config.theme.fg(),
                        11 => self.config.theme.bg(),
                        12 => self.config.theme.cursor(),
                        _ => unreachable!(),
                    };
                    out.local_replies.extend_from_slice(
                        format!("\x1b]{osc_num};{}\x1b\\", rgb.to_xterm_string()).as_bytes(),
                    );
                } else {
                    if let Some(rgb) = Rgb16::parse(payload) {
                        match osc_num {
                            10 => self.config.theme.set_active_fg(rgb),
                            11 => self.config.theme.set_active_bg(rgb),
                            12 => self.config.theme.set_active_cursor(rgb),
                            _ => {}
                        }
                    }
                    emit_osc_verbatim(body, terminator, out);
                }
            }
            // Bucket A reset tracking: OSC 104 / 110 / 111 / 112
            104 => {
                match payload_opt {
                    None | Some("") => self.config.theme.reset_palette(None),
                    Some(p) => {
                        let indices: Vec<u8> =
                            p.split(';').filter_map(|s| s.parse::<u8>().ok()).collect();
                        if !indices.is_empty() {
                            self.config.theme.reset_palette(Some(&indices));
                        }
                    }
                }
                emit_osc_verbatim(body, terminator, out);
            }
            110 => {
                self.config.theme.reset_fg();
                emit_osc_verbatim(body, terminator, out);
            }
            111 => {
                self.config.theme.reset_bg();
                emit_osc_verbatim(body, terminator, out);
            }
            112 => {
                self.config.theme.reset_cursor();
                emit_osc_verbatim(body, terminator, out);
            }
            // Bucket D: passthrough all other valid OSCs (OSC 8, 22, 66, 1337, 5522, etc.)
            _ => {
                emit_osc_verbatim(body, terminator, out);
            }
        }
    }
}

fn emit_osc_verbatim(body: &[u8], terminator: &[u8], out: &mut FilterOutput) {
    out.clean_output.extend_from_slice(b"\x1b]");
    out.clean_output.extend_from_slice(body);
    out.clean_output.extend_from_slice(terminator);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::osc7900::{BadgeOp, BadgeScope, BadgeTone};
    use crate::osc7901::{encode_osc7901_frame_signed, Osc7901Op, Osc7901Ref};
    use crate::open_osc::{
        encode_osc7577_frame_signed, NotifySource, Osc133Kind, Osc3008Type, Osc7501State,
        ProgressState,
    };

    fn feed_single_bytes(filter: &mut PtyStreamFilter, data: &[u8]) -> FilterOutput {
        let mut agg = FilterOutput::default();
        for b in data {
            let step = filter.feed(std::slice::from_ref(b));
            agg.clean_output.extend_from_slice(&step.clean_output);
            agg.local_replies.extend_from_slice(&step.local_replies);
            agg.events.extend(step.events);
        }
        agg
    }

    #[test]
    fn bucket_a_local_replies_and_theme_reset_tracking() {
        let mut filter = PtyStreamFilter::new(FilterConfig {
            version: "1.2.3".to_string(),
            cursor_position: (12, 34),
            ..FilterConfig::default()
        });

        // Query DA1, DA2, DSR 5n/6n, Kitty ?u, DECRQM 2026 & 9999, XTVERSION
        let queries = concat!(
            "\x1b[c",
            "\x1b[>0c",
            "\x1b[5n",
            "\x1b[6n",
            "\x1b[?u",
            "\x1b[?2026$p",
            "\x1b[?9999$p",
            "\x1b[>0q",
        );
        let out = feed_single_bytes(&mut filter, queries.as_bytes());
        assert!(out.clean_output.is_empty());
        assert_eq!(
            String::from_utf8(out.local_replies).unwrap(),
            concat!(
                "\x1b[?62;22c",
                "\x1b[>0;10;0c",
                "\x1b[0n",
                "\x1b[12;34R",
                "\x1b[?1u",
                "\x1b[?2026;2$y",
                "\x1b[?9999;0$y",
                "\x1bP>|octoii 1.2.3\x1b\\",
            )
        );

        // Enable Mode 2026 via DECSET -> passes through verbatim AND updates DECRQM reply!
        let decset = b"\x1b[?2026h\x1b[?2026$p";
        let out2 = feed_single_bytes(&mut filter, decset);
        assert_eq!(out2.clean_output, b"\x1b[?2026h");
        assert_eq!(out2.local_replies, b"\x1b[?2026;1$y");

        // Color queries, overrides, and OSC 104/110-112 resets
        let default_bg = filter.config().theme.bg().to_xterm_string();
        let default_p1 = filter.config().theme.palette(1).to_xterm_string();

        let color_flow = concat!(
            "\x1b]11;?\x07",
            "\x1b]11;rgb:1111/2222/3333\x1b\\",
            "\x1b]11;?\x1b\\",
            "\x1b]111\x1b\\",
            "\x1b]11;?\x1b\\",
            "\x1b]4;1;#aa00bb\x1b\\",
            "\x1b]4;1;?\x1b\\",
            "\x1b]104;1\x1b\\",
            "\x1b]4;1;?\x1b\\",
        );
        let out3 = feed_single_bytes(&mut filter, color_flow.as_bytes());
        assert_eq!(
            String::from_utf8(out3.local_replies).unwrap(),
            format!(
                "\x1b]11;{default_bg}\x1b\\\x1b]11;rgb:1111/2222/3333\x1b\\\x1b]11;{default_bg}\x1b\\\x1b]4;1;rgb:aaaa/0000/bbbb\x1b\\\x1b]4;1;{default_p1}\x1b\\"
            )
        );
        assert_eq!(
            String::from_utf8(out3.clean_output).unwrap(),
            "\x1b]11;rgb:1111/2222/3333\x1b\\\x1b]111\x1b\\\x1b]4;1;#aa00bb\x1b\\\x1b]104;1\x1b\\"
        );
    }

    #[test]
    fn bucket_b_and_c_strip_signed_frames_and_osc52_queries_even_on_1_byte_splits() {
        let token7577 = b"token-7577-secret";
        let token7901 = b"0123456789abcdef0123456789abcdef";

        let mut r_fields = BTreeMap::new();
        r_fields.insert("id".to_string(), "r1".to_string());
        r_fields.insert("sandbox".to_string(), "ro".to_string());
        let valid_7577 = encode_osc7577_frame_signed(&r_fields, token7577).unwrap();
        let bad_7577 = "\x1b]7577;id=evil;mac=0000000000000000000000000000000000000000000000000000000000000000\x1b\\";

        let valid_7901 = encode_osc7901_frame_signed(
            &Osc7901Message {
                id: "m1".to_string(),
                op: Osc7901Op::Upsert,
                to: Some("in_42".to_string()),
                body: Some("Hello from agent".to_string()),
                body_ref: None,
                refs: vec![Osc7901Ref {
                    uri: "file:///tmp/chart.png".to_string(),
                    mime: Some("image/png".to_string()),
                }],
            },
            token7901,
        )
        .unwrap();
        let bad_7901 = "\x1b]7901;id=forged:body=SGVsbG8:mac=ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff\x07";
        let unsigned_7901 = "\x1b]7901;id=unsigned:body=SGVsbG8\x07";

        let mut stream = Vec::new();
        stream.extend_from_slice("中文丝前缀\x1b[32m".as_bytes());
        stream.extend_from_slice(b"\x1b]52;c;?\x07"); // Bucket C drop
        stream.extend_from_slice(b"\x1b]52;c;SGVsbG8=\x07"); // Clipboard write passthrough
        stream.extend_from_slice(valid_7577.as_bytes());
        stream.extend_from_slice(bad_7577.as_bytes());
        stream.extend_from_slice(valid_7901.as_bytes());
        stream.extend_from_slice(bad_7901.as_bytes());
        stream.extend_from_slice(unsigned_7901.as_bytes());
        stream.extend_from_slice(b"\x1b]7900;t=badge:k=model:v=b3B1cy00:scope=cmd\x1b\\");
        stream.extend_from_slice(b"\x1b]7501;working;building\x07");
        stream.extend_from_slice(b"\x1b]3008;type=command;user=dev;cmdline=cargo test\x1b\\");
        stream.extend_from_slice(b"\x1b]133;D;0\x07");
        stream.extend_from_slice(b"\x1b]7;file://localhost/tmp/proj\x07");
        stream.extend_from_slice(b"\x1b]2;My Title\x07");
        stream.extend_from_slice(b"\x1b]9;4;1;50\x07");
        stream.extend_from_slice(b"\x1b]9;Ping\x07");
        stream.extend_from_slice(b"\x07");
        // Bucket D: OSC 8/22/66, Mode 2027, APC graphics
        let passthrough_tail = b"\x1b[?2027h\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\\x1b]22;pointer\x1b\\\x1b]66;s=2;Big\x07\x1b_Ga=T,f=100;AAAA\x1b\\done";
        stream.extend_from_slice(passthrough_tail);

        let mut f1 = PtyStreamFilter::new(FilterConfig {
            osc7577_token: Some(token7577.to_vec()),
            osc7901_token: Some(token7901.to_vec()),
            ..FilterConfig::default()
        });
        let single = feed_single_bytes(&mut f1, &stream);

        let mut f2 = PtyStreamFilter::new(FilterConfig {
            osc7577_token: Some(token7577.to_vec()),
            osc7901_token: Some(token7901.to_vec()),
            ..FilterConfig::default()
        });
        let whole = f2.feed(&stream);

        // Single-byte streaming must match whole-buffer processing identically.
        assert_eq!(single, whole);

        let clean_str = String::from_utf8(single.clean_output.clone()).unwrap();
        assert!(!clean_str.contains("7577"));
        assert!(!clean_str.contains("7901"));
        assert!(!clean_str.contains("52;c;?"));
        assert!(clean_str.contains("\x1b]52;c;SGVsbG8=\x07"));
        assert!(clean_str.starts_with("中文丝前缀\x1b[32m"));
        assert!(clean_str.ends_with(std::str::from_utf8(passthrough_tail).unwrap()));

        // Verify all Bucket B events emitted (only verified 7577 and 7901!).
        assert_eq!(single.events.len(), 11);
        assert!(matches!(&single.events[0], StreamEvent::Osc7577(p) if p.id.as_deref() == Some("r1")));
        assert!(matches!(&single.events[1], StreamEvent::Osc7901(m) if m.id == "m1"));
        assert!(matches!(
            &single.events[2],
            StreamEvent::Osc7900(Osc7900Frame::Badge(b))
                if b.op == BadgeOp::Set && b.id == "model" && b.scope == BadgeScope::Cmd && b.tone == BadgeTone::Neutral
        ));
        assert!(matches!(
            &single.events[3],
            StreamEvent::Osc7501(p) if p.state == Osc7501State::Working
        ));
        assert!(matches!(
            &single.events[4],
            StreamEvent::Osc3008(p) if p.context_type == Some(Osc3008Type::Command)
        ));
        assert!(matches!(
            &single.events[5],
            StreamEvent::Osc133(p) if p.kind == Osc133Kind::CommandFinished && p.exit_code == Some(0)
        ));
        assert!(matches!(
            &single.events[6],
            StreamEvent::Cwd(c) if c.path == "/tmp/proj"
        ));
        assert!(matches!(&single.events[7], StreamEvent::Title(t) if t == "My Title"));
        assert!(matches!(
            &single.events[8],
            StreamEvent::Progress(p) if p.state == ProgressState::Normal && p.percent == Some(50)
        ));
        assert!(matches!(
            &single.events[9],
            StreamEvent::Notify(n) if n.source == NotifySource::Osc9 && n.body == "Ping"
        ));
        assert!(matches!(&single.events[10], StreamEvent::Bel));
    }

    #[test]
    fn ecma48_can_sub_abort_and_16kib_oom_protection() {
        let mut filter = PtyStreamFilter::new(FilterConfig::default());

        // CAN (0x18) & SUB (0x1A) abort unclosed OSC safely, then next valid sequence parses.
        let mut stream = Vec::new();
        stream.extend_from_slice(b"before:");
        stream.extend_from_slice(b"\x1b]2;AbortedTitle\x18");
        stream.extend_from_slice(b"\x1b]7501;working\x1a");
        // Oversized (>16 KiB) OSC frame safely dropped without OOM or leaking into clean_output.
        stream.extend_from_slice(b"\x1b]2;");
        stream.extend_from_slice(&vec![b'X'; MAX_OSC_FRAME_BYTES + 500]);
        stream.extend_from_slice(b"\x07");
        // Subsequent valid title still works cleanly!
        stream.extend_from_slice(b"\x1b]2;Recovered\x1b\\:after");

        // Feed in irregular chunks (3 bytes, 7 bytes, 1 byte...)
        let mut agg = FilterOutput::default();
        let mut idx = 0;
        let sizes = [1, 3, 7, 2, 13, 5, 1, 11];
        let mut s_idx = 0;
        while idx < stream.len() {
            let take = sizes[s_idx % sizes.len()].min(stream.len() - idx);
            let out = filter.feed(&stream[idx..idx + take]);
            agg.clean_output.extend_from_slice(&out.clean_output);
            agg.local_replies.extend_from_slice(&out.local_replies);
            agg.events.extend(out.events);
            idx += take;
            s_idx += 1;
        }

        assert_eq!(
            String::from_utf8(agg.clean_output).unwrap(),
            "before:\x1b]2;Recovered\x1b\\:after"
        );
        assert_eq!(agg.events, vec![StreamEvent::Title("Recovered".to_string())]);

        // Unclosed oversized OSC aborted directly by a fresh `\x1b]2;...` recovers cleanly.
        let mut unclosed_over = Vec::new();
        unclosed_over.extend_from_slice(b"\x1b]2;");
        unclosed_over.extend_from_slice(&vec![b'Y'; MAX_OSC_FRAME_BYTES + 64]);
        unclosed_over.extend_from_slice(b"\x1b]2;AfterOverflowEsc\x07");
        let rec = feed_single_bytes(&mut filter, &unclosed_over);
        assert_eq!(
            rec.events,
            vec![StreamEvent::Title("AfterOverflowEsc".to_string())]
        );

        // OSC 5522 unsolicited clipboard read dropped; alt-screen / Mode 2004 / Mode 2026 tracked.
        assert!(!filter.in_alt_screen());
        assert!(!filter.bracketed_paste());
        assert!(!filter.sync_output());
        let sec = feed_single_bytes(
            &mut filter,
            b"\x1b]5522;type=read:mime=text/plain;\x1b\\\x1b[?1049h\x1b[?2004h\x1b[?2026h",
        );
        assert!(!String::from_utf8_lossy(&sec.clean_output).contains("5522"));
        assert!(filter.in_alt_screen());
        assert!(filter.bracketed_paste());
        assert!(filter.sync_output());
        feed_single_bytes(&mut filter, b"\x1b[?1049l\x1b[?2004l\x1b[?2026l");
        assert!(!filter.in_alt_screen());
        assert!(!filter.bracketed_paste());
        assert!(!filter.sync_output());
    }

    #[test]
    fn decrqm_all_default_modes_exact_16kib_boundary_and_recovery() {
        let mut filter = PtyStreamFilter::new(FilterConfig::default());
        for mode in [2026u16, 2027, 2031, 2048, 2004, 1004, 1006] {
            let q = format!("\x1b[?{mode}$p");
            let out = feed_single_bytes(&mut filter, q.as_bytes());
            assert_eq!(out.local_replies, format!("\x1b[?{mode};2$y").as_bytes());
            assert!(out.clean_output.is_empty());
        }

        // Exact 16 KiB frame (`\x1b]2;` + payload + `\x07` == 16384) succeeds;
        // 16385-byte frame is dropped.
        let exact_payload = "A".repeat(MAX_OSC_FRAME_BYTES - 5);
        let exact_frame = format!("\x1b]2;{exact_payload}\x07");
        assert_eq!(exact_frame.len(), MAX_OSC_FRAME_BYTES);
        let ok_out = feed_single_bytes(&mut filter, exact_frame.as_bytes());
        assert_eq!(ok_out.events, vec![StreamEvent::Title(exact_payload)]);

        let over_payload = "B".repeat(MAX_OSC_FRAME_BYTES - 4);
        let over_frame = format!("\x1b]2;{over_payload}\x07");
        assert_eq!(over_frame.len(), MAX_OSC_FRAME_BYTES + 1);
        let drop_out = feed_single_bytes(&mut filter, over_frame.as_bytes());
        assert!(drop_out.events.is_empty());
        assert!(drop_out.clean_output.is_empty());

        // Abnormal ESC inside unclosed OSC recovers directly into next OSC/CSI,
        // and OSC 10/12 + 110/112 + 9;9 + 777 + 99 + 633 all work cleanly.
        let mixed = concat!(
            "\x1b]2;unclosed\x1b]9;9;/Users/test\x07",
            "\x1b]777;notify;Done;All passed\x07",
            "\x1b]99;i=42:p=body;Ready\x07",
            "\x1b]633;A\x07",
            "\x1b]10;?\x07\x1b]12;?\x07",
            "\x1b]10;#112233\x1b\\\x1b]110\x1b\\\x1b]10;?\x07",
        );
        let mixed_out = feed_single_bytes(&mut filter, mixed.as_bytes());
        assert!(mixed_out.events.iter().any(|e| matches!(e, StreamEvent::Cwd(c) if c.path == "/Users/test")));
        assert!(mixed_out.events.iter().any(|e| matches!(e, StreamEvent::Notify(n) if n.source == NotifySource::Osc777)));
        assert!(mixed_out.events.iter().any(|e| matches!(e, StreamEvent::Notify(n) if n.source == NotifySource::Osc99)));
        assert!(mixed_out.events.iter().any(|e| matches!(e, StreamEvent::Osc133(o) if o.from_osc633 && o.kind == Osc133Kind::PromptStart)));
        let default_fg = FilterConfig::default().theme.fg().to_xterm_string();
        assert!(String::from_utf8(mixed_out.local_replies).unwrap().ends_with(&format!("\x1b]10;{default_fg}\x1b\\")));
    }
}
