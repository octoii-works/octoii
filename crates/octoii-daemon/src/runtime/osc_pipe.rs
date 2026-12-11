//! Per-PTY RFC-0000/0001 OSC filtering, HMAC verification, semantic state tracking,
//! and automatic `OSC 133;A/D` foreground state cleanup.

use std::collections::BTreeMap;

use octoii_osc::filter::{FilterConfig, FilterOutput, PtyStreamFilter, StreamEvent};
use octoii_osc::open_osc::{Osc133Kind, Osc7501Payload, Osc7501State, Osc7577Payload};
use octoii_osc::osc7900::{BadgePayload, BadgeTracker, Osc7900Frame, PromptPayload, RegionTracker};
use octoii_osc::osc7901::{DedupeOutcome, Osc7901Deduplicator, Osc7901Message};
use zeroize::Zeroizing;

pub const ENV_OSC7577_TOKEN: &str = "OSC7577_TOKEN";
pub const ENV_OSC7901_TOKEN: &str = "OSC7901_TOKEN";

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
                StreamEvent::Osc133(shell) => {
                    if matches!(
                        shell.kind,
                        Osc133Kind::PromptStart | Osc133Kind::CommandFinished
                    ) {
                        self.clear_foreground_state();
                    }
                }
                StreamEvent::Osc7900(frame) => match frame {
                    Osc7900Frame::Badge(b) => self.badges.apply(b.clone()),
                    Osc7900Frame::Region(r) => {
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

        ProcessedPtyChunk {
            clean_output,
            local_replies,
            signed_messages,
            resume_anchors,
            events,
        }
    }
}
