//! Inline and block view cards, thread links, and Markdown directive splitting.

use std::ops::Range;

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    ButtonVariant, PopupOptions, Size, button,
    markdown::{
        Block, Doc, Inline, Kind, LinkHandler, MarkdownConfig, MarkdownRenderer, MarkdownTheme,
        ParseOptions, RenderBlock, Style as InlineStyle, default_paragraph, markdown_with,
    },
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
    if !source.contains(":::view{") {
        return message_markdown(b, app, thread, source);
    }
    let mut doc = Doc::new(false, ParseOptions::default());
    doc.update(source);
    let references = reference_context(&doc);
    let mut from = 0;
    let mut body = col().gap(SPACE_3).min_w(0.0);
    for block in doc.blocks() {
        let Some(view) = block_view(source, block) else {
            continue;
        };
        let before = &source[from..block.source.start];
        if !before.trim().is_empty() {
            body = body.child(markdown_fragment(b, app, thread, before, &references));
        }
        body = body.child(view_card(app, thread, &view));
        from = block.source.end;
    }
    if from == 0 {
        return message_markdown(b, app, thread, source);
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

// Octara 0.0.4 parses the two directive lines as a paragraph. Wave C can render
// the directive directly through the Markdown block-slot renderer.
fn block_view(source: &str, block: &Block) -> Option<String> {
    if !matches!(block.kind, Kind::Paragraph(_)) {
        return None;
    }
    let raw = &source[block.source.clone()];
    let raw = raw.strip_suffix('\n').unwrap_or(raw);
    match raw.parse() {
        Ok(CardRef::BlockView(id)) => Some(id),
        _ => None,
    }
}

pub(super) fn markdown_copy(source: &str) -> String {
    let mut doc = Doc::new(false, ParseOptions::default());
    doc.update(source);
    let cards = doc
        .blocks()
        .iter()
        .filter(|block| block_view(source, block).is_some())
        .collect::<Vec<_>>();
    if cards.is_empty() {
        return doc.row_text().text;
    }

    let references = reference_context(&doc);
    let mut fragment = Doc::new(false, ParseOptions::default());
    let mut parts = Vec::new();
    let mut from = 0;
    for range in cards
        .into_iter()
        .map(|block| block.source.clone())
        .chain(std::iter::once(source.len()..source.len()))
    {
        fragment.update(&format!("{references}{}", &source[from..range.start]));
        parts.push(fragment.row_text().text);
        parts.push(source[range.clone()].trim_end_matches('\n').to_owned());
        from = range.end;
    }
    parts.retain(|part| !part.is_empty());
    parts.join("\n\n")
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
        message_markdown(b, app, thread, source)
    } else {
        message_markdown(b, app, thread, &format!("{references}{source}"))
    }
}

fn message_markdown(b: &mut BuildCx<'_>, app: App, thread: &str, source: &str) -> El {
    let renderer = CardMarkdown {
        app,
        thread: thread.to_owned(),
        config: prose::config(app, thread),
    };
    markdown_with(b, source, renderer).min_w(0.0)
}

struct CardMarkdown {
    app: App,
    thread: String,
    config: MarkdownConfig,
}

impl MarkdownRenderer for CardMarkdown {
    fn theme(&self, r: &mut ReadCx<'_>) -> MarkdownTheme {
        MarkdownRenderer::theme(&self.config, r)
    }

    fn render_code_block(&self, b: &mut BuildCx<'_>, block: &RenderBlock) -> El {
        MarkdownRenderer::render_code_block(&self.config, b, block)
    }

    fn on_link(&self) -> Option<&LinkHandler> {
        MarkdownRenderer::on_link(&self.config)
    }

