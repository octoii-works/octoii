use std::{
    path::{Component, Path},
    rc::Rc,
    sync::{Arc, LazyLock},
};

use octara::prelude::*;
use octara_icons as icons;
use octara_markdown::{
    Block, CodeBlockStyle, HeadingStyle, InlineCodeStyle, Kind, LinkHandler, LinkPillContent,
    LinkVariantRule, LinkVariantRules, MarkdownRenderer, MarkdownTheme, ParseOptions, RenderBlock,
    StreamingEffects, TextRecognizer, default_directive, default_paragraph,
};
use octoii_core::view::{
    CardRef, FILE_SCHEME, THREAD_SCHEME, VIEW_SCHEME, ViewAnchor, ViewEvidence, ViewKind, ViewRef,
};

use crate::{
    App,
    design::{
        code::{live_fence, static_fence},
        keyed_by,
    },
    theme::{ThemeSettings, WELL},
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

pub fn view_kind_glyph(kind: ViewKind) -> icons::LucideIcon {
    match kind {
        ViewKind::Diff => icons::FILE_DIFF,
        ViewKind::File => icons::FILE_CODE,
        ViewKind::Terminal => icons::SQUARE_TERMINAL,
        ViewKind::Browser => icons::GLOBE,
        ViewKind::Artifact => icons::PACKAGE,
        ViewKind::Surface => icons::PANEL_TOP,
    }
}

type ViewRenderer = fn(&mut BuildCx<'_>, App, &str, &str) -> El;
type Promote = dyn Fn(&mut WriteCx<'_>, &str, &PeekTarget);

/// Shared Markdown presentation computed once on `App` so mounted message rows
/// read one `O(1)` memo and update in place without tearing down Markdown blocks.
#[derive(Clone, Copy, PartialEq)]
pub struct ProseTheme {
    pub code_size: f32,
    pub theme: MarkdownTheme,
}

pub fn compute_theme(theme: Store<ThemeSettings>) -> impl Fn(&mut ReadCx<'_>) -> ProseTheme {
    move |r| {
        let body_size = f32::from(r.get(theme.content_font_size()));
        let code_size = f32::from(r.get(theme.code_font_size()));
        let h1 = (body_size + 0.5).min(14.5);
        let h_minor = (body_size - 0.5).max(12.0);
        let heading = |size: f32, weight: FontWeight, top: f32| HeadingStyle {
            size: size.into(),
            weight,
            line_height: LineHeight::Relative(1.25),
            color: None,
            top_spacing: px(top),
            bottom_spacing: px(0.0),
            border_bottom: None,
        };
        let markdown = MarkdownTheme {
            block_gap: px(10.0),
            tight_list_gap: px(4.0),
            loose_list_gap: px(6.0),
            text_color: ColorToken::Text.into(),
            text_size: body_size.into(),
            line_height: Some(LineHeight::Relative(1.55)),
            headings: [
                heading(h1, 650, 10.0),
                heading(body_size, 600, 8.0),
                heading(body_size, 600, 6.0),
                heading(h_minor, 600, 4.0),
                heading(h_minor, 550, 4.0),
                heading(h_minor, 550, 4.0),
            ],
            inline_code: InlineCodeStyle {
                background: Some(ColorToken::Background.mix(ColorToken::Text, 0.032)),
                text_color: Some(ColorToken::Text.mix(ColorToken::TextMuted, 0.15)),
                border_color: None,
                radius: 3.5,
                padding_x: 3.0,
                padding_y: 1.0,
                font_size: Some(code_size),
            },
            code_block: CodeBlockStyle {
                background: WELL.into(),
                header_background: WELL.into(),
                border_color: Color::TRANSPARENT.into(),
                font_size: code_size.into(),
                ..CodeBlockStyle::default()
            },
            ..MarkdownTheme::chat()
        };
        ProseTheme {
            code_size,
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
    render_view: ViewRenderer,
    promote: impl Fn(&mut WriteCx<'_>, &str, &PeekTarget) + 'static,
) {
    let thread: Arc<str> = thread.into();
    let link_thread = Arc::clone(&thread);
    let presentation = Rc::new(ThreadProse {
        app,
        thread,
        link: Box::new(move |w, event| activate_link(w, app, &link_thread, &promote, event)),
        render_view,
    });
    #[allow(clippy::arc_with_non_send_sync)]
    let static_prose = Arc::new(ProseRenderer {
        presentation: Rc::clone(&presentation),
        source: ProseSource::Static,
    });
    #[allow(clippy::arc_with_non_send_sync)]
    let live = Arc::new(ProseRenderer {
        presentation,
        source: ProseSource::Live,
    });
    b.provide::<Arc<dyn MarkdownRenderer>>(static_prose);
    b.provide(LiveProse(live));
}

static PILL_RULES: LazyLock<LinkVariantRules> = LazyLock::new(|| {
    let pill_style = Span {
        color: Some(ColorToken::Accent.into()),
        background: Some(ColorToken::Background.mix(ColorToken::Accent, 0.09)),
        radius: Some(10.0),
        padding_x: Some(5.0),
        padding_y: Some(1.0),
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

pub fn provide_live(b: &mut BuildCx<'_>) {
    let live = b.context::<LiveProse>().expect("thread prose");
    b.provide(live.0);
}

#[derive(Clone)]
struct LiveProse(Arc<dyn MarkdownRenderer>);

struct ThreadProse {
    app: App,
    thread: Arc<str>,
    link: Box<LinkHandler>,
    render_view: ViewRenderer,
}

enum ProseSource {
    Static,
    Live,
}

struct ProseRenderer {
    presentation: Rc<ThreadProse>,
    source: ProseSource,
}

impl MarkdownRenderer for ProseRenderer {
    fn theme(&self, r: &mut ReadCx<'_>) -> MarkdownTheme {
        r.with(self.presentation.app.appearance.prose_theme, |prose| {
            prose.theme
        })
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
        link_pill_content(r, self.presentation.app, &self.presentation.thread, url)
    }

    fn on_link(&self) -> Option<&LinkHandler> {
        Some(&*self.presentation.link)
    }

    fn streaming_effects(&self, r: &mut ReadCx<'_>) -> StreamingEffects {
        if r.get(self.presentation.app.appearance.reduce_motion) {
            StreamingEffects::None
        } else {
            StreamingEffects::Fade {
                duration_secs: 0.14,
            }
        }
    }

    fn render_paragraph(&self, b: &mut BuildCx<'_>, block: &RenderBlock) -> El {
        if matches!(self.source, ProseSource::Static)
            && let Some(ast) = b.read(|r| block.read(r))
            && let Some(plain) = plain_paragraph(&ast)
        {
            // Committed source is immutable within this document. Keep its block keys for
            // selection and source copy while the paragraph inherits the document's theme.
            return text(plain).role(Role::Paragraph);
        }
        default_paragraph(b, block)
    }

    fn render_code_block(&self, b: &mut BuildCx<'_>, block: &RenderBlock) -> El {
        let app = self.presentation.app;
        match self.source {
            ProseSource::Static => {
                let Some(ast) = b.read(|r| block.read(r)) else {
                    return el();
                };
                static_fence(b, app, ast)
            }
            ProseSource::Live => live_fence(b, app, block),
        }
    }

    fn render_directive(&self, b: &mut BuildCx<'_>, block: &RenderBlock) -> El {
        let app = self.presentation.app;
        let render_view = self.presentation.render_view;
        match self.source {
            ProseSource::Static => {
                if let Some(CardRef::BlockView(id)) = b.read(|r| directive_ref(r, block)) {
                    return render_view(b, app, &self.presentation.thread, &id);
                }
                default_directive(block)
            }
            ProseSource::Live => {
                let thread = Arc::clone(&self.presentation.thread);
                let reference = block.clone();
                let fallback = block.clone();
                col().min_w(0).child(keyed_by(
                    "view-directive",
                    move |r| directive_ref(r, &reference),
                    move |b, card| match card {
                        Some(CardRef::BlockView(id)) => render_view(b, app, &thread, id),
                        _ => default_directive(&fallback),
                    },
                ))
            }
        }
    }
}

fn plain_paragraph(block: &Block) -> Option<&str> {
    let Kind::Paragraph(inline) = &block.kind else {
        return None;
    };
    (inline.styles.is_empty() && WORKSPACE_PATHS.recognize(&inline.text).is_empty())
        .then_some(&inline.text)
}

fn directive_ref(r: &mut ReadCx<'_>, block: &RenderBlock) -> Option<CardRef> {
    let ast = block.read(r)?;
    let Kind::Directive { name, attrs, .. } = &ast.kind else {
        return None;
    };
    CardRef::from_directive(name, attrs)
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
            icons::MESSAGE_SQUARE,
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
        tint: Some(ColorToken::Accent.into()),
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
    promote: &Promote,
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
                r.with(app.workspace_info, |workspaces| {
                    let root = workspaces
                        .get(thread)
                        .and_then(|info| info.root.as_deref())
                        .unwrap_or(&workspace.root_path);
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
    fn plain_paragraph_keeps_formatting_and_link_actions_on_the_markdown_path() {
        let mut document = octara_markdown::DocumentStore::new(false, parse_options());
        for (source, expected) in [
            ("Review the result.\n\n", Some("Review the result.")),
            ("See src/lib.rs:42.", None),
            ("[Review](octoii-view://review)", None),
            ("Review **all** results.", None),
            ("Formula $x^2$.", None),
            ("Read ||spoiler|| first.", None),
        ] {
            document.update(source);
            let [block] = document.blocks() else {
                panic!("expected a paragraph for {source:?}");
            };
            assert_eq!(plain_paragraph(block), expected, "{source}");
        }
    }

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
