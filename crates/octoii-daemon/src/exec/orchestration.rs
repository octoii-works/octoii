//! Typed orchestration operations on the resident's existing Proc and Mailbox paths.

use std::path::Path;

use octoii_core::{
    CallerPrincipal, Cascade, ContextMode, DriverKind, EnvelopeKind, EnvelopeSender,
    ExecutorEntrance, GateError, Operation, ProcInstance, ProcIsolation, ProcKind, ProcTarget,
    SessionId, SpawnRequest,
};
use octoii_protocol::{
    orchestration::{
        Brief, MAX_STOP_RECEIPT_PROCS, ProcSpawnReply, ProcSpawnRequest, ProcStopReply,
        ProcStopRequest,
    },
    syscall::SyscallReply,
};
use tokio::sync::oneshot;

use crate::kernel_auth::config_policy::{approved_tool, with_approved_tool};

use super::{ExecContext, ProcManager, Result, Start, host_error};

impl ExecContext {
    pub(super) fn resolve_orchestration_target(
        &self,
        caller: &CallerPrincipal,
        target: &ProcTarget,
        operation: fn(ProcInstance) -> Operation,
        now: u64,
    ) -> Result<ProcInstance> {
        match target {
            ProcTarget::Exact(instance) => {
                self.kernel.authorize(caller, operation(*instance), now)?;
                Ok(*instance)
            }
            ProcTarget::Ref(reference) => self.resolve(caller, reference, operation, now),
        }
    }

    pub(super) fn orchestration_source(
        &self,
        caller: &CallerPrincipal,
        context: &ContextMode,
        now: u64,
    ) -> Result<Option<ProcInstance>> {
        let source = match context {
            ContextMode::Fresh => None,
            ContextMode::Resume { from }
            | ContextMode::Fork { from, .. }
            | ContextMode::Handoff { from, .. } => Some(from),
        };
        source
            .map(|from| self.resolve(caller, from, Operation::ReadProc, now))
            .transpose()
    }

    pub(super) async fn spawn_from_brief(
        &mut self,
        caller: &CallerPrincipal,
        session: SessionId,
        request: ProcSpawnRequest,
        source: Option<ProcInstance>,
        socket: &Path,
        accepted: oneshot::Sender<octoii_core::ProcRecord>,
    ) -> Result<()> {
        let access_mode = match request.access_mode {
            Some(mode) => mode,
            None => caller
                .proc_claims()
                .map(|claims| {
                    self.kernel
                        .proc(claims.instance)
                        .map(|record| record.access_mode)
                })
                .transpose()?
                .map_or_else(Default::default, |current| {
                    octoii_core::AccessMode::Ask.min(current)
                }),
        };
        let spec = SpawnRequest {
            kind: ProcKind::Agent,
            profile: request.profile,
            driver: request.driver.clone().unwrap_or(DriverKind::Builtin),
            name: request.name,
            budget: request.budget,
            isolation: request.isolation,
            context: request.context,
            access_mode,
            ..SpawnRequest::default()
        };
        let start = Start::Orchestration {
            session,
            driver: request.driver,
            model: request.model,
            source,
            brief: request.brief,
            accepted,
        };
        self.spawn(caller, start, spec, socket, self.clock.now_ms())
            .await?;
        Ok(())
    }
    pub(super) async fn commit_start_brief(
        &self,
        caller: &CallerPrincipal,
        session: SessionId,
        target: ProcInstance,
        brief: Brief,
    ) -> Result<()> {
        use crate::store::mailbox::MailboxInput;

        self.authorize_mailbox_artifacts(caller, session, &brief.artifacts)
            .await?;
        self.kernel.authorize(
            caller,
            Operation::CreateExecutor(ExecutorEntrance::Spawn(session)),
            self.clock.now_ms(),
        )?;
        self.ensure_session_writer(session)?;
        let from = caller
            .proc_claims()
            .map_or(EnvelopeSender::Human, |claims| {
                EnvelopeSender::Proc(claims.instance)
            });
        self.store
            .append_mailbox(
                session,
                target,
                MailboxInput {
                    from,
                    kind: EnvelopeKind::Message,
                    body: brief.text,
                    artifacts: brief.artifacts,
                    correlation: None,
                    created_ms: self.clock.now_ms(),
                    effect: None,
                },
                None,
            )
            .await?;
        Ok(())
    }
}

impl ProcManager {
    pub(super) async fn spawn_orchestration(
        &self,
        caller: &CallerPrincipal,
        session: SessionId,
        request: ProcSpawnRequest,
    ) -> Result<ProcSpawnReply> {
        self.kernel.authorize(
            caller,
            Operation::CreateExecutor(ExecutorEntrance::Spawn(session)),
            self.now(),
        )?;
        request.validate_for_session(session).map_err(invalid)?;
        let mut state = self.state.clone();
        let source = state.orchestration_source(caller, &request.context, self.now())?;
        let caller = caller.clone();
        let socket = self.socket.clone();
        let (accepted, receipt) = oneshot::channel();
        let owner = tokio::task::spawn_local(with_approved_tool(approved_tool(), async move {
            state
                .spawn_from_brief(&caller, session, request, source, &socket, accepted)
                .await
        }));
        let record = match receipt.await {
            Ok(record) => record,
            Err(_) => {
                owner.await.map_err(host_error)??;
                return Err(GateError::InvalidTransition.into());
            }
        };
        let instance = record.instance();
        Ok(ProcSpawnReply {
            instance,
            display_ref: record.display_ref,
            worktree_branch: matches!(record.isolation, ProcIsolation::Worktree { .. })
                .then(|| crate::worktree::owned_branch(instance)),
        })
    }

    pub(super) async fn stop_orchestration(
        &self,
        caller: &CallerPrincipal,
        request: ProcStopRequest,
    ) -> Result<ProcStopReply> {
        request.validate().map_err(invalid)?;
        let instance = self.state.resolve_orchestration_target(
            caller,
            &request.target,
            Operation::KillProc,
            self.now(),
        )?;
        let paths = match &request.target {
            ProcTarget::Ref(reference) => vec![reference.handle.as_str()],
            ProcTarget::Exact(_) => Vec::new(),
        };
        self.state
            .check_proc_policy(
                caller,
                instance,
                Operation::KillProc(instance),
                "proc.stop",
                &paths,
            )
            .await?;
        let cascade = if request.cascade {
            Cascade::All
        } else {
            Cascade::No
        };
        let SyscallReply::Stopped(mut stopped) = self.stop_proc(caller, instance, cascade).await?
        else {
            return Err(GateError::InvalidTransition.into());
        };
        let total_stopped = stopped.len() as u64;
        stopped.truncate(MAX_STOP_RECEIPT_PROCS);
        Ok(ProcStopReply {
            stopped,
            total_stopped,
        })
    }
}

fn invalid(error: octoii_protocol::orchestration::OrchestrationError) -> GateError {
    GateError::InvalidRequest(error.to_string())
}
