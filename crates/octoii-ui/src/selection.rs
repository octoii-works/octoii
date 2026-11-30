//! Cite the text selected within a single assistant reply.

use std::sync::Arc;

use octara::{
    App as OctaraApp, AppError,
    model::input::{ContextMenuItem, CopyFormat},
    prelude::*,
};
use octara_icons as icons;
use octara_kit::{
    button,
    headless::{Choice, MenuState},
    theme::parts::popup_surface,
};
use octoii_core::stream::AssistantItemId;

use crate::{App, design::controls::nav_row, thread::TRANSCRIPT};

const QUOTE_LIMIT: usize = 8 * 1024;

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct ReplySource {
    pub thread: Arc<str>,
    pub item: ReplyItem,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReplyItem {
    Event(u64),
    Assistant(AssistantItemId),
}

impl ReplySource {
    fn sequence(&self, r: &mut ReadCx<'_>, app: App) -> Option<u64> {
        match self.item {
            ReplyItem::Event(seq) => Some(seq),
            ReplyItem::Assistant(item) => {
                app.data.thread(r, &self.thread)?.assistant_sequence(item)
            }
        }
    }
}

#[derive(Clone, PartialEq)]
struct Quote {
    source: ReplySource,
    position: Point,
    snippet: String,
}

#[derive(Clone, Copy)]
pub(crate) struct Selection(Signal<Option<Quote>>);

impl Selection {
    pub(crate) fn bind(b: &mut BuildCx<'_>) -> Self {
        let selection = Self(b.signal(None));
        b.provide(selection);
        selection
    }

    pub(crate) fn clear(self, w: &mut WriteCx<'_>) {
        w.set_if_changed(self.0, None);
    }

    pub(crate) fn clear_on_scroll(
        self,
        b: &mut BuildCx<'_>,
        thread: &str,
        scroll: Signal<ScrollState>,
    ) {
        let thread = thread.to_owned();
        b.watch(
            move |r| {
                r.with(self.0, |quote| {
                    quote
                        .as_ref()
                        .is_some_and(|quote| quote.source.thread.as_ref() == thread)
                })
                .then(|| r.get(scroll).offset)
            },
            move |w, position, previous| {
                if position.is_some() && previous.is_some_and(Option::is_some) {
                    self.clear(w);
                }
            },
        );
    }

    pub(crate) fn toolbar(self, app: App) -> View {
        let quote = self.0;
        show(
            move |r| {
                r.with(quote, |quote| {
                    quote.as_ref().map(|quote| quote.source.thread.clone())
                })
                .is_some_and(|thread| {
                    r.with(app.layout.current, |id| id.as_deref() == Some(&thread))
                })
            },
            move |_| {
                button("Quote reply")
                    .sm()
                    .secondary()
                    .leading(icon(icons::QUOTE.into()).size(12.0).a11y_hidden())
                    .text_size(11.5)
                    .build()
                    .test_id("quote-assistant-selection")
                    .position(Position::Absolute)
                    .style_with(move |r, style| {
                        r.with(quote, |quote| match quote {
                            Some(quote) => style.left(quote.position.x).top(quote.position.y),
                            None => style,
                        })
                    })
                    .rounded(Radius::Full)
                    .select_none()
                    .preserve_focus_on_press()
                    .on_press(move |w| {
                        if let Some(quote) = w.get(quote) {
                            let seq = w.read(|r| quote.source.sequence(r, app));
                            let reference = crate::prose::reply_reference(seq, quote.snippet);
                            app.stage_ref(w, &quote.source.thread, reference);
                            self.clear(w);
                            w.request_command_after_commit("octoii.focus");
                        }
                    })
            },
        )
    }
}

pub(crate) fn copy_menu(b: &mut BuildCx<'_>, transcript: El) -> El {
    const PLAIN: &str = "transcript-copy-plain";
    const MARKDOWN: &str = "transcript-copy-markdown";
    let menu = b.signal(None::<(AnchorTarget, Vec<(&str, &str, String)>)>);
    transcript
        .on_context_menu(move |w, event| {
            let choices: Vec<_> = event
                .items
                .iter()
                .filter_map(|item| match item {
                    ContextMenuItem::Copy {
                        format: CopyFormat::Plain,
                        text,
                    } => Some((PLAIN, "Copy", text.clone())),
                    ContextMenuItem::Copy {
                        format: CopyFormat::Markdown,
                        text,
                    } => Some((MARKDOWN, "Copy as Markdown", text.clone())),
                    _ => None,
                })
                .collect();
            if choices.is_empty() {
                return false;
            }
            let anchor = event
                .position
                .map_or(AnchorTarget::Rect(event.rect), AnchorTarget::Point);
            w.set(menu, Some((anchor, choices)));
            true
        })
        .overlay_target(
            Placement::BELOW.fit(true),
            move |r: &mut ReadCx<'_>| r.with(menu, |menu| menu.as_ref().map(|(anchor, _)| *anchor)),
            move |r| r.with(menu, Option::is_some),
            move |b| {
                let choices = b.sample(menu).map_or_else(Vec::new, |(_, choices)| choices);
                let rows = b.list_from(
                    choices
                        .iter()
                        .map(|(id, label, _)| (*id, Choice::new(*label))),
                );
                let open = b.binding(
                    move |r| r.with(menu, Option::is_some),
                    move |w, open| {
                        if !open {
                            w.set_if_changed(menu, None);
                        }
                    },
                );
                let state = MenuState::new(b, open, rows);
                b.provide_close(move |w| state.set_open(w, false));
                state.items(
                    popup_surface(col())
                        .test_id("transcript-copy-menu")
                        .label("Copy selection")
                        .min_w(144.0)
                        .p(4.0)
                        .children(choices.into_iter().map(|(id, label, selection)| {
                            state.item(
                                nav_row(text(label)).test_id(id).on_press(move |w| {
                                    w.request_service(
                                        ServiceRequest::WriteClipboard {
                                            items: vec![ClipboardItem::Text(selection.clone())],
                                        },
                                        |_, _| {},
                                    );
                                }),
                                &id,
                            )
                        })),
                )
            },
        )
}

/// Refreshes the quote action after the host has dispatched a document selection.
pub fn sync_reply_selection(app: &mut OctaraApp, window_id: WindowId) -> Result<(), AppError> {
    let runtime = app.runtime();
    let Some(window) = runtime.window(window_id) else {
        return Ok(());
    };
    let tree = window.tree();
    let [root] = tree.test_ids("octoii") else {
        return Ok(());
    };
    let Some((_, selection)) = window.node_context::<Selection>(runtime.world(), *root) else {
        return Ok(());
    };
    let quote = (|| {
        let [region] = tree.test_ids(TRANSCRIPT) else {
            return None;
        };
        let document = tree.doc_selection(*region)?;
        let ranges = tree.selected_text_ranges(*region, document)?;
        let mut origins = ranges.into_iter().filter(|(_, range)| !range.is_empty());
        let (_, source) = window.node_context::<ReplySource>(runtime.world(), origins.next()?.0)?;
        if origins.any(|(node, _)| {
            window
                .node_context::<ReplySource>(runtime.world(), node)
                .is_none_or(|(_, owner)| owner != source)
        }) {
            return None;
        }
        let rect = window.selection_rect(*region)?;
        let viewport = window.window_geometry().size;
        let x = (rect.right() - 100.0).clamp(8.0, (viewport.width - 118.0).max(8.0));
        let y = if rect.y > 36.0 {
            rect.y - 31.0
        } else {
            rect.bottom() + 4.0
        };
        let mut snippet = tree.selected_text(*region)?;
        if snippet.trim().is_empty() {
            return None;
        }
        snippet.truncate(snippet.floor_char_boundary(QUOTE_LIMIT));
        Some(Quote {
            source,
            position: Point::new(x, y.min((viewport.height - 34.0).max(8.0))),
            snippet,
        })
    })();
    app.update_window(window_id, |w| {
        w.set_if_changed(selection.0, quote);
    })
}

/// Reports host focus for the window-local unread state.
pub fn set_window_active(
    app: &mut OctaraApp,
    window_id: WindowId,
    active: bool,
) -> Result<(), AppError> {
    let runtime = app.runtime();
    let Some(window) = runtime.window(window_id) else {
        return Ok(());
    };
    let [root] = window.tree().test_ids("octoii") else {
        return Ok(());
    };
    let Some((_, state)) = window.node_context::<App>(runtime.world(), *root) else {
        return Ok(());
    };
    app.update_window(window_id, |w| {
        w.set_if_changed(state.activity.window_active, active);
    })
}
