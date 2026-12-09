//! Paper & Instrument Thread Dock sections:
//! - Integrated Child `Proc` approval strip (seated at the top of the Single Bottom Island)
//! - Integrated `.sensitive()` Action section (Approval w/ Review Digest, WorkspaceConfigReview,
//!   Question, SecretRequest via native `secure_field`, multi-item pager, monochrome explicit CTAs)
//! - Integrated autonomous child read-only `SubProcBar`

use std::sync::Arc;

use octara::prelude::*;
use octara_native::secure_field;
use octoii_core::{ProcId, ProcInstance, ProcState};
use octoii_host::app::session::{
    ActionDockSnapshot, ChildApprovalItem, DockPrompt, DockPromptKind, SessionHandle,
    SubProcBarInfo,
};
use octoii_protocol::{
    approval::ApprovalRequest,
    interaction::{InteractionReply, InteractionSecret},
};

use crate::design::{
    metrics::Radius,
    primitives::{ActionTone, instrument_button, signal_dot},
    symbols,
    theme::tokens,
    voice,
};

/// Integrated top section inside the unified Bottom Island surfacing blocked child `Proc`s
/// with zero harsh borders — just a sole amber `signal_dot` and quiet `Inspect ›` affordance.
#[ui]
pub(super) fn child_approvals_section(
    _build: &mut BuildCx<'_>,
    items: Vec<ChildApprovalItem>,
    proc_names: Vec<(ProcId, String)>,
    on_inspect_child: impl Fn(&mut WriteCx<'_>, ProcInstance) + Clone + 'static,
) -> El {
    let mut stack = vstack()
        .test_id("child-approvals-strip")
        .fill_width()
        .padding(Edges::from([
            Some(Length::Px(6.0)),
            Some(Length::Px(6.0)),
            Some(Length::Px(6.0)),
            Some(Length::Px(6.0)),
        ]))
        .spacing(2.0);
    for item in items {
        let name = proc_names
            .iter()
            .find(|(id, _)| *id == item.target.proc_id)
            .map_or_else(|| "Subagent".to_owned(), |(_, n)| n.clone());
        let target = item.target;
        let on_tap = on_inspect_child.clone();
        stack = stack.child(
            hstack()
                .test_id(format!("child-approval-{}", target.proc_id))
                .semantic_role(SemanticRole::Button)
                .label(format!("Inspect approval for {name}"))
                .fill_width()
                .padding(Edges::from([
                    Some(Length::Px(7.0)),
                    Some(Length::Px(10.0)),
                    Some(Length::Px(7.0)),
                    Some(Length::Px(10.0)),
                ]))
                .spacing(10.0)
                .align(Align::Center)
                .corner_radius(Radius::CONTROL)
                .cursor(CursorStyle::PointingHand)
                .for_state(octara::State::HOVER, |p| {
                    p.background(ColorToken::FillHover)
                })
                .on_tap(move |w| on_tap(w, target))
                .child(signal_dot(ColorToken::Warning))
                .child(
                    vstack()
                        .grow(1.0)
                        .min_width(0.0)
                        .spacing(1.0)
                        .child(
                            voice::whisper(format!("{name} needs approval"))
                                .foreground(ColorToken::Label)
                                .line_limit(1),
                        )
                        .child(
                            voice::micro(item.summary)
                                .foreground(ColorToken::LabelSecondary)
                                .line_limit(1)
                                .text_overflow(TextOverflow::Ellipsis),
                        ),
                )
                .child(voice::whisper("Inspect").foreground(ColorToken::Label))
                .child(
                    icon(symbols::chevron_right())
                        .size(10.0)
                        .foreground(ColorToken::LabelTertiary)
                        .decorative(),
                ),
        );
    }
    stack
}

/// Integrated `.sensitive()` Action section (`SecuritySurface`) inside the unified Bottom Island.
/// Zero orange box; quiet neutral ink hierarchy + monochrome Ink CTAs + multi-item pager.
#[ui]
pub(super) fn sensitive_action_section(
    build: &mut BuildCx<'_>,
    session_handle: Arc<SessionHandle>,
    dock: ActionDockSnapshot,
) -> El {
    let total = dock.prompts.len();
    let page_index = build.signal(0usize);
    let prompts = Arc::new(dock.prompts);

    let header = if total > 1 {
        Some(
            hstack()
                .test_id("action-dock-pager")
                .fill_width()
                .align(Align::Center)
                .distribute(Distribute::Between)
                .padding(Edges::bottom(2.0))
                .child(voice::mono(move |r: &mut ReadCx<'_>| {
                    let idx = r.get(page_index).min(total.saturating_sub(1));
                    format!("{} of {total}", idx + 1)
                }))
                .child(
                    hstack()
                        .spacing(4.0)
                        .align(Align::Center)
                        .child(pager_button(
                            symbols::chevron_left(),
                            "Previous prompt",
                            "action-dock-prev",
                            move |w| {
                                let cur = w.get(page_index);
                                w.set(page_index, cur.saturating_sub(1));
                            },
                        ))
                        .child(pager_button(
                            symbols::chevron_right(),
                            "Next prompt",
                            "action-dock-next",
                            move |w| {
                                let cur = w.get(page_index);
                                if cur + 1 < total {
                                    w.set(page_index, cur + 1);
                                }
                            },
                        )),
                ),
        )
    } else {
        None
    };

    let body = keyed(
        move |r| r.get(page_index).min(total.saturating_sub(1)),
        move |build, &idx| match prompts.get(idx).cloned() {
            Some(prompt) => prompt_card(build, session_handle.clone(), prompt),
            None => vstack().decorative(),
        },
    );

    let mut section = vstack()
        .test_id("action-dock")
        .semantic_role(SemanticRole::Region)
        .label("Action required")
        .sensitive()
        .fill_width()
        .padding(Edges::from([
            Some(Length::Px(14.0)),
            Some(Length::Px(16.0)),
            Some(Length::Px(14.0)),
            Some(Length::Px(16.0)),
        ]))
        .spacing(10.0);

    if let Some(pager) = header {
        section = section.child(pager);
    }
    section.child(body)
}

