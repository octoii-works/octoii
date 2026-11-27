use std::path::{Component, Path};

use octara::{model::input::LinkEventKind, prelude::*};
use octara_markdown::{
    CodeBlockStyle, HeadingStyle, InlineCodeStyle, IntoMarkdown, LinkHandler, MarkdownRenderer,
    MarkdownTheme, ParseOptions, RenderBlock, markdown_with,
};
use octoii_core::view::{CardRef, ViewAnchor};

use crate::{
    App,
    design::code::markdown_code_block,
    panel::{self, TabKey},
    theme::{ThemeSettings, ThemeVariant, WELL},
};

/// Shared Markdown presentation computed once on `App` so mounted message rows
/// read one `O(1)` memo and update in place without tearing down Markdown blocks.
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct ProseTheme {
    pub(crate) variant: ThemeVariant,
    pub(crate) code_size: f32,
    pub(crate) theme: MarkdownTheme,
}

pub(crate) fn theme_memo(
    b: &mut BuildCx<'_>,
    theme: Signal<ThemeSettings>,
    system: Memo<ThemeVariant>,
) -> Memo<ProseTheme> {
    b.memo(move |r| {
        let system = r.get(system);
        r.with(theme, |theme| {
            let body_size = f32::from(theme.content_font_size);
            let code_size = f32::from(theme.code_font_size);
            // Keep headings calm and proportional to chat prose: H1 caps at 14.5px at default 14px.
            let h1 = (body_size + 0.5).min(14.5_f32.max(body_size));
            let h2 = body_size;
            let h3 = body_size;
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
                    heading(h2, 600, 8.0),
                    heading(h3, 600, 6.0),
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
                variant: theme.active(system).variant,
                code_size,
                theme: markdown,
            }
        })
    })
}

pub(crate) fn render(b: &mut BuildCx<'_>, app: App, thread: &str, source: impl IntoMarkdown) -> El {
    markdown_with(b, source, renderer(app, thread)).min_w(0.0)
}

pub(crate) fn parse_options() -> ParseOptions {
    ParseOptions {
        math: false,
        ..ParseOptions::default()
    }
}

pub(crate) struct ProseRenderer {
    app: App,
    link: Box<LinkHandler>,
}

pub(crate) fn renderer(app: App, thread: &str) -> ProseRenderer {
    let thread = thread.to_owned();
    ProseRenderer {
        app,
        link: Box::new(move |w, event| {
            matches!(event.kind, LinkEventKind::Press)
                && activate_link(w, app, &thread, &event.href)
        }),
    }
}

impl MarkdownRenderer for ProseRenderer {
    fn theme(&self, r: &mut ReadCx<'_>) -> MarkdownTheme {
        r.with(self.app.appearance.prose_theme, |prose| prose.theme)
    }

    fn parse_options(&self) -> ParseOptions {
        parse_options()
    }

    fn render_code_block(&self, b: &mut BuildCx<'_>, block: &RenderBlock) -> El {
        markdown_code_block(b, self.app, block)
    }

    fn on_link(&self) -> Option<&LinkHandler> {
        Some(self.link.as_ref())
    }
}

fn activate_link(w: &mut WriteCx<'_>, app: App, thread: &str, url: &str) -> bool {
    let card = CardRef::from_url(url);
    let url = url.trim();
    if url.chars().any(char::is_control) {
        return true;
    }
    if url.split_once("://").is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    }) {
        return false;
    }

    match card {
        Some(CardRef::InlineView(id) | CardRef::BlockView(id)) => {
            panel::open_view(w, &app, thread, &id);
        }
        Some(CardRef::Thread(id)) => app.select(w, &id),
        None => {
            let file = w.read(|r| {
                let workspace = app.data.workspace(r, thread)?;
                let root = r.with(app.workspace_info, |workspaces| {
                    workspaces.get(thread)?.root.clone()
                });
                workspace_file(
                    url,
                    Path::new(root.as_deref().unwrap_or(&workspace.root_path)),
                )
            });
            if let Some((path, anchor)) = file {
                app.layout.panel.set_file(w, thread, path);
                app.layout
                    .panel
                    .set_anchor(w, thread, TabKey::Files, anchor);
                panel::open_tab(w, app, thread, TabKey::Files);
            }
        }
    }
    true
}

fn workspace_file(url: &str, root: &Path) -> Option<(String, ViewAnchor)> {
    let (path, anchor) = match url.split_once('#') {
        Some((path, fragment)) => (path, line_range(fragment)?),
        None => match url.rsplit_once(':') {
            Some((path, line)) if line.bytes().all(|byte| byte.is_ascii_digit()) => {
                (path, line_range(line)?)
            }
            _ => (url, ViewAnchor::Whole),
        },
    };
    if path.contains('?') {
        return None;
    }

    let relative = match path.split_once("://") {
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("file") => {
            let slash = rest.find('/')?;
            let (authority, path) = rest.split_at(slash);
            if !authority.is_empty() && !authority.eq_ignore_ascii_case("localhost") {
                return None;
            }
            let path = decode_path(path)?;
            Path::new(&path).strip_prefix(root).ok()?.to_path_buf()
        }
        Some(_) => return None,
        None => {
            let path = decode_path(path)?;
            let path = Path::new(&path);
            path.strip_prefix(".").unwrap_or(path).to_path_buf()
        }
    };
    let path = relative.to_str()?;
    if path.is_empty()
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

fn line_range(fragment: &str) -> Option<ViewAnchor> {
    fn line(text: &str) -> Option<u64> {
        let text = text.strip_prefix('L').unwrap_or(text);
        if !text.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        text.parse().ok().filter(|line| *line > 0)
    }

    let (start, end) = fragment.split_once('-').unwrap_or((fragment, fragment));
    let (start, end) = (line(start)?, line(end)?);
    (start <= end).then_some(ViewAnchor::Lines { start, end })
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
            ("./src/lib.rs#L2-L4", "src/lib.rs", 2, 4),
            ("file:///work/project/a%20b.rs#L8", "a b.rs", 8, 8),
        ] {
            assert_eq!(
                workspace_file(url, root),
                Some((path.into(), ViewAnchor::Lines { start, end })),
                "{url}"
            );
        }
        assert_eq!(
            workspace_file("README.md", root),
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
            "/work/project/file.rs",
            "//example.com/file.rs",
            ".git/config",
            "src/%00file.rs",
            "src/%GGfile.rs",
            "src/lib.rs#L0",
            "src/lib.rs#L4-L2",
            "custom:command",
        ] {
            assert_eq!(workspace_file(url, root), None, "{url}");
        }
    }
}
