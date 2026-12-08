//! Kernel transitions, launch admission and recovery.
use super::*;
use crate::error::DaemonError;
use octoii_core::{KernelDelta, ProcIsolation};

impl ExecContext {
    pub(super) fn can_reap_worktree(&self, checkout: &crate::worktree::Cleanup) -> bool {
        if self.workspace_pending.current() == Some(checkout.workspace()) {
            return false;
        }
        let instance = checkout.instance();
        let Ok(record) = self.kernel.proc(instance) else {
            return !self
                .kernel
                .processes()
                .any(|record| record.id == instance.proc_id);
        };
        // Lost and Unknown carry no proof of process exit. External drivers
        // without a confirmed reap receipt cannot release their checkouts.
        let finished = matches!(record.state, ProcState::Exited { .. })
            || matches!(record.state, ProcState::Failed { .. })
                && matches!(record.driver, DriverKind::Pty { .. });
        record.host == self.kernel.host()
            && matches!(record.isolation, ProcIsolation::Worktree { .. })
            && record.cwd_hint == checkout.path().to_string_lossy()
            && finished
            && matches!(record.driver, DriverKind::Builtin | DriverKind::Pty { .. })
            && !self.executions.driver(instance, |driver| driver.is_some())
            && self.executions.terminal(instance).is_none_or(|term| {
                matches!(term.handle.info().state, octoii_term::TermState::Exited(_))
            })
    }

    pub(super) fn agent_proc(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        now_ms: u64,
    ) -> Result<ProcRecord> {
        self.kernel
            .authorize(principal, Operation::ReadProc(target), now_ms)?;
        Ok(self.kernel.proc(target)?)
    }

    pub(super) fn ensure_writer(&self) -> Result<()> {
        if self.workspace_pending.current().is_some() {
            Err(GateError::Persistence(
                "a partial local publication requires daemon recovery".into(),
            )
            .into())
        } else {
            Ok(())
        }
    }

    pub(super) fn handle(&self, instance: ProcInstance) -> Result<TermHandle> {
        self.kernel.proc(instance)?;
        Ok(self
            .executions
            .terminal(instance)
            .ok_or_else(|| GateError::Driver("this Proc has no live terminal binding".into()))?
            .handle
            .clone())
    }

    pub(super) fn allocate_attachment(&self) -> Result<TerminalAttachmentId> {
        let id = self.next_attachment.get();
        self.next_attachment.set(id.checked_add(1).ok_or_else(|| {
            GateError::InvalidRequest("terminal attachment identity exhausted".into())
        })?);
        Ok(TerminalAttachmentId(id))
    }

    pub(super) fn terminal_attachment(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        session: SessionId,
        id: TerminalAttachmentId,
        generation: u64,
    ) -> Result<TermHandle> {
        if self.kernel.proc(target)?.session_id != session {
            return Err(GateError::Unauthorized.into());
        }
        let held = self
            .executions
            .terminal(target)
            .ok_or(GateError::StaleInstance)?;
        let valid = self
            .terminal_attachments
            .get(&(target, id.0))
            .is_some_and(|grant| {
                grant.generation == generation
                    && grant.principal == *principal
                    && grant.binding == held.binding
            });
        if !valid {
            return Err(GateError::Unauthorized.into());
        }
        Ok(held.handle)
    }

    pub(super) fn resolve(
        &self,
        principal: &CallerPrincipal,
        target: &ProcRef,
        operation: fn(ProcInstance) -> Operation,
        now_ms: u64,
    ) -> Result<ProcInstance> {
        let host = match &target.host {
            Some(ProcHost::Name(name)) => self
                .host_directory
                .get()
                .resolve(name)
                .map_err(|_| GateError::UnknownHost),
            Some(ProcHost::Id(host)) => Ok(*host),
            None => Ok(self.kernel.host()),
        };
        let session = principal.proc_claims().map(|claims| claims.session);
        let resolved = host.and_then(|host| {
            let resolved = self
                .kernel
                .resolve_at_in_session(host, &target.handle, session);
            if session.is_some() && matches!(resolved, Err(GateError::UnknownProc)) {
                // A forked descendant can live in another session. Only the
                // exact Stop Gate may authorize a cross-session result.
                if let Ok(record) = self.kernel.resolve_at(host, &target.handle)
                    && matches!(operation(record.instance()), Operation::KillProc(_))
                {
                    return Ok(record);
                }
            }
            resolved
        });
        let record = resolved.map_err(|error| {
            if principal.is_human() {
                error
            } else {
                GateError::Unauthorized
            }
        })?;
        let instance = record.instance();
        let operation = operation(instance);
        self.kernel.authorize(principal, operation, now_ms)?;
        if matches!(
            operation,
            Operation::SendProc(_)
                | Operation::ControlProc(_)
                | Operation::KillProc(_)
                | Operation::ConfigureProc(_)
                | Operation::Wake(_)
        ) && let Some(claims) = principal.proc_claims()
        {
            self.ensure_session_writer(claims.session)?;
        }
        if record.host != self.kernel.host()
            && !matches!(operation, Operation::ReadProc(_) | Operation::KillProc(_))
        {
            return Err(GateError::Unsupported(
                "remote control requires an exec connection".into(),
            )
            .into());
        }
        Ok(instance)
    }

