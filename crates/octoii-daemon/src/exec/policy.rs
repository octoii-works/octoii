//! Trusted adapters from resident execution arguments to declarative policy.

use std::path::Path;

use octoii_core::{
    CallerPrincipal, GateError, Operation, ProcId, ProcInstance, ProcRef, SessionId, SpawnRequest,
    WorkspaceRegistration,
};

use octoii_core::AccessMode;
use octoii_protocol::syscall::{Syscall, SyscallReply};

use crate::kernel_auth::config_policy::ConfigPolicy;

use super::{ExecContext, Result, StructuredProc};

impl ExecContext {
    pub(super) async fn configure_with_policy(
        &mut self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        access_mode: AccessMode,
        now_ms: u64,
    ) -> Result<SyscallReply> {
        self.ensure_writer()?;
        self.kernel
            .authorize(principal, Operation::ConfigureProc(target), now_ms)?;
        let workspace = self.policy_workspace(self.kernel.proc(target)?.session_id)?;
        self.ensure_policy_workspace(&workspace).await?;
        let policy = self.workspace_policy(&workspace)?;
        policy.check_tool("proc.configure", &[])?;
        policy.check_access(access_mode)?;

        let (_, delta) = self.kernel.stage(|tx| {
            tx.configure_builtin(principal, target, access_mode, now_ms)?;
            Ok(())
        })?;
        if !self.executions.driver(
            target,
            |driver| matches!(driver, Some(StructuredProc::Idle(session)) if !session.is_closed()),
        ) {
            return Err(GateError::InvalidTransition.into());
        }
        let record = self.kernel.proc(target)?;
        self.ensure_session_writer(record.session_id)?;
        self.checkout_generation(record.session_id)?;
        self.publish(delta).await?;
        Ok(SyscallReply::Ack)
    }

    pub(crate) fn policy_workspace(&self, session: SessionId) -> Result<WorkspaceRegistration> {
        let session = self
            .kernel
            .session(session)
            .ok_or(GateError::UnknownSession)?;
        self.kernel
            .workspace(session.workspace)
            .ok_or_else(|| GateError::UnknownWorkspace.into())
    }

    pub(crate) async fn ensure_policy_workspace(
        &self,
        workspace: &WorkspaceRegistration,
    ) -> Result<()> {
        self.config
            .ensure_workspace(&self.kernel, &self.store, workspace)
            .await
    }

    pub(crate) fn workspace_policy(
        &self,
        workspace: &WorkspaceRegistration,
    ) -> Result<ConfigPolicy> {
        if self.kernel.workspace(workspace.id).as_ref() != Some(workspace) {
            return Err(GateError::StaleWorkspace.into());
        }
        self.config.policies(Some(workspace))
    }

    pub(super) fn check_spawn_policy(
        &self,
        workspace: &WorkspaceRegistration,
        principal: &CallerPrincipal,
        request: &SpawnRequest,
        reserved: Option<ProcId>,
    ) -> Result<()> {
        let policy = self.workspace_policy(workspace)?;
        policy.check_access(request.access_mode)?;
        self.kernel
            .inspect(|kernel| policy.check_children(kernel, principal, reserved))?;
        check_spawn_tool(&policy, workspace, &request.program, &request.args)
    }

    pub(crate) async fn check_proc_policy(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        operation: Operation,
        tool: &str,
        paths: &[&str],
    ) -> Result<()> {
        self.kernel
            .authorize(principal, operation, self.clock.now_ms())?;
        let session = self.kernel.proc(target)?.session_id;
        let workspace = self.policy_workspace(session)?;
        self.ensure_policy_workspace(&workspace).await?;
        self.kernel
            .authorize(principal, operation, self.clock.now_ms())?;
        if self.kernel.proc(target)?.session_id != session {
            return Err(GateError::StaleInstance.into());
        }
        self.workspace_policy(&workspace)?.check_tool(tool, paths)
    }
}

/// Only executable and argument paths cross this adapter, never environment values.
pub(crate) fn check_spawn_tool(
    policy: &ConfigPolicy,
    workspace: &WorkspaceRegistration,
    program: &str,
    args: &[String],
) -> Result<()> {
    let mut paths = Vec::new();
    for argument in std::iter::once(program).chain(args.iter().map(String::as_str)) {
        let path = argument
            .strip_prefix("--")
            .and_then(|argument| argument.split_once('=').map(|(_, value)| value))
            .unwrap_or(argument);
        if path.is_empty() || path.starts_with('-') {
            continue;
        }
        paths.push(path.to_owned());
        let path = Path::new(path);
        if path.is_relative() {
            paths.push(workspace.root.join(path).to_string_lossy().into_owned());
        } else if let Ok(relative) = path.strip_prefix(&workspace.root) {
            paths.push(relative.to_string_lossy().into_owned());
        }
    }
    let paths: Vec<_> = paths.iter().map(String::as_str).collect();
    policy.check_tool("proc.spawn", &paths)
}

