//! Changes / Diff view with Unified & Split layouts, visible-row syntax highlighting,
//! inline line comments, and revert/commit actions.

use std::{collections::HashMap, fmt, sync::Arc};

use octara::{prelude::*, view::Rich};
use octara_icons as icons;
use octara_kit::{
    ButtonVariant as Variant, DialogState, PopoverState, button, dialog, headless::DisclosureState,
    icon_button, popover, separator, text_area, text_field,
};
use octoii_client::workspace::{DiffFile, DiffLine, DiffLineKind, DiffScope, WorkspaceDiff};
use octoii_core::{
    agent::{InboxItem, MessagePart, UserMessage},
    view::{ViewAnchor, ViewEvidence, ViewKind, ViewRef},
};

use octoii_ui_core::{
    App,
    design::{
        code::{SOURCE_PREVIEW_BYTES, paint_source, source_language},
        popups::{picker_option, picker_popup},
        surface::picker_trigger,
        workbench::{ActionGlyph, HAIRLINE, telemetry},
    },
    theme::{DIFF_ADDED, DIFF_REMOVED, DiffMarkers, WELL},
};

use super::source::{LineExtents, MAX_LINE_PREVIEW_BYTES, next_revision, row_height, text_chunk};
use super::{
    CODE_ROW_HEIGHT, ScrollBookmark, ViewOwner, code_rows, committed_generation, diff_id, loaded,
    prefix, preview_viewport, query, selectable_row, source_code, source_row_text, source_viewport,
    status, toolbar,
    tree::{
        ChangeCount, TreeEntry, TreeNavigation, TreeStyle, file_tree, project_files, workbench_wide,
    },
    viewport,
};
use crate::panel::{DiffLayout, DiffNote, PanelState, TabKey, open_tab};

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

impl DiffLayout {
    fn label(self) -> &'static str {
        match self {
            Self::Unified => "Unified",
            Self::Split => "Split",
        }
    }
}

impl fmt::Display for DiffLayout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

