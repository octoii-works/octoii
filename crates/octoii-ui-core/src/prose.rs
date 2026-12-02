use std::{
    path::{Component, Path},
    sync::{Arc, LazyLock},
};

use octara::{
    model::input::{ContextMenuItem, CopyFormat},
    prelude::*,
};
use octara_icons as icons;
use octara_markdown::{
    CodeBlockStyle, HeadingStyle, InlineCodeStyle, Kind, LinkHandler, LinkPillContent,
    LinkVariantRule, LinkVariantRules, MarkdownRenderer, MarkdownTheme, ParseOptions, RenderBlock,
    StreamingEffects, TextRecognizer, default_code_block, default_directive,
};
use octoii_core::view::{
    CardRef, FILE_SCHEME, THREAD_SCHEME, VIEW_SCHEME, ViewAnchor, ViewEvidence, ViewKind, ViewRef,
};

use crate::{
    App,
    design::{
        code::provide_fence_highlighter,
        keyed_by,
        menus::{ContextMenuAction, attach_context_menu},
    },
    theme::{ThemeSettings, TranscriptDensity},
};

#[derive(Clone, PartialEq)]
pub enum PeekTarget {
    View(String),
    File { path: String, anchor: ViewAnchor },
}

pub fn reply_reference(sequence: Option<u64>, snippet: String) -> ViewRef {
    let source = sequence.map_or_else(|| "live".to_owned(), |seq| seq.to_string());
    ViewRef {
        view_id: format!("reply:{source}"),
        kind: ViewKind::Surface,
        anchor: ViewAnchor::Whole,
        evidence: ViewEvidence::Text { snippet },
        note: Some("Quoted reply".to_owned()),
    }
}

pub fn reply_excerpt(reference: &ViewRef) -> Option<&str> {
    if !reference.view_id.starts_with("reply:") {
        return None;
    }
    match &reference.evidence {
        ViewEvidence::Text { snippet } => Some(snippet),
        ViewEvidence::Snapshot { .. } => None,
    }
}

