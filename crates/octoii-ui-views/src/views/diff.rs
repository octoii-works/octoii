//! Changes / Diff view with Unified & Split layouts, memoized syntax highlighting,
//! inline line comments, and revert/commit actions.

use std::{fmt, sync::Arc};

use octara::{prelude::*, runtime::task::AsyncMemo, view::Rich};
use octara_icons as icons;
use octara_kit::{
    ButtonVariant as Variant, DialogOptions, Size as ControlSize, button, dialog,
    headless::DisclosureState, icon_button, parts::button_part, popover, separator, text_area,
    text_field,
};
use octoii_client::workspace::{DiffFile, DiffLine, DiffLineKind, DiffScope, WorkspaceDiff};
use octoii_core::view::{ViewAnchor, ViewKind};

use octoii_ui_core::{
    App,
    design::{
        code::{SOURCE_PREVIEW_BYTES, paint_source, source_language},
        popups::{picker_option, picker_popup},
        surface::picker_trigger,
    },
    theme::{DIFF_ADDED, DIFF_REMOVED, DiffMarkers, WELL},
};

use super::{
    ViewOwner, committed_generation, diff_id, loaded, prefix, preview_viewport, query,
    selectable_row, source_code, status, toolbar, viewport,
};
use crate::panel::{PanelState, TabKey};

#[derive(Clone)]
pub(super) enum DiffSource {
    Workspace,
    View(Arc<DiffTarget>),
}

pub(super) struct DiffTarget {
    pub owner: ViewOwner,
    pub old: Option<String>,
    pub new: Option<String>,
    pub path: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Default)]
enum DiffLayout {
    #[default]
    Unified,
    Split,
}

impl fmt::Display for DiffLayout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unified => "unified",
            Self::Split => "split",
        })
    }
}

pub(super) fn changes(b: &mut BuildCx<'_>, app: App, thread: &str, source: DiffSource) -> El {
    let panel = PanelState::from_context(b);
    let thread = Arc::<str>::from(thread);
    let read_thread = thread.clone();
    let layout = b.signal(DiffLayout::Unified);
    let workspace = matches!(source, DiffSource::Workspace);
    let revisions = match &source {
        DiffSource::View(target) => Some((target.old.clone(), target.new.clone())),
        _ => None,
    };
    let queried = diff_query(b, app, &thread, revisions, move |r| {
        if workspace {
            panel.change_scope(r, &read_thread)
        } else {
            DiffScope::Uncommitted
        }
    });
    let scope = if workspace {
        scope_menu(b, panel, &thread)
    } else {
        el()
    };
    col()
        .test_id("panel-changes")
        .size(rel(1.0))
        .min_w(0)
        .min_h(0)
        .child(
            toolbar()
                .child(scope)
                .child(spacer())
                .child(keyed(
                    move |r| r.get(layout),
                    move |_, current| {
                        let (glyph, label, next) = match current {
                            DiffLayout::Unified => {
                                (icons::COLUMNS_2, "Side by side", DiffLayout::Split)
                            }
                            DiffLayout::Split => {
                                (icons::LAYOUT_LIST, "Unified", DiffLayout::Unified)
                            }
                        };
                        icon_button(glyph, label)
                            .test_id("panel-diff-layout")
                            .on_press(move |w| w.set(layout, next))
                    },
                ))
                .child(
                    icon_button(icons::REFRESH_CW, "Refresh changes")
                        .test_id("panel-diff-refresh")
                        .on_press(move |w| queried.refresh(w)),
                ),
        )
        .child(separator())
        .child(loaded(queried, "Loading changes…", move |b, diff| {
            diff_body(b, app, &thread, &source, layout, diff.clone(), queried)
        }))
}

