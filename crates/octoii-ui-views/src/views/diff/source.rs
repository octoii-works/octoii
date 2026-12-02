//! Virtualized diff text source, row layout, and Unified/Split line rendering.

use std::sync::Arc;

use octara::{prelude::*, view::Rich};
use octara_kit::button;
use octoii_client::workspace::{DiffLine, DiffLineKind, WorkspaceDiff};
use octoii_ui_core::{
    design::{
        code::{SOURCE_PREVIEW_BYTES, paint_source, source_language},
        menus::{ContextMenuAction, attach_context_menu},
    },
    theme::ThemeSettings,
};

use super::comments::{CommentContext, CommentHandler};
use crate::{
    panel::DiffLayout,
    views::{
        CODE_ROW_HEIGHT, code_rows, prefix,
        source::{LineExtents, MAX_LINE_PREVIEW_BYTES, next_revision, row_height, text_chunk},
        source_code, source_row_text, source_viewport, viewport,
    },
};

pub(super) struct DiffText {
    pub(super) diff: Arc<WorkspaceDiff>,
    file_index: usize,
    starts: Vec<usize>,
    revision: u64,
}

impl DiffText {
    pub(super) fn new(diff: Arc<WorkspaceDiff>, file_index: usize) -> Self {
        let lines = &diff.files[file_index].lines;
        let mut starts = Vec::with_capacity(lines.len() + 1);
        starts.push(0);
        let mut end = 0;
        for line in lines {
            end += line.text.len() + 1;
            starts.push(end);
        }
        Self {
            diff,
            file_index,
            starts,
            revision: next_revision(),
        }
    }

    pub(super) fn lines(&self) -> &[DiffLine] {
        &self.diff.files[self.file_index].lines
    }

    pub(super) fn line(&self, rank: usize) -> &str {
        text_chunk(self, self.starts[rank]..self.starts[rank + 1] - 1)
    }

    fn preview_line(&self, rank: usize) -> &str {
        prefix(self.line(rank), MAX_LINE_PREVIEW_BYTES)
    }

    fn label(&self, rank: usize) -> Rich {
        let text = self.preview_line(rank);
        if self.lines()[rank].kind != DiffLineKind::Header
            && self.len_bytes() <= SOURCE_PREVIEW_BYTES
            && text.len() < MAX_LINE_PREVIEW_BYTES
            && let Some(mut styled) = paint_source(
                text,
                source_language(&self.diff.files[self.file_index].path),
            )
            && styled.len() == 1
        {
            return styled.remove(0);
        }
        Rich::from(text)
    }

    pub(super) fn has_shortened_lines(&self) -> bool {
        self.lines()
            .iter()
            .any(|line| line.text.len() > MAX_LINE_PREVIEW_BYTES)
    }
}

impl ExternalTextSource for DiffText {
    fn revision(&self) -> u64 {
        self.revision
    }

    fn len_bytes(&self) -> usize {
        self.starts.last().copied().unwrap_or_default()
    }

    fn chunk_at(&self, byte: usize) -> Option<(usize, &str)> {
        if byte >= self.len_bytes() {
            return None;
        }
        let rank = self.starts.partition_point(|&start| start <= byte) - 1;
        let start = self.starts[rank];
        let text = self.lines()[rank].text.as_str();
        // Line separators are separate chunks so every line borrows the client snapshot.
        Some(if byte < start + text.len() {
            (start, text)
        } else {
            (byte, "\n")
        })
    }
}

#[derive(Clone)]
pub(super) enum DiffPresentation {
    Panel(CommentContext),
    Inline,
}

