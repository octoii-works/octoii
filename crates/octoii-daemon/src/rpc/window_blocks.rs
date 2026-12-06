use octoii_client::rpc::{
    AnchoredDraft, BlockTarget, MountedBlock, PaneRef, TerminalHistory, WindowError,
};
use octoii_core::{
    BlockKind, BlockRef, CallerPrincipal, DriverKind, GateError, Operation, ProcRef, SessionId,
    ViewerRole, WorkspaceRegistration,
};

use super::{ActiveTerminal, Attached, ProcManager, deliver, window_error};

type Result<T> = std::result::Result<T, WindowError>;

impl ProcManager {
    pub(crate) async fn terminal_history(
        &self,
        pane: &PaneRef,
        before_line: u64,
        limit: u16,
    ) -> Result<TerminalHistory> {
        let state = self.state.lock().await;
        let proc = state.kernel.proc(pane.owner)?;
        let kind = BlockKind::Terminal(proc.id);
        if pane.kind != kind || pane.block != BlockRef::for_kind(proc.session_id, &kind) {
            return Err(WindowError::PaneChanged);
        }
        state.kernel.authorize(
            &CallerPrincipal::human_root(),
            Operation::ReadProc(proc.instance()),
            self.now(),
        )?;
        let page = state
            .handle(proc.instance())
            .map_err(window_error)?
            .fetch_scrollback(before_line, usize::from(limit.clamp(1, 128)));
        Ok(TerminalHistory {
            lines: page.lines.into_iter().map(|row| row.text).collect(),
            next_before: page.next_before,
            truncated: page.truncated,
        })
    }
    pub(crate) async fn open_block(
        &self,
        principal: &CallerPrincipal,
        session: SessionId,
        target: BlockTarget,
    ) -> Result<MountedBlock> {
        if let BlockTarget::Browser(id) = &target {
            return self.open_preview(principal, session, id).await;
        }
        let state = self.state.lock().await;
        state
            .kernel
            .authorize(principal, Operation::UiOpen(session), self.now())?;
        state
            .kernel
            .session(session)
            .ok_or(GateError::UnknownSession)?;
        match target {
            BlockTarget::Artifact(id) => {
                state
                    .kernel
                    .authorize(principal, Operation::ReadArtifact(session), self.now())?;
                state
                    .store
                    .controlled_artifact(session, &id)
                    .await
                    .map_err(window_error)?
                    .ok_or(WindowError::UnknownBlock)
            }
            kind @ (BlockTarget::Terminal(_) | BlockTarget::Agent(_)) => {
                let (target, terminal) = match kind {
                    BlockTarget::Terminal(target) => (target, true),
                    BlockTarget::Agent(target) => (target, false),
                    _ => unreachable!(),
                };
                let instance = state
                    .resolve(principal, &target, Operation::ReadProc, self.now())
                    .map_err(window_error)?;
                let proc = state.kernel.proc(instance)?;
                if proc.session_id != session {
                    return Err(WindowError::UnknownBlock);
                }
                let available = if terminal {
                    matches!(proc.driver, DriverKind::Pty { .. })
                } else {
                    proc.driver.has_entries()
                };
                if !available {
                    return Err(WindowError::UnknownBlock);
                }
                let kind = if terminal {
                    BlockKind::Terminal(proc.id)
                } else {
                    BlockKind::Agent(proc.id)
                };
                state
                    .store
                    .controlled_proc_block(proc, kind)
                    .await
                    .map_err(window_error)
            }
            source @ (BlockTarget::Diff(_) | BlockTarget::File(_)) => {
                let (diff, render_file) = match source {
                    BlockTarget::Diff(diff) => (diff, false),
                    BlockTarget::File(file) => (file, true),
                    _ => unreachable!(),
                };
                let target = ProcRef::local(diff.proc.to_string());
                let instance = state
                    .resolve(principal, &target, Operation::ReadProc, self.now())
                    .map_err(window_error)?;
                let proc = state.kernel.proc(instance)?;
                if proc.session_id != session {
                    return Err(WindowError::UnknownBlock);
                }
                state
                    .store
                    .controlled_recording(proc, &diff, render_file)
                    .await
                    .map_err(window_error)?
                    .ok_or(WindowError::UnknownBlock)
            }
            BlockTarget::Scene(id) => state.read_scene(principal, session, &id, self.now()).await,
            BlockTarget::Browser(_) => unreachable!("Browser is resolved outside the state lock"),
        }
    }

    pub(crate) async fn follow_block(&self, active: ActiveTerminal) -> Result<MountedBlock> {
        let state = self.state.lock().await;
        let proc = state.kernel.proc(active.owner)?;
        state
            .store
            .controlled_proc_block(proc, BlockKind::Terminal(proc.id))
            .await
            .map_err(window_error)
    }

    pub(crate) async fn observe_pane(&self, pane: &PaneRef) -> Result<Attached> {
        self.attach_pane(pane, ViewerRole::Observer).await
    }

    pub(crate) async fn control_pane(&self, pane: &PaneRef) -> Result<Attached> {
        self.attach_pane(pane, ViewerRole::Controller).await
    }

