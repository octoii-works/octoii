//! Workspace file tree and virtualized syntax-highlighted file reader.

use std::{collections::BTreeSet, sync::Arc};

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    ButtonVariant as Variant, Size as ControlSize, button, icon_button, parts::button_part,
    separator,
};
use octoii_core::view::{ViewAnchor, ViewKind};

use super::{
    ViewOwner, basename, code, committed_generation, excerpt, file_id, loaded, query, quiet,
    selectable_row, source_code, status, toolbar, viewport,
};
use crate::{
    App,
    panel::TabKey,
    syntax::{self, Language},
};

pub(super) fn files(b: &mut BuildCx<'_>, app: App, thread: &str) -> El {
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
            move |r| app.layout.panel.file(r, &read_thread).unwrap_or_default(),
            move |b, path| {
                if path.is_empty() {
                    return status("Select a file from the workspace tree.");
                }
                let owner = ViewOwner::new(app, &file_thread, TabKey::Files, file_id(path));
                file(b, owner, path.clone(), ViewAnchor::Whole)
            },
        ))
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
        move |r| app.layout.panel.file(r, &read_thread),
        move |w, path: Option<String>| {
            let Some(path) = path else { return };
            if !write_directories.contains(&path) {
                app.layout.panel.set_file(w, &write_thread, path);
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
            let Some(details) = b.read(|r| r.try_get(row_details)) else {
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
                if app.layout.panel.file(r, &thread).as_ref() == Some(&active) {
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
        },
    ))
}

pub(super) fn file(b: &mut BuildCx<'_>, owner: ViewOwner, path: String, initial: ViewAnchor) -> El {
    let app = owner.app;
    let bytes = file_query(b, app, &owner.thread, &path);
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
        .child(loaded(
            bytes,
            "Loading file…",
            move |b, value| match file_text(value) {
                Ok(text) => file_lines(b, owner.clone(), path.clone(), text, &initial),
                Err(message) => status(message),
            },
        ))
}

fn file_query(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    path: &str,
) -> octara::runtime::task::AsyncMemo<Arc<Vec<u8>>> {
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
            async move { runtime.workspace_file(&thread, &path).await }
        },
    )
}

fn file_text(bytes: &[u8]) -> Result<&str, String> {
    match std::str::from_utf8(bytes) {
        Ok("") => Err("Empty file".into()),
        Ok(text) if !text.contains('\0') => Ok(text),
        _ => Err(format!("Binary file · {} bytes", bytes.len())),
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
    let language = Language::from_path(path);
    let path = path.to_owned();
    col()
        .min_w(0)
        .test_id("inline-file")
        .child(quiet(path).px(8).text_overflow(TextOverflow::Ellipsis))
        .child(loaded(bytes, "Loading file…", move |b, value| {
            let text = match file_text(value) {
                Ok(text) => text,
                Err(message) => return status(message),
            };
            let (first, last) = match anchor {
                ViewAnchor::Lines { start, end } => {
                    (start.saturating_sub(3).max(1), end.saturating_add(3))
                }
                _ => (1, 80),
            };
            let count = text.lines().count() as u64;
            if matches!(anchor, ViewAnchor::Lines { start, .. } if start > count) {
                return status("The requested line is outside the file.");
            }
            let last = last.min(count);
            let snippet: String = text
                .split_inclusive('\n')
                .skip((first - 1) as usize)
                .take((last - first + 1) as usize)
                .collect();
            let painted = syntax::highlight_lines(&snippet, language);
            let rows = b.list_from((first..=last).zip(painted));
            let highlighted = anchor.clone();
            col()
                .test_id("inline-file-content")
                .h(((last - first + 1) as f32 * 23.).min(336.))
                .min_w(0)
                .overflow_y(Overflow::Scroll)
                .selectable(true)
                .child(virtual_each(
                    rows,
                    VirtualOptions {
                        estimated_row_height: 23.0,
                        ..VirtualOptions::default()
                    },
                    move |_, line, value| {
                        let line = *line;
                        let visual = numbered_line(
                            app,
                            line,
                            bind(move |r| r.try_get(value).unwrap_or_default()),
                        )
                        .min_h(23)
                        .px(8)
                        .test_id(format!("inline-file-line-{line}"));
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

fn numbered_line(app: App, line: u64, label: impl IntoText) -> El {
    row()
        .min_w(0)
        .gap(8)
        .align(AlignItems::Center)
        .overflow_x(Overflow::Hidden)
        .child(
            code(line.to_string())
                .w(36)
                .text_color(ColorToken::TextMuted)
                .text_align(TextAlign::End)
                .a11y_hidden(),
        )
        .child(source_code(label, app).min_w(0).grow(1.))
}

fn file_lines(
    b: &mut BuildCx<'_>,
    owner: ViewOwner,
    path: String,
    text: &str,
    initial: &ViewAnchor,
) -> El {
    let max = text.lines().count() as u64;
    let app = owner.app;
    let language = Language::from_path(&path);
    let painted = b.signal(syntax::highlight_lines(text, language));
    let initial = initial.clone();
    let selection_owner = owner.clone();
    let range = b.memo(move |r| {
        let anchor = app
            .layout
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
                            let excerpt = w.with(painted, |lines| {
                                excerpt(lines[from..to].iter().map(|line| line.as_str()), 12 * 1024)
                            });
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
                    numbered_line(
                        app,
                        line,
                        bind(move |r| r.with(painted, |lines| lines[(line - 1) as usize].clone())),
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
        )))
}