    pub(super) fn authorize_composer(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        operation: fn(ProcInstance) -> Operation,
        now_ms: u64,
    ) -> Result<()> {
        self.kernel
            .authorize(principal, operation(target), now_ms)?;
        let record = self.kernel.proc(target)?;
        if record.host != self.kernel.host()
            || record.kind != ProcKind::Agent
            || !record.driver.has_entries()
        {
            return Err(GateError::Unsupported(
                "composer requires a local structured agent".into(),
            )
            .into());
        }
        Ok(())
    }
}

impl ExecContext {
    pub(super) async fn call(
        &mut self,
        principal: &CallerPrincipal,
        syscall: Syscall,
        socket: &Path,
        now_ms: u64,
    ) -> Result<SyscallReply> {
        match syscall {
            Syscall::WorkspaceRegister { path, id } => {
                self.register(principal, &path, id, now_ms).await
            }
            Syscall::WorkspaceRelocate {
                workspace,
                destination,
            } => {
                self.relocate_workspace(principal, workspace, destination, now_ms)
                    .await
            }
            Syscall::ConfigureExact {
                target,
                work_mode,
                access_mode,
            } => {
                self.ensure_writer()?;
                let (_, delta) = self.kernel.stage(|tx| {
                    tx.configure_builtin(principal, target, work_mode, access_mode, now_ms)?;
                    Ok(())
                })?;
                if !self.executions.driver(target, |driver| matches!(driver, Some(StructuredProc::Idle(session)) if !session.is_closed()))
                {
                    return Err(GateError::InvalidTransition.into());
                }
                let record = self.kernel.proc(target)?;
                self.ensure_session_writer(record.session_id)?;
                self.checkout_generation(record.session_id)?;
                self.publish(delta).await?;
                Ok(SyscallReply::Ack)
            }
            Syscall::RequestApproval {
                target,
                approver,
                text,
            } => {
                self.ensure_writer()?;
                if !principal.is_human() {
                    return Err(GateError::Unauthorized.into());
                }
                if text.is_empty() || text.len() > drivers::MAX_PROMPT_BYTES {
                    return Err(GateError::InvalidRequest(
                        "approval input is empty or exceeds its budget".into(),
                    )
                    .into());
                }
                let instance = self.resolve(principal, &target, Operation::SendProc, now_ms)?;
                let session = self.delivery_target(instance)?;
                self.ensure_session_writer(session)?;
                let record = self.kernel.proc(instance)?;
                let generation = self.checkout_generation(session)?;
                let reservation = self.kernel.reserve_session(session).ok_or_else(|| {
                    octoii_storage::StoreError::Transient {
                        detail: "Session publication is in progress".into(),
                    }
                })?;
                let store = self.store.clone();
                let ticket = store
                    .request_approval(&record, approver, generation, text)
                    .await?;
                if self.kernel.proc(instance)? != record {
                    return Err(GateError::StaleInstance.into());
                }
                drop(reservation);
                Ok(SyscallReply::Approval(ticket))
            }
            Syscall::SessionCreate { workspace, title } => {
                self.create_session(principal, workspace, title, now_ms)
                    .await
            }
            Syscall::Spawn { session, spec } => {
                self.spawn(
                    principal,
                    Start::Existing(ExecutorEntrance::Spawn(session)),
                    spec,
                    socket,
                    now_ms,
                )
                .await
            }
            Syscall::SpawnRemote(_) | Syscall::ReadWorktreeDiff { .. } => {
                Err(GateError::Unauthorized.into())
            }
            Syscall::SpawnWithPtySnapshots { session, spec } => {
                self.spawn(
                    principal,
                    Start::SpawnWithPtySnapshots(session),
                    spec,
                    socket,
                    now_ms,
                )
                .await
            }
            Syscall::PublishPtySnapshot { target } => {
                self.publish_pty_snapshot(principal, target, now_ms).await
            }
            Syscall::PtySnapshots { target, after } => {
                self.kernel
                    .authorize(principal, Operation::ReadProc(target), now_ms)?;
                let record = self.kernel.proc(target)?;
                let store = self.store.clone();
                let snapshots = store.pty_snapshots(&record, after).await?;
                self.kernel.authorize(
                    principal,
                    Operation::ReadProc(target),
                    self.clock.now_ms(),
                )?;
                Ok(SyscallReply::PtySnapshots(snapshots))
            }
            Syscall::Stop { target, cascade } => {
                self.stop(principal, &target, cascade, now_ms).await
            }
            Syscall::SearchEntries { query } => {
                self.search_entries(principal, &query, now_ms).await
            }
            Syscall::RewindBuiltin { target, checkpoint } => {
                self.ensure_writer()?;
                let instance =
                    self.resolve(principal, &target, Operation::ConfigureProc, now_ms)?;
                let record = self.kernel.proc(instance)?;
                self.ensure_session_writer(record.session_id)?;
                if record.driver != DriverKind::Builtin || record.state != ProcState::Idle {
                    return Err(GateError::Unsupported(
                        "rewind requires an idle Builtin Proc".into(),
                    )
                    .into());
                }
                let reservation =
                    self.kernel
                        .reserve_session(record.session_id)
                        .ok_or_else(|| octoii_storage::StoreError::Transient {
                            detail: "Session publication is in progress".into(),
                        })?;
                let store = self.store.clone();
                store.rewind_builtin(&record, checkpoint).await?;
                drop(reservation);
                Ok(SyscallReply::Ack)
            }

            Syscall::Get { target } => {
                let instance = self.resolve(principal, &target, Operation::ReadProc, now_ms)?;
                self.refresh(instance, now_ms).await?;
                Ok(SyscallReply::Process(self.kernel.proc(instance)?.clone()))
            }
            Syscall::Agents => {
                self.kernel
                    .authorize(principal, Operation::ReadProfiles, now_ms)?;
                let root = self.profile_root.clone();
                let summaries = tokio::task::spawn_blocking(move || super::profiles::list(&root))
                    .await
                    .map_err(host_error)??;
                self.kernel
                    .authorize(principal, Operation::ReadProfiles, self.clock.now_ms())?;
                Ok(SyscallReply::Profiles(summaries))
            }
            Syscall::SessionFork {
                session,
                title,
                spec,
            } => {
                let entry = ExecutorEntrance::Fork(session);
                self.kernel
                    .authorize(principal, Operation::CreateExecutor(entry), now_ms)?;
                let workspace = self
                    .kernel
                    .session(session)
                    .ok_or(GateError::UnknownSession)?
                    .workspace;
                let destination = SessionRecord {
                    id: SessionId(rand::random()),
                    workspace,
                    title,
                    created_ms: now_ms,
                };
                self.spawn(
                    principal,
                    Start::Fork(ForkDestination {
                        source: session,
                        session: destination,
                    }),
                    spec,
                    socket,
                    now_ms,
                )
                .await
            }
            Syscall::SessionHandoff { target, spec } => {
                let instance = self.resolve(principal, &target, Operation::ReadProc, now_ms)?;
                if self.kernel.proc(instance)?.host != self.kernel.host() {
                    return Err(GateError::Unsupported(
                        "remote handoff requires an exec connection".into(),
                    )
                    .into());
                }
                self.spawn(
                    principal,
                    Start::Existing(ExecutorEntrance::Handoff(instance)),
                    spec,
                    socket,
                    now_ms,
                )
                .await
            }
            Syscall::Schedule { request } => {
                self.schedule_command(principal, request, now_ms).await
            }
            Syscall::EnqueueInput {
                source,
                target,
                id,
                text,
            } => {
                self.enqueue_input(principal, source, &target, id, text, now_ms)
                    .await
            }
            _ => Err(GateError::InvalidRequest("unexpected Proc request routing".into()).into()),
        }
    }
}

