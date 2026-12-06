use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::{
    AccessMode, CallerPrincipal, Capability, Cascade, DriverAdmission, DriverCaps, DriverKind,
    DriverRequirements, ExecutorEntrance, Gate, GateError, HostId, Operation, ProcBudget,
    ProcClaims, ProcHost, ProcId, ProcInstance, ProcIsolation, ProcKind, ProcRecord, ProcRef,
    ProcSpawnSpec, ProcState, SessionAddr, SessionId, SessionRecord, SpawnRequest, WorkMode,
    WorkspaceId, WorkspaceRegistration,
};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProcPolicy {
    pub instance: ProcInstance,
    pub checkout_generation: u64,
    pub requirements: DriverRequirements,
    /// Durable ceiling for capabilities issued to this process by its host.
    pub granted_caps: BTreeSet<Capability>,
    /// Evidence is cleared when a transition needs another verified driver admission.
    pub verified_caps: Option<DriverCaps>,
}

/// A host can persist these canonical logical records and policy metadata separately
/// from its credential verifiers, local process identities and VT checkpoints.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct KernelSnapshot {
    pub host: HostId,
    pub next_display: u64,
    pub workspaces: Vec<WorkspaceRegistration>,
    pub sessions: Vec<SessionRecord>,
    pub processes: Vec<ProcRecord>,
    pub policies: Vec<ProcPolicy>,
    pub stopping: Vec<ProcInstance>,
}

#[derive(Clone, Debug, Default)]
pub struct ProcTable {
    records: BTreeMap<ProcId, ProcRecord>,
    policies: BTreeMap<ProcId, ProcPolicy>,
    stopping: BTreeSet<ProcInstance>,
}

#[derive(Clone, Debug)]
pub struct Kernel {
    host: HostId,
    next_display: u64,
    workspaces: BTreeMap<WorkspaceId, WorkspaceRegistration>,
    sessions: BTreeMap<SessionId, SessionRecord>,
    procs: ProcTable,
}

impl Kernel {
    pub fn new(host: HostId) -> Self {
        Self {
            host,
            next_display: 1,
            workspaces: BTreeMap::new(),
            sessions: BTreeMap::new(),
            procs: ProcTable::default(),
        }
    }

    pub fn snapshot(&self) -> KernelSnapshot {
        KernelSnapshot {
            host: self.host,
            next_display: self.next_display,
            workspaces: self.workspaces().cloned().collect(),
            sessions: self.sessions().cloned().collect(),
            processes: self.processes().cloned().collect(),
            policies: self.procs.policies.values().cloned().collect(),
            stopping: self.procs.stopping.iter().copied().collect(),
        }
    }

    pub fn rehydrate(snapshot: KernelSnapshot) -> Result<Self, GateError> {
        let mut kernel = Self::new(snapshot.host);
        kernel.next_display = snapshot.next_display;
        kernel.workspaces = keyed(snapshot.workspaces, |row| row.id)?;
        kernel.sessions = keyed(snapshot.sessions, |row| row.id)?;
        kernel.procs.records = keyed(snapshot.processes, |row| row.id)?;
        kernel.procs.policies = keyed(snapshot.policies, |row| row.instance.proc_id)?;
        for instance in snapshot.stopping {
            if !kernel.procs.stopping.insert(instance) {
                return Err(invalid_snapshot("duplicate stop fence"));
            }
        }
        crate::verify::StateVerifier::kernel(&kernel)?;
        Ok(kernel)
    }

    pub fn host(&self) -> HostId {
        self.host
    }

    pub fn workspaces(&self) -> impl Iterator<Item = &WorkspaceRegistration> {
        self.workspaces.values()
    }

    pub fn fence_workspace_relocation(
        &self,
        current: &WorkspaceRegistration,
        destination: &WorkspaceRegistration,
    ) -> Result<(), GateError> {
        if self.workspace(current.id) != Some(current)
            || destination.id != current.id
            || current.generation.checked_add(1) != Some(destination.generation)
        {
            return Err(GateError::StaleWorkspace);
        }
        if !valid_workspace(destination)
            || self.workspaces().any(|row| {
                row.id != current.id
                    && (row.root == destination.root || row.identity == destination.identity)
            })
        {
            return Err(GateError::AlreadyExists);
        }
        if self.processes().any(|proc| {
            !proc.state.is_terminal()
                && self
                    .session(proc.session_id)
                    .is_some_and(|session| session.workspace == current.id)
        }) {
            return Err(GateError::InvalidRequest(
                "settle active Procs before relocating their Workspace".into(),
            ));
        }
        Ok(())
    }

    pub fn relocate_workspace(
        &mut self,
        principal: &CallerPrincipal,
        current: &WorkspaceRegistration,
        destination: WorkspaceRegistration,
        now_ms: u64,
    ) -> Result<(), GateError> {
        self.authorize(principal, Operation::RegisterWorkspace, now_ms)?;
        self.fence_workspace_relocation(current, &destination)?;
        self.workspaces.insert(destination.id, destination);
        self.verify_transition();
        Ok(())
    }

    pub fn sessions(&self) -> impl Iterator<Item = &SessionRecord> {
        self.sessions.values()
    }

    pub fn processes(&self) -> impl Iterator<Item = &ProcRecord> {
        self.procs.records.values()
    }

    pub fn workspace(&self, id: WorkspaceId) -> Option<&WorkspaceRegistration> {
        self.workspaces.get(&id)
    }

    pub fn session(&self, id: SessionId) -> Option<&SessionRecord> {
        self.sessions.get(&id)
    }

    pub fn proc(&self, instance: ProcInstance) -> Result<&ProcRecord, GateError> {
        let record = self
            .procs
            .records
            .get(&instance.proc_id)
            .ok_or(GateError::UnknownProc)?;
        if record.instance() != instance {
            return Err(GateError::StaleInstance);
        }
        Ok(record)
    }

    /// Updates trusted provider evidence for this exact process instance.
    pub fn set_provider_binding(
        &mut self,
        instance: ProcInstance,
        binding: super::ProviderBinding,
    ) -> Result<(), GateError> {
        let record = self.proc(instance)?;
        if !valid_provider_binding(&record.driver, &binding) {
            return Err(GateError::InvalidRequest("invalid provider binding".into()));
        }
        self.procs
            .records
            .get_mut(&instance.proc_id)
            .ok_or(GateError::UnknownProc)?
            .provider_binding = Some(binding);
        self.verify_transition();
        Ok(())
    }

