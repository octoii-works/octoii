//! Inline view blocks, page chips, and quick previews in the conversation.

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{PopoverState, button, popover};
use octoii_core::view::{
    DurableView, ViewAnchor, ViewEvidence, ViewKind, ViewPayload, ViewRef, ViewTarget,
};
use octoii_ui_core::{
    App,
    design::{
        keyed_by,
        primitives::{GhostTrigger, IconAction},
        surfaces::FloatingSurface,
    },
    prose::{DirectiveRef, PeekTarget, view_kind_glyph},
};

use crate::{
    panel::{self, PanelState, TabKey},
    views,
};

#[derive(Clone, PartialEq)]
struct CardMeta {
    title: String,
    subtitle: String,
    kind: Option<ViewKind>,
}

impl CardMeta {
    fn new(view: Option<&DurableView>, id: &str) -> Self {
        let Some(view) = view else {
            return Self {
                title: format!("View {id}"),
                subtitle: String::new(),
                kind: None,
            };
        };
        let kind = view.kind();
        let kind_label = match kind {
            ViewKind::Surface => "Surface",
            ViewKind::File => "File",
            ViewKind::Diff => "Diff",
            ViewKind::Artifact => "Artifact",
            ViewKind::Browser => "Browser",
            ViewKind::Terminal => "Terminal",
        };
        let subtitle = match &view.content {
            ViewPayload::Target(ViewTarget::Diff { old, new, path }) => format!(
                "{} · {} → {}",
                path.as_deref().unwrap_or(kind_label),
                old.as_deref().unwrap_or("HEAD"),
                new.as_deref().unwrap_or("Working tree"),
            ),
            ViewPayload::Target(ViewTarget::File { path, .. }) => path.clone(),
            _ => format!("{kind_label} · v{}", view.revision),
        };
        Self {
            title: view.title.clone(),
            subtitle,
            kind: Some(kind),
        }
    }
}

/// Renders `:::view{id=...}` directly inline in a borderless `FloatingSurface::Block`
/// (with hover-only top-right `⤢` pop-out, zero accordion header, zero vertical rail)
/// and `:::page{id=...}` as a single quiet `Pill::Chrome` document chip.
pub fn inline_directive(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    directive: &DirectiveRef,
) -> El {
    match directive {
        DirectiveRef::View(id) => inline_view_card(b, app, thread, id),
        DirectiveRef::Artifact(id) => inline_artifact_chip(b, app, thread, id),
    }
}

pub fn inline_view_card(b: &mut BuildCx<'_>, app: App, thread: &str, id: &str) -> El {
    let panel = PanelState::from_context(b);
    let open_id = id.to_owned();
    let open_thread = thread.to_owned();
    let content = preview_body(views::inline_view(b, app, thread, id))
        .test_id(format!("thread-view-content-{id}"));

    let pop_out = IconAction::ghost(icons::ARROWS_OUT_SIMPLE, "Open in panel")
        .size(24.0)
        .icon_size(12.0)
        .test_id(format!("thread-view-panel-{id}"))
        .on_press(move |w| {
            panel::open_view(w, &app, panel, &open_thread, &open_id);
        })
        .build()
        .position(Position::Absolute)
        .top(8.0)
        .right(8.0)
        .opacity(0.0)
        .group_hover("inline-view-card", |s| s.opacity(1.0))
        .focus_within(|s| s.opacity(1.0))
        .when(When::Touch, |s| s.opacity(1.0));

    FloatingSurface::block()
        .padding_steps(4.0)
        .test_id(format!("thread-view-card-{id}"))
        .child(col().w(rel(1.0)).min_w(0.0).child(content).child(pop_out))
        .build()
        .position(Position::Relative)
        .group("inline-view-card")
        .w(rel(1.0))
}

