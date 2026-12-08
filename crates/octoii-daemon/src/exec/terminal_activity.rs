//! Read-only activity from live local PTY holders, independent of viewer attachment.

use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock, Weak},
};

use octoii_core::{
    CallerPrincipal, DriverKind, Operation, ProcInstance, SessionId, TerminalActivity,
    TerminalActivityFrame, TerminalMetadata, TerminalNotice, TerminalShellBoundary,
};
use octoii_runtime::HostClock;
use octoii_term::{
    EngineEvent, TermState,
    vt::{ShellBoundary, TermEvent},
};
use tokio::{sync::broadcast, task::JoinHandle};

use crate::kernel_auth::KernelAuth;

use super::{
    ExecContext, HeldTerminal, LocalProcState, ProcManager, handles::ExecutionTable, terminal,
};

const ACTIVITY_BUFFER: usize = 128;

#[derive(Clone)]
pub(super) struct ActivityHub(Arc<ActivityState>);

struct ActivityState {
    rows: RwLock<BTreeMap<ProcInstance, Tracked>>,
    updates: broadcast::Sender<TerminalActivityFrame>,
}

struct ActivityLease {
    target: ProcInstance,
    session: SessionId,
    binding: LocalProcState,
}

struct Tracked {
    lease: Arc<ActivityLease>,
    activity: TerminalActivity,
    task: JoinHandle<()>,
}

