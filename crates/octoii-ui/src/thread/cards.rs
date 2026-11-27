//! Inline and block view cards, thread links, and Markdown directive splitting.

use std::{
    collections::{BTreeMap, VecDeque},
    ops::Range,
};

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    ButtonVariant, PopupOptions, Size, button,
    markdown::{Doc, Inline, Kind, ParseOptions, Style as InlineStyle},
    parts::button_part,
    popover,
};
use octoii_core::view::{CardRef, ViewKind, ViewPayload, ViewRef, ViewTarget};

use crate::design::keyed_by;
use crate::{
    App,
    design::{
        controls::thread_link,
        surface::themed_color,
        tokens::{RADIUS_SM, SPACE_1, SPACE_2, SPACE_3},
    },
    panel, prose,
};

pub(super) fn message_prose(b: &mut BuildCx<'_>, app: App, thread: &str, source: &str) -> El {
    if !source.contains("{id=") {
        return prose::render(b, app, thread, source);
    }
    let mut doc = Doc::new(false, ParseOptions::default());
    doc.update(source);
    let references = reference_context(&doc);
    let mut from = 0;
    let mut body = col().gap(SPACE_3).min_w(0.0);
    for block in doc.blocks() {
        let Kind::Paragraph(inline) = &block.kind else {
            continue;
        };
        let raw = &source[block.source.clone()];
        let cards = paragraph_cards(raw, inline);
        if cards.is_empty() {
            continue;
        }
        let before = &source[from..block.source.start];
        if !before.trim().is_empty() {
            body = body.child(markdown_fragment(b, app, thread, before, &references));
        }
        body = body.child(card_paragraph(b, app, thread, raw, &references, cards));
        from = block.source.end;
    }
    if from == 0 {
        return prose::render(b, app, thread, source);
    }
    if !source[from..].trim().is_empty() {
        body = body.child(markdown_fragment(
            b,
            app,
            thread,
            &source[from..],
            &references,
        ));
    }
    body
}

// Reference definitions are invisible to the block renderer. Keep the document's definitions
// available when a card splits the surrounding Markdown into fragments.
fn reference_context(doc: &Doc) -> String {
    let source = doc.source();
    if !source.contains("]:") {
        return String::new();
    }
    let mut context = String::new();
    let mut from = 0;
    let ranges = doc.blocks().iter().map(|block| block.source.clone());
    for range in ranges.chain(std::iter::once(source.len()..source.len())) {
        let gap = &source[from..range.start];
        if gap.contains("]:") {
            context.push_str(gap);
            context.push_str("\n\n");
        }
        from = range.end;
    }
    context
}

fn markdown_fragment(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    source: &str,
    references: &str,
) -> El {
    if references.is_empty() {
        prose::render(b, app, thread, source)
    } else {
        prose::render(b, app, thread, format!("{references}{source}"))
    }
}

fn card_paragraph(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    source: &str,
    references: &str,
    cards: Vec<(Range<usize>, CardRef)>,
) -> El {
    let mut paragraph = if cards
        .iter()
        .any(|(_, card)| matches!(card, CardRef::BlockView(_)))
    {
        col()
    } else {
        row().align(AlignItems::Center).wrap(FlexWrap::Wrap)
    }
    .gap(SPACE_1)
    .min_w(0.0);
    let mut from = 0;
    for (range, card) in cards {
        let before = source[from..range.start].trim();
        if !before.is_empty() {
            paragraph = paragraph.child(
                markdown_fragment(b, app, thread, before, references)
                    .min_w(0.0)
                    .max_w(rel(1.0)),
            );
        }
        paragraph = paragraph.child(match card {
            CardRef::InlineView(view) => view_chip(app, thread, &view),
            CardRef::BlockView(view) => view_card(app, thread, &view),
            CardRef::Thread(id) => thread_link(app, &id),
        });
        from = range.end;
    }
    let after = source[from..].trim();
    if !after.is_empty() {
        paragraph = paragraph.child(
            markdown_fragment(b, app, thread, after, references)
                .min_w(0.0)
                .max_w(rel(1.0)),
        );
    }
    paragraph
}

