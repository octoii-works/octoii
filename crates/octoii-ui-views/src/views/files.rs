//! Workspace file tree and virtualized syntax-highlighted file reader.

use std::{collections::BTreeSet, ops::Range, sync::Arc};

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{button, icon_button, separator, tree_view};
use octoii_core::view::{ViewAnchor, ViewKind};
use octoii_ui_core::{
    App,
    design::code::{SOURCE_PREVIEW_BYTES, source_language, source_lines},
};

use super::{
    CODE_ROW_HEIGHT, ScrollBookmark, ViewOwner, basename, code, code_rows, committed_generation,
    excerpt, file_id, loaded, query, quiet, source_code, source_line_action, source_row_text,
    source_slice, source_viewport, status, toolbar, viewport,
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
    let expanded = b.signal(true);
    let tree_scroll = ScrollBookmark::new(b);
    col()
        .test_id("panel-files")
        .size(rel(1.0))
        .min_h(0)
        .min_w(0)
        .child(
            toolbar()
                .child(
                    icon_button(icons::FOLDER)
                        .label("Toggle file tree")
                        .test_id("panel-files-tree-toggle")
                        .on_press(move |w| w.update(expanded, |open| *open = !*open)),
                )
                .child(text("Workspace files").text_size(FontSizeToken::Sm))
                .child(spacer())
                .child(
                    icon_button(icons::REFRESH_CW)
                        .label("Refresh files")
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
                        move |b, paths| file_tree(b, panel, &thread, paths, tree_scroll),
                    ))
                    .child(separator())
            },
        ))
        .child(keyed(
            move |r| panel.file(r, &read_thread).unwrap_or_default(),
            move |b, path| {
                if path.is_empty() {
                    return status("Select a file from the workspace tree.");
                }
                let owner = ViewOwner::new(app, panel, &file_thread, TabKey::Files, file_id(path));
                file(b, owner, path.clone(), ViewAnchor::Whole)
            },
        ))
}

fn file_tree(
    b: &mut BuildCx<'_>,
    panel: PanelState,
    thread: &str,
    paths: &[String],
    scroll: ScrollBookmark<String>,
) -> El {
    use octara_headless::{SelectionModel, TreeViewState, data::tree_view::TreeItem};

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
    let paths: BTreeSet<_> = paths.iter().map(String::as_str).collect();
    let files = paths
        .into_iter()
        .filter(|path| !directories.contains(*path));
    let branches = directories
        .iter()
        .map(String::as_str)
        .chain(files)
        .map(|path| {
            let mut item = TreeItem::new(basename(path));
            item.parent = path.rsplit_once('/').map(|(parent, _)| parent.to_owned());
            (path.to_owned(), item)
        });
    let items = b.list_from(branches);
    let thread = Arc::<str>::from(thread);
    let read_thread = thread.clone();
    let write_thread = thread.clone();
    let expanded = b.signal(roots);
    let write_directories = directories.clone();
    let selected = b.binding(
        move |r| panel.file(r, &read_thread),
        move |w, path: Option<String>| {
            let Some(path) = path else { return };
            if !write_directories.contains(&path) {
                panel.set_file(w, &write_thread, path);
            }
        },
    );
    let tree = TreeViewState::new(
        b,
        items,
        Binding::from(expanded),
        SelectionModel::Single(selected),
    );
    let cache = scroll.cache(b, ());
    tree_view(tree)
        .test_id("panel-file-tree")
        .label("Workspace file tree")
        .grow(1.0)
        .basis(0)
        .p(4)
        .min_h(120)
        .max_h(170)
        .virtualized(
            VirtualOptions {
                estimated_row_height: 24.0,
                ..VirtualOptions::default()
            }
            .extent_cache(cache),
        )
        .style_row(|style| style.w(rel(1.0)).px(6).py(0).min_h(24))
        .row(move |b, path, row_details| {
            let is_branch = directories.contains(path);
            let Some(details) = b.read(|r| r.try_get(row_details)) else {
                return el();
            };
            let label = details.item.label;
            let row_path = path.clone();
            let active = path.clone();
            let thread = thread.clone();
            let content = row()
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
                )
                .test_id(format!("panel-file-tree-{path}"))
                .style_with(move |r, style| {
                    if panel.file(r, &thread).as_ref() == Some(&active) {
                        style.bg(ColorToken::SurfaceSelected)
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
        })
        .build(b)
        .contain_content()
        .scroll_policy(ScrollPolicy {
            axes: ScrollAxes::Y,
            anchor: ScrollAnchorPolicy::MaintainFirstVisible,
            ..ScrollPolicy::default()
        })
}

pub(super) fn file(b: &mut BuildCx<'_>, owner: ViewOwner, path: String, initial: ViewAnchor) -> El {
    let app = owner.app;
    let bytes = file_query(b, app, &owner.thread, &path);
    let scroll = ScrollBookmark::new(b);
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
                    icon_button(icons::REFRESH_CW)
                        .label("Reload file")
                        .test_id("panel-file-refresh")
                        .on_press(move |w| bytes.refresh(w)),
                ),
        )
        .child(separator())
        .child(loaded(
            bytes,
            "Loading file…",
            move |b, value| match value.as_ref() {
                FileContents::Text(text) => file_lines(
                    b,
                    owner.clone(),
                    path.clone(),
                    text.clone(),
                    &initial,
                    scroll,
                ),
                FileContents::Status(message) => status(message),
            },
        ))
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
        Self { text, line_starts }
    }

    fn line(&self, rank: usize) -> &str {
        let raw = self.snippet(rank..rank + 1);
        raw.strip_suffix('\n')
            .map_or(raw, |line| line.strip_suffix('\r').unwrap_or(line))
    }

    fn snippet(&self, rows: Range<usize>) -> &str {
        let end = self
            .line_starts
            .get(rows.end)
            .copied()
            .unwrap_or(self.text.len());
        source_slice(&self.text, self.line_starts[rows.start]..end)
    }
}

