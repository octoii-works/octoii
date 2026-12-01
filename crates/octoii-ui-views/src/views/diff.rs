//! Changes view with Unified and Split layouts, syntax highlighting, and workspace actions.

use std::{collections::HashMap, fmt, sync::Arc};

use octara::{model::style::Shadows, prelude::*, view::Rich};
use octara_icons as icons;
use octara_kit::{
    ButtonVariant as Variant, DialogState, PopoverState, PopupOptions, Segmented, button, dialog,
    headless::{Choice, DisclosureState},
    icon_button, popover, segmented, text_field,
};
use octoii_client::workspace::{DiffFile, DiffLine, DiffLineKind, DiffScope, WorkspaceDiff};

use octoii_ui_core::{
    App,
    design::{
        code::{SOURCE_PREVIEW_BYTES, paint_source, source_language},
        popups::picker_option,
        surface::picker_trigger,
        workbench::{HAIRLINE, telemetry},
    },
    theme::ThemeSettings,
};

use super::source::{LineExtents, MAX_LINE_PREVIEW_BYTES, next_revision, row_height, text_chunk};
use super::{
    CODE_ROW_HEIGHT, ScrollBookmark, code_rows, committed_generation, loaded, prefix,
    preview_viewport, query, selectable_row, source_code, source_row_text, source_viewport, status,
    toolbar,
    tree::{
        ChangeCount, TreeNavigation, TreeStyle, file_tree, project_files, tree_rail, workbench_wide,
    },
    viewport,
};
use crate::panel::{DiffLayout, PanelState, TabKey, open_tab};

#[derive(Clone)]
pub(super) enum DiffSource {
    Workspace,
    View(Arc<DiffTarget>),
}

pub(super) struct DiffTarget {
    pub old: Option<String>,
    pub new: Option<String>,
    pub path: Option<String>,
}