    pub fn policy(&self, instance: ProcInstance) -> Result<&ProcPolicy, GateError> {
        self.proc(instance)?;
        self.procs
            .policies
            .get(&instance.proc_id)
            .ok_or_else(|| invalid_snapshot("missing process admission"))
    }

    pub fn proc_claims(
        &self,
        instance: ProcInstance,
        expires_ms: u64,
    ) -> Result<ProcClaims, GateError> {
        let record = self.proc(instance)?;
        let mut claims = ProcClaims::pty(instance, record.session_id, expires_ms);
        claims.attenuate(record, self.policy(instance)?.granted_caps.iter().copied());
        Ok(claims)
    }

    pub fn resolve(&self, target: &ProcRef) -> Result<&ProcRecord, GateError> {
        let host = match target.host {
            None => self.host,
            Some(ProcHost::Id(host)) => host,
            Some(ProcHost::Name(_)) => return Err(GateError::UnknownHost),
        };
        self.resolve_at(host, &target.handle)
    }

    pub fn resolve_at(&self, host: HostId, handle: &str) -> Result<&ProcRecord, GateError> {
        self.resolve_at_in_session(host, handle, None)
    }

    pub fn resolve_at_in_session(
        &self,
        host: HostId,
        handle: &str,
        session: Option<SessionId>,
    ) -> Result<&ProcRecord, GateError> {
        let visible = |row: &ProcRecord| {
            row.host == host && session.is_none_or(|session| row.session_id == session)
        };
        if let Ok(id) = handle.parse() {
            return self
                .procs
                .records
                .get(&id)
                .filter(|row| visible(row))
                .ok_or(GateError::UnknownProc);
        }
        let mut matches = self.processes().filter(|row| {
            visible(row) && (row.display_ref == handle || row.name.as_deref() == Some(handle))
        });
        let record = matches.next().ok_or(GateError::UnknownProc)?;
        if matches.next().is_some() {
            return Err(GateError::AmbiguousProc);
        }
        Ok(record)
    }

    pub(crate) fn is_descendant(&self, candidate: ProcId, ancestor: ProcId) -> bool {
        let parent = self
            .procs
            .records
            .get(&candidate)
            .and_then(|row| row.spawned_by);
        self.ancestry(parent).any(|row| row.id == ancestor)
    }

    pub(crate) fn ancestry(&self, mut id: Option<ProcId>) -> impl Iterator<Item = &ProcRecord> {
        std::iter::from_fn(move || {
            let row = self.procs.records.get(&id?)?;
            id = row.spawned_by;
            Some(row)
        })
        .take(usize::from(ProcBudget::DEPTH_LIMIT) + 1)
    }

    pub fn is_stopping(&self, instance: ProcInstance) -> bool {
        self.procs.stopping.contains(&instance)
    }

