//! Interrupt uncertain provider turns and refresh verified Session heads on wake.

use super::*;

impl ProcManager {
    pub(crate) fn local_working(&self) -> bool {
        self.state
            .try_lock()
            .is_ok_and(|state| state.working_count() != 0)
    }

    pub(crate) async fn recover_network(&self, resumed: bool, suspend_gap: Duration) {
        self.clock.account_for_suspend(suspend_gap);
        let sessions = {
            let mut state = self.state.lock().await;
            if resumed {
                state.interrupt_direct_turns().await;
            }
            state.store.hub_sessions().collect::<Vec<_>>()
        };
        // Reopen one enrolled volume at a time so other daemon clients can run
        // between Hub requests. Existing readers resume at their committed seq.
        for (session, replica) in sessions {
            let state = self.state.lock().await;
            match tokio::time::timeout(
                Duration::from_secs(5),
                state.store.refresh_hub_session(session, replica),
            )
            .await
            {
                Ok(Ok(())) => {
                    for proc in state
                        .kernel
                        .processes()
                        .filter(|proc| proc.session_id == session)
                    {
                        state.entry_sources.publish_checkpoint(proc.instance());
                    }
                }
                Ok(Err(error)) => {
                    tracing::debug!(%session, %error, "could not refresh verified Hub view")
                }
                Err(_) => tracing::debug!(%session, "Hub refresh timed out"),
            }
        }
        self.state
            .lock()
            .await
            .reconcile_interrupted(self.now())
            .await;
    }
}

impl State {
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
        for instance in active {
            if let Some(StructuredProc::Running { task, .. }) = self.structured.remove(&instance) {
                self.interrupted.insert(instance);
                self.bearers.retain(|_, claims| claims.instance != instance);
                task.cancel().await;
            }
        }
    }

    pub(super) async fn reconcile_interrupted(&mut self, now_ms: u64) {
        let pending: Vec<_> = self.interrupted.iter().copied().collect();
        for instance in pending {
            let result = async {
                let proc = self.kernel.proc(instance)?;
                // The reservation has already persisted taint. Reconcile the
                // unknown outcome with no provisional entries from the stream.
                self.store.reconcile_dispatch(proc).await?;
                self.transition(instance, ProcState::Unknown, now_ms).await
            }
            .await;
            match result {
                Ok(()) | Err(RpcError::Gate(GateError::StaleInstance | GateError::UnknownProc)) => {
                    self.interrupted.remove(&instance);
                }
                Err(error) => {
                    tracing::debug!(proc = %instance.proc_id, %error, "retrying interrupted Direct turn reconciliation")
                }
            }
        }
    }
}
