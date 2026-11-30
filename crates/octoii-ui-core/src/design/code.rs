//! Source highlighting and display for file previews, Markdown fences, and tool payloads.

use std::{
    borrow::Cow,
    ops::Range,
    sync::{Arc, LazyLock},
    time::Duration,
};

use octara::{prelude::*, view::Rich};
use octara_icons as icons;
use octara_kit::button;
use octara_markdown::{BuiltinHighlighter, CodeHighlighter};

use crate::{
    App,
    design::tokens::{RADIUS_MD, RADIUS_SM, SPACE_1, SPACE_2, SPACE_3},
    theme::WELL,
};

pub const SOURCE_PREVIEW_BYTES: usize = 64 * 1024;
static HIGHLIGHTER: LazyLock<BuiltinHighlighter> = LazyLock::new(BuiltinHighlighter::default);
static FENCE_HIGHLIGHTER: LazyLock<Arc<dyn CodeHighlighter>> =
    LazyLock::new(|| Arc::new(FenceHighlighter));

struct FenceHighlighter;

impl CodeHighlighter for FenceHighlighter {
    fn highlight(&self, language: &str, source: &str) -> Option<Vec<Rich>> {
        if source.len() > SOURCE_PREVIEW_BYTES {
            // The Markdown renderer uses its built-in scanner if a highlighter returns None.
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
    // Octara's highlighter splits on LF. File readers and code rows use
    // str::lines, which excludes the CR in a CRLF and the final empty row.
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

/// Tool payloads up to 40 lines shrink-wrap cleanly; larger outputs virtualize.
const VIRTUAL_LINE_THRESHOLD: usize = 40;

#[derive(Clone, Copy)]
pub enum CodeTone {
    Neutral,
    Error,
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

/// Borderless, lightweight payload section for expanded tool inputs and outputs.
pub fn tool_payload_card(
    b: &mut BuildCx<'_>,
    app: App,
    label: impl Into<String>,
    source: String,
    language: &str,
    tone: CodeTone,
    test_id: String,
) -> El {
    let label = label.into();
    let source = Arc::new(source);
    let copy_source = source.clone();
    let header = code_header(b, label, tone, move |_| (*copy_source).clone()).h(24.0);
    let body = col()
        .w(rel(1.0))
        .min_w(0.0)
        .rounded(RADIUS_SM)
        .bg(match tone {
            CodeTone::Neutral => ColorToken::Background.mix(WELL, 0.72),
            CodeTone::Error => ColorToken::Background.mix(ColorToken::Danger, 0.10),
        })
        .scroll_policy(ScrollPolicy {
            axes: ScrollAxes::Y,
            ..ScrollPolicy::default()
        })
        .px(10.0)
        .py(SPACE_2)
        .selectable(true)
        .text_family(FontFamilyToken::Mono)
        .line_height(LineHeight::Relative(1.5))
        .style_with(move |r, style| {
            let size = r.get(app.appearance.theme.code_font_size());
            style.text_size(f32::from(size))
        })
        .text_wrap(TextWrap::Words);
    let body = payload_body(b, body, source, language);

    col()
        .test_id(test_id)
        .w(rel(1.0))
        .min_w(0.0)
        .gap(SPACE_1)
        .child(header)
        .child(body)
}

fn payload_body(b: &mut BuildCx<'_>, body: El, source: Arc<String>, language: &str) -> El {
    if line_ranges(&source)
        .take(VIRTUAL_LINE_THRESHOLD + 1)
        .count()
        <= VIRTUAL_LINE_THRESHOLD
    {
        return body
            .max_h(240.0)
            .children(source_lines(&source, language).into_iter().map(text));
    }
    let lines = b.list_from(line_ranges(&source).enumerate());
    let painted = paint_display_lines(&source, language);
    let render_row =
        move |b: &mut BuildCx<'_>, &index: &usize, line: RowSignal<Range<usize>>| match &painted {
            Some(painted) => text(painted[index].clone()),
            None => b.read(|r| r.with(line, |range| text(&source[range.clone()]))),
        };
    body.h(240.0).child(virtual_each(
        lines,
        VirtualOptions {
            estimated_row_height: 18.0,
            ..VirtualOptions::default()
        },
        render_row,
    ))
}

fn line_ranges(source: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    source.split_inclusive('\n').scan(0, |offset, raw| {
        let start = *offset;
        *offset += raw.len();
        let visible = match raw.strip_suffix('\n') {
            Some(line) => line.strip_suffix('\r').unwrap_or(line),
            None => raw,
        };
        Some(start..start + visible.len())
    })
}

pub fn code_block(app: App, source: String) -> El {
    text(source)
        .w(rel(1.0))
        .px(SPACE_3)
        .py(SPACE_2)
        .rounded(RADIUS_MD)
        .bg(WELL)
        .text_family(FontFamilyToken::Mono)
        .style_with(move |r, style| {
            let size = r.get(app.appearance.theme.code_font_size());
            style.text_size(f32::from(size))
        })
        .text_wrap(TextWrap::Words)
}

fn code_header(
    b: &mut BuildCx<'_>,
    label: impl IntoText,
    tone: CodeTone,
    read_text: impl Fn(&mut WriteCx<'_>) -> String + 'static,
) -> El {
    let copied = b.signal(false);
    let scope = b.scope();
    row()
        .select_none()
        .align(AlignItems::Center)
        .justify(JustifyContent::SpaceBetween)
        .gap(SPACE_2)
        .child(
            text(label)
                .text_size(11.0)
                .text_weight(500)
                .text_color(match tone {
                    CodeTone::Neutral => ColorToken::TextMuted.alpha(0.85),
                    CodeTone::Error => ColorToken::Danger.into(),
                }),
        )
        .child(
            button("")
                .sm()
                .ghost()
                .build()
                .child(el().child(keyed(
                    move |r| r.get(copied),
                    move |_, is_copied| {
                        let (glyph, color) = if *is_copied {
                            (icons::CHECK, ColorToken::Success)
                        } else {
                            (icons::COPY, ColorToken::TextMuted)
                        };
                        icon(glyph.into())
                            .size(13.0)
                            .text_color(color)
                            .a11y_hidden()
                    },
                )))
                .label("Copy code")
                .tooltip("Copy code")
                .size(24.0)
                .p(0.0)
                .justify(JustifyContent::Center)
                .align(AlignItems::Center)
                .rounded(6.0)
                .on_press(move |w| {
                    let text = read_text(w);
                    w.request_service(
                        ServiceRequest::WriteClipboard {
                            items: vec![ClipboardItem::Text(text)],
                        },
                        |_, _| {},
                    );
                    w.set(copied, true);
                    w.spawn_in(scope, "Reset copy indicator", move |task| async move {
                        task.sleep(Duration::from_millis(1400)).await;
                        task.write(|w| {
                            if w.is_scope_alive(scope) {
                                w.set(copied, false);
                            }
                        });
                    });
                }),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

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

    #[test]
    fn payload_ranges_match_rust_lines_for_unicode_and_partial_lines() {
        for source in ["", "\n", "\r\n", "\r", "\r\r\n", "\n初\r\n\t月 🌙\n\n未\r"] {
            assert!(
                line_ranges(source)
                    .map(|range| &source[range])
                    .eq(source.lines())
            );
        }
    }

    #[test]
    fn giant_payload_mounts_only_a_window_of_rows() {
        let mut driver = HeadlessDriver::default();
        let source = Arc::new("let 項目 = 42; 🌙\r\n".repeat(5_100) + "最後 🌙\r");
        let started = Instant::now();
        let window = driver
            .app_mut()
            .open_window(WindowOptions::default(), move |b| {
                payload_body(
                    b,
                    col()
                        .test_id("payload")
                        .w(520.0)
                        .scroll_policy(ScrollPolicy {
                            axes: ScrollAxes::Y,
                            ..ScrollPolicy::default()
                        }),
                    source,
                    "rust",
                )
            })
            .unwrap();
        let open_elapsed = started.elapsed();
        let initial = payload_text(&driver, window);
        assert_eq!(initial.first().copied(), Some("let 項目 = 42; 🌙"));
        assert!(initial.len() <= 32, "mounted {} rows", initial.len());
        assert!(!initial.contains(&"最後 🌙\r"));
        let initial_count = initial.len();

        let started = Instant::now();
        driver
            .app_mut()
            .update_window(window, |w| w.scroll_to_end("payload"))
            .unwrap();
        let scroll_elapsed = started.elapsed();
        let final_rows = payload_text(&driver, window);
        assert_eq!(final_rows.last().copied(), Some("最後 🌙\r"));
        assert!(final_rows.len() <= 32, "mounted {} rows", final_rows.len());
        eprintln!(
            "5,101-line tool output: {initial_count} mounted in {open_elapsed:?}, {} mounted after scrolling in {scroll_elapsed:?}",
            final_rows.len()
        );
    }

    fn payload_text(driver: &HeadlessDriver, window: WindowId) -> Vec<&str> {
        let tree = driver.app().runtime().window(window).unwrap().tree();
        tree.children(tree.test_ids("payload")[0])
            .iter()
            .filter_map(|&node| tree.text(node).map(|line| line.text.as_ref()))
            .collect()
    }
}
