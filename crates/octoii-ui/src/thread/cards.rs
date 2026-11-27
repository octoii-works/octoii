//! Inline view cards and quick previews in the conversation.

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    ButtonVariant, Size, button, headless::DisclosureState, icon_button, parts::button_part,
};
use octoii_core::view::{
    DurableView, SurfaceContent, ViewAnchor, ViewEvidence, ViewKind, ViewPayload, ViewRef,
    ViewTarget,
};

use crate::{
    App,
    design::{
        disclosure::disclosure_branch,
        keyed_by,
        popups::popover,
        surface::{hairline_divider, popover_frame},
        tokens::{SPACE_1, SPACE_2},
    },
    panel::{self, TabKey},
    views,
};

#[derive(Clone, PartialEq)]
pub(crate) enum PeekTarget {
    View(String),
    File { path: String, anchor: ViewAnchor },
}

impl PeekTarget {
    pub(crate) fn open_in_panel(&self, w: &mut WriteCx<'_>, app: App, thread: &str) {
        match self {
            Self::View(id) => panel::open_view(w, &app, thread, id),
            Self::File { path, anchor } => {
                app.layout.panel.set_file(w, thread, path.clone());
                app.layout
                    .panel
                    .set_anchor(w, thread, TabKey::Files, anchor.clone());
                panel::open_tab(w, app, thread, TabKey::Files);
            }
        }
    }
}

pub(crate) fn view_kind_glyph(kind: ViewKind) -> icons::LucideIcon {
    match kind {
        ViewKind::Diff => icons::FILE_DIFF,
        ViewKind::File => icons::FILE_CODE,
        ViewKind::Terminal => icons::SQUARE_TERMINAL,
        ViewKind::Browser => icons::GLOBE,
        ViewKind::Artifact => icons::PACKAGE,
        ViewKind::Surface => icons::PANEL_TOP,
    }
}

#[derive(Clone, PartialEq)]
struct CardHeader {
    title: String,
    subtitle: String,
    kind: Option<ViewKind>,
    default_open: bool,
}