    pub fn authorize(
        &self,
        principal: &CallerPrincipal,
        operation: Operation,
        now_ms: u64,
    ) -> Result<(), GateError> {
        Gate::authorize(self, principal, operation, now_ms)?;
        match operation {
            Operation::SendProc(instance)
            | Operation::ControlProc(instance)
            | Operation::ConfigureProc(instance)
            | Operation::Wake(instance) => self.require_effect_target(instance),
            _ => Ok(()),
        }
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
        if self.workspaces().any(|row| {
            row.id != registration.id
                && (row.root == registration.root || row.identity == registration.identity)
        }) {
            return Err(GateError::AlreadyExists);
        }
        match self.workspace(registration.id) {
            Some(previous) if previous == &registration => return Ok(()),
            Some(previous) => {
                if previous.generation.checked_add(1) != Some(registration.generation)
                    || self.processes().any(|row| {
                        !row.state.is_terminal()
                            && self
                                .session(row.session_id)
                                .is_some_and(|session| session.workspace == registration.id)
                    })
                {
                    return Err(GateError::StaleWorkspace);
                }
            }
            None if registration.generation != 1 => return Err(GateError::StaleWorkspace),
            None => {}
        }
        self.workspaces.insert(registration.id, registration);
        self.verify_transition();
        Ok(())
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
        self.insert_session(session)?;
        self.verify_transition();
        Ok(())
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
        Ok(self.insert_spawn(pending))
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
            Ok(pending) => Ok(self.insert_spawn(pending)),
            Err(error) => {
                self.sessions.remove(&id);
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
        Ok(self.insert_spawn(pending))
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
        self.verify_driver(instance, admission)?;
        self.verify_transition();
        Ok(())
    }

    /// Stages a mode change without replacing the authenticated driver or its admission.
    pub fn configure_builtin(
        &self,
        principal: &CallerPrincipal,
        instance: ProcInstance,
        work_mode: WorkMode,
        access_mode: AccessMode,
        now_ms: u64,
    ) -> Result<Self, GateError> {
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
        let mut next = self.clone();
        let updated = next
            .procs
            .records
            .get_mut(&instance.proc_id)
            .ok_or(GateError::UnknownProc)?;
        updated.work_mode = work_mode;
        updated.access_mode = access_mode;
        crate::verify::StateVerifier::kernel(&next)?;
        Ok(next)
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
            || matches!(record.state, ProcState::Starting | ProcState::Unknown)
                && state.accepts_input()
        {
            return Err(GateError::InvalidTransition);
        }
        self.write_state(instance, state, now_ms)
    }

    pub fn begin_stop(
        &mut self,
        principal: &CallerPrincipal,
        instance: ProcInstance,
        cascade: Cascade,
        now_ms: u64,
    ) -> Result<Vec<ProcInstance>, GateError> {
        self.authorize(principal, Operation::KillProc(instance), now_ms)?;
        let target = self.proc(instance)?;
        let mut plan = Vec::new();
        if !target.state.is_terminal() {
            plan.push(instance);
        }
        if cascade == Cascade::All {
            let mut descendants: Vec<_> = self
                .processes()
                .filter(|row| !row.state.is_terminal() && self.is_descendant(row.id, target.id))
                .collect();
            descendants.sort_by_key(|row| (row.depth(), row.id));
            for row in descendants {
                self.authorize(principal, Operation::KillProc(row.instance()), now_ms)?;
                plan.push(row.instance());
            }
        }
        self.procs.stopping.extend(plan.iter().copied());
        self.verify_transition();
        Ok(plan)
    }

    fn require_effect_target(&self, instance: ProcInstance) -> Result<(), GateError> {
        let record = self.proc(instance)?;
        if self.is_stopping(instance) {
            return Err(GateError::Stopping);
        }
        if !record.state.accepts_input() || self.policy(instance)?.verified_caps.is_none() {
            return Err(GateError::InvalidTransition);
        }
        self.check_workspace(instance)
    }

    fn check_workspace(&self, instance: ProcInstance) -> Result<(), GateError> {
        let record = self.proc(instance)?;
        let generation = self.policy(instance)?.checkout_generation;
        if self
            .session(record.session_id)
            .and_then(|session| self.workspace(session.workspace))
            .is_none_or(|current| current.generation != generation)
        {
            return Err(GateError::StaleWorkspace);
        }
        Ok(())
    }

    fn insert_session(&mut self, session: SessionRecord) -> Result<(), GateError> {
        if self.session(session.id).is_some() {
            return Err(GateError::AlreadyExists);
        }
        if session.title.trim().is_empty() {
            return Err(GateError::InvalidRequest("session title is empty".into()));
        }
        self.sessions.insert(session.id, session);
        Ok(())
    }

    fn build_spawn(
        &self,
        destination: SessionAddr,
        claims: Option<&ProcClaims>,
        mut request: SpawnRequest,
        admission: DriverAdmission,
        id: ProcId,
        now_ms: u64,
    ) -> Result<PendingSpawn, GateError> {
        let SessionAddr {
            host,
            session: session_id,
        } = destination;
        admission.verify(request.requirements)?;
        validate_spawn(&request)?;
        let parent = claims
            .map(|claims| self.proc(claims.instance))
            .transpose()?;
        let requested = request.budget.take().unwrap_or_default();
        let budget = if let Some(parent) = parent {
            if request.access_mode > parent.access_mode {
                return Err(GateError::AccessEscalation);
            }
            self.delegated_budget(parent, &requested)?
        } else {
            requested
        };
        request.budget = Some(budget.clone());
        if request.kind != ProcKind::Agent {
            request.granted_caps.clear();
        } else if let Some(claims) = claims {
            let ceiling = &self.policy(claims.instance)?.granted_caps;
            request.granted_caps = [
                Capability::Spawn,
                Capability::SendInput,
                Capability::KillProcess,
                Capability::ReadMemory,
            ]
            .into_iter()
            .filter(|cap| claims.capabilities.contains(cap) && ceiling.contains(cap))
            .collect();
        }
        if let Some(role) = &request.resolved_role {
            request
                .granted_caps
                .retain(|capability| role.requested_caps.contains(capability));
        }
        if self.procs.records.contains_key(&id)
            || request.name.as_deref().is_some_and(|name| {
                self.processes()
                    .any(|row| row.session_id == session_id && row.name.as_deref() == Some(name))
            })
        {
            return Err(GateError::AlreadyExists);
        }
        let mut next_display = self.next_display;
        let display_ref = loop {
            let candidate = format!("p{next_display}");
            next_display = next_display
                .checked_add(1)
                .ok_or_else(|| invalid_snapshot("process display sequence exhausted"))?;
            if !self
                .processes()
                .any(|row| row.host == host && row.display_ref == candidate)
            {
                break candidate;
            }
        };
        let workspace_id = self
            .session(session_id)
            .ok_or(GateError::UnknownSession)?
            .workspace;
        let workspace = self
            .workspace(workspace_id)
            .ok_or(GateError::UnknownWorkspace)?;
        let spawned_by = parent.map(|row| row.id);
        let record = ProcRecord {
            id,
            instance_gen: 1,
            display_ref,
            name: request.name.clone(),
            session_id,
            kind: request.kind,
            spawned_by,
            depth: parent.map_or(0, |row| row.depth() + 1),
            budget,
            isolation: request.isolation.clone(),
            host,
            driver: request.driver.clone(),
            provider_binding: request
                .driver
                .has_entries()
                .then(|| super::ProviderBinding {
                    driver: request.driver.clone(),
                    native_session_id: None,
                    last_clean_seq: 0,
                    tainted: false,
                }),
            account_source: request.account_source.clone(),
            access_mode: request.access_mode,
            work_mode: request.work_mode,
            state: ProcState::Starting,
            cwd_hint: workspace.root.to_string_lossy().into_owned(),
            created_ms: now_ms,
            exited_ms: None,
        };
        let spec = ProcSpawnSpec {
            instance: record.instance(),
            session_id,
            workspace_id,
            checkout_generation: workspace.generation,
            spawned_by,
            request,
            injection: None,
        };
        Ok(PendingSpawn {
            next_display,
            record,
            spec,
        })
    }

    fn delegated_budget(
        &self,
        parent: &ProcRecord,
        requested: &ProcBudget,
    ) -> Result<ProcBudget, GateError> {
        let active: u32 = self
            .processes()
            .filter(|row| row.spawned_by == Some(parent.id) && !row.state.is_terminal())
            .count()
            .try_into()
            .unwrap_or(u32::MAX);
        let concurrent_limit = u32::from(parent.budget.max_concurrent_children);
        if active >= concurrent_limit {
            return Err(self.child_quota(parent, active, concurrent_limit, true));
        }
        let mut total_remaining = requested.max_total_spawns;
        for ancestor in self.ancestry(Some(parent.id)) {
            // Proc records outlive execution. Counting the recorded subtree
            // keeps charges durable across restarts without cross-session writes.
            let spent = self
                .processes()
                .filter(|row| self.is_descendant(row.id, ancestor.id))
                .count()
                .try_into()
                .unwrap_or(u32::MAX);
            let limit = ancestor.budget.max_total_spawns;
            if spent >= limit {
                return Err(self.child_quota(parent, spent, limit, false));
            }
            total_remaining = total_remaining.min(limit - spent - 1);
        }
        Ok(ProcBudget {
            max_concurrent_children: requested
                .max_concurrent_children
                .min(parent.budget.max_concurrent_children - active as u16),
            max_depth: requested.max_depth.min(parent.budget.max_depth - 1),
            max_total_spawns: total_remaining,
            idle_ttl_secs: cap_ttl(parent.budget.idle_ttl_secs, requested.idle_ttl_secs),
        })
    }

    fn child_quota(&self, parent: &ProcRecord, active: u32, limit: u32, direct: bool) -> GateError {
        let reusable_idle = self
            .processes()
            .filter_map(|row| {
                let owned = if direct {
                    row.spawned_by == Some(parent.id)
                } else {
                    self.is_descendant(row.id, parent.id)
                };
                (owned
                    && row.kind == ProcKind::Agent
                    && row.session_id == parent.session_id
                    && row.state == ProcState::Idle
                    && !self.is_stopping(row.instance()))
                .then(|| ProcRef::local(&row.display_ref))
            })
            .collect();
        GateError::ChildQuotaExceeded {
            active,
            limit,
            reusable_idle,
        }
    }

    fn insert_spawn(&mut self, spawn: PendingSpawn) -> ProcSpawnSpec {
        let instance = spawn.record.instance();
        self.procs.policies.insert(
            instance.proc_id,
            ProcPolicy {
                instance,
                checkout_generation: spawn.spec.checkout_generation,
                requirements: spawn.spec.request.requirements,
                granted_caps: spawn.spec.request.granted_caps.clone(),
                verified_caps: None,
            },
        );
        self.procs.records.insert(instance.proc_id, spawn.record);
        self.next_display = spawn.next_display;
        self.verify_transition();
        spawn.spec
    }

    fn verify_driver(
        &mut self,
        instance: ProcInstance,
        admission: DriverAdmission,
    ) -> Result<(), GateError> {
        self.check_workspace(instance)?;
        let policy = self
            .procs
            .policies
            .get_mut(&instance.proc_id)
            .ok_or_else(|| invalid_snapshot("missing process admission"))?;
        admission.verify(policy.requirements)?;
        policy.verified_caps = Some(admission.caps);
        Ok(())
    }

    fn write_state(
        &mut self,
        instance: ProcInstance,
        state: ProcState,
        now_ms: u64,
    ) -> Result<(), GateError> {
        let record = self
            .procs
            .records
            .get_mut(&instance.proc_id)
            .ok_or(GateError::UnknownProc)?;
        if state.is_terminal() {
            record.exited_ms = Some(now_ms.max(record.created_ms));
            self.procs.stopping.remove(&instance);
        }
        if !state.accepts_input()
            && let Some(policy) = self.procs.policies.get_mut(&instance.proc_id)
        {
            policy.verified_caps = None;
        }
        record.state = state;
        self.verify_transition();
        Ok(())
    }

    fn verify_transition(&self) {
        debug_assert!(crate::verify::StateVerifier::kernel(self).is_ok());
    }

    pub(crate) fn verify(&self) -> Result<(), GateError> {
        if self.next_display == 0 || self.procs.records.len() != self.procs.policies.len() {
            return Err(invalid_snapshot(
                "invalid process table or display sequence",
            ));
        }
        let mut roots = BTreeSet::new();
        let mut identities = BTreeSet::new();
        for workspace in self.workspaces() {
            if !valid_workspace(workspace)
                || !roots.insert(&workspace.root)
                || !identities.insert((workspace.identity.device, workspace.identity.inode))
            {
                return Err(invalid_snapshot(
                    "invalid or duplicate workspace registration",
                ));
            }
        }
        for session in self.sessions() {
            if self.workspace(session.workspace).is_none() || session.title.trim().is_empty() {
                return Err(invalid_snapshot("invalid session"));
            }
        }
        let mut display_refs = BTreeSet::new();
        let mut names = BTreeSet::new();
        for record in self.processes() {
            self.verify_record(record, &mut display_refs, &mut names)?;
        }
        crate::verify::StateVerifier::proc_budgets(self)?;
        for instance in &self.procs.stopping {
            if !self
                .proc(*instance)
                .is_ok_and(|record| !record.state.is_terminal())
            {
                return Err(invalid_snapshot("stop fence has no live target"));
            }
        }
        Ok(())
    }

    fn verify_record<'k>(
        &'k self,
        record: &'k ProcRecord,
        display_refs: &mut BTreeSet<(HostId, u64)>,
        names: &mut BTreeSet<(SessionId, &'k str)>,
    ) -> Result<(), GateError> {
        let Some(display_number) = display_number(&record.display_ref) else {
            return Err(invalid_snapshot("invalid process display reference"));
        };
        if (record.host == self.host && display_number >= self.next_display)
            || !display_refs.insert((record.host, display_number))
            || record
                .name
                .as_deref()
                .is_some_and(|name| !valid_name(name) || !names.insert((record.session_id, name)))
        {
            return Err(invalid_snapshot("invalid or duplicate process name"));
        }
        let registered = self
            .session(record.session_id)
            .and_then(|session| self.workspace(session.workspace))
            .ok_or_else(|| invalid_snapshot("process session has no workspace"))?;
        let policy = self.policy(record.instance())?;
        if record.instance_gen == 0
            || record
                .provider_binding
                .as_ref()
                .is_some_and(|binding| !valid_provider_binding(&record.driver, binding))
            || record.host.0 == [0; 32]
            || !valid_budget(&record.budget)
            || !valid_isolation(&record.isolation)
            || record
                .depth
                .checked_add(record.budget.max_depth)
                .is_none_or(|depth| depth > ProcBudget::DEPTH_LIMIT)
            || record.kind != ProcKind::Agent && !policy.granted_caps.is_empty()
            || policy.instance != record.instance()
            || policy.checkout_generation == 0
            || policy.checkout_generation > registered.generation
            || !record.state.is_terminal() && policy.checkout_generation != registered.generation
            || record.state.accepts_input() != policy.verified_caps.is_some()
            || policy.verified_caps.is_some_and(|caps| {
                !caps.blocks_native_subagents
                    && (policy.requirements.blocks_native_subagents
                        || policy.requirements.precise_native_subagent_budget)
            })
            || record.state.is_terminal() != record.exited_ms.is_some()
            || record
                .exited_ms
                .is_some_and(|exited| exited < record.created_ms)
        {
            return Err(invalid_snapshot(
                "inconsistent process state or checkout generation",
            ));
        }
        if let Some(spawner) = record.spawned_by {
            let parent = self
                .procs
                .records
                .get(&spawner)
                .ok_or_else(|| invalid_snapshot("missing spawning process"))?;
            if parent.depth().checked_add(1) != Some(record.depth())
                || parent.budget.max_depth <= record.budget.max_depth
                || parent.budget.max_total_spawns <= record.budget.max_total_spawns
                || parent.budget.max_concurrent_children == 0
                || parent.budget.max_concurrent_children < record.budget.max_concurrent_children
                || cap_ttl(parent.budget.idle_ttl_secs, record.budget.idle_ttl_secs)
                    != record.budget.idle_ttl_secs
                || !policy
                    .granted_caps
                    .is_subset(&self.policy(parent.instance())?.granted_caps)
                || policy.granted_caps.iter().any(|cap| {
                    !matches!(
                        cap,
                        Capability::Spawn
                            | Capability::SendInput
                            | Capability::KillProcess
                            | Capability::ReadMemory
                    )
                })
                || parent.kind != ProcKind::Agent
                || self
                    .session(parent.session_id)
                    .is_none_or(|session| session.workspace != registered.id)
                || parent.access_mode < record.access_mode
            {
                return Err(invalid_snapshot("invalid process delegation"));
            }
        } else if record.depth() != 0 {
            return Err(invalid_snapshot("root process has a nonzero depth"));
        }
        Ok(())
    }
}

fn valid_provider_binding(driver: &DriverKind, binding: &super::ProviderBinding) -> bool {
    driver.has_entries()
        && binding.driver == *driver
        && binding.native_session_id.as_deref().is_none_or(|id| {
            *driver != DriverKind::Builtin
                && !id.is_empty()
                && id.len() <= 4096
                && !id.chars().any(char::is_control)
        })
}

pub struct ForkDestination {
    pub source: SessionId,
    pub session: SessionRecord,
}

struct PendingSpawn {
    next_display: u64,
    record: ProcRecord,
    spec: ProcSpawnSpec,
}

fn validate_spawn(request: &SpawnRequest) -> Result<(), GateError> {
    if request.driver == DriverKind::Builtin {
        request
            .work_mode
            .validate_builtin_access(request.access_mode)?;
    }
    if request
        .name
        .as_deref()
        .is_some_and(|name| !valid_name(name))
    {
        return Err(GateError::InvalidProcRef);
    }
    if request
        .budget
        .as_ref()
        .is_some_and(|budget| !valid_budget(budget))
        || !valid_isolation(&request.isolation)
    {
        return Err(GateError::InvalidRequest(
            "invalid process budget or isolation".into(),
        ));
    }
    if matches!(&request.driver, DriverKind::Pty { agent: None })
        && request.program.trim().is_empty()
    {
        return Err(GateError::InvalidRequest("PTY program is empty".into()));
    }
    if request
        .initial_pty_size
        .is_some_and(|size| !size.is_valid())
    {
        return Err(GateError::InvalidRequest(
            "terminal dimensions are outside the supported budget".into(),
        ));
    }
    if request.kind == ProcKind::Command
        && matches!(&request.driver, DriverKind::Pty { agent: Some(_) })
    {
        return Err(GateError::InvalidRequest(
            "a command cannot use an agent profile".into(),
        ));
    }
    if request.env_overrides.keys().any(|key| {
        key.as_bytes()
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"OCTOII_"))
    }) {
        return Err(GateError::InvalidRequest(
            "reserved environment override".into(),
        ));
    }
    Ok(())
}

