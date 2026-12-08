//! Restore execution handles from authenticated durable records.
use super::*;

impl ExecContext {
    pub(super) async fn recover(&mut self, now_ms: u64) -> Result<()> {
        self.recover_workspace_relocation(now_ms).await?;
        let records: Vec<_> = self.kernel.processes().collect();
        let mut groups = BTreeMap::<u64, Vec<(ProcRecord, LocalBinding)>>::new();
        for record in records {
            let instance = record.instance();
            if record.driver.has_entries() {
                self.index.register(instance);
            }
            if record.host != self.kernel.host() {
                if record.driver.is_remote()
                    && record.state == ProcState::Starting
                    && let Err(error) = self.transition(instance, ProcState::Unknown, now_ms).await
                {
                    tracing::warn!(%error, proc = %record.id, "interrupted remote launch could not be projected");
                }
                continue;
            }

            // A parked turn has no in-flight dispatch to reclaim. Preserve
            // its canonical state without starting a provider on recovery.
            if matches!(record.state, ProcState::Waiting { .. })
                && record.driver.has_entries()
                && !self.kernel.is_stopping(instance)
            {
                continue;
            }

            if matches!(
                record.driver,
                DriverKind::Acp { .. } | DriverKind::Direct { .. } | DriverKind::Builtin
            ) && let Err(error) = self.store.reconcile_dispatch(&record).await
            {
                if matches!(
                    error,
                    DaemonError::Store(octoii_storage::StoreError::EpochFenced(_))
                ) {
                    if !record.state.is_terminal() {
                        self.abandon_structured(instance, &error, now_ms).await?;
                    }
                    continue;
                }
                return Err(error);
            }
            if let Some(binding) = self.store.load_binding(instance.proc_id).await? {
                if binding.state.instance != instance
                    || binding.state.holder_socket_path
                        != self.pty.lock().await.socket(binding.state.holder_gen)
                {
                    if !record.state.is_terminal() {
                        self.transition(instance, ProcState::Unknown, now_ms)
                            .await?;
                    }
                    continue;
                }
                groups
                    .entry(binding.state.holder_gen)
                    .or_default()
                    .push((record, binding));
            } else if !record.state.is_terminal() {
                self.transition(instance, ProcState::Unknown, now_ms)
                    .await?;
            }
        }
        let current = self
            .pty
            .lock()
            .await
            .current_generation()
            .map_err(host_error)?;
        for (generation, mut rows) in groups {
            let checkpoints = rows
                .iter_mut()
                .filter_map(|(_, binding)| binding.parser.take())
                .collect();
            let reclaimed = self
                .pty
                .lock()
                .await
                .reclaim(generation, current, checkpoints)
                .await;
            match reclaimed {
                Ok(manager) => {
                    for (record, binding) in rows {
                        self.recover_term(&manager, record, binding, now_ms).await?;
                    }
                }
                Err(error) => {
                    let status = launch_failure(&error);
                    for (record, _) in rows {
                        if !record.state.is_terminal() {
                            self.transition(record.instance(), status.clone(), now_ms)
                                .await?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) async fn recover_term(
        &mut self,
        manager: &TermManager,
        record: ProcRecord,
        binding: LocalBinding,
        now_ms: u64,
    ) -> Result<()> {
        let instance = record.instance();
        let Some(handle) = manager.get(TermId(binding.state.terminal_id)) else {
            if !record.state.is_terminal() {
                self.transition(instance, ProcState::Lost, now_ms).await?;
            }
            return Ok(());
        };
        let events = handle.subscribe_events();
        let info = handle.info();
        if info.identity.pid != binding.state.pid
            || info.identity.start_time != binding.state.start_time
            || info.identity.pgid != binding.pgid
        {
            if !record.state.is_terminal() {
                self.transition(instance, ProcState::Unknown, now_ms)
                    .await?;
            }
            return Ok(());
        }
        if !record.state.is_terminal() {
            if let Some(status) = terminal::process_state(info.state) {
                self.transition(instance, status, now_ms).await?;
            } else if matches!(record.state, ProcState::Starting | ProcState::Unknown)
                && !self.kernel.is_stopping(instance)
            {
                let (_, delta) = self.kernel.stage(|tx| {
                    tx.complete_start(instance, DriverAdmission::native_pty(), now_ms)?;
                    Ok(())
                })?;
                self.publish(delta).await?;
            }
        }
        if let Some(credential) = &binding.credential
            && credential.claims.instance == instance
            && credential.claims.session == record.session_id
            && record.kind == ProcKind::Agent
            && credential.claims.expires_ms > now_ms
            && info.state == TermState::Running
            && !self.kernel.is_stopping(instance)
            && self.kernel.proc(instance)?.state.accepts_input()
        {
            self.bearers
                .insert(credential.digest, credential.claims.clone());
        }
        self.executions.insert_terminal(
            instance,
            HeldTerminal {
                handle,
                binding: binding.state,
                pgid: binding.pgid,
                credential: binding.credential,
                checkpoint_position: None,
                credential_binding_write: std::sync::Weak::new(),
            },
        );
        self.track_terminal(instance, events, now_ms);
        Ok(())
    }
}
