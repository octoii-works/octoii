//! Seamless borderless Composer integrated inside the Single Bottom Island,
//! plus Compact Plan A centered Procs-only Liquid Glass micro rail.

use std::sync::Arc;

use octara::prelude::*;
use octoii_core::{AccessMode, DispatchId, ProcInstance, ProcRecord, ProcState};
use octoii_host::app::timeline::{ProcTimelineHandle, TimelineSnapshot};

use crate::design::{
    metrics::Radius,
    primitives::{GlassSurface, signal_dot},
    symbols,
    theme::tokens,
    voice,
};

/// Borderless Composer section seated inside the unified Bottom Island (`primitives::island()`).
///
/// Uses Octara's native-IME `TextInput` styled completely transparent so there is zero
/// box-in-box seam: text flows directly onto the sculpted Island surface, paired with a
/// clean integrated bottom action bar (proc switcher / mode whisper on left, monochrome CTA on right).
#[ui]
pub(super) fn composer_section(
    build: &mut BuildCx<'_>,
    timeline_handle: Arc<ProcTimelineHandle>,
    timeline_state: ReadSignal<Arc<TimelineSnapshot>>,
    active_proc: Option<ProcRecord>,
    all_procs: Vec<ProcRecord>,
    compact: bool,
    on_select_proc: impl Fn(&mut WriteCx<'_>, ProcInstance) + Clone + 'static,
) -> El {
    let draft = build.signal(String::new());
    let sending = build.signal(false);
    let binding = build.binding(move |r| r.get(draft), move |w, next| w.set(draft, next));

    let has_text = move |r: &mut ReadCx<'_>| !r.with(draft, |s| s.trim().is_empty());
    let active_dispatch = move |r: &mut ReadCx<'_>| r.with(timeline_state, |snap| snap.active_turn);

    let send_handle = timeline_handle.clone();
    let send_action = move |w: &mut WriteCx<'_>| {
        let text = w.get(draft).trim().to_owned();
        if text.is_empty() || w.get(sending) {
            return;
        }
        w.set(draft, String::new());
        w.set(sending, true);
        let h = send_handle.clone();
        w.spawn("send prompt", move |task| async move {
            let _ = h.send(text, Vec::new()).await;
            let _ = task.write(|w| w.set(sending, false));
        });
    };

    let stop_handle = timeline_handle.clone();
    let cta_send = send_action.clone();
    let cta_size = if compact { 32.0 } else { 30.0 };
    let cta_button = hstack()
        .test_id("composer-primary-action")
        .semantic_role(SemanticRole::Button)
        .label(move |r: &mut ReadCx<'_>| {
            if has_text(r) {
                "Send prompt"
            } else if active_dispatch(r).is_some() {
                "Stop turn"
            } else {
                "Voice input"
            }
        })
        .width(cta_size)
        .height(cta_size)
        .corner_radius(cta_size * 0.5)
        .shrink(0.0)
        .align(Align::Center)
        .distribute(Distribute::Center)
        .cursor(CursorStyle::PointingHand)
        .style_with(move |r, style| {
            if has_text(r) || active_dispatch(r).is_some() {
                style.background(tokens::CTA_BG)
            } else {
                style.background(ColorToken::Fill)
            }
        })
        .on_tap(move |w| {
            if w.read(has_text) {
                cta_send(w);
            } else if let Some(dispatch) = w.read(active_dispatch) {
                cancel_active_turn(w, stop_handle.clone(), dispatch);
            }
        })
        .child(keyed(
            move |r| {
                if has_text(r) {
                    "send"
                } else if active_dispatch(r).is_some() {
                    "stop"
                } else {
                    "mic"
                }
            },
            move |_, &mode| {
                let (glyph, fg) = match mode {
                    "send" => (symbols::arrow_up(), tokens::CTA_FG),
                    "stop" => (symbols::stop_fill(), tokens::CTA_FG),
                    _ => (symbols::mic(), ColorToken::LabelSecondary),
                };
                icon(glyph).size(13.5).foreground(fg).decorative()
            },
        ));

    // Seamless borderless editor — zero inner box, zero double stroke.
    let editor = input()
        .test_id("composer-input")
        .value(binding)
        .behavior_first(move |behavior| {
            behavior.on_input(move |write, next| write.set(draft, next.to_owned()))
        })
        .placeholder("Message agent…")
        .label("Message agent")
        .return_key(ReturnKeyType::Send)
        .disabled(sending)
        .submit_on_enter()
        .on_submit(send_action)
        .font(Font::Body)
        .font_size(14.5)
        .foreground(ColorToken::Label)
        .background(Color::TRANSPARENT)
        .border(0.0)
        .padding(Edges::from([
            Some(Length::Px(4.0)),
            Some(Length::Px(2.0)),
            Some(Length::Px(4.0)),
            Some(Length::Px(2.0)),
        ]))
        .min_height(if compact { 32.0 } else { 28.0 })
        .grow(1.0)
        .min_width(0.0);

    // Compact: single clean sculpted capsule row (`[ Message agent…        (●) ]`).
    if compact {
        return hstack()
            .test_id("thread-composer")
            .fill_width()
            .padding(Edges::from([
                Some(Length::Px(7.0)),
                Some(Length::Px(8.0)),
                Some(Length::Px(7.0)),
                Some(Length::Px(14.0)),
            ]))
            .spacing(8.0)
            .align(Align::Center)
            .child(editor)
            .child(cta_button);
    }

    // Desktop (`Regular`): Claude/Codex sculpted two-line Instrument —
    // generous borderless input above, quiet inline control footer below.
    let mut footer = hstack()
        .fill_width()
        .spacing(6.0)
        .align(Align::Center)
        .padding(Edges::top(2.0));

    if let Some(proc_row) = active_proc {
        if all_procs.len() > 1 {
            for proc_item in &all_procs {
                let instance = proc_item.instance();
                let is_active = instance == proc_row.instance();
                let label = proc_short_name(proc_item);
                let blocked = matches!(proc_item.state, ProcState::Blocked { .. });
                let select = on_select_proc.clone();
                footer = footer.child(
                    hstack()
                        .test_id(format!("composer-proc-{}", instance.proc_id))
                        .semantic_role(SemanticRole::Button)
                        .label(format!("Switch to {label}"))
                        .padding(Edges::from([
                            Some(Length::Px(4.0)),
                            Some(Length::Px(9.0)),
                            Some(Length::Px(4.0)),
                            Some(Length::Px(9.0)),
                        ]))
                        .spacing(6.0)
                        .align(Align::Center)
                        .corner_radius(Radius::CONTROL)
                        .cursor(CursorStyle::PointingHand)
                        .style_with(move |_, style| {
                            if is_active {
                                style.background(ColorToken::FillSelected)
                            } else {
                                style.background(Color::TRANSPARENT)
                            }
                        })
                        .for_state(octara::State::HOVER, |p| {
                            p.background(ColorToken::FillHover)
                        })
                        .on_tap(move |w| select(w, instance))
                        .child(signal_dot(if blocked {
                            ColorToken::Warning
                        } else if is_active {
                            ColorToken::Accent
                        } else {
                            ColorToken::LabelQuaternary
                        }))
                        .child(
                            text(label)
                                .font(Font::Caption)
                                .font_size(11.5)
                                .font_weight(if is_active { 600 } else { 400 })
                                .foreground(if is_active {
                                    ColorToken::Label
                                } else {
                                    ColorToken::LabelSecondary
                                }),
                        ),
                );
            }
        }

        footer = footer.child(hstack().grow(1.0).decorative()).child(
            voice::micro(access_mode_label(proc_row.access_mode)).padding(Edges::right(6.0)),
        );
    } else {
        footer = footer.child(hstack().grow(1.0).decorative());
    }

    footer = footer.child(cta_button);

    vstack()
        .test_id("thread-composer")
        .fill_width()
        .padding(Edges::from([
            Some(Length::Px(10.0)),
            Some(Length::Px(12.0)),
            Some(Length::Px(10.0)),
            Some(Length::Px(14.0)),
        ]))
        .spacing(6.0)
        .child(editor)
        .child(footer)
}

