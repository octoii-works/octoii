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
            // A parked Proc stays parked until the mailbox has a verified
            // wake and can reattach its driver. Reconcile any reservation
            // first: the process may have stopped just after consumption.
            if matches!(record.state, ProcState::Waiting { .. })
                && record.driver.has_entries()
                && !self.kernel.is_stopping(instance)
            {
                continue;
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

impl ExecContext {
    pub(super) async fn restore_waiting_driver(&mut self, record: &ProcRecord) -> Result<()> {
        let instance = record.instance();
        if self.executions.driver(instance, |driver| {
            matches!(driver,
            Some(StructuredProc::Starting { task, .. }) if task.is_finished())
        }) {
            let Some(StructuredProc::Starting {
                task,
                mut admission,
                ..
            }) = self.executions.take_driver(instance)
            else {
                return Ok(());
            };
            let (driver, caps) = task.finish().await??;
            if self.kernel.proc(instance)? != *record || self.kernel.is_stopping(instance) {
                return Err(GateError::StaleInstance.into());
            }
            admission.caps = caps;
            let (_, delta) = self
                .kernel
                .stage(|tx| tx.reattach_waiting_driver(instance, admission))?;
            self.publish(delta).await?;
            self.executions
                .insert_driver(instance, StructuredProc::Idle(driver));
            return Ok(());
        }
        if self.executions.driver(instance, |driver| driver.is_some()) {
            return Ok(());
        }
        if record.driver != DriverKind::Builtin {
            return Err(GateError::Unsupported(
                "parked driver needs a verified continuation".into(),
            )
            .into());
        }
        let preferences = self.store.preferences().await?;
        let mut workspace = self.policy_workspace(record.session_id)?;
        if matches!(
            record.isolation,
            octoii_core::ProcIsolation::Worktree { .. }
        ) {
            let lease = self
                .store
                .worktree_lease(record.session_id, instance)
                .await?
                .ok_or(GateError::StaleWorkspace)?;
            let identity = lease.checkout_identity.ok_or(GateError::StaleWorkspace)?;
            if lease.workspace != workspace.id.0
                || lease.workspace_generation.get() != workspace.generation
                || lease.host.0 != self.kernel.host().0
                || lease.path.to_string_lossy() != record.cwd_hint
                || !matches!(lease.state, octoii_storage::WorktreeLeaseState::Active)
            {
                return Err(GateError::StaleWorkspace.into());
            }
            workspace.root = lease.path;
            workspace.identity = octoii_core::WorkspaceIdentity {
                device: identity.device,
                inode: identity.inode,
            };
        }
        let stored_key = if self.models.is_none() {
            let reference =
                octoii_runtime::builtin_model_reference(preferences.default_model.clone());
            match octoii_ai::catalogue::split_reference(&reference) {
                Some((provider, _))
                    if octoii_runtime::builtin_provider(provider)
                        .is_some_and(|(_, needs_key, _)| needs_key) =>
                {
                    self.store.provider_key(provider).await?
                }
                _ => None,
            }
        } else {
            None
        };
        let request = SpawnRequest {
            kind: ProcKind::Agent,
            driver: DriverKind::Builtin,
            access_mode: record.access_mode,
            work_mode: record.work_mode,
            requirements: self.kernel.policy(instance)?.requirements,
            ..SpawnRequest::default()
        };
        let context = self
            .store
            .agent_context(record.session_id, instance)
            .await?;
        if self.kernel.proc(instance)? != *record
            || self.kernel.is_stopping(instance)
            || self.executions.driver(instance, |driver| driver.is_some())
        {
            return Err(GateError::StaleInstance.into());
        }
        self.ensure_session_writer(record.session_id)?;
        let launch = drivers::prepare(
            self.models.as_ref(),
            #[cfg(feature = "harnesses")]
            &self.profile_root,
            &CallerPrincipal::human_root(),
            &request,
            preferences.default_model,
            stored_key,
        )?;
        self.executions.insert_driver(
            instance,
            drivers::start(
                launch,
                request,
                workspace,
                DriverAdmission {
                    account_authorized: true,
                    ..DriverAdmission::default()
                },
                drivers::Continuation::default(),
                context,
                #[cfg(feature = "harnesses")]
                None,
            ),
        );
        Ok(())
    }
}