impl CardHeader {
    fn new(view: Option<&DurableView>, id: &str) -> Self {
        let Some(view) = view else {
            return Self {
                title: format!("View {id}"),
                subtitle: String::new(),
                kind: None,
                default_open: false,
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
            _ => format!("{kind_label} · Revision {}", view.revision),
        };
        Self {
            title: view.title.clone(),
            subtitle,
            kind: Some(kind),
            default_open: matches!(
                view.content,
                ViewPayload::Surface(
                    SurfaceContent::Checklist { .. } | SurfaceContent::Metrics { .. }
                )
            ),
        }
    }
}

pub(crate) fn inline_view_card(b: &mut BuildCx<'_>, app: App, thread: &str, id: &str) -> El {
    let projection = app.data.threads.read_only().row(thread.to_owned());
    let read_id = id.to_owned();
    let header = b.memo(move |r| {
        projection.with(r, |thread| {
            let view = thread.and_then(|thread| thread.views.get(&read_id));
            CardHeader::new(view.map(AsRef::as_ref), &read_id)
        })
    });
    let expanded = b.signal(None::<bool>);
    let open = b.binding(
        move |r| {
            r.get(expanded)
                .unwrap_or_else(|| r.with(header, |header| header.default_open))
        },
        move |w, open| w.set(expanded, Some(open)),
    );
    let disclosure = DisclosureState::new(b, open);

    let trigger_id = format!("thread-view-{id}");
    let open_id = id.to_owned();
    let open_thread = thread.to_owned();
    let body_id = id.to_owned();
    let body_thread = thread.to_owned();

    col()
        .test_id(format!("thread-view-card-{id}"))
        .w(rel(1.0))
        .min_w(0.0)
        .child(
            row()
                .min_w(0.0)
                .gap(SPACE_1)
                .align(AlignItems::Center)
                .child(
                    el().w(1.5)
                        .align_self(AlignItems::Stretch)
                        .my(5.0)
                        .shrink(0.0)
                        .rounded(1.0)
                        .bg(ColorToken::Border.alpha(0.65))
                        .a11y_hidden(),
                )
                .child(keyed_by(
                    "view-card-header",
                    move |r| r.get(header),
                    move |_, header| {
                        let glyph = header.kind.map_or(icons::PANEL_TOP, view_kind_glyph);
                        let title = text(&header.title)
                            .min_w(0.0)
                            .max_lines(1)
                            .text_overflow(TextOverflow::Ellipsis)
                            .text_size(13.0)
                            .text_weight(500);
                        let subtitle = (!header.subtitle.is_empty()).then(|| {
                            text(&header.subtitle)
                                .shrink(1.0)
                                .min_w(0.0)
                                .max_lines(1)
                                .text_overflow(TextOverflow::Ellipsis)
                                .text_size(12.0)
                                .text_color(ColorToken::TextMuted)
                        });
                        disclosure.button(
                            button_part(
                                row()
                                    .w(rel(1.0))
                                    .min_w(0.0)
                                    .align(AlignItems::Center)
                                    .gap(SPACE_2)
                                    .child(icon(glyph.into()).size(14.0).shrink(0.0).a11y_hidden())
                                    .child(title)
                                    .children(subtitle)
                                    .child(spacer())
                                    .child(disclosure_chevron(disclosure)),
                                Size::Sm,
                                ButtonVariant::Ghost,
                            )
                            .test_id(trigger_id.clone())
                            .label(header.title.clone())
                            .grow(1.0)
                            .basis(0.0)
                            .min_w(0.0)
                            .min_h(32.0),
                        )
                    },
                ))
                .child(
                    icon_button(icons::PANEL_RIGHT, "Open in panel")
                        .test_id(format!("thread-view-panel-{id}"))
                        .shrink(0.0)
                        .on_press(move |w| panel::open_view(w, &app, &open_thread, &open_id)),
                ),
        )
        .child(disclosure.panel(move |b| {
            disclosure_branch(preview_body(views::inline_view(
                b,
                app,
                &body_thread,
                &body_id,
            )))
            .w(Length::Auto)
            .test_id(format!("thread-view-content-{body_id}"))
        }))
}

pub(super) fn disclosure_chevron(disclosure: DisclosureState) -> View {
    keyed(
        move |r| disclosure.is_open(r),
        move |_, open| {
            let glyph = if *open {
                icons::CHEVRON_DOWN
            } else {
                icons::CHEVRON_RIGHT
            };
            icon(glyph.into())
                .size(11.0)
                .shrink(0.0)
                .text_color(ColorToken::TextMuted)
                .a11y_hidden()
        },
    )
}

pub(super) fn panel_action(
    caption: &'static str,
    id: impl Into<String>,
    open: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    button_part(
        row()
            .align(AlignItems::Center)
            .gap(SPACE_1)
            .child(
                text(caption)
                    .max_lines(1)
                    .text_overflow(TextOverflow::Ellipsis),
            )
            .child(
                icon(icons::ARROW_UP_RIGHT.into())
                    .size(12.0)
                    .shrink(0.0)
                    .a11y_hidden(),
            ),
        Size::Sm,
        ButtonVariant::Ghost,
    )
    .test_id(id.into())
    .label(caption)
    .on_press(open)
}

fn preview_body(content: El) -> El {
    col()
        .min_h(0.0)
        .min_w(0.0)
        .max_h(360.0)
        .overflow_y(Overflow::Scroll)
        .child(content)
}

pub(super) fn inline_peek(app: App, thread: &str, peek: Signal<Option<PeekTarget>>) -> View {
    let thread = thread.to_owned();
    keyed_by(
        "thread-inline-peek",
        move |r| r.get(peek),
        move |b, target| {
            let Some(target) = target else {
                return el();
            };
            let (title, preview) = match target {
                PeekTarget::View(id) => {
                    let read_id = id.clone();
                    let projection = app.data.threads.read_only().row(thread.clone());
                    let title = text(move |r: &mut ReadCx<'_>| {
                        projection.with(r, |thread| {
                            thread
                                .and_then(|thread| thread.views.get(&read_id))
                                .map_or_else(
                                    || format!("View {read_id}"),
                                    |view| view.title.clone(),
                                )
                        })
                    });
                    (title, views::inline_view(b, app, &thread, id))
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
                    (text(path), views::inline_target(b, app, &thread, &file))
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
                        .px(SPACE_2)
                        .gap(SPACE_1)
                        .child(
                            title
                                .min_w(0.0)
                                .max_lines(1)
                                .text_overflow(TextOverflow::Ellipsis)
                                .grow(1.0)
                                .text_size(12.5)
                                .text_weight(500),
                        )
                        .child(panel_action(
                            "Open in panel",
                            "thread-inline-peek-open-panel",
                            move |w| {
                                open.open_in_panel(w, app, &open_thread);
                                w.set(peek, None);
                            },
                        ))
                        .child(
                            icon_button(icons::X, "Close preview (Esc)")
                                .test_id("thread-inline-peek-close")
                                .shrink(0.0)
                                .on_press(move |w| w.set(peek, None)),
                        ),
                )
                .child(hairline_divider())
                .child(preview_body(preview).p(SPACE_2))
        },
    )
}

fn peek_frame(peek: Signal<Option<PeekTarget>>) -> El {
    popover_frame()
        .test_id("thread-inline-peek")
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

pub(super) fn reference_chip(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    seq: u64,
    index: usize,
    reference: &ViewRef,
) -> El {
    let open = b.signal(false);
    let thread = thread.to_owned();
    let reference = reference.clone();
    let title = reference
        .note
        .clone()
        .unwrap_or_else(|| format!("View {}", reference.view_id));
    popover(
        &format!("message-view-ref-{seq}-{index}"),
        open.into(),
        Placement::ABOVE.fit(true),
        button(title, Size::Sm, ButtonVariant::Ghost).align_self(AlignItems::End),
        move |b| {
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
                .gap(SPACE_2)
                .child(preview_body(reference_preview(b, app, &thread, &reference)).max_h(200.0))
                .child(
                    panel_action("Open in panel", panel_id, move |w| {
                        if let Some(file) = &file {
                            file.open_in_panel(w, app, &owner);
                        } else {
                            app.layout.panel.set_anchor(
                                w,
                                &owner,
                                TabKey::View(view_id.clone()),
                                anchor.clone(),
                            );
                            panel::open_view(w, &app, &owner, &view_id);
                        }
                        w.set(open, false);
                    })
                    .align_self(AlignItems::Start),
                )
        },
    )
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