impl ExecContext {
    pub(super) async fn register(
        &mut self,
        principal: &CallerPrincipal,
        path: &Path,
        id: Option<WorkspaceId>,
        now_ms: u64,
    ) -> Result<SyscallReply> {
        self.ensure_writer()?;
        self.kernel
            .authorize(principal, Operation::RegisterWorkspace, now_ms)?;
        let root = path.canonicalize().map_err(host_error)?;
        if root.starts_with(&self.profile_root) {
            return Err(
                GateError::InvalidRequest("workspace is inside the daemon profile".into()).into(),
            );
        }
        let identity = crate::platform::workspace::workspace_identity(&root).map_err(host_error)?;
        let existing = self.kernel.workspaces().find(|row| row.root == root);
        if let Some(existing) = existing {
            if existing.identity != identity || id.is_some_and(|id| id != existing.id) {
                return Err(GateError::StaleWorkspace.into());
            }
            self.pin_memory_repo(&existing).await?;
            return Ok(SyscallReply::Workspace(existing));
        }
        let row = WorkspaceRegistration {
            id: id.unwrap_or_else(|| WorkspaceId(rand::random())),
            root,
            identity,
            generation: 1,
        };
        let _edit = self.workspace_pending.reserve(row.id)?;
        let (workspaces, delta) = self.kernel.stage(|tx| {
            tx.register_workspace(principal, row.clone())?;
            let workspaces = tx.workspaces().cloned().collect::<Vec<_>>();
            Ok(workspaces)
        })?;
        self.pin_memory_repo(&row).await?;
        if let Err(error) = self.store.write_workspaces(&workspaces).await {
            self.workspace_pending.set(Some(row.id));
            return Err(error);
        }
        self.kernel.apply_delta(delta)?;
        Ok(SyscallReply::Workspace(row))
    }