/// Plan A Centered Procs-Only Micro Thumb Rail for Compact viewports (`[ ● Main  • ]`).
/// Auto-hides whenever an Action Dock is active or only one proc exists.
#[ui]
pub(super) fn compact_proc_rail(
    _build: &mut BuildCx<'_>,
    procs: Vec<ProcRecord>,
    active: ProcInstance,
    vibrant: ReadSignal<bool>,
    on_select_proc: impl Fn(&mut WriteCx<'_>, ProcInstance) + Clone + 'static,
) -> El {
    let glass = GlassSurface::new(vibrant, 3);
    let mut pill = hstack()
        .test_id("compact-proc-rail")
        .height(28.0)
        .corner_radius(14.0)
        .padding(Edges::horizontal(8.0))
        .spacing(6.0)
        .align(Align::Center)
        .style_with(move |read, style| glass.apply(read, style));

    for proc_item in procs {
        let instance = proc_item.instance();
        let is_active = instance == active;
        let blocked = matches!(proc_item.state, ProcState::Blocked { .. });
        let label = proc_short_name(&proc_item);
        let select = on_select_proc.clone();

        if is_active {
            pill = pill.child(
                hstack()
                    .test_id(format!("proc-rail-{}", instance.proc_id))
                    .semantic_role(SemanticRole::Button)
                    .label(format!("Active process {label}"))
                    .spacing(5.0)
                    .align(Align::Center)
                    .padding(Edges::horizontal(4.0))
                    .child(signal_dot(if blocked {
                        ColorToken::Warning
                    } else {
                        ColorToken::Accent
                    }))
                    .child(
                        text(label)
                            .font(Font::Caption)
                            .font_size(11.5)
                            .font_weight(600)
                            .foreground(ColorToken::Label),
                    ),
            );
        } else {
            pill = pill.child(
                hstack()
                    .test_id(format!("proc-rail-{}", instance.proc_id))
                    .semantic_role(SemanticRole::Button)
                    .label(format!("Switch to {label}"))
                    .width(20.0)
                    .height(20.0)
                    .corner_radius(10.0)
                    .align(Align::Center)
                    .distribute(Distribute::Center)
                    .cursor(CursorStyle::PointingHand)
                    .on_tap(move |w| select(w, instance))
                    .child(signal_dot(if blocked {
                        ColorToken::Warning
                    } else {
                        ColorToken::LabelTertiary
                    })),
            );
        }
    }

    hstack()
        .fill_width()
        .distribute(Distribute::Center)
        .padding(Edges::top(2.0))
        .child(pill)
}

fn cancel_active_turn(
    write: &mut WriteCx<'_>,
    handle: Arc<ProcTimelineHandle>,
    dispatch: DispatchId,
) {
    write.spawn("cancel turn", move |_| async move {
        let _ = handle.cancel_turn(dispatch).await;
    });
}

fn proc_short_name(record: &ProcRecord) -> String {
    record
        .name
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| record.display_ref.clone())
}

fn access_mode_label(mode: AccessMode) -> &'static str {
    match mode {
        AccessMode::ReadOnly => "Read-only",
        AccessMode::Ask => "Ask",
        AccessMode::Auto => "Auto",
        AccessMode::Full => "Full",
    }
}
