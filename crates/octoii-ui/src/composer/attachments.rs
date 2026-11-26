use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    ButtonVariant, FileDrop, Size, button, file_dropzone, icon_button, popover, removable_chip,
};
use octoii_core::view::CardRef;
use octoii_runtime::workspace::ATTACHMENT_LIMIT;

use crate::{App, bridge::SharedThread, design::keyed_by, shell::DraftFile, theme::WELL};

use super::Target;

impl Target {
    fn attach(&self, w: &mut WriteCx<'_>, app: App, file: DraftFile) {
        match self {
            Self::New if !w.get(app.composer.new_thread.sending) => {
                w.update(app.composer.new_thread.files, |files| files.push(file))
            }
            Self::New => {}
            Self::Thread(thread) => match file {
                DraftFile::Path(path) => app.attach(w, thread, path),
                DraftFile::Picked(file) => {
                    app.attach_picked(w, thread, std::sync::Arc::unwrap_or_clone(file))
                }
            },
        }
    }
}

pub(super) fn queued_strip(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    projection: ReadSignal<SharedThread>,
) -> El {
    let thread = thread.to_owned();
    b.watch(
        move |r| {
            r.with(projection, |projection| {
                projection
                    .0
                    .as_ref()?
                    .events
                    .last_key_value()
                    .map(|(seq, _)| *seq)
            })
        },
        {
            let thread = thread.clone();
            move |w, _, _| app.reconcile_queue(w, &thread)
        },
    );
    let messages = b.memo(move |r| {
        r.with(app.composer.queued, |queued| {
            let queued = queued.get(&thread).filter(|queued| !queued.is_empty())?;
            let preview = queued
                .iter()
                .take(3)
                .map(|message| message.summary())
                .collect::<Vec<_>>();
            Some((queued.len(), preview))
        })
    });
    el().child(keyed_by(
        "queued-messages",
        move |r| r.get(messages),
        move |_, messages| {
            let Some((count, preview)) = messages else {
                return el();
            };
            col()
                .test_id("composer-queued")
                .px(12.0)
                .py(6.0)
                .gap(3.0)
                .rounded(RadiusToken::Md)
                .bg(move |r: &mut ReadCx<'_>| app.color(r, WELL))
                .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::TextMuted))
                .text_size(12.0)
                .child(
                    row()
                        .gap(6.0)
                        .align(AlignItems::Center)
                        .child(icon(icons::CLOCK.into()).size(13.0).a11y_hidden())
                        .child(text(format!("Queued · {count}"))),
                )
                .children(preview.iter().map(|message| {
                    text(message)
                        .pl(19.0)
                        .max_lines(1)
                        .text_overflow(TextOverflow::Ellipsis)
                }))
        },
    ))
}