    pub(super) async fn create_session(
        &mut self,
        principal: &CallerPrincipal,
        workspace: WorkspaceId,
        title: String,
        now_ms: u64,
    ) -> Result<SyscallReply> {
        let row = SessionRecord {
            id: SessionId(rand::random()),
            workspace,
            title,
            created_ms: now_ms,
        };
        self.persist_new_session(principal, &row, now_ms).await?;
        Ok(SyscallReply::Session(row))
    }

    pub(super) async fn persist_new_session(
        &mut self,
        principal: &CallerPrincipal,
        row: &SessionRecord,
        now_ms: u64,
    ) -> Result<()> {
        self.ensure_workspace_writer(row.workspace)?;
        self.ensure_session_writer(row.id)?;
        let (_, delta) = self.kernel.stage(|tx| {
            tx.create_session(principal, row.clone(), now_ms)?;
            Ok(())
        })?;
        self.publish(delta).await
    }
}

impl ExecContext {
    pub(super) fn stage_bearer(
        &self,
        credential: &ProcCredentialRecord,
    ) -> Result<PendingBearerRegistration> {
        let instance = credential.claims.instance;
        let proc = self.kernel.proc(instance)?;
        if proc.session_id != credential.claims.session
            || proc.state != ProcState::Starting
            || self.kernel.is_stopping(instance)
        {
            return Err(GateError::InvalidTransition.into());
        }
        let now_ms = self.clock.now_ms();
        if credential.claims.expires_ms <= now_ms {
            return Err(GateError::Expired.into());
        }
        self.bearers.expire(now_ms);
        self.bearers.register(
            credential,
            credential
                .claims
                .expires_ms
                .min(now_ms.saturating_add(BEARER_ACTIVATION_MS)),
        )
    }

    pub(super) fn activate_bearer(
        &mut self,
        registration: &PendingBearerRegistration,
    ) -> Result<()> {
        let activation = &registration.activation;
        if activation.deadline_ms <= self.clock.now_ms() {
            self.bearers.cancel(registration);
            return Err(GateError::Expired.into());
        }
        let instance = activation.claims.instance;
        let proc = self.kernel.proc(instance)?;
        if proc.session_id != activation.claims.session
            || proc.state != ProcState::Running
            || self.kernel.is_stopping(instance)
        {
            return Err(GateError::InvalidTransition.into());
        }
        self.bearers.activate(registration, self.clock.now_ms())
    }
}

impl ExecContext {
    pub(super) async fn stop(
        &mut self,
        principal: &CallerPrincipal,
        target: &ProcRef,
        cascade: Cascade,
        now_ms: u64,
    ) -> Result<SyscallReply> {
        let instance = self.resolve(principal, target, Operation::KillProc, now_ms)?;
        self.stop_exact(principal, instance, cascade, now_ms).await
    }