fn diff_query(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    revisions: Option<(Option<String>, Option<String>)>,
    scope: impl Fn(&mut ReadCx<'_>) -> DiffScope + 'static,
) -> AsyncMemo<Arc<WorkspaceDiff>> {
    let thread = Arc::<str>::from(thread);
    let read_thread = thread.clone();
    let revisions = revisions.filter(|(old, new)| old.is_some() || new.is_some());
    query(
        b,
        app,
        move |r| (scope(r), committed_generation(r, app, &read_thread)),
        move |runtime, (scope, _)| {
            let thread = thread.clone();
            let revisions = revisions.clone();
            async move {
                match revisions {
                    Some((old, new)) => runtime.workspace_diff_revisions(&thread, old, new).await,
                    None => runtime.workspace_diff(&thread, scope).await,
                }
            }
        },
    )
}

pub(super) fn target_inline(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    old: Option<String>,
    new: Option<String>,
    path: Option<String>,
) -> El {
    let request = diff_query(b, app, thread, Some((old, new)), |_| DiffScope::Uncommitted);
    col()
        .min_w(0)
        .child(loaded(request, "Loading changes…", move |b, diff| {
            changes_inline(b, app, diff.clone(), path.as_deref())
        }))
}

pub(super) fn changes_inline(
    b: &mut BuildCx<'_>,
    app: App,
    diff: Arc<WorkspaceDiff>,
    path: Option<&str>,
) -> El {
    let visible = visible_files(&diff, path);
    let body = preview_viewport().test_id("inline-changes").p(4);
    match visible.as_slice() {
        [] => body.child(status(if diff.files.is_empty() {
            "No changes in this scope"
        } else {
            "This file is outside the current comparison."
        })),
        &[index] => {
            let file = &diff.files[index];
            body.child(
                diff_file_label(file)
                    .px(6)
                    .min_h(26)
                    .test_id(format!("inline-change-file-{}", file.path)),
            )
            .child(diff_file_inline(b, app, diff, index))
        }
        _ => {
            let opened = b.signal(None::<usize>);
            body.children(visible.into_iter().map(|index| {
                let open = b.binding(
                    move |r| r.get(opened) == Some(index),
                    move |w, open| w.set(opened, open.then_some(index)),
                );
                let disclosure = DisclosureState::new(b, open);
                let file = &diff.files[index];
                let label = diff_file_label(file).child(keyed(
                    move |r| disclosure.is_open(r),
                    |_, open| {
                        icon(
                            if *open {
                                icons::CHEVRON_DOWN
                            } else {
                                icons::CHEVRON_RIGHT
                            }
                            .into(),
                        )
                        .size(13)
                        .text_color(ColorToken::TextMuted)
                        .a11y_hidden()
                    },
                ));
                let file_id = format!("inline-change-file-{}", file.path);
                let diff = diff.clone();
                col()
                    .min_w(0)
                    .child(disclosure.button(selectable_row(label).px(6).py(0).test_id(file_id)))
                    .child(disclosure.panel(move |b| diff_file_inline(b, app, diff.clone(), index)))
            }))
        }
    }
}

fn visible_files(diff: &WorkspaceDiff, path: Option<&str>) -> Vec<usize> {
    diff.files
        .iter()
        .enumerate()
        .filter(|(_, file)| path.is_none_or(|path| path == file.path))
        .map(|(index, _)| index)
        .collect()
}

fn diff_file_label(file: &DiffFile) -> El {
    row()
        .w(rel(1.0))
        .align(AlignItems::Center)
        .gap(6)
        .child(
            icon(icons::FILE_DIFF.into())
                .size(13)
                .text_color(ColorToken::TextMuted)
                .a11y_hidden(),
        )
        .child(
            text(file.path.clone())
                .text_size(FontSizeToken::Sm)
                .min_w(0)
                .grow(1.)
                .text_overflow(TextOverflow::Ellipsis),
        )
        .child(text(format!("+{}", file.added)).text_color(DIFF_ADDED))
        .child(text(format!("−{}", file.removed)).text_color(DIFF_REMOVED))
}

fn scope_label(scope: DiffScope) -> &'static str {
    match scope {
        DiffScope::LastTurn => "Last turn",
        DiffScope::Uncommitted => "Uncommitted",
        DiffScope::Branch => "Branch",
    }
}

