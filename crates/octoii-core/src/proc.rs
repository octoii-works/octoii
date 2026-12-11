//! RFC-0002 §1.1, §1.3 & §3: Process I/O, lifecycle, `ExitReason`, `SizeOwnerQueue`,
//! O(depth) `WaitGraph` `EDEADLK` cycle detector, and 3-level `PressurePolicy`.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use crate::{ProcId, ProcInstance, PtySize, TerminalAttachmentId};

use super::error::KernelError;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopSignal {
    Interrupt,
    #[default]
    Terminate,
    Kill,
}

/// UTF-8 byte offset span `[start, end)` of a match inside [`GrepMatch::text`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GrepSpan {
    pub start: u32,
    pub end: u32,
}

/// Structured server-side scrollback search query (`proc.grep`).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GrepQuery {
    pub pattern: String,
    /// When `true`, interpret `pattern` as a regular expression; when `false`, escape as literal text.
    #[serde(default)]
    pub regex: bool,
    #[serde(default)]
    pub case_insensitive: bool,
    /// When `true` and `case_insensitive` is `false`, match case-insensitively if `pattern` has no uppercase characters.
    #[serde(default)]
    pub smart_case: bool,
    /// Match whole word boundaries (`\b(?:...)\b`).
    #[serde(default)]
    pub word: bool,
    /// Invert matching (`grep -v`), returning lines that do NOT match `pattern`.
    #[serde(default)]
    pub invert_match: bool,
    /// Number of surrounding lines to include before each match (clamped `<= 10`).
    #[serde(default)]
    pub context_before: u8,
    /// Number of surrounding lines to include after each match (clamped `<= 10`).
    #[serde(default)]
    pub context_after: u8,
    /// Maximum number of matched lines returned (clamped `1..=500`).
    #[serde(default = "default_grep_max_matches")]
    pub max_matches: u16,
}

const fn default_grep_max_matches() -> u16 {
    100
}

impl GrepQuery {
    pub fn literal(pattern: impl Into<String>) -> Self {
        Self {
            pattern: pattern.into(),
            regex: false,
            case_insensitive: false,
            smart_case: false,
            word: false,
            invert_match: false,
            context_before: 0,
            context_after: 0,
            max_matches: default_grep_max_matches(),
        }
    }

    pub fn regex(pattern: impl Into<String>) -> Self {
        Self {
            regex: true,
            ..Self::literal(pattern)
        }
    }
}

/// Single line returned by `proc.grep`, including whether it is a match or context line
/// and exact UTF-8 byte spans for client-side highlighting.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GrepMatch {
    pub line: u64,
    pub text: String,
    #[serde(default = "default_true")]
    pub is_match: bool,
    #[serde(default)]
    pub spans: Vec<GrepSpan>,
}

const fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProcReadSnapshot {
    pub target: ProcInstance,
    pub cols: u16,
    pub rows: u16,
    pub in_alt_screen: bool,
    pub visible_text: String,
    pub history_tail: Option<String>,
    pub last_resume_tool: Option<String>,
    pub last_resume_id: Option<String>,
    /// Bounded output captured between the most recent `OSC 133;C` and `OSC 133;D` markers (`--last-cmd`).
    #[serde(default)]
    pub last_command_output: Option<String>,
    /// Exit code reported by the most recent `OSC 133;D;<code>` marker.
    #[serde(default)]
    pub last_command_exit_code: Option<i32>,
    /// Bounded output captured inside the most recent completed `OSC 7900 region` (`--last-block`).
    #[serde(default)]
    pub last_region_output: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcIo {
    #[default]
    Pty,
    Pipe,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParentExitPolicy {
    /// Atomically terminate child subtree when parent exits or crashes (default for Proc-spawned children).
    CascadeStop,
    /// Survive parent exit independently (default for human-created sibling panes or `--detach`).
    Detached,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExitReason {
    Code(i32),
    Signal(i32),
    OomKilled,
    HostPressureKilled,
    BudgetExceeded,
    StoppedByCaller,
    Lost,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockedKind {
    Permission,
    Question,
    Auth,
    /// Projected directly by Ring 0 when frozen via `proc.pause` or host pressure guard.
    ResourcePaused,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcActivity {
    Idle,
    Working { progress: Option<u8> },
    Blocked { kind: BlockedKind, summary: String },
    Done,
    Error { summary: String },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SizeClaimMode {
    /// Become owner if vacant; otherwise queue politely without disrupting the active owner.
    Request,
    /// Explicitly preempt the current owner (old owner yields; prevents SIGWINCH ping-pong).
    Take,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SizeOwnerSnapshot {
    pub owner: Option<TerminalAttachmentId>,
    pub size_epoch: u64,
    pub size: PtySize,
}

/// Per-Proc PTY `Size Owner` arbitration queue decoupled from writable input (`proc.attach`).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct SizeOwnerQueue {
    owner: Option<TerminalAttachmentId>,
    size_epoch: u64,
    size: PtySize,
    waiters: VecDeque<(TerminalAttachmentId, PtySize)>,
}

impl SizeOwnerQueue {
    pub fn new(initial_size: PtySize) -> Self {
        Self {
            owner: None,
            size_epoch: 0,
            size: initial_size,
            waiters: VecDeque::new(),
        }
    }

    pub fn snapshot(&self) -> SizeOwnerSnapshot {
        SizeOwnerSnapshot {
            owner: self.owner,
            size_epoch: self.size_epoch,
            size: self.size,
        }
    }

    /// Claims or requests size ownership. Read-only attachments (`writable == false`) are rejected with `EPERM`.
    /// Returns `Ok((snapshot, pty_resized))`.
    pub fn claim(
        &mut self,
        attachment: TerminalAttachmentId,
        writable: bool,
        mode: SizeClaimMode,
        size: PtySize,
    ) -> Result<(SizeOwnerSnapshot, bool), KernelError> {
        if !writable {
            return Err(KernelError::eperm(
                "read-only attachment cannot claim PTY size ownership",
            ));
        }
        if !size.is_valid() {
            return Err(KernelError::einternal("invalid PTY size"));
        }

        // Already the active owner: update size cleanly without bumping epoch unless needed.
        if self.owner == Some(attachment) {
            let resized = self.size != size;
            self.size = size;
            return Ok((self.snapshot(), resized));
        }

        match (self.owner, mode) {
            (None, _) => {
                self.waiters.retain(|(id, _)| *id != attachment);
                self.owner = Some(attachment);
                self.size_epoch += 1;
                let resized = self.size != size;
                self.size = size;
                Ok((self.snapshot(), resized))
            }
            (Some(_), SizeClaimMode::Request) => {
                // Queue politely (update stored preferred size if already queued).
                if let Some((_, queued_size)) = self.waiters.iter_mut().find(|(id, _)| *id == attachment)
                {
                    *queued_size = size;
                } else {
                    self.waiters.push_back((attachment, size));
                }
                Ok((self.snapshot(), false))
            }
            (Some(_old_owner), SizeClaimMode::Take) => {
                // Preempt immediately; old owner yields without re-queuing to prevent SIGWINCH ping-pong.
                self.waiters.retain(|(id, _)| *id != attachment);
                self.owner = Some(attachment);
                self.size_epoch += 1;
                let resized = self.size != size;
                self.size = size;
                Ok((self.snapshot(), resized))
            }
        }
    }

    /// Releases ownership or removes from wait queue (called on blur, background, or disconnect).
    /// Automatically promotes the head waiter and reports whether the PTY should resize.
    pub fn release(&mut self, attachment: TerminalAttachmentId) -> (SizeOwnerSnapshot, bool) {
        self.waiters.retain(|(id, _)| *id != attachment);
        if self.owner != Some(attachment) {
            return (self.snapshot(), false);
        }
        if let Some((next_owner, next_size)) = self.waiters.pop_front() {
            self.owner = Some(next_owner);
            self.size_epoch += 1;
            let resized = self.size != next_size;
            self.size = next_size;
            (self.snapshot(), resized)
        } else {
            self.owner = None;
            self.size_epoch += 1;
            (self.snapshot(), false)
        }
    }
}

/// Directed wait-for graph for `proc.send --wait` enforcing O(depth) deadlock rejection (`EDEADLK`).
#[derive(Clone, Debug, Default)]
pub struct WaitGraph {
    edges: BTreeMap<ProcId, BTreeSet<ProcId>>,
}

impl WaitGraph {
    /// Registers that `waiter` is waiting on all `targets`.
    /// Rejects self-wait or any cycle (`A -> ... -> A`) atomically with `EDEADLK` without mutating state.
    pub fn register_wait(
        &mut self,
        waiter: ProcId,
        targets: impl IntoIterator<Item = ProcId>,
    ) -> Result<(), KernelError> {
        let target_set: BTreeSet<ProcId> = targets.into_iter().collect();
        if target_set.is_empty() {
            return Ok(());
        }
        if target_set.contains(&waiter) {
            return Err(KernelError::edeadlk("process cannot wait on itself"));
        }
        // DFS/BFS from every proposed target to check if `waiter` is reachable.
        let mut stack: Vec<ProcId> = target_set.iter().copied().collect();
        let mut visited = BTreeSet::new();
        while let Some(node) = stack.pop() {
            if !visited.insert(node) {
                continue;
            }
            if let Some(next_targets) = self.edges.get(&node) {
                if next_targets.contains(&waiter) {
                    return Err(KernelError::edeadlk(
                        "wait dependency would create a deadlock cycle",
                    ));
                }
                for &next in next_targets {
                    if !visited.contains(&next) {
                        stack.push(next);
                    }
                }
            }
        }
        self.edges.entry(waiter).or_default().extend(target_set);
        Ok(())
    }

    pub fn clear_waiter(&mut self, waiter: ProcId) {
        self.edges.remove(&waiter);
    }

    pub fn remove_proc(&mut self, proc_id: ProcId) {
        self.edges.remove(&proc_id);
        for targets in self.edges.values_mut() {
            targets.remove(&proc_id);
        }
        self.edges.retain(|_, targets| !targets.is_empty());
    }
}

/// RFC-0002 §1.1: Normalized 3-level host resource pressure state.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PressureLevel {
    #[default]
    Normal,
    Elevated,
    Critical,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PressureResource {
    CpuIo,
    Memory,
    Disk,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PressureAction {
    None,
    NotifyAndBackoff,
    Freeze(ProcId),
    Kill(ProcId),
    PauseNonCriticalWrites,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcResourceUsage {
    pub proc_id: ProcId,
    pub rss_bytes: u64,
    pub cpu_permille: u32,
    pub focused: bool,
    pub paused: bool,
}

/// Deterministic Ring 0 host-pressure defense decision:
/// - `Normal` -> `None`
/// - `Elevated` -> `NotifyAndBackoff`
/// - `Critical` + `Disk` -> `PauseNonCriticalWrites` (protects WAL integrity)
/// - `Critical` + `CpuIo` -> freeze heaviest non-paused unfocused background `Proc` (falls back to heaviest non-paused)
/// - `Critical` + `Memory` -> kill heaviest unfocused background `Proc` ONLY (never auto-kills focused interactive terminal)
pub fn decide_pressure_action(
    level: PressureLevel,
    resource: PressureResource,
    notify_only: bool,
    procs: &[ProcResourceUsage],
) -> PressureAction {
    match level {
        PressureLevel::Normal => PressureAction::None,
        PressureLevel::Elevated => PressureAction::NotifyAndBackoff,
        PressureLevel::Critical if notify_only => PressureAction::NotifyAndBackoff,
        PressureLevel::Critical => match resource {
            PressureResource::Disk => PressureAction::PauseNonCriticalWrites,
            PressureResource::CpuIo => {
                let victim = procs
                    .iter()
                    .filter(|p| !p.paused && !p.focused)
                    .max_by_key(|p| (p.cpu_permille, p.rss_bytes))
                    .or_else(|| {
                        procs
                            .iter()
                            .filter(|p| !p.paused)
                            .max_by_key(|p| (p.cpu_permille, p.rss_bytes))
                    });
                match victim {
                    Some(v) => PressureAction::Freeze(v.proc_id),
                    None => PressureAction::NotifyAndBackoff,
                }
            }
            PressureResource::Memory => {
                // Never auto-kill a human-focused interactive terminal.
                let victim = procs
                    .iter()
                    .filter(|p| !p.focused)
                    .max_by_key(|p| (p.rss_bytes, p.cpu_permille));
                match victim {
                    Some(v) => PressureAction::Kill(v.proc_id),
                    None => PressureAction::NotifyAndBackoff,
                }
            }
        },
    }
}