fn valid_workspace(row: &WorkspaceRegistration) -> bool {
    row.generation != 0
        && row.root.is_absolute()
        && row
            .root
            .components()
            .all(|part| !matches!(part, std::path::Component::ParentDir))
}

fn valid_name(value: &str) -> bool {
    (1..=32).contains(&value.len())
        && value.as_bytes()[0].is_ascii_lowercase()
        && value.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        })
        && display_number(value).is_none()
        && value.parse::<ProcId>().is_err()
}

fn valid_budget(budget: &ProcBudget) -> bool {
    budget.max_depth <= ProcBudget::DEPTH_LIMIT
}

fn valid_isolation(isolation: &ProcIsolation) -> bool {
    match isolation {
        ProcIsolation::Shared | ProcIsolation::Worktree { base_ref: None } => true,
        ProcIsolation::Worktree {
            base_ref: Some(base),
        } => {
            !base.trim().is_empty() && !base.starts_with('-') && !base.chars().any(char::is_control)
        }
    }
}

fn cap_ttl(parent: Option<u64>, requested: Option<u64>) -> Option<u64> {
    match (parent, requested) {
        (Some(parent), Some(requested)) => Some(parent.min(requested)),
        (parent, requested) => parent.or(requested),
    }
}

fn display_number(value: &str) -> Option<u64> {
    let suffix = value.strip_prefix('p')?;
    if suffix.starts_with('0') || !suffix.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    suffix.parse().ok()
}