fn scope_menu(b: &mut BuildCx<'_>, panel: PanelState, thread: &str) -> El {
    let open = b.signal(false);
    let thread = Arc::<str>::from(thread);
    let read_thread = thread.clone();
    let scope = b.memo(move |r| panel.change_scope(r, &read_thread));
    let label = b.memo(move |r| scope_label(r.get(scope)).to_owned());
    let trigger = picker_trigger(None, label, Variant::Ghost)
        .label("Change scope")
        .a11y_value(label);
    popover(
        b,
        "panel-diff-scope",
        open.into(),
        picker_popup()
            .placement(Placement::BELOW.fit(true))
            .min_width(160.0),
        trigger,
        move |_| {
            col().children(
                [
                    (DiffScope::LastTurn, "last-turn"),
                    (DiffScope::Uncommitted, "uncommitted"),
                    (DiffScope::Branch, "branch"),
                ]
                .into_iter()
                .map(|(option, id)| {
                    let thread = thread.clone();
                    picker_option(scope_label(option))
                        .test_id(format!("panel-diff-scope-{id}"))
                        .selected(move |r: &mut ReadCx<'_>| r.get(scope) == option)
                        .on_press(move |w| {
                            panel.set_change_scope(w, &thread, option);
                            w.set(open, false);
                        })
                }),
            )
        },
    )
}

fn diff_body(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    source: &DiffSource,
    layout: Signal<DiffLayout>,
    diff: Arc<WorkspaceDiff>,
    request: AsyncMemo<Arc<WorkspaceDiff>>,
) -> El {
    if diff.files.is_empty() {
        return status("No changes in this scope").test_id("panel-diff-empty");
    }
    let panel = PanelState::from_context(b);
    let thread = Arc::<str>::from(thread);
    let read_thread = thread.clone();
    let source = source.clone();
    let read_source = source.clone();
    let filtered = match &source {
        DiffSource::Workspace => None,
        DiffSource::View(target) => target.path.clone(),
    };
    let visible = visible_files(&diff, filtered.as_deref());
    let Some(first) = visible.first().copied() else {
        return status("This file is outside the current comparison.");
    };
    let selection = b.signal(first);
    let read_diff = diff.clone();
    let read_visible = visible.clone();
    let change_path = b.memo(move |r| panel.change_path(r, &read_thread));
    let picked = b.memo(move |r| match &read_source {
        DiffSource::Workspace => {
            let path = r.get(change_path);
            read_visible
                .iter()
                .copied()
                .find(|index| Some(&read_diff.files[*index].path) == path.as_ref())
                .unwrap_or(first)
        }
        DiffSource::View(_) => r.get(selection),
    });
    let paths = diff.clone();
    let row_thread = thread.clone();
    let row_source = source.clone();
    let selected_file = diff.clone();
    let actions_thread = thread.clone();
    let actions_diff = diff.clone();
    let selectable = matches!(source, DiffSource::Workspace);
    if selectable {
        let watch_diff = diff.clone();
        let watch_thread = thread.clone();
        b.watch(
            move |r| r.get(picked),
            move |w, index, _| {
                let path = &watch_diff.files[*index].path;
                let current = w.read(|r| panel.change_path(r, &watch_thread));
                if current.as_ref() != Some(path) {
                    panel.set_change_path(w, &watch_thread, path.clone());
                }
            },
        );
    }
    col()
        .grow(1.0)
        .basis(0)
        .min_h(0)
        .min_w(0)
        .child(
            col()
                .test_id("panel-diff-files")
                .max_h(134)
                .p(4)
                .overflow_y(Overflow::Scroll)
                .children(visible.into_iter().map(|index| {
                    let file = &paths.files[index];
                    let path = file.path.clone();
                    let thread = row_thread.clone();
                    let source = row_source.clone();
                    selectable_row(diff_file_label(file))
                        .px(6)
                        .py(0)
                        .test_id(format!("panel-diff-file-{}", file.path))
                        .style_with(move |r, style| {
                            if r.get(picked) == index {
                                style.bg(ColorToken::SurfaceSelected)
                            } else {
                                style
                            }
                        })
                        .on_press(move |w| match source {
                            DiffSource::Workspace => {
                                panel.set_change_path(w, &thread, path.clone())
                            }
                            DiffSource::View(_) => w.set(selection, index),
                        })
                })),
        )
        .child(separator())
        .child(keyed(
            move |r| r.get(picked),
            move |b, index| {
                let file = &selected_file.files[*index];
                let owner = match &source {
                    DiffSource::Workspace => ViewOwner::new(
                        app,
                        panel,
                        &thread,
                        TabKey::Changes,
                        diff_id(Some(&file.path)),
                    ),
                    DiffSource::View(target) => target.owner.clone(),
                };
                diff_file(b, owner, selected_file.clone(), *index, layout)
            },
        ))
        .children(
            selectable.then(|| {
                diff_actions(b, app, panel, actions_thread, actions_diff, picked, request)
            }),
        )
}

#[derive(Clone)]
struct LineComment {
    row: usize,
    owner: ViewOwner,
    anchor: ViewAnchor,
    evidence: String,
}

struct DiffReader {
    owner: ViewOwner,
    path: String,
    comparison: String,
    comment: Signal<Option<LineComment>>,
    draft: Signal<String>,
    painted: Vec<Rich>,
    diff: Arc<WorkspaceDiff>,
    file_index: usize,
}

impl DiffReader {
    fn lines(&self) -> &[DiffLine] {
        &self.diff.files[self.file_index].lines
    }
}

fn diff_file(
    b: &mut BuildCx<'_>,
    owner: ViewOwner,
    diff: Arc<WorkspaceDiff>,
    file_index: usize,
    layout: Signal<DiffLayout>,
) -> El {
    let file = &diff.files[file_index];
    if file.lines.is_empty() {
        return status("No textual differences for this file.");
    }
    let comment = b.signal(None::<LineComment>);
    let draft = b.signal(String::new());
    let comparison = match (diff.old.as_deref(), diff.new.as_deref()) {
        (Some(old), Some(new)) => format!(" ({old} → {new})"),
        (Some(old), None) => format!(" (from {old})"),
        (None, Some(new)) => format!(" (to {new})"),
        (None, None) => String::new(),
    };
    let reader = Arc::new(DiffReader {
        owner,
        path: file.path.clone(),
        comparison,
        comment,
        draft,
        painted: paint_diff(file),
        diff,
        file_index,
    });
    viewport()
        .test_id("panel-diff-lines")
        .on_command("panel.diff.comment", |w| {
            w.focus("panel-diff-comment-input")
        })
        .child(keyed(
            move |r| r.get(layout),
            move |b, layout| {
                let rows = match layout {
                    DiffLayout::Unified => {
                        (0..reader.lines().len()).map(DiffRow::Unified).collect()
                    }
                    DiffLayout::Split => side_by_side_indexed(reader.lines()),
                };
                let rows = b.list_from(rows.into_iter().enumerate());
                let reader = reader.clone();
                virtual_each(
                    rows,
                    VirtualOptions {
                        estimated_row_height: 23.0,
                        ..VirtualOptions::default()
                    },
                    move |b, index, value| {
                        let Some(value) = b.read(|r| r.try_get(value)) else {
                            return el();
                        };
                        diff_row(value, *index, &reader)
                    },
                )
            },
        ))
}

fn paint_diff(file: &DiffFile) -> Vec<Rich> {
    let size = file
        .lines
        .iter()
        .map(|line| line.text.len() + 1)
        .sum::<usize>();
    let language = source_language(&file.path);
    file.lines
        .iter()
        .map(|line| {
            if size <= SOURCE_PREVIEW_BYTES
                && let Some(mut painted) = paint_source(&line.text, language)
                && painted.len() == 1
            {
                return painted.remove(0);
            }
            Rich::from(line.text.as_str())
        })
        .collect()
}

fn diff_file_inline(b: &mut BuildCx<'_>, app: App, diff: Arc<WorkspaceDiff>, index: usize) -> El {
    let file = &diff.files[index];
    if file.lines.is_empty() {
        return status("No textual differences for this file.");
    }
    let rows = b.list_from(paint_diff(file).into_iter().enumerate());
    col()
        .test_id("inline-diff-lines")
        .h((file.lines.len() as f32 * 23.).min(300.))
        .min_w(0)
        .overflow_y(Overflow::Scroll)
        .selectable(true)
        .child(virtual_each(
            rows,
            VirtualOptions {
                estimated_row_height: 23.0,
                ..VirtualOptions::default()
            },
            move |b, line_index, row| {
                let Some(painted) = b.read(|r| r.try_get(row)) else {
                    return el();
                };
                let line = &diff.files[index].lines[*line_index];
                diff_line(app, line, DiffColumn::Unified, painted)
                    .test_id(format!("inline-diff-line-{line_index}"))
            },
        ))
}

#[derive(Clone, Copy)]
enum DiffRow {
    Unified(usize),
    Split(Option<usize>, Option<usize>),
}

fn side_by_side_indexed(lines: &[DiffLine]) -> Vec<DiffRow> {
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
                rows.push(DiffRow::Unified(line_idx));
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

fn diff_row(line: DiffRow, index: usize, reader: &Arc<DiffReader>) -> El {
    let visual = match line {
        DiffRow::Unified(entry) => diff_cell(Some(entry), DiffColumn::Unified, index, reader),
        DiffRow::Split(old, new) => row()
            .min_w(0)
            .child(
                diff_cell(old, DiffColumn::Old, index, reader)
                    .grow(1.)
                    .basis(0),
            )
            .child(el().w(1).bg(ColorToken::Border))
            .child(
                diff_cell(new, DiffColumn::New, index, reader)
                    .grow(1.)
                    .basis(0),
            ),
    };
    let comment = reader.comment;
    let reader = reader.clone();
    col().w(rel(1.0)).min_w(0).child(visual).child(show(
        move |r| {
            r.with(comment, |comment| {
                comment.as_ref().is_some_and(|comment| comment.row == index)
            })
        },
        move |_| comment_editor(&reader),
    ))
}

fn diff_cell(
    entry: Option<usize>,
    column: DiffColumn,
    index: usize,
    reader: &Arc<DiffReader>,
) -> El {
    let Some(line_idx) = entry else {
        return el().min_w(0).min_h(23).bg(ColorToken::Surface);
    };
    let app = reader.owner.app;
    let line = &reader.lines()[line_idx];
    let visual = diff_line(app, line, column, reader.painted[line_idx].clone());
    if line.kind == DiffLineKind::Header {
        return visual.test_id(format!("panel-diff-hunk-{index}"));
    }
    let (anchor, side) = match column {
        DiffColumn::Unified => (line.new.or(line.old), "unified"),
        DiffColumn::Old => (line.old, "old"),
        DiffColumn::New => (line.new, "new"),
    };
    let Some(number) = anchor else { return visual };
    let (sign, color) = line_marker(line.kind);
    let part = if matches!(column, DiffColumn::Old) || line.kind == DiffLineKind::Removed {
        "old"
    } else {
        "new"
    };
    let reader = reader.clone();
    button_part(visual, ControlSize::Sm, Variant::Ghost)
        .px(6)
        .py(0)
        .min_h(23)
        .rounded(0)
        .justify(JustifyContent::Start)
        .test_id(format!("panel-diff-line-{side}-{index}"))
        .label(format!("Comment on {part} line {number}"))
        .style_with(move |r, style| diff_tint(r, style, app, color, 0.16))
        .on_press(move |w| {
            let anchor = ViewAnchor::Lines {
                start: number,
                end: number,
            };
            let evidence = format!(
                "{}:{} ({part}){}\n{sign}{}",
                reader.path,
                number,
                reader.comparison,
                prefix(&reader.lines()[line_idx].text, 12 * 1024)
            );
            reader.owner.select(w, anchor.clone());
            w.set(reader.draft, String::new());
            w.set(
                reader.comment,
                Some(LineComment {
                    row: index,
                    owner: reader.owner.clone(),
                    anchor,
                    evidence,
                }),
            );
            w.request_command_after_commit("panel.diff.comment");
        })
}

fn line_marker(kind: DiffLineKind) -> (&'static str, ColorToken) {
    match kind {
        DiffLineKind::Added => ("+", DIFF_ADDED),
        DiffLineKind::Removed => ("−", DIFF_REMOVED),
        _ => (" ", ColorToken::Text),
    }
}

fn diff_line(app: App, line: &DiffLine, column: DiffColumn, painted: Rich) -> El {
    if line.kind == DiffLineKind::Header {
        return source_code(line.text.as_str(), app)
            .min_w(0)
            .min_h(23)
            .py(3)
            .px(10)
            .text_color(ColorToken::TextMuted)
            .bg(WELL);
    }
    let number = |line: Option<u64>| line.map(|value| value.to_string()).unwrap_or_default();
    let (sign, color) = line_marker(line.kind);
    let old = number(line.old);
    let new = number(line.new);
    let numbers = [old, new]
        .into_iter()
        .enumerate()
        .filter_map(|(index, number)| {
            let visible = matches!(column, DiffColumn::Unified)
                || matches!(column, DiffColumn::Old) == (index == 0);
            visible.then(|| {
                source_code(number, app)
                    .w(28)
                    .shrink(0.)
                    .text_align(TextAlign::End)
                    .text_color(ColorToken::TextMuted)
                    .a11y_hidden()
            })
        });
    row()
        .align(AlignItems::Center)
        .gap(5)
        .px(6)
        .min_h(23)
        .min_w(0)
        .overflow_x(Overflow::Hidden)
        .child(
            row()
                .min_h(23)
                .shrink(0.)
                .align(AlignItems::Center)
                .gap(5)
                .style_with(move |r, style| diff_tint(r, style, app, color, 0.20))
                .children(numbers)
                .child(
                    source_code(
                        bind(move |r| {
                            if r.get(app.appearance.theme.diff_markers()) == DiffMarkers::PlusMinus
                            {
                                sign
                            } else {
                                ""
                            }
                        }),
                        app,
                    )
                    .w(12)
                    .shrink(0.)
                    .a11y_hidden(),
                ),
        )
        .child(
            source_code(painted, app)
                .text_color(ColorToken::Text)
                .grow(1.)
                .min_w(0),
        )
}

fn diff_tint(
    r: &mut ReadCx<'_>,
    style: StylePatch,
    app: App,
    color: ColorToken,
    amount: f32,
) -> StylePatch {
    if matches!(color, DIFF_ADDED | DIFF_REMOVED)
        && r.get(app.appearance.theme.diff_markers()) == DiffMarkers::Color
    {
        style.bg(ColorToken::Surface.mix(color, amount))
    } else {
        style
    }
}

fn comment_editor(reader: &DiffReader) -> El {
    let comment = reader.comment;
    let draft = reader.draft;
    let submit = move |w: &mut WriteCx<'_>| {
        let Some(line) = w.get(comment) else { return };
        let note = w.get(draft);
        let note = note.trim();
        if note.is_empty() {
            return;
        }
        line.owner.stage_text(
            w,
            ViewKind::Diff,
            line.anchor,
            &line.evidence,
            Some(note.into()),
        );
        w.set(comment, None);
    };
    col()
        .test_id("panel-diff-comment")
        .p(8)
        .gap(6)
        .bg(ColorToken::Surface)
        .child(
            text_area(draft.into())
                .test_id("panel-diff-comment-input")
                .label("Comment on this line")
                .placeholder("What should change here?")
                .w(rel(1.0))
                .rows(1, 4)
                .submit_on_enter()
                .on_submit(submit),
        )
        .child(
            row()
                .justify(JustifyContent::End)
                .gap(6)
                .child(
                    button("Cancel", ControlSize::Sm, Variant::Ghost)
                        .test_id("panel-diff-comment-cancel")
                        .on_press(move |w| w.set(comment, None)),
                )
                .child(
                    button("Add to Composer", ControlSize::Sm, Variant::Primary)
                        .test_id("panel-diff-comment-add")
                        .disabled(bind(move |r| {
                            r.with(draft, |draft| draft.trim().is_empty())
                        }))
                        .on_press(submit),
                ),
        )
}

fn diff_actions(
    b: &mut BuildCx<'_>,
    app: App,
    panel: PanelState,
    thread: Arc<str>,
    diff: Arc<WorkspaceDiff>,
    selected: ReadSignal<usize>,
    query: AsyncMemo<Arc<WorkspaceDiff>>,
) -> El {
    let revert_confirmation = b.signal(false);
    let commit_editor = b.signal(false);
    let message = b.signal(String::new());
    let busy = b.signal(false);
    let action_scope = b.scope();
    let read_thread = thread.clone();
    let revert_thread = thread.clone();
    let commit_thread = thread;
    let revert_path = diff.clone();
    let running = move |r: &mut ReadCx<'_>| {
        r.get(busy) || panel.change_scope(r, &read_thread) != DiffScope::Uncommitted
    };
    col()
        .child(separator())
        .child(
            toolbar()
                .test_id("panel-diff-actions")
                .child(spacer())
                .child(
                    button("Revert", ControlSize::Sm, Variant::Ghost)
                        .test_id("panel-diff-revert")
                        .disabled(bind(running.clone()))
                        .on_press(move |w| w.set(revert_confirmation, true)),
                )
                .child(
                    button("Commit", ControlSize::Sm, Variant::Secondary)
                        .test_id("panel-diff-commit")
                        .disabled(bind(running))
                        .on_press(move |w| {
                            w.set(message, String::new());
                            w.set(commit_editor, true);
                        }),
                ),
        )
        .child(dialog(
            "panel-revert-dialog",
            "Revert changes?",
            revert_confirmation.into(),
            DialogOptions::default(),
            move |b| {
                let path = revert_path.files[b.sample(selected)].path.clone();
                let thread = revert_thread.clone();
                col()
                    .gap(8)
                    .child(text(format!("Discard the uncommitted changes in {path}?")))
                    .child(
                        button("Revert file", ControlSize::Sm, Variant::Destructive)
                            .test_id("panel-diff-revert-confirm")
                            .on_press(move |w| {
                                w.set(revert_confirmation, false);
                                run_mutation(
                                    w,
                                    app,
                                    action_scope,
                                    busy,
                                    query,
                                    thread.clone(),
                                    WorkspaceMutation::Revert(path.clone()),
                                );
                            }),
                    )
            },
        ))
        .child(dialog(
            "panel-commit-dialog",
            "Commit uncommitted changes",
            commit_editor.into(),
            DialogOptions::default(),
            move |_| {
                let thread = commit_thread.clone();
                let submit = move |w: &mut WriteCx<'_>| {
                    let message = w.get(message);
                    let message = message.trim().to_owned();
                    if message.is_empty() {
                        return;
                    }
                    w.set(commit_editor, false);
                    run_mutation(
                        w,
                        app,
                        action_scope,
                        busy,
                        query,
                        thread.clone(),
                        WorkspaceMutation::Commit(message),
                    );
                };
                col()
                    .gap(8)
                    .child(
                        text_field(message.into())
                            .test_id("panel-diff-commit-message")
                            .label("Commit message")
                            .placeholder("Commit message")
                            .on_submit(submit.clone()),
                    )
                    .child(
                        button("Commit", ControlSize::Sm, Variant::Primary)
                            .test_id("panel-diff-commit-confirm")
                            .disabled(bind(move |r| {
                                r.with(message, |message| message.trim().is_empty())
                            }))
                            .on_press(submit),
                    )
            },
        ))
}