impl Tracked {
    fn matches(&self, lease: &Arc<ActivityLease>) -> bool {
        Arc::ptr_eq(&self.lease, lease)
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Default for ActivityHub {
    fn default() -> Self {
        Self(Arc::new(ActivityState {
            rows: RwLock::default(),
            updates: broadcast::channel(ACTIVITY_BUFFER).0,
        }))
    }
}

impl ActivityHub {
    fn install(&self, lease: Arc<ActivityLease>, metadata: TerminalMetadata, task: JoinHandle<()>) {
        let replaced = {
            let mut rows = self.0.rows.write().expect("terminal activity write");
            let previous = rows.get(&lease.target);
            let activity = TerminalActivity {
                target: lease.target,
                session: lease.session,
                metadata,
                boundary: previous
                    .filter(|row| {
                        row.lease.binding == lease.binding && row.lease.session == lease.session
                    })
                    .and_then(|row| row.activity.boundary),
            };
            let changed = previous.is_none_or(|row| row.activity != activity);
            let replaced = rows.insert(
                lease.target,
                Tracked {
                    lease,
                    activity: activity.clone(),
                    task,
                },
            );
            if changed {
                let _ = self
                    .0
                    .updates
                    .send(TerminalActivityFrame::Updated(activity));
            }
            replaced
        };
        drop(replaced);
    }

    fn clear(&self, target: ProcInstance) {
        let lease = self
            .0
            .rows
            .read()
            .expect("terminal activity read")
            .get(&target)
            .map(|row| row.lease.clone());
        if let Some(lease) = lease {
            self.remove(&lease);
        }
    }

    fn remove(&self, lease: &Arc<ActivityLease>) {
        let removed = {
            let mut rows = self.0.rows.write().expect("terminal activity write");
            if rows
                .get(&lease.target)
                .is_some_and(|row| row.matches(lease))
            {
                let removed = rows.remove(&lease.target);
                let _ = self
                    .0
                    .updates
                    .send(TerminalActivityFrame::Removed(lease.target));
                removed
            } else {
                None
            }
        };
        drop(removed);
    }

    fn leases(&self) -> Vec<Arc<ActivityLease>> {
        self.0
            .rows
            .read()
            .expect("terminal activity read")
            .values()
            .map(|row| row.lease.clone())
            .collect()
    }

    fn subscribe(
        &self,
    ) -> (
        Vec<TerminalActivity>,
        broadcast::Receiver<TerminalActivityFrame>,
    ) {
        let rows = self.0.rows.read().expect("terminal activity read");
        (
            rows.values().map(|row| row.activity.clone()).collect(),
            self.0.updates.subscribe(),
        )
    }

    pub(super) fn working(&self, target: ProcInstance) -> Option<bool> {
        let rows = self.0.rows.read().expect("terminal activity read");
        let activity = &rows.get(&target)?.activity;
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

    fn metadata(
        &self,
        lease: &Arc<ActivityLease>,
        metadata: TerminalMetadata,
        reset_boundary: bool,
    ) {
        let mut rows = self.0.rows.write().expect("terminal activity write");
        if let Some(row) = rows.get_mut(&lease.target).filter(|row| row.matches(lease))
            && (row.activity.metadata != metadata
                || reset_boundary && row.activity.boundary.is_some())
        {
            row.activity.metadata = metadata;
            if reset_boundary {
                row.activity.boundary = None;
            }
            let _ = self
                .0
                .updates
                .send(TerminalActivityFrame::Updated(row.activity.clone()));
        }
    }

    fn boundary(&self, lease: &Arc<ActivityLease>, boundary: TerminalShellBoundary) {
        let mut rows = self.0.rows.write().expect("terminal activity write");
        if let Some(row) = rows.get_mut(&lease.target).filter(|row| row.matches(lease))
            && row.activity.boundary != Some(boundary)
            && shell_boundary_advances(row.activity.boundary, boundary)
        {
            row.activity.boundary = Some(boundary);
            let _ = self
                .0
                .updates
                .send(TerminalActivityFrame::Updated(row.activity.clone()));
        }
    }

    fn notice(&self, lease: &Arc<ActivityLease>, notice: TerminalNotice) {
        let rows = self.0.rows.read().expect("terminal activity read");
        if rows
            .get(&lease.target)
            .is_some_and(|row| row.matches(lease))
        {
            let _ = self
                .0
                .updates
                .send(TerminalActivityFrame::Notification(notice));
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

struct TerminalScope {
    kernel: KernelAuth,
    executions: ExecutionTable,
    clock: HostClock,
}

impl TerminalScope {
    fn terminal(&self, target: ProcInstance, now_ms: u64) -> Option<(SessionId, HeldTerminal)> {
        let session = self.kernel.inspect(|kernel| {
            let record = kernel.proc(target).ok()?;
            if record.host != kernel.host()
                || !matches!(record.driver, DriverKind::Pty { .. })
                || !record.state.accepts_input()
            {
                return None;
            }
            kernel
                .authorize(
                    &CallerPrincipal::human_root(),
                    Operation::ReadProc(target),
                    now_ms,
                )
                .ok()?;
            Some(record.session_id)
        })?;
        Some((session, self.executions.terminal(target)?))
    }

    fn current(&self, lease: &ActivityLease) -> Option<HeldTerminal> {
        let (session, terminal) = self.terminal(lease.target, self.clock.now_ms())?;
        (session == lease.session && terminal.binding == lease.binding).then_some(terminal)
    }
}

impl ExecContext {
    fn activity_scope(&self) -> TerminalScope {
        TerminalScope {
            kernel: self.kernel.clone(),
            executions: self.executions.clone(),
            clock: self.clock.clone(),
        }
    }

    pub(super) fn track_terminal(
        &self,
        target: ProcInstance,
        events: broadcast::Receiver<EngineEvent>,
        now_ms: u64,
    ) {
        let scope = self.activity_scope();
        let Some((session, terminal)) = scope
            .terminal(target, now_ms)
            .filter(|(_, terminal)| terminal.handle.info().state == TermState::Running)
        else {
            self.terminal_activity.clear(target);
            return;
        };
        let metadata = terminal::metadata(&terminal.handle);
        let lease = Arc::new(ActivityLease {
            target,
            session,
            binding: terminal.binding,
        });
        let task = tokio::task::spawn_local(collect(
            Arc::downgrade(&self.terminal_activity.0),
            lease.clone(),
            scope,
            events,
        ));
        self.terminal_activity.install(lease, metadata, task);
    }
}

impl ProcManager {
    pub(crate) async fn terminal_activity(
        &self,
    ) -> (
        Vec<TerminalActivity>,
        broadcast::Receiver<TerminalActivityFrame>,
    ) {
        let (hub, scope) = {
            let state = self.state.clone();
            (state.terminal_activity.clone(), state.activity_scope())
        };
        for lease in hub.leases() {
            if let Some(terminal) = scope
                .current(&lease)
                .filter(|terminal| terminal.handle.info().state == TermState::Running)
            {
                hub.metadata(&lease, terminal::metadata(&terminal.handle), false);
            } else {
                hub.remove(&lease);
            }
        }
        hub.subscribe()
    }
}

async fn collect(
    hub: Weak<ActivityState>,
    lease: Arc<ActivityLease>,
    scope: TerminalScope,
    mut events: broadcast::Receiver<EngineEvent>,
) {
    loop {
        let event = events.recv().await;
        let Some(hub) = hub.upgrade().map(ActivityHub) else {
            return;
        };
        let Some(terminal) = scope.current(&lease) else {
            hub.remove(&lease);
            return;
        };
        match event {
            Ok(EngineEvent::Terminal(TermEvent::Notification(notice))) => {
                hub.notice(
                    &lease,
                    TerminalNotice {
                        target: lease.target,
                        session: lease.session,
                        title: notice.title,
                        body: notice.body,
                    },
                );
            }
            Ok(EngineEvent::Terminal(TermEvent::ShellBoundary(boundary))) => {
                hub.boundary(
                    &lease,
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
                hub.metadata(&lease, terminal::metadata(&terminal.handle), false);
            }
            Ok(EngineEvent::ReplayGap(_) | EngineEvent::ScreenGap)
            | Err(broadcast::error::RecvError::Lagged(_)) => {
                if terminal.handle.info().state != TermState::Running {
                    hub.remove(&lease);
                    return;
                }
                // Keep the current metadata and discard transient edges after a gap.
                events = events.resubscribe();
                hub.metadata(&lease, terminal::metadata(&terminal.handle), true);
            }
            Ok(EngineEvent::Lifecycle(status)) if status != TermState::Running => {
                hub.remove(&lease);
                return;
            }
            Err(broadcast::error::RecvError::Closed) => {
                hub.remove(&lease);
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

    fn fixture_lease(target: ProcInstance, holder_gen: u64) -> Arc<ActivityLease> {
        Arc::new(ActivityLease {
            target,
            session: SessionId([2; 16]),
            binding: LocalProcState {
                instance: target,
                pid: 100,
                start_time: 1,
                holder_gen,
                holder_socket_path: "/fixture".into(),
                terminal_id: 2,
            },
        })
    }

    #[tokio::test]
    async fn prompt_ends_working_and_keeps_a_finished_outcome_until_a_gap() {
        let target = ProcInstance {
            proc_id: ProcId([1; 16]),
            instance_gen: 3,
        };
        let hub = ActivityHub::default();
        let lease = fixture_lease(target, 1);
        hub.install(
            lease.clone(),
            TerminalMetadata::default(),
            tokio::spawn(std::future::pending()),
        );
        let (_, mut updates) = hub.subscribe();
        use TerminalShellBoundary::*;
        hub.boundary(&lease, PromptStart);
        hub.boundary(&lease, CommandStart);
        hub.boundary(&lease, CommandExecuted);
        hub.boundary(&lease, PromptStart);
        hub.boundary(&lease, CommandExecuted);
        hub.boundary(&lease, CommandFinished { exit_code: Some(7) });
        hub.boundary(&lease, PromptStart);
        hub.boundary(&lease, CommandStart);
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
        hub.metadata(&lease, TerminalMetadata::default(), true);
        assert!(
            matches!(updates.try_recv(), Ok(TerminalActivityFrame::Updated(activity)) if activity.boundary.is_none())
        );
        hub.metadata(&lease, TerminalMetadata::default(), true);
        assert!(matches!(
            updates.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }

    #[tokio::test]
    async fn a_replaced_collector_cannot_update_or_remove_the_current_activity() {
        let target = ProcInstance {
            proc_id: ProcId([1; 16]),
            instance_gen: 3,
        };
        let hub = ActivityHub::default();
        let stale = fixture_lease(target, 1);
        let current = fixture_lease(target, 1);
        hub.install(
            stale.clone(),
            TerminalMetadata::default(),
            tokio::spawn(std::future::pending()),
        );
        hub.clone().install(
            current.clone(),
            TerminalMetadata::default(),
            tokio::spawn(std::future::pending()),
        );
        let (rows, mut events) = hub.subscribe();
        assert_eq!(rows.len(), 1);
        hub.boundary(&stale, TerminalShellBoundary::CommandExecuted);
        hub.remove(&stale);
        assert!(matches!(
            events.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));

        hub.boundary(&current, TerminalShellBoundary::CommandExecuted);
        assert_eq!(hub.working(target), Some(true));
        assert!(
            matches!(events.try_recv(), Ok(TerminalActivityFrame::Updated(activity)) if activity.target == target)
        );
        hub.remove(&current);
        assert!(
            matches!(events.try_recv(), Ok(TerminalActivityFrame::Removed(removed)) if removed == target)
        );
        assert!(hub.subscribe().0.is_empty());
    }
}