    fn render_paragraph(&self, b: &mut BuildCx<'_>, block: &RenderBlock) -> El {
        let ast = b.read(|r| block.read(r));
        let Some(Kind::Paragraph(inline)) = ast.as_deref().map(|block| &block.kind) else {
            return default_paragraph(block);
        };
        let mut cards = inline_cards(inline).peekable();
        if cards.peek().is_none() {
            return default_paragraph(block);
        }
        let mut paragraph = row()
            .role(Role::Paragraph)
            .align(AlignItems::Center)
            .wrap(FlexWrap::Wrap)
            .gap(SPACE_1)
            .min_w(0.0);
        let mut from = 0;
        for (range, card) in cards {
            paragraph = paragraph
                .children(inline_fragment(block, inline, from..range.start))
                .child(match card {
                    CardRef::InlineView(id) | CardRef::BlockView(id) => {
                        view_chip(self.app, &self.thread, &id)
                    }
                    CardRef::Thread(id) => thread_link(self.app, &id),
                });
            from = range.end;
        }
        paragraph.children(inline_fragment(block, inline, from..inline.text.len()))
    }
}

fn inline_cards(inline: &Inline) -> impl Iterator<Item = (&Range<usize>, CardRef)> {
    inline.styles.iter().filter_map(|(range, style)| {
        let InlineStyle::Link(url) = style else {
            return None;
        };
        Some((range, CardRef::from_url(url)?))
    })
}

fn inline_fragment(block: &RenderBlock, inline: &Inline, range: Range<usize>) -> Option<El> {
    let raw = &inline.text[range.clone()];
    let content = raw.trim();
    if content.is_empty() {
        return None;
    }
    let start = range.start + raw.len() - raw.trim_start().len();
    let end = start + content.len();
    let fragment = Inline {
        text: content.to_owned(),
        styles: inline
            .styles
            .iter()
            .filter_map(|(range, style)| {
                let first = range.start.max(start);
                let last = range.end.min(end);
                (first < last).then(|| (first - start..last - start, style.clone()))
            })
            .collect(),
    };
    let block = block.clone();
    Some(
        text(move |r: &mut ReadCx<'_>| block.rich(r, &fragment))
            .min_w(0.0)
            .max_w(rel(1.0)),
    )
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
        let source = concat!(
            "Use `[View](octoii-view://sample)` or open [View](octoii-view://part).\n\n",
            "`\n:::view{id=inline-code}\n:::\n`\n\n",
            "```md\n:::view{id=fenced}\n:::\n```\n\n",
            "    :::view{id=indented}\n    :::\n\n",
            "\\:::view{id=escaped}\n:::\n\n",
            ":::view{id=whole}\n:::\n\n",
            ":::view{id=unclosed}\n",
        );
        let mut doc = Doc::new(false, ParseOptions::default());
        doc.update(source);
        let blocks = doc
            .blocks()
            .iter()
            .filter_map(|block| block_view(source, block))
            .collect::<Vec<_>>();
        assert_eq!(blocks, ["whole"]);
        let Kind::Paragraph(inline) = &doc.blocks()[0].kind else {
            panic!("expected paragraph");
        };
        assert_eq!(
            inline_cards(inline)
                .map(|(_, card)| card)
                .collect::<Vec<_>>(),
            [CardRef::InlineView("part".into())]
        );
    }

    #[test]
    fn markdown_link_round_trips_a_literal_label_and_destination() {
        let card = CardRef::Thread("thread-1".into());
        let label = "@[Rust] \\ `code` *_a_* ~~old~~ &amp; <https://example.com>\nNext";
        let mut doc = Doc::new(false, ParseOptions::default());
        doc.update(&card.markdown_link(label));
        let [block] = doc.blocks() else {
            panic!("expected one block");
        };
        let Kind::Paragraph(inline) = &block.kind else {
            panic!("expected paragraph");
        };
        assert_eq!(inline.text, label.replace('\n', " "));
        let [(_, InlineStyle::Link(url))] = inline.styles.as_slice() else {
            panic!("expected one link style");
        };
        assert_eq!(CardRef::from_url(url), Some(card));
    }

    #[test]
    fn message_copy_keeps_block_directives_and_link_labels() {
        let source = "See [example][link].\n\n:::view{id=whole}\n:::\n\n**Done.**\n\n[link]: https://example.com";
        assert_eq!(
            markdown_copy(source),
            "See example.\n\n:::view{id=whole}\n:::\n\nDone."
        );
    }
}
