//! Workspace file tree and virtualized syntax-highlighted file reader.

use std::{ops::Range, sync::Arc};

use octara::{prelude::*, view::Rich};
use octara_icons as icons;
use octara_kit::{button, icon_button, text_field};
use octoii_core::view::{ViewAnchor, ViewKind};
use octoii_ui_core::{
    App,
    design::{
        code::{SOURCE_PREVIEW_BYTES, source_language, source_lines},
        controls::frameless_input,
        popups::{ContextMenuAction, attach_context_menu},
        tokens::SUB_TOOLBAR_HEIGHT,
    },
    theme::ThemeSettings,
};

use super::{
    CODE_ROW_HEIGHT, ScrollBookmark, ViewOwner, code, code_rows, committed_generation, excerpt,
    file_id, loaded, prefix, query, quiet, source_code, source_line_action, source_row_text,
    source_viewport, status, toolbar, viewport,
};
use super::{
    source::{MAX_LINE_PREVIEW_BYTES, next_revision, row_height, text_chunk},
    tree::{TreeNavigation, TreeStyle, file_tree, project_files, tree_rail, workbench_wide},
};
use crate::panel::{PanelState, TabKey};

pub(super) fn files(b: &mut BuildCx<'_>, app: App, thread: &str) -> El {
    let panel = PanelState::from_context(b);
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
    let wide = workbench_wide(b, app);
    let navigation = TreeNavigation::new(b);
    let rail = b.signal(true);
    let filter = b.signal(String::new());
    let filtering = b.signal(false);
    let controls = FileTreeControls {
        wide,
        rail,
        tree,
        filter,
        filtering,
    };
    let back_thread = thread.clone();
    let select_thread = thread.clone();
    let selection = b.binding(
        move |r| panel.file(r, &read_thread),
        move |w, path| match path {
            Some(path) => {
                panel.set_file(w, &select_thread, path);
                w.set(navigation.jump, false);
            }
            None => {
                panel.clear_file(w, &select_thread);
                if !w.get(wide) {
                    w.set(navigation.jump, true);
                }
            }
        },
    );
    let file_tree = move || {
        loaded(tree, "Loading workspace files…", move |_, paths| {
            let paths = paths.clone();
            col().grow(1.).min_h(0).min_w(0).child(keyed(
                move |r| r.get(filter),
                move |b, query| {
                    let filtered = filter_paths(&paths, query);
                    workspace_tree(b, &filtered, navigation, selection)
                },
            ))
        })
    };
    let body = row()
        .grow(1.)
        .basis(0)
        .min_h(0)
        .min_w(0)
        .child(show(
            move |r| r.get(wide) && r.get(rail) && !r.get(navigation.jump),
            move |_| tree_rail().child(file_tree()),
        ))
        .child(keyed(
            move |r| r.get(selection).unwrap_or_default(),
            move |b, path| {
                if path.is_empty() {
                    return col()
                        .grow(1.)
                        .min_h(0)
                        .min_w(0)
                        .child(files_bar(controls, None, None, None))
                        .child(keyed(
                            move |r| r.get(wide) && r.get(rail) && !r.get(navigation.jump),
                            move |_, &rail_visible| {
                                if rail_visible {
                                    status("Select a file to preview.").into_view()
                                } else {
                                    file_tree()
                                }
                            },
                        ));
                }
                let owner = ViewOwner::new(app, panel, &file_thread, TabKey::Files, file_id(path));
                file_with_controls(b, owner, path.clone(), ViewAnchor::Whole, Some(controls))
            },
        ));
    col()
        .test_id("panel-files")
        .size(rel(1.0))
        .min_h(0)
        .min_w(0)
        .on_command("workbench.jump-to-file", move |w| {
            w.set(navigation.jump, true)
        })
        .on_key(move |w, event| {
            if event.key == Key::Char('/') && event.modifiers.is_empty() {
                w.set(filtering, true);
                w.focus("panel-files-filter");
                return true;
            }
            if event.key == Key::Char('[')
                && (event.modifiers == Modifiers::META || event.modifiers == Modifiers::CTRL)
            {
                let had_file = w.read(|r| panel.file(r, &back_thread).is_some());
                if had_file {
                    panel.clear_file(w, &back_thread);
                    if !w.get(wide) {
                        w.set(navigation.jump, true);
                    }
                    return true;
                }
            }
            false
        })
        .child(body)
        .child(navigation.drawer(b, "panel-files-jump-drawer", move |_| file_tree()))
}

