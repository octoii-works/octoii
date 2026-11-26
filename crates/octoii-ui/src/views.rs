use std::{
    collections::{BTreeSet, VecDeque},
    fmt,
    future::Future,
    sync::Arc,
};

use octara::{
    prelude::*,
    runtime::task::{AsyncMemo, AsyncState},
};
use octara_icons as icons;
use octara_kit::{
    ButtonVariant as Variant, DialogOptions, Size as ControlSize, button, button_part, data_table,
    dialog,
    headless::{
        DataTableState,
        data_table::{Column, SortMode},
    },
    icon_button, popover, separator, text_area, text_field,
};
use octoii_core::view::{
    ArtifactManifest, ChecklistStatus, DurableView, SurfaceContent, TableColumn, TableRow,
    ViewAnchor, ViewEvidence, ViewKind, ViewPayload, ViewRef, ViewTarget,
};
use octoii_runtime::{
    RuntimeHandle,
    workspace::{DiffFile, DiffLine, DiffLineKind, DiffScope, WorkspaceDiff},
};
use serde_json::{Value, json};

use crate::{
    App,
    panel::{self, TabKey},
    syntax::{self, Language},
    theme::{DIFF_ADDED, DIFF_REMOVED, DiffMarkers, SELECTED, ThemeVariant, WELL, mix},
};

pub(super) fn render(b: &mut BuildCx<'_>, app: App, thread: &str, key: &TabKey) -> El {
    match key {
        TabKey::Changes => changes(b, app, thread, DiffSource::Workspace),
        TabKey::Files => files(b, app, thread),
        TabKey::Terminals => terminal_index(b, app, thread),
        TabKey::Browser => browser_tab(b, app, thread),
        TabKey::Surfaces => surface_index(b, app, thread),
        TabKey::Artifacts => artifact_index(b, app, thread),
        TabKey::View(id) => durable(app, thread, id),
        TabKey::Terminal(id) => terminal(
            b,
            ViewOwner::new(app, thread, key.clone(), format!("terminal:{id}")),
            id,
        ),
        TabKey::Artifact(id) => {
            let owner = ViewOwner::new(app, thread, key.clone(), format!("artifact:{id}"));
            artifact(owner, id, None)
        }
        TabKey::Target(index) => match b.read(|r| app.panel.target(r, thread, *index)) {
            Some(target) => {
                let (id, _) = target_context(&target);
                target_view(b, ViewOwner::new(app, thread, key.clone(), id), target)
            }
            None => status("View unavailable"),
        },
    }
}

fn durable(app: App, thread: &str, id: &str) -> El {
    let owner = ViewOwner::new(app, thread, TabKey::View(id.into()), id.into());
    let tracked = owner.clone();
    col().size(rel(1.0)).min_w(0).min_h(0).child(keyed(
        move |r| {
            let view = app
                .data
                .thread(r, &tracked.thread)
                .and_then(|projection| projection.views.get(&tracked.id).cloned());
            DurableSelection(view)
        },
        move |b, selection| {
            let Some(view) = &selection.0 else {
                return status("View unavailable");
            };
            match &view.content {
                ViewPayload::Surface(content) => surface(b, owner.clone(), content),
                ViewPayload::Target(target) => target_view(b, owner.clone(), target.clone()),
            }
        },
    ))
}

#[derive(PartialEq)]
struct DurableSelection(Option<Arc<DurableView>>);

impl fmt::Display for DurableSelection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Some(view) => write!(f, "{}", view.revision),
            None => f.write_str("unavailable"),
        }
    }
}

#[derive(Clone)]
struct ViewOwner {
    app: App,
    thread: Arc<str>,
    key: TabKey,
    id: String,
}

impl ViewOwner {
    fn new(app: App, thread: &str, key: TabKey, id: String) -> Self {
        Self {
            app,
            thread: thread.into(),
            key,
            id,
        }
    }

    fn select(&self, w: &mut WriteCx<'_>, anchor: ViewAnchor) {
        self.app
            .panel
            .set_anchor(w, &self.thread, self.key.clone(), anchor);
    }

    fn stage(
        &self,
        w: &mut WriteCx<'_>,
        kind: ViewKind,
        anchor: ViewAnchor,
        evidence: ViewEvidence,
        note: Option<String>,
    ) {
        self.app.stage_ref(
            w,
            &self.thread,
            ViewRef {
                view_id: self.id.clone(),
                kind,
                anchor,
                evidence,
                note,
            },
        );
        if w.get(self.app.compact) {
            w.set(self.app.panel_open, false);
        }
    }

    fn stage_text(
        &self,
        w: &mut WriteCx<'_>,
        kind: ViewKind,
        anchor: ViewAnchor,
        text: &str,
        note: Option<String>,
    ) {
        self.stage(
            w,
            kind,
            anchor,
            ViewEvidence::Text {
                snippet: text.into(),
            },
            note,
        );
    }
}

fn target_view(b: &mut BuildCx<'_>, owner: ViewOwner, target: ViewTarget) -> El {
    match target {
        ViewTarget::File {
            path,
            start_line,
            end_line,
        } => file(b, owner, path, line_anchor(start_line, end_line)),
        ViewTarget::Diff { old, new, path } => {
            let app = owner.app;
            let thread = owner.thread.clone();
            changes(
                b,
                app,
                &thread,
                DiffSource::View(Arc::new(DiffTarget {
                    owner,
                    old,
                    new,
                    path,
                })),
            )
        }
        ViewTarget::Terminal { terminal: id } => terminal(b, owner, &id),
        ViewTarget::Artifact { artifact_id, path } => artifact(owner, &artifact_id, path),
        ViewTarget::Browser { page } => browser(b, owner, &page),
    }
}

pub(super) fn status(message: impl IntoText) -> El {
    text(message)
        .role(Role::Status)
        .text_color(ColorToken::TextMuted)
        .text_size(FontSizeToken::Sm)
        .p(12)
}

fn viewport() -> El {
    col()
        .grow(1.0)
        .basis(0)
        .min_w(0)
        .min_h(0)
        .overflow_y(Overflow::Scroll)
}

fn toolbar() -> El {
    row()
        .align(AlignItems::Center)
        .gap(6)
        .px(10)
        .min_h(38)
        .min_w(0)
        .shrink(0.)
}

fn quiet(label: impl IntoText) -> El {
    text(label)
        .text_size(FontSizeToken::Xs)
        .text_color(ColorToken::TextMuted)
}

fn code(label: impl IntoText) -> El {
    text(label)
        .text_family(FontFamilyToken::Mono)
        .text_size(FontSizeToken::Xs)
        .text_wrap(TextWrap::None)
}

fn source_code(label: impl IntoText, app: App) -> El {
    code(label).style_with(move |r, style| {
        let size = r.with(app.theme, |theme| theme.code_font_size);
        style
            .text_family(app.code_family(r))
            .text_size(f32::from(size))
    })
}

fn code_variant(r: &mut ReadCx<'_>, app: App) -> ThemeVariant {
    let system = r.get(app.system);
    r.with(app.theme, |theme| theme.active(system).variant)
}

fn selectable_row(content: El) -> El {
    button_part(content, ControlSize::Sm, Variant::Ghost)
        .min_w(0)
        .justify(JustifyContent::Start)
        .text_weight(400)
}

fn query<K, T, E, F, Fut>(
    b: &mut BuildCx<'_>,
    app: App,
    key: impl Fn(&mut ReadCx<'_>) -> K + 'static,
    fetch: F,
) -> AsyncMemo<Arc<T>>
where
    K: Clone + PartialEq + 'static,
    T: 'static,
    E: fmt::Display + 'static,
    F: Fn(RuntimeHandle, K) -> Fut + 'static,
    Fut: Future<Output = Result<T, E>> + 'static,
{
    b.async_memo(key, move |requested, task| {
        let future = task
            .write(|w| app.runtime(w))
            .map(|runtime| fetch(runtime, requested));
        async move {
            let future = future.ok_or_else(|| "The view was closed.".to_owned())?;
            future
                .await
                .map(Arc::new)
                .map_err(|error| error.to_string())
        }
    })
}

enum Load<T> {
    Pending,
    Ready(Arc<T>),
    Failed(String),
}

impl<T> PartialEq for Load<T> {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Pending, Self::Pending) => true,
            (Self::Ready(a), Self::Ready(b)) => Arc::ptr_eq(a, b),
            (Self::Failed(a), Self::Failed(b)) => a == b,
            _ => false,
        }
    }
}

impl<T> fmt::Display for Load<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Pending => "loading",
            Self::Ready(_) => "ready",
            Self::Failed(_) => "failed",
        })
    }
}

fn loaded<T: 'static>(
    query: AsyncMemo<Arc<T>>,
    label: &'static str,
    mut render: impl FnMut(&mut BuildCx<'_>, &Arc<T>) -> El + 'static,
) -> View {
    keyed(
        move |r| {
            r.with(query.read_only(), |state| match state {
                AsyncState::Pending { .. } => Load::Pending,
                AsyncState::Ready(value) => Load::Ready(value.clone()),
                AsyncState::Failed { error, .. } => Load::Failed(error.clone()),
            })
        },
        move |b, state| match state {
            Load::Pending => status(label),
            Load::Ready(value) => render(b, value),
            Load::Failed(error) => col().child(status(error.clone())).child(
                button("Retry", ControlSize::Sm, Variant::Secondary)
                    .test_id("panel-view-retry")
                    .align_self(AlignItems::Start)
                    .on_press(move |w| query.refresh(w)),
            ),
        },
    )
}

