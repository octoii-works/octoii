//! Editorial Thread Timeline ("Paper"):
//! right-aligned soft User Prompt bubble, pure-paper 1-Line `RunFold`,
//! live `Working` strip, full-bleed `octara-markdown` prose, checkpoints, and history paging.

use std::sync::Arc;

use octara::prelude::*;
use octara_markdown::{MarkdownConfig, MarkdownTheme, markdown_with};
use octoii_core::ProcInstance;
use octoii_host::app::timeline::{
    ProcTimelineHandle, TimelineSnapshot, TimelineTurn, TurnWorkView, UserPromptView,
};

use crate::design::{metrics::Radius, symbols, theme::tokens, voice};

use super::run_fold::{run_fold_view, working_strip};

fn quiet_markdown_config() -> MarkdownConfig {
    let mut theme = MarkdownTheme::chat();
    theme.text_size = 15.0.into();
    theme.line_height = Some(LineHeight::Relative(1.6));
    theme.block_gap = Length::Px(14.0);
    theme.tight_list_gap = Length::Px(6.0);
    theme.loose_list_gap = Length::Px(10.0);

    theme.code_block.background = ColorToken::Recessed.into();
    theme.code_block.header_background = ColorToken::Recessed.into();
    theme.code_block.border_color = Color::TRANSPARENT.into();
    theme.code_block.radius = Radius::SURFACE.into();
    theme.code_block.padding = Length::Px(14.0);
    theme.code_block.font_size = 12.5.into();

    theme.inline_code.background = Some(ColorToken::Recessed.into());
    theme.inline_code.radius = 5.0;
    theme.inline_code.padding_x = 5.0;
    theme.inline_code.padding_y = 1.5;
    theme.inline_code.font_size = Some(13.5);

    theme.quote.bar_width = Length::Px(0.0);
    theme.quote.bar_color = Color::TRANSPARENT.into();

    theme.table.header_background = ColorToken::Recessed.into();
    theme.table.row_background = Color::TRANSPARENT.into();
    theme.table.border_color = tokens::PANE_BORDER.into();
    theme.table.radius = Radius::SURFACE.into();

    MarkdownConfig::chat().theme(theme)
}

