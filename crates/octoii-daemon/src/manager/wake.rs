//! Interrupt uncertain provider turns and refresh verified Session heads on wake.

use super::*;
use crate::error::DaemonError;
use std::sync::atomic::Ordering;

impl ProcManager {
    pub(crate) fn local_working(&self) -> bool {
        self.active_local_procs.load(Ordering::Acquire) != 0
    }

    pub(crate) async fn recover_network(&self, resumed: bool, suspend_gap: Duration) {
        self.clock.account_for_suspend(suspend_gap);
        if resumed {
            let state = self.state.clone();
            if let Err(error) = tokio::task::spawn_local(async move {
                let mut state = LockedState::lock(&state).await;
                state.interrupt_direct_turns().await;
            })
            .await
            {
                tracing::debug!(%error, "could not interrupt resumed Direct turns");
            }
        }
        let sessions = self
            .state
            .lock()
            .await
            .store
            .hub_sessions()
            .collect::<Vec<_>>();
        for (session, replica) in sessions {
            let (refresh, expected) = {
                let mut state = self.state.lock().await;
                let expected = state
                    .kernel
                    .session(session)
                    .and_then(|row| state.kernel.workspace(row.workspace))
                    .cloned();
                (
                    state.store.prepare_hub_session_refresh(session, replica),
                    expected,
                )
            };
            let result = match refresh {
                Ok(refresh) => match tokio::time::timeout(Duration::from_secs(5), refresh).await {
                    Ok(result) => result,
                    Err(_) => Err(octoii_storage::StoreError::Transient {
                        detail: "Hub Session refresh timed out".into(),
                    }
                    .into()),
                },
                Err(error) => Err(error),
            };
            let mut state = self.state.lock().await;
            let current = state
                .kernel
                .session(session)
                .and_then(|row| state.kernel.workspace(row.workspace));
            if current != expected.as_ref() {
                continue;
            }
            match result {
                Ok(()) => {
                    for proc in state
                        .kernel
                        .processes()
                        .filter(|proc| proc.session_id == session)
                    {
                        state.entry_sources.publish_checkpoint(proc.instance());
                    }
                }
                Err(error) => {
                    if !replica {
                        state.session_health.failed(session, &error, self.now());
                    }
                    tracing::debug!(%session, %error, "could not refresh verified Hub view");
                }
            }
        }
        let state = self.state.clone();
        let now = self.now();
        if let Err(error) = tokio::task::spawn_local(async move {
            LockedState::lock(&state)
                .await
                .reconcile_interrupted(now)
                .await;
        })
        .await
        {
            tracing::debug!(%error, "could not reconcile resumed Direct turns");
        }
    }
}

impl State {
    pub(super) fn update_active_local_procs(&self) {
        let count = self
            .kernel
            .processes()
            .filter(|record| {
                record.host == self.kernel.host() && record.state == ProcState::Running
            })
            .count();
        let previous = self.active_local_procs.load(Ordering::Relaxed);
        match count.cmp(&previous) {
            std::cmp::Ordering::Greater => {
                self.active_local_procs
                    .fetch_add(count - previous, Ordering::AcqRel);
            }
            std::cmp::Ordering::Less => {
                self.active_local_procs
                    .fetch_sub(previous - count, Ordering::AcqRel);
            }
            std::cmp::Ordering::Equal => {}
        }
    }

    pub(super) fn working_count(&self) -> u32 {
        let count = self
            .kernel
            .processes()
            .filter(|record| {
                record.host == self.kernel.host()
                    && record.state == ProcState::Running
                    && self
                        .terminal_activity
                        .working(record.instance())
                        .unwrap_or(true)
            })
            .count();
        count.try_into().unwrap_or(u32::MAX)
    }
}

impl LockedState<'_> {
    async fn interrupt_direct_turns(&mut self) {
        let active: Vec<_> = self
            .structured
            .iter()
            .filter_map(|(instance, driver)| {
                (matches!(driver, StructuredProc::Running { .. })
                    && self
                        .kernel
                        .proc(*instance)
                        .is_ok_and(|record| matches!(record.driver, DriverKind::Direct { .. })))
                .then_some(*instance)
            })
            .collect();
        let mut tasks = Vec::new();
        for instance in active {
            if let Some(StructuredProc::Running { task, .. }) = self.structured.remove(&instance) {
                self.local_stops.insert(instance);
                self.bearers.retain(|_, claims| claims.instance != instance);
                tasks.push(async move {
                    task.cancel().await;
                    instance
                });
            }
        }
        for instance in self.unlocked(futures_util::future::join_all(tasks)).await {
            self.local_stops.remove(&instance);
            self.interrupted.insert(instance);
        }
    }
}

impl LockedState<'_> {
    pub(super) async fn reconcile_interrupted(&mut self, now_ms: u64) {
        let pending: Vec<_> = self.interrupted.iter().copied().collect();
        for instance in pending {
            if self.local_stops.contains(&instance) {
                continue;
            }
            let proc = match self.kernel.proc(instance) {
                Ok(proc) if !proc.state.is_terminal() => proc.clone(),
                _ => {
                    self.interrupted.remove(&instance);
                    continue;
                }
            };
            let session = proc.session_id;
            let result = async {
                self.ensure_session_writer(session)?;
                let store = self.store.prepare_session_store(session)?;
                self.local_stops.insert(instance);
                // The reservation has already persisted taint. Reconcile the
                // unknown outcome with no provisional entries from the stream.
                let reconciled = self.unlocked(store.reconcile_dispatch(&proc)).await;
                self.local_stops.remove(&instance);
                reconciled?;
                self.transition(instance, ProcState::Unknown, now_ms).await
            }
            .await;
            match result {
                Ok(())
                | Err(DaemonError::Gate(GateError::StaleInstance | GateError::UnknownProc)) => {
                    self.interrupted.remove(&instance);
                }
                Err(error) => {
                    self.session_health.failed(session, &error, now_ms);
                    tracing::debug!(proc = %instance.proc_id, %error, "retrying interrupted Direct turn reconciliation");
                }
            }
        }
    }
}