fn pager_button(
    glyph: Icon,
    label: &'static str,
    test_id: &'static str,
    on_tap: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    hstack()
        .test_id(test_id)
        .semantic_role(SemanticRole::Button)
        .label(label)
        .width(24.0)
        .height(24.0)
        .corner_radius(12.0)
        .align(Align::Center)
        .distribute(Distribute::Center)
        .cursor(CursorStyle::PointingHand)
        .for_state(octara::State::HOVER, |p| {
            p.background(ColorToken::FillHover)
        })
        .on_tap(on_tap)
        .child(
            icon(glyph)
                .size(10.5)
                .foreground(ColorToken::LabelSecondary)
                .decorative(),
        )
}

#[ui]
fn prompt_card(build: &mut BuildCx<'_>, handle: Arc<SessionHandle>, prompt: DockPrompt) -> El {
    match prompt.kind {
        DockPromptKind::Approval { ticket } => approval_prompt(
            build,
            handle,
            ticket,
            prompt.summary,
            prompt.review_digest,
            prompt.requires_biometrics,
        ),
        DockPromptKind::WorkspaceConfigReview { .. } => {
            workspace_config_prompt(build, handle, prompt.summary, prompt.review_digest)
        }
        DockPromptKind::Question { request_id } => {
            question_prompt(build, handle, request_id, prompt.summary)
        }
        DockPromptKind::SecretRequest { request_id } => {
            secret_prompt(build, handle, request_id, prompt.summary)
        }
    }
}

