//! Cite the text selected within a single assistant reply.

use std::sync::Arc;

use octara::{App as OctaraApp, AppError, prelude::*};
use octara_icons as icons;
use octara_kit::{ButtonVariant, Size, parts::button_part};
use octoii_core::view::ViewRef;

use crate::{App, thread::TRANSCRIPT};

const QUOTE_LIMIT: usize = 8 * 1024;

#[derive(Clone)]
pub(crate) struct ReplySource {
    pub thread: Arc<str>,
    pub sequence: Option<u64>,
}

#[derive(Clone, PartialEq)]
struct Quote {
    thread: Arc<str>,
    position: Point,
    reference: ViewRef,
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
        selected: ReadSignal<bool>,
        offset: Signal<Vec2>,
    ) {
        let thread = thread.to_owned();
        b.watch(
            move |r| {
                (r.get(selected)
                    && r.with(self.0, |quote| {
                        quote
                            .as_ref()
                            .is_some_and(|quote| quote.thread.as_ref() == thread)
                    }))
                .then(|| r.get(offset))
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
                    quote.as_ref().map(|quote| quote.thread.clone())
                })
                .is_some_and(|thread| {
                    r.with(app.layout.current, |id| id.as_deref() == Some(&thread))
                })
            },
            move |_| {
                button_part(
                    row()
                        .align(AlignItems::Center)
                        .gap(6.0)
                        .child(icon(icons::QUOTE.into()).size(12.0).a11y_hidden())
                        .child(text("Quote reply").text_size(11.5)),
                    Size::Sm,
                    ButtonVariant::Secondary,
                )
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
                        app.stage_ref(w, &quote.thread, quote.reference);
                        self.clear(w);
                        w.request_command_after_commit("octoii.focus");
                    }
                })
            },
        )
    }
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
        let (origin, source) =
            window.node_context::<ReplySource>(runtime.world(), ranges.first()?.0)?;
        let mut snippet = String::new();
        for (node, range) in ranges.into_iter().filter(|(_, range)| !range.is_empty()) {
            if window.node_context::<ReplySource>(runtime.world(), node)?.0 != origin {
                return None;
            }
            if !snippet.is_empty() && snippet.len() < QUOTE_LIMIT {
                snippet.push('\n');
            }
            let text = tree.text(node)?.text.get(range)?;
            snippet.push_str(&text[..text.floor_char_boundary(QUOTE_LIMIT - snippet.len())]);
        }
        if snippet.trim().is_empty() {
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
        Some(Quote {
            thread: source.thread,
            position: Point::new(x, y.min((viewport.height - 34.0).max(8.0))),
            reference: crate::prose::reply_reference(source.sequence, snippet),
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