pub fn inline_artifact_chip(b: &mut BuildCx<'_>, app: App, thread: &str, id: &str) -> El {
    let panel = PanelState::from_context(b);
    let projection = b.row_signal(app.data.threads, thread.to_owned());
    let read_id = id.to_owned();
    let meta = b.read(|r| {
        r.try_with(projection, |thread| {
            CardMeta::new(thread.views.get(&read_id).map(AsRef::as_ref), &read_id)
        })
        .unwrap_or_else(|| CardMeta::new(None, &read_id))
    });
    let open_id = id.to_owned();
    let open_thread = thread.to_owned();

    row()
        .test_id(format!("thread-artifact-chip-{id}"))
        .align(AlignItems::Center)
        .child(
            octoii_ui_core::design::transcript::artifact_document_chip(
                meta.title,
                if meta.subtitle.is_empty() {
                    "Artifact".to_owned()
                } else {
                    meta.subtitle
                },
                None,
                None,
            )
            .role(Role::Button)
            .focusable()
            .test_id(format!("thread-artifact-open-{id}"))
            .on_press(move |w| {
                panel::open_view(w, &app, panel, &open_thread, &open_id);
            }),
        )
}

pub fn panel_action(
    caption: &'static str,
    id: impl Into<String>,
    open: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    GhostTrigger::new(caption)
        .test_id(id)
        .on_press(open)
        .build()
}

fn preview_body(content: El) -> El {
    col()
        .min_h(0.0)
        .min_w(0.0)
        .max_h(360.0)
        .overflow_y(Overflow::Scroll)
        .child(content)
}

pub fn inline_peek(b: &BuildCx<'_>, app: App, thread: &str) -> View {
    let panel = PanelState::from_context(b);
    let peek = app.layout.peek;
    let thread = thread.to_owned();
    keyed_by(
        "thread-inline-peek",
        move |r| r.get(peek),
        move |b, target| {
            let Some(target) = target else {
                return el();
            };
            let (title, glyph, preview) = match target {
                PeekTarget::View(id) => {
                    let read_id = id.clone();
                    let projection = b.row_signal(app.data.threads, thread.clone());
                    let title = text(move |r: &mut ReadCx<'_>| {
                        r.try_with(projection, |thread| {
                            thread.views.get(&read_id).map(|view| view.title.clone())
                        })
                        .flatten()
                        .unwrap_or_else(|| format!("View {read_id}"))
                    });
                    let glyph = b.read(|r| {
                        r.try_with(projection, |t| {
                            t.views.get(id).map(|v| view_kind_glyph(v.kind()))
                        })
                        .flatten()
                        .unwrap_or(icons::SQUARE_SPLIT_VERTICAL)
                    });
                    (title, glyph, views::inline_view(b, app, &thread, id))
                }
                PeekTarget::File { path, anchor } => {
                    let (start_line, end_line) = match anchor {
                        ViewAnchor::Lines { start, end } => (Some(*start), Some(*end)),
                        _ => (None, None),
                    };
                    let file = ViewTarget::File {
                        path: path.clone(),
                        start_line,
                        end_line,
                    };
                    (
                        text(path),
                        icons::FILE_CODE,
                        views::inline_target(b, app, &thread, &file),
                    )
                }
            };
            let open = target.clone();
            let open_thread = thread.clone();
            peek_frame(peek)
                .child(
                    row()
                        .align(AlignItems::Center)
                        .shrink(0.0)
                        .min_w(0.0)
                        .px_2()
                        .py_1()
                        .gap_2()
                        .child(
                            icon(glyph.into())
                                .size(13.0)
                                .text_color(ColorToken::TextMuted)
                                .shrink(0.0)
                                .a11y_hidden(),
                        )
                        .child(
                            title
                                .min_w(0.0)
                                .max_lines(1)
                                .text_overflow(TextOverflow::Ellipsis)
                                .grow(1.0)
                                .text_xs()
                                .text_weight(500),
                        )
                        .child(panel_action(
                            "Open in panel",
                            "thread-inline-peek-open-panel",
                            move |w| {
                                panel::open_peek(w, app, panel, &open_thread, &open);
                                w.set(peek, None);
                            },
                        ))
                        .child(
                            IconAction::ghost(icons::X, "Close preview (Esc)")
                                .size(24.0)
                                .icon_size(12.0)
                                .test_id("thread-inline-peek-close")
                                .on_press(move |w| w.set(peek, None)),
                        ),
                )
                .child(preview_body(preview).p_2())
        },
    )
}