fn filter_paths(paths: &[String], query: &str) -> Vec<String> {
    let needle = query.trim().to_ascii_lowercase();
    if needle.is_empty() {
        return paths.to_vec();
    }
    paths
        .iter()
        .filter(|path| path.to_ascii_lowercase().contains(&needle))
        .cloned()
        .collect()
}

fn files_bar(
    controls: FileTreeControls,
    path: Option<String>,
    selection: Option<Binding<Option<String>>>,
    trailing: Option<El>,
) -> El {
    let filtering = controls.filtering;
    let filter = controls.filter;
    row()
        .test_id("panel-files-bar")
        .min_h(SUB_TOOLBAR_HEIGHT)
        .h(SUB_TOOLBAR_HEIGHT)
        .min_w(0)
        .shrink(0.)
        .align(AlignItems::Center)
        .gap_1()
        .px_4()
        .child(controls.buttons(selection))
        .child(
            button("Files")
                .sm()
                .ghost()
                .on_press(move |w| {
                    if let Some(sel) = selection {
                        w.set(sel, None);
                    }
                })
                .build()
                .test_id("panel-files-root")
                .px_1()
                .min_h(22.0)
                .h(22.0)
                .text_family(FontFamilyToken::Mono)
                .text_xs()
                .text_color(ColorToken::TextMuted),
        )
        .children(path.map(|path| {
            row()
                .min_w(0)
                .grow(1.)
                .align(AlignItems::Center)
                .gap_1()
                .child(
                    text("/")
                        .text_family(FontFamilyToken::Mono)
                        .text_xs()
                        .text_color(ColorToken::TextMuted)
                        .a11y_hidden(),
                )
                .child(
                    text(path)
                        .text_family(FontFamilyToken::Mono)
                        .text_xs()
                        .text_color(ColorToken::Text)
                        .min_w(0)
                        .grow(1.)
                        .max_lines(1)
                        .text_overflow(TextOverflow::Ellipsis),
                )
        }))
        .child(show(
            move |r| r.get(filtering) || r.with(filter, |q| !q.is_empty()),
            move |_| {
                frameless_input(
                    text_field(filter.into())
                        .test_id("panel-files-filter")
                        .label("Filter files")
                        .placeholder("Filter…")
                        .text_family(FontFamilyToken::Mono)
                        .text_xs()
                        .w(120.0)
                        .h(22.0)
                        .configure_editor(move |editor| {
                            editor.on_key(move |w, event| {
                                if event.key == Key::Escape && event.modifiers.is_empty() {
                                    w.set(filter, String::new());
                                    w.set(filtering, false);
                                    return true;
                                }
                                false
                            })
                        })
                        .build(),
                )
            },
        ))
        .child(
            icon_button(icons::SEARCH)
                .label("Filter files")
                .size(22)
                .test_id("panel-files-filter-toggle")
                .on_press(move |w| {
                    let next = !w.get(filtering);
                    w.set(filtering, next);
                    if next {
                        w.focus("panel-files-filter");
                    } else {
                        w.set(filter, String::new());
                    }
                }),
        )
        .children(trailing)
}

#[derive(Clone, Copy)]
struct FileTreeControls {
    wide: Memo<bool>,
    rail: Signal<bool>,
    tree: Resource<Arc<Vec<String>>>,
    filter: Signal<String>,
    filtering: Signal<bool>,
}

impl FileTreeControls {
    fn buttons(self, selection: Option<Binding<Option<String>>>) -> El {
        let Self {
            wide, rail, tree, ..
        } = self;
        row()
            .align(AlignItems::Center)
            .shrink(0.)
            .child(keyed(
                move |r| {
                    if r.get(wide) {
                        "wide"
                    } else if selection.is_some() {
                        "back"
                    } else {
                        "none"
                    }
                },
                move |_, mode| match *mode {
                    "wide" => icon_button(icons::FOLDER)
                        .label("Toggle file tree")
                        .test_id("panel-files-tree-toggle")
                        .on_press(move |w| w.update(rail, |open| *open = !*open))
                        .build(),
                    "back" => icon_button(icons::CHEVRON_LEFT)
                        .label("Back to files")
                        .test_id("panel-files-back")
                        .on_press(move |w| {
                            if let Some(sel) = selection {
                                w.set(sel, None);
                            }
                        })
                        .build(),
                    _ => el(),
                },
            ))
            .child(
                icon_button(icons::REFRESH_CW)
                    .label("Refresh files")
                    .test_id("panel-files-refresh")
                    .on_press(move |w| tree.refresh(w)),
            )
    }
}

