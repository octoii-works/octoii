use std::{cmp::Reverse, future::Future, sync::Arc};

use octara::{module::ModuleError, prelude::*};
use octara_icons as icons;
use octara_kit::{PopupOptions, chip, file_dropzone, icon_button, popover};
use octara_markdown::{Completion, MarkdownComposer};
use octara_picker::{PickFiles, PickedFile};
use octoii_client::{RuntimeHandle, workspace::ATTACHMENT_LIMIT};
use octoii_core::{
    catalog::ThreadStatus,
    memory::MemoryEntry,
    view::{CardRef, FILE_SCHEME, ViewKind},
};

use crate::{
    App, Section,
    bridge::thread_title_text,
    design::{
        keyed_by,
        tokens::{RADIUS_SM, SPACE_2, SPACE_3},
    },
    panel::{PanelState, TabKey, open_tab},
    prose::{reply_excerpt, view_kind_glyph},
};

use octoii_ui_core::DraftFile;
use octoii_ui_core::state::PalettePage;

use super::{Draft, Target};

impl Target {
    fn attach(&self, w: &mut WriteCx<'_>, app: App, file: DraftFile) {
        match self {
            Self::New if !w.get(app.composer.new_thread.sending) => {
                w.update(app.composer.new_thread.files, |files| files.push(file))
            }
            Self::New => {}
            Self::Thread(thread) => app.attach(w, thread, file),
        }
    }
}

pub(super) fn draft_chips(b: &mut BuildCx<'_>, app: App) -> El {
    let refs = b.memo(move |r| {
        let thread = r.get(app.layout.current);
        r.with(app.composer.references, |refs| {
            thread
                .as_ref()
                .and_then(|thread| refs.get(thread))
                .cloned()
                .unwrap_or_default()
        })
    });
    let files = b.memo(move |r| {
        let thread = r.get(app.layout.current);
        r.with(app.composer.attachments, |files| {
            thread
                .as_ref()
                .and_then(|thread| files.get(thread))
                .into_iter()
                .flatten()
                .map(|file| (file.name.clone(), file.content.clone()))
                .collect::<Vec<_>>()
        })
    });
    el().child(keyed_by(
        "draft-attachments",
        move |r| (r.get(refs), r.get(files)),
        move |b, (refs, files)| {
            if refs.is_empty() && files.is_empty() {
                return el();
            }
            row()
                .test_id("composer-attachments")
                .wrap(FlexWrap::Wrap)
                .gap(4.0)
                .children(refs.iter().enumerate().map(|(index, reference)| {
                    let label = reference
                        .note
                        .clone()
                        .unwrap_or_else(|| format!("View {}", reference.view_id));
                    let excerpt = reply_excerpt(reference).map(str::to_owned);
                    let reference = reference.clone();
                    let chip = chip(&label)
                        .remove_item(label.clone())
                        .configure_remove(move |remove| {
                            remove
                                .test_id(format!("composer-remove-view-ref-{index}"))
                                .on_press(move |w| {
                                    let Some(thread) = w.get(app.layout.current) else {
                                        return;
                                    };
                                    w.update(app.composer.references, |refs| {
                                        if let Some(refs) = refs.get_mut(&thread)
                                            && let Some(index) = refs
                                                .iter()
                                                .position(|candidate| candidate == &reference)
                                        {
                                            refs.remove(index);
                                        }
                                    });
                                })
                        })
                        .test_id(format!("composer-view-ref-{index}"))
                        .max_w(rel(1.0))
                        .build(b);
                    if let Some(excerpt) = excerpt {
                        let open = b.signal(false);
                        popover(octara_kit::PopoverState::controlled(open.into()))
                            .test_id(format!("composer-reply-quote-{index}"))
                            .popup(PopupOptions::default().placement(Placement::ABOVE.fit(true)))
                            .trigger(chip.label("Quoted reply"))
                            .content(move |_| {
                                col()
                                    .w(320.0)
                                    .max_h(180.0)
                                    .overflow_y(Overflow::Scroll)
                                    .p(SPACE_3)
                                    .child(
                                        text(&excerpt).text_wrap(TextWrap::Words).text_size(12.0),
                                    )
                            })
                            .build(b)
                    } else {
                        chip
                    }
                }))
                .children(files.iter().enumerate().map(|(index, (name, content))| {
                    let content = content.clone();
                    chip(name)
                        .remove_item(name.clone())
                        .configure_remove(move |remove| {
                            remove
                                .test_id(format!("composer-remove-file-{index}"))
                                .on_press(move |w| {
                                    let Some(thread) = w.get(app.layout.current) else {
                                        return;
                                    };
                                    w.update(app.composer.attachments, |files| {
                                        if let Some(files) = files.get_mut(&thread)
                                            && files
                                                .get(index)
                                                .is_some_and(|file| file.content == content)
                                        {
                                            files.remove(index);
                                        }
                                    });
                                })
                        })
                        .test_id(format!("composer-file-{index}"))
                        .max_w(rel(1.0))
                        .build(b)
                }))
        },
    ))
}