pub(super) fn changes(b: &mut BuildCx<'_>, app: App, thread: &str, source: DiffSource) -> El {
    let panel = PanelState::from_context(b);
    let thread = Arc::<str>::from(thread);
    let read_thread = thread.clone();
    let wide = workbench_wide(b, app);
    let layout = b.memo(move |r| {
        if r.get(wide) {
            r.get(panel.diff_layout)
        } else {
            DiffLayout::Unified
        }
    });
    let selection = b.signal(None::<String>);
    let scroll = ScrollBookmark::new(b);
    let navigation = TreeNavigation::new(b);
    let notes = notes_button(b, app, panel, thread.clone());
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
    let available_path = match &source {
        DiffSource::Workspace => None,
        DiffSource::View(target) => target.path.clone(),
    };
    let has_files = b.memo(move |r| {
        r.with(queried.read_only(), |state| match state {
            ResourceState::Ready(diff) => file_indices(diff, available_path.as_deref())
                .next()
                .is_some(),
            _ => false,
        })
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
        .on_command("workbench.jump-to-file", move |w| {
            if w.get(has_files) {
                w.set(navigation.jump, true);
            }
        })
        .child(
            toolbar()
                .child(scope)
                .child(show(
                    move |r| !r.get(wide) && r.get(has_files),
                    move |_| {
                        button("Jump to File")
                            .sm()
                            .ghost()
                            .test_id("panel-diff-jump")
                            .on_press(move |w| w.set(navigation.jump, true))
                    },
                ))
                .child(spacer())
                .child(show(move |r| r.get(wide), move |_| layout_selector(panel)))
                .child(notes)
                .child(
                    icon_button(icons::REFRESH_CW)
                        .label("Refresh changes")
                        .test_id("panel-diff-refresh")
                        .on_press(move |w| queried.refresh(w)),
                ),
        )
        .child(separator())
        .child(loaded(queried, "Loading changes…", move |b, diff| {
            diff_body(
                b,
                app,
                &thread,
                &source,
                DiffControls {
                    layout,
                    selection,
                    scroll,
                    wide,
                    navigation,
                    request: queried,
                },
                diff.clone(),
            )
        }))
}

fn diff_query(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    revisions: Option<(Option<String>, Option<String>)>,
    scope: impl Fn(&mut ReadCx<'_>) -> DiffScope + 'static,
) -> Resource<Arc<WorkspaceDiff>> {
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
    let scroll = ScrollBookmark::new(b);
    col()
        .min_w(0)
        .child(loaded(request, "Loading changes…", move |b, diff| {
            inline_files(b, app, diff.clone(), path.as_deref(), scroll)
        }))
}

pub(super) fn changes_inline(
    b: &mut BuildCx<'_>,
    app: App,
    diff: Arc<WorkspaceDiff>,
    path: Option<&str>,
) -> El {
    let scroll = ScrollBookmark::new(b);
    inline_files(b, app, diff, path, scroll)
}

fn inline_files(
    b: &mut BuildCx<'_>,
    app: App,
    diff: Arc<WorkspaceDiff>,
    path: Option<&str>,
    scroll: ScrollBookmark<DiffSlotKey, String>,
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
            .child(diff_file_inline(app, diff, index, scroll))
        }
        _ => {
            let opened = b.signal(None::<String>);
            body.children(visible.into_iter().map(|index| {
                let path = diff.files[index].path.clone();
                let read_path = path.clone();
                let open = b.binding(
                    move |r| r.with(opened, |opened| opened.as_ref() == Some(&read_path)),
                    move |w, open| w.set(opened, open.then(|| path.clone())),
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
                    .child(
                        disclosure
                            .panel(move |_| diff_file_inline(app, diff.clone(), index, scroll)),
                    )
            }))
        }
    }
}

fn visible_files(diff: &WorkspaceDiff, path: Option<&str>) -> Vec<usize> {
    project_files(file_indices(diff, path).map(|(rank, file)| (file.path.as_str(), rank)))
        .into_iter()
        .filter_map(|row| row.value)
        .collect()
}

fn file_indices<'a>(
    diff: &'a WorkspaceDiff,
    path: Option<&'a str>,
) -> impl Iterator<Item = (usize, &'a DiffFile)> {
    diff.files
        .iter()
        .enumerate()
        .filter(move |(_, file)| path.is_none_or(|path| path == file.path))
}

fn layout_selector(panel: PanelState) -> El {
    row()
        .test_id("panel-diff-layout")
        .label("Diff layout")
        .gap(2)
        .children([DiffLayout::Unified, DiffLayout::Split].map(|layout| {
            button(layout.label())
                .sm()
                .ghost()
                .selected(move |r: &mut ReadCx<'_>| r.get(panel.diff_layout) == layout)
                .build()
                .style_with(move |r, style| {
                    if r.get(panel.diff_layout) == layout {
                        style.bg(ColorToken::SurfaceSelected)
                    } else {
                        style
                    }
                })
                .on_press(move |w| w.set(panel.diff_layout, layout))
        }))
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
        .child(telemetry(format!("+{}", file.added)).text_color(DIFF_ADDED))
        .child(telemetry(format!("−{}", file.removed)).text_color(DIFF_REMOVED))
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
    popover(PopoverState::new(b, open))
        .test_id("panel-diff-scope")
        .popup(
            picker_popup()
                .placement(Placement::BELOW.fit(true))
                .min_width(160.0),
        )
        .trigger(trigger)
        .content(move |_| {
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
        })
        .build(b)
}

type DiffDocument = (&'static str, String);

struct DiffControls {
    layout: Memo<DiffLayout>,
    selection: Signal<Option<String>>,
    scroll: ScrollBookmark<DiffSlotKey, DiffDocument>,
    wide: Memo<bool>,
    navigation: TreeNavigation,
    request: Resource<Arc<WorkspaceDiff>>,
}

fn diff_body(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    source: &DiffSource,
    controls: DiffControls,
    diff: Arc<WorkspaceDiff>,
) -> El {
    let DiffControls {
        layout,
        selection,
        scroll,
        wide,
        navigation,
        request,
    } = controls;
    let panel = PanelState::from_context(b);
    let thread = Arc::<str>::from(thread);
    let read_thread = thread.clone();
    let source = source.clone();
    let read_source = source.clone();
    let filtered = match &source {
        DiffSource::Workspace => None,
        DiffSource::View(target) => target.path.as_deref(),
    };
    let files = project_files(file_indices(&diff, filtered).map(|(index, file)| {
        (
            file.path.as_str(),
            (
                index,
                ChangeCount {
                    added: file.added,
                    removed: file.removed,
                },
            ),
        )
    }));
    let Some(first) = files
        .iter()
        .find_map(|row| row.value.map(|(index, _)| index))
    else {
        let message = if diff.files.is_empty() {
            "No changes in this scope"
        } else {
            "This file is outside the current comparison."
        };
        let replacement = if filtered.is_some() {
            TabKey::Changes
        } else {
            TabKey::Files
        };
        let label = if filtered.is_some() {
            "View all changes"
        } else {
            "Browse files"
        };
        return col()
            .child(status(message).test_id("panel-diff-empty"))
            .child(
                button(label)
                    .sm()
                    .ghost()
                    .on_press(move |w| open_tab(w, app, panel, &thread, replacement.clone())),
            );
    };
    let file_ranks = files
        .iter()
        .filter_map(|row| row.value.map(|(index, _)| (row.path.clone(), index)))
        .collect::<HashMap<_, _>>();
    let files = Arc::new(
        files
            .into_iter()
            .map(|row| TreeEntry {
                path: row.path,
                parent: row.parent,
                name: row.name,
                value: row.value.map(|(_, count)| Some(count)),
            })
            .collect::<Vec<_>>(),
    );
    let scope = match &source {
        DiffSource::Workspace => b.read(|r| scope_label(panel.change_scope(r, &thread))),
        DiffSource::View(_) => "",
    };
    let change_path = b.memo(move |r| panel.change_path(r, &read_thread));
    let picked = b.memo(move |r| {
        let path = match &read_source {
            DiffSource::Workspace => r.get(change_path),
            DiffSource::View(_) => r.get(selection),
        };
        path.and_then(|path| file_ranks.get(&path).copied())
            .unwrap_or(first)
    });
    let row_diff = diff.clone();
    let row_thread = thread.clone();
    let row_source = source.clone();
    let tree_selection = b.binding(
        move |r| Some(row_diff.files[r.get(picked)].path.clone()),
        move |w, path: Option<String>| {
            let Some(path) = path else { return };
            match row_source {
                DiffSource::Workspace => panel.set_change_path(w, &row_thread, path),
                DiffSource::View(_) => w.set(selection, Some(path)),
            }
            w.set(navigation.jump, false);
        },
    );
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
    let rail = files.clone();
    let selected = diff.clone();
    let body = row()
        .grow(1.0)
        .basis(0)
        .min_h(0)
        .min_w(0)
        .child(show(
            move |r| r.get(wide) && !r.get(navigation.jump),
            move |b| {
                col()
                    .w(172)
                    .shrink(0.)
                    .border_r(1.0)
                    .border_color(HAIRLINE)
                    .child(diff_tree(b, navigation, rail.clone(), tree_selection))
            },
        ))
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
                diff_file(
                    b,
                    owner,
                    selected_file.clone(),
                    *index,
                    layout,
                    scroll,
                    (scope, file.path.clone()),
                )
            },
        ));
    col()
        .grow(1.0)
        .basis(0)
        .min_h(0)
        .min_w(0)
        .child(keyed(
            move |r| r.get(picked),
            move |_, index| {
                let file = &selected.files[*index];
                diff_file_label(file)
                    .min_h(26)
                    .px(8)
                    .test_id("panel-diff-selected-file")
            },
        ))
        .child(body)
        .child(navigation.drawer(b, "panel-diff-jump-drawer", move |b| {
            col()
                .h(360.)
                .min_h(0)
                .child(diff_tree(b, navigation, files.clone(), tree_selection))
        }))
        .children(
            selectable.then(|| {
                diff_actions(b, app, panel, actions_thread, actions_diff, picked, request)
            }),
        )
}