pub(super) fn draft_chips(b: &mut BuildCx<'_>, app: App, thread: &str) -> El {
    let refs_thread = thread.to_owned();
    let files_thread = thread.to_owned();
    let refs = b.memo(move |r| {
        r.with(app.composer.references, |refs| {
            refs.get(&refs_thread).cloned().unwrap_or_default()
        })
    });
    let files = b.memo(move |r| {
        r.with(app.composer.attachments, |files| {
            files
                .get(&files_thread)
                .into_iter()
                .flatten()
                .map(|file| (file.name.clone(), file.content.clone()))
                .collect::<Vec<_>>()
        })
    });
    let refs_thread = thread.to_owned();
    let files_thread = thread.to_owned();
    el().child(keyed_by(
        "draft-attachments",
        move |r| (r.get(refs), r.get(files)),
        move |_, (refs, files)| {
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
                    let thread = refs_thread.clone();
                    let reference = reference.clone();
                    removable_chip(&label, |remove| {
                        remove
                            .test_id(format!("composer-remove-view-ref-{index}"))
                            .on_press(move |w| {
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
                }))
                .children(files.iter().enumerate().map(|(index, (name, content))| {
                    let thread = files_thread.clone();
                    let content = content.clone();
                    removable_chip(name, |remove| {
                        remove
                            .test_id(format!("composer-remove-file-{index}"))
                            .on_press(move |w| {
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
        move |_, files| {
            if files.is_empty() {
                return el();
            }
            row()
                .gap(4.0)
                .wrap(FlexWrap::Wrap)
                .children(files.iter().enumerate().map(|(index, name)| {
                    removable_chip(name, |remove| {
                        remove.on_press(move |w| {
                            if !w.get(app.composer.new_thread.sending) {
                                w.update(app.composer.new_thread.files, |files| {
                                    if index < files.len() {
                                        files.remove(index);
                                    }
                                });
                            }
                        })
                    })
                    .max_w(rel(1.0))
                }))
        },
    ))
}

pub(super) fn attach_button(b: &mut BuildCx<'_>, app: App, target: Target) -> El {
    let open = b.signal(false);
    popover(
        "composer-attach",
        open.into(),
        Placement::ABOVE.fit(true),
        icon_button(icons::PAPERCLIP, "Attach files")
            .size(28.0)
            .shrink(0.0)
            .text_color(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::TextMuted)),
        move |_| {
            let target = target.clone();
            file_dropzone(
                "composer-dropzone",
                "Choose or drop files",
                "*/*",
                ATTACHMENT_LIMIT,
                move |w, drop| {
                    match drop {
                        FileDrop::Dropped(files) => attach_dropped(w, app, &target, &files),
                        FileDrop::Picked(file) => {
                            target.attach(w, app, DraftFile::Picked(file.into()))
                        }
                        FileDrop::Error(error) => {
                            app.report(w, format!("Could not attach file: {error:?}"))
                        }
                    }
                    w.set(open, false);
                },
            )
            .w(178.0)
        },
    )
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

#[derive(Clone, PartialEq)]
struct MentionChoice {
    id: String,
    title: String,
    insertion: String,
}

pub(super) fn mention_suggestions(b: &mut BuildCx<'_>, app: App, thread: &str) -> El {
    let thread = thread.to_owned();
    let files = b.signal(None::<Vec<String>>);
    let scope = b.scope();
    let fetch_thread = thread.clone();
    let query = b.memo(move |r| {
        r.with(app.composer.text, |draft| {
            mention(draft).map(|(_, query)| query.to_lowercase())
        })
    });
    b.watch(
        move |r| r.with(query, Option::is_some) && app.data.workspace(r, &fetch_thread).is_some(),
        {
            let thread = thread.clone();
            move |w, active: &bool, _| {
                if !*active || w.read(|r| r.with(files, Option::is_some)) {
                    return;
                }
                let runtime = app.runtime(w);
                let thread = thread.clone();
                w.spawn_in(scope, "Load file mentions", move |task| async move {
                    let Ok(paths) = runtime.workspace_files(&thread).await else {
                        return;
                    };
                    task.write(move |w| w.set(files, Some(paths)));
                });
            }
        },
    );
    let thread_suggestions = b.memo(move |r| {
        let Some(query) = r.get(query) else {
            return Vec::new();
        };
        r.with(app.data.catalog, |catalog| {
            catalog
                .threads
                .values()
                .filter(|candidate| {
                    candidate.id != thread
                        && !candidate.archived
                        && candidate.title.to_lowercase().contains(&query)
                })
                .take(3)
                .map(|thread| MentionChoice {
                    id: format!("thread-{}", thread.id),
                    title: thread.title.clone(),
                    insertion: CardRef::Thread(thread.id.clone()).to_string(),
                })
                .collect::<Vec<_>>()
        })
    });
    let file_suggestions = b.memo(move |r| {
        let Some(query) = r.get(query) else {
            return Vec::new();
        };
        r.with(files, |files| {
            files
                .iter()
                .flatten()
                .filter(|path| path.to_lowercase().contains(&query))
                .take(3)
                .map(|path| MentionChoice {
                    id: format!("file-{path}"),
                    title: path.clone(),
                    insertion: if path.chars().any(char::is_whitespace) {
                        format!("@{path:?}")
                    } else {
                        format!("@{path}")
                    },
                })
                .collect::<Vec<_>>()
        })
    });
    el().child(keyed_by(
        "mentions",
        move |r| (r.get(thread_suggestions), r.get(file_suggestions)),
        move |_, (threads, files)| {
            if threads.is_empty() && files.is_empty() {
                return el();
            }
            row()
                .test_id("composer-mentions")
                .label("Mentions")
                .wrap(FlexWrap::Wrap)
                .gap(3.0)
                .children(threads.iter().chain(files).map(|choice| {
                    let insertion = choice.insertion.clone();
                    button(&choice.title, Size::Sm, ButtonVariant::Ghost)
                        .test_id(format!("composer-mention-{}", choice.id))
                        .max_w(rel(1.0))
                        .max_lines(1)
                        .text_overflow(TextOverflow::Ellipsis)
                        .on_press(move |w| {
                            w.update(app.composer.text, |draft| {
                                if let Some((start, _)) = mention(draft) {
                                    draft.replace_range(start.., &format!("{insertion} "));
                                }
                            });
                            w.focus("composer");
                        })
                }))
        },
    ))
}

fn mention(draft: &str) -> Option<(usize, &str)> {
    let start = draft.rfind('@')?;
    let token = &draft[start + 1..];
    if draft[..start]
        .chars()
        .next_back()
        .is_some_and(|previous| !previous.is_whitespace())
        || token.chars().any(char::is_whitespace)
    {
        return None;
    }
    Some((start, token))
}