impl ExternalExtentSource for FileText {
    fn revision(&self) -> u64 {
        self.text.as_str().revision()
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
            let painted = (snippet.len() <= SOURCE_PREVIEW_BYTES)
                .then(|| Arc::new(source_lines(snippet, source_language(&path))));
            let rows = b.list_from(window.map(|rank| (rank as u64 + 1, rank)));
            let height = (bottom - top).min(336.) as f32;
            let highlighted = anchor.clone();
            col().min_w(0).child(keyed(
                move |r| r.get(app.appearance.theme.code_font_size()),
                move |b, _| {
                    let cache = scroll.cache(b, ());
                    let highlighted = highlighted.clone();
                    let painted = painted.clone();
                    let render = text.clone();
                    let copy = text.clone();
                    source_viewport(col().test_id("inline-file-content").h(height).min_w(0)).child(
                        virtual_each_with_copy(
                            rows,
                            code_rows(cache).row_label(u64::to_string),
                            move |b, line, value| {
                                let line = *line;
                                let rank = b.sample(value);
                                let label = painted.as_ref().map_or_else(
                                    || render.line(rank).into(),
                                    |painted| painted[(line - first) as usize].clone(),
                                );
                                let visual = numbered_line(app, line, label)
                                    .min_w(rel(1.0))
                                    .min_h(CODE_ROW_HEIGHT)
                                    .px(8)
                                    .test_id(format!("inline-file-line-{line}"));
                                match highlighted {
                                    ViewAnchor::Lines { start, end }
                                        if (start..=end).contains(&line) =>
                                    {
                                        visual.bg(ColorToken::SurfaceSelected)
                                    }
                                    _ => visual,
                                }
                            },
                            move |_, rank| source_row_text(copy.line(*rank)),
                        ),
                    )
                },
            ))
        }))
}

fn numbered_line(app: App, line: u64, label: impl IntoText) -> El {
    row()
        .gap(8)
        .align(AlignItems::Center)
        .child(
            code(line.to_string())
                .w(36)
                .shrink(0.)
                .text_color(ColorToken::TextMuted)
                .text_align(TextAlign::End)
                .select_none()
                .a11y_hidden(),
        )
        .child(source_code(label, app).shrink(0.))
}

fn file_lines(
    b: &mut BuildCx<'_>,
    owner: ViewOwner,
    path: String,
    text: Arc<FileText>,
    initial: &ViewAnchor,
    scroll: ScrollBookmark<u64>,
) -> El {
    let max = text.len(ExtentAxis::Row) as u64;
    let app = owner.app;
    let painted = (text.text.len() <= SOURCE_PREVIEW_BYTES)
        .then(|| Arc::new(source_lines(&text.text, source_language(&path))));
    let initial = initial.clone();
    let selection_owner = owner.clone();
    let range = b.memo(move |r| {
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
    let row_owner = owner.clone();
    let content = b.list_from((1..=max).map(|line| (line, ())));
    let evidence = text.clone();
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
                    button("Add reference")
                        .sm()
                        .ghost()
                        .test_id("panel-file-reference")
                        .disabled(bind(move |r| r.get(range).is_none()))
                        .on_press(move |w| {
                            let Some((start, end)) = w.get(range) else {
                                return;
                            };
                            let from = (start - 1) as usize;
                            let to = end as usize;
                            let excerpt =
                                excerpt((from..to).map(|rank| evidence.line(rank)), 12 * 1024);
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
        .child(keyed(
            move |r| r.get(app.appearance.theme.code_font_size()),
            move |b, _| {
                let cache = scroll.cache(b, ());
                let row_owner = row_owner.clone();
                let painted = painted.clone();
                let render = text.clone();
                let copy = text.clone();
                source_viewport(viewport())
                    .test_id(scroll_id)
                    .child(virtual_each_with_copy(
                        content,
                        code_rows(cache).row_label(u64::to_string),
                        move |_, line, _| {
                            let line = *line;
                            let owner = row_owner.clone();
                            let rank = (line - 1) as usize;
                            let label = painted.as_ref().map_or_else(
                                || render.line(rank).into(),
                                |painted| painted[rank].clone(),
                            );
                            source_line_action(numbered_line(app, line, label))
                                .min_w(rel(1.0))
                                .min_h(CODE_ROW_HEIGHT)
                                .py(0)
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
                        move |line, _| source_row_text(copy.line((*line - 1) as usize)),
                    ))
            },
        ))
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