fn diff_tree(
    b: &mut BuildCx<'_>,
    navigation: TreeNavigation,
    files: Arc<Vec<TreeEntry<Option<ChangeCount>>>>,
    selection: Binding<Option<String>>,
) -> El {
    file_tree(
        b,
        navigation,
        files,
        selection,
        TreeStyle {
            id: "panel-diff-files",
            path_id: "panel-diff-file-",
            label: "Changed files",
        },
    )
}

#[derive(Clone)]
struct LineComment {
    line: usize,
    label: String,
    focus_id: String,
    anchor: ViewAnchor,
    evidence: String,
}

struct DiffReader {
    owner: ViewOwner,
    path: String,
    comparison: String,
    comment: Signal<Option<LineComment>>,
    draft: Signal<String>,
    text: Arc<DiffText>,
}

impl DiffReader {
    fn lines(&self) -> &[DiffLine] {
        self.text.lines()
    }
}

struct DiffText {
    diff: Arc<WorkspaceDiff>,
    file_index: usize,
    starts: Vec<usize>,
    revision: u64,
}

impl DiffText {
    fn new(diff: Arc<WorkspaceDiff>, file_index: usize) -> Self {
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

    fn lines(&self) -> &[DiffLine] {
        &self.diff.files[self.file_index].lines
    }

    fn line(&self, rank: usize) -> &str {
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

    fn has_shortened_lines(&self) -> bool {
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

fn preview_status(file: &DiffFile) -> Option<&'static str> {
    if file.lines.is_empty() {
        Some("No text diff is available. Open the file to preview it.")
    } else if file.lines.iter().any(|line| line.text.contains('\0')) {
        Some("Binary changes cannot be previewed as text.")
    } else {
        None
    }
}

fn diff_file(
    b: &mut BuildCx<'_>,
    owner: ViewOwner,
    diff: Arc<WorkspaceDiff>,
    file_index: usize,
    layout: Memo<DiffLayout>,
    scroll: ScrollBookmark<DiffSlotKey, DiffDocument>,
    document: DiffDocument,
) -> El {
    let file = &diff.files[file_index];
    if let Some(message) = preview_status(file) {
        let panel = owner.panel;
        let app = owner.app;
        let thread = owner.thread.clone();
        let path = file.path.clone();
        return col().grow(1.).child(status(message)).child(
            button("Open file").sm().ghost().on_press(move |w| {
                panel.set_file(w, &thread, path.clone());
                crate::panel::open_tab(w, app, panel, &thread, TabKey::Files);
            }),
        );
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
        text: Arc::new(DiffText::new(diff, file_index)),
    });
    let app = reader.owner.app;
    col()
        .grow(1.)
        .basis(0)
        .min_h(0)
        .min_w(0)
        .children(
            reader
                .text
                .has_shortened_lines()
                .then(|| status("Long lines are shortened in this preview.")),
        )
        .child(keyed(
            move |r| r.get(app.appearance.theme.code_font_size()),
            move |b, _| {
                let unified = ExtentCache::new(b);
                let split = ExtentCache::new(b);
                let reader = reader.clone();
                let document = document.clone();
                keyed(
                    move |r| r.get(layout),
                    move |b, layout| {
                        let cache = match layout {
                            DiffLayout::Unified => unified,
                            DiffLayout::Split => split,
                        };
                        let entries = Arc::new(diff_rows(reader.lines(), *layout));
                        let extents = LineExtents {
                            revision: next_revision(),
                            rows: entries.len(),
                            height: CODE_ROW_HEIGHT,
                        };
                        let restore = entries.clone();
                        scroll.track(b, document.clone(), cache, move |position| {
                            project_position(position, &restore)
                        });
                        let slots =
                            b.list_from(entries.iter().enumerate().map(|(rank, (key, row))| {
                                (DiffSlotKey::Line(key.clone()), DiffSlot::Line(rank, *row))
                            }));
                        let comment = reader.comment;
                        b.watch(
                            move |r| {
                                r.with(comment, |comment| comment.as_ref().map(|value| value.line))
                            },
                            move |w, line, previous| {
                                if let Some(Some(previous)) = previous {
                                    w.remove_row(slots, &DiffSlotKey::Editor(*previous));
                                }
                                if let Some(line) = line
                                    && let Some(rank) =
                                        entries.iter().position(|(_, row)| row.contains(*line))
                                {
                                    w.insert_row(
                                        slots,
                                        rank + 1,
                                        DiffSlotKey::Editor(*line),
                                        DiffSlot::Editor,
                                    );
                                }
                            },
                        );
                        let render = reader.clone();
                        let copy = reader.clone();
                        source_viewport(viewport())
                            .test_id("panel-diff-lines")
                            .child(virtual_each_with_copy(
                                slots,
                                diff_options(cache).measure_height(move |_, slot, _| match *slot {
                                    DiffSlot::Line(rank, _) => row_height(&extents, rank),
                                    DiffSlot::Editor => 0., // The inline editor is measured by Octara.
                                }),
                                move |b, _, slot| match b.sample(slot) {
                                    DiffSlot::Line(rank, row) => diff_row(row, rank, &render),
                                    DiffSlot::Editor => {
                                        comment_editor(b, &render).min_w(rel(1.0)).select_none()
                                    }
                                },
                                move |_, slot| match slot {
                                    DiffSlot::Line(_, row) => diff_copy(*row, &copy.text),
                                    DiffSlot::Editor => source_row_text(""),
                                },
                            ))
                    },
                )
            },
        ))
}

fn diff_file_inline(
    app: App,
    diff: Arc<WorkspaceDiff>,
    index: usize,
    scroll: ScrollBookmark<DiffSlotKey, String>,
) -> El {
    let file = &diff.files[index];
    if let Some(message) = preview_status(file) {
        return status(message);
    }
    let text = Arc::new(DiffText::new(diff, index));
    col().min_w(0).child(keyed(
        move |r| r.get(app.appearance.theme.code_font_size()),
        move |b, _| {
            let file = &text.diff.files[index];
            let cache = scroll.cache(b, file.path.clone());
            let extents = LineExtents {
                revision: text.revision(),
                rows: file.lines.len(),
                height: CODE_ROW_HEIGHT,
            };
            let height = extents.offset(ExtentAxis::Row, extents.len(ExtentAxis::Row));
            let rows = b.list_from(
                diff_rows(&file.lines, DiffLayout::Unified)
                    .into_iter()
                    .enumerate()
                    .map(|(index, (key, _))| (DiffSlotKey::Line(key), index)),
            );
            let render = text.clone();
            let copy = text.clone();
            source_viewport(
                col()
                    .test_id("inline-diff-lines")
                    .h(height.min(300.) as f32)
                    .min_w(0),
            )
            .child(virtual_each_with_copy(
                rows,
                diff_options(cache).measure_height(move |_, rank, _| row_height(&extents, *rank)),
                move |b, _, line| {
                    let line_index = b.sample(line);
                    diff_line(
                        app,
                        &render.lines()[line_index],
                        DiffColumn::Unified,
                        render.label(line_index),
                        None,
                    )
                    .min_w(rel(1.0))
                    .test_id(format!("inline-diff-line-{line_index}"))
                },
                move |_, line| source_row_text(copy.preview_line(*line)),
            ))
        },
    ))
}

#[derive(Clone, Copy)]
enum DiffRow {
    Unified(usize),
    Split(Option<usize>, Option<usize>),
}

impl DiffRow {
    fn contains(self, line: usize) -> bool {
        match self {
            Self::Unified(index) => line == index,
            Self::Split(old, new) => old == Some(line) || new == Some(line),
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum DiffRowKey {
    Hunk(Arc<str>, usize),
    Numbered { old: Option<u64>, new: Option<u64> },
}

#[derive(Clone, Eq, Hash, PartialEq)]
enum DiffSlotKey {
    Line(DiffRowKey),
    Editor(usize),
}

#[derive(Clone, Copy)]
enum DiffSlot {
    Line(usize, DiffRow),
    Editor,
}

fn diff_rows(lines: &[DiffLine], layout: DiffLayout) -> Vec<(DiffRowKey, DiffRow)> {
    let rows = match layout {
        DiffLayout::Unified => (0..lines.len()).map(DiffRow::Unified).collect(),
        DiffLayout::Split => side_by_side_indexed(lines),
    };
    let mut hunks = HashMap::new();
    rows.into_iter()
        .map(|row| {
            let key = match row {
                DiffRow::Unified(index) => {
                    let line = &lines[index];
                    if line.kind == DiffLineKind::Header {
                        let occurrence = hunks.entry(line.text.as_str()).or_insert(0);
                        let key = DiffRowKey::Hunk(Arc::from(line.text.as_str()), *occurrence);
                        *occurrence += 1;
                        key
                    } else {
                        DiffRowKey::Numbered {
                            old: line.old,
                            new: line.new,
                        }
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

fn project_position(
    mut position: ExtentPosition<DiffSlotKey>,
    rows: &[(DiffRowKey, DiffRow)],
) -> ExtentPosition<DiffSlotKey> {
    if position.anchor == Some(AnchorState::End) {
        return position;
    }
    let Some(AnchorState::Row {
        key: DiffSlotKey::Line(anchor),
        offset,
    }) = position.anchor.take()
    else {
        return position;
    };
    let exact = rows.iter().find(|(key, _)| key == &anchor);
    let matched = exact.or_else(|| {
        let DiffRowKey::Numbered { old, new } = anchor else {
            return None;
        };
        rows.iter().find(|(key, _)| match key {
            DiffRowKey::Numbered {
                old: row_old,
                new: row_new,
            } => (old.is_some() && old == *row_old) || (new.is_some() && new == *row_new),
            DiffRowKey::Hunk(..) => false,
        })
    });
    position.anchor = matched.map(|(key, _)| AnchorState::Row {
        key: DiffSlotKey::Line(key.clone()),
        offset,
    });
    position
}

fn diff_options<T>(cache: ExtentCache<DiffSlotKey>) -> VirtualOptions<DiffSlotKey, T> {
    code_rows(cache).row_label(|key| match key {
        DiffSlotKey::Line(key) => format!("{key:?}"),
        DiffSlotKey::Editor(line) => format!("comment-{line}"),
    })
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
        DiffRow::Split(old, new) => diff_split_row(
            diff_cell(old, DiffColumn::Old, index, reader),
            diff_cell(new, DiffColumn::New, index, reader),
        ),
    };
    visual.min_w(rel(1.0))
}

#[ui]
fn diff_split_row(old: El, new: El) -> El {
    row()
        .min_w(0)
        .child(old.grow(1.).basis(0))
        .child(el().w(1).bg(HAIRLINE))
        .child(new.grow(1.).basis(0))
}

#[ui]
fn diff_line_frame() -> El {
    row()
        .align(AlignItems::Center)
        .gap(5)
        .px(6)
        .min_h(CODE_ROW_HEIGHT)
}

#[ui]
fn diff_gutter() -> El {
    row()
        .min_h(CODE_ROW_HEIGHT)
        .shrink(0.)
        .align(AlignItems::Center)
        .gap(5)
}

fn diff_cell(
    entry: Option<usize>,
    column: DiffColumn,
    index: usize,
    reader: &Arc<DiffReader>,
) -> El {
    let Some(line_idx) = entry else {
        return el().min_w(0).min_h(CODE_ROW_HEIGHT).bg(ColorToken::Surface);
    };
    let app = reader.owner.app;
    let line = &reader.lines()[line_idx];
    let label = reader.text.label(line_idx);
    if line.kind == DiffLineKind::Header {
        return diff_line(app, line, column, label, None)
            .test_id(format!("panel-diff-hunk-{index}"));
    }
    let (anchor, side) = match column {
        DiffColumn::Unified => (line.new.or(line.old), "unified"),
        DiffColumn::Old => (line.old, "old"),
        DiffColumn::New => (line.new, "new"),
    };
    let Some(number) = anchor else {
        return diff_line(app, line, column, label, None);
    };
    let (sign, color) = line_marker(line.kind);
    let part = if matches!(column, DiffColumn::Old) || line.kind == DiffLineKind::Removed {
        "old"
    } else {
        "new"
    };
    let row_id = format!("panel-diff-line-{side}-{index}");
    let gutter_id = format!("panel-diff-annotate-{side}-{index}");
    let row_label = format!("Comment on {part} line {number}");
    let open = {
        let reader = reader.clone();
        let focus_id = gutter_id.clone();
        move |w: &mut WriteCx<'_>| {
            let current = w.get(reader.comment);
            if current
                .as_ref()
                .is_some_and(|comment| comment.focus_id == focus_id)
            {
                w.focus("panel-diff-comment-input");
                return;
            }
            let anchor = ViewAnchor::Lines {
                start: number,
                end: number,
            };
            let label = format!("{}:{number} ({part})", reader.path);
            let evidence = format!(
                "{label}{}\n{sign}{}",
                reader.comparison,
                prefix(reader.text.line(line_idx), 12 * 1024),
            );
            reader.owner.select(w, anchor.clone());
            w.set(reader.draft, String::new());
            w.set(
                reader.comment,
                Some(LineComment {
                    line: line_idx,
                    label,
                    focus_id: focus_id.clone(),
                    anchor,
                    evidence,
                }),
            );
            if current.is_some_and(|comment| comment.line == line_idx) {
                w.focus("panel-diff-comment-input");
            }
        }
    };
    let gutter = icon_button(ActionGlyph::Add.icon())
        .label(row_label)
        .test_id(gutter_id)
        .size(18.)
        .shrink(0.)
        .on_press(open)
        .build()
        .when(When::Touch, |style| style.min_w(44.).min_h(44.));
    diff_line(app, line, column, label, Some(gutter))
        .test_id(row_id)
        .style_with(move |r, style| diff_tint(r, style, app, color, 0.16))
}

fn line_marker(kind: DiffLineKind) -> (&'static str, ColorToken) {
    match kind {
        DiffLineKind::Added => ("+", DIFF_ADDED),
        DiffLineKind::Removed => ("−", DIFF_REMOVED),
        _ => (" ", ColorToken::Text),
    }
}

fn diff_line(
    app: App,
    line: &DiffLine,
    column: DiffColumn,
    painted: Rich,
    annotate: Option<El>,
) -> El {
    if line.kind == DiffLineKind::Header {
        return source_code(painted, app)
            .min_h(CODE_ROW_HEIGHT)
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
                    .tabular_nums(true)
                    .shrink(0.)
                    .text_align(TextAlign::End)
                    .text_color(ColorToken::TextMuted)
                    .select_none()
                    .a11y_hidden()
            })
        });
    let body = diff_line_frame().child(
        diff_gutter()
            .style_with(move |r, style| diff_tint(r, style, app, color, 0.20))
            .children(numbers)
            .children(annotate)
            .child(
                source_code(
                    bind(move |r| {
                        if r.get(app.appearance.theme.diff_markers()) == DiffMarkers::PlusMinus {
                            sign
                        } else {
                            ""
                        }
                    }),
                    app,
                )
                .w(12)
                .shrink(0.)
                .select_none()
                .a11y_hidden(),
            ),
    );
    let source = source_code(painted, app).text_color(ColorToken::Text);
    match column {
        DiffColumn::Unified => body.child(source.shrink(0.)),
        DiffColumn::Old | DiffColumn::New => body
            .min_w(0)
            .overflow_x(Overflow::Hidden)
            .child(source.grow(1.).min_w(0)),
    }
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

fn comment_editor(b: &mut BuildCx<'_>, reader: &DiffReader) -> El {
    b.watch(|_| (), |w, _, _| w.focus("panel-diff-comment-input"));
    let comment = reader.comment;
    let draft = reader.draft;
    let owner = reader.owner.clone();
    let close = move |w: &mut WriteCx<'_>| {
        if let Some(line) = w.get(comment) {
            w.set(comment, None);
            w.focus(&line.focus_id);
        }
    };
    let submit = move |w: &mut WriteCx<'_>| {
        let Some(line) = w.get(comment) else { return };
        let note = w.get(draft);
        let note = note.trim();
        if note.is_empty() {
            return;
        }
        let value = DiffNote {
            id: next_revision(),
            label: line.label,
            reference: ViewRef {
                view_id: owner.id.clone(),
                kind: ViewKind::Diff,
                anchor: line.anchor,
                evidence: ViewEvidence::Text {
                    snippet: line.evidence,
                },
                note: Some(note.into()),
            },
        };
        w.update(owner.panel.notes, |notes| {
            notes
                .entry(owner.thread.to_string())
                .or_default()
                .push(value)
        });
        close(w);
    };
    col()
        .test_id("panel-diff-comment")
        .p(8)
        .gap(6)
        .bg(ColorToken::Surface)
        .on_key(move |w, event| {
            if event.key == Key::Escape {
                close(w);
                return true;
            }
            false
        })
        .child(
            text_area(draft.into())
                .test_id("panel-diff-comment-input")
                .label("Comment on this line")
                .placeholder("What should change here?")
                .w(rel(1.0))
                .rows(1, 4)
                .submit_on_enter()
                .on_submit(submit.clone()),
        )
        .child(
            row()
                .justify(JustifyContent::End)
                .gap(6)
                .child(
                    button("Cancel")
                        .sm()
                        .ghost()
                        .test_id("panel-diff-comment-cancel")
                        .on_press(close),
                )
                .child(
                    button("Add note")
                        .sm()
                        .primary()
                        .test_id("panel-diff-comment-add")
                        .disabled(bind(move |r| {
                            r.with(draft, |draft| draft.trim().is_empty())
                        }))
                        .on_press(submit),
                ),
        )
}

fn notes_button(b: &mut BuildCx<'_>, app: App, panel: PanelState, thread: Arc<str>) -> El {
    let open = b.signal(false);
    let read_thread = thread.clone();
    let notes = b.derive_list(move |r| {
        r.with(panel.notes, |notes| {
            notes
                .get(read_thread.as_ref())
                .into_iter()
                .flatten()
                .map(|note| (note.id, note.clone()))
                .collect()
        })
    });
    let read_thread = thread.clone();
    let sending = b.memo(move |r| {
        r.with(panel.sending_notes, |threads| {
            threads.contains(read_thread.as_ref())
        })
    });
    popover(PopoverState::new(b, open))
        .test_id("panel-diff-notes")
        .popup(
            picker_popup()
                .placement(Placement::BELOW.fit(true))
                .min_width(240.0),
        )
        .trigger(
            button(bind(move |r| match r.len(notes) {
                0 => "Notes".to_owned(),
                count => format!("Notes {count}"),
            }))
            .sm()
            .ghost()
            .build(),
        )
        .content(move |_| {
            let remove_thread = thread.clone();
            let send_thread = thread.clone();
            col()
                .gap(4)
                .p(4)
                .child(show(
                    move |r| r.len(notes) == 0,
                    move |_| status("No notes yet"),
                ))
                .child(col().max_h(240.).overflow_y(Overflow::Scroll).child(each(
                    notes,
                    move |b, id, note| {
                        let note = b.sample(note);
                        let id = *id;
                        let thread = remove_thread.clone();
                        row()
                            .gap(4)
                            .p(4)
                            .align(AlignItems::Start)
                            .child(
                                col()
                                    .grow(1.)
                                    .min_w(0)
                                    .gap(2)
                                    .child(super::code(note.label))
                                    .child(
                                        text(note.reference.note.unwrap_or_default())
                                            .text_wrap(TextWrap::Words),
                                    ),
                            )
                            .child(
                                icon_button(ActionGlyph::Close.icon())
                                    .label("Remove note")
                                    .test_id(format!("panel-diff-note-remove-{id}"))
                                    .on_press(move |w| {
                                        w.mutate(panel.notes, |notes| {
                                            let Some(entries) = notes.get_mut(thread.as_ref())
                                            else {
                                                return false;
                                            };
                                            entries.retain(|note| note.id != id);
                                            !entries.is_empty()
                                                || notes.remove(thread.as_ref()).is_some()
                                        });
                                    }),
                            )
                    },
                )))
                .child(
                    button("Send to agent")
                        .sm()
                        .primary()
                        .test_id("panel-diff-notes-send")
                        .disabled(bind(move |r| r.len(notes) == 0 || r.get(sending)))
                        .on_press(move |w| send_notes(w, app, panel, send_thread.clone(), open)),
                )
        })
        .build(b)
}

fn send_notes(
    w: &mut WriteCx<'_>,
    app: App,
    panel: PanelState,
    thread: Arc<str>,
    open: Signal<bool>,
) {
    let pending = w.with(panel.notes, |notes| {
        notes.get(thread.as_ref()).cloned().unwrap_or_default()
    });
    if pending.is_empty()
        || w.with(panel.sending_notes, |threads| {
            threads.contains(thread.as_ref())
        })
    {
        return;
    }
    w.update(panel.sending_notes, |threads| {
        threads.insert(thread.to_string());
    });
    w.set(open, false);
    let runtime = app.runtime(w);
    let ids = pending
        .iter()
        .map(|note| note.id)
        .collect::<std::collections::BTreeSet<_>>();
    let message = UserMessage {
        parts: pending
            .into_iter()
            .map(|note| MessagePart::ViewRef(note.reference))
            .collect(),
        active_view: None,
        sender_device: runtime.device_id(),
    };
    w.spawn_in(app.scope, "Send diff notes", move |task| async move {
        let result = runtime
            .queue(&thread, InboxItem::SubmitMessage(message))
            .await;
        task.write(move |w| {
            w.update(panel.sending_notes, |threads| {
                threads.remove(thread.as_ref());
            });
            match result {
                Ok(()) => {
                    w.mutate(panel.notes, |notes| {
                        let Some(entries) = notes.get_mut(thread.as_ref()) else {
                            return false;
                        };
                        entries.retain(|note| !ids.contains(&note.id));
                        if entries.is_empty() {
                            notes.remove(thread.as_ref());
                        }
                        true
                    });
                }
                Err(error) => app.report(w, error),
            }
        });
    });
}

fn diff_actions(
    b: &mut BuildCx<'_>,
    app: App,
    panel: PanelState,
    thread: Arc<str>,
    diff: Arc<WorkspaceDiff>,
    selected: ReadSignal<usize>,
    query: Resource<Arc<WorkspaceDiff>>,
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
                    button("Revert")
                        .sm()
                        .ghost()
                        .test_id("panel-diff-revert")
                        .disabled(bind(running.clone()))
                        .on_press(move |w| w.set(revert_confirmation, true)),
                )
                .child(
                    button("Commit")
                        .sm()
                        .secondary()
                        .test_id("panel-diff-commit")
                        .disabled(bind(running))
                        .on_press(move |w| {
                            w.set(message, String::new());
                            w.set(commit_editor, true);
                        }),
                ),
        )
        .child(
            dialog(DialogState::new(b, revert_confirmation))
                .test_id("panel-revert-dialog")
                .title("Revert changes?")
                .content(move |b| {
                    let path = revert_path.files[b.sample(selected)].path.clone();
                    let thread = revert_thread.clone();
                    col()
                        .gap(8)
                        .child(text(format!("Discard the uncommitted changes in {path}?")))
                        .child(
                            button("Revert file")
                                .sm()
                                .destructive()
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
                }),
        )
        .child(
            dialog(DialogState::new(b, commit_editor))
                .test_id("panel-commit-dialog")
                .title("Commit uncommitted changes")
                .content(move |_| {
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
                            button("Commit")
                                .sm()
                                .primary()
                                .test_id("panel-diff-commit-confirm")
                                .disabled(bind(move |r| {
                                    r.with(message, |message| message.trim().is_empty())
                                }))
                                .on_press(submit),
                        )
                }),
        )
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
    request: Resource<Arc<WorkspaceDiff>>,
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

    #[test]
    fn diff_layout_switch_projects_the_top_row_by_line_coordinates() {
        let lines = [
            diff_line(None, None, DiffLineKind::Header, "@@"),
            diff_line(Some(9), None, DiffLineKind::Removed, "old"),
            diff_line(None, Some(12), DiffLineKind::Added, "new"),
        ];
        let unified = diff_rows(&lines, DiffLayout::Unified);
        let split = diff_rows(&lines, DiffLayout::Split);
        let before = ExtentPosition {
            anchor: Some(AnchorState::Row {
                key: DiffSlotKey::Line(unified[2].0.clone()),
                offset: 7.0,
            }),
            offset: Vec2::new(12.0, 53.0),
        };
        let after = project_position(before, &split);
        assert!(
            after.anchor
                == Some(AnchorState::Row {
                    key: DiffSlotKey::Line(split[1].0.clone()),
                    offset: 7.0
                })
        );
        assert_eq!(after.offset, Vec2::new(12.0, 53.0));
    }

    #[test]
    fn diff_snapshot_borrows_client_chunks_across_unicode_and_empty_lines() {
        let diff = Arc::new(WorkspaceDiff {
            files: vec![DiffFile {
                path: "source.rs".into(),
                lines: vec![
                    diff_line(Some(1), None, DiffLineKind::Removed, "月🌙"),
                    diff_line(None, Some(1), DiffLineKind::Added, ""),
                    diff_line(Some(2), Some(2), DiffLineKind::Context, "next"),
                ],
                ..DiffFile::default()
            }],
            ..WorkspaceDiff::default()
        });
        let text = DiffText::new(diff.clone(), 0);
        let chunks = external_text_chunks(&text, 3..text.len_bytes())
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(chunks, ["🌙", "\n", "\n", "next", "\n"]);
        assert_eq!(text.line(0).as_ptr(), diff.files[0].lines[0].text.as_ptr());
        assert_eq!(text.line(1), "");
        assert_eq!(text.line(2).as_ptr(), diff.files[0].lines[2].text.as_ptr());
        assert_ne!(text.revision(), DiffText::new(diff, 0).revision());
    }
}
