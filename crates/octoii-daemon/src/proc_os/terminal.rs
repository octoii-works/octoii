use octoii_core::proc_kernel::{
    IncompleteReason, InputCancellation, ProcState, ScreenSnapshot, SendReceipt, TerminalFrame,
    ViewerRole,
};
use octoii_term::{AttachFrame, CancelReason, SendOutcome, TermState};

pub(super) fn term_role(role: ViewerRole) -> octoii_term::ViewerRole {
    match role {
        ViewerRole::Observer => octoii_term::ViewerRole::Observer,
        ViewerRole::Controller => octoii_term::ViewerRole::Controller,
    }
}

pub(super) fn screen(snapshot: octoii_term::vt::ScreenSnapshot) -> ScreenSnapshot {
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

pub(super) fn send_receipt(outcome: SendOutcome) -> SendReceipt {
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

pub(super) fn process_state(state: TermState) -> Option<ProcState> {
    match state {
        TermState::Running => None,
        TermState::Exited(exit) => Some(ProcState::Exited { code: exit.code }),
        TermState::Lost => Some(ProcState::Lost),
        TermState::Unknown => Some(ProcState::Unknown),
    }
}

pub(super) fn frame(frame: AttachFrame) -> TerminalFrame {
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