fn peek_frame(peek: Signal<Option<PeekTarget>>) -> El {
    FloatingSurface::overlay()
        .padding_steps(1.0)
        .test_id("thread-inline-peek")
        .build()
        .role(Role::Group)
        .label("Quick preview")
        .min_w(0.0)
        .min_h(0.0)
        .max_h(300.0)
        .layer(
            LayerPolicy {
                dismiss_on_outside_press: false,
                dismiss_on_focus_leave: false,
                ..LayerPolicy::non_modal()
            },
            move |w| w.set(peek, None),
        )
}

pub fn reference_chip(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    seq: u64,
    index: usize,
    reference: &ViewRef,
) -> El {
    let panel = PanelState::from_context(b);
    let open = b.signal(false);
    let thread = thread.to_owned();
    let reference = reference.clone();
    let title = reference
        .note
        .clone()
        .unwrap_or_else(|| format!("View {}", reference.view_id));
    popover(PopoverState::new(b, open))
        .test_id(format!("message-view-ref-{seq}-{index}"))
        .placement(Placement::ABOVE.fit(true))
        .trigger(
            button(title)
                .sm()
                .ghost()
                .align_self(AlignItems::End)
                .build(),
        )
        .content(move |b| {
            if let Some(excerpt) = octoii_ui_core::prose::reply_excerpt(&reference) {
                return preview_body(text(excerpt).text_wrap(TextWrap::Words))
                    .w(320.0)
                    .max_w(rel(1.0))
                    .max_h(200.0);
            }
            let view_id = reference.view_id.clone();
            let anchor = reference.anchor.clone();
            let file = reference
                .view_id
                .strip_prefix("file:")
                .filter(|_| reference.kind == ViewKind::File)
                .map(|path| PeekTarget::File {
                    path: path.to_owned(),
                    anchor: anchor.clone(),
                });
            let owner = thread.clone();
            let panel_id = format!("message-view-ref-{seq}-{index}-open-panel");
            col()
                .w(320.0)
                .max_w(rel(1.0))
                .gap_2()
                .child(preview_body(reference_preview(b, app, &thread, &reference)).max_h(200.0))
                .child(
                    panel_action("Open in panel", panel_id, move |w| {
                        if let Some(file) = &file {
                            panel::open_peek(w, app, panel, &owner, file);
                        } else {
                            panel.set_anchor(
                                w,
                                &owner,
                                TabKey::View(view_id.clone()),
                                anchor.clone(),
                            );
                            panel::open_view(w, &app, panel, &owner, &view_id);
                        }
                        w.set(open, false);
                    })
                    .align_self(AlignItems::Start),
                )
        })
        .build(b)
}

fn reference_preview(b: &mut BuildCx<'_>, app: App, thread: &str, reference: &ViewRef) -> El {
    if reference.anchor == ViewAnchor::Whole
        && b.read(|r| {
            app.data
                .thread(r, thread)
                .is_some_and(|thread| thread.views.contains_key(&reference.view_id))
        })
    {
        return views::inline_view(b, app, thread, &reference.view_id);
    }
    match &reference.evidence {
        ViewEvidence::Text { snippet } => octara_markdown::markdown(b, snippet),
        ViewEvidence::Snapshot { media_type, .. } => text(format!("Snapshot · {media_type}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octara::{model::input::InteractionEvent, runtime::Input};
    use octara_inspect::HeadlessDriver;

    #[test]
    fn escape_dismisses_peek_without_moving_focus_to_it() {
        let mut driver = HeadlessDriver::default();
        let app = driver.app_mut();
        let peek = app
            .build(|b| b.signal(Some(PeekTarget::View("example".into()))))
            .unwrap();
        let window = app
            .open_window(WindowOptions::default(), move |_| {
                col().child(show(
                    move |r| r.with(peek, Option::is_some),
                    move |_| peek_frame(peek).child(text("Preview")),
                ))
            })
            .unwrap();
        let tree = app.runtime().window(window).unwrap().tree();
        assert_eq!(tree.test_ids("thread-inline-peek").len(), 1);
        assert!(tree.focus().is_none());

        app.dispatch(
            window,
            Input::Interaction(InteractionEvent::Key(KeyEvent::new(
                Key::Escape,
                Modifiers::empty(),
            ))),
        )
        .unwrap();

        let tree = app.runtime().window(window).unwrap().tree();
        assert!(tree.test_ids("thread-inline-peek").is_empty());
    }
}
