//! Kernel transitions, launch admission and recovery.
use super::attachments::RunAttachments;
use super::*;
use crate::error::DaemonError;
use octoii_core::{ContextMode, ProcIsolation, ProviderBinding};

impl State {
    pub(super) fn agent_proc(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        now_ms: u64,
    ) -> Result<&ProcRecord> {
        self.kernel
            .authorize(principal, Operation::ReadProc(target), now_ms)?;
        Ok(self.kernel.proc(target)?)
    }

    pub(super) fn ensure_writer(&self) -> Result<()> {
        if self.workspace_pending.is_some() {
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
            .terms
            .get(&instance)
            .ok_or_else(|| GateError::Driver("this Proc has no live terminal binding".into()))?
            .handle
            .clone())
    }

    pub(super) fn viewer(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        viewer: ViewerId,
        generation: u64,
    ) -> Result<()> {
        let matches = self
            .viewers
            .get(&(target, viewer.0))
            .is_some_and(|grant| grant.generation == generation && grant.principal == *principal);
        if matches {
            Ok(())
        } else {
            Err(GateError::Unauthorized.into())
        }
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

impl LockedState<'_> {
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
            } => self.relocate_workspace(principal, workspace, destination, now_ms),
            Syscall::ConfigureExact {
                target,
                work_mode,
                access_mode,
            } => {
                self.ensure_writer()?;
                let next = self.kernel.configure_builtin(
                    principal,
                    target,
                    work_mode,
                    access_mode,
                    now_ms,
                )?;
                if !matches!(self.structured.get(&target), Some(StructuredProc::Idle(session)) if !session.is_closed())
                {
                    return Err(GateError::InvalidTransition.into());
                }
                let record = self.kernel.proc(target)?;
                self.ensure_session_writer(record.session_id)?;
                self.checkout_generation(record.session_id)?;
                let old = self.kernel.snapshot();
                self.publish(&old, next).await?;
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
                let ticket = self
                    .store
                    .request_approval(record, approver, self.checkout_generation(session)?, text)
                    .await?;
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
                Ok(SyscallReply::PtySnapshots(
                    self.store.pty_snapshots(record, after).await?,
                ))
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
                self.store.rewind_builtin(record, checkpoint).await?;
                Ok(SyscallReply::Ack)
            }
            Syscall::List { session } => {
                self.kernel
                    .authorize(principal, Operation::ListProcesses, now_ms)?;
                Ok(SyscallReply::Processes(
                    self.kernel
                        .processes()
                        .filter(|record| session.is_none_or(|session| session == record.session_id))
                        .filter(|record| {
                            self.kernel
                                .authorize(
                                    principal,
                                    Operation::ReadProc(record.instance()),
                                    now_ms,
                                )
                                .is_ok()
                        })
                        .cloned()
                        .collect(),
                ))
            }
            Syscall::Get { target } => {
                let instance = self.resolve(principal, &target, Operation::ReadProc, now_ms)?;
                self.refresh(instance, now_ms).await?;
                Ok(SyscallReply::Process(self.kernel.proc(instance)?.clone()))
            }
            Syscall::SessionList => {
                self.kernel
                    .authorize(principal, Operation::ListSessions, now_ms)?;
                Ok(SyscallReply::Sessions(
                    self.kernel
                        .sessions()
                        .filter(|row| {
                            self.kernel
                                .authorize(principal, Operation::ReadSession(row.id), now_ms)
                                .is_ok()
                        })
                        .cloned()
                        .collect(),
                ))
            }
            Syscall::SessionRead { session } => {
                self.kernel
                    .authorize(principal, Operation::ReadSession(session), now_ms)?;
                Ok(SyscallReply::Session(
                    self.kernel
                        .session(session)
                        .ok_or(GateError::UnknownSession)?
                        .clone(),
                ))
            }
            Syscall::Agents => {
                self.kernel
                    .authorize(principal, Operation::ReadProfiles, now_ms)?;
                let summaries = super::profiles::list(&self.profile_root)?;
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

impl State {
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
        let identity = pty::workspace_identity(&root).map_err(host_error)?;
        let existing = self
            .kernel
            .workspaces()
            .find(|row| row.root == root)
            .cloned();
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
        let mut next = Kernel::rehydrate(self.kernel.snapshot())?;
        next.register_workspace(principal, row.clone())?;
        self.pin_memory_repo(&row).await?;
        if let Err(error) = self.store.write_workspaces(&next.snapshot().workspaces) {
            self.workspace_pending = Some(row.id);
            return Err(error);
        }
        self.kernel = next;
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
        let mut next = Kernel::rehydrate(self.kernel.snapshot())?;
        next.create_session(principal, row.clone(), now_ms)?;
        if let Err(error) = self.store.write_session(row).await {
            self.session_health.failed(row.id, &error, now_ms);
            return Err(error);
        }
        self.kernel = next;
        Ok(())
    }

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
        if self.bearers.contains_key(&credential.digest) {
            return Err(GateError::AlreadyExists.into());
        }
        self.pending_bearers.expire(now_ms);
        self.pending_bearers.register(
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
            self.pending_bearers.take(registration);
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
        let pending = self
            .pending_bearers
            .take(registration)
            .ok_or(GateError::StaleInstance)?;
        self.bearers
            .insert(registration.digest, activation.claims.clone());
        pending.ready.send_replace(());
        Ok(())
    }
}

impl LockedState<'_> {
    pub(super) async fn spawn(
        &mut self,
        principal: &CallerPrincipal,
        entry: Start,
        spec: SpawnRequest,
        socket: &Path,
        now_ms: u64,
    ) -> Result<SyscallReply> {
        let now_ms = now_ms.max(self.clock.now_ms());
        let sync_snapshots = matches!(entry, Start::SpawnWithPtySnapshots(_));
        if sync_snapshots
            && (!principal.is_human() || !matches!(spec.driver, DriverKind::Pty { .. }))
        {
            return Err(GateError::Unauthorized.into());
        }
        self.kernel.authorize(
            principal,
            Operation::CreateExecutor(entry.entrance()),
            now_ms,
        )?;
        let preferences = self.store.preferences().await?;
        let entrance = entry.entrance();
        if let Some(session) = principal.proc_claims().map(|claims| claims.session) {
            self.ensure_session_writer(session)?;
        }
        let workspace_id = match &entry {
            Start::Fork(destination) => destination.session.workspace,
            _ => {
                let session = match entry.entrance() {
                    ExecutorEntrance::Spawn(session)
                    | ExecutorEntrance::IndependentSchedule(session) => session,
                    ExecutorEntrance::Handoff(target) => self.kernel.proc(target)?.session_id,
                    _ => return Err(GateError::UnknownSession.into()),
                };
                self.kernel
                    .session(session)
                    .ok_or(GateError::UnknownSession)?
                    .workspace
            }
        };
        self.ensure_workspace_writer(workspace_id)?;
        let workspace = self
            .kernel
            .workspace(workspace_id)
            .ok_or(GateError::UnknownWorkspace)?;
        if pty::workspace_identity(&workspace.root).map_err(host_error)? != workspace.identity {
            return Err(GateError::StaleWorkspace.into());
        }
        let mut spec = spec;
        spec.budget.get_or_insert(preferences.default_proc_budget);
        let spec = super::profiles::resolve(
            &self.profile_root,
            &workspace.root,
            principal.is_human(),
            spec,
        )?;
        if sync_snapshots && !matches!(spec.driver, DriverKind::Pty { .. }) {
            return Err(GateError::Unauthorized.into());
        }
        let launch = if drivers::supports(&spec.driver) {
            let stored_key = if spec.driver == DriverKind::Builtin && self.models.is_none() {
                let model =
                    octoii_runtime::builtin_model_reference(preferences.default_model.clone());
                match octoii_ai::catalogue::split_reference(&model) {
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
            Some(drivers::prepare(
                self.models.as_ref(),
                #[cfg(feature = "harnesses")]
                &self.profile_root,
                principal,
                &spec,
                preferences.default_model,
                stored_key,
            )?)
        } else {
            None
        };
        let (spec, admission) = if let Some(launch) = &launch {
            let mut spec = spec;
            if principal.is_human() {
                spec.granted_caps
                    .insert(octoii_core::Capability::ReadMemory);
            }
            (
                spec,
                DriverAdmission {
                    account_authorized: true,
                    caps: launch.initial_caps(),
                    ..DriverAdmission::default()
                },
            )
        } else {
            let mut admission = DriverAdmission::native_pty();
            admission.account_authorized = matches!(spec.account_source, AccountSource::Default);
            (spec, admission)
        };
        let old = self.kernel.snapshot();
        let mut next = Kernel::rehydrate(old.clone())?;
        let proc_id = ProcId(rand::random());
        let new_session = match &entry {
            Start::Fork(destination) => Some(destination.session.clone()),
            Start::Existing(_) | Start::SpawnWithPtySnapshots(_) => None,
        };
        if let Start::Fork(destination) = &entry {
            self.ensure_session_writer(destination.source)?;
        }
        let staged = match entry {
            Start::Existing(entrance) => {
                next.begin_execution(principal, entrance, spec, admission, proc_id, now_ms)?
            }
            Start::SpawnWithPtySnapshots(session) => next.begin_execution(
                principal,
                ExecutorEntrance::Spawn(session),
                spec,
                admission,
                proc_id,
                now_ms,
            )?,
            Start::Fork(destination) => {
                next.begin_fork(principal, destination, spec, admission, proc_id, now_ms)?
            }
        };
        let instance = staged.instance;
        let session = staged.session_id;
        self.ensure_session_writer(session)?;
        let request = staged.request;
        let registered = next
            .workspace(staged.workspace_id)
            .ok_or(GateError::UnknownWorkspace)?;
        if registered.generation != staged.checkout_generation
            || pty::workspace_identity(&registered.root).map_err(host_error)? != registered.identity
        {
            return Err(GateError::StaleWorkspace.into());
        }
        let registered = registered.clone();
        let continuation = if launch.is_some() {
            self.provider_continuation(principal, &request, &registered, &mut next, now_ms)
                .await?
        } else {
            if request.context != ContextMode::Fresh {
                return Err(GateError::Unsupported(
                    "continuation requires a structured driver".into(),
                )
                .into());
            }
            drivers::Continuation::default()
        };
        // Publish the exact starting instance before doing anything that can
        // create checkout state or an OS process.
        if let Err(error) = self.persist_start(&old, next, new_session).await {
            if self.session_health.is_degraded(session) {
                self.local_outcomes.insert(
                    instance,
                    health::LocalOutcome {
                        session,
                        status: ProcState::Failed {
                            reason: "start could not be published".into(),
                        },
                        reconcile: false,
                    },
                );
            }
            return Err(error);
        }
        let worktrees = self.worktrees.clone();
        let isolated = matches!(request.isolation, ProcIsolation::Worktree { .. });
        let mut orphan = None;
        let mut failure_state = None;
        let result = async {
            let checkout = if let ProcIsolation::Worktree { base_ref } = &request.isolation {
                let source = registered.clone();
                let service = worktrees.clone();
                let checkout = self
                    .unlocked(async move {
                        service
                            .lock()
                            .await
                            .create(instance, &source, base_ref.as_deref())
                            .await
                    })
                    .await
                    .map_err(host_error)?;
                self.check_start(principal, entrance, instance, &registered)?;
                let old = self.kernel.snapshot();
                let mut next = old.clone();
                let proc = next
                    .processes
                    .iter_mut()
                    .find(|row| row.instance() == instance)
                    .ok_or(GateError::StaleInstance)?;
                proc.cwd_hint = checkout.root.to_string_lossy().into_owned();
                self.publish(&old, Kernel::rehydrate(next)?).await?;
                checkout
            } else {
                registered.clone()
            };
            self.check_start(principal, entrance, instance, &registered)?;
            let now_ms = self.clock.now_ms();
            if let Some(launch) = launch {
                #[cfg(feature = "harnesses")]
                let mcp = if matches!(
                    request.driver,
                    DriverKind::Acp { .. } | DriverKind::Direct { .. }
                ) {
                    let token = ProcToken::from_bytes(rand::random());
                    let claims = self
                        .kernel
                        .proc_claims(instance, now_ms.saturating_add(TOKEN_TTL_MS))?;
                    let program = std::env::current_exe().map_err(host_error)?;
                    let socket = socket.to_str().ok_or_else(|| {
                        GateError::InvalidRequest("Proc MCP socket path must be UTF-8".into())
                    })?;
                    let server = octoii_harness_core::McpStdio {
                        name: "octoii".into(),
                        command: program,
                        args: vec!["exec".into(), "--proc-mcp".into()],
                        environment: BTreeMap::from([
                            ("OCTOII_SOCK".into(), socket.into()),
                            ("OCTOII_TOKEN".into(), token.encode_env().with(Clone::clone)),
                        ]),
                    };
                    Some((digest(&token), claims, server))
                } else {
                    None
                };
                #[cfg(feature = "harnesses")]
                let mcp = mcp.map(|(digest, claims, server)| {
                    self.bearers.insert(digest, claims);
                    server
                });
                self.structured.insert(
                    instance,
                    drivers::start(
                        launch,
                        request,
                        checkout,
                        admission,
                        continuation,
                        #[cfg(feature = "harnesses")]
                        mcp,
                    ),
                );
                self.index.register(instance);
                return Ok(SyscallReply::Spawned(self.kernel.proc(instance)?.clone()));
            }
            let mut launch = pty::spawn_spec(
                &request.program,
                &request.args,
                &checkout,
                request.initial_pty_size,
                &request.env_overrides,
            )
            .map_err(host_error)?;
            let record = self.kernel.proc(instance)?.clone();
            if sync_snapshots {
                pty_snapshots::authorize(&request, request.resolved_role.as_deref(), &launch)?;
            }
            launch
                .env
                .insert("OCTOII_PROC_ID".into(), record.id.to_string().into());
            launch
                .env
                .insert("OCTOII_SESSION_ID".into(), session.to_string().into());
            let credential = if sync_snapshots {
                // No managed credentials may reach a program whose display is published.
                None
            } else {
                make_injection(principal, &record, &request, socket, now_ms, &mut launch)?
            };
            let registration = credential
                .as_ref()
                .map(|credential| self.stage_bearer(credential))
                .transpose()?;
            let pty = self.pty.clone();
            let spawned = self
                .unlocked(async move {
                    let mut pty = pty.lock().await;
                    let spawned = (&mut *pty)
                        .spawn(pty::PtyLaunch {
                            spec: launch,
                            sync_snapshots,
                        })
                        .await?;
                    let socket = pty.socket(spawned.manager.holder_generation());
                    Ok::<_, pty::PtyLaunchFailure>((spawned, socket))
                })
                .await;
            let (
                pty::SpawnedPty {
                    manager,
                    handle,
                    id,
                },
                holder_socket_path,
            ) = match spawned {
                Ok(spawned) => spawned,
                Err(failure) => {
                    failure_state = Some(failure.state);
                    return Err(failure.error);
                }
            };
            orphan = Some(handle.clone());
            let events = handle.subscribe_events();
            let info = handle.info();
            let state = LocalProcState {
                instance,
                pid: info.identity.pid,
                start_time: info.identity.start_time,
                holder_gen: manager.holder_generation(),
                holder_socket_path,
                terminal_id: id.0,
            };
            let mut terminal = HeldTerminal {
                handle,
                binding: state,
                pgid: info.identity.pgid,
                credential: None,
                checkpoint_position: None,
                credential_binding_write: std::sync::Weak::new(),
            };
            let position = terminal.checkpoint_position();
            // Keep enough identity to recover the PTY even if launch is
            // interrupted. A pending credential must never be recovered.
            let mut binding = terminal.binding_record();
            let handle = terminal.handle.clone();
            let path = self.store.binding_path(instance.proc_id);
            self.check_start(principal, entrance, instance, &registered)?;
            self.unlocked(tokio::task::spawn_blocking(move || {
                binding.parser = handle.checkpoint();
                StateStore::write_binding_at(&path, &binding)
            }))
            .await
            .map_err(host_error)??;
            self.check_start(principal, entrance, instance, &registered)?;
            let old = self.kernel.snapshot();
            let mut next = self.kernel.clone();
            next.complete_start(instance, admission, self.clock.now_ms())?;
            self.publish(&old, next).await?;
            terminal.checkpoint_position = Some(position);
            let credential_binding = if let Some(registration) = &registration {
                self.activate_bearer(registration)?;
                terminal.credential = credential;
                let write = Arc::new(());
                terminal.credential_binding_write = Arc::downgrade(&write);
                Some((write, terminal.binding_record()))
            } else {
                None
            };
            let handle = terminal.handle.clone();
            self.terms.insert(instance, terminal);
            let now_ms = self.clock.now_ms();
            self.track_terminal(instance, events, now_ms);
            orphan = None;
            failure_state = Some(ProcState::Running);
            if let Some((write, mut binding)) = credential_binding {
                let path = self.store.binding_path(instance.proc_id);
                let handle = handle.clone();
                self.unlocked(tokio::task::spawn_blocking(move || {
                    let _write = write;
                    binding.parser = handle.checkpoint();
                    StateStore::write_binding_at(&path, &binding)
                }))
                .await
                .map_err(host_error)??;
            }
            if let Some(input) = &request.initial_input {
                let receipt = self.unlocked(deliver(&handle, input)).await;
                if !receipt.is_ok_and(|receipt| receipt == SendReceipt::Written) {
                    return Err(GateError::Driver(format!(
                        "Proc {} started but initial input was not confirmed",
                        record.display_ref
                    ))
                    .into());
                }
            }
            let now_ms = self.clock.now_ms();
            self.refresh(instance, now_ms).await?;
            Ok(SyscallReply::Spawned(self.kernel.proc(instance)?.clone()))
        }
        .await;

        if let Err(error) = &result
            && failure_state != Some(ProcState::Running)
        {
            let final_state = match orphan {
                Some(handle) => match self
                    .unlocked(handle.kill(
                        ControlPrincipal::authorized_by_host(),
                        Duration::from_secs(1),
                    ))
                    .await
                {
                    Ok(receipt) => ProcState::Exited {
                        code: receipt.exit.code,
                    },
                    Err(error) => {
                        tracing::warn!(%error, proc = %instance.proc_id, "uncommitted PTY termination could not be verified");
                        ProcState::Unknown
                    }
                },
                None => failure_state.unwrap_or_else(|| ProcState::Failed {
                    reason: error.to_string(),
                }),
            };
            if isolated && final_state != ProcState::Unknown {
                let cleanup = self
                    .unlocked(async move { worktrees.lock().await.reap(instance).await })
                    .await;
                if let Err(error) = cleanup {
                    tracing::debug!(%error, proc = %instance.proc_id, "aborted Worktree cleanup deferred");
                }
            }
            if let Err(error) = self
                .finish_local_outcome(instance, final_state, false)
                .await
            {
                tracing::debug!(%error, proc = %instance.proc_id, "launch outcome publication deferred");
            }
        }
        result
    }

    fn check_start(
        &self,
        principal: &CallerPrincipal,
        entrance: ExecutorEntrance,
        instance: ProcInstance,
        workspace: &WorkspaceRegistration,
    ) -> Result<()> {
        let now = self.clock.now_ms();
        self.kernel
            .authorize(principal, Operation::CreateExecutor(entrance), now)?;
        let record = self.kernel.proc(instance)?;
        self.ensure_session_writer(record.session_id)?;
        if self.kernel.is_stopping(instance) || record.state != ProcState::Starting {
            return Err(GateError::Stopping.into());
        }
        if self.kernel.workspace(workspace.id) != Some(workspace)
            || self.kernel.policy(instance)?.checkout_generation != workspace.generation
            || pty::workspace_identity(&workspace.root).map_err(host_error)? != workspace.identity
        {
            return Err(GateError::StaleWorkspace.into());
        }
        Ok(())
    }
}

impl State {
    async fn provider_continuation(
        &self,
        principal: &CallerPrincipal,
        request: &SpawnRequest,
        destination: &WorkspaceRegistration,
        next: &mut Kernel,
        now_ms: u64,
    ) -> Result<drivers::Continuation> {
        let (from, anchor, include_artifacts) = match &request.context {
            ContextMode::Fresh => return Ok(drivers::Continuation::default()),
            ContextMode::Resume { from } => (from, None, true),
            ContextMode::Fork { from, at_seq } => (from, *at_seq, true),
            ContextMode::Handoff {
                from,
                include_artifacts,
            } => (from, None, *include_artifacts),
        };
        let source = self.resolve(principal, from, Operation::ReadProc, now_ms)?;
        let record = self.kernel.proc(source)?;
        if !record.driver.has_entries() {
            return Err(
                GateError::Unsupported("continuation requires a structured source".into()).into(),
            );
        }
        if include_artifacts {
            self.kernel.authorize(
                principal,
                Operation::ReadArtifact(record.session_id),
                now_ms,
            )?;
        }
        if record.driver == DriverKind::Builtin && request.driver == DriverKind::Builtin {
            let local_context = matches!(request.context, ContextMode::Fork { .. })
                || matches!(request.context, ContextMode::Resume { .. })
                    && record
                        .provider_binding
                        .as_ref()
                        .is_some_and(|binding| !binding.tainted);
            if local_context
                && let Some(seed) = self.store.builtin_context_at(record, anchor).await?
            {
                return Ok(drivers::Continuation {
                    native: None,
                    handoff: Some(seed),
                });
            }
        }
        let handoff = self
            .store
            .provider_handoff(record, anchor, include_artifacts)
            .await?;
        let native = if matches!(request.context, ContextMode::Resume { .. })
            && matches!(request.driver, DriverKind::Direct { .. })
            && request.isolation == ProcIsolation::Shared
            && record.isolation == ProcIsolation::Shared
            && record.driver == request.driver
            && record.account_source == request.account_source
            && record.host == self.kernel.host()
            && self
                .kernel
                .session(record.session_id)
                .is_some_and(|session| session.workspace == destination.id)
            && self.kernel.policy(source)?.checkout_generation == destination.generation
            && Path::new(&record.cwd_hint) == destination.root
            && (record.state.is_terminal() || record.state == ProcState::Unknown)
            && !self.kernel.is_stopping(source)
            && !self.structured.contains_key(&source)
        {
            if let Some(binding) = record
                .provider_binding
                .as_ref()
                .filter(|binding| !binding.tainted)
                && let Some(native) = binding.native_session_id.clone()
            {
                // Spend the source binding before an adapter receives it. A failed
                // native open may still have attached to the provider session.
                next.set_provider_binding(
                    source,
                    ProviderBinding {
                        tainted: true,
                        ..binding.clone()
                    },
                )?;
                Some(native)
            } else {
                None
            }
        } else {
            None
        };
        if native.is_none() && handoff.is_none() {
            return Err(GateError::Unsupported(
                "the source has no clean context for handoff".into(),
            )
            .into());
        }
        Ok(drivers::Continuation { native, handoff })
    }

    pub(super) async fn persist_start(
        &mut self,
        old: &KernelSnapshot,
        next: Kernel,
        session: Option<SessionRecord>,
    ) -> Result<()> {
        if let Some(session) = session {
            // The new Session becomes visible as soon as its catalog row is durable.
            if let Err(error) = self.store.write_session(&session).await {
                self.session_health
                    .failed(session.id, &error, self.clock.now_ms());
                return Err(error);
            }
            let mut current = old.clone();
            current.sessions.push(session);
            self.kernel = Kernel::rehydrate(current)?;
        }
        let published = self.kernel.snapshot();
        self.publish(&published, next).await
    }

    pub(super) async fn complete_structured_start(
        &mut self,
        instance: ProcInstance,
        session: drivers::Session,
        admission: DriverAdmission,
        input: Option<String>,
        now_ms: u64,
    ) -> Result<()> {
        if let Some(handoff) = &session.handoff {
            let binding = self
                .store
                .reset_context(self.kernel.proc(instance)?, handoff.clone())
                .await?;
            self.kernel.set_provider_binding(instance, binding)?;
            self.entry_sources.publish_checkpoint(instance);
        }
        let old = self.kernel.snapshot();
        let mut next = Kernel::rehydrate(old.clone())?;
        if let Some(mut binding) = next.proc(instance)?.provider_binding.clone() {
            binding.native_session_id = session.native_session_id.clone();
            next.set_provider_binding(instance, binding)?;
        }
        next.complete_start(instance, admission, now_ms)?;
        next.transition(instance, ProcState::Idle, now_ms)?;
        self.publish(&old, next).await?;
        self.structured
            .insert(instance, StructuredProc::Idle(session));
        if let Some(input) = input {
            self.start_structured_run(instance, &input, now_ms, false)
                .await?;
        }
        Ok(())
    }

    pub(super) async fn start_structured_run(
        &mut self,
        instance: ProcInstance,
        text: &str,
        now_ms: u64,
        fresh: bool,
    ) -> Result<()> {
        self.start_queued_run(instance, text, now_ms, None, fresh)
            .await
    }

    pub(super) async fn start_queued_run(
        &mut self,
        instance: ProcInstance,
        text: &str,
        now_ms: u64,
        delivery: Option<&octoii_storage::OutboxMessage>,
        fresh: bool,
    ) -> Result<()> {
        self.start_run(instance, text, now_ms, delivery, fresh, None)
            .await
    }

    pub(super) async fn start_composer_run(
        &mut self,
        instance: ProcInstance,
        text: &str,
        now_ms: u64,
        attachments: Arc<RunAttachments>,
    ) -> Result<()> {
        self.start_run(instance, text, now_ms, None, false, Some(attachments))
            .await
    }

    async fn start_run(
        &mut self,
        instance: ProcInstance,
        text: &str,
        now_ms: u64,
        delivery: Option<&octoii_storage::OutboxMessage>,
        fresh: bool,
        attachments: Option<Arc<RunAttachments>>,
    ) -> Result<()> {
        self.ensure_session_writer(self.kernel.proc(instance)?.session_id)?;
        if text.len() > drivers::MAX_PROMPT_BYTES {
            return Err(GateError::InvalidRequest("prompt exceeds the input budget".into()).into());
        }
        let Some(StructuredProc::Idle(driver_session)) = self.structured.get(&instance) else {
            return Err(
                GateError::Unsupported("structured session is busy or unavailable".into()).into(),
            );
        };
        let inject_memory = driver_session.first_turn || fresh;
        let record = self.kernel.proc(instance)?;
        if fresh
            && (record.spawned_by.is_none()
                || record.state != ProcState::Idle
                || delivery.is_some())
        {
            return Err(GateError::InvalidRequest(
                "fresh input requires an idle structured child".into(),
            )
            .into());
        }
        if !fresh
            && record
                .provider_binding
                .as_ref()
                .is_some_and(|binding| binding.tainted)
        {
            return Err(GateError::Unsupported(
                "provider context is tainted; use a fresh context or handoff".into(),
            )
            .into());
        }
        let session_id = record.session_id;
        let generation = self.checkout_generation(session_id)?;
        let memory = if inject_memory
            && self
                .kernel
                .proc_claims(instance, now_ms.saturating_add(TOKEN_TTL_MS))?
                .capabilities
                .contains(&octoii_core::Capability::ReadMemory)
        {
            let workspace = self
                .kernel
                .session(session_id)
                .ok_or(GateError::UnknownSession)?
                .workspace;
            match self.launch_memory(workspace).await {
                Ok(memory) => memory,
                Err(error) => {
                    tracing::debug!(%error, "Memory context unavailable for the provider turn");
                    None
                }
            }
        } else {
            None
        };
        if fresh {
            let record = self.kernel.proc(instance)?;
            let binding = self.store.reset_context(record, String::new()).await?;
            self.kernel.set_provider_binding(instance, binding)?;
            self.entry_sources.publish_checkpoint(instance);
        }
        let record = self.kernel.proc(instance)?;
        let previous = if !fresh && record.driver == DriverKind::Builtin {
            self.store.builtin_context(record).await?
        } else {
            None
        };
        let artifact_bytes = attachments
            .as_deref()
            .map_or_else(Vec::new, RunAttachments::artifact_bytes);
        let dispatch = match self
            .store
            .reserve_dispatch(record, text, delivery, generation, &artifact_bytes)
            .await
        {
            Ok(dispatch) => dispatch,
            Err(error) => {
                self.session_health.failed(session_id, &error, now_ms);
                if self.session_health.is_degraded(session_id) {
                    self.local_outcomes.insert(
                        instance,
                        health::LocalOutcome {
                            session: session_id,
                            status: ProcState::Idle,
                            reconcile: true,
                        },
                    );
                }
                return Err(error);
            }
        };
        if let Some(binding) = record.provider_binding.clone() {
            self.kernel.set_provider_binding(
                instance,
                ProviderBinding {
                    tainted: true,
                    ..binding
                },
            )?;
        }
        let tool_gateway = ToolGateway {
            state: self.tool_state.clone(),
            principal: CallerPrincipal::from_proc_claims(
                self.kernel
                    .proc_claims(instance, now_ms.saturating_add(5 * 60 * 1000))?,
            ),
            clock: self.clock.clone(),
        };
        if let Err(error) = self.transition(instance, ProcState::Running, now_ms).await {
            self.local_outcomes.insert(
                instance,
                health::LocalOutcome {
                    session: session_id,
                    status: ProcState::Idle,
                    reconcile: true,
                },
            );
            return Err(error);
        }
        let approval = dispatch.approved_until.map(|_| ApprovalDispatchGate {
            state: self.tool_state.clone(),
            session: session_id,
            instance,
            generation,
            dispatch: dispatch.clone(),
        });
        let Some(StructuredProc::Idle(session)) = self.structured.remove(&instance) else {
            unreachable!("checked while holding the runtime lock");
        };
        let model = session.model.clone();
        let (cancel, signal) = session
            .can_cancel_turn
            .then(|| watch::channel(false))
            .unzip();
        let live = self
            .entry_sources
            .start(instance, dispatch.id, cancel.is_some());
        let task = drivers::start_run(
            session,
            dispatch.id,
            drivers::RunInput {
                prompt: text.to_owned(),
                previous,
                fresh,
                memory,
                attachments,
                cancel: signal,
            },
            tool_gateway,
            approval,
            live.publisher(),
        );
        self.structured.insert(
            instance,
            StructuredProc::Running {
                task,
                dispatch,
                live,
                model,
                cancel,
            },
        );
        Ok(())
    }
}

impl LockedState<'_> {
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
        let old = self.kernel.snapshot();
        let mut next = Kernel::rehydrate(old.clone())?;
        let accepted = next.begin_stop(principal, instance, cascade, now_ms)?;
        for target in &accepted {
            if next.proc(*target)?.host != self.kernel.host() {
                return Err(GateError::Unsupported(
                    "remote stop requires an exec connection".into(),
                )
                .into());
            }
        }
        if accepted
            .iter()
            .any(|instance| self.local_stops.contains(instance))
        {
            return Err(GateError::Stopping.into());
        }
        let publication = self.publish(&old, next).await;
        for &instance in &accepted {
            if self.kernel.is_stopping(instance) {
                self.pending_bearers.cancel_instance(instance);
            }
        }
        publication?;
        let mut jobs = Vec::new();
        for instance in accepted {
            self.local_stops.insert(instance);
            self.bearers.retain(|_, claims| claims.instance != instance);
            let structured = self.structured.remove(&instance);
            let record = self.kernel.proc(instance)?.clone();
            let session = record.session_id;
            let builtin = record.driver == DriverKind::Builtin;
            let journal = if structured.is_some() {
                self.store.prepare_session_store(session).map(Some)
            } else {
                Ok(None)
            };
            let term = self.terms.get(&instance).map(|term| term.handle.clone());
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
                    Ok(Some(store)) => store.reconcile_dispatch(&record).await,
                    Ok(None) => Ok(()),
                    Err(error) => Err(error),
                };
                (instance, session, status, error, reconciled)
            });
        }
        let completed = self.unlocked(futures_util::future::join_all(jobs)).await;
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
            let result = self.finish_local_outcome(instance, status, false).await;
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