fn workspace_tree(
    b: &mut BuildCx<'_>,
    paths: &[String],
    nav: TreeNavigation,
    selection: Binding<Option<String>>,
) -> El {
    if paths.is_empty() {
        return status("The workspace has no files to display.");
    }
    file_tree(
        b,
        nav,
        &project_files(paths.iter().map(|path| (path.as_str(), ()))),
        selection,
        TreeStyle {
            id: "panel-file-tree",
            path_id: "panel-file-tree-",
            label: "Workspace file tree",
        },
        |_| None,
    )
}

pub(super) fn file(b: &mut BuildCx<'_>, owner: ViewOwner, path: String, initial: ViewAnchor) -> El {
    file_with_controls(b, owner, path, initial, None)
}

fn file_with_controls(
    b: &mut BuildCx<'_>,
    owner: ViewOwner,
    path: String,
    initial: ViewAnchor,
    controls: Option<FileTreeControls>,
) -> El {
    let bytes = file_query(b, owner.app, &owner.thread, &path);
    let scroll = ScrollBookmark::new(b);
    let selection_owner = owner.clone();
    let range = b.memo(move |r| {
        let max = r.with(bytes.read_only(), |state| {
            ready_file(state).map_or(0, |text| text.len(ExtentAxis::Row) as u64)
        });
        let anchor = selection_owner
            .panel
            .anchor(r, &selection_owner.thread, &selection_owner.key);
        match anchor.as_ref().unwrap_or(&initial) {
            &ViewAnchor::Lines { start, end } if (1..=max).contains(&start) => {
                Some((start, end.min(max).max(start)))
            }
            _ => None,
        }
    });
    let reference = owner.clone();
    let reference_path = path.clone();
    let ctx_thread = owner.thread.clone();
    let clear_thread = owner.thread.clone();
    let ctx_panel = owner.panel;
    let ctx_clear = b.binding(
        move |r| ctx_panel.file(r, &ctx_thread),
        move |w, _| ctx_panel.clear_file(w, &clear_thread),
    );
    let ctx_ref = owner.clone();
    let ctx_ref_path = path.clone();
    let top_bar = match controls {
        Some(controls) => files_bar(
            controls,
            Some(path.clone()),
            Some(ctx_clear),
            Some(
                row()
                    .align(AlignItems::Center)
                    .gap(4)
                    .child(
                        quiet(bind(move |r| match r.get(range) {
                            Some((line, end)) if line == end => format!("Line {line}"),
                            Some((start, end)) => format!("Lines {start}–{end}"),
                            None => "Select a line".into(),
                        }))
                        .text_family(FontFamilyToken::Mono)
                        .test_id("panel-file-selection"),
                    )
                    .child(
                        icon_button(icons::PAPERCLIP)
                            .label("Add reference")
                            .test_id("panel-file-reference")
                            .disabled(bind(move |r| r.get(range).is_none()))
                            .on_press(move |w| {
                                let Some((start, end)) = w.get(range) else {
                                    return;
                                };
                                let snippet = w.with(bytes.read_only(), |state| {
                                    let text = ready_file(state)?;
                                    let ranks = (start - 1) as usize..end as usize;
                                    Some(excerpt(ranks.map(|rank| text.line(rank)), 12 * 1024))
                                });
                                if let Some(snippet) = snippet {
                                    ctx_ref.stage_text(
                                        w,
                                        ViewKind::File,
                                        ViewAnchor::Lines { start, end },
                                        &format!("{ctx_ref_path}:{start}–{end}\n{snippet}"),
                                        None,
                                    );
                                }
                            }),
                    )
                    .child(
                        icon_button(icons::REFRESH_CW)
                            .label("Reload file")
                            .test_id("panel-file-refresh")
                            .on_press(move |w| bytes.refresh(w)),
                    ),
            ),
        ),
        None => toolbar()
            .child(
                text(path.clone())
                    .text_family(FontFamilyToken::Mono)
                    .text_size(FontSizeToken::Xs)
                    .min_w(0)
                    .grow(1.)
                    .text_overflow(TextOverflow::Ellipsis),
            )
            .child(
                quiet(bind(move |r| match r.get(range) {
                    Some((line, end)) if line == end => format!("Line {line}"),
                    Some((start, end)) => format!("Lines {start}–{end}"),
                    None => "Select a line".into(),
                }))
                .text_family(FontFamilyToken::Mono)
                .test_id("panel-file-selection"),
            )
            .child(
                icon_button(icons::PAPERCLIP)
                    .label("Add reference")
                    .test_id("panel-file-reference")
                    .disabled(bind(move |r| r.get(range).is_none()))
                    .on_press(move |w| {
                        let Some((start, end)) = w.get(range) else {
                            return;
                        };
                        let snippet = w.with(bytes.read_only(), |state| {
                            let text = ready_file(state)?;
                            let ranks = (start - 1) as usize..end as usize;
                            Some(excerpt(ranks.map(|rank| text.line(rank)), 12 * 1024))
                        });
                        if let Some(snippet) = snippet {
                            reference.stage_text(
                                w,
                                ViewKind::File,
                                ViewAnchor::Lines { start, end },
                                &format!("{reference_path}:{start}–{end}\n{snippet}"),
                                None,
                            );
                        }
                    }),
            )
            .child(
                icon_button(icons::REFRESH_CW)
                    .label("Reload file")
                    .test_id("panel-file-refresh")
                    .on_press(move |w| bytes.refresh(w)),
            ),
    };
    col()
        .test_id("panel-file")
        .grow(1.)
        .basis(0)
        .min_h(0)
        .min_w(0)
        .child(top_bar)
        .child(loaded(
            bytes,
            "Loading file…",
            move |b, value| match value.as_ref() {
                FileContents::Text(text) => {
                    file_lines(b, owner.clone(), &path, text.clone(), range, scroll)
                }
                FileContents::Status(message) => status(message),
            },
        ))
}

