//! Read-only activity from live local PTY holders, independent of viewer attachment.

use std::{collections::BTreeMap, rc::Weak};

use octoii_core::{
    CallerPrincipal, DriverKind, Operation, ProcInstance, SessionId, TerminalActivity,
    TerminalActivityFrame, TerminalMetadata, TerminalNotice, TerminalShellBoundary,
};
use octoii_term::{
    EngineEvent, TermState,
    vt::{ShellBoundary, TermEvent},
};
use tokio::{
    sync::{Mutex, broadcast},
    task::JoinHandle,
};

use super::{ProcManager, State, terminal};

const ACTIVITY_BUFFER: usize = 128;

pub(super) struct ActivityHub {
    rows: BTreeMap<ProcInstance, Tracked>,
    updates: broadcast::Sender<TerminalActivityFrame>,
}

struct Tracked {
    activity: TerminalActivity,
    task: JoinHandle<()>,
}

impl Drop for Tracked {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Default for ActivityHub {
    fn default() -> Self {
        Self {
            rows: BTreeMap::new(),
            updates: broadcast::channel(ACTIVITY_BUFFER).0,
        }
    }
}

impl ActivityHub {
    fn remove(&mut self, target: ProcInstance) {
        if self.rows.remove(&target).is_some() {
            let _ = self.updates.send(TerminalActivityFrame::Removed(target));
        }
    }

    pub(super) fn working(&self, target: ProcInstance) -> Option<bool> {
        let tracked = self.rows.get(&target)?;
        let activity = &tracked.activity;
        if let Some(status) = &activity.metadata.status {
            return Some(status.state == octoii_core::TerminalProgramState::Working);
        }
        if let Some(progress) = &activity.metadata.progress {
            use octoii_core::TerminalProgressState;
            return Some(matches!(
                progress.state,
                TerminalProgressState::Normal | TerminalProgressState::Indeterminate
            ));
        }
        activity
            .boundary
            .map(|boundary| boundary == TerminalShellBoundary::CommandExecuted)
    }

    fn metadata(&mut self, target: ProcInstance, metadata: TerminalMetadata, reset_boundary: bool) {
        if let Some(row) = self.rows.get_mut(&target)
            && (row.activity.metadata != metadata
                || reset_boundary && row.activity.boundary.is_some())
        {
            row.activity.metadata = metadata;
            if reset_boundary {
                row.activity.boundary = None;
            }
            let _ = self
                .updates
                .send(TerminalActivityFrame::Updated(row.activity.clone()));
        }
    }

    fn boundary(&mut self, target: ProcInstance, boundary: TerminalShellBoundary) {
        if let Some(row) = self.rows.get_mut(&target)
            && row.activity.boundary != Some(boundary)
            && shell_boundary_advances(row.activity.boundary, boundary)
        {
            row.activity.boundary = Some(boundary);
            let _ = self
                .updates
                .send(TerminalActivityFrame::Updated(row.activity.clone()));
        }
    }
}

fn shell_boundary_advances(
    current: Option<TerminalShellBoundary>,
    boundary: TerminalShellBoundary,
) -> bool {
    use TerminalShellBoundary::*;
    // Shells often emit D followed immediately by their next prompt's A/B.
    // Retain a finished command's outcome. A fresh prompt after C alone
    // ends the working state of a command that reported no finish.
    !matches!(
        (current, boundary),
        (Some(CommandFinished { .. }), PromptStart | CommandStart)
    )
}

impl State {
    pub(super) fn track_terminal(
        &mut self,
        target: ProcInstance,
        events: broadcast::Receiver<EngineEvent>,
        now_ms: u64,
    ) {
        let Some(session) = self.activity_session(target, now_ms) else {
            self.terminal_activity.remove(target);
            return;
        };
        let handle = &self.terms[&target].handle;
        if handle.info().state != TermState::Running {
            self.terminal_activity.remove(target);
            return;
        }
        let previous = self.terminal_activity.rows.get(&target);
        let activity = TerminalActivity {
            target,
            session,
            metadata: terminal::metadata(handle),
            boundary: previous.and_then(|row| row.activity.boundary),
        };
        let changed = previous.is_none_or(|row| row.activity != activity);
        let task = tokio::task::spawn_local(collect(self.tool_state.clone(), target, events));
        self.terminal_activity.rows.insert(
            target,
            Tracked {
                activity: activity.clone(),
                task,
            },
        );
        if changed {
            let _ = self
                .terminal_activity
                .updates
                .send(TerminalActivityFrame::Updated(activity));
        }
    }

    fn activity_session(&self, target: ProcInstance, now_ms: u64) -> Option<SessionId> {
        let record = self.kernel.proc(target).ok()?;
        if record.host != self.kernel.host()
            || !matches!(record.driver, DriverKind::Pty { .. })
            || !record.state.accepts_input()
            || !self.terms.contains_key(&target)
        {
            return None;
        }
        self.kernel
            .authorize(
                &CallerPrincipal::human_root(),
                Operation::ReadProc(target),
                now_ms,
            )
            .ok()?;
        Some(record.session_id)
    }