pub(super) fn new_file_chips(app: App) -> El {
    el().child(keyed_by(
        "new-attachments",
        move |r| {
            r.with(app.composer.new_thread.files, |files| {
                files.iter().map(DraftFile::name).collect::<Vec<_>>()
            })
        },
        move |b, files| {
            if files.is_empty() {
                return el();
            }
            row()
                .test_id("composer-attachments")
                .gap(4.0)
                .wrap(FlexWrap::Wrap)
                .children(files.iter().enumerate().map(|(index, name)| {
                    chip(name)
                        .remove_item(name.clone())
                        .configure_remove(move |remove| {
                            remove
                                .test_id(format!("composer-remove-file-{index}"))
                                .on_press(move |w| {
                                    if !w.get(app.composer.new_thread.sending) {
                                        w.mutate(app.composer.new_thread.files, |files| {
                                            if index >= files.len() {
                                                return false;
                                            }
                                            files.remove(index);
                                            true
                                        });
                                    }
                                })
                        })
                        .test_id(format!("composer-file-{index}"))
                        .max_w(rel(1.0))
                        .build(b)
                }))
        },
    ))
}

pub(super) fn attach_button(b: &mut BuildCx<'_>, app: App, draft: Draft) -> El {
    let open = b.signal(false);
    if let Draft::Selected { .. } = draft {
        b.watch(
            move |r| r.get(app.layout.current),
            move |w, _, _| {
                w.set_if_changed(open, false);
            },
        );
    }
    popover(octara_kit::PopoverState::controlled(open.into()))
        .test_id("composer-attach")
        .popup(PopupOptions::default().placement(Placement::ABOVE.fit(true)))
        .trigger(
            icon_button(icons::PAPERCLIP)
                .label("Attach files")
                .build()
                .size(26.0)
                .rounded(RADIUS_SM)
                .shrink(0.0)
                .text_color(ColorToken::TextMuted),
        )
        .content(move |_| {
            file_dropzone("Choose or drop files")
                .test_id("composer-dropzone")
                .on_files(move |w, files| {
                    if let Some(target) = draft.target(w, app) {
                        attach_dropped(w, app, &target, files);
                    }
                    w.set(open, false);
                })
                .on_choose(move |w| {
                    let Some(target) = draft.target(w, app) else {
                        return;
                    };
                    w.call_module(
                        PickFiles {
                            title: Some("Attach file".into()),
                            max_bytes: Some(ATTACHMENT_LIMIT),
                            ..PickFiles::default()
                        },
                        move |w, result| {
                            match result {
                                Ok(files) => {
                                    for file in files {
                                        target.attach(w, app, DraftFile::Picked(file.into()));
                                    }
                                }
                                Err(ModuleError::Cancelled) => {}
                                Err(error) => {
                                    app.report(w, format!("Could not attach file: {error}"))
                                }
                            }
                            w.set(open, false);
                        },
                    );
                })
                .build()
                .w(178.0)
        })
        .build(b)
}

