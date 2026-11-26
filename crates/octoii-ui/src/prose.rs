use std::path::{Component, Path};

use octara::prelude::*;
use octara_kit::markdown::{
    CodeBlockStyle, HeadingStyle, InlineCodeStyle, IntoMarkdown, MarkdownOptions, MarkdownStyle,
    markdown_with,
};
use octoii_core::view::{CardRef, ViewAnchor};

use crate::{
    App,
    design::code::markdown_code_block,
    design::keyed_by,
    panel::{self, TabKey},
    syntax::{self, Language},
    theme::{ThemeSettings, ThemeVariant, WELL, mix},
};

/// Shared Markdown presentation computed once on `App` so mounted message rows
/// read one `O(1)` memo instead of recomputing `MarkdownStyle` per message.
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct ProseTheme {
    pub(crate) variant: ThemeVariant,
    pub(crate) code_size: f32,
    pub(crate) style: MarkdownStyle,
}

pub(crate) fn theme_memo(
    b: &mut BuildCx<'_>,
    theme: Signal<ThemeSettings>,
    system: Signal<ThemeVariant>,
) -> Memo<ProseTheme> {
    b.memo(move |r| {
        let system = r.get(system);
        r.with(theme, |theme| {
            let palette = theme.active(system);
            let surface = palette.color(ColorToken::Background);
            let ink_color = palette.color(ColorToken::Text);
            let muted_color = palette.color(ColorToken::TextMuted);
            let ink = ink_color.into();
            let inline_bg = mix(surface, ink_color, 0.032);
            let inline_ink = mix(ink_color, muted_color, 0.15);
            let body_size = f32::from(theme.content_font_size);
            let code_size = f32::from(theme.code_font_size);
            // Keep headings calm and proportional to chat prose: H1 caps at 14.5px at default 14px.
            let h1 = (body_size + 0.5).min(14.5_f32.max(body_size));
            let h2 = body_size;
            let h3 = body_size;
            let h_minor = (body_size - 0.5).max(12.0);
            let style = MarkdownStyle {
                block_gap: px(10.0),
                list_gap: px(4.0),
                text_color: ink,
                text_size: body_size.into(),
                line_height: Some(LineHeight::Relative(1.55)),
                headings: [
                    HeadingStyle {
                        size: h1.into(),
                        weight: 650,
                        top_spacing: px(10.0),
                    },
                    HeadingStyle {
                        size: h2.into(),
                        weight: 600,
                        top_spacing: px(8.0),
                    },
                    HeadingStyle {
                        size: h3.into(),
                        weight: 600,
                        top_spacing: px(6.0),
                    },
                    HeadingStyle {
                        size: h_minor.into(),
                        weight: 600,
                        top_spacing: px(4.0),
                    },
                    HeadingStyle {
                        size: h_minor.into(),
                        weight: 550,
                        top_spacing: px(4.0),
                    },
                    HeadingStyle {
                        size: h_minor.into(),
                        weight: 550,
                        top_spacing: px(4.0),
                    },
                ],
                inline_code: InlineCodeStyle {
                    background: Some(inline_bg.into()),
                    text_color: Some(inline_ink.into()),
                    border_color: None,
                    radius: 3.0,
                    padding_x: 2.5,
                    font_size: Some(code_size),
                },
                code_block: CodeBlockStyle {
                    background: palette.color(WELL).into(),
                    header_background: palette.color(WELL).into(),
                    border_color: Color::TRANSPARENT.into(),
                    font_size: code_size.into(),
                    ..CodeBlockStyle::default()
                },
                ..MarkdownStyle::default()
            };
            ProseTheme {
                variant: palette.variant,
                code_size,
                style,
            }
        })
    })
}

pub(crate) fn render(b: &mut BuildCx<'_>, app: App, thread: &str, source: impl IntoMarkdown) -> El {
    use octara_kit::markdown::Source;

    match source.into_markdown() {
        Source::Text(text) => themed(app, thread, text),
        Source::Buffer(buffer) => themed(app, thread, buffer),
        Source::Dyn(read) => {
            let text = b.memo(read);
            themed(app, thread, move |r: &mut ReadCx<'_>| r.get(text))
        }
    }
}

fn themed(app: App, thread: &str, source: impl IntoMarkdown + Clone + 'static) -> El {
    let thread = thread.to_owned();
    col().min_w(0.0).child(keyed_by(
        "prose-theme",
        move |r| r.get(app.appearance.prose_theme),
        move |b, prose_theme| {
            let ProseTheme {
                variant,
                code_size,
                style,
            } = *prose_theme;
            let thread = thread.clone();
            let options = MarkdownOptions::default()
                .with_style(style)
                .with_code_highlighter(move |info, code| {
                    syntax::highlight_lines(code, Language::from_fence(info), variant)
                })
                .with_render_code_block(move |b, lang, content| {
                    Some(markdown_code_block(
                        b, app, lang, content, variant, code_size,
                    ))
                })
                .with_on_link(move |w, url| activate_link(w, app, &thread, url));
            markdown_with(b, source.clone(), options).min_w(0.0)
        },
    ))
}

fn activate_link(w: &mut WriteCx<'_>, app: App, thread: &str, url: &str) -> bool {
    let url = url.trim();
    if url.chars().any(char::is_control) {
        return true;
    }
    if url.split_once("://").is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    }) {
        return false;
    }

    match url.parse::<CardRef>() {
        Ok(CardRef::InlineView(id) | CardRef::BlockView(id)) => {
            panel::open_view(w, &app, thread, &id);
        }
        Ok(CardRef::Thread(id)) => app.select(w, &id),
        Err(_) => {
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