    pub(super) async fn stop_exact(
        &mut self,
        principal: &CallerPrincipal,
        instance: ProcInstance,
        cascade: Cascade,
        now_ms: u64,
    ) -> Result<SyscallReply> {
        self.ensure_session_writer(self.kernel.proc(instance)?.session_id)?;
        if let Some(claims) = principal.proc_claims() {
            self.ensure_session_writer(claims.session)?;
        }
        let (accepted, delta) = self.kernel.stage(|tx| {
            let accepted = tx.begin_stop(principal, instance, cascade, now_ms)?;
            for target in &accepted {
                if tx.proc(*target)?.host != tx.host() {
                    return Err(GateError::Unsupported(
                        "remote stop requires an exec connection".into(),
                    ));
                }
            }
            Ok(accepted)
        })?;
        if accepted.iter().any(|instance| {
            self.local_stops.contains(instance) || self.executions.refreshing(*instance)
        }) {
            return Err(GateError::Stopping.into());
        }
        let publication = self.publish(delta).await;
        for &instance in &accepted {
            if self.kernel.is_stopping(instance) {
                self.bearers.cancel_instance(instance);
            }
        }
        publication?;
        let mut jobs = Vec::new();
        for instance in accepted {
            self.local_stops.insert(instance);
            self.bearers.retain(|_, claims| claims.instance != instance);
            let structured = self.executions.take_driver(instance);
            let record = self.kernel.proc(instance)?.clone();
            let session = record.session_id;
            let builtin = record.driver == DriverKind::Builtin;
            let journal = structured.is_some().then(|| self.store.session(session));
            let term = self
                .executions
                .terminal(instance)
                .map(|term| term.handle.clone());
            jobs.push(async move {
                let had_driver = structured.is_some();
                if builtin {
                    match structured {
                        Some(StructuredProc::Starting { task, .. }) => task.cancel().await,
                        Some(StructuredProc::Running { task, .. }) => task.cancel().await,
                        _ => {}
                    }
                } else {
                    drop(structured);
                }
                let (status, error) = if let Some(handle) = term {
                    match handle
                        .kill(
                            ControlPrincipal::authorized_by_host(),
                            Duration::from_secs(1),
                        )
                        .await
                    {
                        Ok(receipt) => (
                            ProcState::Exited {
                                code: receipt.exit.code,
                            },
                            None,
                        ),
                        Err(error) => (ProcState::Unknown, Some(host_error(error))),
                    }
                } else if had_driver && builtin {
                    (ProcState::Exited { code: None }, None)
                } else {
                    (ProcState::Unknown, None)
                };
                let reconciled = match journal {
                    Some(store) => store.reconcile_dispatch(&record).await,
                    None => Ok(()),
                };
                (instance, session, status, error, reconciled)
            });
        }
        let completed = futures_util::future::join_all(jobs).await;
        let mut stopped = Vec::new();
        let mut failure = None;
        for (instance, session, status, effect_error, reconciled) in completed {
            self.local_stops.remove(&instance);
            if let Err(error) = reconciled {
                let now = self.clock.now_ms();
                self.session_health.failed(session, &error, now);
                self.local_outcomes.insert(
                    instance,
                    health::LocalOutcome {
                        session,
                        status,
                        reconcile: true,
                    },
                );
                failure.get_or_insert(error);
                continue;
            }
            let result = self.publish_start_or_stop_outcome(instance, status).await;
            match result {
                Ok(true) => stopped.push(instance),
                Ok(false) => {}
                Err(error) => {
                    failure.get_or_insert(error);
                }
            }
            if let Some(error) = effect_error {
                failure.get_or_insert(error);
            }
        }
        failure.map_or(Ok(SyscallReply::Stopped(stopped)), Err)
    }
}

impl ExecContext {
    pub(super) async fn publish_start_or_stop_outcome(
        &mut self,
        instance: ProcInstance,
        status: ProcState,
    ) -> Result<bool> {
        loop {
            let proc = self.kernel.proc(instance)?;
            if !proc.state.is_terminal()
                && let Some(mut released) = self.kernel.observe_publication(proc.session_id)
            {
                let _ = released.changed().await;
                continue;
            }
            // A Stop without a handle also has no evidence to replace a
            // verified terminal outcome whose storage write was deferred.
            if status == ProcState::Unknown
                && !proc.state.is_terminal()
                && self
                    .local_outcomes
                    .get(&instance)
                    .is_some_and(|pending| pending.status.is_terminal())
            {
                return Ok(false);
            }
            return self.finish_local_outcome(instance, status, false).await;
        }
    }

    pub(super) async fn finish_local_outcome(
        &mut self,
        instance: ProcInstance,
        status: ProcState,
        reconcile_dispatch: bool,
    ) -> Result<bool> {
        let proc = self.kernel.proc(instance)?;
        if proc.state.is_terminal() {
            self.local_outcomes.remove(&instance);
            return Ok(matches!(proc.state, ProcState::Exited { .. }));
        }
        let session = proc.session_id;
        let now = self.clock.now_ms();
        let result = async {
            self.ensure_session_writer(session)?;
            if reconcile_dispatch {
                let guard = self.kernel.reserve_session(session).ok_or_else(|| {
                    octoii_storage::StoreError::Transient {
                        detail: "Session publication is in progress".into(),
                    }
                })?;
                let current = self.kernel.proc(instance)?;
                let store = self.store.clone();
                store.reconcile_dispatch(&current).await?;
                drop(guard);
            }
            self.transition(instance, status.clone(), now).await
        }
        .await;
        match result {
            Ok(()) => {
                self.local_outcomes.remove(&instance);
                Ok(matches!(status, ProcState::Exited { .. }))
            }
            Err(error) => {
                self.session_health.failed(session, &error, now);
                self.local_outcomes.insert(
                    instance,
                    health::LocalOutcome {
                        session,
                        status,
                        reconcile: reconcile_dispatch,
                    },
                );
                Err(error)
            }
        }
    }