impl State {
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
                self.store
                    .reconcile_dispatch(self.kernel.proc(instance)?)
                    .await?;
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

    pub(super) async fn publish(&mut self, old: &KernelSnapshot, next: Kernel) -> Result<()> {
        let snapshot = next.snapshot();
        let writes = StateStore::proc_writes(old, &snapshot)?;
        for (session, _) in &writes {
            self.ensure_session_writer(*session)?;
        }
        let mut committed = Vec::new();
        for (session, ops) in writes {
            match self.store.write_session_procs(session, ops).await {
                Ok(epoch) => {
                    committed.push(session);
                    self.session_health.healthy(session, epoch);
                }
                Err(error) => {
                    self.session_health
                        .failed(session, &error, self.clock.now_ms());
                    // A cascade can span volumes. Apply the committed prefix and
                    // leave the failed volume for verified head recovery.
                    let mut partial = old.clone();
                    partial.next_display = snapshot.next_display;
                    for session in committed {
                        if partial.sessions.iter().all(|row| row.id != session)
                            && let Some(row) = next.session(session)
                        {
                            partial.sessions.push(row.clone());
                        }
                        let processes = snapshot
                            .processes
                            .iter()
                            .filter(|row| row.session_id == session)
                            .cloned()
                            .collect::<Vec<_>>();
                        let instances = processes
                            .iter()
                            .map(ProcRecord::instance)
                            .collect::<std::collections::BTreeSet<_>>();
                        let rows = crate::state::SessionProcs {
                            processes,
                            policies: snapshot
                                .policies
                                .iter()
                                .filter(|row| instances.contains(&row.instance))
                                .cloned()
                                .collect(),
                            stopping: snapshot
                                .stopping
                                .iter()
                                .filter(|row| instances.contains(row))
                                .copied()
                                .collect(),
                            next_display: snapshot.next_display,
                        };
                        super::health::replace_session_procs(&mut partial, session, rows);
                    }
                    self.install_published_kernel(old, Kernel::rehydrate(partial)?);
                    return Err(error);
                }
            }
        }
        self.install_published_kernel(old, next);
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
        self.kernel = next;
        self.update_active_local_procs();
        self.idle_since.retain(|instance, _| {
            self.kernel
                .proc(*instance)
                .is_ok_and(|row| row.state == ProcState::Idle)
        });
    }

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
        let old = self.kernel.snapshot();
        let mut next = Kernel::rehydrate(old.clone())?;
        next.transition(instance, status, now_ms)?;
        self.publish(&old, next).await
    }

    pub(super) async fn refresh(&mut self, instance: ProcInstance, now_ms: u64) -> Result<()> {
        if self.local_stops.contains(&instance)
            || self.local_outcomes.contains_key(&instance)
            || self
                .ensure_session_writer(self.kernel.proc(instance)?.session_id)
                .is_err()
        {
            return Ok(());
        }
        if let Some(proc) = self.structured.remove(&instance) {
            return self.refresh_structured(instance, proc, now_ms).await;
        }
        let record = self.kernel.proc(instance)?;
        if let Some(term) = self.terms.get(&instance) {
            let background_at =
                (!self.viewers.keys().any(|(target, _)| *target == instance)).then_some(now_ms);
            while let Some(screen) = term.handle.screen_observation() {
                if let Some(trigger) = pty_snapshots::trigger(screen.boundary)
                    && let Err(error) = self
                        .store
                        .append_pty_snapshot(record, trigger, screen.text.clone(), background_at)
                        .await
                {
                    tracing::warn!(proc = %record.id, %error, "could not publish settled PTY snapshot");
                    break;
                }
                term.handle.acknowledge_screen_observation(&screen);
            }
        }
        if !record.state.is_terminal()
            && let Some(term) = self.terms.get(&instance)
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
        let text = if let Some(term) = self.terms.get(&target) {
            term.handle.observe_screen_now().await.map_err(host_error)?
        } else {
            None
        };
        let receipt = if let Some(text) = text {
            self.store
                .append_pty_snapshot(record, pty_snapshots::Trigger::Manual, text, None)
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
                    && let Err(error) = self.store.maintain_dispatch(&mut dispatch).await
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
                let binding = match self
                    .store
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
                    self.kernel.set_provider_binding(instance, binding)?;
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
                    self.structured
                        .insert(instance, StructuredProc::Idle(session));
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
                if let Err(error) = self.store.maintain_dispatch(&mut dispatch).await {
                    drop(task);
                    self.abandon_structured(instance, &error, now_ms).await?;
                    return Err(error);
                }
                self.structured.insert(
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
                self.structured.insert(instance, proc);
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
            self.kernel
                .transition(instance, ProcState::Unknown, now_ms)?;
            self.update_active_local_procs();
            self.local_outcomes.insert(
                instance,
                health::LocalOutcome {
                    session,
                    status: ProcState::Unknown,
                    reconcile: true,
                },
            );
            if self.changes.receiver_count() != 0 {
                let _ = self.changes.send(self.kernel.proc(instance)?.clone());
            }
            return Ok(());
        }
        self.transition(instance, ProcState::Unknown, now_ms).await
    }
}