fn ready_file(state: &ResourceState<Arc<FileContents>>) -> Option<&FileText> {
    let ResourceState::Ready(file) = state else {
        return None;
    };
    match file.as_ref() {
        FileContents::Text(text) => Some(text),
        FileContents::Status(_) => None,
    }
}

fn file_query(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    path: &str,
) -> Resource<Arc<FileContents>> {
    let thread = Arc::<str>::from(thread);
    let read_thread = thread.clone();
    let path = Arc::<str>::from(path);
    query(
        b,
        app,
        move |r| committed_generation(r, app, &read_thread),
        move |runtime, _| {
            let thread = thread.clone();
            let path = path.clone();
            async move {
                runtime
                    .workspace_file(&thread, &path)
                    .await
                    .map(FileContents::from_bytes)
            }
        },
    )
}

enum FileContents {
    Text(Arc<FileText>),
    Status(String),
}

impl FileContents {
    fn from_bytes(bytes: Vec<u8>) -> Self {
        let size = bytes.len();
        match String::from_utf8(bytes) {
            Ok(text) if text.is_empty() => Self::Status("Empty file".into()),
            Ok(text) if !text.contains('\0') => Self::Text(Arc::new(FileText::new(text))),
            _ => Self::Status(format!("Binary file · {size} bytes")),
        }
    }
}

struct FileText {
    revision: u64,
    text: String,
    line_starts: Vec<usize>,
}

impl FileText {
    fn new(text: String) -> Self {
        let line_starts = (!text.is_empty())
            .then_some(0)
            .into_iter()
            .chain(
                text.match_indices('\n')
                    .map(|(newline, _)| newline + 1)
                    .take_while(|start| *start < text.len()),
            )
            .collect();
        Self {
            revision: next_revision(),
            text,
            line_starts,
        }
    }

    fn line(&self, rank: usize) -> &str {
        let raw = self.snippet(rank..rank + 1);
        raw.strip_suffix('\n')
            .map_or(raw, |line| line.strip_suffix('\r').unwrap_or(line))
    }

    fn preview_line(&self, rank: usize) -> &str {
        prefix(self.line(rank), MAX_LINE_PREVIEW_BYTES)
    }

    fn has_shortened_lines(&self, mut rows: Range<usize>) -> bool {
        rows.any(|rank| self.line(rank).len() > MAX_LINE_PREVIEW_BYTES)
    }

    fn snippet(&self, rows: Range<usize>) -> &str {
        let end = self
            .line_starts
            .get(rows.end)
            .copied()
            .unwrap_or(self.text.len());
        text_chunk(self, self.line_starts[rows.start]..end)
    }
}

impl ExternalTextSource for FileText {
    fn revision(&self) -> u64 {
        self.revision
    }