pub(super) fn attach_dropped(
    w: &mut WriteCx<'_>,
    app: App,
    target: &Target,
    files: &[DroppedFile],
) {
    for file in files {
        match file {
            DroppedFile::Path(path) => target.attach(w, app, DraftFile::Path(path.clone())),
            DroppedFile::Name(_) => app.report(w, "Choose the file from the attachment menu"),
        }
    }
}

pub(super) fn attach_pasted(
    w: &mut WriteCx<'_>,
    app: App,
    target: &Target,
    event: &PasteEvent,
) -> bool {
    let mut consumed = false;
    for item in &event.items {
        match item {
            ClipboardItem::Image { media_type, bytes } => {
                if bytes.len() > ATTACHMENT_LIMIT {
                    let limit_mib = ATTACHMENT_LIMIT / (1024 * 1024);
                    app.report(
                        w,
                        format!("Pasted image exceeds the {limit_mib} MiB attachment limit"),
                    );
                } else if bytes.is_empty() {
                    app.report(w, "The pasted image is empty");
                } else {
                    let file = pasted_image(media_type, bytes);
                    target.attach(w, app, DraftFile::Picked(Arc::new(file)));
                }
                consumed = true;
            }
            ClipboardItem::Files(paths) => {
                for path in paths {
                    target.attach(w, app, DraftFile::Path(path.clone()));
                }
                consumed |= !paths.is_empty();
            }
            ClipboardItem::Text(_) => {}
        }
    }
    consumed
}

fn pasted_image(media_type: &str, bytes: &[u8]) -> PickedFile {
    let mut media_type = media_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if media_type == "image/jpg" {
        media_type = "image/jpeg".into();
    }
    let name = match media_type.as_str() {
        "image/png" => "pasted-image.png",
        "image/jpeg" => "pasted-image.jpg",
        "image/webp" => "pasted-image.webp",
        "image/gif" => "pasted-image.gif",
        _ => "pasted-image",
    };
    if !media_type.strip_prefix("image/").is_some_and(|subtype| {
        !subtype.is_empty()
            && subtype
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&byte))
    }) {
        media_type = "application/octet-stream".into();
    }
    PickedFile {
        path: None,
        name: name.into(),
        media_type,
        bytes: Some(bytes.to_vec()),
    }
}

const MAX_PER_SOURCE: usize = 5;

pub(super) fn completion_editor(
    b: &mut BuildCx<'_>,
    app: App,
    target: Target,
    composer: MarkdownComposer,
    editor: TextInput,
) -> TextInput {
    let thread = match target {
        Target::New => None,
        Target::Thread(thread) => Some(thread),
    };
    let trigger = b.memo(move |r| {
        r.with(composer.active_trigger(), |query| {
            query.as_ref().map(|query| query.trigger)
        })
    });

    let files = thread.as_ref().map(|thread| {
        let thread = thread.clone();
        let workspace_thread = thread.clone();
        completion_cache(
            b,
            app,
            move |r| {
                r.get(trigger) == Some('@') && app.data.workspace(r, &workspace_thread).is_some()
            },
            "Load file mentions",
            move |runtime| {
                let thread = thread.clone();
                async move {
                    let mut paths = runtime.workspace_files(&thread).await?;
                    paths.sort_unstable();
                    Ok(paths)
                }
            },
        )
    });
    let skills = completion_cache(
        b,
        app,
        move |r| r.get(trigger) == Some('/'),
        "Load skill completions",
        |runtime| async move { runtime.skills().await },
    );

    let completion_thread = thread.clone();
    let panel = PanelState::from_context(b);
    composer.editor_with_completion_row(
        b,
        editor,
        move |r, query| {
            let filter = query.query.to_lowercase();
            match query.trigger {
                '@' => reference_suggestions(r, app, thread.as_deref(), files, &filter),
                '/' => command_suggestions(r, thread.as_deref(), skills, &filter),
                _ => Vec::new(),
            }
        },
        move |w, completion| {
            if let Some(key) = completion.action_key() {
                apply_command(
                    w,
                    app,
                    panel,
                    composer,
                    completion_thread.as_deref(),
                    skills,
                    key,
                );
            }
        },
        completion_row,
    )
}

