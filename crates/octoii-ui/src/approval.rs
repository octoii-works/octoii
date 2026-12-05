//! Embeddable approval screen for a paired mobile Session.

use std::{cell::Cell, rc::Rc};

use octara::prelude::*;
use octoii_client::projection::{ApprovalActivity, ApprovalSnapshot, PendingState};
use octoii_core::proc_kernel::{ApprovalRequest, SessionId};

/// The iOS host provides verified reads and reports when it is using its local replica.
#[derive(Clone, Default, Eq, PartialEq)]
pub enum ApprovalPresentation {
    #[default]
    Loading,
    Ready(ApprovalSnapshot),
    Cached(ApprovalSnapshot),
    Unavailable,
}

impl ApprovalPresentation {
    fn snapshot(&self) -> Option<&ApprovalSnapshot> {
        match self {
            Self::Ready(snapshot) | Self::Cached(snapshot) => Some(snapshot),
            Self::Loading | Self::Unavailable => None,
        }
    }

    fn notice(&self) -> &'static str {
        match self {
            Self::Loading => "Loading approvals…",
            Self::Ready(snapshot) if snapshot.activity.is_empty() => "No approval activity",
            Self::Ready(_) => "",
            Self::Cached(_) => "Offline · Showing verified activity on this device",
            Self::Unavailable => "Approval activity unavailable",
        }
    }
}

type WindowMount = (WindowId, Signal<ApprovalPresentation>);

/// A single approval screen bound to one Session. The host owns transport, pairing,
/// biometric confirmation and all Inbox writes.
#[derive(Clone)]
pub struct ApprovalMount {
    session: SessionId,
    window: Rc<Cell<Option<WindowMount>>>,
}

impl ApprovalMount {
    pub fn new(session: SessionId) -> Self {
        Self {
            session,
            window: Rc::default(),
        }
    }

    /// Publish a verified result on the Octara host thread.
    pub fn update(
        &self,
        app: &mut App,
        window: WindowId,
        mut presentation: ApprovalPresentation,
    ) -> Result<(), AppError> {
        let Some((_, signal)) = self.window.get().filter(|(id, _)| *id == window) else {
            return Ok(());
        };
        if presentation
            .snapshot()
            .is_some_and(|snapshot| snapshot.session.id != self.session)
        {
            presentation = ApprovalPresentation::Unavailable;
        }
        app.update_window(window, |w| {
            w.set_if_changed(signal, presentation);
        })
    }

    /// Mount within an iOS navigation surface. Mount once for this Session page.
    pub fn view(&self, b: &mut BuildCx<'_>) -> El {
        let state = b.signal(ApprovalPresentation::Loading);
        let mounted = (b.window(), state);
        self.window.set(Some(mounted));
        let window = self.window.clone();
        b.on_cleanup(move |_| {
            if window.get() == Some(mounted) {
                window.set(None);
            }
        });
        let activity = b.derive_list(move |r| {
            r.with(state, |state| {
                state.snapshot().map_or_else(Vec::new, |snapshot| {
                    snapshot
                        .activity
                        .iter()
                        .map(|approval| (approval.key, *approval))
                        .collect()
                })
            })
        });
        vstack()
            .fill()
            .padding(Edges::all(20.))
            .spacing(12.)
            .background(ColorToken::Canvas)
            .child(
                text("Approvals")
                    .font(Font::Title2)
                    .semantic_role(SemanticRole::Heading),
            )
            .child(
                text(move |r: &mut ReadCx<'_>| {
                    r.with(state, |state| {
                        state
                            .snapshot()
                            .map(|snapshot| snapshot.session.title.clone())
                            .unwrap_or_default()
                    })
                })
                .font(Font::Subheadline)
                .foreground(ColorToken::LabelSecondary),
            )
            .child(show(
                move |r| r.with(state, |state| !state.notice().is_empty()),
                move |_| {
                    text(move |r: &mut ReadCx<'_>| r.with(state, ApprovalPresentation::notice))
                        .test_id("mobile-approval-notice")
                        .font(Font::Subheadline)
                        .foreground(ColorToken::LabelSecondary)
                },
            ))
            .child(
                vstack()
                    .expand()
                    .scroll(Axis::Vertical)
                    .spacing(8.)
                    .child(each(activity, move |_, _, approval| {
                        vstack()
                            .spacing(4.)
                            .padding(Edges::all(12.))
                            .background(ColorToken::Surface)
                            .child(
                                text(move |r: &mut ReadCx<'_>| short_id(r.get(approval)))
                                    .font(Font::Caption)
                                    .foreground(ColorToken::LabelSecondary),
                            )
                            .child(
                                text(move |r: &mut ReadCx<'_>| {
                                    approval_label(r.get(approval).state)
                                })
                                .font(Font::Headline)
                                .test_id("mobile-approval-state"),
                            )
                            .child(
                                text(move |r: &mut ReadCx<'_>| approval_detail(r.get(approval)))
                                    .font(Font::Subheadline)
                                    .foreground(ColorToken::LabelSecondary),
                            )
                    })),
            )
    }
}

/// Octara entry point for a mobile approval window. Native shell and services are host-owned.
pub fn app(mount: ApprovalMount) -> AppDefinition {
    AppDefinition::new().window(WindowDefinition::new(WindowOptions::default(), move |b| {
        let viewport = b.viewport();
        vstack()
            .fill()
            .background(ColorToken::Canvas)
            .style_with(move |r, style| {
                let layout = r.get(viewport);
                let safe = layout.safe_bounds();
                style.padding(Edges {
                    top: Some(Length::Px(safe.y)),
                    right: Some(Length::Px(layout.size.width - safe.right())),
                    bottom: Some(Length::Px(layout.size.height - safe.bottom())),
                    left: Some(Length::Px(safe.x)),
                })
            })
            .child(mount.view(b))
    }))
}

/// Place in the trusted review surface before handing off to device confirmation.
/// The host supplies the canonical request from `DeviceApprover::review`.
pub fn review_content(request: &ApprovalRequest) -> View {
    vstack()
        .min_height(0.)
        .spacing(12.)
        .child(
            text("Review Proc input")
                .font(Font::Headline)
                .semantic_role(SemanticRole::Heading),
        )
        .child(
            text(format!(
                "Process {} · instance {}",
                request.ticket.target.proc_id, request.ticket.target.instance_gen
            ))
            .font(Font::Caption)
            .foreground(ColorToken::LabelSecondary),
        )
        .child(
            vstack()
                .min_height(0.)
                .overflow_x(Overflow::Scroll)
                .scroll(Axis::Vertical)
                .child(
                    text(request.text.clone())
                        .sensitive()
                        .test_id("mobile-approval-review-input"),
                ),
        )
        .into_view()
}

fn short_id(approval: ApprovalActivity) -> String {
    let id = u32::from_be_bytes(
        approval.key.id.0[..4]
            .try_into()
            .expect("fixed approval ID"),
    );
    format!("Approval {id:08x}")
}

pub(crate) const APPROVAL_STATES: [PendingState; 7] = [
    PendingState::PendingHost,
    PendingState::Expired,
    PendingState::Accepted,
    PendingState::Rejected,
    PendingState::Executed,
    PendingState::Failed,
    PendingState::Unknown,
];

pub(crate) fn approval_label(state: PendingState) -> &'static str {
    match state {
        PendingState::PendingHost => "Pending host",
        PendingState::Expired => "Expired",
        PendingState::Accepted => "Accepted",
        PendingState::Rejected => "Rejected",
        PendingState::Executed => "Executed",
        PendingState::Failed => "Failed",
        PendingState::Unknown => "Unknown",
    }
}

