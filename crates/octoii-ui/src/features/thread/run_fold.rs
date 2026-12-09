//! Pure-paper 1-Line `RunFold` disclosure, expanded flat chronological steps,
//! velvety borderless `StepInlineDiff`, and calm `Working` strip.

use octara::prelude::*;
use octara_native::spinner;
use octoii_core::{ExecState, InspectOp, ProcInstance};
use octoii_host::app::{
    diff::{PatchFile, PatchLineKind},
    timeline::{RunFoldView, TimelineStep},
};

use crate::design::{
    metrics::Radius,
    primitives::{signal_dot, whisper_row},
    symbols,
    theme::tokens,
    voice,
};

/// Live turn activity strip (`● Working` + native spinner + optional non-duplicated step brief).
#[ui]
pub(super) fn working_strip(
    build: &mut BuildCx<'_>,
    steps: &[TimelineStep],
    on_select_proc: impl Fn(&mut WriteCx<'_>, ProcInstance) + Clone + 'static,
) -> El {
    let mut header = hstack()
        .test_id("thread-working-strip")
        .fill_width()
        .spacing(8.0)
        .align(Align::Center)
        .padding(Edges::from([
            Some(Length::Px(2.0)),
            Some(Length::Px(0.0)),
            Some(Length::Px(2.0)),
            Some(Length::Px(2.0)),
        ]))
        .child(signal_dot(ColorToken::Accent))
        .child(
            text("Working")
                .font(Font::Caption)
                .font_size(12.5)
                .font_weight(500)
                .foreground(ColorToken::LabelSecondary),
        )
        .child(spinner().animating(true).build(build));

    if let Some(last) = steps.last()
        && !matches!(last, TimelineStep::Subagent { .. })
    {
        header = header
            .child(
                text("·")
                    .font(Font::Caption)
                    .foreground(ColorToken::LabelQuaternary),
            )
            .child(
                voice::whisper(step_brief(last))
                    .line_limit(1)
                    .text_overflow(TextOverflow::Ellipsis)
                    .grow(1.0)
                    .min_width(0.0),
            );
    }

    let mut container = vstack().fill_width().spacing(2.0).child(header);
    for step in steps {
        if let TimelineStep::Subagent { instance, label } = step {
            container = container.child(subagent_row(*instance, label, on_select_proc.clone()));
        }
    }
    container
}

/// Settled turn 1-Line `RunFold` (`Worked 17s · 1 step  +2 −1  ›`) directly on paper — zero box.
#[ui]
pub(super) fn run_fold_view(
    build: &mut BuildCx<'_>,
    turn_index: usize,
    fold: RunFoldView,
    on_select_proc: impl Fn(&mut WriteCx<'_>, ProcInstance) + Clone + 'static,
) -> El {
    let expanded = build.signal(false);
    let summary_text = format_run_fold_summary(&fold);
    let additions = fold.additions;
    let deletions = fold.deletions;
    let steps = fold.steps;

    let mut toggle = whisper_row(
        format!("run-fold-toggle-{turn_index}"),
        summary_text.clone(),
    )
    .on_tap(move |w| {
        let next = !w.get(expanded);
        w.set(expanded, next);
    })
    .child(voice::whisper(summary_text).monospaced_digits(true));

    if additions > 0 || deletions > 0 {
        toggle = toggle.child(delta_badges(additions, deletions));
    }

    toggle = toggle.child(hstack().grow(1.0).decorative()).child(keyed(
        move |r| r.get(expanded),
        move |_, &is_open| {
            icon(if is_open {
                symbols::chevron_down()
            } else {
                symbols::chevron_right()
            })
            .size(10.5)
            .foreground(ColorToken::LabelTertiary)
            .decorative()
        },
    ));

    let body = show(
        move |r| r.get(expanded),
        move |_| {
            let mut list = vstack()
                .test_id(format!("run-fold-steps-{turn_index}"))
                .fill_width()
                .spacing(8.0)
                .padding(Edges::from([
                    Some(Length::Px(6.0)),
                    Some(Length::Px(4.0)),
                    Some(Length::Px(4.0)),
                    Some(Length::Px(8.0)),
                ]));
            for step in &steps {
                list = list.child(step_row(step, on_select_proc.clone()));
            }
            list
        },
    );

    vstack().fill_width().child(toggle).child(body)
}

fn format_run_fold_summary(fold: &RunFoldView) -> String {
    let mut parts = Vec::new();
    if let Some(ms) = fold.duration_ms {
        let secs = ms / 1000;
        if secs >= 60 {
            parts.push(format!("Worked {}m {}s", secs / 60, secs % 60));
        } else if secs > 0 {
            parts.push(format!("Worked {secs}s"));
        } else {
            parts.push("Worked <1s".into());
        }
    } else {
        parts.push("Worked".into());
    }
    let noun = if fold.step_count == 1 {
        "step"
    } else {
        "steps"
    };
    parts.push(format!("{} {noun}", fold.step_count));
    parts.join(" · ")
}

fn step_brief(step: &TimelineStep) -> String {
    match step {
        TimelineStep::Thought { summary, detail } => summary
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| detail.clone()),
        TimelineStep::Explored { operations, .. } => {
            format!("Explored {} items", operations.len())
        }
        TimelineStep::Edited { files, .. } => {
            if let Some(first) = files.first() {
                format!("Edited {}", file_display_name(first))
            } else {
                "Edited files".into()
            }
        }
        TimelineStep::Command { label, .. } => format!("Ran {label}"),
        TimelineStep::ToolCall { name, summary, .. } => match summary {
            Some(s) if !s.is_empty() => format!("{name} · {s}"),
            _ => name.clone(),
        },
        TimelineStep::Subagent { label, .. } => format!("Subagent · {label}"),
    }
}

fn step_row(
    step: &TimelineStep,
    on_select_proc: impl Fn(&mut WriteCx<'_>, ProcInstance) + Clone + 'static,
) -> El {
    match step {
        TimelineStep::Thought { summary, detail } => {
            let body = summary
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(detail.as_str());
            hstack()
                .fill_width()
                .spacing(8.0)
                .align(Align::Start)
                .padding(Edges::vertical(2.0))
                .child(
                    icon(symbols::bubble_thought())
                        .size(12.5)
                        .foreground(ColorToken::LabelTertiary)
                        .decorative(),
                )
                .child(
                    voice::whisper(body.to_owned())
                        .font_weight(400)
                        .line_limit(3)
                        .grow(1.0)
                        .min_width(0.0),
                )
        }
        TimelineStep::Explored { operations, state } => {
            let detail = operations
                .iter()
                .take(3)
                .map(|op| match op {
                    InspectOp::Read { path } => path.clone(),
                    InspectOp::Search { label, query } => label
                        .clone()
                        .or_else(|| query.clone())
                        .unwrap_or_else(|| "search".into()),
                })
                .collect::<Vec<_>>()
                .join(", ");
            let label = if detail.is_empty() {
                format!("Explored {} items", operations.len())
            } else {
                format!("Explored {detail}")
            };
            compact_step_line(symbols::doc_search(), label, *state, None)
        }
        TimelineStep::Edited { files, state } => {
            let mut col = vstack().fill_width().spacing(8.0);
            for file in files {
                let header = hstack()
                    .fill_width()
                    .spacing(8.0)
                    .align(Align::Center)
                    .padding(Edges::vertical(2.0))
                    .child(
                        icon(symbols::pencil_edit())
                            .size(12.5)
                            .foreground(state_tint(*state))
                            .decorative(),
                    )
                    .child(
                        voice::whisper(format!("Edited {}", file_display_name(file)))
                            .foreground(ColorToken::Label)
                            .line_limit(1)
                            .text_overflow(TextOverflow::Ellipsis),
                    )
                    .child(delta_badges(file.additions, file.deletions));
                col = col.child(header);
                if !file.hunks.is_empty() {
                    col = col.child(step_inline_diff(file));
                }
            }
            col
        }
        TimelineStep::Command {
            label,
            command,
            state,
            exit_code,
            output_tail,
            ..
        } => {
            let mut col = vstack().fill_width().spacing(6.0);
            let title = command
                .as_deref()
                .filter(|c| !c.trim().is_empty())
                .unwrap_or(label.as_str());
            let trailing = exit_code.map(|code| {
                let is_err = code != 0;
                voice::mono(format!("exit {code}"))
                    .font_size(10.5)
                    .padding(Edges::from([
                        Some(Length::Px(2.0)),
                        Some(Length::Px(6.0)),
                        Some(Length::Px(2.0)),
                        Some(Length::Px(6.0)),
                    ]))
                    .corner_radius(5.0)
                    .background(if is_err {
                        tokens::DIFF_DEL_BG
                    } else {
                        ColorToken::Recessed
                    })
                    .foreground(if is_err {
                        ColorToken::Danger
                    } else {
                        ColorToken::LabelTertiary
                    })
            });
            col = col.child(compact_step_line(
                symbols::terminal(),
                format!("Ran {title}"),
                *state,
                trailing,
            ));
            if let Some(tail) = output_tail.as_deref().filter(|s| !s.trim().is_empty()) {
                col = col.child(
                    vstack()
                        .fill_width()
                        .padding(Edges::all(12.0))
                        .corner_radius(Radius::SURFACE)
                        .background(ColorToken::Recessed)
                        .child(
                            voice::mono(tail.to_owned())
                                .font_size(11.0)
                                .selectable(true),
                        ),
                );
            }
            col
        }
        TimelineStep::ToolCall {
            name,
            state,
            summary,
        } => {
            let label = match summary.as_deref() {
                Some(s) if !s.is_empty() => format!("{name} · {s}"),
                _ => name.clone(),
            };
            compact_step_line(symbols::wrench(), label, *state, None)
        }
        TimelineStep::Subagent { instance, label } => {
            subagent_row(*instance, label, on_select_proc)
        }
    }
}

fn subagent_row(
    instance: ProcInstance,
    label: &str,
    on_select_proc: impl Fn(&mut WriteCx<'_>, ProcInstance) + 'static,
) -> El {
    whisper_row(
        format!("subagent-step-{}", instance.proc_id),
        format!("Inspect subagent {label}"),
    )
    .on_tap(move |w| on_select_proc(w, instance))
    .child(
        icon(symbols::proc_tree())
            .size(12.5)
            .foreground(ColorToken::LabelTertiary)
            .decorative(),
    )
    .child(
        voice::whisper(format!("Subagent · {label}"))
            .foreground(ColorToken::Label)
            .grow(1.0)
            .min_width(0.0),
    )
    .child(
        icon(symbols::chevron_right())
            .size(10.0)
            .foreground(ColorToken::LabelTertiary)
            .decorative(),
    )
}

fn compact_step_line(glyph: Icon, label: String, state: ExecState, trailing: Option<El>) -> El {
    let mut row = hstack()
        .fill_width()
        .min_height(26.0)
        .spacing(8.0)
        .align(Align::Center)
        .child(
            icon(glyph)
                .size(12.5)
                .foreground(state_tint(state))
                .decorative(),
        )
        .child(
            voice::whisper(label)
                .font_weight(400)
                .line_limit(1)
                .text_overflow(TextOverflow::Ellipsis)
                .grow(1.0)
                .min_width(0.0),
        );
    if let Some(el) = trailing {
        row = row.child(el);
    }
    row
}

/// Velvety borderless recessed inline diff preview (`StepInlineDiff`) inside expanded `Edited` rows.
fn step_inline_diff(file: &PatchFile) -> El {
    let mut lines = vstack()
        .test_id(format!("inline-diff-{}", file_display_name(file)))
        .fill_width()
        .padding(Edges::vertical(8.0))
        .corner_radius(Radius::SURFACE)
        .background(ColorToken::Recessed)
        .selectable(true);

    let mut shown = 0usize;
    'hunks: for hunk in &file.hunks {
        for line in &hunk.lines {
            if shown >= 16 {
                break 'hunks;
            }
            shown += 1;
            let (prefix, bg, fg) = match line.kind {
                PatchLineKind::Added => ('+', Some(tokens::DIFF_ADD_BG), ColorToken::Success),
                PatchLineKind::Removed => ('−', Some(tokens::DIFF_DEL_BG), ColorToken::Danger),
                PatchLineKind::Context => (' ', None, ColorToken::LabelSecondary),
            };
            let mut row = hstack()
                .fill_width()
                .padding(Edges::from([
                    Some(Length::Px(2.0)),
                    Some(Length::Px(12.0)),
                    Some(Length::Px(2.0)),
                    Some(Length::Px(12.0)),
                ]))
                .spacing(8.0)
                .child(voice::mono(prefix.to_string()).foreground(fg).shrink(0.0))
                .child(
                    voice::mono(line.text.clone())
                        .foreground(fg)
                        .grow(1.0)
                        .min_width(0.0),
                );
            if let Some(wash) = bg {
                row = row.background(wash);
            }
            lines = lines.child(row);
        }
    }
    lines
}

fn delta_badges(additions: u32, deletions: u32) -> El {
    hstack()
        .spacing(5.0)
        .align(Align::Center)
        .child(
            voice::mono(format!("+{additions}"))
                .font_size(11.0)
                .foreground(ColorToken::Success),
        )
        .child(
            voice::mono(format!("−{deletions}"))
                .font_size(11.0)
                .foreground(ColorToken::Danger),
        )
}

fn file_display_name(file: &PatchFile) -> &str {
    file.new_path
        .as_deref()
        .or(file.old_path.as_deref())
        .unwrap_or("file")
}

fn state_tint(state: ExecState) -> ColorToken {
    match state {
        ExecState::Completed => ColorToken::LabelSecondary,
        ExecState::Failed => ColorToken::Danger,
        ExecState::Running => ColorToken::Accent,
        _ => ColorToken::LabelTertiary,
    }
}
