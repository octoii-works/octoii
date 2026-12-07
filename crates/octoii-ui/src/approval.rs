//! Embeddable approval screen for a paired mobile Session.

use std::{cell::Cell, rc::Rc};

use octara::prelude::*;
use octoii_client::projection::{ApprovalActivity, ApprovalSnapshot, PendingState};
use octoii_core::{ApprovalRequest, SessionId};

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

#[derive(Clone, Copy, PartialEq)]
struct ApprovalBinding {
    window: WindowId,
    presentation: Signal<ApprovalPresentation>,
    confirmation: Signal<Option<HostSecuritySurface>>,
}

/// A single approval screen bound to one Session. The host owns transport, pairing,
/// explicit confirmation, any optional biometrics, and all Inbox writes.
#[derive(Clone)]
pub struct ApprovalMount {
    session: SessionId,
    window: Rc<Cell<Option<ApprovalBinding>>>,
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
        let Some(binding) = self.window.get().filter(|binding| binding.window == window) else {
            return Ok(());
        };
        if presentation
            .snapshot()
            .is_some_and(|snapshot| snapshot.session.id != self.session)
        {
            presentation = ApprovalPresentation::Unavailable;
        }
        app.update_window(window, |w| {
            if matches!(presentation, ApprovalPresentation::Unavailable) {
                w.set_if_changed(binding.confirmation, None);
            }
            w.set_if_changed(binding.presentation, presentation);
        })
    }

    /// Opens a review for the verified request supplied by the paired host.
    /// The host callback can submit the reviewed intent through DeviceApprover.
    /// The authoritative receipt still arrives through the Session projection.
    pub fn request_confirmation(
        &self,
        app: &mut App,
        window: WindowId,
        request: ApprovalRequest,
        confirm: impl Fn(&mut WriteCx<'_>, &ApprovalRequest) + 'static,
    ) -> Result<bool, AppError> {
        let Some(binding) = self.window.get().filter(|binding| binding.window == window) else {
            return Ok(false);
        };
        if request.ticket.session != self.session || !request.matches_ticket() {
            return Ok(false);
        }
        let request = Rc::new(request);
        let content = request.clone();
        let surface = HostSecuritySurface::confirmation_content(
            move || review_content(&content),
            move |w| {
                confirm(w, &request);
                w.set(binding.confirmation, None);
            },
        );
        app.update_window(window, |w| {
            if w.with(binding.confirmation, Option::is_some) {
                return false;
            }
            w.set(binding.confirmation, Some(surface));
            true
        })
    }

    /// Mount within an iOS navigation surface. Mount once for this Session page.
    pub fn view(&self, b: &mut BuildCx<'_>) -> El {
        let state = b.signal(ApprovalPresentation::Loading);
        let confirmation = b.signal(None);
        let mounted = ApprovalBinding {
            window: b.window(),
            presentation: state,
            confirmation,
        };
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
        let root = vstack()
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
                    .scroll_policy(crate::design::tokens::CLAMPED_SCROLL_Y)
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
            );
        security_sheet(root, b, confirmation)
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
                .scroll_policy(crate::design::tokens::CLAMPED_SCROLL_Y)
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

/// Local-only UI supplied by the trusted host for a security interaction.
///
/// The host owns the request's lifecycle and result. This type has no wire representation.
#[derive(Clone)]
pub struct HostSecuritySurface {
    render: Rc<dyn Fn(&mut BuildCx<'_>) -> View>,
}

impl HostSecuritySurface {
    pub fn new<V: IntoView>(render: impl Fn(&mut BuildCx<'_>) -> V + 'static) -> Self {
        Self {
            render: Rc::new(move |b| render(b).into_view()),
        }
    }

    /// The trusted host owns the operation. An explicit click or Command-Enter
    /// grants one confirmation. Plain Enter and Space cannot grant it.
    pub fn confirmation(message: String, confirm: impl Fn(&mut WriteCx<'_>) + 'static) -> Self {
        Self::confirmation_content(
            move || text(message.clone()).text_wrap(TextWrap::Words),
            confirm,
        )
    }

    /// Review a canonical script edit inside the same protected confirmation surface.
    pub fn script_ticket(
        request: &ApprovalRequest,
        confirm: impl Fn(&mut WriteCx<'_>) + 'static,
    ) -> Self {
        let mut text = String::with_capacity(request.text.len());
        for ch in request.text.chars() {
            if ch != '\n'
                && (ch.is_control()
                    || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
            {
                text.extend(ch.escape_default());
            } else {
                text.push(ch);
            }
        }
        Self::confirmation_content(
            move || {
                vstack()
                    .child(octara::prelude::text("Review Agent script edit").font(Font::Headline))
                    .child(
                        vstack()
                            .height(320.)
                            .scroll(Axis::Vertical)
                            .scroll_policy(crate::design::tokens::CLAMPED_SCROLL_Y)
                            .child(
                                crate::surface::doc::DocBlock::diff_content(&text)
                                    .text_wrap(TextWrap::Words)
                                    .selectable(true)
                                    .test_id("script-ticket-diff"),
                            ),
                    )
            },
            confirm,
        )
    }

    fn confirmation_content<V: IntoView>(
        content: impl Fn() -> V + 'static,
        confirm: impl Fn(&mut WriteCx<'_>) + 'static,
    ) -> Self {
        use octara::model::input::{Chord, Key};
        use octara_kit::button;

        let confirm = Rc::new(confirm);
        Self::new(move |b| {
            let pending = b.signal(false);
            let confirm = confirm.clone();
            let submit = Rc::new(move |w: &mut WriteCx<'_>| {
                if !w.get(pending) {
                    w.set(pending, true);
                    confirm(w);
                }
            });
            let shortcut = submit.clone();
            b.on_chord(
                "mod+enter"
                    .parse::<Chord>()
                    .expect("valid confirmation chord"),
                move |w| shortcut(w),
            );
            vstack().child(content()).child(
                button("Confirm")
                    .tooltip("Confirm · ⌘↩")
                    .test_id("confirm-security-operation")
                    .disabled(move |r: &mut ReadCx<'_>| r.get(pending))
                    .on_tap(move |w| submit(w))
                    .build()
                    .on_key(|_, event| {
                        matches!(event.key, Key::Enter | Key::Space) && event.modifiers.is_empty()
                    }),
            )
        })
    }
}

impl PartialEq for HostSecuritySurface {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.render, &other.render)
    }
}

#[derive(PartialEq)]
struct SecurityContent(Option<HostSecuritySurface>);

impl std::fmt::Display for SecurityContent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("security")
    }
}

pub fn security_sheet(
    root: El,
    b: &mut BuildCx<'_>,
    security: Signal<Option<HostSecuritySurface>>,
) -> El {
    use octara_kit::OverlayExt;
    let open = b.binding(
        move |r| r.with(security, Option::is_some),
        move |w, open| {
            if !open {
                w.set_if_changed(security, None);
            }
        },
    );
    root.sheet(open, move |dialog| {
        dialog
            .adaptive_sheet(!cfg!(target_os = "macos"))
            .title("Security")
            .content(move |_| {
                vstack()
                    .sensitive()
                    .test_id("host-security-surface")
                    .child(keyed(
                        move |r| SecurityContent(r.get(security)),
                        move |b, content| {
                            content
                                .0
                                .as_ref()
                                .map_or_else(|| vstack().into_view(), |surface| (surface.render)(b))
                        },
                    ))
            })
    })
}

pub fn mount_security_surface(
    mount: &crate::WindowMount,
    app: &mut App,
    window: WindowId,
    surface: Option<HostSecuritySurface>,
) -> Result<(), AppError> {
    let Some(shell) = mount.get(window) else {
        return Ok(());
    };
    app.update_window(window, |w| {
        w.set_if_changed(shell.security, surface);
    })
}

/// Open a trusted confirmation from a window handler without replacing another review.
pub fn begin_security_surface(
    mount: &crate::WindowMount,
    w: &mut WriteCx<'_>,
    window: WindowId,
    surface: HostSecuritySurface,
) -> bool {
    let Some(shell) = mount.get(window) else {
        return false;
    };
    if w.with(shell.security, Option::is_some) {
        return false;
    }
    w.set_if_changed(shell.security, Some(surface));
    true
}

/// Dismiss the confirmation from its submit handler.
pub fn dismiss_security_surface(mount: &crate::WindowMount, w: &mut WriteCx<'_>, window: WindowId) {
    if let Some(shell) = mount.get(window) {
        w.set_if_changed(shell.security, None);
    }
}

pub fn security_active(
    mount: &crate::WindowMount,
    app: &mut App,
    window: WindowId,
) -> Result<bool, AppError> {
    let Some(shell) = mount.get(window) else {
        return Ok(true);
    };
    app.update_window(window, |w| w.with(shell.security, Option::is_some))
}

pub fn security_surface_matches(
    mount: &crate::WindowMount,
    app: &mut App,
    window: WindowId,
    expected: &HostSecuritySurface,
) -> Result<bool, AppError> {
    let Some(shell) = mount.get(window) else {
        return Ok(false);
    };
    app.update_window(window, |w| {
        w.with(shell.security, |surface| surface.as_ref() == Some(expected))
    })
}

#[cfg(test)]
mod tests {
    use octara_inspect::HeadlessDriver;
    use octoii_client::projection::ApprovalKey;
    use octoii_core::{DispatchId, HostId, SessionRecord, WorkspaceId};

    use super::*;

    #[test]
    fn sensitive_confirmation_ignores_bare_activation_keys() {
        assert_explicit_confirmation(|counter| {
            HostSecuritySurface::confirmation("Review the exact request".into(), move |_| {
                counter.set(counter.get() + 1)
            })
        });
    }

    #[test]
    fn script_diff_requires_an_explicit_gesture() {
        use octoii_core::{ApprovalTicket, ProcId, ProcInstance};
        let text = "--- current\n-old\n+++ proposed\n+new".to_string();
        let request = ApprovalRequest {
            ticket: ApprovalTicket {
                id: DispatchId([1; 16]),
                session: SessionId([2; 16]),
                volume: [3; 16],
                target: ProcInstance {
                    proc_id: ProcId([4; 16]),
                    instance_gen: 5,
                },
                approver: HostId([6; 32]),
                writer: HostId([6; 32]),
                lease_epoch: 7,
                checkout_generation: 8,
                expires_ms: 9,
                input_digest: ApprovalRequest::digest(&text),
            },
            text,
        };
        assert_explicit_confirmation(|counter| {
            HostSecuritySurface::script_ticket(&request, move |_| counter.set(counter.get() + 1))
        });
    }

    fn assert_explicit_confirmation(make: impl FnOnce(Rc<Cell<u32>>) -> HostSecuritySurface) {
        use octara::{
            model::input::{InteractionEvent, Key, KeyEvent, Modifiers},
            runtime::Input,
        };
        let mount = crate::WindowMount::default();
        let mut driver = octara_inspect::HeadlessDriver::default();
        let window = driver.launch(crate::app(mount.clone())).unwrap()[0];
        let confirmed = Rc::new(Cell::new(0));
        let confirmation = make(confirmed.clone());
        mount_security_surface(&mount, driver.app_mut(), window, Some(confirmation)).unwrap();
        driver
            .app_mut()
            .update_window(window, |w| w.focus("confirm-security-operation"))
            .unwrap();
        let mut press = |key, modifiers| {
            driver
                .dispatch(
                    window,
                    Input::Interaction(InteractionEvent::Key(KeyEvent::new(key, modifiers))),
                )
                .unwrap();
        };
        press(Key::Space, Modifiers::empty());
        press(Key::Enter, Modifiers::empty());
        assert_eq!(confirmed.get(), 0);
        press(Key::Enter, Modifiers::META);
        press(Key::Enter, Modifiers::META);
        assert_eq!(confirmed.get(), 1);
    }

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