fn completion_row(_: &mut BuildCx<'_>, item: RowSignal<Completion>, _: ReadSignal<bool>) -> El {
    row()
        .min_w(0.0)
        .grow(1.0)
        .align(AlignItems::Start)
        .gap(SPACE_2)
        .child(keyed_by(
            "completion-icon",
            move |r| r.try_with(item, |item| item.icon.clone()).flatten(),
            |_, glyph| {
                glyph.as_ref().map_or_else(el, |glyph| {
                    icon(glyph.clone())
                        .size(14.0)
                        .shrink(0.0)
                        .text_color(ColorToken::TextMuted)
                })
            },
        ))
        .child(
            col()
                .min_w(0.0)
                .grow(1.0)
                .child(
                    text(move |r: &mut ReadCx<'_>| {
                        r.try_with(item, |item| item.label.clone())
                            .unwrap_or_default()
                    })
                    .max_lines(2)
                    .text_wrap(TextWrap::Words)
                    .text_size(13.0),
                )
                .child(
                    row()
                        .min_w(0.0)
                        .gap(4.0)
                        .text_color(ColorToken::TextMuted)
                        .text_size(10.5)
                        .child(
                            text(move |r: &mut ReadCx<'_>| {
                                r.try_with(item, |item| item.description.clone())
                                    .flatten()
                                    .unwrap_or_default()
                            })
                            .min_w(0.0)
                            .grow(1.0)
                            .max_lines(1)
                            .text_overflow(TextOverflow::Ellipsis),
                        )
                        .child(
                            text(move |r: &mut ReadCx<'_>| {
                                r.try_with(item, |item| item.category.clone())
                                    .flatten()
                                    .unwrap_or_default()
                            })
                            .shrink(0.0),
                        ),
                ),
        )
}

enum CompletionCache<T> {
    Unloaded,
    Loading,
    Ready(Vec<T>),
}

impl<T> CompletionCache<T> {
    fn entries(&self) -> &[T] {
        match self {
            Self::Ready(entries) => entries,
            _ => &[],
        }
    }
}

