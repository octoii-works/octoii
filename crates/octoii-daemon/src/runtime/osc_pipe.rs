//! Per-PTY RFC-0000/0001 OSC filtering, HMAC verification, semantic state tracking,
//! and automatic `OSC 133;A/D` foreground state cleanup.

use std::collections::BTreeMap;

use octoii_osc::filter::{DecModeState, FilterConfig, FilterOutput, PtyStreamFilter, StreamEvent};
use octoii_osc::open_osc::{Osc133Kind, Osc7501Payload, Osc7501State, Osc7577Payload};
use octoii_osc::osc7900::{
    BadgePayload, BadgeTracker, Osc7900Frame, PromptPayload, RegionOp, RegionTracker,
};
use octoii_osc::osc7901::{DedupeOutcome, Osc7901Deduplicator, Osc7901Message};
use octoii_stream::checkpoint::VtModeBits;
use zeroize::Zeroizing;

pub const ENV_OSC7577_TOKEN: &str = "OSC7577_TOKEN";
pub const ENV_OSC7901_TOKEN: &str = "OSC7901_TOKEN";
const MAX_SEMANTIC_SLICE_BYTES: usize = 64 * 1024;

/// Strips Tier 0 HMAC tokens before spawning untrusted child tools (RFC-0000 §2 / RFC-0001 §4).
pub fn strip_tier0_tokens(env: &mut BTreeMap<String, String>) {
    env.remove(ENV_OSC7577_TOKEN);
    env.remove(ENV_OSC7901_TOKEN);
}

/// Generates a 64-char hex cryptographically random per-PTY token.
pub fn generate_pty_token() -> Zeroizing<String> {
    let bytes: [u8; 32] = rand::random();
    Zeroizing::new(hex::encode(bytes))
}

/// Processed PTY output frame plus deduplicated semantic state updates.
#[derive(Debug, Default)]
pub struct ProcessedPtyChunk {
    /// Clean byte stream safe for scrollback & clients (`OSC 7577`/`7901` & `OSC 52;?` stripped).
    pub clean_output: Vec<u8>,
    /// Bucket A local replies that must be written back to PTY master immediately.
    pub local_replies: Vec<u8>,
    /// Verified and deduplicated `OSC 7901` outbound messages (only New/Updated/Deleted).
    pub signed_messages: Vec<(Osc7901Message, DedupeOutcome)>,
    /// Verified `OSC 7577` resume anchors observed in this chunk.
    pub resume_anchors: Vec<Osc7577Payload>,
    /// All raw typed `StreamEvent`s emitted by the 4-bucket filter.
    pub events: Vec<StreamEvent>,
}

/// Stateful per-PTY semantic session combining `PtyStreamFilter`, `BadgeTracker`,
/// `RegionTracker`, `Osc7901Deduplicator`, and `OSC 133` zombie-state cleanup.
pub struct PtyOscSession {
    filter: PtyStreamFilter,
    badges: BadgeTracker,
    regions: RegionTracker,
    deduper: Osc7901Deduplicator,
    status: Option<Osc7501Payload>,
    prompt: Option<PromptPayload>,
    last_resume: Option<Osc7577Payload>,
    capturing_cmd: bool,
    active_cmd_buf: Vec<u8>,
    last_command_output: Option<String>,
    last_command_exit_code: Option<i32>,
    active_region_buf: Vec<u8>,
    last_region_output: Option<String>,
    osc7577_token: Zeroizing<String>,
    osc7901_token: Zeroizing<String>,
}

impl PtyOscSession {
    pub fn new(version: impl Into<String>) -> Self {
        let osc7577_token = generate_pty_token();
        let osc7901_token = generate_pty_token();
        let filter = PtyStreamFilter::new(FilterConfig {
            osc7577_token: Some(osc7577_token.as_bytes().to_vec()),
            osc7901_token: Some(osc7901_token.as_bytes().to_vec()),
            version: version.into(),
            ..FilterConfig::default()
        });
        Self {
            filter,
            badges: BadgeTracker::new(),
            regions: RegionTracker::new(),
            deduper: Osc7901Deduplicator::new(),
            status: None,
            prompt: None,
            last_resume: None,
            capturing_cmd: false,
            active_cmd_buf: Vec::new(),
            last_command_output: None,
            last_command_exit_code: None,
            active_region_buf: Vec::new(),
            last_region_output: None,
            osc7577_token,
            osc7901_token,
        }
    }