    fn len_bytes(&self) -> usize {
        self.text.len()
    }

    fn chunk_at(&self, byte: usize) -> Option<(usize, &str)> {
        (byte < self.text.len()).then_some((0, self.text.as_str()))
    }
}

impl ExternalExtentSource for FileText {
    fn revision(&self) -> u64 {
        self.revision
    }

    fn len(&self, axis: ExtentAxis) -> usize {
        match axis {
            ExtentAxis::Row => self.line_starts.len(),
            ExtentAxis::Column => 0,
        }
    }

    fn offset(&self, axis: ExtentAxis, boundary: usize) -> f64 {
        match axis {
            ExtentAxis::Row => boundary as f64 * f64::from(CODE_ROW_HEIGHT),
            ExtentAxis::Column => 0.0,
        }
    }
}

pub(super) fn file_inline(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    path: &str,
    anchor: ViewAnchor,
) -> El {
    let bytes = file_query(b, app, thread, path);
    let theme = app.appearance.theme;
    let path = path.to_owned();
    let scroll = ScrollBookmark::new(b);
    col()
        .min_w(0)
        .test_id("inline-file")
        .child(
            quiet(path.as_str())
                .px(8)
                .text_overflow(TextOverflow::Ellipsis),
        )
        .child(loaded(bytes, "Loading file…", move |b, value| {
            let text = match value.as_ref() {
                FileContents::Text(text) => text.clone(),
                FileContents::Status(message) => return status(message),
            };
            let (first, last) = match anchor {
                ViewAnchor::Lines { start, end } => {
                    (start.saturating_sub(3).max(1), end.saturating_add(3))
                }
                _ => (1, 80),
            };
            let count = text.len(ExtentAxis::Row) as u64;
            if first > last || matches!(anchor, ViewAnchor::Lines { start, .. } if start > count) {
                return status("The requested line is outside the file.");
            }
            let top = text.offset(ExtentAxis::Row, (first - 1) as usize);
            let bottom = text.offset(ExtentAxis::Row, last.min(count) as usize);
            let window = external_extent_range(&*text, ExtentAxis::Row, top..bottom);
            let snippet = text.snippet(window.clone());
            let shortened = text.has_shortened_lines(window.clone());
            let painted = (!shortened && snippet.len() <= SOURCE_PREVIEW_BYTES)
                .then(|| Arc::new(source_lines(snippet, source_language(&path))));
            let height = (bottom - top).min(336.) as f32;
            let highlighted = anchor.clone();
            let rows = b.list_from(
                window
                    .enumerate()
                    .map(|(offset, rank)| (rank as u64 + 1, offset)),
            );
            col()
                .min_w(0)
                .children(shortened.then(|| status("Long lines are shortened in this preview.")))
                .child(file_source(
                    theme,
                    text,
                    rows,
                    painted,
                    scroll,
                    move || col().test_id("inline-file-content").h(height).min_w(0),
                    move |visual, line| {
                        let visual = visual.px(8).test_id(format!("inline-file-line-{line}"));
                        match highlighted {
                            ViewAnchor::Lines { start, end } if (start..=end).contains(&line) => {
                                visual.bg(ColorToken::SurfaceSelected)
                            }
                            _ => visual,
                        }
                    },
                ))
        }))
}

#[ui]
fn numbered_line(theme: Store<ThemeSettings>, line: u64, label: impl IntoText) -> El {
    row()
        .gap(8)
        .align(AlignItems::Center)
        .child(
            code(line.to_string())
                .w(36)
                .tabular_nums(true)
                .shrink(0.)
                .text_color(ColorToken::TextMuted)
                .text_align(TextAlign::End)
                .select_none()
                .a11y_hidden(),
        )
        .child(source_code(label, theme).shrink(0.))
}