#[ui]
pub(super) fn timeline_scroll_view(
    build: &mut BuildCx<'_>,
    handle: Arc<ProcTimelineHandle>,
    timeline_state: ReadSignal<Arc<TimelineSnapshot>>,
    compact: bool,
    has_active_prompts: ReadSignal<bool>,
    on_select_proc: impl Fn(&mut WriteCx<'_>, ProcInstance) + Clone + 'static,
) -> El {
    let loading_older = build.signal(false);
    let turns = build.derive_list(move |r| {
        r.with(timeline_state, |snap| {
            snap.turns
                .iter()
                .enumerate()
                .map(|(idx, turn)| (format!("turn-{idx}-{:?}", turn.id), (idx, turn.clone())))
                .collect::<Vec<_>>()
        })
    });

    let load_handle = handle.clone();
    let older_banner = show(
        move |r| r.with(timeline_state, |snap| snap.has_older_entries),
        move |_| {
            let load_handle = load_handle.clone();
            hstack()
                .fill_width()
                .distribute(Distribute::Center)
                .padding(Edges::vertical(4.0))
                .child(
                    hstack()
                        .test_id("timeline-load-older")
                        .semantic_role(SemanticRole::Button)
                        .label("Load older entries")
                        .padding(Edges::from([
                            Some(Length::Px(5.0)),
                            Some(Length::Px(14.0)),
                            Some(Length::Px(5.0)),
                            Some(Length::Px(14.0)),
                        ]))
                        .corner_radius(14.0)
                        .background(ColorToken::Recessed)
                        .cursor(CursorStyle::PointingHand)
                        .on_tap(move |w| {
                            if w.get(loading_older) {
                                return;
                            }
                            w.set(loading_older, true);
                            let h = load_handle.clone();
                            w.spawn("load older entries", move |task| async move {
                                let _ = h.load_older(30).await;
                                let _ = task.write(|w| w.set(loading_older, false));
                            });
                        })
                        .child(voice::whisper(move |r: &mut ReadCx<'_>| {
                            if r.get(loading_older) {
                                "Loading earlier turns…"
                            } else {
                                "Load earlier turns"
                            }
                        })),
                )
        },
    );

    // Stay serene when an Action Dock is already front-and-center at the bottom;
    // only whisper a gentle empty invitation on truly blank sessions.
    let empty_state = show(
        move |r| r.with(timeline_state, |snap| snap.turns.is_empty()) && !r.get(has_active_prompts),
        move |_| {
            vstack()
                .fill_width()
                .padding(Edges::top(88.0))
                .align(Align::Center)
                .spacing(6.0)
                .child(voice::whisper("Start a conversation").foreground(ColorToken::LabelTertiary))
        },
    );

    let queued_banner = show(
        move |r| r.with(timeline_state, |snap| !snap.queued_offline.is_empty()),
        move |_| {
            hstack()
                .test_id("timeline-queued-offline")
                .fill_width()
                .distribute(Distribute::End)
                .child(
                    voice::micro(move |r: &mut ReadCx<'_>| {
                        let count = r.with(timeline_state, |snap| snap.queued_offline.len());
                        format!("Queued offline · {count} pending")
                    })
                    .padding(Edges::from([
                        Some(Length::Px(4.0)),
                        Some(Length::Px(10.0)),
                        Some(Length::Px(4.0)),
                        Some(Length::Px(10.0)),
                    ]))
                    .corner_radius(10.0)
                    .background(ColorToken::Recessed)
                    .foreground(ColorToken::LabelSecondary),
                )
        },
    );

    let h_pad = if compact { 16.0 } else { 28.0 };
    scroll_view(Axis::Vertical)
        .test_id("thread-timeline")
        .grow(1.0)
        .basis(0.0)
        .min_width(0.0)
        .min_height(0.0)
        .child(
            vstack()
                .fill_width()
                .align(Align::Center)
                .padding(Edges::from([
                    Some(Length::Px(16.0)),
                    Some(Length::Px(h_pad)),
                    Some(Length::Px(28.0)),
                    Some(Length::Px(h_pad)),
                ]))
                .child(
                    vstack()
                        .fill_width()
                        .max_width(720.0)
                        .spacing(28.0)
                        .child(older_banner)
                        .child(empty_state)
                        .child(each(turns, move |build, _, row| {
                            let initial = build.read(|r| r.try_get(row));
                            match initial {
                                Some((idx, turn)) => {
                                    turn_view(build, idx, row, turn, on_select_proc.clone())
                                }
                                None => vstack().decorative(),
                            }
                        }))
                        .child(queued_banner),
                ),
        )
}

