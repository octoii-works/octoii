use super::*;

impl KernelTransaction<'_> {
    pub fn relocate_workspace(
        &mut self,
        principal: &CallerPrincipal,
        current: &WorkspaceRegistration,
        destination: WorkspaceRegistration,
        now_ms: u64,
    ) -> Result<(), GateError> {
        self.authorize(principal, Operation::RegisterWorkspace, now_ms)?;
        self.fence_workspace_relocation(current, &destination)?;
        self.put_workspace(destination.id, Some(destination))
    }

    /// Updates trusted provider evidence for this exact process instance.
    pub fn set_provider_binding(
        &mut self,
        instance: ProcInstance,
        binding: crate::ProviderBinding,
    ) -> Result<(), GateError> {
        let record = self.proc(instance)?;
        if !valid_provider_binding(&record.driver, &binding) {
            return Err(GateError::InvalidRequest("invalid provider binding".into()));
        }
        let mut row = self
            .proc_row(instance.proc_id)
            .ok_or(GateError::UnknownProc)?;
        row.record.provider_binding = Some(binding);
        self.put_proc(instance.proc_id, Some(row))
    }

    pub fn register_workspace(
        &mut self,
        principal: &CallerPrincipal,
        registration: WorkspaceRegistration,
    ) -> Result<(), GateError> {
        self.authorize(principal, Operation::RegisterWorkspace, 0)?;
        if !valid_workspace(&registration) {
            return Err(GateError::StaleWorkspace);
        }
        if self.indices.workspace_conflicts(&registration) {
            return Err(GateError::AlreadyExists);
        }
        match self.workspace(registration.id) {
            Some(previous) if previous == &registration => return Ok(()),
            Some(previous) => {
                if previous.generation.checked_add(1) != Some(registration.generation)
                    || self
                        .indices
                        .active_workspaces
                        .contains_key(&registration.id)
                {
                    return Err(GateError::StaleWorkspace);
                }
            }
            None if registration.generation != 1 => return Err(GateError::StaleWorkspace),
            None => {}
        }
        self.put_workspace(registration.id, Some(registration))
    }

    pub fn create_session(
        &mut self,
        principal: &CallerPrincipal,
        session: SessionRecord,
        now_ms: u64,
    ) -> Result<(), GateError> {
        self.authorize(
            principal,
            Operation::CreateExecutor(ExecutorEntrance::CreateSession(session.workspace)),
            now_ms,
        )?;
        self.insert_session(session)
    }

    pub fn begin_spawn(
        &mut self,
        principal: &CallerPrincipal,
        session: SessionId,
        request: SpawnRequest,
        admission: DriverAdmission,
        proc_id: ProcId,
        now_ms: u64,
    ) -> Result<ProcSpawnSpec, GateError> {
        let entrance = ExecutorEntrance::Spawn(session);
        self.begin_execution(principal, entrance, request, admission, proc_id, now_ms)
    }

    pub fn begin_execution(
        &mut self,
        principal: &CallerPrincipal,
        entrance: ExecutorEntrance,
        request: SpawnRequest,
        admission: DriverAdmission,
        proc_id: ProcId,
        now_ms: u64,
    ) -> Result<ProcSpawnSpec, GateError> {
        Gate::executor(self, principal, entrance, now_ms)?;
        if !principal.is_human() && !request.granted_caps.is_empty() {
            return Err(GateError::Unauthorized);
        }
        let session = match entrance {
            ExecutorEntrance::Spawn(session) | ExecutorEntrance::IndependentSchedule(session) => {
                session
            }
            ExecutorEntrance::Handoff(target) => self.proc(target)?.session_id,
            _ => {
                return Err(GateError::InvalidRequest(
                    "executor entry requires an existing destination session".into(),
                ));
            }
        };
        let pending = self.build_spawn(
            SessionAddr::new(self.host, session),
            principal.proc_claims(),
            request,
            admission,
            proc_id,
            now_ms,
        )?;
        self.insert_spawn(pending)
    }

    pub fn begin_fork(
        &mut self,
        principal: &CallerPrincipal,
        destination: ForkDestination,
        request: SpawnRequest,
        admission: DriverAdmission,
        proc_id: ProcId,
        now_ms: u64,
    ) -> Result<ProcSpawnSpec, GateError> {
        let ForkDestination { source, session } = destination;
        Gate::executor(self, principal, ExecutorEntrance::Fork(source), now_ms)?;
        if !principal.is_human() && !request.granted_caps.is_empty() {
            return Err(GateError::Unauthorized);
        }
        let source = self.session(source).ok_or(GateError::UnknownSession)?;
        if source.workspace != session.workspace {
            return Err(GateError::Unauthorized);
        }
        let id = session.id;
        self.insert_session(session)?;
        match self.build_spawn(
            SessionAddr::new(self.host, id),
            principal.proc_claims(),
            request,
            admission,
            proc_id,
            now_ms,
        ) {
            Ok(pending) => self.insert_spawn(pending),
            Err(error) => {
                self.put_session(id, None);
                Err(error)
            }
        }
    }

    pub fn begin_remote_command(
        &mut self,
        principal: &CallerPrincipal,
        session: SessionId,
        executor: HostId,
        request: SpawnRequest,
        proc_id: ProcId,
        now_ms: u64,
    ) -> Result<ProcSpawnSpec, GateError> {
        if !principal.is_human()
            || executor == self.host
            || executor.0 == [0; 32]
            || request.kind != ProcKind::Command
            || !request.driver.is_remote()
            || request.access_mode != super::AccessMode::Full
        {
            return Err(GateError::Unauthorized);
        }
        Gate::executor(self, principal, ExecutorEntrance::Spawn(session), now_ms)?;
        let pending = self.build_spawn(
            SessionAddr::new(executor, session),
            None,
            request,
            DriverAdmission::remote_command(),
            proc_id,
            now_ms,
        )?;
        self.insert_spawn(pending)
    }

    pub fn complete_start(
        &mut self,
        instance: ProcInstance,
        admission: DriverAdmission,
        now_ms: u64,
    ) -> Result<(), GateError> {
        let record = self.proc(instance)?;
        if !matches!(
            record.state,
            ProcState::Starting | ProcState::Unknown | ProcState::Idle
        ) || self.is_stopping(instance)
        {
            return Err(GateError::InvalidTransition);
        }
        self.verify_driver(instance, admission)?;
        self.write_state(instance, ProcState::Running, now_ms)?;
        Ok(())
    }

    /// Reverify the effective driver before an already-started instance receives
    /// input after a reconfiguration. The old evidence is retained on rejection.
    pub fn reverify_driver(
        &mut self,
        principal: &CallerPrincipal,
        instance: ProcInstance,
        admission: DriverAdmission,
        now_ms: u64,
    ) -> Result<(), GateError> {
        self.authorize(principal, Operation::ConfigureProc(instance), now_ms)?;
        self.verify_driver(instance, admission)
    }

    /// Reattach driver evidence for a parked instance without admitting input.
    pub fn reattach_waiting_driver(
        &mut self,
        instance: ProcInstance,
        admission: DriverAdmission,
    ) -> Result<(), GateError> {
        if !matches!(self.proc(instance)?.state, ProcState::Waiting { .. })
            || self.is_stopping(instance)
        {
            return Err(GateError::InvalidTransition);
        }
        self.verify_driver(instance, admission)
    }

    /// Stages a mode change without replacing the authenticated driver or its admission.
    pub fn configure_builtin(
        &mut self,
        principal: &CallerPrincipal,
        instance: ProcInstance,
        work_mode: WorkMode,
        access_mode: AccessMode,
        now_ms: u64,
    ) -> Result<(), GateError> {
        self.authorize(principal, Operation::ConfigureProc(instance), now_ms)?;
        if !principal.is_human() {
            return Err(GateError::Unauthorized);
        }
        let record = self.proc(instance)?;
        if record.host != self.host
            || record.kind != ProcKind::Agent
            || record.driver != DriverKind::Builtin
        {
            return Err(GateError::Unsupported(
                "only a local Builtin driver can change Run Mode".into(),
            ));
        }
        if record.state != ProcState::Idle {
            return Err(GateError::InvalidTransition);
        }
        work_mode.validate_builtin_access(access_mode)?;
        let mut row = self
            .proc_row(instance.proc_id)
            .ok_or(GateError::UnknownProc)?;
        row.record.work_mode = work_mode;
        row.record.access_mode = access_mode;
        row.policy.operator_configured = true;
        self.put_proc(instance.proc_id, Some(row))
    }

    pub fn set_cwd_hint(
        &mut self,
        instance: ProcInstance,
        cwd_hint: String,
    ) -> Result<(), GateError> {
        self.proc(instance)?;
        let mut row = self
            .proc_row(instance.proc_id)
            .ok_or(GateError::UnknownProc)?;
        row.record.cwd_hint = cwd_hint;
        self.put_proc(instance.proc_id, Some(row))
    }

    pub fn link_spawn_turn(
        &mut self,
        child: ProcInstance,
        parent: ProcInstance,
        dispatch: crate::DispatchId,
    ) -> Result<(), GateError> {
        let record = self.proc(child)?;
        if record.spawned_by != Some(parent.proc_id)
            || record.state != ProcState::Starting
            || self.proc(parent)?.state != ProcState::Running
            || dispatch.0 == [0; 16]
        {
            return Err(GateError::InvalidTransition);
        }
        let mut row = self.proc_row(child.proc_id).ok_or(GateError::UnknownProc)?;
        if row.policy.spawn_turn.is_some() {
            return Err(GateError::AlreadyExists);
        }
        row.policy.spawn_turn = Some(dispatch);
        self.put_proc(child.proc_id, Some(row))
    }

    pub fn record_settled_turn(
        &mut self,
        instance: ProcInstance,
        settled: super::SettledTurn,
    ) -> Result<(), GateError> {
        if self.proc(instance)?.state != ProcState::Running || self.is_stopping(instance) {
            return Err(GateError::InvalidTransition);
        }
        let mut row = self
            .proc_row(instance.proc_id)
            .ok_or(GateError::UnknownProc)?;
        row.policy.settled_turn = Some(settled);
        self.put_proc(instance.proc_id, Some(row))
    }

    pub fn transition(
        &mut self,
        instance: ProcInstance,
        state: ProcState,
        now_ms: u64,
    ) -> Result<(), GateError> {
        let record = self.proc(instance)?;
        if record.state == state {
            return Ok(());
        }
        if record.state.is_terminal()
            || matches!(state, ProcState::Starting)
            || matches!(state, ProcState::Waiting { .. })
            || matches!(record.state, ProcState::Waiting { .. })
                && state.requires_verified_admission()
            || matches!(record.state, ProcState::Starting | ProcState::Unknown)
                && state.requires_verified_admission()
        {
            return Err(GateError::InvalidTransition);
        }
        self.write_state(instance, state, now_ms)
    }

    pub fn park_waiting(
        &mut self,
        instance: ProcInstance,
        pending_children: std::collections::BTreeSet<ProcId>,
        now_ms: u64,
    ) -> Result<(), GateError> {
        let record = self.proc(instance)?;
        if record.kind != ProcKind::Agent
            || !matches!(record.state, ProcState::Idle | ProcState::Running)
            || self.is_stopping(instance)
            || pending_children.iter().any(|child| {
                self.procs.records.get(child).is_none_or(|row| {
                    row.spawned_by != Some(instance.proc_id) || row.state.is_terminal()
                })
            })
        {
            return Err(GateError::InvalidTransition);
        }
        self.write_state(instance, ProcState::Waiting { pending_children }, now_ms)
    }

    pub fn wake_waiting(&mut self, instance: ProcInstance, now_ms: u64) -> Result<(), GateError> {
        let record = self.proc(instance)?;
        if self.is_stopping(instance) || !matches!(record.state, ProcState::Waiting { .. }) {
            return Err(GateError::InvalidTransition);
        }
        self.write_state(instance, ProcState::Idle, now_ms)
    }

    /// Charge a turn and its exact cost to every ancestor before updating any row.
    pub fn charge_turn(
        &mut self,
        instance: ProcInstance,
        cost_micros: u64,
    ) -> Result<(), GateError> {
        let record = self.proc(instance)?;
        if record.kind != ProcKind::Agent
            || self.is_stopping(instance)
            || !matches!(
                record.state,
                ProcState::Idle
                    | ProcState::Running
                    | ProcState::Waiting { .. }
                    | ProcState::Blocked { .. }
            )
        {
            return Err(GateError::InvalidTransition);
        }
        let mut charges = Vec::new();
        for ancestor in self.ancestry(Some(instance.proc_id)) {
            let usage = self.policy(ancestor.instance())?.usage;
            let budget = &ancestor.budget;
            if usage.turns >= budget.max_turns {
                return Err(GateError::TurnBudgetExceeded {
                    used: usage.turns,
                    limit: budget.max_turns,
                });
            }
            let limit = budget.max_cost_micros.unwrap_or(u64::MAX);
            let cost = usage
                .cost_micros
                .checked_add(cost_micros)
                .filter(|&cost| cost <= limit)
                .ok_or(GateError::CostBudgetExceeded {
                    spent: usage.cost_micros,
                    limit,
                })?;
            charges.push((
                ancestor.id,
                super::ProcUsage {
                    turns: usage.turns + 1,
                    cost_micros: cost,
                },
            ));
        }
        for (id, usage) in charges {
            let mut row = self.proc_row(id).ok_or(GateError::UnknownProc)?;
            row.policy.usage = usage;
            self.put_proc(id, Some(row))?;
        }
        Ok(())
    }

    pub fn begin_stop(
        &mut self,
        principal: &CallerPrincipal,
        instance: ProcInstance,
        cascade: Cascade,
        now_ms: u64,
    ) -> Result<Vec<ProcInstance>, GateError> {
        let plan = Gate::assert_stoppable(self, principal, instance, cascade, now_ms)?;
        for target in &plan {
            let mut row = self
                .proc_row(target.proc_id)
                .ok_or(GateError::UnknownProc)?;
            row.stopping = true;
            self.put_proc(target.proc_id, Some(row))?;
        }
        Ok(plan)
    }

    fn insert_session(&mut self, session: SessionRecord) -> Result<(), GateError> {
        if self.session(session.id).is_some() {
            return Err(GateError::AlreadyExists);
        }
        if session.title.trim().is_empty() {
            return Err(GateError::InvalidRequest("session title is empty".into()));
        }
        self.put_session(session.id, Some(session));
        Ok(())
    }

    fn insert_spawn(&mut self, spawn: PendingSpawn) -> Result<ProcSpawnSpec, GateError> {
        let instance = spawn.record.instance();
        let row = ProcStateRow {
            record: spawn.record,
            policy: ProcPolicy {
                instance,
                checkout_generation: spawn.spec.checkout_generation,
                requirements: spawn.spec.request.requirements,
                granted_caps: spawn.spec.request.granted_caps.clone(),
                verified_caps: None,
                usage: Default::default(),
                spawn_turn: None,
                settled_turn: None,
                operator_configured: false,
            },
            stopping: false,
        };
        self.put_proc(instance.proc_id, Some(row))?;
        self.kernel.next_display = spawn.next_display;
        Ok(spawn.spec)
    }

    fn verify_driver(
        &mut self,
        instance: ProcInstance,
        admission: DriverAdmission,
    ) -> Result<(), GateError> {
        self.check_workspace(instance)?;
        let mut row = self
            .proc_row(instance.proc_id)
            .ok_or(GateError::UnknownProc)?;
        admission.verify(row.policy.requirements)?;
        row.policy.verified_caps = Some(admission.caps);
        self.put_proc(instance.proc_id, Some(row))
    }

    fn write_state(
        &mut self,
        instance: ProcInstance,
        state: ProcState,
        now_ms: u64,
    ) -> Result<(), GateError> {
        let mut row = self
            .proc_row(instance.proc_id)
            .ok_or(GateError::UnknownProc)?;
        if state.is_terminal() {
            row.record.exited_ms = Some(now_ms.max(row.record.created_ms));
            row.stopping = false;
        }
        if !state.requires_verified_admission() {
            row.policy.verified_caps = None;
        }
        row.record.state = state;
        self.put_proc(instance.proc_id, Some(row))
    }
}