    pub(super) async fn publish(&mut self, mut delta: KernelDelta) -> Result<()> {
        let writes = StateStore::proc_writes(&delta)?;
        for (session, _) in &writes {
            self.ensure_session_writer(*session)?;
        }
        let sessions = delta
            .sessions()
            .map(|change| change.after.clone().ok_or(GateError::InvalidTransition))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for session in &sessions {
            self.ensure_workspace_writer(session.workspace)?;
        }
        let permit = self.kernel.reserve_publication(&delta).ok_or_else(|| {
            octoii_storage::StoreError::Transient {
                detail: "a related Proc or display allocation is being published".into(),
            }
        })?;
        let store = self.store.clone();
        let state = self.clone();
        // Keep ownership through cancellation once a write reaches the owner.
        // No caller or kernel lock is held while storage acknowledges the batch.
        let task = tokio::task::spawn_local(async move {
            let _permit = permit;
            let mut committed_sessions = std::collections::BTreeSet::new();
            let mut committed_procs = BTreeMap::new();
            let mut writing_procs = false;
            let result = async {
                for session in sessions {
                    store
                        .write_session(&session)
                        .await
                        .map_err(|error| (session.id, error))?;
                    committed_sessions.insert(session.id);
                }
                writing_procs = true;
                for (session, ops) in writes {
                    let epoch = store
                        .write_session_procs(session, ops)
                        .await
                        .map_err(|error| (session, error))?;
                    committed_procs.insert(session, epoch);
                }
                Ok::<_, (SessionId, DaemonError)>(())
            }
            .await;
            let mut current = state.clone();
            for (&session, &epoch) in &committed_procs {
                current.session_health.healthy(session, epoch);
            }
            if let Err((session, error)) = result {
                let now = current.clock.now_ms();
                current.session_health.failed(session, &error, now);
                if writing_procs || !committed_sessions.is_empty() {
                    // Adopt acknowledged rows only. A lost acknowledgment is
                    // reconciled from verified storage by SessionHealth.
                    delta.retain_session_changes(|id| committed_sessions.contains(&id));
                    delta.retain_procs_in_sessions(|id| committed_procs.contains_key(&id));
                    current.install_delta(delta)?;
                }
                return Err(error);
            }
            current.install_delta(delta)
        });
        task.await.map_err(host_error)?
    }
}

impl ExecContext {
    fn install_delta(&mut self, delta: KernelDelta) -> Result<()> {
        use std::sync::atomic::Ordering;

        let host = self.kernel.host();
        let is_running = |row: &octoii_core::ProcStateRow| {
            row.record.host == host && row.record.state == ProcState::Running
        };
        let mut entered = 0;
        let mut left = 0;
        let mut inactive = Vec::new();
        let mut events = Vec::new();
        for change in delta.procs() {
            let before = change.before.as_ref();
            let after = change.after.as_ref();
            entered += usize::from(after.is_some_and(is_running));
            left += usize::from(before.is_some_and(is_running));
            if let Some(before) = before
                && after.is_none_or(|after| {
                    after.record.state != ProcState::Idle
                        || after.record.instance() != before.record.instance()
                })
            {
                inactive.push(before.record.instance());
            }
            if let Some(after) = after
                && self.changes.receiver_count() != 0
                && before.is_none_or(|before| {
                    before.record.state != after.record.state
                        || before.record.instance() != after.record.instance()
                })
            {
                events.push(after.record.clone());
            }
        }
        self.kernel.apply_delta(delta)?;
        if entered > left {
            self.active_local_procs
                .fetch_add(entered - left, Ordering::AcqRel);
        } else if left > entered {
            self.active_local_procs
                .fetch_sub(left - entered, Ordering::AcqRel);
        }
        for instance in inactive {
            self.idle_since.remove(&instance);
        }
        for row in events {
            let _ = self.changes.send(row);
        }
        Ok(())
    }

    pub(super) fn install_published_kernel(&mut self, old: &KernelSnapshot, next: Kernel) {
        if self.changes.receiver_count() != 0 {
            let previous = old
                .processes
                .iter()
                .map(|row| (row.id, row))
                .collect::<BTreeMap<_, _>>();
            for row in next.processes() {
                if previous.get(&row.id).is_none_or(|previous| {
                    previous.state != row.state || previous.instance() != row.instance()
                }) {
                    let _ = self.changes.send(row.clone());
                }
            }
        }
        self.kernel.replace_verified(next);
        self.update_active_local_procs();
        self.idle_since.retain(|instance, _| {
            self.kernel
                .proc(*instance)
                .is_ok_and(|row| row.state == ProcState::Idle)
        });
    }
}

impl ExecContext {
    pub(super) async fn transition(
        &mut self,
        instance: ProcInstance,
        status: ProcState,
        now_ms: u64,
    ) -> Result<()> {
        self.ensure_session_writer(self.kernel.proc(instance)?.session_id)?;
        if self.kernel.proc(instance)?.state == status {
            return Ok(());
        }
        let (_, delta) = self.kernel.stage(|tx| {
            tx.transition(instance, status, now_ms)?;
            Ok(())
        })?;
        self.publish(delta).await
    }

