//! Cite the text selected within a single assistant reply.

use std::sync::Arc;

use octara::{App as OctaraApp, AppError, prelude::*};
use octara_icons as icons;
use octara_kit::button;
use octoii_core::stream::AssistantItemId;

use crate::{App, thread::TRANSCRIPT};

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

pub(crate) fn copy_menu(b: &mut BuildCx<'_>, app: App, transcript: El) -> El {
    copy_menu_with(b, transcript, move |w, text| {
        crate::prose::copy_to_clipboard(w, app, text);
    })
}

pub(crate) fn copy_menu_with(
    b: &mut BuildCx<'_>,
    transcript: El,
    on_copy: impl Fn(&mut WriteCx<'_>, String) + Copy + 'static,
) -> El {
    crate::design::popups::attach_context_menu(
        b,
        "transcript-copy-menu",
        "Copy selection",
        transcript,
        move |_, items| crate::prose::selection_context_actions_with(items, on_copy),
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
        w.set_if_changed(selection.quote, quote);
        if let Some(state) = state {
            let copy_on_select = w.get(state.appearance.theme.copy_on_select());
            if copy_on_select {
                if let Some(raw) = selected_raw {
                    let cleaned = crate::prose::strip_internal_directives(&raw);
                    if !cleaned.is_empty()
                        && w.with(selection.last_copied, |prev| {
                            prev.as_deref() != Some(cleaned.as_str())
                        })
                    {
                        w.set(selection.last_copied, Some(cleaned.clone()));
                        crate::prose::copy_to_clipboard(w, state, cleaned);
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