fn completion_cache<T, Fut>(
    b: &mut BuildCx<'_>,
    app: App,
    requested: impl FnMut(&mut ReadCx<'_>) -> bool + 'static,
    label: &'static str,
    load: impl Fn(RuntimeHandle) -> Fut + 'static,
) -> Signal<CompletionCache<T>>
where
    T: 'static,
    Fut: Future<Output = octoii_client::Result<Vec<T>>> + 'static,
{
    let cache = b.signal(CompletionCache::Unloaded);
    b.watch(requested, move |w, active, _| {
        if !active || !w.with(cache, |cache| matches!(cache, CompletionCache::Unloaded)) {
            return;
        }
        w.set(cache, CompletionCache::Loading);
        let fetch = load(app.runtime(w));
        w.spawn(label, move |task| async move {
            let result = fetch.await;
            task.write(move |w| match result {
                Ok(entries) => w.set(cache, CompletionCache::Ready(entries)),
                Err(error) => {
                    w.set(cache, CompletionCache::Unloaded);
                    app.report(w, error);
                }
            });
        });
    });
    cache
}

fn reference_suggestions(
    r: &mut ReadCx<'_>,
    app: App,
    thread: Option<&str>,
    files: Option<Signal<CompletionCache<String>>>,
    filter: &str,
) -> Vec<Completion> {
    let mut suggestions = r.with(app.data.catalog, |catalog| {
        let mut threads = catalog
            .threads
            .values()
            .filter(|entry| !entry.archived && Some(entry.id.as_str()) != thread)
            .map(|entry| (entry, thread_title_text(Some(entry))))
            .filter(|(_, title)| title.to_lowercase().contains(filter))
            .collect::<Vec<_>>();
        threads.sort_unstable_by_key(|(entry, _)| (Reverse(entry.updated_hlc), &entry.id));
        threads
            .into_iter()
            .take(MAX_PER_SOURCE)
            .map(|(entry, title)| {
                let description = entry
                    .workspace_id
                    .as_ref()
                    .and_then(|id| catalog.workspaces.get(id))
                    .map(|workspace| workspace.name.as_str())
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or(match entry.status {
                        ThreadStatus::Idle => "Idle",
                        ThreadStatus::Running => "Working",
                        ThreadStatus::WaitingApproval => "Needs you",
                        ThreadStatus::Dormant => "Dormant",
                    });
                mention_completion(title, CardRef::Thread(entry.id.clone()).url())
                    .icon(icons::MESSAGE_SQUARE)
                    .description(description.replace(char::is_control, " "))
                    .category("Threads")
            })
            .collect::<Vec<_>>()
    });
    if let Some(projection) = thread.and_then(|thread| app.data.thread(r, thread)) {
        suggestions.extend(
            projection
                .views
                .values()
                .filter(|view| view.title.to_lowercase().contains(filter))
                .take(MAX_PER_SOURCE)
                .map(|view| {
                    let kind = view.kind();
                    let description = match kind {
                        ViewKind::Surface => "Surface",
                        ViewKind::File => "File",
                        ViewKind::Diff => "Diff",
                        ViewKind::Artifact => "Artifact",
                        ViewKind::Browser => "Browser",
                        ViewKind::Terminal => "Terminal",
                    };
                    mention_completion(&view.title, CardRef::InlineView(view.id.clone()).url())
                        .icon(view_kind_glyph(kind))
                        .description(description)
                        .category("Views")
                }),
        );
    }
    if let Some(files) = files {
        r.with(files, |files| {
            suggestions.extend(
                files
                    .entries()
                    .iter()
                    .filter(|path| path.to_lowercase().contains(filter))
                    .filter_map(|path| file_completion(path))
                    .take(MAX_PER_SOURCE),
            );
        });
    }
    suggestions
}

fn mention_completion(label: &str, destination: String) -> Completion {
    Completion::new(
        format!("@{}", label.replace(char::is_control, " ")),
        destination,
    )
}

fn file_completion(path: &str) -> Option<Completion> {
    if path.contains([':', '\\']) || path.chars().any(char::is_control) {
        return None;
    }
    let path_uri = path
        .replace('%', "%25")
        .replace('#', "%23")
        .replace('?', "%3F");
    let directory = path
        .rsplit_once('/')
        .map_or("Workspace root", |(parent, _)| parent);
    Some(
        mention_completion(path, format!("{FILE_SCHEME}{path_uri}"))
            .icon(icons::FILE_CODE)
            .description(directory)
            .category("Files"),
    )
}

fn command_suggestions(
    r: &mut ReadCx<'_>,
    thread: Option<&str>,
    skills: Signal<CompletionCache<MemoryEntry>>,
    filter: &str,
) -> Vec<Completion> {
    let thread_commands = thread.into_iter().flat_map(|_| {
        [
            ("changes", icons::FILE_DIFF, "Review workspace changes"),
            ("files", icons::FOLDER_OPEN, "Browse workspace files"),
            ("compact", icons::LAYERS, "Compact the conversation context"),
        ]
    });
    let mut suggestions = thread_commands
        .chain([
            ("new", icons::SQUARE_PEN, "Start a new thread"),
            ("settings", icons::SETTINGS, "Open settings"),
            ("clear", icons::ERASER, "Clear message text"),
            ("model", icons::CPU, "Switch model"),
            ("mode", icons::SHIELD, "Switch approval mode"),
        ])
        .filter(|(name, _, _)| name.contains(filter))
        .map(|(name, glyph, description)| {
            Completion::action(format!("/{name}"), name)
                .icon(glyph)
                .description(description)
                .category("Commands")
        })
        .collect::<Vec<_>>();
    r.with(skills, |skills| {
        suggestions.extend(
            skills
                .entries()
                .iter()
                .filter(|skill| skill.title.to_lowercase().contains(filter))
                .take(MAX_PER_SOURCE)
                .map(|skill| {
                    let title = skill.title.trim().replace(char::is_control, " ");
                    Completion::action(format!("/{title}"), format!("skill/{}", skill.id))
                        .icon(icons::SPARKLES)
                        .description("Skill")
                        .category("Skills")
                }),
        );
    });
    suggestions
}

fn apply_command(
    w: &mut WriteCx<'_>,
    app: App,
    panel: PanelState,
    composer: MarkdownComposer,
    thread: Option<&str>,
    skills: Signal<CompletionCache<MemoryEntry>>,
    key: &str,
) {
    match key {
        "changes" | "files" => {
            if let Some(thread) = thread {
                let tab = if key == "changes" {
                    TabKey::Changes
                } else {
                    TabKey::Files
                };
                open_tab(w, app, panel, thread, tab);
            }
        }
        "new" => w.request_command_after_commit("octoii.new"),
        "settings" => app.navigate(w, Section::Settings),
        "model" | "mode" => {
            let page = if key == "model" {
                PalettePage::Models
            } else {
                PalettePage::Modes
            };
            w.set(app.layout.palette_page, page);
            w.set(app.layout.commands_open, true);
        }
        "compact" => {
            if let Some(thread) = thread {
                app.compact(w, thread);
            }
        }
        "clear" => composer.set_markdown(w, String::new()),
        key => {
            let Some(id) = key.strip_prefix("skill/") else {
                return;
            };
            let instructions = w.with(skills, |skills| {
                skills
                    .entries()
                    .iter()
                    .find(|skill| skill.id == id)
                    .map(|skill| skill.body.clone())
            });
            if let Some(instructions) = instructions {
                let draft = w.get(composer.markdown());
                let draft = draft.trim_end();
                let draft = if draft.is_empty() {
                    instructions
                } else {
                    format!("{draft}\n\n{instructions}")
                };
                composer.set_markdown(w, draft);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasted_image_preserves_bytes_and_uses_a_filename_for_its_format() {
        for (offered, media_type, name) in [
            ("image/png", "image/png", "pasted-image.png"),
            (
                " IMAGE/JPG; charset=binary",
                "image/jpeg",
                "pasted-image.jpg",
            ),
            ("image/webp", "image/webp", "pasted-image.webp"),
            ("image/gif", "image/gif", "pasted-image.gif"),
            ("image/avif", "image/avif", "pasted-image"),
            (
                "image/../../file",
                "application/octet-stream",
                "pasted-image",
            ),
        ] {
            let image = pasted_image(offered, &[1, 2, 3]);
            assert_eq!(image.media_type, media_type);
            assert_eq!(image.name, name);
            assert_eq!(image.bytes.as_deref(), Some(&[1, 2, 3][..]));
        }
    }

    #[test]
    fn file_completion_keeps_parent_metadata_separate_from_the_link() {
        let completion = file_completion("src/nested/a#b?.rs").unwrap();
        assert_eq!(&*completion.label, "@src/nested/a#b?.rs");
        assert_eq!(completion.description.as_deref(), Some("src/nested"));
        assert_eq!(completion.category.as_deref(), Some("Files"));
        assert_eq!(completion.icon.as_ref().unwrap().name(), "file-code");
        assert_eq!(
            completion.destination(),
            Some("octoii-file://src/nested/a%23b%3F.rs"),
        );
        assert_eq!(
            file_completion("Cargo.toml")
                .unwrap()
                .description
                .as_deref(),
            Some("Workspace root"),
        );
        assert!(file_completion("src/line\nbreak.rs").is_none());
    }
}