    pub(super) async fn refresh(&mut self, instance: ProcInstance, now_ms: u64) -> Result<()> {
        if self.local_stops.contains(&instance)
            || self.local_outcomes.contains_key(&instance)
            || self.executions.refreshing(instance)
            || self
                .ensure_session_writer(self.kernel.proc(instance)?.session_id)
                .is_err()
        {
            return Ok(());
        }
        if let Some((proc, _guard)) = self.executions.take_for_refresh(instance) {
            return self.refresh_structured(instance, proc, now_ms).await;
        }
        let record = self.kernel.proc(instance)?;
        if let Some(term) = self.executions.terminal(instance) {
            let background_at = (!self
                .terminal_attachments
                .keys()
                .into_iter()
                .any(|(target, _)| target == instance))
            .then_some(now_ms);
            let store = self.store.clone();
            while let Some(screen) = term.handle.screen_observation() {
                if let Some(trigger) = pty_snapshots::trigger(screen.boundary)
                    && let Err(error) = store
                        .append_pty_snapshot(&record, trigger, screen.text.clone(), background_at)
                        .await
                {
                    tracing::warn!(proc = %record.id, %error, "could not publish settled PTY snapshot");
                    break;
                }
                term.handle.acknowledge_screen_observation(&screen);
            }
        }
        if !record.state.is_terminal()
            && let Some(term) = self.executions.terminal(instance)
            && let Some(status) = terminal::process_state(term.handle.info().state)
        {
            self.transition(instance, status, now_ms).await?;
        }
        Ok(())
    }

    pub(super) async fn publish_pty_snapshot(
        &mut self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        now_ms: u64,
    ) -> Result<SyscallReply> {
        use octoii_core::PtySnapshotReceipt;

        if !principal.is_human() {
            return Err(GateError::Unauthorized.into());
        }
        self.ensure_session_writer(self.kernel.proc(target)?.session_id)?;
        self.refresh(target, now_ms).await?;
        let record = self.kernel.proc(target)?;
        let text = if let Some(term) = self.executions.terminal(target) {
            term.handle.observe_screen_now().await.map_err(host_error)?
        } else {
            None
        };
        let receipt = if let Some(text) = text {
            self.ensure_session_writer(record.session_id)?;
            if self.kernel.proc(target)? != record || self.kernel.is_stopping(target) {
                return Err(GateError::StaleInstance.into());
            }
            let store = self.store.clone();
            store
                .append_pty_snapshot(&record, pty_snapshots::Trigger::Manual, text, None)
                .await?
        } else {
            PtySnapshotReceipt::Unavailable
        };
        Ok(SyscallReply::PtySnapshotPublished(receipt))
    }

    pub(super) async fn refresh_structured(
        &mut self,
        instance: ProcInstance,
        proc: StructuredProc,
        now_ms: u64,
    ) -> Result<()> {
        let store = self.store.clone();
        match proc {
            StructuredProc::Starting {
                task,
                mut admission,
                input,
            } if task.is_finished() => {
                return match task.finish().await.and_then(|result| result) {
                    Ok((session, caps)) => {
                        admission.caps = caps;
                        let result = self
                            .complete_structured_start(instance, session, admission, input, now_ms)
                            .await;
                        if let Err(error) = &result
                            && self
                                .kernel
                                .proc(instance)
                                .is_ok_and(|row| row.state == ProcState::Starting)
                        {
                            self.abandon_structured(instance, error, now_ms).await?;
                        }
                        result
                    }
                    Err(error) => {
                        self.finish_local_outcome(instance, ProcState::Unknown, false)
                            .await?;
                        Err(error)
                    }
                };
            }
            StructuredProc::Running {
                task,
                mut dispatch,
                live,
                ..
            } if task.is_finished() => {
                let finished = task.finish().await.ok();
                let run = finished.as_ref().and_then(|(_, run)| run.as_ref());
                let (status, entries) = run.map_or((NoticeKind::Unknown, &[][..]), |run| {
                    (run.status, run.entries.as_slice())
                });
                if status != NoticeKind::Expired
                    && let Err(error) = store.maintain_dispatch(&mut dispatch).await
                {
                    self.abandon_structured(instance, &error, now_ms).await?;
                    return Err(error);
                }
                let mut record = self.kernel.proc(instance)?.clone();
                if let Some((Some(session), _)) = &finished
                    && let Some(binding) = &mut record.provider_binding
                {
                    binding.native_session_id = session.native_session_id.clone();
                }
                let binding = match store
                    .finish_dispatch(&record, &dispatch, status, entries)
                    .await
                {
                    Ok(binding) => binding,
                    Err(error) => {
                        self.abandon_structured(instance, &error, now_ms).await?;
                        return Err(error);
                    }
                };
                if let Some(binding) = binding {
                    self.kernel
                        .mutate(|tx| tx.set_provider_binding(instance, binding))?;
                }
                live.commit(entries);
                if (matches!(status, NoticeKind::Completed | NoticeKind::Expired)
                    || status == NoticeKind::Cancelled
                        && matches!(
                            record.driver,
                            DriverKind::Builtin | DriverKind::Direct { .. }
                        ))
                    && let Some((Some(session), _)) = finished
                {
                    self.executions
                        .insert_driver(instance, StructuredProc::Idle(session));
                    return self
                        .finish_local_outcome(instance, ProcState::Idle, false)
                        .await
                        .map(drop);
                }
                let state = match status {
                    NoticeKind::NeedsHandoff => ProcState::NeedsHandoff {
                        reason: "Provider interaction requires handoff".into(),
                    },
                    _ => ProcState::Unknown,
                };
                return self
                    .finish_local_outcome(instance, state, false)
                    .await
                    .map(drop);
            }
            StructuredProc::Running {
                task,
                mut dispatch,
                live,
                model,
                cancel,
            } => {
                if let Err(error) = store.maintain_dispatch(&mut dispatch).await {
                    drop(task);
                    self.abandon_structured(instance, &error, now_ms).await?;
                    return Err(error);
                }
                self.executions.insert_driver(
                    instance,
                    StructuredProc::Running {
                        task,
                        dispatch,
                        live,
                        model,
                        cancel,
                    },
                );
            }
            StructuredProc::Idle(session) if session.is_closed() => {
                return self
                    .finish_local_outcome(instance, ProcState::Unknown, false)
                    .await
                    .map(drop);
            }
            proc => {
                self.executions.insert_driver(instance, proc);
            }
        }
        Ok(())
    }