fn keyed<K: Ord, V>(rows: Vec<V>, identify: impl Fn(&V) -> K) -> Result<BTreeMap<K, V>, GateError> {
    let mut keyed = BTreeMap::new();
    for row in rows {
        if keyed.insert(identify(&row), row).is_some() {
            return Err(invalid_snapshot("duplicate record identity"));
        }
    }
    Ok(keyed)
}

fn invalid_snapshot(reason: &str) -> GateError {
    GateError::InvalidSnapshot(reason.into())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::{AccessMode, Capability, ProcClaims, ProcToken, SkillPrompt, WorkspaceIdentity};

    const HOST: HostId = HostId([1; 32]);
    const WORKSPACE: WorkspaceId = WorkspaceId([2; 16]);
    const HOME: SessionId = SessionId([3; 16]);
    const OTHER: SessionId = SessionId([4; 16]);
    const NOW: u64 = 100;

    fn session(id: SessionId) -> SessionRecord {
        SessionRecord {
            id,
            workspace: WORKSPACE,
            title: "Review".into(),
            created_ms: NOW,
        }
    }

    fn fixture() -> (Kernel, CallerPrincipal) {
        let mut kernel = Kernel::new(HOST);
        let human = CallerPrincipal::human_root();
        let root = if cfg!(windows) {
            "C:\\workspace"
        } else {
            "/workspace"
        };
        kernel
            .register_workspace(
                &human,
                WorkspaceRegistration {
                    id: WORKSPACE,
                    root: PathBuf::from(root),
                    generation: 1,
                    identity: WorkspaceIdentity {
                        device: 1,
                        inode: 5,
                    },
                },
            )
            .unwrap();
        for id in [HOME, OTHER] {
            kernel.create_session(&human, session(id), NOW).unwrap();
        }
        (kernel, human)
    }

    #[test]
    fn qualified_procs_resolve_by_host_without_sharing_local_labels() {
        let (mut kernel, human) = fixture();
        let local = spawn(&mut kernel, &human, 23, ProcKind::Command, AccessMode::Full);
        let remote = spawn(&mut kernel, &human, 24, ProcKind::Command, AccessMode::Full);
        let remote_host = HostId([9; 32]);
        let mut snapshot = kernel.snapshot();
        let record = snapshot
            .processes
            .iter_mut()
            .find(|row| row.instance() == remote)
            .unwrap();
        record.host = remote_host;
        record.display_ref = "p1".into();
        let restored = Kernel::rehydrate(snapshot.clone()).unwrap();
        assert_eq!(
            restored.resolve(&ProcRef::local("p1")).unwrap().instance(),
            local
        );
        let named: ProcRef = "vps/p1".parse().unwrap();
        assert_eq!(named.host, Some(ProcHost::Name("vps".into())));
        assert_eq!(
            restored
                .resolve_at(remote_host, &named.handle)
                .unwrap()
                .instance(),
            remote
        );
        let qualified: ProcRef = format!("{remote_host}/p1").parse().unwrap();
        assert_eq!(restored.resolve(&qualified).unwrap().instance(), remote);
        assert!(matches!(
            restored.resolve(&ProcRef::local(remote.proc_id.to_string())),
            Err(GateError::UnknownProc)
        ));
        snapshot
            .processes
            .iter_mut()
            .find(|row| row.instance() == remote)
            .unwrap()
            .host = HOST;
        assert!(Kernel::rehydrate(snapshot).is_err());
    }

    fn request(kind: ProcKind, mode: AccessMode) -> SpawnRequest {
        SpawnRequest {
            program: "fixture".into(),
            kind,
            access_mode: mode,
            ..SpawnRequest::default()
        }
    }

    fn spawn(
        kernel: &mut Kernel,
        caller: &CallerPrincipal,
        id: u8,
        kind: ProcKind,
        mode: AccessMode,
    ) -> ProcInstance {
        let admission = DriverAdmission::native_pty();
        let spec = kernel
            .begin_spawn(
                caller,
                HOME,
                request(kind, mode),
                admission,
                ProcId([id; 16]),
                NOW,
            )
            .unwrap();
        kernel
            .complete_start(spec.instance, admission, NOW)
            .unwrap();
        spec.instance
    }

    fn principal(
        kernel: &Kernel,
        instance: ProcInstance,
        added: impl IntoIterator<Item = Capability>,
    ) -> CallerPrincipal {
        let record = kernel.proc(instance).unwrap();
        let mut claims = ProcClaims::pty(instance, record.session_id, NOW + 10);
        claims.attenuate(record, added);
        CallerPrincipal::from_proc_claims(claims)
    }

    #[test]
    fn derived_identity_fails_all_executor_admission_paths() {
        let (mut kernel, human) = fixture();
        let root = spawn(&mut kernel, &human, 10, ProcKind::Agent, AccessMode::Auto);
        let root_caller = principal(&kernel, root, [Capability::Spawn]);
        let child = spawn(
            &mut kernel,
            &root_caller,
            11,
            ProcKind::Agent,
            AccessMode::Ask,
        );
        assert_eq!(kernel.proc(child).unwrap().spawned_by, Some(root.proc_id));
        let child_caller = principal(&kernel, child, [Capability::Spawn, Capability::Schedule]);
        assert!(
            !child_caller
                .proc_claims()
                .unwrap()
                .capabilities
                .contains(&Capability::Spawn)
        );
        let before = kernel.snapshot();
        for entry in [
            ExecutorEntrance::Spawn(HOME),
            ExecutorEntrance::Spawn(OTHER),
            ExecutorEntrance::CreateSession(WORKSPACE),
            ExecutorEntrance::Fork(HOME),
            ExecutorEntrance::Handoff(root),
            ExecutorEntrance::IndependentSchedule(HOME),
            ExecutorEntrance::IndependentSchedule(OTHER),
        ] {
            assert_eq!(
                kernel.authorize(&child_caller, Operation::CreateExecutor(entry), NOW),
                Err(GateError::DelegationDepth)
            );
        }
        assert!(matches!(
            kernel.begin_fork(
                &child_caller,
                ForkDestination {
                    source: HOME,
                    session: session(SessionId([8; 16]))
                },
                request(ProcKind::Command, AccessMode::Ask),
                DriverAdmission::native_pty(),
                ProcId([12; 16]),
                NOW
            ),
            Err(GateError::DelegationDepth)
        ));
        assert_eq!(before, kernel.snapshot());
    }

    #[test]
    fn native_agent_guarantees_are_verified_before_input_and_on_reconfiguration() {
        let (mut kernel, human) = fixture();
        let mut spawn = request(ProcKind::Agent, AccessMode::Ask);
        spawn.requirements.blocks_native_subagents = true;
        spawn.initial_input = Some("authorized task".into());
        spawn.skill_prompt = SkillPrompt::Disabled;
        let admission = DriverAdmission::native_pty();
        assert!(matches!(
            kernel.begin_spawn(
                &human,
                HOME,
                spawn.clone(),
                admission,
                ProcId([10; 16]),
                NOW
            ),
            Err(GateError::NativeSubagentsUnverified)
        ));
        let mut verified = admission;
        verified.caps.blocks_native_subagents = true;
        let accepted = kernel
            .begin_spawn(&human, HOME, spawn, verified, ProcId([10; 16]), NOW)
            .unwrap();
        assert_eq!(
            kernel.complete_start(accepted.instance, admission, NOW),
            Err(GateError::NativeSubagentsUnverified)
        );
        assert_eq!(
            kernel.authorize(&human, Operation::SendProc(accepted.instance), NOW),
            Err(GateError::InvalidTransition)
        );
        kernel
            .complete_start(accepted.instance, verified, NOW)
            .unwrap();
        assert_eq!(
            kernel.reverify_driver(&human, accepted.instance, admission, NOW),
            Err(GateError::NativeSubagentsUnverified)
        );
        assert!(
            kernel
                .policy(accepted.instance)
                .unwrap()
                .verified_caps
                .unwrap()
                .blocks_native_subagents
        );
        kernel
            .transition(accepted.instance, ProcState::Unknown, NOW)
            .unwrap();
        assert_eq!(
            kernel.complete_start(accepted.instance, admission, NOW),
            Err(GateError::NativeSubagentsUnverified)
        );
        assert_eq!(
            kernel.authorize(&human, Operation::SendProc(accepted.instance), NOW),
            Err(GateError::InvalidTransition)
        );
    }

    #[test]
    fn credentials_are_expiring_scoped_and_ceiling_checked() {
        let (mut kernel, human) = fixture();
        let agent = spawn(&mut kernel, &human, 10, ProcKind::Agent, AccessMode::Ask);
        let privileged = spawn(&mut kernel, &human, 11, ProcKind::Command, AccessMode::Full);
        let token = ProcToken::from_bytes([0xba; 32]);
        assert!(format!("{token:?}").contains("[redacted]"));
        let default = principal(&kernel, agent, []);
        assert_eq!(
            kernel.authorize(&default, Operation::ReadSession(HOME), NOW),
            Ok(())
        );
        assert_eq!(
            kernel.authorize(&default, Operation::ReadSession(OTHER), NOW),
            Err(GateError::Unauthorized)
        );
        assert_eq!(
            kernel.authorize(&default, Operation::UiShot(HOME), NOW),
            Err(GateError::Unauthorized)
        );
        assert_eq!(
            kernel.authorize(&default, Operation::ReadMemory, NOW),
            Err(GateError::Unauthorized)
        );
        assert_eq!(
            kernel.authorize(&default, Operation::ReadSession(HOME), NOW + 10),
            Err(GateError::Expired)
        );
        let input_caller = principal(
            &kernel,
            agent,
            [Capability::SendInput, Capability::ControlTerminal],
        );
        assert_eq!(
            kernel.authorize(&input_caller, Operation::SendProc(privileged), NOW),
            Err(GateError::Unauthorized)
        );
        assert_eq!(
            kernel.authorize(&input_caller, Operation::ControlProc(privileged), NOW),
            Err(GateError::AccessEscalation)
        );
        let stale = ProcInstance {
            proc_id: agent.proc_id,
            instance_gen: agent.instance_gen + 1,
        };
        let stale_caller =
            CallerPrincipal::from_proc_claims(ProcClaims::pty(stale, HOME, NOW + 10));
        assert_eq!(
            kernel.authorize(&stale_caller, Operation::ReadSession(HOME), NOW),
            Err(GateError::Unauthorized)
        );
        let command =
            CallerPrincipal::from_proc_claims(ProcClaims::pty(privileged, HOME, NOW + 10));
        assert_eq!(
            kernel.authorize(&command, Operation::ReadSession(HOME), NOW),
            Err(GateError::Unauthorized)
        );
    }

    #[test]
    fn cascade_fences_future_spawn_and_includes_commands() {
        let (mut kernel, human) = fixture();
        let parent = spawn(&mut kernel, &human, 10, ProcKind::Agent, AccessMode::Auto);
        let caller = principal(&kernel, parent, [Capability::Spawn]);
        let agent = spawn(&mut kernel, &caller, 11, ProcKind::Agent, AccessMode::Auto);
        let command = spawn(&mut kernel, &caller, 12, ProcKind::Command, AccessMode::Ask);
        assert_eq!(
            kernel
                .begin_stop(&human, parent, Cascade::All, NOW)
                .unwrap(),
            [parent, agent, command]
        );
        assert_eq!(
            kernel.authorize(
                &caller,
                Operation::CreateExecutor(ExecutorEntrance::Spawn(HOME)),
                NOW
            ),
            Err(GateError::Stopping)
        );
        assert!(kernel.is_stopping(agent));
        assert!(kernel.is_stopping(command));
        let serialized = serde_json::to_vec(&kernel.snapshot()).unwrap();
        let persisted = serde_json::from_slice(&serialized).unwrap();
        let mut restored = Kernel::rehydrate(persisted).unwrap();
        assert_eq!(restored.snapshot(), kernel.snapshot());
        restored
            .transition(parent, ProcState::Exited { code: Some(0) }, NOW + 1)
            .unwrap();
        assert!(restored.proc(command).unwrap().state.accepts_input());
        assert!(!restored.is_stopping(parent));
        assert!(matches!(
            restored.transition(
                ProcInstance {
                    proc_id: agent.proc_id,
                    instance_gen: 2
                },
                ProcState::Lost,
                NOW + 1
            ),
            Err(GateError::StaleInstance)
        ));
    }

    #[test]
    fn snapshot_verifier_rejects_forged_lineage_or_admission() {
        let (mut kernel, human) = fixture();
        let parent = spawn(&mut kernel, &human, 10, ProcKind::Agent, AccessMode::Auto);
        let caller = principal(&kernel, parent, [Capability::Spawn]);
        spawn(&mut kernel, &caller, 11, ProcKind::Agent, AccessMode::Ask);
        let mut bad = kernel.snapshot();
        bad.processes[0].spawned_by = Some(bad.processes[1].id);
        assert!(matches!(
            Kernel::rehydrate(bad),
            Err(GateError::InvalidSnapshot(_))
        ));
        let mut bad = kernel.snapshot();
        bad.policies[1].requirements.precise_native_subagent_budget = true;
        assert!(matches!(
            Kernel::rehydrate(bad),
            Err(GateError::InvalidSnapshot(_))
        ));
    }

    fn spawn_spec(
        kernel: &mut Kernel,
        caller: &CallerPrincipal,
        session: SessionId,
        request: SpawnRequest,
        id: u8,
    ) -> Result<ProcInstance, GateError> {
        let admission = DriverAdmission::native_pty();
        let spec =
            kernel.begin_spawn(caller, session, request, admission, ProcId([id; 16]), NOW)?;
        kernel.complete_start(spec.instance, admission, NOW)?;
        Ok(spec.instance)
    }

    fn durable_principal(kernel: &Kernel, instance: ProcInstance) -> CallerPrincipal {
        CallerPrincipal::from_proc_claims(kernel.proc_claims(instance, NOW + 10).unwrap())
    }

    #[test]
    fn named_procs_are_unique_in_a_session_and_ambiguous_without_scope() {
        let (mut kernel, human) = fixture();
        let named = SpawnRequest {
            name: Some("reviewer_2".into()),
            ..request(ProcKind::Agent, AccessMode::Auto)
        };
        let first = spawn_spec(&mut kernel, &human, HOME, named.clone(), 10).unwrap();
        assert_eq!(
            spawn_spec(&mut kernel, &human, HOME, named.clone(), 11),
            Err(GateError::AlreadyExists)
        );
        let other = spawn_spec(&mut kernel, &human, OTHER, named, 11).unwrap();
        assert!(matches!(
            kernel.resolve(&ProcRef::local("reviewer_2")),
            Err(GateError::AmbiguousProc)
        ));
        for (session, expected) in [(HOME, first), (OTHER, other)] {
            assert_eq!(
                kernel
                    .resolve_at_in_session(HOST, "reviewer_2", Some(session))
                    .unwrap()
                    .instance(),
                expected
            );
        }
        assert!(matches!(
            kernel.resolve_at_in_session(HOST, &first.proc_id.to_string(), Some(OTHER)),
            Err(GateError::UnknownProc)
        ));
        for name in ["", "Reviewer", "1review", "p17", "a/b", "a β"] {
            let malformed = SpawnRequest {
                name: Some(name.into()),
                ..request(ProcKind::Agent, AccessMode::Auto)
            };
            assert_eq!(
                spawn_spec(&mut kernel, &human, HOME, malformed, 12),
                Err(GateError::InvalidProcRef),
            );
        }
        let isolation = ProcIsolation::Worktree {
            base_ref: Some("review-base".into()),
        };
        let isolated = spawn_spec(
            &mut kernel,
            &human,
            HOME,
            SpawnRequest {
                isolation: isolation.clone(),
                ..request(ProcKind::Command, AccessMode::Auto)
            },
            12,
        )
        .unwrap();
        assert_eq!(kernel.proc(isolated).unwrap().isolation, isolation);
    }

    #[test]
    fn sibling_spawns_share_durable_ancestor_quota() {
        let (mut kernel, human) = fixture();
        let parent = spawn_spec(
            &mut kernel,
            &human,
            HOME,
            SpawnRequest {
                budget: Some(ProcBudget {
                    max_concurrent_children: 2,
                    max_depth: 2,
                    max_total_spawns: 3,
                    idle_ttl_secs: Some(90),
                }),
                granted_caps: [
                    Capability::Spawn,
                    Capability::SendInput,
                    Capability::KillProcess,
                ]
                .into(),
                ..request(ProcKind::Agent, AccessMode::Auto)
            },
            10,
        )
        .unwrap();
        let parent_caller = durable_principal(&kernel, parent);
        let child_request = SpawnRequest {
            budget: Some(ProcBudget {
                max_depth: 3,
                idle_ttl_secs: Some(120),
                ..ProcBudget::default()
            }),
            ..request(ProcKind::Agent, AccessMode::Ask)
        };
        let first =
            spawn_spec(&mut kernel, &parent_caller, HOME, child_request.clone(), 11).unwrap();
        let second =
            spawn_spec(&mut kernel, &parent_caller, HOME, child_request.clone(), 12).unwrap();
        assert_eq!(
            kernel.proc(first).unwrap().budget,
            ProcBudget {
                max_concurrent_children: 2,
                max_depth: 1,
                max_total_spawns: 2,
                idle_ttl_secs: Some(90),
            }
        );
        kernel.transition(second, ProcState::Idle, NOW).unwrap();
        assert_eq!(
            spawn_spec(&mut kernel, &parent_caller, HOME, child_request.clone(), 13),
            Err(GateError::ChildQuotaExceeded {
                active: 2,
                limit: 2,
                reusable_idle: vec![ProcRef::local("p3")],
            })
        );
        let first_caller = durable_principal(&kernel, first);
        let leaf = spawn_spec(&mut kernel, &first_caller, HOME, child_request.clone(), 13).unwrap();
        assert_eq!(kernel.proc(leaf).unwrap().depth(), 2);
        assert_eq!(kernel.proc(leaf).unwrap().budget.max_depth, 0);
        let leaf_caller = durable_principal(&kernel, leaf);
        assert_eq!(
            spawn_spec(&mut kernel, &leaf_caller, HOME, child_request.clone(), 14),
            Err(GateError::DelegationDepth)
        );
        kernel
            .transition(leaf, ProcState::Exited { code: Some(0) }, NOW)
            .unwrap();
        let mut forged = kernel.snapshot();
        forged
            .processes
            .iter_mut()
            .find(|record| record.instance() == parent)
            .unwrap()
            .budget
            .max_total_spawns = 2;
        forged
            .processes
            .iter_mut()
            .find(|record| record.instance() == first)
            .unwrap()
            .budget
            .max_total_spawns = 1;
        assert!(Kernel::rehydrate(forged).is_err());
        let persisted = serde_json::to_vec(&kernel.snapshot()).unwrap();
        let mut restored = Kernel::rehydrate(serde_json::from_slice(&persisted).unwrap()).unwrap();
        let second_caller = durable_principal(&restored, second);
        assert_eq!(
            spawn_spec(&mut restored, &second_caller, HOME, child_request, 14),
            Err(GateError::ChildQuotaExceeded {
                active: 3,
                limit: 3,
                reusable_idle: vec![]
            })
        );
    }

    #[test]
    fn agent_can_stop_only_owned_descendants_including_forked_sessions() {
        let (mut kernel, human) = fixture();
        let caps = [
            Capability::Spawn,
            Capability::SendInput,
            Capability::KillProcess,
        ];
        let root = spawn_spec(
            &mut kernel,
            &human,
            HOME,
            SpawnRequest {
                granted_caps: caps.into(),
                budget: Some(ProcBudget {
                    max_depth: 3,
                    ..ProcBudget::default()
                }),
                ..request(ProcKind::Agent, AccessMode::Auto)
            },
            10,
        )
        .unwrap();
        let root_caller = durable_principal(&kernel, root);
        let child = spawn_spec(
            &mut kernel,
            &root_caller,
            HOME,
            SpawnRequest {
                budget: Some(ProcBudget {
                    max_depth: 2,
                    ..ProcBudget::default()
                }),
                ..request(ProcKind::Agent, AccessMode::Auto)
            },
            11,
        )
        .unwrap();
        let child_caller = durable_principal(&kernel, child);
        let grandchild = spawn_spec(
            &mut kernel,
            &child_caller,
            HOME,
            request(ProcKind::Agent, AccessMode::Auto),
            12,
        )
        .unwrap();
        let grandchild_caller = durable_principal(&kernel, grandchild);
        let leaf = spawn_spec(
            &mut kernel,
            &grandchild_caller,
            HOME,
            request(ProcKind::Agent, AccessMode::Auto),
            15,
        )
        .unwrap();
        assert_eq!(kernel.proc(leaf).unwrap().depth(), ProcBudget::DEPTH_LIMIT);
        assert_eq!(kernel.proc(leaf).unwrap().budget.max_depth, 0);
        let admission = DriverAdmission::native_pty();
        let forked = kernel
            .begin_fork(
                &child_caller,
                ForkDestination {
                    source: HOME,
                    session: session(SessionId([8; 16])),
                },
                request(ProcKind::Command, AccessMode::Ask),
                admission,
                ProcId([13; 16]),
                NOW,
            )
            .unwrap()
            .instance;
        kernel.complete_start(forked, admission, NOW).unwrap();
        let unrelated = spawn(
            &mut kernel,
            &human,
            14,
            ProcKind::Agent,
            AccessMode::ReadOnly,
        );
        for operation in [
            Operation::ReadProc(grandchild),
            Operation::SendProc(grandchild),
        ] {
            assert_eq!(kernel.authorize(&root_caller, operation, NOW), Ok(()));
        }
        for operation in [
            Operation::SendProc(unrelated),
            Operation::KillProc(unrelated),
            Operation::KillProc(root),
            Operation::ReadProc(forked),
        ] {
            assert_eq!(
                kernel.authorize(&root_caller, operation, NOW),
                Err(GateError::Unauthorized)
            );
        }
        assert_eq!(
            kernel
                .begin_stop(&root_caller, child, Cascade::All, NOW)
                .unwrap(),
            [child, grandchild, forked, leaf]
        );
        assert!(kernel.is_stopping(forked));
        assert!(!kernel.is_stopping(unrelated));
    }
}