#[ui]
fn approval_prompt(
    build: &mut BuildCx<'_>,
    handle: Arc<SessionHandle>,
    ticket: String,
    summary: String,
    initial_digest: Option<[u8; 32]>,
    requires_biometrics: bool,
) -> El {
    let show_details = build.signal(false);
    let reviewed = build.signal(None::<ApprovalRequest>);
    let busy = build.signal(false);
    let status_msg = build.signal(None::<String>);

    let details_handle = handle.clone();
    let details_ticket = ticket.clone();
    let header = hstack()
        .fill_width()
        .spacing(10.0)
        .align(Align::Start)
        .child(
            hstack()
                .padding(Edges::top(3.0))
                .child(signal_dot(ColorToken::Warning)),
        )
        .child(
            vstack()
                .grow(1.0)
                .min_width(0.0)
                .spacing(3.0)
                .child(voice::label(summary).font_weight(600))
                .child(voice::micro("Approval required").foreground(ColorToken::LabelSecondary)),
        )
        .child(
            hstack()
                .test_id("approval-details-toggle")
                .semantic_role(SemanticRole::Button)
                .label("Toggle approval details")
                .padding(Edges::from([
                    Some(Length::Px(4.0)),
                    Some(Length::Px(9.0)),
                    Some(Length::Px(4.0)),
                    Some(Length::Px(9.0)),
                ]))
                .corner_radius(Radius::CONTROL)
                .cursor(CursorStyle::PointingHand)
                .for_state(octara::State::HOVER, |p| {
                    p.background(ColorToken::FillHover)
                })
                .on_tap(move |w| {
                    let next = !w.get(show_details);
                    w.set(show_details, next);
                    if next && w.with(reviewed, Option::is_none) {
                        let h = details_handle.clone();
                        let t = details_ticket.clone();
                        w.spawn("review approval", move |task| async move {
                            if let Ok(req) = h.review_approval(t).await {
                                let _ = task.write(|w| w.set(reviewed, Some(req)));
                            }
                        });
                    }
                })
                .child(voice::micro(move |r: &mut ReadCx<'_>| {
                    if r.get(show_details) {
                        "Hide details"
                    } else {
                        "Details"
                    }
                })),
        );

    let details_drawer = show(
        move |r| r.get(show_details),
        move |_| {
            vstack()
                .test_id("approval-details")
                .fill_width()
                .padding(Edges::from([
                    Some(Length::Px(8.0)),
                    Some(Length::Px(12.0)),
                    Some(Length::Px(8.0)),
                    Some(Length::Px(12.0)),
                ]))
                .corner_radius(Radius::CONTROL)
                .background(ColorToken::Surface)
                .border(0.5)
                .border_color(tokens::PANE_BORDER)
                .child(
                    voice::mono(move |r: &mut ReadCx<'_>| match r.get(reviewed) {
                        Some(req) => format!(
                            "Digest {} · Lease epoch {}",
                            short_digest(req.ticket.review_digest()),
                            req.ticket.lease_epoch
                        ),
                        None => match initial_digest {
                            Some(d) => format!("Digest {}", short_digest(d)),
                            None => "Loading review digest…".into(),
                        },
                    })
                    .font_size(11.0),
                )
        },
    );

    let decide = move |approved: bool| {
        let handle = handle.clone();
        let ticket = ticket.clone();
        move |w: &mut WriteCx<'_>| {
            if w.get(busy) {
                return;
            }
            w.set(busy, true);
            w.set(status_msg, None);
            let cached_digest = w
                .get(reviewed)
                .map(|r| r.ticket.review_digest())
                .or(initial_digest);
            let h = handle.clone();
            let t = ticket.clone();
            w.spawn("decide approval", move |task| async move {
                let digest = match cached_digest {
                    Some(d) => Ok(d),
                    None => h
                        .review_approval(t.clone())
                        .await
                        .map(|r| r.ticket.review_digest()),
                };
                let result = match digest {
                    Ok(d) => h.decide_approval(t, approved, d).await,
                    Err(e) => Err(e),
                };
                let _ = task.write(|w| {
                    w.set(busy, false);
                    if let Err(err) = result {
                        w.set(status_msg, Some(format!("Action failed: {err}")));
                    }
                });
            });
        }
    };

    let approve_label = if requires_biometrics {
        "Approve with Face ID"
    } else {
        "Approve"
    };

    let actions = hstack()
        .fill_width()
        .spacing(8.0)
        .distribute(Distribute::End)
        .align(Align::Center)
        .child(instrument_button(
            "Deny",
            "approval-deny",
            ActionTone::Ghost,
            busy.into(),
            decide.clone()(false),
        ))
        .child(instrument_button(
            approve_label,
            "approval-approve",
            ActionTone::Primary,
            busy.into(),
            decide(true),
        ));

    let feedback = show(
        move |r| r.with(status_msg, Option::is_some),
        move |_| {
            voice::micro(move |r: &mut ReadCx<'_>| r.get(status_msg).unwrap_or_default())
                .foreground(ColorToken::Danger)
        },
    );

    vstack()
        .fill_width()
        .spacing(12.0)
        .child(header)
        .child(details_drawer)
        .child(feedback)
        .child(actions)
}