    pub(super) async fn abandon_structured(
        &mut self,
        instance: ProcInstance,
        error: &DaemonError,
        now_ms: u64,
    ) -> Result<()> {
        let session = self.kernel.proc(instance)?.session_id;
        self.session_health.failed(session, error, now_ms);
        if self.session_health.check(session).is_err() {
            // The signed Session state belongs to the current writer. Stop
            // advertising this host's old execution while leaving that state alone.
            let (_, delta) = self.kernel.stage(|tx| {
                tx.transition(instance, ProcState::Unknown, now_ms)?;
                Ok(())
            })?;
            self.install_delta(delta)?;
            self.local_outcomes.insert(
                instance,
                health::LocalOutcome {
                    session,
                    status: ProcState::Unknown,
                    reconcile: true,
                },
            );
            return Ok(());
        }
        self.transition(instance, ProcState::Unknown, now_ms).await
    }
}

impl ExecContext {
    pub(super) async fn refresh_index(&mut self) -> Result<()> {
        let Some(scan) = self.index.next_stream() else {
            return Ok(());
        };
        let instance = scan.target;
        let Ok(record) = self.kernel.proc(instance) else {
            self.index.discard(&scan);
            return Ok(());
        };
        let store = self.store.session(record.session_id);
        let page = match store.entries(&record, scan.after).await {
            Ok(page) => page,
            Err(DaemonError::Store(
                octoii_storage::StoreError::Unauthorized
                | octoii_storage::StoreError::VolumeTombstoned,
            )) => {
                self.index.discard(&scan);
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        if self
            .kernel
            .proc(instance)
            .is_ok_and(|current| current.session_id == record.session_id)
        {
            self.index.apply(&scan, page);
        }
        Ok(())
    }
}

impl ExecContext {
    pub(super) async fn search_entries(
        &mut self,
        principal: &CallerPrincipal,
        query: &str,
        now_ms: u64,
    ) -> Result<SyscallReply> {
        let query = EntryIndex::query(query)
            .ok_or_else(|| GateError::InvalidRequest("invalid entry search text".into()))?;
        let records = self.kernel.list(principal, None, now_ms)?;
        let matching_sessions = self.index.matching_sessions(
            records.iter().map(|row| (row.instance(), row.session_id)),
            &query,
        );
        let store = self.store.clone();
        let readable = async move {
            let mut readable = std::collections::BTreeSet::new();
            for session in matching_sessions {
                if store.can_read_session(session).await {
                    readable.insert(session);
                }
            }
            readable
        }
        .await;
        let now = self.clock.now_ms();
        self.kernel
            .authorize(principal, Operation::ListProcesses, now)?;
        let records = records.iter().filter(|record| {
            readable.contains(&record.session_id)
                && self
                    .kernel
                    .authorize(principal, Operation::ReadProc(record.instance()), now)
                    .is_ok()
        });
        Ok(SyscallReply::EntryMatches(self.index.matches(
            records.map(|row| (row.instance(), row.session_id)),
            &query,
            50,
        )))
    }
}