    /// Creates a sandboxed PTY filter session with NO Tier-0 HMAC tokens (rejects all
    /// `OSC 7577`/`7901` while still enforcing 4-bucket filtering, Bucket A replies, and
    /// `OSC 52;?` blocking).
    pub fn new_sandboxed(version: impl Into<String>) -> Self {
        let filter = PtyStreamFilter::new(FilterConfig {
            osc7577_token: None,
            osc7901_token: None,
            version: version.into(),
            ..FilterConfig::default()
        });
        Self {
            filter,
            badges: BadgeTracker::new(),
            regions: RegionTracker::new(),
            deduper: Osc7901Deduplicator::new(),
            status: None,
            prompt: None,
            last_resume: None,
            capturing_cmd: false,
            active_cmd_buf: Vec::new(),
            last_command_output: None,
            last_command_exit_code: None,
            active_region_buf: Vec::new(),
            last_region_output: None,
            osc7577_token: Zeroizing::new(String::new()),
            osc7901_token: Zeroizing::new(String::new()),
        }
    }

    /// Returns the `(OSC7577_TOKEN, OSC7901_TOKEN)` environment bindings for PTY spawn.
    pub fn env_tokens(&self) -> [(&'static str, &str); 2] {
        [
            (ENV_OSC7577_TOKEN, self.osc7577_token.as_str()),
            (ENV_OSC7901_TOKEN, self.osc7901_token.as_str()),
        ]
    }

    pub fn in_alt_screen(&self) -> bool {
        self.filter.in_alt_screen()
    }

    pub fn bracketed_paste(&self) -> bool {
        self.filter.bracketed_paste()
    }

    pub fn sync_output(&self) -> bool {
        self.filter.sync_output()
    }

    pub fn vt_modes(&self) -> VtModeBits {
        VtModeBits {
            alt_screen: self.filter.in_alt_screen(),
            bracketed_paste: self.filter.bracketed_paste(),
            sync_output: self.filter.sync_output(),
            sgr_mouse_1006: self.filter.dec_modes().get(1006) == DecModeState::Set,
            termios_echo: true,
        }
    }

    pub fn last_command_output(&self) -> Option<&str> {
        self.last_command_output.as_deref()
    }

    pub fn last_command_exit_code(&self) -> Option<i32> {
        self.last_command_exit_code
    }

    pub fn last_region_output(&self) -> Option<&str> {
        self.last_region_output.as_deref()
    }

    pub fn badges(&self) -> &[BadgePayload] {
        self.badges.badges()
    }

    pub fn status(&self) -> Option<&Osc7501Payload> {
        self.status.as_ref()
    }

    pub fn active_prompt(&self) -> Option<&PromptPayload> {
        self.prompt.as_ref()
    }

    pub fn last_resume(&self) -> Option<&Osc7577Payload> {
        self.last_resume.as_ref()
    }

    /// Clears transient foreground status/badges/prompt on command finish or process exit.
    pub fn clear_foreground_state(&mut self) {
        self.status = None;
        self.prompt = None;
        self.badges.clear_command_scoped();
        let _ = self.regions.close_all();
    }

    /// Validates an interactive `OSC 7900 prompt` action against `expected_prompt_id` (anti-race).
    pub fn validate_prompt_click(&mut self, expected_prompt_id: &str) -> bool {
        match &self.prompt {
            Some(p) if p.id == expected_prompt_id => {
                self.prompt = None;
                true
            }
            _ => false,
        }
    }

    /// Destroys any active `OSC 7900 prompt` on manual human keystroke (RFC-0001 §2.3).
    pub fn clear_active_prompt(&mut self) {
        self.prompt = None;
    }

    /// Feeds raw PTY master output bytes through the 4-bucket filter and updates semantic state.
    pub fn feed(&mut self, raw: &[u8]) -> ProcessedPtyChunk {
        let FilterOutput {
            clean_output,
            local_replies,
            events,
        } = self.filter.feed(raw);

        let mut signed_messages = Vec::new();
        let mut resume_anchors = Vec::new();

        let mut saw_cmd_start = false;
        let mut saw_cmd_finish = false;
        let mut saw_region_start = false;
        let mut saw_region_end = false;

        for ev in &events {
            match ev {
                StreamEvent::Osc7501(st) => {
                    if st.state == Osc7501State::Clear {
                        self.status = None;
                    } else {
                        self.status = Some(st.clone());
                    }
                }
                StreamEvent::Osc7577(anchor) => {
                    self.last_resume = Some(anchor.clone());
                    resume_anchors.push(anchor.clone());
                }
                StreamEvent::Osc133(shell) => match shell.kind {
                    Osc133Kind::CommandExecuted => {
                        self.capturing_cmd = true;
                        self.active_cmd_buf.clear();
                        saw_cmd_start = true;
                    }
                    Osc133Kind::CommandFinished => {
                        self.last_command_exit_code = shell.exit_code;
                        saw_cmd_finish = true;
                        self.clear_foreground_state();
                    }
                    Osc133Kind::PromptStart => {
                        self.clear_foreground_state();
                    }
                    Osc133Kind::CommandStart => {}
                },
                StreamEvent::Osc7900(frame) => match frame {
                    Osc7900Frame::Badge(b) => self.badges.apply(b.clone()),
                    Osc7900Frame::Region(r) => {
                        match r.op {
                            RegionOp::Start => {
                                if self.regions.depth() == 0 {
                                    self.active_region_buf.clear();
                                }
                                saw_region_start = true;
                            }
                            RegionOp::End => {
                                saw_region_end = true;
                            }
                        }
                        let _ = self.regions.apply(r);
                    }
                    Osc7900Frame::Prompt(p) => {
                        if matches!(p.op, octoii_osc::osc7900::PromptOp::Clear) {
                            if p.id.is_empty()
                                || self.prompt.as_ref().is_some_and(|cur| cur.id == p.id)
                            {
                                self.prompt = None;
                            }
                        } else {
                            self.prompt = Some(p.clone());
                        }
                    }
                    Osc7900Frame::Unknown { .. } => {}
                },
                StreamEvent::Osc7901(msg) => {
                    let outcome = self.deduper.check_and_record(msg);
                    if outcome != DedupeOutcome::Duplicate {
                        signed_messages.push((msg.clone(), outcome));
                    }
                }
                _ => {}
            }
        }

        // Capture clean output inside active `OSC 133;C..D` command or `OSC 7900 region` slices.
        if !clean_output.is_empty() {
            if self.capturing_cmd || saw_cmd_start {
                append_capped(&mut self.active_cmd_buf, &clean_output, MAX_SEMANTIC_SLICE_BYTES);
            }
            if self.regions.depth() > 0 || saw_region_start || saw_region_end {
                append_capped(
                    &mut self.active_region_buf,
                    &clean_output,
                    MAX_SEMANTIC_SLICE_BYTES,
                );
            }
        }
        if saw_cmd_finish {
            if !self.active_cmd_buf.is_empty() {
                self.last_command_output = Some(strip_terminal_escapes(&self.active_cmd_buf));
                self.active_cmd_buf.clear();
            }
            self.capturing_cmd = false;
        }
        if saw_region_end && self.regions.depth() == 0 && !self.active_region_buf.is_empty() {
            let cleaned = strip_terminal_escapes(&self.active_region_buf);
            if !cleaned.is_empty() {
                self.last_region_output = Some(cleaned);
            }
            self.active_region_buf.clear();
        }

        ProcessedPtyChunk {
            clean_output,
            local_replies,
            signed_messages,
            resume_anchors,
            events,
        }
    }
}

fn append_capped(buf: &mut Vec<u8>, bytes: &[u8], cap: usize) {
    if buf.len() >= cap {
        return;
    }
    let take = (cap - buf.len()).min(bytes.len());
    buf.extend_from_slice(&bytes[..take]);
}

/// Strips ANSI CSI (`ESC [ ...`) and OSC (`ESC ] ... BEL/ST`) sequences so semantic slices
/// (`--last-cmd` / `--last-block`) return clean human/agent-readable UTF-8 text.
fn strip_terminal_escapes(bytes: &[u8]) -> String {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b']' => {
                    i += 2;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                    continue;
                }
                b'[' => {
                    i += 2;
                    while i < bytes.len() {
                        let b = bytes[i];
                        i += 1;
                        if (0x40..=0x7e).contains(&b) {
                            break;
                        }
                    }
                    continue;
                }
                _ => {}
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_osc133_command_slice_osc7900_region_slice_and_vt_modes() {
        let mut sess = PtyOscSession::new("0.0.1");
        // Enable bracketed paste (2004) + SGR mouse (1006)
        sess.feed(b"\x1b[?2004h\x1b[?1006h");
        let modes = sess.vt_modes();
        assert!(modes.bracketed_paste);
        assert!(modes.sgr_mouse_1006);
        assert!(!modes.alt_screen);

        // OSC 133;C ... output ... OSC 133;D;0
        sess.feed(b"\x1b]133;C\x07");
        sess.feed(b"build succeeded\n");
        sess.feed(b"\x1b]133;D;0\x07");
        assert_eq!(sess.last_command_output(), Some("build succeeded\n"));
        assert_eq!(sess.last_command_exit_code(), Some(0));

        // OSC 7900 region start ... body ... end (RFC-0001 `:` KV delimiter)
        sess.feed(b"\x1b]7900;t=region:op=start:id=r1:kind=diff\x07");
        sess.feed(b"+added line\n");
        sess.feed(b"\x1b]7900;t=region:op=end:id=r1\x07");
        assert_eq!(sess.last_region_output(), Some("+added line\n"));
    }
}
