//! Source highlighting for file previews and Markdown code fences.

use std::{
    borrow::Cow,
    sync::{Arc, LazyLock},
};

use octara::{prelude::*, view::Rich};
use octara_markdown::{BuiltinHighlighter, CodeHighlighter};

pub const SOURCE_PREVIEW_BYTES: usize = 64 * 1024;
static HIGHLIGHTER: LazyLock<BuiltinHighlighter> = LazyLock::new(BuiltinHighlighter::default);
static FENCE_HIGHLIGHTER: LazyLock<Arc<dyn CodeHighlighter>> =
    LazyLock::new(|| Arc::new(FenceHighlighter));

struct FenceHighlighter;

impl CodeHighlighter for FenceHighlighter {
    fn highlight(&self, language: &str, source: &str) -> Option<Vec<Rich>> {
        if source.len() > SOURCE_PREVIEW_BYTES {
            return Some(source.split('\n').map(Rich::from).collect());
        }
        paint_source(source, fence_language(language))
    }
}

pub(crate) fn provide_fence_highlighter(b: &mut BuildCx<'_>) {
    b.provide(Arc::clone(&FENCE_HIGHLIGHTER));
}

pub fn source_language(path: &str) -> &str {
    let name = path.rsplit('/').next().unwrap_or(path);
    match name {
        ".bashrc" | ".bash_profile" | ".zshrc" | ".zprofile" => "sh",
        _ => fence_language(
            name.rsplit_once('.')
                .map(|(_, ext)| ext)
                .unwrap_or_default(),
        ),
    }
}

pub fn paint_source(source: &str, language: &str) -> Option<Vec<Rich>> {
    if source.len() > SOURCE_PREVIEW_BYTES || language.is_empty() {
        return None;
    }
    HIGHLIGHTER.highlight(language, source)
}

fn paint_display_lines(source: &str, language: &str) -> Option<Vec<Rich>> {
    if source.len() > SOURCE_PREVIEW_BYTES || language.is_empty() || source.is_empty() {
        return None;
    }
    let normalized = if source.as_bytes().windows(2).any(|pair| pair == b"\r\n") {
        Cow::Owned(source.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(source)
    };
    let mut lines = paint_source(&normalized, language)?;
    if source.ends_with('\n') {
        lines.pop();
    }
    Some(lines)
}

pub fn source_lines(source: &str, language: &str) -> Vec<Rich> {
    paint_display_lines(source, language)
        .unwrap_or_else(|| source.lines().map(Rich::from).collect())
}

fn fence_language(label: &str) -> &str {
    match label.trim() {
        "mts" | "cts" => "ts",
        "mjs" | "cjs" => "js",
        "pyi" | "python3" => "py",
        "fish" | "ksh" | "shellscript" => "sh",
        language => language,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octara_inspect::driver::HeadlessDriver;

    #[test]
    fn markdown_uses_prefetched_highlights_for_fences() {
        use octara_markdown::{
            DocumentCache, DocumentPrefetch, MarkdownTheme, ParseOptions, markdown_block,
        };

        let mut driver = HeadlessDriver::default();
        let cache = DocumentCache::default();
        let scoped_cache = cache.clone();
        driver
            .app_mut()
            .open_window(WindowOptions::default(), move |b| {
                b.provide(scoped_cache.clone());
                provide_fence_highlighter(b);
                let prefetch = DocumentPrefetch::for_build(
                    b,
                    MarkdownTheme::document(),
                    ParseOptions::default(),
                );
                let document = prefetch.prepare("```mts\nconst x = '月 🌙';\n```");
                let block = document.block(0);
                markdown_block(b, move |_| block.clone())
            })
            .unwrap();

        let stats = cache.stats();
        assert_eq!(stats.highlights, 1);
        assert!(stats.highlight_hits > 0);
    }

    #[test]
    fn markdown_stream_keeps_mounted_fence_rows() {
        use octara_markdown::{MarkdownRenderer, RenderBlock, default_code_block, markdown_with};

        struct FenceRenderer;

        impl MarkdownRenderer for FenceRenderer {
            fn render_code_block(&self, b: &mut BuildCx<'_>, block: &RenderBlock) -> El {
                default_code_block(b, block).test_id("fence")
            }
        }

        let mut driver = HeadlessDriver::default();
        let app = driver.app_mut();
        let buffer = app
            .build(|b| b.text_buffer("```rust\nlet α = 1;\nlet β = "))
            .unwrap();
        let window = app
            .open_window(WindowOptions::default(), move |b| {
                provide_fence_highlighter(b);
                markdown_with(b, buffer, FenceRenderer)
            })
            .unwrap();
        let read_line = |app: &octara::App, source: &str| {
            let tree = app.runtime().window(window).unwrap().tree();
            tree.subtree(tree.test_ids("fence")[0])
                .find_map(|node| {
                    let text = tree.text(node)?;
                    (text.text.as_ref() == source).then_some((node, text.text_rev))
                })
                .expect("streamed code line")
        };
        let first = read_line(app, "let α = 1;");
        let second = read_line(app, "let β = ");

        app.update(|w| w.append_text(buffer, "\"月 🌙\";\n終"))
            .unwrap();
        assert_eq!(read_line(app, "let α = 1;"), first);
        assert_eq!(read_line(app, "let β = \"月 🌙\";").0, second.0);
        read_line(app, "終");

        app.update(|w| {
            w.splice_text(
                buffer,
                TextBufferEdit::Splice {
                    range: 3..7,
                    insert: "python".into(),
                },
            )
        })
        .unwrap();
        let repainted = read_line(app, "let α = 1;");
        assert_eq!(repainted.0, first.0);
        assert_ne!(repainted.1, first.1);
    }

    #[test]
    fn scoped_fence_highlighter_preserves_aliases_and_the_byte_limit() {
        let mut exact = String::from("let 項目 = 1;\n//");
        exact.push_str(&"x".repeat(SOURCE_PREVIEW_BYTES - exact.len()));
        let over = format!("{exact}🌙");

        for (language, source) in [("mts", "const x = 1;"), ("rust", exact.as_str())] {
            let lines = FENCE_HIGHLIGHTER.highlight(language, source).unwrap();
            assert!(lines.iter().map(Rich::as_str).eq(source.split('\n')));
            assert_ne!(lines[0], Rich::from(source.lines().next().unwrap()));
        }
        let plain = FENCE_HIGHLIGHTER.highlight("rust", &over).unwrap();
        assert_eq!(plain, over.split('\n').map(Rich::from).collect::<Vec<_>>());
    }
}