pub(super) fn diff_viewport(
    b: &mut BuildCx<'_>,
    cache: ExtentCache<DiffRowKey>,
    entries: &[(DiffRowKey, DiffRow)],
    text: Arc<DiffText>,
    theme: Store<ThemeSettings>,
    presentation: DiffPresentation,
) -> El {
    let extents = LineExtents {
        revision: next_revision(),
        rows: entries.len(),
        height: CODE_ROW_HEIGHT,
    };
    let rows = b.list_from(
        entries
            .iter()
            .cloned()
            .enumerate()
            .map(|(rank, (key, row))| (key, (rank, row))),
    );
    let body = match &presentation {
        DiffPresentation::Panel { .. } => viewport().test_id("panel-diff-lines").contain_content(),
        DiffPresentation::Inline => {
            let height = extents.offset(ExtentAxis::Row, extents.len(ExtentAxis::Row));
            col()
                .test_id("inline-diff-lines")
                .h(height.min(300.) as f32)
                .min_w(0)
                .contain_strict()
        }
    };
    let copy = text.clone();
    source_viewport(body).child(virtual_each_with_copy(
        rows,
        code_rows(cache)
            .row_label(|key| format!("{key:?}"))
            .measure_height(move |_, (rank, _), _| row_height(&extents, *rank)),
        move |b, _, row| {
            let (rank, row) = b.sample(row);
            match &presentation {
                DiffPresentation::Panel(comments) => diff_row(b, row, rank, &text, theme, comments),
                DiffPresentation::Inline => diff_line(
                    theme,
                    &text.lines()[rank],
                    DiffColumn::Unified,
                    text.label(rank),
                    None,
                )
                .min_w(rel(1.0))
                .test_id(format!("inline-diff-line-{rank}")),
            }
        },
        move |_, (_, row)| diff_copy(*row, &copy),
    ))
}

#[derive(Clone, Copy)]
pub(super) enum DiffRow {
    Unified(usize),
    Split(Option<usize>, Option<usize>),
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) enum DiffRowKey {
    Numbered { old: Option<u64>, new: Option<u64> },
}

pub(super) fn diff_rows(lines: &[DiffLine], layout: DiffLayout) -> Vec<(DiffRowKey, DiffRow)> {
    let rows: Vec<DiffRow> = match layout {
        DiffLayout::Unified => (0..lines.len())
            .filter(|&index| lines[index].kind != DiffLineKind::Header)
            .map(DiffRow::Unified)
            .collect(),
        DiffLayout::Split => side_by_side_indexed(lines),
    };
    rows.into_iter()
        .map(|row| {
            let key = match row {
                DiffRow::Unified(index) => {
                    let line = &lines[index];
                    DiffRowKey::Numbered {
                        old: line.old,
                        new: line.new,
                    }
                }
                DiffRow::Split(old, new) => DiffRowKey::Numbered {
                    old: old.and_then(|index| lines[index].old),
                    new: new.and_then(|index| lines[index].new),
                },
            };
            (key, row)
        })
        .collect()
}

pub(super) fn project_position(
    mut position: ExtentPosition<DiffRowKey>,
    rows: &[(DiffRowKey, DiffRow)],
) -> ExtentPosition<DiffRowKey> {
    if position.anchor == Some(AnchorState::End) {
        return position;
    }
    let Some(AnchorState::Row {
        key: anchor,
        offset,
    }) = position.anchor.take()
    else {
        return position;
    };
    let exact = rows.iter().find(|(key, _)| key == &anchor);
    let matched = exact.or_else(|| {
        let DiffRowKey::Numbered { old, new } = anchor;
        rows.iter().find(|(key, _)| match key {
            DiffRowKey::Numbered {
                old: row_old,
                new: row_new,
            } => (old.is_some() && old == *row_old) || (new.is_some() && new == *row_new),
        })
    });
    position.anchor = matched.map(|(key, _)| AnchorState::Row {
        key: key.clone(),
        offset,
    });
    position
}

fn diff_copy(row: DiffRow, text: &DiffText) -> VirtualRowText {
    match row {
        DiffRow::Unified(index) => source_row_text(text.preview_line(index)),
        DiffRow::Split(Some(old), Some(new)) => source_row_text(format!(
            "{}\n{}",
            text.preview_line(old),
            text.preview_line(new)
        )),
        DiffRow::Split(Some(index), _) | DiffRow::Split(_, Some(index)) => {
            source_row_text(text.preview_line(index))
        }
        DiffRow::Split(None, None) => source_row_text(""),
    }
}

