use octoii_core::{
    IncompleteReason, InputCancellation, ProcState, ScreenSnapshot, SendReceipt,
    TerminalAttachmentId, TerminalFrame, TerminalMetadata, TerminalProgramState,
    TerminalProgramStatus, TerminalProgress, TerminalProgressState, TerminalRole,
};
use octoii_term::{AttachFrame, CancelReason, SendOutcome, TermState};

pub(in crate::exec) fn viewer_id(id: TerminalAttachmentId) -> octoii_term::ViewerId {
    octoii_term::ViewerId(id.0)
}

pub(crate) fn term_role(role: TerminalRole) -> octoii_term::ViewerRole {
    match role {
        TerminalRole::Observer => octoii_term::ViewerRole::Observer,
        TerminalRole::Controller => octoii_term::ViewerRole::Controller,
    }
}

pub(crate) fn screen(snapshot: octoii_term::vt::ScreenSnapshot) -> ScreenSnapshot {
    use octoii_term::vt::IncompleteReason as Why;
    ScreenSnapshot {
        cols: snapshot.cols,
        rows: snapshot.rows,
        alt_screen: snapshot.alt_screen,
        raw_offset: snapshot.raw_offset,
        visible_text: snapshot.visible_text,
        history_tail: snapshot.history_tail,
        incomplete_reason: snapshot.incomplete_reason.map(|reason| match reason {
            Why::AltScreen => IncompleteReason::AltScreen,
            Why::ReplayGap => IncompleteReason::ReplayGap,
            Why::ScreenGap => IncompleteReason::ScreenGap,
            Why::Busy => IncompleteReason::Busy,
        }),
    }
}

pub(crate) fn send_receipt(outcome: SendOutcome) -> SendReceipt {
    match outcome {
        SendOutcome::Written => SendReceipt::Written,
        SendOutcome::Cancelled(reason) => SendReceipt::Cancelled(match reason {
            CancelReason::ControlChanged => InputCancellation::ControlChanged,
            CancelReason::OwnerChanged => InputCancellation::OwnerChanged,
            CancelReason::Explicit => InputCancellation::Explicit,
            CancelReason::SecretInput => InputCancellation::SecretInput,
            CancelReason::ProcessExited => InputCancellation::ProcessExited,
        }),
        SendOutcome::PendingTimeout => SendReceipt::PendingTimeout,
    }
}

pub(crate) fn process_state(state: TermState) -> Option<ProcState> {
    match state {
        TermState::Running => None,
        TermState::Exited(exit) => Some(ProcState::Exited { code: exit.code }),
        TermState::Lost => Some(ProcState::Lost),
        TermState::Unknown => Some(ProcState::Unknown),
    }
}

pub(crate) fn frame(frame: AttachFrame) -> TerminalFrame {
    match frame {
        AttachFrame::Data {
            stream_offset,
            bytes,
        } => TerminalFrame::Data {
            stream_offset,
            bytes,
        },
        AttachFrame::ResyncRequired => TerminalFrame::ResyncRequired,
    }
}

pub(crate) fn metadata(handle: &octoii_term::TermHandle) -> TerminalMetadata {
    parsed_metadata(handle.meta())
}

pub(super) fn parsed_metadata(meta: octoii_term::vt::TermMeta) -> TerminalMetadata {
    use octoii_term::vt::{ProgramState, ProgressState};

    TerminalMetadata {
        status: meta.status.map(|status| TerminalProgramStatus {
            state: match status.state {
                ProgramState::Working => TerminalProgramState::Working,
                ProgramState::Blocked => TerminalProgramState::Blocked,
                ProgramState::Idle => TerminalProgramState::Idle,
                ProgramState::Done => TerminalProgramState::Done,
                ProgramState::Error => TerminalProgramState::Error,
            },
            summary: status
                .message
                .chars()
                .filter(|ch| !ch.is_control())
                .take(160)
                .collect(),
        }),
        cwd: meta.cwd_hint.filter(|cwd| {
            !cwd.is_empty() && cwd.len() <= 4096 && !cwd.chars().any(char::is_control)
        }),
        progress: meta.progress.map(|progress| TerminalProgress {
            state: match progress.state {
                ProgressState::Clear => TerminalProgressState::Clear,
                ProgressState::Normal => TerminalProgressState::Normal,
                ProgressState::Error => TerminalProgressState::Error,
                ProgressState::Indeterminate => TerminalProgressState::Indeterminate,
                ProgressState::Paused => TerminalProgressState::Paused,
            },
            percent: progress.progress,
        }),
    }
}

/// Implements the shared terminal surface on an already authenticated holder handle.
pub(crate) struct PtyTerminal<'a>(pub(crate) &'a octoii_term::TermHandle);

impl octoii_core::TerminalSurface for PtyTerminal<'_> {
    type Attachment = octoii_term::TerminalAttachment;
    type Error = octoii_term::TermError;

    async fn attach(
        &self,
        id: TerminalAttachmentId,
        role: TerminalRole,
    ) -> Result<Self::Attachment, Self::Error> {
        self.0.attach(viewer_id(id), term_role(role)).await
    }

    async fn detach(
        &self,
        id: TerminalAttachmentId,
        attachment_gen: u64,
    ) -> Result<(), Self::Error> {
        self.0.detach(viewer_id(id), attachment_gen).await
    }

    fn read_screen(&self, history_lines: usize) -> ScreenSnapshot {
        screen(self.0.read_screen(history_lines))
    }
}