fn paragraph_cards(raw: &str, inline: &Inline) -> Vec<(Range<usize>, CardRef)> {
    let mut visible = BTreeMap::<&str, VecDeque<bool>>::new();
    let mut cards = Vec::new();
    for (index, _) in raw.match_indices(':') {
        if index > 0 && raw.as_bytes()[index - 1] == b':' {
            continue;
        }
        let Some(end) = raw[index..].find('}').map(|end| index + end + 1) else {
            continue;
        };
        let candidate = &raw[index..end];
        let Ok(card) = candidate.parse::<CardRef>() else {
            continue;
        };
        let occurrences = visible.entry(candidate).or_insert_with(|| {
            inline
                .text
                .match_indices(candidate)
                .map(|(start, _)| {
                    !inline.styles.iter().any(|(range, style)| {
                        range.contains(&start)
                            && matches!(style, InlineStyle::Code | InlineStyle::Link(_))
                    })
                })
                .collect()
        });
        let escaped = raw[..index]
            .bytes()
            .rev()
            .take_while(|&byte| byte == b'\\')
            .count()
            % 2
            != 0;
        if occurrences.pop_front() == Some(true) && !escaped {
            cards.push((index..end, card));
        }
    }
    cards
}

pub(super) fn view_chip(app: App, thread: &str, view: &str) -> El {
    let thread = thread.to_owned();
    let view = view.to_owned();
    let read_view = view.clone();
    let read_thread = thread.clone();
    button(
        move |r: &mut ReadCx<'_>| {
            app.data
                .thread(r, &read_thread)
                .and_then(|thread| thread.views.get(&read_view).map(|view| view.title.clone()))
                .unwrap_or_else(|| format!("View {read_view}"))
        },
        Size::Sm,
        ButtonVariant::Ghost,
    )
    .test_id(format!("thread-view-{view}"))
    .align_self(AlignItems::Start)
    .on_press(move |w| panel::open_view(w, &app, &thread, &view))
}

fn view_kind_glyph(kind: ViewKind) -> icons::LucideIcon {
    match kind {
        ViewKind::Diff => icons::FILE_DIFF,
        ViewKind::File => icons::FILE_CODE,
        ViewKind::Terminal => icons::SQUARE_TERMINAL,
        ViewKind::Browser => icons::GLOBE,
        ViewKind::Artifact => icons::PACKAGE,
        ViewKind::Surface => icons::PANEL_TOP,
    }
}