fn approval_detail(approval: ApprovalActivity) -> &'static str {
    match approval.state {
        PendingState::PendingHost => "Waiting for the host to review this approval.",
        PendingState::Expired if !approval.settled_by_host => {
            "The approval deadline passed. Waiting for the host receipt."
        }
        PendingState::Expired => "The host recorded that this approval expired.",
        PendingState::Accepted => "The host accepted the approval. Execution is pending.",
        PendingState::Rejected => "The host rejected this approval.",
        PendingState::Executed => "The host confirmed execution.",
        PendingState::Failed => "The host reported that execution failed.",
        PendingState::Unknown => "The host could not verify the execution outcome.",
    }
}

#[cfg(test)]
mod tests {
    use octara_inspect::HeadlessDriver;
    use octoii_client::projection::ApprovalKey;
    use octoii_core::proc_kernel::{DispatchId, HostId, SessionRecord, WorkspaceId};

    use super::*;

    #[test]
    fn unavailable_or_foreign_projection_removes_previously_visible_activity() {
        let mount = ApprovalMount::new(SessionId([1; 16]));
        let mut driver = HeadlessDriver::default();
        let window = driver.launch(app(mount.clone())).unwrap()[0];
        let snapshot = ApprovalSnapshot {
            session: SessionRecord {
                id: mount.session,
                workspace: WorkspaceId([2; 16]),
                title: "Review".into(),
                created_ms: 1,
            },
            activity: vec![ApprovalActivity {
                key: ApprovalKey {
                    sender: HostId([3; 32]),
                    id: DispatchId([4; 16]),
                },
                state: PendingState::PendingHost,
                settled_by_host: false,
            }],
        };
        let mut foreign = snapshot.clone();
        foreign.session.id = SessionId([5; 16]);
        for unavailable in [
            ApprovalPresentation::Ready(foreign),
            ApprovalPresentation::Unavailable,
        ] {
            mount
                .update(
                    driver.app_mut(),
                    window,
                    ApprovalPresentation::Cached(snapshot.clone()),
                )
                .unwrap();
            let tree = driver.app().runtime().window(window).unwrap().tree();
            let [state] = tree.test_ids("mobile-approval-state") else {
                panic!("missing approval")
            };
            assert_eq!(tree.text(*state).unwrap().text.as_ref(), "Pending host");
            mount.update(driver.app_mut(), window, unavailable).unwrap();
            let tree = driver.app().runtime().window(window).unwrap().tree();
            assert!(tree.test_ids("mobile-approval-state").is_empty());
            let [notice] = tree.test_ids("mobile-approval-notice") else {
                panic!("missing read error")
            };
            assert_eq!(
                tree.text(*notice).unwrap().text.as_ref(),
                "Approval activity unavailable"
            );
        }
    }
}