pub fn view_kind_glyph(kind: ViewKind) -> icons::PhosphorIcon {
    match kind {
        ViewKind::Diff => icons::GIT_DIFF,
        ViewKind::File => icons::FILE_CODE,
        ViewKind::Terminal => icons::TERMINAL_WINDOW,
        ViewKind::Browser => icons::GLOBE,
        ViewKind::Artifact => icons::PACKAGE,
        ViewKind::Surface => icons::SQUARE_SPLIT_VERTICAL,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DirectiveRef {
    View(String),
    Artifact(String),
}

type DirectiveRenderer = fn(&mut BuildCx<'_>, App, &str, &DirectiveRef) -> El;

pub fn strip_internal_directives(raw: &str) -> String {
    if !raw.contains(":::view{") && !raw.contains(":::artifact{") {
        return raw.to_owned();
    }
    let mut out = String::with_capacity(raw.len());
    let mut in_directive = false;
    for line in raw.split_inclusive('\n') {
        let trimmed = line.trim();
        if !in_directive && (trimmed.starts_with(":::view{") || trimmed.starts_with(":::artifact{"))
        {
            in_directive = true;
            continue;
        }
        if in_directive {
            if trimmed == ":::" {
                in_directive = false;
            }
            continue;
        }
        out.push_str(line);
    }
    out
}

pub fn copy_to_clipboard(w: &mut WriteCx<'_>, app: App, text: String) {
    if text.is_empty() {
        return;
    }
    w.request_service(
        ServiceRequest::WriteClipboard {
            items: vec![ClipboardItem::Text(text)],
        },
        |_, _| {},
    );
    app.notify_copied(w);
}

pub fn selection_context_actions_with(
    items: &[ContextMenuItem],
    on_copy: impl Fn(&mut WriteCx<'_>, String) + Copy + 'static,
) -> Vec<ContextMenuAction> {
    items
        .iter()
        .filter_map(|item| match item {
            ContextMenuItem::Copy {
                format: CopyFormat::Plain,
                text,
            } => {
                let text = strip_internal_directives(text);
                Some(
                    ContextMenuAction::new("copy-plain", "Copy", move |w| {
                        on_copy(w, text.clone());
                    })
                    .test_id("transcript-copy-plain"),
                )
            }
            ContextMenuItem::Copy {
                format: CopyFormat::Markdown,
                text,
            } => {
                let text = strip_internal_directives(text);
                Some(
                    ContextMenuAction::new("copy-markdown", "Copy as Markdown", move |w| {
                        on_copy(w, text.clone());
                    })
                    .test_id("transcript-copy-markdown"),
                )
            }
            _ => None,
        })
        .collect()
}

pub fn selection_context_actions(app: App, items: &[ContextMenuItem]) -> Vec<ContextMenuAction> {
    selection_context_actions_with(items, move |w, text| copy_to_clipboard(w, app, text))
}

/// Shared Markdown presentation computed once on `App` so mounted message rows
/// read one `O(1)` memo and update in place without tearing down Markdown blocks.
#[derive(Clone, Copy, PartialEq)]
pub struct ProseTheme {
    pub body_size: f32,
    pub user_size: f32,
    pub user_line_height: f32,
    pub code_size: f32,
    pub code_line_height: f32,
    pub turn_gap: f32,
    pub theme: MarkdownTheme,
}

pub fn compute_theme(
    theme: Store<ThemeSettings>,
    scheme: Memo<ColorScheme>,
    content_zoom: Signal<f32>,
) -> impl Fn(&mut ReadCx<'_>) -> ProseTheme {
    move |r| {
        let content_font_size = r.get(theme.content_font_size());
        let code_font_size = r.get(theme.code_font_size());
        let density = r.get(theme.density());
        let zoom = r.get(content_zoom);
        let _ = r.get(scheme);

        let (
            body_size,
            body_line_height,
            user_line_height,
            h1,
            h2,
            h3,
            code_size,
            code_line_height,
            block_gap,
            turn_gap,
        ) = match density {
            TranscriptDensity::Comfortable => {
                let body = (f32::from(content_font_size) + zoom).max(10.0);
                let base_code = if code_font_size == 12 {
                    12.5
                } else {
                    f32::from(code_font_size)
                };
                let code = (base_code + zoom).max(9.0);
                (
                    body,
                    1.65,
                    1.55,
                    body + 3.0,
                    body + 1.5,
                    body,
                    code,
                    1.55,
                    12.0,
                    28.0,
                )
            }
            TranscriptDensity::Compact => {
                let body = (f32::from(content_font_size) - 1.0 + zoom).max(10.0);
                let code = (f32::from(code_font_size) + zoom).max(9.0);
                (
                    body,
                    1.55,
                    1.50,
                    body + 2.5,
                    body + 1.0,
                    body,
                    code,
                    1.50,
                    10.0,
                    22.0,
                )
            }
        };

        let text_color: ColorValue = ColorToken::Text.into();
        let strong_color: Option<ColorValue> = Some(ColorToken::Text.into());
        let h_minor = (body_size - 0.5).max(11.0);
        let heading = |size: f32, weight: FontWeight, top: f32| HeadingStyle {
            size: size.into(),
            weight,
            line_height: LineHeight::Relative(1.25),
            color: Some(ColorToken::Text.into()),
            top_spacing: px(top),
            bottom_spacing: px(0.0),
            border_bottom: None,
        };
        let code_surface: ColorValue = ColorToken::SurfaceElevated.into();
        let markdown = MarkdownTheme {
            block_gap: px(block_gap),
            tight_list_gap: px(4.0),
            loose_list_gap: px(6.0),
            text_color,
            strong_color,
            text_size: body_size.into(),
            line_height: Some(LineHeight::Relative(body_line_height)),
            headings: [
                heading(h1, 650, 12.0),
                heading(h2, 600, 10.0),
                heading(h3, 600, 8.0),
                heading(h_minor, 600, 4.0),
                heading(h_minor, 550, 4.0),
                heading(h_minor, 550, 4.0),
            ],
            inline_code: InlineCodeStyle {
                background: Some(ColorToken::SurfaceElevated.into()),
                text_color: None,
                border_color: None,
                radius: 4.0,
                padding_x: 4.0,
                padding_y: 2.0,
                font_size: Some(code_size),
            },
            math: octara_markdown::MathStyle {
                background: Color::TRANSPARENT.into(),
                padding: sp(1.5),
                ..octara_markdown::MathStyle::default()
            },
            quote: octara_markdown::QuoteStyle {
                bar_width: px(2.0),
                bar_color: ColorToken::TextSubtle.alpha(0.45),
                text_color: ColorToken::TextMuted.into(),
                ..octara_markdown::QuoteStyle::default()
            },
            table: octara_markdown::TableStyle {
                border_color: ColorToken::Text.alpha(0.08),
                header_background: Color::TRANSPARENT.into(),
                row_background: Color::TRANSPARENT.into(),
                striped_background: None,
                ..octara_markdown::TableStyle::default()
            },
            code_block: CodeBlockStyle {
                background: code_surface,
                header_background: Color::TRANSPARENT.into(),
                border_color: Color::TRANSPARENT.into(),
                radius: RadiusToken::Md.into(),
                padding: sp(3.0),
                font_size: code_size.into(),
                show_header: true,
                show_copy: false,
                ..CodeBlockStyle::default()
            },
            ..MarkdownTheme::chat()
        };
        ProseTheme {
            body_size,
            user_size: body_size,
            user_line_height,
            code_size,
            code_line_height,
            turn_gap,
            theme: markdown,
        }
    }
}

pub fn parse_options() -> ParseOptions {
    ParseOptions {
        math: true,
        ..ParseOptions::default()
    }
}

pub fn provide(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    render_view: DirectiveRenderer,
    promote: impl Fn(&mut WriteCx<'_>, &str, &PeekTarget) + Send + Sync + 'static,
) {
    let thread: Arc<str> = thread.into();
    let link_thread = Arc::clone(&thread);
    b.provide::<Arc<dyn MarkdownRenderer>>(Arc::new(ProseRenderer {
        app,
        thread,
        link: move |w: &mut WriteCx<'_>, event: &LinkEvent| {
            activate_link(w, app, &link_thread, &promote, event)
        },
        render_view,
    }));
    provide_fence_highlighter(b);
}

static PILL_RULES: LazyLock<LinkVariantRules> = LazyLock::new(|| {
    let pill_style = Span {
        color: Some(ColorToken::Text.into()),
        background: Some(ColorToken::SurfaceElevated.into()),
        radius: Some(4.0),
        padding_x: Some(6.0),
        padding_y: Some(2.0),
        ..Span::default()
    };
    LinkVariantRules::new(
        [VIEW_SCHEME, THREAD_SCHEME, FILE_SCHEME]
            .map(|scheme| LinkVariantRule::new(scheme, pill_style)),
    )
    .expect("the Octoii link schemes fit a DFA")
});

static WORKSPACE_PATHS: LazyLock<TextRecognizer> =
    LazyLock::new(|| TextRecognizer::new().file_paths(recognize_workspace_path));

struct ProseRenderer<F> {
    app: App,
    thread: Arc<str>,
    link: F,
    render_view: DirectiveRenderer,
}

impl<F: Fn(&mut WriteCx<'_>, &LinkEvent) -> bool + 'static> MarkdownRenderer for ProseRenderer<F> {
    fn theme(&self, r: &mut ReadCx<'_>) -> MarkdownTheme {
        r.with(self.app.appearance.prose_theme, |prose| prose.theme)
    }

    fn parse_options(&self) -> ParseOptions {
        parse_options()
    }

    fn text_recognizer(&self) -> Option<&TextRecognizer> {
        Some(&WORKSPACE_PATHS)
    }

    fn link_variant_rules(&self) -> Option<&LinkVariantRules> {
        Some(&PILL_RULES)
    }

    fn link_pill_content(&self, r: &mut ReadCx<'_>, url: &str) -> Option<LinkPillContent> {
        link_pill_content(r, self.app, &self.thread, url)
    }

    fn on_link(&self) -> Option<&LinkHandler> {
        Some(&self.link)
    }

    fn streaming_effects(&self, r: &mut ReadCx<'_>) -> StreamingEffects {
        if r.get(self.app.appearance.reduce_motion) {
            StreamingEffects::None
        } else {
            StreamingEffects::Fade {
                duration_secs: 0.14,
            }
        }
    }

    fn render_code_block(&self, b: &mut BuildCx<'_>, block: &RenderBlock) -> El {
        let app = self.app;
        let reference = block.clone();
        let copy_ref = block.clone();
        let inner = default_code_block(b, block).style_with(move |r, style| {
            let line_height = r.get(app.appearance.prose_theme).code_line_height;
            style.line_height(LineHeight::Relative(line_height))
        });
        let copy_btn = crate::design::primitives::IconAction::ghost(icons::COPY, "Copy code")
            .size(22.0)
            .icon_size(12.0)
            .on_press(move |w| {
                if let Some(code) = w.read(|r| {
                    copy_ref.read(r).and_then(|ast| match &ast.kind {
                        Kind::Code { text, .. } => Some(text.to_owned()),
                        _ => None,
                    })
                }) {
                    copy_to_clipboard(w, app, code);
                }
            })
            .build()
            .position(Position::Absolute)
            .top(6.0)
            .right(6.0)
            .opacity(0.0)
            .group_hover("prose-code-block", |s| s.opacity(1.0))
            .focus_within(|s| s.opacity(1.0));
        let wrapped = col()
            .position(Position::Relative)
            .group("prose-code-block")
            .w(rel(1.0))
            .min_w(0.0)
            .rounded(10.0)
            .overflow_x(Overflow::Hidden)
            .overflow_y(Overflow::Hidden)
            .child(inner)
            .child(copy_btn);
        attach_context_menu(
            b,
            "code-block-context-menu",
            "Code block actions",
            wrapped,
            move |w, items| {
                let mut actions = selection_context_actions(app, items);
                let code = w.read(|r| {
                    reference.read(r).and_then(|ast| match &ast.kind {
                        Kind::Code { text, .. } => Some(text.to_owned()),
                        _ => None,
                    })
                });
                if let Some(code) = code {
                    actions.push(ContextMenuAction::new("copy-code", "Copy code", move |w| {
                        copy_to_clipboard(w, app, code.clone());
                    }));
                }
                actions
            },
        )
    }

    fn render_directive(&self, _: &mut BuildCx<'_>, block: &RenderBlock) -> El {
        let app = self.app;
        let render_view = self.render_view;
        let thread = Arc::clone(&self.thread);
        let reference = block.clone();
        let fallback = block.clone();
        col().w(rel(1.0)).min_w(0).child(keyed_by(
            "view-directive",
            move |r| parse_directive(r, &reference),
            move |b, parsed| match parsed {
                Some(ParsedDirective::Card(directive)) => render_view(b, app, &thread, directive),
                Some(ParsedDirective::Callout { tone, title, body }) => {
                    let mut callout =
                        crate::design::transcript::InlineCallout::new(*tone, body.clone());
                    if let Some(title) = title {
                        callout = callout.title(title.clone());
                    }
                    callout.build()
                }
                Some(ParsedDirective::Details { title, body }) => {
                    let open = b.signal(false);
                    let title = title.clone();
                    let body = body.clone();
                    col().w(rel(1.0)).min_w(0.0).child(keyed_by(
                        "inline-details-open",
                        move |r| r.get(open),
                        move |_, &expanded| {
                            crate::design::transcript::InlineDetails::new(title.clone())
                                .expanded(expanded)
                                .on_press(move |w| w.update(open, |v| *v = !*v))
                                .body(
                                    text(body.clone())
                                        .text_size(12.5)
                                        .line_height(LineHeight::Relative(1.50))
                                        .text_color(ColorToken::TextMuted),
                                )
                                .build()
                        },
                    ))
                }
                Some(ParsedDirective::InlineArtifact { title, subtitle }) => {
                    crate::design::transcript::artifact_document_chip(
                        title.clone(),
                        subtitle.clone(),
                        None,
                        None,
                    )
                }
                None => default_directive(&fallback),
            },
        ))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum ParsedDirective {
    Card(DirectiveRef),
    Callout {
        tone: crate::design::transcript::CalloutTone,
        title: Option<String>,
        body: String,
    },
    Details {
        title: String,
        body: String,
    },
    InlineArtifact {
        title: String,
        subtitle: String,
    },
}

fn attr_value<'a>(attrs: &'a [(String, String)], keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|wanted| {
        attrs
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(wanted))
            .map(|(_, v)| v.as_str())
    })
}

fn parse_directive(r: &mut ReadCx<'_>, block: &RenderBlock) -> Option<ParsedDirective> {
    let ast = block.read(r)?;
    let Kind::Directive {
        name,
        attrs,
        body,
        is_complete,
    } = &ast.kind
    else {
        return None;
    };
    if let Some(card) = CardRef::from_directive(name, attrs) {
        return match card {
            CardRef::BlockView(id) => Some(ParsedDirective::Card(DirectiveRef::View(id))),
            CardRef::BlockArtifact(id) => Some(ParsedDirective::Card(DirectiveRef::Artifact(id))),
            _ => None,
        };
    }
    let trimmed = body.trim().to_owned();
    match name.as_str() {
        "callout" => {
            let tone = match attr_value(attrs, &["tone", "kind", "type"]) {
                Some("warning" | "warn" | "caution") => {
                    crate::design::transcript::CalloutTone::Warning
                }
                Some("tip" | "success") => crate::design::transcript::CalloutTone::Tip,
                _ => crate::design::transcript::CalloutTone::Note,
            };
            let title = attr_value(attrs, &["title", "label"])
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            Some(ParsedDirective::Callout {
                tone,
                title,
                body: trimmed,
            })
        }
        "details" => {
            let title = attr_value(attrs, &["summary", "title", "label"])
                .filter(|s| !s.is_empty())
                .unwrap_or("Details")
                .to_owned();
            Some(ParsedDirective::Details {
                title,
                body: trimmed,
            })
        }
        "artifact" => {
            let title = attr_value(attrs, &["title", "name"])
                .filter(|s| !s.is_empty())
                .unwrap_or("Artifact")
                .to_owned();
            let subtitle = attr_value(attrs, &["subtitle", "kind", "meta"])
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| {
                    if *is_complete {
                        "Markdown".into()
                    } else {
                        "Writing…".into()
                    }
                });
            Some(ParsedDirective::InlineArtifact { title, subtitle })
        }
        _ => None,
    }
}

fn link_pill_content(
    r: &mut ReadCx<'_>,
    app: App,
    thread: &str,
    url: &str,
) -> Option<LinkPillContent> {
    let (label, glyph) = match CardRef::from_url(url) {
        Some(CardRef::InlineView(id)) => {
            let thread = app.data.thread(r, thread)?;
            let view = thread.views.get(&id)?;
            (view.title.as_str().into(), view_kind_glyph(view.kind()))
        }
        Some(CardRef::Thread(id)) => (
            r.with_row(app.data.summaries, &id, |row| {
                row.map(|summary| Arc::<str>::from(summary.title.as_str()))
            })?,
            icons::CHAT_CIRCLE,
        ),
        _ if url.starts_with(FILE_SCHEME) => {
            let (path, anchor) = workspace_file(url, None)?;
            let name = path.rsplit('/').next()?;
            let label = match anchor {
                ViewAnchor::Lines { start, end } if start == end => format!("{name}:{start}"),
                ViewAnchor::Lines { start, end } => format!("{name}:{start}–{end}"),
                _ => name.to_owned(),
            };
            (label.into(), icons::FILE_CODE)
        }
        _ => return None,
    };
    Some(LinkPillContent {
        label: Some(label),
        icon: Some(glyph.into()),
        tint: Some(ColorToken::TextMuted.into()),
    })
}

fn recognize_workspace_path(path: &str) -> Option<String> {
    workspace_file(path, None)?;
    Some(format!("{FILE_SCHEME}{path}"))
}

fn activate_link(
    w: &mut WriteCx<'_>,
    app: App,
    thread: &str,
    promote: &impl Fn(&mut WriteCx<'_>, &str, &PeekTarget),
    event: &LinkEvent,
) -> bool {
    if event.kind != LinkEventKind::Press {
        return false;
    }
    if event.href.chars().any(char::is_control) {
        return true;
    }
    let url = event.href.trim();
    if url.split_once("://").is_some_and(|(scheme, host)| {
        !host.is_empty()
            && (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
    }) {
        return false;
    }

    let target = match CardRef::from_url(url) {
        Some(CardRef::InlineView(id)) => Some(PeekTarget::View(id)),
        Some(CardRef::Thread(id)) => {
            app.select(w, &id);
            return true;
        }
        _ => w
            .read(|r| {
                let workspace = app.data.workspace(r, thread)?;
                let (_, checkout) = workspace.select_checkout(app.local_device(r))?;
                r.with(app.workspace_info, |workspaces| {
                    let root = workspaces
                        .get(thread)
                        .and_then(|info| info.root.as_deref())
                        .unwrap_or(&checkout.root_path);
                    workspace_file(url, Some(Path::new(root)))
                })
            })
            .map(|(path, anchor)| PeekTarget::File { path, anchor }),
    };
    let Some(target) = target else {
        return true;
    };
    let open_in_panel = event
        .modifiers
        .intersects(Modifiers::META | Modifiers::CTRL);
    if open_in_panel {
        promote(w, thread, &target);
        w.set_if_changed(app.layout.peek, None);
    } else {
        w.set_if_changed(app.layout.peek, Some(target));
    }
    true
}

fn workspace_file(url: &str, root: Option<&Path>) -> Option<(String, ViewAnchor)> {
    let (url, relative_to) = match url.strip_prefix(FILE_SCHEME) {
        Some(path) => (path, None),
        None => match url.split_once("://") {
            Some((scheme, rest)) if scheme.eq_ignore_ascii_case("file") => {
                let (authority, path) = rest.split_at(rest.find('/')?);
                if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
                    return None;
                }
                (path, Some(root?))
            }
            Some(_) => return None,
            None => (url, None),
        },
    };
    let (path, anchor) = file_anchor(url)?;
    if path.contains('?') {
        return None;
    }

    let decoded = decode_path(path)?;
    let path = Path::new(&decoded);
    let relative = match relative_to {
        Some(root) => path.strip_prefix(root).ok()?,
        None => path.strip_prefix(".").unwrap_or(path),
    };
    let path = relative.to_str()?;
    if path.is_empty()
        || path.starts_with("~/")
        || path.contains([':', '\\'])
        || path.chars().any(char::is_control)
        || !relative
            .components()
            .all(|part| matches!(part, Component::Normal(name) if name != ".git"))
    {
        return None;
    }
    Some((path.to_owned(), anchor))
}

fn file_anchor(url: &str) -> Option<(&str, ViewAnchor)> {
    if let Some((path, fragment)) = url.split_once('#') {
        let (start, end) = fragment.split_once('-').unwrap_or((fragment, fragment));
        let start = positive_number(start.strip_prefix('L').unwrap_or(start))?;
        let end = positive_number(end.strip_prefix('L').unwrap_or(end))?;
        return (start <= end).then_some((path, ViewAnchor::Lines { start, end }));
    }
    let mut fields = url.splitn(3, ':');
    let path = fields.next()?;
    let Some(line) = fields.next() else {
        return Some((path, ViewAnchor::Whole));
    };
    let line = positive_number(line)?;
    if let Some(column) = fields.next() {
        positive_number(column)?;
    }
    Some((
        path,
        ViewAnchor::Lines {
            start: line,
            end: line,
        },
    ))
}

fn positive_number(text: &str) -> Option<u64> {
    if !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok().filter(|number| *number > 0)
}

fn decode_path(path: &str) -> Option<String> {
    let mut source = path.bytes();
    let mut decoded = Vec::with_capacity(path.len());
    while let Some(byte) = source.next() {
        if byte == b'%' {
            let high = char::from(source.next()?).to_digit(16)?;
            let low = char::from(source.next()?).to_digit(16)?;
            decoded.push((high * 16 + low) as u8);
        } else {
            decoded.push(byte);
        }
    }
    String::from_utf8(decoded).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_file_links_decode_paths_and_select_lines() {
        let root = Path::new("/work/project");
        for (url, path, start, end) in [
            ("src/lib.rs:42", "src/lib.rs", 42, 42),
            ("octoii-file://src/lib.rs:42:8", "src/lib.rs", 42, 42),
            ("octoii-file://./Cargo.toml#L10-L20", "Cargo.toml", 10, 20),
            ("./src/lib.rs#L2-L4", "src/lib.rs", 2, 4),
            ("file:///work/project/a%20b.rs#L8", "a b.rs", 8, 8),
        ] {
            assert_eq!(
                workspace_file(url, Some(root)),
                Some((path.into(), ViewAnchor::Lines { start, end })),
                "{url}"
            );
        }
        assert_eq!(
            workspace_file("README.md", Some(root)),
            Some(("README.md".into(), ViewAnchor::Whole))
        );
    }

    #[test]
    fn workspace_file_links_reject_paths_outside_the_scope() {
        let root = Path::new("/work/project");
        for url in [
            "file:///work/project2/file.rs",
            "file://example.com/work/project/file.rs",
            "file:///work/project/%2e%2e/file.rs",
            "src/%2e%2E/%2e%2e/file.rs",
            "octoii-file://src/%2e%2e/file.rs",
            "octoii-file:///work/project/file.rs",
            "/work/project/file.rs",
            "//example.com/file.rs",
            ".git/config",
            "src/%00file.rs",
            "src/%GGfile.rs",
            "src/lib.rs#L0",
            "src/lib.rs#L4-L2",
            "custom:command",
        ] {
            assert_eq!(workspace_file(url, Some(root)), None, "{url}");
        }
    }

    #[test]
    fn recognizes_workspace_paths_as_private_links() {
        let source = "See src/lib.rs, src/lib.rs:42, ./Cargo.toml, ./Cargo.toml#L10-L20, \
                      src/lib.rs#L12-L30, src/lib.rs#L12-30, ../private.txt, /work/private.txt and \
                      https://example.test/src/lib.rs#L12-L30.";
        let links = TextRecognizer::new()
            .file_paths(recognize_workspace_path)
            .recognize(source);
        let expected = [
            ("src/lib.rs", "src/lib.rs", ViewAnchor::Whole),
            (
                "src/lib.rs:42",
                "src/lib.rs",
                ViewAnchor::Lines { start: 42, end: 42 },
            ),
            ("./Cargo.toml", "Cargo.toml", ViewAnchor::Whole),
            (
                "./Cargo.toml#L10-L20",
                "Cargo.toml",
                ViewAnchor::Lines { start: 10, end: 20 },
            ),
            (
                "src/lib.rs#L12-L30",
                "src/lib.rs",
                ViewAnchor::Lines { start: 12, end: 30 },
            ),
            (
                "src/lib.rs#L12-30",
                "src/lib.rs",
                ViewAnchor::Lines { start: 12, end: 30 },
            ),
        ];
        assert_eq!(links.len(), expected.len());
        for (link, (candidate, path, anchor)) in links.iter().zip(expected) {
            assert_eq!(&source[link.range.clone()], candidate);
            assert_eq!(link.url.as_ref(), format!("{FILE_SCHEME}{candidate}"));
            assert_eq!(workspace_file(&link.url, None), Some((path.into(), anchor)));
        }
    }
}