fn view_card(app: App, thread: &str, view: &str) -> El {
    let id = view.to_owned();
    let thread = thread.to_owned();
    let read_id = id.clone();
    let read_thread = thread.clone();
    col()
        .test_id(format!("thread-view-card-{view}"))
        .w(rel(1.0))
        .min_w(0.0)
        .child(keyed_by(
            "inline-view-card",
            move |r| {
                app.data
                    .thread(r, &read_thread)?
                    .views
                    .get(&read_id)
                    .cloned()
            },
            move |_, view| {
                let Some(view) = view else {
                    return view_chip(app, &thread, &id);
                };
                let kind_label = match view.kind() {
                    ViewKind::Surface => "Surface",
                    ViewKind::File => "File",
                    ViewKind::Diff => "Diff",
                    ViewKind::Artifact => "Artifact",
                    ViewKind::Browser => "Browser",
                    ViewKind::Terminal => "Terminal",
                };
                let subtitle = match &view.content {
                    ViewPayload::Target(ViewTarget::Diff { old, new, path }) => {
                        let range = format!(
                            "{} → {}",
                            old.as_deref().unwrap_or("HEAD"),
                            new.as_deref().unwrap_or("Working tree"),
                        );
                        match path {
                            Some(path) => format!("{path} · {range}"),
                            None => format!("{kind_label} · {range}"),
                        }
                    }
                    ViewPayload::Target(ViewTarget::File { path, .. }) => path.clone(),
                    _ => format!("{kind_label} · Revision {}", view.revision),
                };
                let action_label = if view.kind() == ViewKind::Diff {
                    "Open diff"
                } else {
                    "Open"
                };
                let glyph = view_kind_glyph(view.kind());
                let owner = thread.clone();
                let open_view = id.clone();
                row()
                    .w(rel(1.0))
                    .min_w(0.0)
                    .align(AlignItems::Stretch)
                    .gap(SPACE_1)
                    .child(
                        el().w(1.5)
                            .my(5.0)
                            .shrink(0.0)
                            .rounded(1.0)
                            .bg(move |r: &mut ReadCx<'_>| {
                                app.color(r, ColorToken::Border).multiply_alpha(0.65)
                            })
                            .a11y_hidden(),
                    )
                    .child(
                        button_part(
                            row()
                                .w(rel(1.0))
                                .min_w(0.0)
                                .gap(SPACE_2)
                                .align(AlignItems::Center)
                                .child(
                                    icon(glyph.into())
                                        .size(14.0)
                                        .shrink(0.0)
                                        .text_color(themed_color(app, ColorToken::TextMuted))
                                        .a11y_hidden(),
                                )
                                .child(
                                    text(&view.title)
                                        .shrink(0.0)
                                        .text_size(13.0)
                                        .text_weight(500)
                                        .text_color(themed_color(app, ColorToken::Text))
                                        .max_lines(1),
                                )
                                .child(
                                    text("·")
                                        .shrink(0.0)
                                        .text_size(12.0)
                                        .text_color(move |r: &mut ReadCx<'_>| {
                                            app.color(r, ColorToken::TextMuted).multiply_alpha(0.6)
                                        })
                                        .a11y_hidden(),
                                )
                                .child(
                                    text(subtitle)
                                        .grow(1.0)
                                        .basis(0.0)
                                        .min_w(0.0)
                                        .text_size(12.0)
                                        .text_weight(400)
                                        .text_color(themed_color(app, ColorToken::TextMuted))
                                        .max_lines(1)
                                        .text_overflow(TextOverflow::Ellipsis),
                                )
                                .child(
                                    row()
                                        .shrink(0.0)
                                        .gap(SPACE_1)
                                        .align(AlignItems::Center)
                                        .text_color(themed_color(app, ColorToken::TextMuted))
                                        .child(text(action_label).text_size(12.0).text_weight(450))
                                        .child(
                                            icon(icons::ARROW_UP_RIGHT.into())
                                                .size(12.0)
                                                .a11y_hidden(),
                                        ),
                                ),
                            Size::Sm,
                            ButtonVariant::Ghost,
                        )
                        .test_id(format!("thread-view-{id}"))
                        .label(format!("Open {}", view.title))
                        .grow(1.0)
                        .basis(0.0)
                        .min_w(0.0)
                        .min_h(32.0)
                        .px(SPACE_2)
                        .py(6.0)
                        .rounded(RADIUS_SM)
                        .on_press(move |w| panel::open_view(w, &app, &owner, &open_view)),
                    )
            },
        ))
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
        b,
        &format!("message-view-ref-{seq}-{index}"),
        open.into(),
        PopupOptions::default().placement(Placement::ABOVE.fit(true)),
        button(title, Size::Sm, ButtonVariant::Ghost).align_self(AlignItems::End),
        move |b| {
            let preview = match &reference.evidence {
                octoii_core::view::ViewEvidence::Text { snippet } => {
                    prose::render(b, app, &thread, snippet)
                }
                octoii_core::view::ViewEvidence::Snapshot { media_type, .. } => {
                    text(format!("Snapshot · {media_type}"))
                }
            };
            col()
                .max_w(320.0)
                .max_h(240.0)
                .overflow_y(Overflow::Scroll)
                .gap(SPACE_2)
                .child(preview)
                .child(view_chip(app, &thread, &reference.view_id))
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_links_in_prose_keep_definitions_across_fences() {
        let source = "See [example][link].

~~~text
[ignored]: literal
~~~

[link]: https://example.com
";
        let mut doc = Doc::new(false, ParseOptions::default());
        doc.update(source);
        let references = reference_context(&doc);
        let before = &source[doc.blocks()[0].source.clone()];
        assert!(!references.contains("ignored"));

        let mut fragment = Doc::new(false, ParseOptions::default());
        fragment.update(&format!("{references}{before}"));
        let Kind::Paragraph(inline) = &fragment.blocks()[0].kind else {
            panic!("expected paragraph");
        };
        assert_eq!(inline.text, "See example.");
        assert_eq!(
            inline.styles,
            vec![(4..11, InlineStyle::Link("https://example.com".into()))],
        );
    }

    #[test]
    fn card_directives_in_code_remain_literal() {
        let source = "Use `:view{id=part}` or open :view{id=part}.\n\n::view{id=whole}";
        let mut doc = Doc::new(false, ParseOptions::default());
        doc.update(source);
        let cards = doc
            .blocks()
            .iter()
            .flat_map(|block| {
                let Kind::Paragraph(inline) = &block.kind else {
                    return Vec::new();
                };
                paragraph_cards(&source[block.source.clone()], inline)
            })
            .map(|(_, card)| card)
            .collect::<Vec<_>>();
        assert_eq!(
            cards,
            [
                CardRef::InlineView("part".into()),
                CardRef::BlockView("whole".into())
            ]
        );
    }
}