    fn refresh_activity(&mut self, target: ProcInstance, reset_boundary: bool) {
        let metadata = self
            .terms
            .get(&target)
            .map(|terminal| terminal::metadata(&terminal.handle));
        if let Some(metadata) = metadata {
            self.terminal_activity
                .metadata(target, metadata, reset_boundary);
        }
    }
}

impl ProcManager {
    pub(crate) async fn terminal_activity(
        &self,
    ) -> (
        Vec<TerminalActivity>,
        broadcast::Receiver<TerminalActivityFrame>,
    ) {
        let mut state = self.state.lock().await;
        let now_ms = self.now();
        let targets: Vec<_> = state.terminal_activity.rows.keys().copied().collect();
        for target in targets {
            if state.activity_session(target, now_ms).is_some()
                && state.terms[&target].handle.info().state == TermState::Running
            {
                state.refresh_activity(target, false);
            } else {
                state.terminal_activity.remove(target);
            }
        }
        let hub = &state.terminal_activity;
        (
            hub.rows.values().map(|row| row.activity.clone()).collect(),
            hub.updates.subscribe(),
        )
    }
}

async fn collect(
    state: Weak<Mutex<State>>,
    target: ProcInstance,
    mut events: broadcast::Receiver<EngineEvent>,
) {
    loop {
        let event = events.recv().await;
        let Some(state) = state.upgrade() else {
            return;
        };
        let mut state = state.lock().await;
        let Some(session) = state.activity_session(target, state.clock.now_ms()) else {
            state.terminal_activity.remove(target);
            return;
        };
        match event {
            Ok(EngineEvent::Terminal(TermEvent::Notification(notice))) => {
                let _ = state
                    .terminal_activity
                    .updates
                    .send(TerminalActivityFrame::Notification(TerminalNotice {
                        target,
                        session,
                        title: notice.title,
                        body: notice.body,
                    }));
            }
            Ok(EngineEvent::Terminal(TermEvent::ShellBoundary(boundary))) => {
                state.terminal_activity.boundary(
                    target,
                    match boundary {
                        ShellBoundary::PromptStart => TerminalShellBoundary::PromptStart,
                        ShellBoundary::CommandStart => TerminalShellBoundary::CommandStart,
                        ShellBoundary::CommandExecuted => TerminalShellBoundary::CommandExecuted,
                        ShellBoundary::CommandFinished { exit_code } => {
                            TerminalShellBoundary::CommandFinished { exit_code }
                        }
                    },
                );
            }
            Ok(EngineEvent::Terminal(
                TermEvent::StatusChanged(_) | TermEvent::CwdChanged(_) | TermEvent::Progress(_),
            )) => {
                state.refresh_activity(target, false);
            }
            Ok(EngineEvent::ReplayGap(_) | EngineEvent::ScreenGap)
            | Err(broadcast::error::RecvError::Lagged(_)) => {
                if state.terms[&target].handle.info().state != TermState::Running {
                    state.terminal_activity.remove(target);
                    return;
                }
                // The latest metadata survives a gap. Buffered notification
                // edges and an incomplete shell lifecycle do not.
                events = events.resubscribe();
                state.refresh_activity(target, true);
            }
            Ok(EngineEvent::Lifecycle(status)) if status != TermState::Running => {
                state.terminal_activity.remove(target);
                return;
            }
            Err(broadcast::error::RecvError::Closed) => {
                state.terminal_activity.remove(target);
                return;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::ProcId;

    #[tokio::test]
    async fn prompt_ends_working_and_keeps_a_finished_outcome_until_a_gap() {
        let target = ProcInstance {
            proc_id: ProcId([1; 16]),
            instance_gen: 3,
        };
        let mut hub = ActivityHub::default();
        hub.rows.insert(
            target,
            Tracked {
                activity: TerminalActivity {
                    target,
                    session: SessionId([2; 16]),
                    metadata: TerminalMetadata::default(),
                    boundary: None,
                },
                task: tokio::spawn(std::future::pending()),
            },
        );
        let mut updates = hub.updates.subscribe();
        use TerminalShellBoundary::*;
        hub.boundary(target, PromptStart);
        hub.boundary(target, CommandStart);
        hub.boundary(target, CommandExecuted);
        hub.boundary(target, PromptStart);
        hub.boundary(target, CommandExecuted);
        hub.boundary(target, CommandFinished { exit_code: Some(7) });
        hub.boundary(target, PromptStart);
        hub.boundary(target, CommandStart);
        for boundary in [
            PromptStart,
            CommandStart,
            CommandExecuted,
            PromptStart,
            CommandExecuted,
            CommandFinished { exit_code: Some(7) },
        ] {
            assert!(
                matches!(updates.try_recv(), Ok(TerminalActivityFrame::Updated(activity)) if activity.boundary == Some(boundary))
            );
        }
        assert!(matches!(
            updates.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
        hub.metadata(target, TerminalMetadata::default(), true);
        assert!(
            matches!(updates.try_recv(), Ok(TerminalActivityFrame::Updated(activity)) if activity.boundary.is_none())
        );
        hub.metadata(target, TerminalMetadata::default(), true);
        assert!(matches!(
            updates.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }
}