impl ExecContext {
    pub(crate) async fn check_schedule_policy(&self, session: Option<SessionId>) -> Result<()> {
        if let Some(session) = session {
            let workspace = self.policy_workspace(session)?;
            self.ensure_policy_workspace(&workspace).await?;
            self.workspace_policy(&workspace)?
                .check_tool("schedule.request", &[])
        } else {
            self.config
                .policies(None)?
                .check_tool("schedule.request", &[])
        }
    }

    pub(super) async fn check_session_tool(
        &self,
        principal: &CallerPrincipal,
        session: Option<SessionId>,
        tool: &str,
        paths: &[&str],
    ) -> Result<()> {
        let session = session.or_else(|| principal.proc_claims().map(|claims| claims.session));
        let workspace = session
            .map(|session| self.policy_workspace(session))
            .transpose()?;
        if let Some(workspace) = &workspace {
            self.ensure_policy_workspace(workspace).await?;
            self.workspace_policy(workspace)?.check_tool(tool, paths)
        } else {
            self.config.policies(None)?.check_tool(tool, paths)
        }
    }

    pub(super) async fn check_ref_tool(
        &self,
        principal: &CallerPrincipal,
        reference: &ProcRef,
        operation: fn(ProcInstance) -> Operation,
        tool: &str,
    ) -> Result<ProcInstance> {
        let target = self.resolve(principal, reference, operation, self.clock.now_ms())?;
        self.check_proc_policy(
            principal,
            target,
            operation(target),
            tool,
            &[&reference.handle],
        )
        .await?;
        if self.resolve(principal, reference, operation, self.clock.now_ms())? != target {
            return Err(GateError::StaleInstance.into());
        }
        Ok(target)
    }

    pub(super) async fn check_dispatch_policy(
        &self,
        principal: &CallerPrincipal,
        syscall: &Syscall,
    ) -> Result<()> {
        use octoii_protocol::peer::PeerRequest;

        match syscall {
            Syscall::List { session } => {
                self.check_session_tool(principal, *session, "proc.list", &[])
                    .await?
            }
            Syscall::Get { target } => {
                self.check_ref_tool(principal, target, Operation::ReadProc, "proc.status")
                    .await?;
            }
            Syscall::ReadWorktreeDiff { target } => {
                self.check_ref_tool(principal, target, Operation::ReadProc, "proc.read")
                    .await?;
            }
            Syscall::PtySnapshots { target, .. } => {
                self.check_proc_policy(
                    principal,
                    *target,
                    Operation::ReadProc(*target),
                    "proc.read",
                    &[],
                )
                .await?
            }
            Syscall::Keys { target, .. } => {
                self.check_proc_policy(
                    principal,
                    *target,
                    Operation::ControlProc(*target),
                    "proc.send",
                    &[],
                )
                .await?
            }
            Syscall::SetOwner { target, .. } | Syscall::Resize { target, .. } => {
                self.check_proc_policy(
                    principal,
                    *target,
                    Operation::ControlProc(*target),
                    "proc.attach",
                    &[],
                )
                .await?
            }
            Syscall::ProcPause { target } | Syscall::ProcResume { target } => {
                self.check_proc_policy(
                    principal,
                    *target,
                    Operation::ControlProc(*target),
                    "proc.stop",
                    &[],
                )
                .await?
            }
            Syscall::ProcClaimSize { target, .. } | Syscall::ProcReleaseSize { target, .. } => {
                self.check_proc_policy(
                    principal,
                    *target,
                    Operation::ReadProc(*target),
                    "proc.attach",
                    &[],
                )
                .await?
            }
            Syscall::SessionFsRead { session, .. } => {
                self.kernel.authorize(
                    principal,
                    Operation::ReadSession(*session),
                    self.clock.now_ms(),
                )?;
                self.check_session_tool(principal, Some(*session), "session.read", &[])
                    .await?;
            }
            Syscall::ExecuteProc { .. } => {
                self.check_session_tool(principal, None, "proc.execute", &[])
                    .await?
            }
            Syscall::SessionList | Syscall::WorkspaceList => {
                self.check_session_tool(principal, None, "session.list", &[])
                    .await?
            }
            Syscall::SessionRead { session } => {
                self.kernel.authorize(
                    principal,
                    Operation::ReadSession(*session),
                    self.clock.now_ms(),
                )?;
                self.check_session_tool(principal, Some(*session), "session.read", &[])
                    .await?;
            }
            Syscall::Peer { request } => {
                let (tool, operation) = match request {
                    PeerRequest::List => ("peer.list", Operation::ReadPeers),
                    PeerRequest::Status { .. } => ("peer.status", Operation::ReadPeers),
                    PeerRequest::Change(_) => ("peer.request", Operation::RequestPeerChange),
                };
                self.kernel
                    .authorize(principal, operation, self.clock.now_ms())?;
                self.check_session_tool(principal, None, tool, &[]).await?;
            }
            _ => {}
        }
        Ok(())
    }
}