#[derive(Clone)]
enum DiffSource {
    Workspace,
    View(Arc<DiffTarget>),
}

struct DiffTarget {
    owner: ViewOwner,
    old: Option<String>,
    new: Option<String>,
    path: Option<String>,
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

fn changes(b: &mut BuildCx<'_>, app: App, thread: &str, source: DiffSource) -> El {
    let thread = Arc::<str>::from(thread);
    let read_thread = thread.clone();
    let fetch_thread = thread.clone();
    let layout = b.signal(DiffLayout::Unified);
    let workspace = matches!(source, DiffSource::Workspace);
    let revisions = match &source {
        DiffSource::View(target) if target.old.is_some() || target.new.is_some() => {
            Some((target.old.clone(), target.new.clone()))
        }
        _ => None,
    };
    let queried = query(
        b,
        app,
        move |r| {
            let scope = if workspace {
                app.panel.change_scope(r, &read_thread)
            } else {
                DiffScope::Uncommitted
            };
            let watermark = committed_generation(r, app, &read_thread);
            (scope, watermark)
        },
        move |runtime, (scope, _)| {
            let thread = fetch_thread.clone();
            let revisions = revisions.clone();
            async move {
                if let Some((old, new)) = revisions {
                    runtime.workspace_diff_revisions(&thread, old, new).await
                } else {
                    runtime.workspace_diff(&thread, scope).await
                }
            }
        },
    );
    let scope = if workspace {
        scope_menu(b, app, &thread)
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
                .min_h(36)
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

fn scope_label(scope: DiffScope) -> &'static str {
    match scope {
        DiffScope::LastTurn => "Last turn",
        DiffScope::Uncommitted => "Uncommitted",
        DiffScope::Branch => "Branch",
    }
}

fn scope_menu(b: &mut BuildCx<'_>, app: App, thread: &str) -> El {
    let open = b.signal(false);
    let thread = Arc::<str>::from(thread);
    let read_thread = thread.clone();
    let trigger = selectable_row(
        row()
            .align(AlignItems::Center)
            .gap(5)
            .child(
                text(bind(move |r| {
                    scope_label(app.panel.change_scope(r, &read_thread))
                }))
                .text_weight(500),
            )
            .child(icon(icons::CHEVRON_DOWN.into()).size(13).a11y_hidden()),
    );
    popover(
        "panel-diff-scope",
        open.into(),
        Placement::BELOW.fit(true),
        trigger,
        move |_| {
            col().min_w(144).children(
                [
                    (DiffScope::LastTurn, "last-turn"),
                    (DiffScope::Uncommitted, "uncommitted"),
                    (DiffScope::Branch, "branch"),
                ]
                .into_iter()
                .map(|(scope, id)| {
                    let thread = thread.clone();
                    button(scope_label(scope), ControlSize::Md, Variant::Ghost)
                        .justify(JustifyContent::Start)
                        .test_id(format!("panel-diff-scope-{id}"))
                        .on_press(move |w| {
                            app.panel.set_change_scope(w, &thread, scope);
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
    let thread = Arc::<str>::from(thread);
    let read_thread = thread.clone();
    let source = source.clone();
    let read_source = source.clone();
    let filtered = match &source {
        DiffSource::Workspace => None,
        DiffSource::View(target) => target.path.clone(),
    };
    let visible = diff
        .files
        .iter()
        .enumerate()
        .filter(|(_, file)| filtered.as_ref().is_none_or(|path| *path == file.path))
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    let Some(first) = visible.first().copied() else {
        return status("This file is outside the current comparison.");
    };
    let selection = b.signal(first);
    let read_diff = diff.clone();
    let read_visible = visible.clone();
    let picked = b.memo(move |r| match &read_source {
        DiffSource::Workspace => {
            let path = app.panel.change_path(r, &read_thread);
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
                let current = w.read(|r| app.panel.change_path(r, &watch_thread));
                if current.as_ref() != Some(path) {
                    app.panel.set_change_path(w, &watch_thread, path.clone());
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
                    selectable_row(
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
                            .child(text(format!("−{}", file.removed)).text_color(DIFF_REMOVED)),
                    )
                    .px(6)
                    .py(0)
                    .test_id(format!("panel-diff-file-{}", file.path))
                    .style_with(move |r, style| {
                        if r.get(picked) == index {
                            style.bg(SELECTED)
                        } else {
                            style
                        }
                    })
                    .on_press(move |w| match source {
                        DiffSource::Workspace => {
                            app.panel.set_change_path(w, &thread, path.clone())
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
                    DiffSource::Workspace => {
                        ViewOwner::new(app, &thread, TabKey::Changes, diff_id(Some(&file.path)))
                    }
                    DiffSource::View(target) => target.owner.clone(),
                };
                let (old, new) = (selected_file.old.as_deref(), selected_file.new.as_deref());
                diff_file(b, owner, file, (old, new), layout)
            },
        ))
        .children(
            selectable.then(|| diff_actions(b, app, actions_thread, actions_diff, picked, request)),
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
    language: Language,
    comparison: String,
    comment: Signal<Option<LineComment>>,
    draft: Signal<String>,
}

fn diff_file(
    b: &mut BuildCx<'_>,
    owner: ViewOwner,
    file: &DiffFile,
    revisions: (Option<&str>, Option<&str>),
    layout: Signal<DiffLayout>,
) -> El {
    if file.lines.is_empty() {
        return status("No textual differences for this file.");
    }
    let comment = b.signal(None::<LineComment>);
    let draft = b.signal(String::new());
    let comparison = match revisions {
        (Some(old), Some(new)) => format!(" ({old} → {new})"),
        (Some(old), None) => format!(" (from {old})"),
        (None, Some(new)) => format!(" (to {new})"),
        (None, None) => String::new(),
    };
    let reader = Arc::new(DiffReader {
        owner,
        path: file.path.clone(),
        language: Language::from_path(&file.path),
        comparison,
        comment,
        draft,
    });
    let lines = Arc::new(file.lines.clone());
    viewport()
        .test_id("panel-diff-lines")
        .on_command("panel.diff.comment", |w| {
            w.focus("panel-diff-comment-input")
        })
        .child(keyed(
            move |r| r.get(layout),
            move |b, layout| {
                let rows = match layout {
                    DiffLayout::Unified => lines.iter().cloned().map(DiffRow::Unified).collect(),
                    DiffLayout::Split => side_by_side(&lines),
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
                        let Some(value) = b.read(|r| value.read(r)) else {
                            return el();
                        };
                        diff_row(value, *index, &reader)
                    },
                )
            },
        ))
}

#[derive(Clone)]
enum DiffRow {
    Unified(DiffLine),
    Split(Option<DiffLine>, Option<DiffLine>),
}

fn side_by_side(lines: &[DiffLine]) -> Vec<DiffRow> {
    let mut rows = Vec::new();
    let mut removed = Vec::new();
    let mut added = Vec::new();
    fn flush(rows: &mut Vec<DiffRow>, removed: &mut Vec<DiffLine>, added: &mut Vec<DiffLine>) {
        let count = removed.len().max(added.len());
        let mut removed = removed.drain(..);
        let mut added = added.drain(..);
        rows.extend((0..count).map(|_| DiffRow::Split(removed.next(), added.next())));
    }
    for line in lines {
        match line.kind {
            DiffLineKind::Added => added.push(line.clone()),
            DiffLineKind::Removed => removed.push(line.clone()),
            DiffLineKind::Context => {
                flush(&mut rows, &mut removed, &mut added);
                rows.push(DiffRow::Split(Some(line.clone()), Some(line.clone())));
            }
            DiffLineKind::Header => {
                flush(&mut rows, &mut removed, &mut added);
                rows.push(DiffRow::Unified(line.clone()));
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
        DiffRow::Unified(line) => diff_cell(Some(line), DiffColumn::Unified, index, reader),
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

fn diff_cell(line: Option<DiffLine>, column: DiffColumn, index: usize, reader: &DiffReader) -> El {
    let Some(line) = line else {
        return el().min_w(0).min_h(23).bg(ColorToken::Surface);
    };
    let app = reader.owner.app;
    if line.kind == DiffLineKind::Header {
        return source_code(line.text, app)
            .test_id(format!("panel-diff-hunk-{index}"))
            .min_w(0)
            .min_h(23)
            .py(3)
            .px(10)
            .text_color(ColorToken::TextMuted)
            .style_with(move |r, style| style.bg(app.color(r, WELL)));
    }
    let number = |line: Option<u64>| line.map(|value| value.to_string()).unwrap_or_default();
    let (old, new, anchor, side) = match column {
        DiffColumn::Unified => (
            number(line.old),
            number(line.new),
            line.new.or(line.old),
            "unified",
        ),
        DiffColumn::Old => (number(line.old), String::new(), line.old, "old"),
        DiffColumn::New => (String::new(), number(line.new), line.new, "new"),
    };
    let (sign, color) = match line.kind {
        DiffLineKind::Added => ("+", DIFF_ADDED),
        DiffLineKind::Removed => ("−", DIFF_REMOVED),
        _ => (" ", ColorToken::Text),
    };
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
    let language = reader.language;
    let source = line.text.clone();
    let visual = row()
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
                            if r.with(app.theme, |theme| {
                                theme.diff_markers == DiffMarkers::PlusMinus
                            }) {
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
            source_code(
                bind(move |r| syntax::highlight(&source, language, code_variant(r, app))),
                app,
            )
            .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::Text))
            .grow(1.)
            .min_w(0),
        );
    let Some(number) = anchor else { return visual };
    let part = if matches!(column, DiffColumn::Old) || line.kind == DiffLineKind::Removed {
        "old"
    } else {
        "new"
    };
    let evidence = format!(
        "{}:{} ({part}){}\n{sign}{}",
        reader.path,
        number,
        reader.comparison,
        prefix(&line.text, 12 * 1024)
    );
    let owner = reader.owner.clone();
    let comment = reader.comment;
    let draft = reader.draft;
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
            owner.select(w, anchor.clone());
            w.set(draft, String::new());
            w.set(
                comment,
                Some(LineComment {
                    row: index,
                    owner: owner.clone(),
                    anchor,
                    evidence: evidence.clone(),
                }),
            );
            w.request_command_after_commit("panel.diff.comment");
        })
}

fn diff_tint(
    r: &mut ReadCx<'_>,
    style: StylePatch,
    app: App,
    color: ColorToken,
    amount: f32,
) -> StylePatch {
    if matches!(color, DIFF_ADDED | DIFF_REMOVED)
        && r.with(app.theme, |theme| theme.diff_markers == DiffMarkers::Color)
    {
        style.bg(mix(
            app.color(r, ColorToken::Surface),
            app.color(r, color),
            amount,
        ))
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
        r.get(busy) || app.panel.change_scope(r, &read_thread) != DiffScope::Uncommitted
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

fn files(b: &mut BuildCx<'_>, app: App, thread: &str) -> El {
    let thread = Arc::<str>::from(thread);
    let fetch_thread = thread.clone();
    let refresh_thread = thread.clone();
    let file_thread = thread.clone();
    let read_thread = thread.clone();
    let tree = query(
        b,
        app,
        move |r| committed_generation(r, app, &refresh_thread),
        move |runtime, _| {
            let thread = fetch_thread.clone();
            async move { runtime.workspace_files(&thread).await }
        },
    );
    let expanded = b.signal(true);
    col()
        .test_id("panel-files")
        .size(rel(1.0))
        .min_h(0)
        .min_w(0)
        .child(
            toolbar()
                .min_h(36)
                .child(
                    icon_button(icons::FOLDER, "Toggle file tree")
                        .test_id("panel-files-tree-toggle")
                        .on_press(move |w| w.update(expanded, |open| *open = !*open)),
                )
                .child(text("Workspace files").text_size(FontSizeToken::Sm))
                .child(spacer())
                .child(
                    icon_button(icons::REFRESH_CW, "Refresh files")
                        .test_id("panel-files-refresh")
                        .on_press(move |w| tree.refresh(w)),
                ),
        )
        .child(separator())
        .child(show(
            move |r| r.get(expanded),
            move |_| {
                let thread = thread.clone();
                col()
                    .max_h(185)
                    .child(loaded(
                        tree,
                        "Loading workspace files…",
                        move |b, paths| file_tree(b, app, &thread, paths),
                    ))
                    .child(separator())
            },
        ))
        .child(keyed(
            move |r| app.panel.file(r, &read_thread).unwrap_or_default(),
            move |b, path| {
                if path.is_empty() {
                    return status("Select a file from the workspace tree.");
                }
                let owner = ViewOwner::new(app, &file_thread, TabKey::Files, file_id(path));
                file(b, owner, path.clone(), ViewAnchor::Whole)
            },
        ))
}

fn committed_generation(r: &mut ReadCx<'_>, app: App, thread: &str) -> Option<u64> {
    app.data
        .thread(r, thread)
        .and_then(|thread| thread.live.committed_generation)
}

fn file_tree(b: &mut BuildCx<'_>, app: App, thread: &str, paths: &[String]) -> El {
    use octara_kit::headless::{Selection, TreeViewState, tree_view::TreeItem};

    if paths.is_empty() {
        return status("The workspace has no files to display.");
    }
    let directories = paths
        .iter()
        .flat_map(|path| {
            path.match_indices('/')
                .map(|(index, _)| path[..index].to_owned())
        })
        .collect::<BTreeSet<_>>();
    let roots = directories
        .iter()
        .filter(|path| !path.contains('/'))
        .cloned()
        .collect::<Vec<_>>();
    let branches = directories.iter().chain(paths).map(|path| {
        let mut item = TreeItem::new(basename(path));
        item.parent = path.rsplit_once('/').map(|(parent, _)| parent.to_owned());
        (path.clone(), item)
    });
    let items = b.list_from(branches);
    let thread = Arc::<str>::from(thread);
    let read_thread = thread.clone();
    let write_thread = thread.clone();
    let expanded = b.signal(roots);
    let write_directories = directories.clone();
    let selected = b.binding(
        move |r| app.panel.file(r, &read_thread),
        move |w, path: Option<String>| {
            let Some(path) = path else { return };
            if !write_directories.contains(&path) {
                app.panel.set_file(w, &write_thread, path);
            }
        },
    );
    let tree = TreeViewState::new(
        b,
        items,
        Binding::from(expanded),
        Selection::Single(selected),
    );
    tree.root(
        viewport()
            .test_id("panel-file-tree")
            .label("Workspace file tree")
            .p(4)
            .min_h(120)
            .max_h(170),
    )
    .child(tree.virtual_rows(
        VirtualOptions {
            estimated_row_height: 24.0,
            ..VirtualOptions::default()
        },
        move |b, path, row_details| {
            let is_branch = directories.contains(path);
            let Some(details) = b.read(|r| row_details.read(r)) else {
                return el();
            };
            let label = details.item.label;
            let row_path = path.clone();
            let active = path.clone();
            let thread = thread.clone();
            let content = selectable_row(
                row()
                    .align(AlignItems::Center)
                    .gap(6)
                    .children(
                        (details.depth > 0)
                            .then(|| el().w((details.depth * 14) as f32).shrink(0.).a11y_hidden()),
                    )
                    .child(keyed(
                        move |r| {
                            if !is_branch {
                                "file"
                            } else if r.with(expanded, |keys| keys.contains(&row_path)) {
                                "open"
                            } else {
                                "folder"
                            }
                        },
                        move |_, glyph| {
                            icon(
                                match *glyph {
                                    "open" => icons::FOLDER_OPEN,
                                    "folder" => icons::FOLDER,
                                    _ => icons::FILE_CODE,
                                }
                                .into(),
                            )
                            .size(13)
                            .text_color(ColorToken::TextMuted)
                            .a11y_hidden()
                        },
                    ))
                    .child(
                        text(label)
                            .text_size(FontSizeToken::Sm)
                            .text_overflow(TextOverflow::Ellipsis)
                            .min_w(0),
                    ),
            )
            .w(rel(1.0))
            .px(6)
            .py(0)
            .min_h(24)
            .test_id(format!("panel-file-tree-{path}"))
            .style_with(move |r, style| {
                if app.panel.file(r, &thread).as_ref() == Some(&active) {
                    style.bg(SELECTED)
                } else {
                    style
                }
            });
            if is_branch {
                let path = path.clone();
                content.on_press(move |w| {
                    let open = w.with(expanded, |keys| keys.contains(&path));
                    tree.set_expanded(w, &path, !open);
                })
            } else {
                content
            }
        },
    ))
}

fn file(b: &mut BuildCx<'_>, owner: ViewOwner, path: String, initial: ViewAnchor) -> El {
    let app = owner.app;
    let fetch_thread = owner.thread.clone();
    let read_thread = owner.thread.clone();
    let fetch_path = path.clone();
    let bytes = query(
        b,
        app,
        move |r| committed_generation(r, app, &read_thread),
        move |runtime, _| {
            let thread = fetch_thread.clone();
            let path = fetch_path.clone();
            async move { runtime.workspace_file(&thread, &path).await }
        },
    );
    col()
        .test_id("panel-file")
        .grow(1.)
        .basis(0)
        .min_h(0)
        .min_w(0)
        .child(
            toolbar()
                .child(
                    text(path.clone())
                        .text_size(FontSizeToken::Sm)
                        .min_w(0)
                        .grow(1.)
                        .text_overflow(TextOverflow::Ellipsis),
                )
                .child(
                    icon_button(icons::REFRESH_CW, "Reload file")
                        .test_id("panel-file-refresh")
                        .on_press(move |w| bytes.refresh(w)),
                ),
        )
        .child(separator())
        .child(loaded(bytes, "Loading file…", move |b, value| {
            let Ok(text) = std::str::from_utf8(value) else {
                return status(format!("Binary file · {} bytes", value.len()));
            };
            if text.contains('\0') {
                return status(format!("Binary file · {} bytes", value.len()));
            }
            file_lines(b, owner.clone(), path.clone(), text, &initial)
        }))
}

fn file_lines(
    b: &mut BuildCx<'_>,
    owner: ViewOwner,
    path: String,
    text: &str,
    initial: &ViewAnchor,
) -> El {
    if text.is_empty() {
        return status("Empty file");
    }
    let max = text.lines().count() as u64;
    let app = owner.app;
    let language = Language::from_path(&path);
    let source = Arc::<str>::from(text);
    let selected_source = source.clone();
    let variant = b.memo(move |r| code_variant(r, app));
    let painted =
        b.memo(move |r| Arc::new(syntax::highlight_lines(&source, language, r.get(variant))));
    let initial = initial.clone();
    let selection_owner = owner.clone();
    let range = b.memo(move |r| {
        let anchor = app
            .panel
            .anchor(r, &selection_owner.thread, &selection_owner.key);
        match anchor.as_ref().unwrap_or(&initial) {
            &ViewAnchor::Lines { start, end } if (1..=max).contains(&start) => {
                Some((start, end.min(max).max(start)))
            }
            _ => None,
        }
    });
    let row_owner = owner.clone();
    let content = b.list_from((1..=max).map(|line| (line, ())));
    let scroll_id = "panel-file-content";
    b.watch(
        move |r| r.get(range).map(|(start, _)| start),
        move |w, start, previous| {
            if let Some(start) = start.filter(|start| *start > 1 || previous.is_some()) {
                w.reveal_row(scroll_id, start);
            }
        },
    );
    col()
        .grow(1.)
        .min_h(0)
        .min_w(0)
        .child(
            toolbar()
                .child(
                    quiet(bind(move |r| match r.get(range) {
                        Some((line, end)) if line == end => format!("Line {line}"),
                        Some((start, end)) => format!("Lines {start}–{end}"),
                        None => "Select a line".into(),
                    }))
                    .test_id("panel-file-selection"),
                )
                .child(spacer())
                .child(
                    button("Add reference", ControlSize::Sm, Variant::Ghost)
                        .test_id("panel-file-reference")
                        .disabled(bind(move |r| r.get(range).is_none()))
                        .on_press(move |w| {
                            let Some((start, end)) = w.get(range) else {
                                return;
                            };
                            let from = (start - 1) as usize;
                            let to = end as usize;
                            let excerpt = excerpt(
                                selected_source.lines().skip(from).take(to - from),
                                12 * 1024,
                            );
                            owner.stage_text(
                                w,
                                ViewKind::File,
                                ViewAnchor::Lines { start, end },
                                &format!("{path}:{start}–{end}\n{excerpt}"),
                                None,
                            );
                        }),
                ),
        )
        .child(viewport().test_id(scroll_id).child(virtual_each(
            content,
            VirtualOptions {
                estimated_row_height: 23.0,
                ..VirtualOptions::default()
            },
            move |_, line, _| {
                let line = *line;
                let owner = row_owner.clone();
                button_part(
                    row()
                        .min_w(0)
                        .gap(8)
                        .child(
                            code(line.to_string())
                                .w(36)
                                .text_color(ColorToken::TextMuted)
                                .text_align(TextAlign::End)
                                .a11y_hidden(),
                        )
                        .child(
                            source_code(
                                bind(move |r| {
                                    r.with(painted, |lines| lines[(line - 1) as usize].clone())
                                }),
                                app,
                            )
                            .min_w(0)
                            .grow(1.),
                        ),
                    ControlSize::Sm,
                    Variant::Ghost,
                )
                .min_w(0)
                .min_h(23)
                .py(0)
                .justify(JustifyContent::Start)
                .overflow_x(Overflow::Hidden)
                .test_id(format!("panel-file-line-{line}"))
                .style_with(move |r, style| {
                    if r.get(range)
                        .is_some_and(|(start, end)| (start..=end).contains(&line))
                    {
                        style.bg(SELECTED)
                    } else {
                        style
                    }
                })
                .on_press(move |w| {
                    let (start, end) = match w.get(range) {
                        Some((current, end)) if current == end => {
                            (current.min(line), current.max(line))
                        }
                        _ => (line, line),
                    };
                    owner.select(w, ViewAnchor::Lines { start, end });
                })
            },
        )))
}

fn surface_index(b: &mut BuildCx<'_>, app: App, thread: &str) -> El {
    let thread = Arc::<str>::from(thread);
    let source = thread.clone();
    let rows = b.derive_list(move |r| {
        app.data
            .thread(r, &source)
            .into_iter()
            .flat_map(|projection| {
                projection
                    .views
                    .values()
                    .filter(|view| view.kind() == ViewKind::Surface && view.open)
                    .map(|view| (view.id.clone(), view.title.clone()))
                    .collect::<Vec<_>>()
            })
            .collect()
    });
    index_view(
        rows,
        "panel-surfaces",
        "No surfaces in this thread",
        thread,
        move |w, thread, id| {
            panel::open_view(w, &app, thread, id);
        },
    )
}

fn terminal_index(b: &mut BuildCx<'_>, app: App, thread: &str) -> El {
    let thread = Arc::<str>::from(thread);
    let source = thread.clone();
    let rows = b.derive_list(move |r| {
        app.data
            .thread(r, &source)
            .into_iter()
            .flat_map(|projection| {
                projection
                    .live
                    .terminals
                    .keys()
                    .map(|id| (id.clone(), id.clone()))
                    .collect::<Vec<_>>()
            })
            .collect()
    });
    index_view(
        rows,
        "panel-terminals",
        "No terminal output in this thread",
        thread,
        move |w, thread, id| {
            panel::open_tab(w, app, thread, TabKey::Terminal(id.into()));
        },
    )
}

fn artifact_index(b: &mut BuildCx<'_>, app: App, thread: &str) -> El {
    let thread = Arc::<str>::from(thread);
    let source = thread.clone();
    let rows = b.derive_list(move |r| {
        app.data
            .thread(r, &source)
            .into_iter()
            .flat_map(|projection| {
                projection
                    .artifacts
                    .values()
                    .map(|artifact| (artifact.id.clone(), artifact.title.clone()))
                    .collect::<Vec<_>>()
            })
            .collect()
    });
    index_view(
        rows,
        "panel-artifacts",
        "No artifacts in this thread",
        thread,
        move |w, thread, id| {
            panel::open_tab(w, app, thread, TabKey::Artifact(id.into()));
        },
    )
}

fn index_view(
    rows: ReadList<String, String>,
    id: &'static str,
    empty: &'static str,
    thread: Arc<str>,
    select: impl Fn(&mut WriteCx<'_>, &str, &str) + Clone + 'static,
) -> El {
    viewport()
        .test_id(id)
        .child(show(move |r| r.len(rows) == 0, move |_| status(empty)))
        .child(each(rows, move |_, key, label| {
            let key = key.clone();
            let thread = thread.clone();
            let select = select.clone();
            button(
                bind(move |r| label.read(r).unwrap_or_default()),
                ControlSize::Md,
                Variant::Ghost,
            )
            .justify(JustifyContent::Start)
            .test_id(format!("{id}-{key}"))
            .on_press(move |w| select(w, &thread, &key))
        }))
}

fn surface(b: &mut BuildCx<'_>, owner: ViewOwner, content: &SurfaceContent) -> El {
    let body = viewport().test_id("panel-surface").p(10).gap(8);
    match content {
        SurfaceContent::Detail {
            summary,
            markdown: content,
            metadata,
        } => body
            .test_id("panel-surface-detail")
            .children(
                summary
                    .as_ref()
                    .map(|summary| text(summary.clone()).text_weight(600)),
            )
            .child(crate::prose::render(b, owner.app, &owner.thread, content))
            .children(metadata.iter().map(|item| {
                surface_link(
                    &owner,
                    format!("panel-surface-item-{}", item.id),
                    pair(&item.label, &item.value),
                    item.target.as_ref(),
                )
            })),
        SurfaceContent::Table {
            columns,
            rows,
            caption,
        } => body
            .test_id("panel-surface-table")
            .overflow_x(Overflow::Scroll)
            .children(caption.as_ref().map(|caption| quiet(caption.clone())))
            .child(surface_table(b, owner.clone(), columns, rows)),
        SurfaceContent::Metrics { items } => {
            body.test_id("panel-surface-metrics")
                .children(items.iter().map(|item| {
                    let value = format!(
                        "{}{}",
                        item.value,
                        item.unit
                            .as_deref()
                            .map(|unit| format!(" {unit}"))
                            .unwrap_or_default()
                    );
                    let visual = col()
                        .w(rel(1.0))
                        .gap(3)
                        .child(pair(&item.label, &value))
                        .children(item.detail.as_ref().map(|detail| quiet(detail.clone())));
                    surface_link(
                        &owner,
                        format!("panel-surface-item-{}", item.id),
                        visual,
                        item.target.as_ref(),
                    )
                }))
        }
        SurfaceContent::Checklist { items } => body
            .test_id("panel-surface-checklist")
            .role(Role::List)
            .children(items.iter().map(|item| {
                let (glyph, state, color) = match item.status {
                    ChecklistStatus::Pass => (icons::CHECK, "Passed", DIFF_ADDED),
                    ChecklistStatus::Fail => (icons::X, "Failed", DIFF_REMOVED),
                    ChecklistStatus::Skipped => {
                        (icons::CIRCLE_MINUS, "Skipped", ColorToken::TextMuted)
                    }
                    ChecklistStatus::Pending => (icons::CLOCK, "Pending", ColorToken::TextMuted),
                };
                let visual = row()
                    .w(rel(1.0))
                    .gap(8)
                    .align(AlignItems::Center)
                    .child(icon(glyph.into()).size(14).text_color(color).a11y_hidden())
                    .child(
                        col()
                            .grow(1.)
                            .min_w(0)
                            .gap(3)
                            .child(text(item.label.clone()).text_size(FontSizeToken::Sm))
                            .children(item.scope.as_ref().map(|scope| quiet(scope.clone())))
                            .children(item.detail.as_ref().map(|detail| quiet(detail.clone()))),
                    )
                    .child(quiet(state));
                surface_link(
                    &owner,
                    format!("panel-surface-item-{}", item.id),
                    visual,
                    item.target.as_ref(),
                )
            })),
    }
}

fn surface_table(
    b: &mut BuildCx<'_>,
    owner: ViewOwner,
    columns: &[TableColumn],
    rows: &[TableRow],
) -> El {
    let sort = b.signal(Vec::new());
    let state = DataTableState::<usize, usize>::new(
        b,
        columns
            .iter()
            .enumerate()
            .map(|(index, column)| (index, Column::new(&column.label).sortable())),
        SortMode::Single,
        sort,
        None,
    );
    let rows = b.list_from(rows.iter().cloned().enumerate()).read_only();
    let count = columns.len();
    let targets = Arc::<[TableColumn]>::from(columns);
    data_table(
        b,
        state,
        rows,
        None,
        |column, first, second| first.cells.get(*column).cmp(&second.cells.get(*column)),
        move |b, column, index, row| {
            let Some(entry) = b.read(|r| row.read(r)) else {
                return el();
            };
            surface_link(
                &owner,
                format!("panel-surface-cell-{index}-{column}"),
                text(entry.cells.get(*column).cloned().unwrap_or_default())
                    .text_size(FontSizeToken::Sm),
                entry.target.as_ref().or(targets[*column].target.as_ref()),
            )
            .min_h(26.0)
        },
    )
    .min_w((count * 100) as f32)
}

fn pair(label: &str, value: &str) -> El {
    row()
        .align(AlignItems::Center)
        .gap(9)
        .w(rel(1.0))
        .child(
            text(label.to_owned())
                .text_size(FontSizeToken::Sm)
                .min_w(0)
                .grow(1.),
        )
        .child(
            text(value.to_owned())
                .text_size(FontSizeToken::Sm)
                .text_color(ColorToken::TextMuted),
        )
}

fn surface_link(owner: &ViewOwner, id: String, visual: El, target: Option<&ViewTarget>) -> El {
    match target {
        Some(target) => {
            let target = target.clone();
            let owner = owner.clone();
            selectable_row(visual)
                .test_id(id)
                .on_press(move |w| panel::open_target(w, owner.app, &owner.thread, target.clone()))
        }
        None => visual.test_id(id),
    }
}

fn artifact(owner: ViewOwner, artifact: &str, selected: Option<String>) -> El {
    let app = owner.app;
    let artifact = Arc::<str>::from(artifact);
    let known = owner.thread.clone();
    let artifact_key = artifact.clone();
    col()
        .test_id("panel-artifact")
        .size(rel(1.0))
        .min_w(0)
        .min_h(0)
        .child(keyed(
            move |r| {
                ManifestSelection(app.data.thread(r, &known).and_then(|projection| {
                    projection.artifacts.get(artifact_key.as_ref()).cloned()
                }))
            },
            move |b, manifest| {
                let Some(manifest) = &manifest.0 else {
                    return status("Artifact unavailable");
                };
                artifact_files(b, owner.clone(), manifest.clone(), selected.clone())
            },
        ))
}

#[derive(PartialEq)]
struct ManifestSelection(Option<Arc<ArtifactManifest>>);

impl fmt::Display for ManifestSelection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0.as_ref().map_or("missing", |manifest| &manifest.id))
    }
}

fn artifact_files(
    b: &mut BuildCx<'_>,
    owner: ViewOwner,
    manifest: Arc<ArtifactManifest>,
    initial: Option<String>,
) -> El {
    let remembered = b.read(|r| owner.app.panel.anchor(r, &owner.thread, &owner.key));
    let initial = match remembered {
        Some(ViewAnchor::Item { id }) if manifest.files.contains_key(&id) => Some(id),
        _ => initial,
    };
    let selected = b.signal(initial.or_else(|| {
        let mut paths = manifest.files.keys();
        paths.next().filter(|_| paths.next().is_none()).cloned()
    }));
    let chosen = manifest.clone();
    col()
        .grow(1.)
        .basis(0)
        .min_w(0)
        .min_h(0)
        .child(
            toolbar().child(
                text(manifest.title.clone())
                    .min_w(0)
                    .text_overflow(TextOverflow::Ellipsis),
            ),
        )
        .child(separator())
        .child(
            col()
                .max_h(144)
                .overflow_y(Overflow::Scroll)
                .children(manifest.files.iter().map(|(path, entry)| {
                    let path = path.clone();
                    let read_path = path.clone();
                    let owner = owner.clone();
                    selectable_row(
                        row()
                            .w(rel(1.0))
                            .gap(6)
                            .child(
                                text(path.clone())
                                    .grow(1.)
                                    .min_w(0)
                                    .text_overflow(TextOverflow::Ellipsis),
                            )
                            .child(quiet(format!("{} B", entry.size))),
                    )
                    .test_id(format!("panel-artifact-file-{path}"))
                    .style_with(move |r, style| {
                        if r.with(selected, |current| current.as_ref() == Some(&read_path)) {
                            style.bg(SELECTED)
                        } else {
                            style
                        }
                    })
                    .on_press(move |w| {
                        w.set(selected, Some(path.clone()));
                        owner.select(w, ViewAnchor::Item { id: path.clone() });
                    })
                })),
        )
        .child(separator())
        .child(keyed(
            move |r| r.get(selected).unwrap_or_default(),
            move |b, path| {
                let Some(entry) = chosen.files.get(path) else {
                    return status("Select an artifact file.");
                };
                let id = chosen.id.clone();
                let fetch_path = path.clone();
                let fetch_thread = owner.thread.clone();
                let bytes = query(
                    b,
                    owner.app,
                    |_| (),
                    move |runtime, ()| {
                        let id = id.clone();
                        let path = fetch_path.clone();
                        let thread = fetch_thread.clone();
                        async move { runtime.artifact_file(&thread, &id, &path).await }
                    },
                );
                let media_type = entry.media_type.clone();
                let size = entry.size;
                let path = path.clone();
                let owner = owner.clone();
                let blob = entry.blob.clone();
                col().grow(1.).basis(0).min_h(0).min_w(0).child(loaded(
                    bytes,
                    "Loading artifact…",
                    move |b, bytes| {
                        let reference = path.clone();
                        let owner = owner.clone();
                        let media = media_type.clone();
                        let content = String::from_utf8(bytes.as_ref().clone())
                            .ok()
                            .filter(|content| !content.contains('\0'));
                        let preview = match &content {
                            Some(value) if media_type == "text/markdown" => {
                                crate::prose::render(b, owner.app, &owner.thread, value)
                            }
                            Some(value) => code(value.clone())
                                .text_wrap(TextWrap::Words)
                                .selectable(true),
                            None => status(format!("{media_type} · {size} B")),
                        };
                        let blob = blob.clone();
                        col()
                            .grow(1.)
                            .min_w(0)
                            .min_h(0)
                            .child(
                                toolbar()
                                    .child(
                                        quiet(media_type.clone())
                                            .min_w(0)
                                            .text_overflow(TextOverflow::Ellipsis),
                                    )
                                    .child(spacer())
                                    .child(
                                        button("Add reference", ControlSize::Sm, Variant::Ghost)
                                            .test_id("panel-artifact-reference")
                                            .on_press(move |w| {
                                                let path = &reference;
                                                let evidence = match &content {
                                                    Some(text) => ViewEvidence::Text {
                                                        snippet: format!(
                                                            "{path}\n{}",
                                                            prefix(text, 12 * 1024)
                                                        ),
                                                    },
                                                    None if media.starts_with("image/") => {
                                                        ViewEvidence::Snapshot {
                                                            blob: blob.clone(),
                                                            media_type: media.clone(),
                                                        }
                                                    }
                                                    None => ViewEvidence::Text {
                                                        snippet: format!(
                                                            "{path} · {media} · {size} bytes"
                                                        ),
                                                    },
                                                };
                                                owner.stage(
                                                    w,
                                                    ViewKind::Artifact,
                                                    ViewAnchor::Item { id: path.clone() },
                                                    evidence,
                                                    None,
                                                );
                                            }),
                                    ),
                            )
                            .child(
                                viewport()
                                    .test_id("panel-artifact-preview")
                                    .p(10)
                                    .child(preview),
                            )
                    },
                ))
            },
        ))
}

#[derive(Clone)]
struct TerminalBytes {
    bytes: Arc<VecDeque<u8>>,
    end: u64,
}

impl PartialEq for TerminalBytes {
    fn eq(&self, other: &Self) -> bool {
        self.end == other.end && Arc::ptr_eq(&self.bytes, &other.bytes)
    }
}

fn retained_start(end: u64, len: usize, clear_at: u64) -> usize {
    let first = end.saturating_sub(len as u64);
    clear_at.saturating_sub(first).min(len as u64) as usize
}

fn terminal(b: &mut BuildCx<'_>, owner: ViewOwner, id: &str) -> El {
    let app = owner.app;
    let thread = owner.thread.clone();
    let key = id.to_owned();
    let source = b.memo(move |r| {
        let projection = app.data.thread(r, &thread)?;
        let live = &projection.live;
        Some(TerminalBytes {
            bytes: live.terminals.get(&key)?.clone(),
            end: *live.terminal_offsets.get(&key)?,
        })
    });
    let terminal = owner.clone();
    let state = b.memo(move |r| {
        let state = app.panel.terminal(r, &terminal.thread, &terminal.key);
        (state.offset, state.locked)
    });
    let output = b.memo(move |r| {
        let (clear_at, locked) = r.get(state);
        if let Some(snapshot) = locked {
            return snapshot;
        }
        let Some(TerminalBytes { bytes, end }) = r.get(source) else {
            return Arc::new(String::new());
        };
        let start = retained_start(end, bytes.len(), clear_at);
        let bytes: Vec<_> = bytes.iter().skip(start).copied().collect();
        Arc::new(terminal_text(&bytes))
    });
    let rows = b.derive_list(move |r| {
        r.with(output, |text| {
            text.lines()
                .enumerate()
                .map(|(index, text)| (index, text.to_owned()))
                .collect()
        })
    });
    let lock = owner.clone();
    let clear = owner.clone();
    let attach = owner.clone();
    col()
        .test_id("panel-terminal")
        .min_h(0)
        .min_w(0)
        .size(rel(1.0))
        .child(
            toolbar()
                .child(
                    text(id.to_owned())
                        .text_size(FontSizeToken::Sm)
                        .min_w(0)
                        .grow(1.)
                        .text_overflow(TextOverflow::Ellipsis),
                )
                .child(
                    button(
                        bind(move |r| {
                            if r.with(state, |(_, locked)| locked.is_some()) {
                                "Unlock"
                            } else {
                                "Lock"
                            }
                        }),
                        ControlSize::Sm,
                        Variant::Ghost,
                    )
                    .test_id("panel-terminal-lock")
                    .on_press(move |w| {
                        let snapshot = if w.with(state, |(_, locked)| locked.is_some()) {
                            None
                        } else {
                            Some(w.get(output))
                        };
                        app.panel
                            .update_terminal(w, &lock.thread, &lock.key, |state| {
                                state.locked = snapshot
                            });
                    }),
                )
                .child(
                    button("Clear", ControlSize::Sm, Variant::Ghost)
                        .test_id("panel-terminal-clear")
                        .disabled(bind(move |r| r.with(output, |text| text.is_empty())))
                        .on_press(move |w| {
                            let end = w.with(source, |source| {
                                source.as_ref().map_or(0, |source| source.end)
                            });
                            app.panel
                                .update_terminal(w, &clear.thread, &clear.key, |state| {
                                    state.offset = end;
                                    if state.locked.is_some() {
                                        state.locked = Some(Arc::new(String::new()));
                                    }
                                });
                        }),
                )
                .child(
                    icon_button(icons::PAPERCLIP, "Add terminal reference")
                        .test_id("panel-terminal-reference")
                        .disabled(bind(move |r| r.with(output, |text| text.is_empty())))
                        .on_press(move |w| {
                            let output = w.get(output);
                            let mut start = output.len().saturating_sub(12 * 1024);
                            while !output.is_char_boundary(start) {
                                start += 1;
                            }
                            attach.stage_text(
                                w,
                                ViewKind::Terminal,
                                ViewAnchor::Whole,
                                &output[start..],
                                None,
                            );
                        }),
                ),
        )
        .child(separator())
        .child(
            viewport()
                .test_id("panel-terminal-output")
                .follow_tail()
                .selectable(true)
                .child(show(
                    move |r| r.len(rows) == 0,
                    move |_| status("No terminal output"),
                ))
                .child(virtual_each_with_copy(
                    rows,
                    VirtualOptions {
                        estimated_row_height: 17.0,
                        ..VirtualOptions::default()
                    },
                    move |_, index, row| {
                        code(bind(move |r| row.read(r).unwrap_or_default()))
                            .px(10)
                            .min_h(17)
                            .test_id(format!("panel-terminal-line-{index}"))
                            .text_wrap(TextWrap::Words)
                    },
                    |_, line| line.clone(),
                )),
        )
}

fn terminal_text(bytes: &[u8]) -> String {
    #[derive(Default)]
    enum Escape {
        #[default]
        Text,
        Start,
        Csi,
        Osc,
        OscEnd,
    }
    let mut escape = Escape::default();
    let mut text = String::new();
    for ch in String::from_utf8_lossy(bytes).chars() {
        escape = match escape {
            Escape::Text if ch == '\x1b' => Escape::Start,
            Escape::Text => {
                if !ch.is_control() || matches!(ch, '\n' | '\t') {
                    text.push(ch);
                }
                Escape::Text
            }
            Escape::Start if ch == '[' => Escape::Csi,
            Escape::Start if ch == ']' => Escape::Osc,
            Escape::Start => Escape::Text,
            Escape::Csi if ('@'..='~').contains(&ch) => Escape::Text,
            Escape::Csi => Escape::Csi,
            Escape::Osc if ch == '\x07' => Escape::Text,
            Escape::Osc if ch == '\x1b' => Escape::OscEnd,
            Escape::Osc => Escape::Osc,
            Escape::OscEnd if ch == '\\' => Escape::Text,
            Escape::OscEnd => Escape::Osc,
        };
    }
    text
}

const BROWSER_NATIVE: &str = "panel-browser-native";
const BROWSER_FIND: &str = "panel-browser-find";
const BROWSER_FIND_QUERY: &str = "panel-browser-find-query";
const BROWSER_FIND_COMMAND: &str = "panel.browser.find";
const BROWSER_FOCUS_FIND_COMMAND: &str = "panel.browser.focus-find";
const BROWSER_NAVIGATE_REQUEST: &str = "octoii.navigate";
const BROWSER_PAGE_INFO: &str = r#"(() => {
    const title = document.querySelector("h1")?.firstChild?.nodeValue?.trim().slice(0, 512);
    if (title) window.webkit.messageHandlers.octara.postMessage({
        type: "octoii.page_info", url: location.href.slice(0, 4096), title
    });
})()"#;

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize)]
struct BrowserPage {
    url: Option<String>,
    title: Option<String>,
    loading: bool,
    can_go_back: bool,
    can_go_forward: bool,
}

enum BrowserAddress {
    Page,
    Editing(String),
    Submitted(String),
}

#[derive(Clone, Copy)]
struct BrowserState {
    requested: Signal<String>,
    page: Signal<BrowserPage>,
    failure: Signal<Option<String>>,
}

impl BrowserState {
    fn new(b: &mut BuildCx<'_>, url: String) -> Self {
        Self {
            requested: b.signal(url),
            page: b.signal(BrowserPage::default()),
            failure: b.signal(None),
        }
    }

    fn address(self, r: &mut ReadCx<'_>, input: Signal<BrowserAddress>) -> String {
        r.with(input, |input| match input {
            BrowserAddress::Editing(draft) | BrowserAddress::Submitted(draft) => {
                Some(draft.clone())
            }
            BrowserAddress::Page => None,
        })
        .or_else(|| r.with(self.page, |page| page.url.clone()))
        .unwrap_or_else(|| r.get(self.requested))
    }

    fn submit(
        self,
        w: &mut WriteCx<'_>,
        address: Signal<BrowserAddress>,
        owner: &ViewOwner,
    ) -> Result<(), &'static str> {
        let input = w.read(|r| self.address(r, address));
        let url = input.trim();
        if !is_web_url(url) {
            return Err("Enter an HTTP or HTTPS URL.");
        }
        w.set(address, BrowserAddress::Submitted(url.into()));
        w.set(self.failure, None);
        owner
            .app
            .panel
            .set_browser_url(w, &owner.thread, url.into());
        if w.set_if_changed(self.requested, url.into()) {
            return Ok(());
        }
        if w.with(self.page, |page| page.url.as_deref() == Some(url)) {
            w.send_native_command(BROWSER_NATIVE, "reload", Value::Null);
        } else {
            // Updating the authored URL to the same value does not load it again.
            // A link may have taken this WebKit instance away from that URL.
            let url = json!(url);
            w.send_native_command(
                BROWSER_NATIVE,
                "evaluate_js",
                json!({
                    "request_id": BROWSER_NAVIGATE_REQUEST,
                    "script": format!("window.location.href = {url}; void 0"),
                }),
            );
        }
        Ok(())
    }

    fn on_event(
        self,
        w: &mut WriteCx<'_>,
        owner: &ViewOwner,
        address: Option<Signal<BrowserAddress>>,
        event: &NativeEvent,
    ) {
        match event.name.as_str() {
            "navigation" => {
                let Ok(page) = serde_json::from_value::<BrowserPage>(event.data.clone()) else {
                    return;
                };
                let previous_url = w.with(self.page, |page| page.url.clone());
                if let Some(url) = page.url.as_ref().filter(|_| page.url != previous_url) {
                    if let Some(address) = address
                        && w.with(address, |value| {
                            matches!(value, BrowserAddress::Submitted(_))
                        })
                    {
                        w.set(address, BrowserAddress::Page);
                    }
                    if owner.key == TabKey::Browser && is_web_url(url) {
                        owner
                            .app
                            .panel
                            .set_browser_url(w, &owner.thread, url.clone());
                    }
                    w.set_if_changed(self.failure, None);
                }
                w.set_if_changed(self.page, page);
            }
            "load" => {
                w.set_if_changed(self.failure, None);
                if w.with(self.page, |page| {
                    page.url.as_deref().is_some_and(is_web_url)
                        && page
                            .title
                            .as_deref()
                            .is_none_or(|title| title.trim().is_empty())
                }) {
                    w.send_native_command(
                        BROWSER_NATIVE,
                        "evaluate_js",
                        json!({ "script": BROWSER_PAGE_INFO }),
                    );
                }
            }
            "post_message" => {
                // Page messages may supplement a title but WebKit owns the URL and history.
                let data = &event.data;
                if data["type"] == "octoii.page_info"
                    && let Some(url) = data["url"].as_str()
                    && let Some(title) = data["title"].as_str()
                    && w.with(self.page, |page| {
                        !page.loading
                            && page.url.as_deref() == Some(url)
                            && page
                                .title
                                .as_deref()
                                .is_none_or(|title| title.trim().is_empty())
                    })
                {
                    let title = prefix(title.trim(), 512);
                    if !title.is_empty() {
                        w.update(self.page, |page| page.title = Some(title.into()));
                    }
                }
            }
            "fail" => {
                let message = event.data["error"]
                    .as_str()
                    .unwrap_or("The page could not be loaded.");
                w.set(self.failure, Some(message.into()));
            }
            "js_result" if event.data["request_id"] == BROWSER_NAVIGATE_REQUEST => {
                if let Some(error) = event.data["error"].as_str() {
                    w.set(self.failure, Some(error.into()));
                }
            }
            _ => {}
        }
    }
}

fn browser_tab(b: &mut BuildCx<'_>, app: App, thread: &str) -> El {
    let existing = b
        .read(|r| app.panel.browser_url(r, thread))
        .unwrap_or_default();
    let address = b.signal(BrowserAddress::Page);
    let state = BrowserState::new(b, existing);
    let value = b.binding(
        move |r| state.address(r, address),
        move |w, draft| w.set(address, BrowserAddress::Editing(draft)),
    );
    let owner = ViewOwner::new(app, thread, TabKey::Browser, "browser".into());
    let submit_owner = owner.clone();
    let validation = b.signal(None);
    let submit = move |w: &mut WriteCx<'_>| {
        let error = state
            .submit(w, address, &submit_owner)
            .err()
            .map(str::to_owned);
        w.set_if_changed(validation, error);
    };
    let has_url = b.memo(move |r| r.with(state.requested, |url| is_web_url(url)));
    col()
        .test_id("panel-browser")
        .size(rel(1.0))
        .min_h(0)
        .min_w(0)
        .child(
            toolbar()
                .child(
                    text_field(value)
                        .test_id("panel-browser-url")
                        .label("Web address")
                        .placeholder("https://")
                        .grow(1.)
                        .min_w(0)
                        .on_submit(submit.clone()),
                )
                .child(
                    button("Go", ControlSize::Sm, Variant::Secondary)
                        .test_id("panel-browser-go")
                        .on_press(submit),
                ),
        )
        .child(separator())
        .child(browser_error(validation, "panel-browser-error"))
        .child(show(
            move |r| !r.get(has_url),
            |_| status("Enter a web address to open the browser."),
        ))
        .child(show(
            move |r| r.get(has_url),
            move |b| browser_content(b, owner.clone(), state, Some(address)),
        ))
}

fn browser(b: &mut BuildCx<'_>, owner: ViewOwner, url: &str) -> El {
    let state = BrowserState::new(b, url.into());
    browser_content(b, owner, state, None)
}

fn browser_error(error: Signal<Option<String>>, id: &'static str) -> impl IntoView {
    show(
        move |r| r.with(error, Option::is_some),
        move |_| status(bind(move |r| r.get(error).unwrap_or_default())).test_id(id),
    )
}

fn browser_content(
    b: &mut BuildCx<'_>,
    owner: ViewOwner,
    state: BrowserState,
    address: Option<Signal<BrowserAddress>>,
) -> El {
    let platform = b.read(|r| owner.app.platform(r));
    let native =
        platform.native_browser() && b.read(|r| r.with(state.requested, |url| is_web_url(url)));
    let app = owner.app;
    let actual_url = b.memo(move |r| {
        if native {
            r.with(state.page, |page| page.url.clone())
                .unwrap_or_default()
        } else {
            r.get(state.requested)
        }
    });
    let event_owner = owner.clone();
    let mut body = col()
        .test_id("panel-browser-page")
        .min_h(0)
        .min_w(0)
        .grow(1.)
        .basis(0);
    let find = native.then(|| BrowserFind::new(b, app));
    if let Some(find) = find {
        body = body
            .on_command(BROWSER_FIND_COMMAND, move |w| find.open(w, app))
            .on_command(BROWSER_FOCUS_FIND_COMMAND, |w| w.focus(BROWSER_FIND_QUERY))
            .on_key(move |w, event| find.escape(w, event));
    }

    let open = platform.clone();
    let tools = toolbar()
        .gap(4)
        .children(native.then(|| browser_navigation(state.page)))
        .child(
            quiet(bind(move |r| {
                let page = r.get(state.page);
                page.title
                    .filter(|title| !title.trim().is_empty())
                    .or(page.url)
                    .unwrap_or_else(|| r.get(state.requested))
            }))
            .test_id("panel-browser-title")
            .text_overflow(TextOverflow::Ellipsis)
            .min_w(0)
            .grow(1.),
        )
        .children(find.map(|find| {
            icon_button(icons::SEARCH, "Find in page")
                .test_id(BROWSER_FIND)
                .on_press(move |w| find.open(w, app))
        }))
        .child(
            icon_button(icons::EXTERNAL_LINK, "Open in browser")
                .test_id("panel-browser-external")
                .disabled(bind(move |r| r.with(actual_url, |url| !is_web_url(url))))
                .on_press(move |w| {
                    if let Err(error) = open.open_url(&w.get(actual_url)) {
                        app.report(w, error);
                    }
                }),
        )
        .child(
            icon_button(icons::PAPERCLIP, "Add page reference")
                .test_id("panel-browser-reference")
                .disabled(bind(move |r| {
                    r.with(actual_url, |url| !is_web_url(url))
                        || r.with(state.page, |page| page.loading)
                }))
                .on_press(move |w| {
                    let url = w.get(actual_url);
                    let mut owner = owner.clone();
                    if owner.key == TabKey::Browser {
                        owner.id = format!("browser:{url}");
                    }
                    if native {
                        capture_browser(w, owner, url, platform.as_ref());
                    } else {
                        owner.stage_text(w, ViewKind::Browser, ViewAnchor::Whole, &url, None);
                    }
                }),
        );
    body.child(tools)
        .children(find.map(BrowserFind::bar))
        .child(browser_error(state.failure, "panel-browser-load-error"))
        .children(native.then(|| {
            native_view("web")
                .native_slot(NativeSlot::Underlay)
                .native_props(bind(move |r| json!({ "url": r.get(state.requested) })))
                .role(Role::WebView)
                .label("Web page")
                .test_id(BROWSER_NATIVE)
                .grow(1.)
                .min_h(0)
                .min_w(0)
                .on_native(move |w, event| state.on_event(w, &event_owner, address, event))
        }))
        .children((!native).then(|| status("Embedded browsing is unavailable for this page.")))
}

fn browser_navigation(page: Signal<BrowserPage>) -> El {
    row()
        .gap(4)
        .child(
            browser_button(icons::ARROW_LEFT, "Back", "panel-browser-back", "go_back")
                .disabled(bind(move |r| r.with(page, |page| !page.can_go_back))),
        )
        .child(
            browser_button(
                icons::ARROW_RIGHT,
                "Forward",
                "panel-browser-forward",
                "go_forward",
            )
            .disabled(bind(move |r| r.with(page, |page| !page.can_go_forward))),
        )
        .child(keyed(
            move |r| r.with(page, |page| page.loading),
            move |_, loading| {
                if *loading {
                    browser_button(
                        icons::SQUARE,
                        "Stop loading",
                        "panel-browser-stop",
                        "stop_loading",
                    )
                } else {
                    browser_button(
                        icons::REFRESH_CW,
                        "Reload",
                        "panel-browser-reload",
                        "reload",
                    )
                    .disabled(bind(move |r| r.with(page, |page| page.url.is_none())))
                }
            },
        ))
}

fn browser_button(icon: icons::LucideIcon, label: &str, id: &str, command: &'static str) -> El {
    icon_button(icon, label).test_id(id).on_press(move |w| {
        w.send_native_command(BROWSER_NATIVE, command, Value::Null);
    })
}

fn capture_browser(
    w: &mut WriteCx<'_>,
    owner: ViewOwner,
    url: String,
    platform: &dyn crate::PlatformBridge,
) {
    let (send, mut receive) = channel();
    platform.snapshot_browser(
        &url,
        Box::new(move |result| {
            let _ = send.send(result);
        }),
    );
    let app = owner.app;
    let runtime = app.runtime(w);
    w.spawn_in(
        app.scope,
        "Capture browser evidence",
        move |task| async move {
            let Some(result) = task.recv(&mut receive).await else {
                return;
            };
            let evidence = match result {
                Ok(bytes) => runtime
                    .stage_evidence(&owner.thread, bytes, "image/png".into())
                    .await
                    .map_err(|error| error.to_string()),
                Err(error) => Err(error),
            };
            task.write(move |w| match evidence {
                Ok(evidence) => {
                    owner.stage(w, ViewKind::Browser, ViewAnchor::Whole, evidence, Some(url))
                }
                Err(error) => app.report(w, error),
            });
        },
    );
}

#[derive(Clone, Copy)]
struct BrowserFind {
    visible: Signal<bool>,
    query: Signal<String>,
}

#[derive(Clone, Copy)]
enum FindDirection {
    Next,
    Previous,
}

impl BrowserFind {
    fn new(b: &mut BuildCx<'_>, app: App) -> Self {
        let find = Self {
            visible: b.signal(false),
            query: b.signal(String::new()),
        };
        b.on_chord("mod+f".parse().expect("valid find shortcut"), |w| {
            w.request_command(BROWSER_FIND_COMMAND);
        });
        // AppKit can deliver the key equivalent while WebKit owns first responder.
        b.menus(move |r| {
            if !browser_find_available(r, app) {
                return Vec::new();
            }
            vec![Menu {
                name: "Browser".into(),
                items: vec![MenuItem::Action {
                    id: BROWSER_FIND_COMMAND.into(),
                    label: "Find in Page…".into(),
                    enabled: true,
                    checked: None,
                    shortcut: Some("mod+f".into()),
                }],
            }]
        });
        find
    }

    fn open(self, w: &mut WriteCx<'_>, app: App) {
        if !w.read(|r| browser_find_available(r, app)) {
            return;
        }
        w.set_if_changed(self.visible, true);
        w.request_command_after_commit(BROWSER_FOCUS_FIND_COMMAND);
    }

    fn close(self, w: &mut WriteCx<'_>) {
        w.send_native_command(BROWSER_NATIVE, "clear_find", Value::Null);
        w.set(self.visible, false);
        w.set(self.query, String::new());
        w.focus(BROWSER_FIND);
    }

    fn escape(self, w: &mut WriteCx<'_>, event: &KeyEvent) -> bool {
        if event.key != Key::Escape || !event.modifiers.is_empty() || !w.get(self.visible) {
            return false;
        }
        self.close(w);
        true
    }

    fn search(self, w: &mut WriteCx<'_>, direction: FindDirection) {
        let query = w.get(self.query);
        if query.is_empty() {
            w.send_native_command(BROWSER_NATIVE, "clear_find", Value::Null);
        } else {
            w.send_native_command(
                BROWSER_NATIVE,
                "find",
                json!({"query": query, "backwards": matches!(direction, FindDirection::Previous)}),
            );
        }
    }

    fn bar(self) -> impl IntoView {
        show(
            move |r| r.get(self.visible),
            move |_| {
                toolbar()
                    .test_id("panel-browser-find-bar")
                    .child(
                        text_field(self.query.into())
                            .test_id(BROWSER_FIND_QUERY)
                            .label("Find in page")
                            .placeholder("Find in page")
                            .grow(1.)
                            .min_w(0)
                            .on_key(move |w, event| self.escape(w, event))
                            .on_input(move |w, _| self.search(w, FindDirection::Next))
                            .on_submit(move |w| self.search(w, FindDirection::Next)),
                    )
                    .child(
                        icon_button(icons::CHEVRON_UP, "Previous match")
                            .test_id("panel-browser-find-previous")
                            .on_press(move |w| self.search(w, FindDirection::Previous)),
                    )
                    .child(
                        icon_button(icons::CHEVRON_DOWN, "Next match")
                            .test_id("panel-browser-find-next")
                            .on_press(move |w| self.search(w, FindDirection::Next)),
                    )
                    .child(
                        icon_button(icons::X, "Close find")
                            .test_id("panel-browser-find-close")
                            .on_press(move |w| self.close(w)),
                    )
            },
        )
    }
}

fn browser_find_available(r: &mut ReadCx<'_>, app: App) -> bool {
    !(r.get(app.commands_open)
        || r.get(app.settings_open)
        || (r.get(app.compact) && r.get(app.sidebar_open)))
}

fn is_web_url(value: &str) -> bool {
    let Some((scheme, location)) = value.split_once("://") else {
        return false;
    };
    let valid_scheme = scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https");
    let host = location.split(['/', '?', '#']).next().unwrap_or_default();
    valid_scheme
        && !host.is_empty()
        && !value
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
}

fn line_anchor(start: Option<u64>, end: Option<u64>) -> ViewAnchor {
    match start {
        Some(start) if start > 0 => ViewAnchor::Lines {
            start,
            end: end.unwrap_or(start).max(start),
        },
        _ => ViewAnchor::Whole,
    }
}

pub(super) fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

pub(super) fn file_id(path: &str) -> String {
    format!("file:{path}")
}

pub(super) fn diff_id(path: Option<&str>) -> String {
    path.map_or_else(|| "changes".into(), |path| format!("diff:{path}"))
}

pub(super) fn target_context(target: &ViewTarget) -> (String, ViewAnchor) {
    match target {
        ViewTarget::File {
            path,
            start_line,
            end_line,
        } => (file_id(path), line_anchor(*start_line, *end_line)),
        ViewTarget::Diff { path, .. } => (diff_id(path.as_deref()), ViewAnchor::Whole),
        ViewTarget::Artifact { artifact_id, path } => (
            format!("artifact:{artifact_id}"),
            path.as_ref()
                .map_or(ViewAnchor::Whole, |path| ViewAnchor::Item {
                    id: path.clone(),
                }),
        ),
        ViewTarget::Browser { page } => (format!("browser:{page}"), ViewAnchor::Whole),
        ViewTarget::Terminal { terminal } => (format!("terminal:{terminal}"), ViewAnchor::Whole),
    }
}

pub(super) fn target_label(target: &ViewTarget) -> String {
    match target {
        ViewTarget::File { path, .. } => basename(path).into(),
        ViewTarget::Diff { path, .. } => path.as_deref().map_or("Changes", basename).into(),
        ViewTarget::Artifact { artifact_id, path } => path
            .as_deref()
            .map_or(artifact_id.as_str(), basename)
            .into(),
        ViewTarget::Browser { page } => page.clone(),
        ViewTarget::Terminal { terminal } => terminal.clone(),
    }
}

fn prefix(text: &str, limit: usize) -> &str {
    &text[..text.floor_char_boundary(limit)]
}

fn excerpt<'a>(lines: impl IntoIterator<Item = &'a str>, limit: usize) -> String {
    let mut text = String::new();
    for line in lines {
        if text.len() == limit {
            break;
        }
        let remaining = limit - text.len();
        text.push_str(prefix(line, remaining));
        if line.len() >= remaining {
            break;
        }
        text.push('\n');
    }
    text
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
        let rows = side_by_side(&lines);
        assert!(matches!(&rows[0], DiffRow::Unified(line) if line.kind == DiffLineKind::Header));
        assert!(
            matches!(&rows[1], DiffRow::Split(Some(old), Some(new)) if old.text == "old" && new.text == "new")
        );
        assert!(matches!(&rows[2], DiffRow::Split(Some(old), None) if old.text == "extra"));
        assert!(
            matches!(&rows[3], DiffRow::Split(Some(old), Some(new)) if old.old == Some(3) && new.new == Some(2))
        );
    }

    #[test]
    fn terminal_clear_excludes_buffered_output_after_ring_wrap() {
        assert_eq!(retained_start(15, 10, 11), 6);
        assert_eq!(retained_start(15, 10, 4), 0);
        assert_eq!(retained_start(15, 10, 15), 10);
        assert_eq!(
            terminal_text(b"\x1b[32mok\x1b[0m\r\n\x1b]0;title\x07done"),
            "ok\ndone"
        );
    }

    #[test]
    fn frozen_evidence_respects_unicode_boundaries() {
        assert_eq!(excerpt(["héllo", "world"], 2), "h");
        assert_eq!(excerpt(["héllo", "world"], 7), "héllo\n");
    }
}