impl fmt::Display for DiffLayout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unified => "Unified",
            Self::Split => "Split",
        })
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
    let selected_label = b.signal(String::new());
    let scroll = ScrollBookmark::new(b);
    let navigation = TreeNavigation::new(b);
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
                .child(
                    text(bind(move |r| {
                        if r.get(has_files) {
                            r.get(selected_label)
                        } else {
                            String::new()
                        }
                    }))
                    .test_id("panel-diff-selected-file")
                    .text_family(FontFamilyToken::Mono)
                    .text_size(FontSizeToken::Xs)
                    .grow(1.)
                    .min_w(0)
                    .text_overflow(TextOverflow::Ellipsis),
                )
                .child(show(
                    move |r| r.get(wide),
                    move |b| layout_selector(b, panel),
                ))
                .child(
                    icon_button(icons::REFRESH_CW)
                        .label("Refresh changes")
                        .test_id("panel-diff-refresh")
                        .on_press(move |w| queried.refresh(w)),
                ),
        )
        .child(loaded(queried, "Loading changes…", move |b, diff| {
            diff_body(
                b,
                app,
                &thread,
                &source,
                DiffControls {
                    layout,
                    selection,
                    selected_label,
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
    scroll: ScrollBookmark<DiffRowKey, String>,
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

fn layout_selector(b: &mut BuildCx<'_>, panel: PanelState) -> Segmented<DiffLayout> {
    let value = b.binding(
        move |r| Some(r.get(panel.diff_layout)),
        move |w, layout| {
            if let Some(layout) = layout {
                w.set(panel.diff_layout, layout);
            }
        },
    );
    let choices = b.list_from(
        [DiffLayout::Unified, DiffLayout::Split]
            .map(|layout| (layout, Choice::new(layout.to_string()))),
    );
    segmented(value, choices)
        .id("panel-diff-layout")
        .sm()
        .configure(|root| root.label("Diff layout"))
        .style_track(|style| style.p(0).gap(2).border(0).bg(Color::TRANSPARENT))
        .style_indicator(|style| style.bg(ColorToken::Text.alpha(0.05)).shadow(Shadows::None))
}

#[ui]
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
                .text_family(FontFamilyToken::Mono)
                .text_size(FontSizeToken::Sm)
                .min_w(0)
                .grow(1.)
                .text_overflow(TextOverflow::Ellipsis),
        )
        .child(telemetry(format!("+{}", file.added)).text_color(ColorToken::Success))
        .child(telemetry(format!("−{}", file.removed)).text_color(ColorToken::Danger))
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
            PopupOptions::default()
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

#[derive(Clone, Copy)]
struct DiffControls {
    layout: Memo<DiffLayout>,
    selection: Signal<Option<String>>,
    selected_label: Signal<String>,
    scroll: ScrollBookmark<DiffRowKey, DiffDocument>,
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
        selection,
        selected_label,
        wide,
        navigation,
        request,
        ..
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
    let files = Arc::new(files);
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
    let watch_diff = diff.clone();
    let watch_thread = thread.clone();
    b.watch(
        move |r| r.get(picked),
        move |w, index, _| {
            let file = &watch_diff.files[*index];
            w.set_if_changed(
                selected_label,
                format!("{} +{} −{}", file.path, file.added, file.removed),
            );
            if selectable {
                let current = w.read(|r| panel.change_path(r, &watch_thread));
                if current.as_ref() != Some(&file.path) {
                    panel.set_change_path(w, &watch_thread, file.path.clone());
                }
            }
        },
    );
    let tree = move |b: &mut BuildCx<'_>| {
        file_tree(
            b,
            navigation,
            &files,
            tree_selection,
            TreeStyle {
                id: "panel-diff-files",
                path_id: "panel-diff-file-",
                label: "Changed files",
            },
            |&(_, count)| Some(count),
        )
    };
    let rail = tree.clone();
    let body = row()
        .grow(1.0)
        .basis(0)
        .min_h(0)
        .min_w(0)
        .child(show(
            move |r| r.get(wide) && !r.get(navigation.jump),
            move |b| tree_rail().child(rail(b)),
        ))
        .child(keyed(
            move |r| r.get(picked),
            move |b, index| {
                diff_file(
                    b,
                    app,
                    thread.clone(),
                    selected_file.clone(),
                    *index,
                    controls,
                    scope,
                )
            },
        ));
    col()
        .grow(1.0)
        .basis(0)
        .min_h(0)
        .min_w(0)
        .child(body)
        .child(navigation.drawer(b, "panel-diff-jump-drawer", tree))
        .children(
            selectable.then(|| {
                diff_actions(b, app, panel, actions_thread, actions_diff, picked, request)
            }),
        )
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
    app: App,
    thread: Arc<str>,
    diff: Arc<WorkspaceDiff>,
    file_index: usize,
    controls: DiffControls,
    scope: &'static str,
) -> El {
    let file = &diff.files[file_index];
    if let Some(message) = preview_status(file) {
        let panel = PanelState::from_context(b);
        let path = file.path.clone();
        return col().grow(1.).child(status(message)).child(
            button("Open file").sm().ghost().on_press(move |w| {
                panel.set_file(w, &thread, path.clone());
                open_tab(w, app, panel, &thread, TabKey::Files);
            }),
        );
    }
    let DiffControls { layout, scroll, .. } = controls;
    let document = (scope, file.path.clone());
    let text = Arc::new(DiffText::new(diff, file_index));
    let theme = app.appearance.theme;
    col()
        .grow(1.)
        .basis(0)
        .min_h(0)
        .min_w(0)
        .children(
            text.has_shortened_lines()
                .then(|| status("Long lines are shortened in this preview.")),
        )
        .child(keyed(
            move |r| r.get(theme.code_font_size()),
            move |b, _| {
                let unified = ExtentCache::new(b);
                let split = ExtentCache::new(b);
                let text = text.clone();
                let document = document.clone();
                keyed(
                    move |r| r.get(layout),
                    move |b, layout| {
                        let cache = match layout {
                            DiffLayout::Unified => unified,
                            DiffLayout::Split => split,
                        };
                        let entries = Arc::new(diff_rows(text.lines(), *layout));
                        let restore = entries.clone();
                        scroll.track(b, document.clone(), cache, move |position| {
                            project_position(position, &restore)
                        });
                        diff_viewport(
                            b,
                            cache,
                            &entries,
                            text.clone(),
                            theme,
                            DiffPresentation::Panel,
                        )
                    },
                )
            },
        ))
}

fn diff_file_inline(
    app: App,
    diff: Arc<WorkspaceDiff>,
    index: usize,
    scroll: ScrollBookmark<DiffRowKey, String>,
) -> El {
    let file = &diff.files[index];
    if let Some(message) = preview_status(file) {
        return status(message);
    }
    let text = Arc::new(DiffText::new(diff, index));
    let theme = app.appearance.theme;
    col().min_w(0).child(keyed(
        move |r| r.get(theme.code_font_size()),
        move |b, _| {
            let cache = scroll.cache(b, text.diff.files[index].path.clone());
            diff_viewport(
                b,
                cache,
                &diff_rows(text.lines(), DiffLayout::Unified),
                text.clone(),
                theme,
                DiffPresentation::Inline,
            )
        },
    ))
}

enum DiffPresentation {
    Panel,
    Inline,
}

fn diff_viewport(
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
    let body = match presentation {
        DiffPresentation::Panel => viewport().test_id("panel-diff-lines").contain_content(),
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
            match presentation {
                DiffPresentation::Panel => diff_row(row, rank, &text, theme),
                DiffPresentation::Inline => diff_line(
                    theme,
                    &text.lines()[rank],
                    DiffColumn::Unified,
                    text.label(rank),
                )
                .min_w(rel(1.0))
                .test_id(format!("inline-diff-line-{rank}")),
            }
        },
        move |_, (_, row)| diff_copy(*row, &copy),
    ))
}

#[derive(Clone, Copy)]
enum DiffRow {
    Unified(usize),
    Split(Option<usize>, Option<usize>),
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum DiffRowKey {
    Hunk(Arc<str>, usize),
    Numbered { old: Option<u64>, new: Option<u64> },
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

fn diff_row(line: DiffRow, index: usize, text: &DiffText, theme: Store<ThemeSettings>) -> El {
    let visual = match line {
        DiffRow::Unified(entry) => diff_cell(Some(entry), DiffColumn::Unified, index, text, theme),
        DiffRow::Split(old, new) => diff_split_row(
            diff_cell(old, DiffColumn::Old, index, text, theme),
            diff_cell(new, DiffColumn::New, index, text, theme),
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
    text: &DiffText,
    theme: Store<ThemeSettings>,
) -> El {
    let Some(line_idx) = entry else {
        return el().min_w(0).min_h(CODE_ROW_HEIGHT);
    };
    let line = &text.lines()[line_idx];
    let body = diff_line(theme, line, column, text.label(line_idx));
    if line.kind == DiffLineKind::Header {
        return body.test_id(format!("panel-diff-hunk-{index}"));
    }
    let side = match column {
        DiffColumn::Unified => "unified",
        DiffColumn::Old => "old",
        DiffColumn::New => "new",
    };
    body.test_id(format!("panel-diff-line-{side}-{index}"))
}

fn line_marker(kind: DiffLineKind) -> (&'static str, ColorToken) {
    match kind {
        DiffLineKind::Added => ("+", ColorToken::Success),
        DiffLineKind::Removed => ("−", ColorToken::Danger),
        _ => (" ", ColorToken::Text),
    }
}

fn diff_line(
    theme: Store<ThemeSettings>,
    line: &DiffLine,
    column: DiffColumn,
    painted: Rich,
) -> El {
    if line.kind == DiffLineKind::Header {
        return source_code(painted, theme)
            .min_h(CODE_ROW_HEIGHT)
            .py(3)
            .px(10)
            .text_color(ColorToken::TextMuted);
    }
    let (sign, color) = line_marker(line.kind);
    let numbers = match column {
        DiffColumn::Unified => [Some(line.old), Some(line.new)],
        DiffColumn::Old => [Some(line.old), None],
        DiffColumn::New => [Some(line.new), None],
    };
    let numbers = numbers.into_iter().flatten().map(|number| {
        source_code(number.map(|n| n.to_string()).unwrap_or_default(), theme)
            .w(28)
            .tabular_nums(true)
            .shrink(0.)
            .text_align(TextAlign::End)
            .text_color(ColorToken::TextMuted)
            .select_none()
            .a11y_hidden()
    });
    let body = diff_line_frame().child(
        diff_gutter().children(numbers).child(
            source_code(sign, theme)
                .w(12)
                .shrink(0.)
                .select_none()
                .a11y_hidden(),
        ),
    );
    let body = match line.kind {
        DiffLineKind::Added | DiffLineKind::Removed => body.bg(color.alpha(0.16)),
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
        .child(
            toolbar()
                .border_b(0.)
                .border_t(1.)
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
                key: unified[2].0.clone(),
                offset: 7.0,
            }),
            offset: Vec2::new(12.0, 53.0),
        };
        let after = project_position(before, &split);
        assert!(
            after.anchor
                == Some(AnchorState::Row {
                    key: split[1].0.clone(),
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