enum WorkspaceMutation {
    Revert(String),
    Commit(String),
}

fn run_mutation(
    w: &mut WriteCx<'_>,
    app: App,
    owner: ScopeId,
    busy: Signal<bool>,
    request: AsyncMemo<Arc<WorkspaceDiff>>,
    thread: Arc<str>,
    mutation: WorkspaceMutation,
) {
    w.set(busy, true);
    let runtime = app.runtime(w);
    w.spawn_in(app.scope, "modify workspace", move |task| async move {
        let result = match mutation {
            WorkspaceMutation::Revert(path) => runtime.workspace_revert(&thread, &path).await,
            WorkspaceMutation::Commit(message) => runtime.workspace_commit(&thread, &message).await,
        };
        task.write(|w| {
            if w.is_scope_alive(owner) {
                w.set(busy, false);
                if result.is_ok() {
                    request.refresh(w);
                }
            }
        });
        if let Err(error) = result {
            task.write(|w| app.report(w, error));
            return;
        }
        if let Ok(diff) = runtime
            .workspace_diff(&thread, DiffScope::Uncommitted)
            .await
        {
            task.write(|w| {
                w.update(app.workspace_info, |info| {
                    info.insert(thread.to_string(), Arc::new(diff))
                });
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn diff_line(old: Option<u64>, new: Option<u64>, kind: DiffLineKind, text: &str) -> DiffLine {
        DiffLine {
            old,
            new,
            kind,
            text: text.into(),
        }
    }

    #[test]
    fn split_diffs_keep_context_and_preserve_unpaired_lines() {
        let lines = [
            diff_line(None, None, DiffLineKind::Header, "@@"),
            diff_line(Some(1), None, DiffLineKind::Removed, "old"),
            diff_line(Some(2), None, DiffLineKind::Removed, "extra"),
            diff_line(None, Some(1), DiffLineKind::Added, "new"),
            diff_line(Some(3), Some(2), DiffLineKind::Context, "context"),
        ];
        let rows = side_by_side_indexed(&lines);
        assert!(matches!(&rows[0], DiffRow::Unified(0)));
        assert!(matches!(&rows[1], DiffRow::Split(Some(1), Some(3))));
        assert!(matches!(&rows[2], DiffRow::Split(Some(2), None)));
        assert!(matches!(&rows[3], DiffRow::Split(Some(4), Some(4))));
    }
}