#[ui]
fn workspace_config_prompt(
    build: &mut BuildCx<'_>,
    handle: Arc<SessionHandle>,
    summary: String,
    digest: Option<[u8; 32]>,
) -> El {
    let busy = build.signal(false);
    let header = hstack()
        .fill_width()
        .spacing(10.0)
        .align(Align::Start)
        .child(
            hstack()
                .padding(Edges::top(3.0))
                .child(signal_dot(ColorToken::Warning)),
        )
        .child(
            vstack()
                .grow(1.0)
                .min_width(0.0)
                .spacing(3.0)
                .child(voice::label(summary).font_weight(600))
                .child(
                    voice::mono(
                        digest
                            .map(|d| format!("Workspace config · {}", short_digest(d)))
                            .unwrap_or_else(|| "Workspace configuration review".into()),
                    )
                    .font_size(11.0),
                ),
        );

    let approve_btn = instrument_button(
        "Approve Config",
        "workspace-config-approve",
        ActionTone::Primary,
        busy.into(),
        move |w| {
            let Some(d) = digest else {
                return;
            };
            if w.get(busy) {
                return;
            }
            w.set(busy, true);
            let h = handle.clone();
            w.spawn("approve workspace config", move |task| async move {
                let _ = h.approve_workspace_config(d).await;
                let _ = task.write(|w| w.set(busy, false));
            });
        },
    );

    vstack().fill_width().spacing(12.0).child(header).child(
        hstack()
            .fill_width()
            .distribute(Distribute::End)
            .child(approve_btn),
    )
}

#[ui]
fn question_prompt(
    build: &mut BuildCx<'_>,
    handle: Arc<SessionHandle>,
    request_id: String,
    summary: String,
) -> El {
    let answer = build.signal(String::new());
    let busy = build.signal(false);
    let binding = build.binding(move |r| r.get(answer), move |w, next| w.set(answer, next));

    let submit_handle = handle.clone();
    let submit_id = request_id.clone();
    let submit = move |w: &mut WriteCx<'_>| {
        let value = w.get(answer).trim().to_owned();
        if value.is_empty() || w.get(busy) {
            return;
        }
        w.set(busy, true);
        let h = submit_handle.clone();
        let req = submit_id.clone();
        w.spawn("respond question", move |task| async move {
            let ok = h
                .respond_interaction(req, InteractionReply::Text(value))
                .await
                .is_ok();
            let _ = task.write(|w| {
                w.set(busy, false);
                if ok {
                    w.set(answer, String::new());
                }
            });
        });
    };

    vstack()
        .fill_width()
        .spacing(12.0)
        .child(
            hstack()
                .fill_width()
                .spacing(10.0)
                .align(Align::Start)
                .child(
                    hstack()
                        .padding(Edges::top(3.0))
                        .child(signal_dot(ColorToken::Accent)),
                )
                .child(
                    vstack()
                        .grow(1.0)
                        .min_width(0.0)
                        .spacing(2.0)
                        .child(voice::label(summary).font_weight(600))
                        .child(voice::micro("Input requested")),
                ),
        )
        .child(
            hstack()
                .fill_width()
                .spacing(8.0)
                .align(Align::Center)
                .child(
                    input()
                        .test_id("question-input")
                        .value(binding)
                        .behavior_first(move |b| {
                            b.on_input(move |w, next| w.set(answer, next.to_owned()))
                        })
                        .placeholder("Type your answer…")
                        .label("Answer")
                        .return_key(ReturnKeyType::Send)
                        .disabled(busy)
                        .submit_on_enter()
                        .on_submit(submit.clone())
                        .font(Font::Body)
                        .font_size(13.5)
                        .foreground(ColorToken::Label)
                        .background(ColorToken::Recessed)
                        .corner_radius(Radius::CONTROL)
                        .border(0.0)
                        .padding(Edges::from([
                            Some(Length::Px(7.0)),
                            Some(Length::Px(10.0)),
                            Some(Length::Px(7.0)),
                            Some(Length::Px(10.0)),
                        ]))
                        .grow(1.0)
                        .min_width(0.0),
                )
                .child(instrument_button(
                    "Reply",
                    "question-submit",
                    ActionTone::Primary,
                    busy.into(),
                    submit,
                )),
        )
}