impl LockedState<'_> {
    pub(super) async fn refresh_index(&mut self) -> Result<()> {
        let Some((instance, after)) = self.index.next_stream() else {
            return Ok(());
        };
        let Ok(record) = self.kernel.proc(instance) else {
            self.index.remove(instance);
            return Ok(());
        };
        let record = record.clone();
        let store = self.store.prepare_session_store(record.session_id)?;
        let page = match self.unlocked(store.entries(&record, after)).await {
            Ok(page) => page,
            Err(DaemonError::Store(
                octoii_storage::StoreError::Unauthorized
                | octoii_storage::StoreError::VolumeTombstoned,
            )) => {
                self.index.remove(instance);
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        if self
            .kernel
            .proc(instance)
            .is_ok_and(|current| current.session_id == record.session_id)
        {
            self.index.apply(instance, page);
        }
        Ok(())
    }
}

impl State {
    pub(super) async fn search_entries(
        &self,
        principal: &CallerPrincipal,
        query: &str,
        now_ms: u64,
    ) -> Result<SyscallReply> {
        self.kernel
            .authorize(principal, Operation::ListProcesses, now_ms)?;
        let query = EntryIndex::query(query)
            .ok_or_else(|| GateError::InvalidRequest("invalid entry search text".into()))?;
        let records = self.kernel.processes().filter(|record| {
            self.kernel
                .authorize(principal, Operation::ReadProc(record.instance()), now_ms)
                .is_ok()
        });
        let mut hits = Vec::new();
        let mut readable = BTreeMap::new();
        for entry in self.index.matches(records, &query) {
            let granted = match readable.get(&entry.session) {
                Some(granted) => *granted,
                None => {
                    let granted = self.store.can_read_session(entry.session).await;
                    readable.insert(entry.session, granted);
                    granted
                }
            };
            if granted {
                hits.push(entry);
                if hits.len() == 50 {
                    break;
                }
            }
        }
        Ok(SyscallReply::EntryMatches(hits))
    }

    pub(super) async fn recover(&mut self, now_ms: u64) -> Result<()> {
        self.recover_workspace_relocation(now_ms)?;
        let records: Vec<_> = self.kernel.processes().cloned().collect();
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
            if let Some(binding) = self.store.load_binding(instance.proc_id)? {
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
                let old = self.kernel.snapshot();
                let mut next = Kernel::rehydrate(old.clone())?;
                next.complete_start(instance, DriverAdmission::native_pty(), now_ms)?;
                self.publish(&old, next).await?;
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
        self.terms.insert(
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