#[ui]
fn turn_view(
    _build: &mut BuildCx<'_>,
    index: usize,
    row: RowSignal<(usize, TimelineTurn)>,
    initial: TimelineTurn,
    on_select_proc: impl Fn(&mut WriteCx<'_>, ProcInstance) + Clone + 'static,
) -> El {
    let mut column = vstack()
        .test_id(format!("timeline-turn-{index}"))
        .fill_width()
        .spacing(12.0);

    // 1. User Prompt (Right-aligned soft recessed bubble, zero border, zero drop shadow)
    if let Some(user) = initial.user.as_ref() {
        column = column.child(user_prompt_bubble(user));
    }

    // 2. Intermediate work (Live Working strip or Settled 1-Line RunFold on pure paper)
    let work_view = keyed(
        move |r| {
            r.try_get(row).map_or_else(
                || "none".to_owned(),
                |(_, t)| match &t.work {
                    Some(TurnWorkView::Working { active_steps, .. }) => {
                        format!("working:{}", active_steps.len())
                    }
                    Some(TurnWorkView::Settled(fold)) => {
                        format!(
                            "settled:{}:{}:{}:{}",
                            fold.step_count,
                            fold.additions,
                            fold.deletions,
                            fold.duration_ms.unwrap_or(0)
                        )
                    }
                    None => "none".into(),
                },
            )
        },
        move |build, _| {
            let work = build.read(|r| r.try_get(row).and_then(|(_, t)| t.work));
            match work {
                Some(TurnWorkView::Working { active_steps, .. }) => {
                    working_strip(build, &active_steps, on_select_proc.clone())
                }
                Some(TurnWorkView::Settled(fold)) => {
                    run_fold_view(build, index, fold, on_select_proc.clone())
                }
                None => vstack().decorative(),
            }
        },
    );
    column = column.child(work_view);

    // 3. Full-bleed Markdown prose (`octara-markdown`) + quiet Copy action on settled replies
    let markdown_slot = keyed(
        move |r| {
            r.try_get(row).map_or_else(
                || "empty".to_owned(),
                |(_, t)| {
                    let is_live = matches!(t.work, Some(TurnWorkView::Working { .. }));
                    format!("{is_live}:{}", t.assistant_markdown.len())
                },
            )
        },
        move |build, _| {
            let turn = build.read(|r| r.try_get(row).map(|(_, t)| t));
            let Some(turn) = turn else {
                return vstack().decorative();
            };
            if turn.assistant_markdown.trim().is_empty() {
                return vstack().decorative();
            }
            let is_live = matches!(turn.work, Some(TurnWorkView::Working { .. }));
            let md = turn.assistant_markdown;
            let copied = build.signal(false);
            let copy_text = md.clone();
            let mut block = vstack()
                .test_id(format!("turn-markdown-{index}"))
                .fill_width()
                .spacing(6.0)
                .child(markdown_with(build, md, quiet_markdown_config()));

            if !is_live {
                block =
                    block.child(
                        hstack()
                            .fill_width()
                            .spacing(6.0)
                            .align(Align::Center)
                            .child(
                                hstack()
                                    .test_id(format!("turn-copy-{index}"))
                                    .semantic_role(SemanticRole::Button)
                                    .label("Copy response")
                                    .padding(Edges::from([
                                        Some(Length::Px(4.0)),
                                        Some(Length::Px(7.0)),
                                        Some(Length::Px(4.0)),
                                        Some(Length::Px(7.0)),
                                    ]))
                                    .spacing(4.0)
                                    .align(Align::Center)
                                    .corner_radius(Radius::CONTROL)
                                    .cursor(CursorStyle::PointingHand)
                                    .for_state(octara::State::HOVER, |p| {
                                        p.background(ColorToken::FillHover)
                                    })
                                    .on_tap(move |w| {
                                        w.write_clipboard(
                                            vec![ClipboardItem::Text(copy_text.clone())],
                                            |_, _| {},
                                        );
                                        w.set(copied, true);
                                    })
                                    .child(
                                        icon(symbols::copy_doc())
                                            .size(11.5)
                                            .foreground(ColorToken::LabelTertiary)
                                            .decorative(),
                                    )
                                    .child(voice::micro(move |r: &mut ReadCx<'_>| {
                                        if r.get(copied) { "Copied" } else { "Copy" }
                                    })),
                            ),
                    );
            }
            block
        },
    );
    column = column.child(markdown_slot);

    // 4. Optional Checkpoint boundary
    if let Some(cp) = initial.checkpoint.as_deref() {
        column = column.child(checkpoint_divider(cp));
    }

    column
}

fn user_prompt_bubble(prompt: &UserPromptView) -> El {
    let mut bubble = vstack()
        .max_width(540.0)
        .padding(Edges::from([
            Some(Length::Px(10.0)),
            Some(Length::Px(15.0)),
            Some(Length::Px(10.0)),
            Some(Length::Px(15.0)),
        ]))
        .spacing(4.0)
        .corner_radius(16.0)
        .background(ColorToken::Recessed)
        .child(
            voice::prose(prompt.markdown.clone())
                .font_size(14.5)
                .selectable(true),
        );

    if !prompt.attachments.is_empty() {
        let names = prompt
            .attachments
            .iter()
            .map(|a| a.title.as_str())
            .collect::<Vec<_>>()
            .join(" · ");
        bubble = bubble.child(voice::micro(names).foreground(ColorToken::LabelSecondary));
    }

    hstack()
        .fill_width()
        .distribute(Distribute::End)
        .child(bubble)
}

fn checkpoint_divider(label: &str) -> El {
    let text_label = if label.trim().is_empty() {
        "Checkpoint".to_owned()
    } else {
        label.to_owned()
    };
    hstack()
        .fill_width()
        .spacing(12.0)
        .align(Align::Center)
        .padding(Edges::vertical(4.0))
        .child(
            hstack()
                .grow(1.0)
                .height(0.5)
                .background(ColorToken::Separator)
                .decorative(),
        )
        .child(voice::micro(text_label))
        .child(
            hstack()
                .grow(1.0)
                .height(0.5)
                .background(ColorToken::Separator)
                .decorative(),
        )
}