    async fn attach_pane(&self, pane: &PaneRef, role: ViewerRole) -> Result<Attached> {
        let principal = CallerPrincipal::human_root();
        self.attach_resolved(principal.clone(), role, |state, authorize| {
            let proc = state.kernel.proc(pane.owner)?;
            let kind = BlockKind::Terminal(proc.id);
            if !matches!(proc.driver, DriverKind::Pty { .. })
                || pane.kind != kind
                || pane.block != BlockRef::for_kind(proc.session_id, &kind)
                || pane.recorded.is_some()
            {
                return Err(GateError::InvalidProcRef.into());
            }
            state
                .kernel
                .authorize(&principal, authorize(pane.owner), self.now())?;
            Ok(pane.owner)
        })
        .await
        .map_err(|error| match error {
            super::RpcError::Gate(GateError::InvalidProcRef) => WindowError::PaneChanged,
            super::RpcError::Gate(GateError::StaleInstance) if role == ViewerRole::Observer => {
                WindowError::PaneChanged
            }
            error => window_error(error),
        })
    }

    pub(crate) async fn send_anchored_draft(&self, draft: AnchoredDraft) -> Result<()> {
        let instance = draft.owner();
        let session = draft.pane.block.session_id;
        let comment = draft.comment.trim();
        if comment.len() > 16 * 1024
            || comment
                .chars()
                .any(|character| character.is_control() && character != '\n' && character != '\t')
        {
            return Err(GateError::InvalidRequest("invalid draft comment".into()).into());
        }
        let text = if comment.is_empty() {
            draft.excerpt.clone()
        } else {
            format!("{}\n\n{}", draft.excerpt, comment)
        };
        let handle = {
            let mut state = self.state.lock().await;
            let record = state
                .kernel
                .proc(instance)
                .map_err(|_| WindowError::DraftTargetUnavailable)?;
            if record.session_id != session || !record.state.accepts_input() {
                return Err(WindowError::DraftTargetUnavailable);
            }
            state.kernel.authorize(
                &CallerPrincipal::human_root(),
                Operation::SendProc(instance),
                self.now(),
            )?;
            let expected = if let Some(seq) = draft.message_seq {
                if !record.driver.has_entries() {
                    return Err(WindowError::UnknownBlock);
                }
                let markdown = state
                    .store
                    .recorded_message(record, seq)
                    .await
                    .map_err(window_error)?
                    .ok_or(WindowError::UnknownBlock)?;
                AnchoredDraft::cite_message(&draft.pane, seq, &markdown, draft.range)
            } else {
                let block = match (&draft.pane.kind, &draft.pane.recorded) {
                    (BlockKind::Artifact(id), None) => {
                        state.store.controlled_artifact(session, id).await
                    }
                    (BlockKind::Diff(_) | BlockKind::File(_), Some(diff))
                        if diff.proc == instance.proc_id =>
                    {
                        state
                            .store
                            .controlled_recording(
                                record,
                                diff,
                                matches!(draft.pane.kind, BlockKind::File(_)),
                            )
                            .await
                    }
                    _ => return Err(WindowError::UnknownBlock),
                }
                .map_err(window_error)?
                .ok_or(WindowError::UnknownBlock)?;
                AnchoredDraft::cite(&block, draft.range)
            }
            .ok_or(WindowError::UnknownBlock)?;
            if expected.owner() != instance
                || expected.pane.block != draft.pane.block
                || expected.pane.kind != draft.pane.kind
                || expected.excerpt != draft.excerpt
                || !state
                    .store
                    .verifies_cursor(session, &draft.pane.source_cursor)
                    .await
                    .map_err(window_error)?
            {
                return Err(WindowError::PaneChanged);
            }
            if !matches!(record.driver, DriverKind::Pty { .. }) {
                state
                    .refresh(instance, self.now())
                    .await
                    .map_err(window_error)?;
                return state
                    .start_structured_run(instance, &text, self.now(), false)
                    .await
                    .map_err(window_error);
            }
            state
                .handle(instance)
                .map_err(|_| WindowError::DraftTargetUnavailable)?
        };
        match deliver(&handle, &text).await.map_err(window_error)? {
            octoii_core::SendReceipt::Written => Ok(()),
            _ => Err(WindowError::DraftTargetUnavailable),
        }
    }

    pub(crate) async fn capture_workspace(
        &self,
        principal: &CallerPrincipal,
        pane: &PaneRef,
        include_terminal: bool,
    ) -> Result<Option<WorkspaceRegistration>> {
        let session = pane.block.session_id;
        let state = self.state.lock().await;
        if !matches!(pane.kind, BlockKind::Browser(_)) {
            state
                .kernel
                .authorize(principal, Operation::ReadArtifact(session), self.now())?;
        }
        state
            .kernel
            .authorize(principal, Operation::UiShot(session), self.now())?;
        state
            .kernel
            .authorize(principal, Operation::ReadSession(session), self.now())?;
        match pane.kind {
            BlockKind::Artifact(_)
            | BlockKind::Diff(_)
            | BlockKind::File(_)
            | BlockKind::Scene(_) => {}
            BlockKind::Browser(_) => {
                state.authorize_preview_pane(principal, pane, true, self.now())?
            }
            BlockKind::Agent(_) => {
                state
                    .kernel
                    .authorize(principal, Operation::ReadProc(pane.owner), self.now())?;
            }
            BlockKind::Terminal(_) if include_terminal => {
                state.kernel.authorize(
                    principal,
                    Operation::CaptureTerminal(session, pane.owner),
                    self.now(),
                )?;
            }
            _ => return Err(WindowError::CaptureUnavailable),
        }
        let proc = state.kernel.proc(pane.owner)?;
        if proc.session_id != session {
            return Err(WindowError::PaneChanged);
        }
        Ok(principal
            .is_human()
            .then(|| {
                state
                    .kernel
                    .session(session)
                    .and_then(|session| state.kernel.workspace(session.workspace))
                    .cloned()
            })
            .flatten())
    }
}