pub(super) fn side_by_side_indexed(lines: &[DiffLine]) -> Vec<DiffRow> {
    let mut rows = Vec::new();
    let mut removed = Vec::new();
    let mut added = Vec::new();
    fn flush(rows: &mut Vec<DiffRow>, removed: &mut Vec<usize>, added: &mut Vec<usize>) {
        let count = removed.len().max(added.len());
        let mut removed = removed.drain(..);
        let mut added = added.drain(..);
        rows.extend((0..count).map(|_| DiffRow::Split(removed.next(), added.next())));
    }
    for (line_idx, line) in lines.iter().enumerate() {
        match line.kind {
            DiffLineKind::Added => added.push(line_idx),
            DiffLineKind::Removed => removed.push(line_idx),
            DiffLineKind::Context => {
                flush(&mut rows, &mut removed, &mut added);
                rows.push(DiffRow::Split(Some(line_idx), Some(line_idx)));
            }
            DiffLineKind::Header => {
                flush(&mut rows, &mut removed, &mut added);
            }
        }
    }
    flush(&mut rows, &mut removed, &mut added);
    rows
}

#[derive(Clone, Copy)]
enum DiffColumn {
    Unified,
    Old,
    New,
}

fn diff_row(
    b: &mut BuildCx<'_>,
    line: DiffRow,
    index: usize,
    text: &DiffText,
    theme: Store<ThemeSettings>,
    comments: &CommentContext,
) -> El {
    let comment_for = move |entry: usize| -> Option<CommentHandler> {
        let line_ref = &text.lines()[entry];
        let line_no = line_ref.new.or(line_ref.old)?;
        let path = comments.path.clone();
        let target = comments.target;
        let draft = comments.draft;
        Some(Arc::new(move |w: &mut WriteCx<'_>| {
            w.set(draft, String::new());
            w.set(target, Some((path.clone(), line_no)));
            w.focus("panel-diff-comment-input");
        }))
    };
    let visual = match line {
        DiffRow::Unified(entry) => diff_cell(
            b,
            Some(entry),
            DiffColumn::Unified,
            index,
            text,
            theme,
            comment_for(entry),
        ),
        DiffRow::Split(old, new) => diff_split_row(
            diff_cell(
                b,
                old,
                DiffColumn::Old,
                index,
                text,
                theme,
                old.and_then(comment_for),
            ),
            diff_cell(
                b,
                new,
                DiffColumn::New,
                index,
                text,
                theme,
                new.and_then(comment_for),
            ),
        ),
    };
    visual.min_w(rel(1.0))
}

#[ui]
fn diff_split_row(old: El, new: El) -> El {
    row()
        .min_w(0)
        .child(old.grow(1.).basis(0))
        .child(el().w(6.0).shrink(0.0).a11y_hidden())
        .child(new.grow(1.).basis(0))
}

#[ui]
fn diff_line_frame() -> El {
    row()
        .align(AlignItems::Center)
        .gap(4)
        .pl(0.0)
        .pr(10.0)
        .min_h(CODE_ROW_HEIGHT)
}

#[ui]
fn diff_gutter() -> El {
    row()
        .min_h(CODE_ROW_HEIGHT)
        .shrink(0.)
        .align(AlignItems::Center)
        .pl(2.0)
        .gap(3)
}

fn diff_cell(
    b: &mut BuildCx<'_>,
    entry: Option<usize>,
    column: DiffColumn,
    index: usize,
    text: &DiffText,
    theme: Store<ThemeSettings>,
    on_comment: Option<CommentHandler>,
) -> El {
    let Some(line_idx) = entry else {
        return el().min_w(0).min_h(CODE_ROW_HEIGHT);
    };
    let line = &text.lines()[line_idx];
    let body = diff_line(
        theme,
        line,
        column,
        text.label(line_idx),
        on_comment.clone(),
    );
    let side = match column {
        DiffColumn::Unified => "unified",
        DiffColumn::Old => "old",
        DiffColumn::New => "new",
    };
    let cell = body.test_id(format!("panel-diff-line-{side}-{index}"));
    if let Some(trigger) = on_comment {
        attach_context_menu(
            b,
            format!("diff-line-menu-{side}-{index}"),
            "Diff line actions",
            cell,
            move |_, _| {
                let trigger = trigger.clone();
                vec![
                    ContextMenuAction::new("comment", "Comment on line", move |w| {
                        trigger(w);
                    })
                    .test_id("panel-diff-comment-action"),
                ]
            },
        )
    } else {
        cell
    }
}