#[ui]
fn secret_prompt(
    build: &mut BuildCx<'_>,
    handle: Arc<SessionHandle>,
    request_id: String,
    summary: String,
) -> El {
    let secret = build.signal(String::new());
    let busy = build.signal(false);
    let binding = build.binding(move |r| r.get(secret), move |w, next| w.set(secret, next));

    let submit_handle = handle.clone();
    let submit_id = request_id.clone();
    let submit = move |w: &mut WriteCx<'_>| {
        let value = w.get(secret);
        if value.is_empty() || w.get(busy) {
            return;
        }
        w.set(secret, String::new());
        w.set(busy, true);
        let h = submit_handle.clone();
        let req = submit_id.clone();
        w.spawn("respond secret", move |task| async move {
            let _ = h
                .respond_interaction(req, InteractionReply::Secret(InteractionSecret(value)))
                .await;
            let _ = task.write(|w| w.set(busy, false));
        });
    };

    vstack()
        .fill_width()
        .spacing(12.0)
        .child(
            hstack()
                .fill_width()
                .spacing(10.0)
                .align(Align::Start)
                .child(
                    hstack().padding(Edges::top(2.0)).child(
                        icon(symbols::key_lock())
                            .size(13.5)
                            .foreground(ColorToken::Warning)
                            .decorative(),
                    ),
                )
                .child(
                    vstack()
                        .grow(1.0)
                        .min_width(0.0)
                        .spacing(2.0)
                        .child(voice::label(summary).font_weight(600))
                        .child(voice::micro("Protected input")),
                ),
        )
        .child(
            hstack()
                .fill_width()
                .spacing(8.0)
                .align(Align::Center)
                .child(
                    secure_field(binding)
                        .test_id("secret-input")
                        .placeholder("Enter secret value…")
                        .label("Secret")
                        .return_key(ReturnKeyType::Done)
                        .disabled(busy)
                        .on_submit(submit.clone())
                        .build(build)
                        .grow(1.0)
                        .fill_width(),
                )
                .child(instrument_button(
                    "Submit",
                    "secret-submit",
                    ActionTone::Primary,
                    busy.into(),
                    submit,
                )),
        )
}

/// Integrated read-only footer inside the Bottom Island while viewing an autonomous child `Proc`.
#[ui]
pub(super) fn subproc_readonly_section(
    build: &mut BuildCx<'_>,
    info: SubProcBarInfo,
    parent_instance: Option<ProcInstance>,
    on_open_parent: impl Fn(&mut WriteCx<'_>, ProcInstance) + 'static,
) -> El {
    let never_busy = build.signal(false);
    let status_label = match info.state {
        ProcState::Running => "Autonomous subagent · Running",
        ProcState::Blocked { .. } => "Autonomous subagent · Blocked",
        _ => "Autonomous subagent · Read-only",
    };
    let mut bar = hstack()
        .test_id("subproc-readonly-bar")
        .fill_width()
        .padding(Edges::from([
            Some(Length::Px(10.0)),
            Some(Length::Px(14.0)),
            Some(Length::Px(10.0)),
            Some(Length::Px(14.0)),
        ]))
        .spacing(10.0)
        .align(Align::Center)
        .child(
            icon(symbols::proc_tree())
                .size(13.5)
                .foreground(ColorToken::LabelTertiary)
                .decorative(),
        )
        .child(voice::whisper(status_label).grow(1.0).min_width(0.0));

    if let Some(parent) = parent_instance {
        bar = bar.child(instrument_button(
            "Open Parent",
            "subproc-open-parent",
            ActionTone::Secondary,
            never_busy.into(),
            move |w| on_open_parent(w, parent),
        ));
    }
    bar
}

fn short_digest(bytes: [u8; 32]) -> String {
    let mut out = String::with_capacity(12);
    for b in &bytes[..6] {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}
