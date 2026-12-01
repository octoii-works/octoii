//! Floating selection bar (`[ Cite  Copy ]`), optional copy-on-select, and context menu.

use std::sync::Arc;

use octara::{App as OctaraApp, AppError, prelude::*};
use octoii_core::stream::AssistantItemId;

use crate::{
    App,
    design::{menus::attach_context_menu, primitives::GhostTrigger, surfaces::FloatingSurface},
    prose::{
        copy_to_clipboard, reply_reference, selection_context_actions_with,
        strip_internal_directives,
    },
    thread::TRANSCRIPT,
};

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
pub(crate) struct Selection {
    quote: Signal<Option<Quote>>,
    last_copied: Signal<Option<String>>,
}

impl Selection {
    pub(crate) fn bind(b: &mut BuildCx<'_>) -> Self {
        let selection = Self {
            quote: b.signal(None),
            last_copied: b.signal(None),
        };
        b.provide(selection);
        selection
    }

    pub(crate) fn clear(self, w: &mut WriteCx<'_>) {
        w.set_if_changed(self.quote, None);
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
                r.with(self.quote, |quote| {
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
        let quote = self.quote;
        let copy_on_select = app.appearance.theme.copy_on_select();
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
                let cite = GhostTrigger::new("Cite")
                    .test_id("quote-assistant-selection")
                    .on_press(move |w| {
                        if let Some(quote) = w.get(quote) {
                            let seq = w.read(|r| quote.source.sequence(r, app));
                            let reference = reply_reference(seq, quote.snippet);
                            app.stage_ref(w, &quote.source.thread, reference);
                            self.clear(w);
                            w.request_command_after_commit("octoii.focus");
                        }
                    })
                    .build()
                    .px_2()
                    .text_xs()
                    .text_color(ColorToken::Text)
                    .preserve_focus_on_press();

                let copy = show(
                    move |r| !r.get(copy_on_select),
                    move |_| {
                        GhostTrigger::new("Copy")
                            .test_id("copy-assistant-selection")
                            .on_press(move |w| {
                                if let Some(quote) = w.get(quote) {
                                    let cleaned = strip_internal_directives(&quote.snippet);
                                    copy_to_clipboard(w, app, cleaned);
                                    self.clear(w);
                                }
                            })
                            .build()
                            .px_2()
                            .text_xs()
                            .text_color(ColorToken::Text)
                            .preserve_focus_on_press()
                    },
                );

                FloatingSurface::overlay()
                    .padding_steps(0.5)
                    .test_id("selection-floating-bar")
                    .child(
                        row()
                            .h(28.0)
                            .px_1()
                            .gap_1()
                            .align(AlignItems::Center)
                            .child(cite)
                            .child(copy),
                    )
                    .build()
                    .rounded(Radius::Full)
                    .position(Position::Absolute)
                    .z(10)
                    .select_none()
                    .style_with(move |r, style| {
                        r.with(quote, |quote| match quote {
                            Some(quote) => style.left(quote.position.x).top(quote.position.y),
                            None => style,
                        })
                    })
            },
        )
    }
}

pub(crate) fn copy_menu(b: &mut BuildCx<'_>, app: App, transcript: El) -> El {
    copy_menu_with(b, transcript, move |w, text| {
        copy_to_clipboard(w, app, text);
    })
}

pub(crate) fn copy_menu_with(
    b: &mut BuildCx<'_>,
    transcript: El,
    on_copy: impl Fn(&mut WriteCx<'_>, String) + Copy + 'static,
) -> El {
    attach_context_menu(
        b,
        "transcript-copy-menu",
        "Copy selection",
        transcript,
        move |_, items| selection_context_actions_with(items, on_copy),
    )
}

/// Refreshes the quote action and copy-on-select after the host has dispatched a document selection.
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
    let state = window
        .node_context::<App>(runtime.world(), *root)
        .map(|(_, app)| app);
    let selected_raw = tree
        .test_ids(TRANSCRIPT)
        .first()
        .and_then(|region| tree.selected_text(*region))
        .filter(|text| !text.is_empty());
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
        let x = (rect.x + rect.w * 0.5 - 56.0).clamp(8.0, (viewport.width - 124.0).max(8.0));
        let y = if rect.y > 38.0 {
            rect.y - 34.0
        } else {
            rect.bottom() + 6.0
        };
        let mut snippet = tree.selected_text(*region)?;
        if snippet.trim().is_empty() {
            return None;
        }
        snippet.truncate(snippet.floor_char_boundary(QUOTE_LIMIT));
        Some(Quote {
            source,
            position: Point::new(x, y.min((viewport.height - 36.0).max(8.0))),
            snippet,
        })
    })();
    app.update_window(window_id, |w| {
        w.set_if_changed(selection.quote, quote);
        if let Some(state) = state {
            let copy_on_select = w.get(state.appearance.theme.copy_on_select());
            if copy_on_select {
                if let Some(raw) = selected_raw {
                    let cleaned = strip_internal_directives(&raw);
                    if !cleaned.is_empty()
                        && w.with(selection.last_copied, |prev| {
                            prev.as_deref() != Some(cleaned.as_str())
                        })
                    {
                        w.set(selection.last_copied, Some(cleaned.clone()));
                        copy_to_clipboard(w, state, cleaned);
                    }
                } else {
                    w.set_if_changed(selection.last_copied, None);
                }
            } else {
                w.set_if_changed(selection.last_copied, None);
            }
        }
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