fn file_source(
    theme: Store<ThemeSettings>,
    text: Arc<FileText>,
    rows: StateList<u64, usize>,
    painted: Option<Arc<Vec<Rich>>>,
    scroll: ScrollBookmark<u64>,
    body: impl Fn() -> El + 'static,
    decorate: impl Fn(El, u64) -> El + Clone + 'static,
) -> View {
    keyed(
        move |r| r.get(theme.code_font_size()),
        move |b, _| {
            let cache = scroll.cache(b, ());
            let painted = painted.clone();
            let render = text.clone();
            let extents = text.clone();
            let copy = text.clone();
            let decorate = decorate.clone();
            source_viewport(body().contain_strict()).child(virtual_each_with_copy(
                rows,
                code_rows(cache)
                    .row_label(u64::to_string)
                    .measure_height(move |&line, _, _| row_height(&*extents, (line - 1) as usize)),
                move |b, &line, offset| {
                    let label = painted.as_ref().map_or_else(
                        || render.preview_line((line - 1) as usize).into(),
                        |painted| painted[b.sample(offset)].clone(),
                    );
                    decorate(numbered_line(theme, line, label), line)
                        .min_w(rel(1.0))
                        .min_h(CODE_ROW_HEIGHT)
                },
                move |&line, _| source_row_text(copy.preview_line((line - 1) as usize)),
            ))
        },
    )
}

fn file_lines(
    b: &mut BuildCx<'_>,
    owner: ViewOwner,
    path: &str,
    text: Arc<FileText>,
    range: Memo<Option<(u64, u64)>>,
    scroll: ScrollBookmark<u64>,
) -> El {
    let max = text.len(ExtentAxis::Row) as u64;
    let theme = owner.app.appearance.theme;
    let shortened = text.has_shortened_lines(0..max as usize);
    let painted = (!shortened && text.text.len() <= SOURCE_PREVIEW_BYTES)
        .then(|| Arc::new(source_lines(&text.text, source_language(path))));
    let rows = b.list_from((0..max as usize).map(|rank| (rank as u64 + 1, rank)));
    let scroll_id = "panel-file-content";
    let restoring = scroll.position(b, &()).is_some();
    b.watch(
        move |r| r.get(range).map(|(start, _)| start),
        move |w, start, previous| {
            if let Some(start) =
                start.filter(|start| previous.is_some() || (!restoring && *start > 1))
            {
                w.reveal_row(scroll_id, start);
            }
        },
    );
    let quote_owner = owner.clone();
    let quote_path = path.to_owned();
    let quote_text = text.clone();
    let body = col()
        .grow(1.)
        .min_h(0)
        .min_w(0)
        .children(shortened.then(|| status("Long lines are shortened in this preview.")))
        .child(file_source(
            theme,
            text,
            rows,
            painted,
            scroll,
            move || viewport().test_id(scroll_id),
            move |visual, line| {
                let owner = owner.clone();
                source_line_action(visual)
                    .px_4()
                    .py_0()
                    .justify(JustifyContent::Start)
                    .test_id(format!("panel-file-line-{line}"))
                    .style_with(move |r, style| {
                        if r.get(range)
                            .is_some_and(|(start, end)| (start..=end).contains(&line))
                        {
                            style.bg(ColorToken::SurfaceSelected)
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
        ));
    attach_context_menu(
        b,
        "panel-file-context",
        "File excerpt actions",
        body,
        move |w, _| {
            let selection = w.get(range);
            let quote_owner = quote_owner.clone();
            let quote_path = quote_path.clone();
            let quote_text = quote_text.clone();
            vec![
                ContextMenuAction::new("quote", "Quote in composer", move |w| {
                    let (start, end) = selection.unwrap_or((1, max.min(20)));
                    let ranks = (start.saturating_sub(1)) as usize..end.min(max) as usize;
                    let snippet = excerpt(ranks.map(|rank| quote_text.line(rank)), 12 * 1024);
                    quote_owner.stage_text(
                        w,
                        ViewKind::File,
                        ViewAnchor::Lines { start, end },
                        &format!("{quote_path}:{start}–{end}\n{snippet}"),
                        None,
                    );
                })
                .test_id("panel-file-quote"),
            ]
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexed_file_borrows_unicode_lines_and_preserves_preview_boundaries() {
        let source = "月 🌙\r\n\nlet item = 1;\n最後\r";
        let snapshot = FileText::new(source.into());
        let rows = external_extent_range(&snapshot, ExtentAxis::Row, 23.0..69.0);
        assert_eq!(rows, 1..3);
        assert_eq!(snapshot.snippet(rows), "\nlet item = 1;\n");
        assert!(
            (0..snapshot.len(ExtentAxis::Row))
                .map(|rank| snapshot.line(rank))
                .eq(source.lines())
        );
        assert_eq!(snapshot.line(0).as_ptr(), snapshot.text.as_ptr());
        assert_eq!(
            snapshot.line(3).as_ptr(),
            snapshot.text[snapshot.line_starts[3]..].as_ptr()
        );
    }
}
