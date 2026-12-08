//! Staged local process and Worktree launch.
use super::*;
use octoii_core::{ContextMode, ProcIsolation, ProviderBinding};

impl ExecContext {
    pub(crate) async fn spawn(
        &mut self,
        principal: &CallerPrincipal,
        entry: Start,
        spec: SpawnRequest,
        socket: &Path,
        now_ms: u64,
    ) -> Result<SyscallReply> {
        let now_ms = now_ms.max(self.clock.now_ms());
        let sync_snapshots = matches!(entry, Start::SpawnWithPtySnapshots(_));
        let declaration = match &entry {
            Start::DeclaredSchedule { binding, .. } => Some(binding.clone()),
            _ => None,
        };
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
        let store = self.store.clone();
        let preferences = store.preferences().await?;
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
        let profile = self.profile_root.clone();
        let checkout = workspace.clone();
        let human = principal.is_human();
        let mut spec = spec;
        spec.budget.get_or_insert(preferences.default_proc_budget);
        let mut spec = tokio::task::spawn_blocking(move || {
            if crate::platform::workspace::workspace_identity(&checkout.root).map_err(host_error)?
                != checkout.identity
            {
                return Err(GateError::StaleWorkspace.into());
            }
            super::profiles::resolve(&profile, &checkout, human, spec)
        })
        .await
        .map_err(host_error)??;
        self.ensure_workspace_writer(workspace.id)?;
        if self.kernel.workspace(workspace.id).as_ref() != Some(&workspace) {
            return Err(GateError::StaleWorkspace.into());
        }
        if sync_snapshots && !matches!(spec.driver, DriverKind::Pty { .. }) {
            return Err(GateError::Unauthorized.into());
        }
        let (model, source) = match &entry {
            Start::Orchestration {
                driver,
                model,
                source,
                brief,
                ..
            } => {
                if !drivers::supports(&spec.driver) {
                    return Err(GateError::Unsupported(
                        "task briefs require a structured Agent driver".into(),
                    )
                    .into());
                }
                let ExecutorEntrance::Spawn(session) = entrance else {
                    return Err(GateError::InvalidTransition.into());
                };
                self.authorize_mailbox_artifacts(principal, session, &brief.artifacts)
                    .await?;
                if driver.as_ref().is_some_and(|driver| *driver != spec.driver) {
                    return Err(GateError::InvalidRequest(
                        "the selected profile uses a different driver".into(),
                    )
                    .into());
                }
                if model.is_some() && spec.driver != DriverKind::Builtin {
                    return Err(
                        GateError::Unsupported("model selection for this driver".into()).into(),
                    );
                }
                (model.clone(), *source)
            }
            _ => (None, None),
        };
        self.ensure_policy_workspace(&workspace).await?;
        self.workspace_policy(&workspace)?.cap_budget(&mut spec);
        self.check_spawn_policy(&workspace, principal, &spec, None)?;
        let caller_isolation = principal
            .proc_claims()
            .map(|claims| self.kernel.proc(claims.instance).map(|proc| proc.isolation))
            .transpose()?;
        let sandbox_command = delegated_worktree_command(caller_isolation.as_ref(), &spec)?
            || (declaration.is_some() && spec.kind == ProcKind::Command);
        let launch = if drivers::supports(&spec.driver) {
            let stored_key = if spec.driver == DriverKind::Builtin && self.models.is_none() {
                let model =
                    octoii_runtime::builtin_model_reference(preferences.default_model.clone());
                match octoii_ai::catalogue::split_reference(&model) {
                    Some((provider, _))
                        if octoii_runtime::builtin_provider(provider)
                            .is_some_and(|(_, needs_key, _)| needs_key) =>
                    {
                        store.provider_key(provider).await?
                    }
                    _ => None,
                }
            } else {
                None
            };
            let mut launch = drivers::prepare(
                self.models.as_ref(),
                #[cfg(feature = "harnesses")]
                &self.profile_root,
                principal,
                &spec,
                preferences.default_model,
                stored_key,
            )?;
            if let (Some(model), drivers::Launch::Builtin { role_model, .. }) = (model, &mut launch)
            {
                if role_model.as_ref().is_some_and(|fixed| *fixed != model) {
                    return Err(GateError::InvalidRequest(
                        "the selected profile uses a different model".into(),
                    )
                    .into());
                }
                *role_model = Some(model);
            }
            Some(launch)
        } else {
            None
        };
        let (spec, admission) = if let Some(launch) = &launch {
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
            admission.filesystem_isolated = sandbox_command;
            admission.network_isolated = sandbox_command;
            admission.account_authorized = matches!(spec.account_source, AccountSource::Default);
            (spec, admission)
        };
        if let Start::Fork(destination) = &entry {
            self.ensure_session_writer(destination.source)?;
        }
        let proc_id = match entry {
            Start::DeclaredSchedule { proc_id, .. } => proc_id,
            _ => ProcId(rand::random()),
        };
        let policy = self.workspace_policy(&workspace)?;
        let spawn_turn = principal.proc_claims().and_then(|claims| {
            self.executions
                .driver(claims.instance, |driver| match driver {
                    Some(StructuredProc::Running { dispatch, .. }) => {
                        Some((claims.instance, dispatch.id))
                    }
                    _ => None,
                })
        });
        let ((staged, registered, briefing), mut delta) = self.kernel.stage(|tx| {
            policy.check_children(tx, principal, None)?;
            let (staged, briefing) = match entry {
                Start::Fork(destination) => (
                    tx.begin_fork(principal, destination, spec, admission, proc_id, now_ms)?,
                    None,
                ),
                entry => {
                    let briefing = match entry {
                        Start::Orchestration {
                            brief, accepted, ..
                        } => Some((brief, accepted)),
                        _ => None,
                    };
                    (
                        tx.begin_execution(principal, entrance, spec, admission, proc_id, now_ms)?,
                        briefing,
                    )
                }
            };
            if let Some((parent, turn)) = spawn_turn {
                tx.link_spawn_turn(staged.instance, parent, turn)?;
            }
            let registered = tx
                .workspace(staged.workspace_id)
                .ok_or(GateError::UnknownWorkspace)?;
            if registered.generation != staged.checkout_generation {
                return Err(GateError::StaleWorkspace);
            }
            Ok((staged, registered.clone(), briefing))
        })?;
        if registered != workspace
            || self.kernel.workspace(registered.id).as_ref() != Some(&registered)
        {
            return Err(GateError::StaleWorkspace.into());
        }
        let instance = staged.instance;
        let session = staged.session_id;
        let request = staged.request;
        self.ensure_session_writer(session)?;
        let continuation = if launch.is_some() {
            let (continuation, spend) = self
                .provider_continuation(principal, &request, &registered, source, now_ms)
                .await?;
            if let Some((source, binding)) = spend {
                delta = self
                    .kernel
                    .amend_delta(delta, |tx| tx.set_provider_binding(source, binding))?;
            }
            continuation
        } else {
            if request.context != ContextMode::Fresh {
                return Err(GateError::Unsupported(
                    "continuation requires a structured driver".into(),
                )
                .into());
            }
            drivers::Continuation::default()
        };
        self.kernel.authorize(
            principal,
            Operation::CreateExecutor(entrance),
            self.clock.now_ms(),
        )?;
        self.check_spawn_policy(&registered, principal, &request, None)?;
        if let Some(declaration) = &declaration {
            self.check_declared_start(session, declaration, &registered, &request)
                .await?;
        }
        // Publish the exact starting instance before doing anything that can
        // create checkout state or an OS process.
        if let Err(error) = self.publish(delta).await {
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
        let mut owned_worktree = None;
        let mut orphan = None;
        let mut failure_state = None;
        let result = async {
            if let Some((brief, accepted)) = briefing {
                self.commit_start_brief(principal, session, instance, brief)
                    .await?;
                let _ = accepted.send(self.kernel.proc(instance)?);
            }
            let checkout = if matches!(request.isolation, ProcIsolation::Worktree { .. }) {
                let parent = principal.proc_claims().map(|claims| claims.instance);
                let (checkout, lease, creation) = self
                    .create_owned_worktree(session, instance, parent, &registered)
                    .await?;
                owned_worktree = Some((lease, creation));
                self.check_start(
                    principal,
                    entrance,
                    instance,
                    &registered,
                    &request,
                    declaration.as_ref(),
                )
                .await?;
                let (_, delta) = self.kernel.stage(|tx| {
                    tx.set_cwd_hint(instance, checkout.root.to_string_lossy().into_owned())?;
                    Ok(())
                })?;
                self.publish(delta).await?;
                checkout
            } else {
                registered.clone()
            };
            let context = self.load_agent_context(&request, &checkout).await?;
            let context = if launch.is_some() {
                self.store
                    .freeze_agent_context(session, instance, context)
                    .await?
            } else {
                context
            };
            self.check_start(
                principal,
                entrance,
                instance,
                &registered,
                &request,
                declaration.as_ref(),
            )
            .await?;
            let now_ms = self.clock.now_ms();
            if let Some(launch) = launch {
                let mut request = request;
                if declaration.is_some() {
                    // The schedule submits and tracks its initial turn through
                    // the exact occurrence's durable Mailbox envelope.
                    request.initial_input = None;
                }
                #[cfg(feature = "harnesses")]
                let mcp = if matches!(
                    request.driver,
                    DriverKind::Acp { .. } | DriverKind::Direct { .. }
                ) {
                    let token = ProcToken::from_bytes(rand::random());
                    let claims = self
                        .kernel
                        .proc_claims(instance, now_ms.saturating_add(TOKEN_TTL_MS))?;
                    let program = std::env::current_exe()
                        .map_err(host_error)?
                        .with_file_name(octoii_protocol::release::CLI_EXECUTABLE);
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
                self.executions.insert_driver(
                    instance,
                    drivers::start(
                        launch,
                        request,
                        checkout,
                        admission,
                        continuation,
                        context,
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
            if sandbox_command {
                pty::confine_workspace_command(&mut launch);
            }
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
                make_injection(
                    principal,
                    &record,
                    &request,
                    socket,
                    now_ms,
                    &mut launch,
                    &context.prompt(),
                )?
            };
            let registration = credential
                .as_ref()
                .map(|credential| self.stage_bearer(credential))
                .transpose()?;
            let pty = self.pty.clone();
            let spawned = async move {
                let mut pty = pty.lock().await;
                let spawned = (&mut *pty)
                    .spawn(pty::PtyLaunch {
                        spec: launch,
                        sync_snapshots,
                    })
                    .await?;
                let socket = pty.socket(spawned.manager.holder_generation());
                Ok::<_, pty::PtyLaunchFailure>((spawned, socket))
            }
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
            self.check_start(
                principal,
                entrance,
                instance,
                &registered,
                &request,
                declaration.as_ref(),
            )
            .await?;
            tokio::task::spawn_blocking(move || {
                binding.parser = handle.checkpoint();
                StateStore::write_binding_at(&path, &binding)
            })
            .await
            .map_err(host_error)??;
            self.check_start(
                principal,
                entrance,
                instance,
                &registered,
                &request,
                declaration.as_ref(),
            )
            .await?;
            let now = self.clock.now_ms();
            let (_, delta) = self.kernel.stage(|tx| {
                tx.complete_start(instance, admission, now)?;
                Ok(())
            })?;
            self.publish(delta).await?;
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
            self.executions.insert_terminal(instance, terminal);
            let now_ms = self.clock.now_ms();
            self.track_terminal(instance, events, now_ms);
            orphan = None;
            failure_state = Some(ProcState::Running);
            if let Some((write, mut binding)) = credential_binding {
                let path = self.store.binding_path(instance.proc_id);
                let handle = handle.clone();
                tokio::task::spawn_blocking(move || {
                    let _write = write;
                    binding.parser = handle.checkpoint();
                    StateStore::write_binding_at(&path, &binding)
                })
                .await
                .map_err(host_error)??;
            }
            if let Some(input) = &request.initial_input {
                if let Some(declaration) = &declaration {
                    self.check_declared_start(session, declaration, &registered, &request)
                        .await?;
                }
                let receipt = deliver(&handle, input).await;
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
                Some(handle) => match handle
                    .kill(
                        ControlPrincipal::authorized_by_host(),
                        Duration::from_secs(1),
                    )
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
            if let Some((lease, _)) = &owned_worktree
                && final_state != ProcState::Unknown
            {
                self.abort_owned_worktree(lease).await;
            }
            if let Err(error) = self
                .publish_start_or_stop_outcome(instance, final_state)
                .await
            {
                tracing::debug!(%error, proc = %instance.proc_id, "launch outcome publication deferred");
            }
        }
        result
    }

    async fn check_start(
        &mut self,
        principal: &CallerPrincipal,
        entrance: ExecutorEntrance,
        instance: ProcInstance,
        workspace: &WorkspaceRegistration,
        request: &SpawnRequest,
        declaration: Option<&crate::store::DeclaredSchedule>,
    ) -> Result<()> {
        let root = workspace.root.clone();
        let identity = tokio::task::spawn_blocking(move || {
            crate::platform::workspace::workspace_identity(&root)
        })
        .await
        .map_err(host_error)?
        .map_err(host_error)?;
        if let Some(declaration) = declaration {
            self.check_declared_start(
                self.kernel.proc(instance)?.session_id,
                declaration,
                workspace,
                request,
            )
            .await?;
        }
        let now = self.clock.now_ms();
        self.kernel
            .authorize(principal, Operation::CreateExecutor(entrance), now)?;
        let record = self.kernel.proc(instance)?;
        self.ensure_session_writer(record.session_id)?;
        if self.kernel.is_stopping(instance) || record.state != ProcState::Starting {
            return Err(GateError::Stopping.into());
        }
        if self.kernel.workspace(workspace.id) != Some(workspace.clone())
            || self.kernel.policy(instance)?.checkout_generation != workspace.generation
            || identity != workspace.identity
        {
            return Err(GateError::StaleWorkspace.into());
        }
        self.check_spawn_policy(workspace, principal, request, Some(instance.proc_id))
    }

    async fn check_declared_start(
        &self,
        session: SessionId,
        declaration: &crate::store::DeclaredSchedule,
        workspace: &WorkspaceRegistration,
        request: &SpawnRequest,
    ) -> Result<()> {
        let rules = self.declared_policy(session, declaration).await?;
        let policy = crate::kernel_auth::config_policy::ConfigPolicy::new(rules, None);
        policy.check_access(request.access_mode)?;
        super::policy::check_spawn_tool(&policy, workspace, &request.program, &request.args)
    }
}

impl ExecContext {
    async fn provider_continuation(
        &mut self,
        principal: &CallerPrincipal,
        request: &SpawnRequest,
        destination: &WorkspaceRegistration,
        expected_source: Option<ProcInstance>,
        now_ms: u64,
    ) -> Result<(
        drivers::Continuation,
        Option<(ProcInstance, ProviderBinding)>,
    )> {
        let (from, anchor, include_artifacts) = match &request.context {
            ContextMode::Fresh => return Ok((drivers::Continuation::default(), None)),
            ContextMode::Resume { from } => (from, None, true),
            ContextMode::Fork { from, at_seq } => (from, *at_seq, true),
            ContextMode::Handoff {
                from,
                include_artifacts,
            } => (from, None, *include_artifacts),
        };
        let source = self.resolve(principal, from, Operation::ReadProc, now_ms)?;
        if expected_source.is_some_and(|expected| expected != source) {
            return Err(GateError::StaleInstance.into());
        }
        let store = self.store.clone();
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
            if local_context && let Some(seed) = store.builtin_context_at(&record, anchor).await? {
                self.kernel.authorize(
                    principal,
                    Operation::ReadProc(source),
                    self.clock.now_ms(),
                )?;
                if self.kernel.proc(source)? != record {
                    return Err(GateError::StaleInstance.into());
                }
                return Ok((
                    drivers::Continuation {
                        native: None,
                        handoff: Some(seed),
                    },
                    None,
                ));
            }
        }
        let handoff = store
            .provider_handoff(&record, anchor, include_artifacts)
            .await?;
        self.kernel
            .authorize(principal, Operation::ReadProc(source), self.clock.now_ms())?;
        if self.kernel.proc(source)? != record {
            return Err(GateError::StaleInstance.into());
        }
        let (native, spend) = if matches!(request.context, ContextMode::Resume { .. })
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
            && !self.executions.driver(source, |driver| driver.is_some())
        {
            if let Some(binding) = record
                .provider_binding
                .as_ref()
                .filter(|binding| !binding.tainted)
                && let Some(native) = binding.native_session_id.clone()
            {
                // Spend the source binding before an adapter receives it. A failed
                // native open may still have attached to the provider session.
                (
                    Some(native),
                    Some((
                        source,
                        ProviderBinding {
                            tainted: true,
                            ..binding.clone()
                        },
                    )),
                )
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };
        if native.is_none() && handoff.is_none() {
            return Err(GateError::Unsupported(
                "the source has no clean context for handoff".into(),
            )
            .into());
        }
        Ok((drivers::Continuation { native, handoff }, spend))
    }
}

fn delegated_worktree_command(
    caller: Option<&ProcIsolation>,
    request: &SpawnRequest,
) -> Result<bool> {
    let Some(caller) = caller else {
        return Ok(false);
    };
    if request.isolation == ProcIsolation::Shared {
        if matches!(caller, ProcIsolation::Worktree { .. }) {
            return Err(GateError::Unsupported(
                "a Proc in a Worktree must spawn into an isolated checkout".into(),
            )
            .into());
        }
        return Ok(false);
    }
    match (&request.driver, request.kind) {
        (DriverKind::Builtin, ProcKind::Agent) => Ok(false),
        (DriverKind::Pty { agent: None }, ProcKind::Command) => Ok(true),
        _ => Err(GateError::Unsupported(
            "delegated Worktree driver has no checkout confinement".into(),
        )
        .into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delegated_worktree_cannot_target_the_source_or_launch_an_unconfined_driver() {
        let isolated = ProcIsolation::Worktree { base_ref: None };
        let mut request = SpawnRequest::default();
        assert!(matches!(
            delegated_worktree_command(Some(&isolated), &request),
            Err(DaemonError::Gate(GateError::Unsupported(_)))
        ));
        assert!(!delegated_worktree_command(Some(&ProcIsolation::Shared), &request).unwrap());

        request.isolation = isolated.clone();
        assert!(delegated_worktree_command(Some(&isolated), &request).unwrap());
        assert!(!delegated_worktree_command(None, &request).unwrap());

        request.kind = ProcKind::Agent;
        request.driver = DriverKind::Pty {
            agent: Some("external".into()),
        };
        assert!(matches!(
            delegated_worktree_command(Some(&isolated), &request),
            Err(DaemonError::Gate(GateError::Unsupported(_)))
        ));

        request.driver = DriverKind::Builtin;
        assert!(!delegated_worktree_command(Some(&isolated), &request).unwrap());
    }
}