fn line_marker(kind: DiffLineKind) -> &'static str {
    match kind {
        DiffLineKind::Added => "+",
        DiffLineKind::Removed => "−",
        _ => " ",
    }
}

fn diff_line(
    theme: Store<ThemeSettings>,
    line: &DiffLine,
    column: DiffColumn,
    painted: Rich,
    on_comment: Option<CommentHandler>,
) -> El {
    let sign = line_marker(line.kind);
    let numbers = match column {
        DiffColumn::Unified => [Some(line.old), Some(line.new)],
        DiffColumn::Old => [Some(line.old), None],
        DiffColumn::New => [Some(line.new), None],
    };
    let numbers = numbers.into_iter().flatten().map(|number| {
        let label = source_code(number.map(|n| n.to_string()).unwrap_or_default(), theme)
            .w(20)
            .tabular_nums(true)
            .shrink(0.)
            .text_align(TextAlign::End)
            .text_color(ColorToken::TextMuted)
            .select_none()
            .a11y_hidden();
        if let Some((trigger, line_no)) = on_comment.clone().zip(number) {
            button("")
                .sm()
                .ghost()
                .on_press(move |w| trigger(w))
                .build()
                .label(format!("Comment on line {line_no}"))
                .p(0.0)
                .border(0.0)
                .min_h(0.0)
                .bg(Color::TRANSPARENT)
                .hover(|style| style.bg(ColorToken::Text.alpha(0.06)))
                .child(label)
        } else {
            label
        }
    });
    let leading_bar = match line.kind {
        DiffLineKind::Added => el()
            .w(2.0)
            .h(rel(1.0))
            .shrink(0.0)
            .light(|s| s.bg(ColorToken::Success.alpha(0.65)))
            .dark(|s| s.bg(ColorToken::Success.alpha(0.32)))
            .a11y_hidden(),
        DiffLineKind::Removed => el()
            .w(2.0)
            .h(rel(1.0))
            .shrink(0.0)
            .light(|s| s.bg(ColorToken::Danger.alpha(0.60)))
            .dark(|s| s.bg(ColorToken::Danger.alpha(0.32)))
            .a11y_hidden(),
        _ => el().w(2.0).h(rel(1.0)).shrink(0.0).a11y_hidden(),
    };
    let sign_color = match line.kind {
        DiffLineKind::Added => ColorToken::Success,
        DiffLineKind::Removed => ColorToken::Danger,
        _ => ColorToken::TextSubtle,
    };
    let body = diff_line_frame().child(leading_bar).child(
        diff_gutter().children(numbers).child(
            source_code(sign, theme)
                .w(10)
                .shrink(0.)
                .text_align(TextAlign::Center)
                .text_color(sign_color)
                .select_none()
                .a11y_hidden(),
        ),
    );
    let body = match line.kind {
        DiffLineKind::Added => body
            .light(|s| s.bg(ColorToken::Success.alpha(0.145)))
            .dark(|s| s.bg(ColorToken::Success.alpha(0.015))),
        DiffLineKind::Removed => body
            .light(|s| s.bg(ColorToken::Danger.alpha(0.125)))
            .dark(|s| s.bg(ColorToken::Danger.alpha(0.015))),
        _ => body,
    };
    let source = source_code(painted, theme).text_color(ColorToken::Text);
    match column {
        DiffColumn::Unified => body.child(source.shrink(0.)),
        DiffColumn::Old | DiffColumn::New => body
            .min_w(0)
            .overflow_x(Overflow::Hidden)
            .child(source.grow(1.).min_w(0)),
    }
}
