use std::collections::BTreeSet;

use octoii_core::{
    AccessMode, CallerPrincipal, GateError, HostId, HostProfile, Kernel, Operation, ProcRecord,
    SessionRecord, WorkspaceRegistration,
};
use octoii_protocol::overview::{OverviewEvent, OverviewSnapshot};

use super::{ProcManager, Result};

fn sessions(core: &Kernel, caller: &CallerPrincipal, now: u64) -> Vec<SessionRecord> {
    core.sessions()
        .filter(|row| {
            core.authorize(caller, Operation::ReadSession(row.id), now)
                .is_ok()
        })
        .cloned()
        .collect()
}

fn workspaces(
    core: &Kernel,
    caller: &CallerPrincipal,
    sessions: &[SessionRecord],
) -> Vec<WorkspaceRegistration> {
    let permitted: BTreeSet<_> = sessions.iter().map(|session| session.workspace).collect();
    core.workspaces()
        .filter(|row| caller.is_human() || permitted.contains(&row.id))
        .cloned()
        .collect()
}

impl ProcManager {
    pub(super) fn session_list(&self, caller: &CallerPrincipal) -> Result<Vec<SessionRecord>> {
        self.kernel.inspect(|core| {
            let now = self.now();
            core.authorize(caller, Operation::ListSessions, now)?;
            Ok(sessions(core, caller, now))
        })
    }

    pub(super) fn workspace_list(
        &self,
        caller: &CallerPrincipal,
    ) -> Result<Vec<WorkspaceRegistration>> {
        self.kernel.inspect(|core| {
            let now = self.now();
            core.authorize(caller, Operation::ListSessions, now)?;
            Ok(workspaces(core, caller, &sessions(core, caller, now)))
        })
    }

    pub(crate) async fn overview(&self, caller: &CallerPrincipal) -> Result<OverviewSnapshot> {
        self.check_overview(caller)?;
        let endpoint = self.state.mesh_endpoint.get();
        let directory = self.state.host_directory.get();
        let local = self.kernel.host();
        let profiles = tokio::task::spawn_blocking(move || {
            let mut profiles: Vec<_> = directory
                .contacts()
                .into_iter()
                .filter_map(|contact| {
                    let mut profile = contact.profile;
                    if profile.host_id != local
                        && !endpoint
                            .as_ref()
                            .is_some_and(|endpoint| endpoint.enrolled(profile.host_id))
                    {
                        return None;
                    }
                    profile.online = profile.host_id == local
                        || endpoint
                            .as_ref()
                            .is_some_and(|endpoint| endpoint.connected(profile.host_id));
                    Some(profile)
                })
                .collect();
            if !profiles.iter().any(|profile| profile.host_id == local) {
                profiles.push(endpoint.as_ref().map_or_else(
                    || local_profile(local),
                    |endpoint| endpoint.default_profile(),
                ));
            }
            profiles.sort_unstable_by_key(|profile| profile.host_id);
            profiles
        })
        .await
        .map_err(crate::store::host_error)?;
        let list_procs = self
            .state
            .check_session_tool(caller, None, "proc.list", &[])
            .await
            .is_ok();
        self.state
            .check_session_tool(caller, None, "session.list", &[])
            .await?;
        self.kernel.inspect(|core| {
            let now = self.now();
            core.authorize(caller, Operation::ListSessions, now)?;
            let sessions = sessions(core, caller, now);
            let workspaces = workspaces(core, caller, &sessions);
            let visible: BTreeSet<_> = sessions.iter().map(|session| session.id).collect();
            let mut procs = Vec::new();
            if list_procs
                && core
                    .authorize(caller, Operation::ListProcesses, now)
                    .is_ok()
            {
                procs.extend(
                    core.processes()
                        .filter(|record| {
                            visible.contains(&record.session_id)
                                && core
                                    .authorize(caller, Operation::ReadProc(record.instance()), now)
                                    .is_ok()
                        })
                        .cloned(),
                );
            }
            let hosts = profiles
                .into_iter()
                .filter(|profile| {
                    caller.is_human()
                        || profile.host_id == local
                        || procs.iter().any(|record| record.host == profile.host_id)
                })
                .collect();
            Ok(OverviewSnapshot {
                local_host: local,
                hosts,
                workspaces,
                sessions,
                procs,
            })
        })
    }

    pub(crate) fn check_overview(&self, caller: &CallerPrincipal) -> Result<()> {
        self.kernel
            .authorize(caller, Operation::ListSessions, self.now())
            .map_err(Into::into)
    }

    pub(crate) fn check_overview_event(
        &self,
        caller: &CallerPrincipal,
        event: &OverviewEvent,
    ) -> Result<()> {
        if caller.is_human() {
            return Ok(());
        }
        self.kernel.inspect(|core| {
            let now = self.now();
            let allowed = |op| core.authorize(caller, op, now).is_ok();
            let session = |row: &SessionRecord| allowed(Operation::ReadSession(row.id));
            let workspace = |row: &WorkspaceRegistration| {
                core.workspace(row.id) == Some(row)
                    && core.sessions().any(|s| s.workspace == row.id && session(s))
            };
            let proc = |row: &ProcRecord| {
                allowed(Operation::ReadSession(row.session_id))
                    && allowed(Operation::ReadProc(row.instance()))
            };
            let host = |row: &HostProfile| {
                row.host_id == core.host()
                    || core.processes().any(|p| p.host == row.host_id && proc(p))
            };
            core.authorize(caller, Operation::ListSessions, now)?;
            let visible = match event {
                OverviewEvent::Snapshot(view) => {
                    view.workspaces.iter().all(workspace)
                        && view.sessions.iter().all(session)
                        && view.procs.iter().all(proc)
                        && view.hosts.iter().all(host)
                }
                OverviewEvent::WorkspaceUpdated(row) => workspace(row),
                OverviewEvent::SessionUpdated(row) => session(row),
                OverviewEvent::ProcUpdated(row) => proc(row),
                OverviewEvent::HostUpdated(row) => host(row),
                OverviewEvent::WorkspaceRemoved(_) | OverviewEvent::ResyncRequired => true,
            };
            visible
                .then_some(())
                .ok_or_else(|| GateError::Unauthorized.into())
        })
    }
}

fn local_profile(host_id: HostId) -> HostProfile {
    HostProfile {
        host_id,
        name: format!("host-{}", &host_id.to_string()[..12]),
        os: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
        tags: Vec::new(),
        repos: Vec::new(),
        online: true,
        ceiling: AccessMode::ReadOnly,
        updated_at_ms: 0,
    }
}
