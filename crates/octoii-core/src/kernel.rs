use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

mod indices;
mod operations;
mod transaction;

pub use transaction::{
    KernelDelta, KernelTransaction, ProcChange, ProcStateRow, SessionChange, WorkspaceChange,
};

use indices::Indices;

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
    pub usage: ProcUsage,
    /// The spawning Agent's exact turn, when this child came from a running turn.
    pub spawn_turn: Option<crate::DispatchId>,
    /// Last completed turn and whether it already messaged the spawning Proc.
    pub settled_turn: Option<SettledTurn>,
    /// The live modes were explicitly configured by a human after admission.
    pub operator_configured: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProcUsage {
    pub turns: u32,
    pub cost_micros: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SettledTurn {
    pub dispatch: crate::DispatchId,
    pub notified_parent: bool,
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
    indices: Indices,
}

impl Kernel {
    pub fn new(host: HostId) -> Self {
        Self {
            host,
            next_display: 1,
            workspaces: BTreeMap::new(),
            sessions: BTreeMap::new(),
            procs: ProcTable::default(),
            indices: Indices::default(),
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
        kernel.indices = Indices::rebuild(&kernel);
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
        if !valid_workspace(destination) || self.indices.workspace_conflicts(destination) {
            return Err(GateError::AlreadyExists);
        }
        if self.indices.active_workspaces.contains_key(&current.id) {
            return Err(GateError::InvalidRequest(
                "settle active Procs before relocating their Workspace".into(),
            ));
        }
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
        if let Some(number) = display_number(handle) {
            return self
                .indices
                .displays
                .get(&host)
                .and_then(|display| display.get(&number))
                .and_then(|id| self.procs.records.get(id))
                .filter(|row| visible(row))
                .ok_or(GateError::UnknownProc);
        }
        if let Some(session) = session {
            return self
                .indices
                .names
                .get(&session)
                .and_then(|names| names.get(handle))
                .and_then(|id| self.procs.records.get(id))
                .filter(|row| visible(row))
                .ok_or(GateError::UnknownProc);
        }
        let names = self
            .indices
            .host_names
            .get(&host)
            .and_then(|names| names.get(handle))
            .ok_or(GateError::UnknownProc)?;
        let mut matches = names.iter();
        let record = matches
            .next()
            .and_then(|id| self.procs.records.get(id))
            .ok_or(GateError::UnknownProc)?;
        if matches.next().is_some() {
            return Err(GateError::AmbiguousProc);
        }
        Ok(record)
    }

    pub(crate) fn descendants(&self, parent: ProcId) -> impl Iterator<Item = &ProcRecord> {
        let mut stack: Vec<_> = self
            .indices
            .children
            .get(&parent)
            .into_iter()
            .flatten()
            .copied()
            .collect();
        std::iter::from_fn(move || {
            let id = stack.pop()?;
            stack.extend(
                self.indices
                    .children
                    .get(&id)
                    .into_iter()
                    .flatten()
                    .copied(),
            );
            self.procs.records.get(&id)
        })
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
            if parent.work_mode == WorkMode::Plan && request.work_mode != WorkMode::Plan {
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
        if budget.max_depth == 0 {
            request.granted_caps.remove(&Capability::Spawn);
        }
        if self.procs.records.contains_key(&id)
            || request.name.as_deref().is_some_and(|name| {
                self.indices
                    .names
                    .get(&session_id)
                    .is_some_and(|names| names.contains_key(name))
            })
        {
            return Err(GateError::AlreadyExists);
        }
        let mut next_display = self.next_display;
        let display_ref = loop {
            let candidate = next_display;
            next_display = next_display
                .checked_add(1)
                .ok_or_else(|| invalid_snapshot("process display sequence exhausted"))?;
            if !self
                .indices
                .displays
                .get(&host)
                .is_some_and(|rows| rows.contains_key(&candidate))
            {
                break format!("p{candidate}");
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

    /// Apply an additional ceiling to the indexed direct-child count.
    /// A reservation already counted by the kernel may be excluded during its own recheck.
    pub fn check_concurrent_children(
        &self,
        parent: ProcInstance,
        limit: u16,
        reserved: Option<ProcId>,
    ) -> Result<(), GateError> {
        let parent = self.proc(parent)?;
        let reserved = reserved
            .and_then(|child| self.procs.records.get(&child))
            .is_some_and(|child| child.spawned_by == Some(parent.id) && !child.state.is_terminal());
        let active = self
            .active_child_count(parent.id)
            .saturating_sub(u32::from(reserved));
        let limit = u32::from(limit);
        if active >= limit {
            return Err(self.child_quota(parent, active, limit, true));
        }
        Ok(())
    }

    /// Check whether this turn needs an authenticated preflight cost bound.
    pub fn has_turn_cost_ceiling(&self, instance: ProcInstance) -> Result<bool, GateError> {
        self.proc(instance)?;
        Ok(self
            .ancestry(Some(instance.proc_id))
            .any(|proc| proc.budget.max_cost_micros.is_some()))
    }

    fn active_child_count(&self, parent: ProcId) -> u32 {
        u32::try_from(
            self.indices
                .active_children
                .get(&parent)
                .copied()
                .unwrap_or_default(),
        )
        .unwrap_or(u32::MAX)
    }

    fn delegated_budget(
        &self,
        parent: &ProcRecord,
        requested: &ProcBudget,
    ) -> Result<ProcBudget, GateError> {
        let active = self.active_child_count(parent.id);
        let concurrent_limit = u32::from(parent.budget.max_concurrent_children);
        if active >= concurrent_limit {
            return Err(self.child_quota(parent, active, concurrent_limit, true));
        }
        let mut total_remaining = requested.max_total_spawns;
        let mut turns_remaining = requested.max_turns;
        let mut cost_remaining = requested.max_cost_micros;
        for ancestor in self.ancestry(Some(parent.id)) {
            // Proc records outlive execution. Counting the recorded subtree
            // keeps charges durable across restarts without cross-session writes.
            let spent = u32::try_from(
                self.indices
                    .spent
                    .get(&ancestor.id)
                    .copied()
                    .unwrap_or_default(),
            )
            .unwrap_or(u32::MAX);
            let limit = ancestor.budget.max_total_spawns;
            if spent >= limit {
                return Err(self.child_quota(parent, spent, limit, false));
            }
            total_remaining = total_remaining.min(limit - spent - 1);
            let usage = self.policy(ancestor.instance())?.usage;
            turns_remaining =
                turns_remaining.min(ancestor.budget.max_turns.saturating_sub(usage.turns));
            let available = ancestor
                .budget
                .max_cost_micros
                .map(|limit| limit.saturating_sub(usage.cost_micros));
            cost_remaining = min_limit(available, cost_remaining);
        }
        Ok(ProcBudget {
            max_concurrent_children: requested
                .max_concurrent_children
                .min(parent.budget.max_concurrent_children - active as u16),
            max_depth: requested.max_depth.min(parent.budget.max_depth - 1),
            max_total_spawns: total_remaining,
            max_turns: turns_remaining,
            max_cost_micros: cost_remaining,
            idle_ttl_secs: min_limit(parent.budget.idle_ttl_secs, requested.idle_ttl_secs),
        })
    }

    fn child_quota(&self, parent: &ProcRecord, active: u32, limit: u32, direct: bool) -> GateError {
        let mut reusable_idle = self
            .descendants(parent.id)
            .filter(|row| {
                (!direct || row.spawned_by == Some(parent.id))
                    && row.kind == ProcKind::Agent
                    && row.session_id == parent.session_id
                    && row.state == ProcState::Idle
                    && !self.is_stopping(row.instance())
            })
            .collect::<Vec<_>>();
        reusable_idle.sort_unstable_by_key(|row| row.id);
        let reusable_idle = reusable_idle
            .into_iter()
            .map(|row| ProcRef::local(&row.display_ref))
            .collect();
        GateError::ChildQuotaExceeded {
            active,
            limit,
            reusable_idle,
        }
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
            self.verify_record(record)?;
            if !display_refs.insert((record.host, record.display_ref.as_str()))
                || record
                    .name
                    .as_deref()
                    .is_some_and(|name| !names.insert((record.session_id, name)))
            {
                return Err(invalid_snapshot("invalid or duplicate process name"));
            }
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

    pub(crate) fn verify_changes(&self, delta: &KernelDelta) -> Result<(), GateError> {
        if self.host != delta.host
            || delta
                .display
                .is_some_and(|(_, after)| after != self.next_display)
            || self.next_display == 0
            || self.procs.records.len() != self.procs.policies.len()
            || self
                .indices
                .displays
                .get(&self.host)
                .and_then(BTreeMap::last_key_value)
                .is_some_and(|(number, _)| *number >= self.next_display)
        {
            return Err(invalid_snapshot(
                "invalid process table or display sequence",
            ));
        }
        for (&id, change) in &delta.workspaces {
            let row = change
                .after
                .as_ref()
                .ok_or_else(|| invalid_snapshot("missing Workspace"))?;
            if !valid_workspace(row)
                || self.workspace(id) != Some(row)
                || self.indices.workspace_conflicts(row)
                || change
                    .before
                    .as_ref()
                    .is_some_and(|before| row.generation < before.generation)
            {
                return Err(invalid_snapshot(
                    "invalid or duplicate workspace registration",
                ));
            }
            // The terminal history remains valid when generations advance. A
            // live checkout must still match the generation being installed.
            if change
                .before
                .as_ref()
                .is_some_and(|before| row.generation != before.generation)
                && self
                    .indices
                    .active_workspaces
                    .get(&id)
                    .into_iter()
                    .flatten()
                    .any(|proc| self.procs.policies[proc].checkout_generation != row.generation)
            {
                return Err(invalid_snapshot(
                    "inconsistent process state or checkout generation",
                ));
            }
        }
        for (&id, change) in &delta.sessions {
            let row = change
                .after
                .as_ref()
                .ok_or_else(|| invalid_snapshot("missing Session"))?;
            if self.session(id) != Some(row)
                || self.workspace(row.workspace).is_none()
                || row.title.trim().is_empty()
                || change
                    .before
                    .as_ref()
                    .is_some_and(|before| row.workspace != before.workspace)
            {
                return Err(invalid_snapshot("invalid session"));
            }
        }
        let mut budgets = BTreeSet::new();
        let mut usage_increases = BTreeMap::<ProcId, (u64, u128)>::new();
        let mut child_increases = BTreeMap::<ProcId, (u64, u128)>::new();
        for (&id, change) in &delta.procs {
            let after = change
                .after
                .as_ref()
                .ok_or_else(|| invalid_snapshot("missing Proc"))?;
            let row = &after.record;
            if !self.matches_proc_row(id, Some(after)) || self.indices.proc_conflicts(row) {
                return Err(invalid_snapshot("inconsistent process mutation"));
            }
            self.verify_record(row)?;
            if after.stopping && row.state.is_terminal() {
                return Err(invalid_snapshot("stop fence has no live target"));
            }
            let previous = change
                .before
                .as_ref()
                .map(|before| before.policy.usage)
                .unwrap_or_default();
            let usage = after.policy.usage;
            let turns = usage
                .turns
                .checked_sub(previous.turns)
                .ok_or_else(|| invalid_snapshot("process turn charges went backwards"))?;
            let cost = usage
                .cost_micros
                .checked_sub(previous.cost_micros)
                .ok_or_else(|| invalid_snapshot("process cost charges went backwards"))?;
            if turns != 0 || cost != 0 {
                let delta = (u64::from(turns), u128::from(cost));
                usage_increases.insert(id, delta);
                if let Some(parent) = row.spawned_by {
                    let children = child_increases.entry(parent).or_default();
                    children.0 += delta.0;
                    children.1 += delta.1;
                }
            }
            budgets.insert(id);
            budgets.extend(self.ancestry(row.spawned_by).map(|ancestor| ancestor.id));
            // Parent constraints are directional. A change in state, verified
            // evidence, or cwd does not invalidate any descendant's grant.
            if change.before.as_ref().is_some_and(|before| {
                before.record.access_mode != row.access_mode
                    || before.record.work_mode != row.work_mode
                    || before.record.budget != row.budget
                    || before.policy.granted_caps != after.policy.granted_caps
            }) {
                for child in self.indices.children.get(&id).into_iter().flatten() {
                    self.verify_record(&self.procs.records[child])?;
                }
            }
        }
        for (parent, children) in child_increases {
            let usage = usage_increases.get(&parent).copied().unwrap_or_default();
            if children.0 > usage.0 || children.1 > usage.1 {
                return Err(invalid_snapshot(
                    "process usage did not charge its ancestors",
                ));
            }
        }
        for id in budgets {
            let budget = &self.procs.records[&id].budget;
            let active = self
                .indices
                .active_children
                .get(&id)
                .copied()
                .unwrap_or_default();
            let spent = self.indices.spent.get(&id).copied().unwrap_or_default();
            if active > u64::from(budget.max_concurrent_children)
                || spent > u64::from(budget.max_total_spawns)
            {
                return Err(invalid_snapshot(
                    "process lineage exceeds its persisted budget",
                ));
            }
        }
        Ok(())
    }

    fn verify_record(&self, record: &ProcRecord) -> Result<(), GateError> {
        #[cfg(test)]
        tests::VERIFIED_PROC_ROWS.with(|count| count.set(count.get() + 1));
        let Some(display_number) = display_number(&record.display_ref) else {
            return Err(invalid_snapshot("invalid process display reference"));
        };
        if (record.host == self.host && display_number >= self.next_display)
            || record.name.as_deref().is_some_and(|name| !valid_name(name))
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
            || policy
                .spawn_turn
                .is_some_and(|turn| record.spawned_by.is_none() || turn.0 == [0; 16])
            || policy.instance != record.instance()
            || policy.checkout_generation == 0
            || policy.checkout_generation > registered.generation
            || !record.state.is_terminal() && policy.checkout_generation != registered.generation
            || record.state.requires_verified_admission() != policy.verified_caps.is_some()
            || policy.usage.turns > record.budget.max_turns
            || record
                .budget
                .max_cost_micros
                .is_some_and(|limit| policy.usage.cost_micros > limit)
            || policy.operator_configured
                && (record.host != self.host
                    || record.kind != ProcKind::Agent
                    || record.driver != DriverKind::Builtin
                    || record
                        .work_mode
                        .validate_builtin_access(record.access_mode)
                        .is_err())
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
        if let ProcState::Waiting { pending_children } = &record.state
            && (record.kind != ProcKind::Agent
                || pending_children.iter().any(|child| {
                    self.procs
                        .records
                        .get(child)
                        .is_none_or(|row| row.spawned_by != Some(record.id))
                }))
        {
            return Err(invalid_snapshot("invalid waiting process lineage"));
        }
        if let Some(spawner) = record.spawned_by {
            let parent = self
                .procs
                .records
                .get(&spawner)
                .ok_or_else(|| invalid_snapshot("missing spawning process"))?;
            let parent_policy = self.policy(parent.instance())?;
            if parent.depth().checked_add(1) != Some(record.depth())
                || parent.budget.max_depth <= record.budget.max_depth
                || parent.budget.max_total_spawns <= record.budget.max_total_spawns
                || parent.budget.max_concurrent_children == 0
                || parent.budget.max_concurrent_children < record.budget.max_concurrent_children
                || parent.budget.max_turns < record.budget.max_turns
                || min_limit(parent.budget.max_cost_micros, record.budget.max_cost_micros)
                    != record.budget.max_cost_micros
                || min_limit(parent.budget.idle_ttl_secs, record.budget.idle_ttl_secs)
                    != record.budget.idle_ttl_secs
                || !policy.granted_caps.is_subset(&parent_policy.granted_caps)
                || policy.granted_caps.iter().any(|cap| {
                    !matches!(
                        cap,
                        Capability::Spawn | Capability::SendInput | Capability::KillProcess
                    )
                })
                || parent.kind != ProcKind::Agent
                || self
                    .session(parent.session_id)
                    .is_none_or(|session| session.workspace != registered.id)
                || !policy.operator_configured
                    && (parent.access_mode < record.access_mode
                        || parent.work_mode == WorkMode::Plan && record.work_mode != WorkMode::Plan)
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

fn min_limit(parent: Option<u64>, requested: Option<u64>) -> Option<u64> {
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
mod tests;
