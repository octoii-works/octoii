//! Quiet syntax-highlighted code blocks for Markdown fences and expanded tool
//! payloads, with muted icon-first copy feedback.

use std::{
    borrow::Cow,
    ops::Range,
    sync::{Arc, LazyLock},
    time::Duration,
};

use octara::{prelude::*, view::Rich};
use octara_icons as icons;
use octara_kit::{ButtonVariant, Size, parts::button_part};
use octara_markdown::{Block, BuiltinHighlighter, CodeHighlighter, Kind, RenderBlock};

use crate::{
    App,
    design::tokens::{RADIUS_MD, RADIUS_SM, SPACE_1, SPACE_2, SPACE_3},
    theme::WELL,
};

pub const SOURCE_PREVIEW_BYTES: usize = 64 * 1024;
static HIGHLIGHTER: LazyLock<BuiltinHighlighter> = LazyLock::new(BuiltinHighlighter::default);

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

fn fence_lines(
    b: &mut BuildCx<'_>,
    read: impl FnMut(&mut ReadCx<'_>) -> Option<Arc<Block>> + 'static,
) -> StateList<usize, Rich> {
    let lines = b.list();
    let mut plain_end = None;
    b.watch(read, move |w, block, previous| {
        let (language, source) = fence_source(block.as_deref());
        if let Some(painted) = paint_display_lines(source, language) {
            // Highlighting uses the whole fence so multiline syntax stays consistent.
            plain_end = None;
            write_line_suffix(w, lines, 0, painted);
            return;
        }
        let (_, old_source) = fence_source(previous.and_then(Option::as_deref));
        // An append can change only the previous unfinished line and new lines.
        let (offset, first_row) = plain_end
            .filter(|_| source.starts_with(old_source))
            .unwrap_or_default();
        write_line_suffix(
            w,
            lines,
            first_row,
            source[offset..].lines().map(Rich::from),
        );
        let end = source.rfind('\n').map_or(0, |newline| newline + 1);
        plain_end = Some((end, w.len(lines) - usize::from(end < source.len())));
    });
    lines
}

fn fence_source(block: Option<&Block>) -> (&str, &str) {
    match block.map(|block| &block.kind) {
        Some(Kind::Code { lang, text, .. }) => (fence_language(lang), text),
        _ => ("", ""),
    }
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

fn write_line_suffix(
    w: &mut WriteCx<'_>,
    lines: StateList<usize, Rich>,
    first_row: usize,
    suffix: impl IntoIterator<Item = Rich>,
) {
    let previous_len = w.len(lines);
    let mut next_row = first_row;
    for line in suffix {
        if next_row >= previous_len {
            w.push_row(lines, next_row, line);
        } else if w.with_row(lines, &next_row, |previous| previous != Some(&line)) {
            w.update_row(lines, &next_row, |previous| *previous = line);
        }
        next_row += 1;
    }
    for key in (next_row..previous_len).rev() {
        w.remove_row(lines, &key);
    }
}

pub fn static_fence(b: &mut BuildCx<'_>, app: App, block: Arc<Block>) -> El {
    let Kind::Code {
        lang, text: source, ..
    } = &block.kind
    else {
        return el();
    };
    let rows = source_lines(source, fence_language(lang))
        .into_iter()
        .map(text);
    let body = fence_body(app).children(rows);
    let header = code_header(b, fence_label(lang), CodeTone::Neutral, 14.0, move |_| {
        fence_source(Some(&block)).1.to_owned()
    });
    fence_card(header, body)
}

pub fn live_fence(b: &mut BuildCx<'_>, app: App, block: &RenderBlock) -> El {
    let lines_block = block.clone();
    let highlighted = fence_lines(b, move |r| lines_block.read(r));
    let label_block = block.clone();
    let label = move |r: &mut ReadCx<'_>| {
        let block = label_block.read(r);
        match block.as_deref().map(|block| &block.kind) {
            Some(Kind::Code { lang, .. }) => fence_label(lang),
            _ => "text".to_owned(),
        }
    };
    let copy_block = block.clone();
    let header = code_header(b, label, CodeTone::Neutral, 14.0, move |w| {
        w.read(|r| fence_source(copy_block.read(r).as_deref()).1.to_owned())
    });
    let body = fence_body(app).child(each(highlighted, |_, _, line| {
        text(move |r: &mut ReadCx<'_>| r.try_get(line).unwrap_or_default())
    }));
    fence_card(header, body)
}

fn fence_label(language: &str) -> String {
    let language = language.trim();
    if language.is_empty() {
        "text"
    } else {
        language
    }
    .to_owned()
}

fn fence_body(app: App) -> El {
    col()
        .w(rel(1.0))
        .min_w(0.0)
        .px(14.0)
        .pt(2.0)
        .pb(SPACE_3)
        .overflow_x(Overflow::Scroll)
        .text_family(FontFamilyToken::Mono)
        .line_height(LineHeight::Relative(1.55))
        .style_with(move |r, style| {
            let code_size = r.with(app.appearance.prose_theme, |prose| prose.code_size);
            style.text_size(code_size)
        })
        .text_wrap(TextWrap::None)
}

fn fence_card(header: El, body: El) -> El {
    col()
        .w(rel(1.0))
        .min_w(0.0)
        .rounded(RADIUS_MD)
        .bg(WELL)
        .overflow_x(Overflow::Hidden)
        .child(header.h(30.0).pt(2.0))
        .child(body)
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
    let header = code_header(b, label, tone, 0.0, move |_| (*copy_source).clone()).h(24.0);
    let body = col()
        .w(rel(1.0))
        .min_w(0.0)
        .rounded(RADIUS_SM)
        .bg(match tone {
            CodeTone::Neutral => ColorToken::Background.mix(WELL, 0.72),
            CodeTone::Error => ColorToken::Background.mix(ColorToken::Danger, 0.10),
        })
        .overflow_y(Overflow::Scroll)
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
            overscan: 8,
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
    padding_x: f32,
    read_text: impl Fn(&mut WriteCx<'_>) -> String + 'static,
) -> El {
    let copied = b.signal(false);
    let scope = b.scope();
    row()
        .select_none()
        .align(AlignItems::Center)
        .justify(JustifyContent::SpaceBetween)
        .px(padding_x)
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
            button_part(
                el().child(keyed(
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
                )),
                Size::Sm,
                ButtonVariant::Ghost,
            )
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

    fn fence_block(text: String) -> Arc<Block> {
        Arc::new(Block {
            source: 0..text.len(),
            kind: Kind::Code {
                lang: "rust".into(),
                info: "rust".into(),
                text,
                is_complete: false,
            },
        })
    }

    fn fence_fixture(
        app: &mut octara::App,
        initial: String,
    ) -> (Signal<Arc<Block>>, StateList<usize, Rich>, Cursor) {
        let (source, lines) = app
            .build(move |b| {
                let source = b.signal(fence_block(initial));
                let lines = fence_lines(b, move |r| Some(r.get(source)));
                (source, lines)
            })
            .unwrap();
        let cursor = app.update(|w| w.read(|r| r.list_cursor(lines))).unwrap();
        (source, lines, cursor)
    }

    fn assert_fence_lines(app: &mut octara::App, lines: StateList<usize, Rich>, source: &str) {
        let expected = source_lines(source, "rust");
        assert!(expected.iter().map(Rich::as_str).eq(source.lines()));
        app.update(|w| {
            assert_eq!(w.len(lines), expected.len());
            for (key, line) in expected.iter().enumerate() {
                w.with_row(lines, &key, |actual| assert_eq!(actual, Some(line)));
            }
        })
        .unwrap();
    }

    #[test]
    fn fence_keeps_exact_unicode_and_updates_only_changed_lines() {
        let mut driver = HeadlessDriver::default();
        let app = driver.app_mut();
        let initial = "/* e\u{301} 🌙\r\n/* 内 */\n尾 */\ncall\r\n  ";
        let (source, lines, mut cursor) = fence_fixture(app, initial.to_owned());
        assert_fence_lines(app, lines, initial);

        let appended = format!("{initial}(\r\n終🌙\r");
        app.update(|w| w.set(source, fence_block(appended.clone())))
            .unwrap();
        assert_fence_lines(app, lines, &appended);
        let changes = app
            .update(|w| w.read(|r| r.list_changes(lines, &mut cursor)))
            .unwrap();
        assert_eq!(
            changes,
            Changes::Delta(vec![ListDelta::Update(4), ListDelta::Insert(5)])
        );

        let appended = format!("{appended}\n\n最後");
        app.update(|w| w.set(source, fence_block(appended.clone())))
            .unwrap();
        assert_fence_lines(app, lines, &appended);
        app.update(|w| w.set(source, fence_block("替換\r\n".to_owned())))
            .unwrap();
        assert_fence_lines(app, lines, "替換\r\n");
        app.update(|w| w.set(source, fence_block(String::new())))
            .unwrap();
        assert_fence_lines(app, lines, "");
    }

    #[test]
    fn markdown_stream_keeps_mounted_fence_rows() {
        use octara_markdown::{MarkdownRenderer, markdown_with};

        struct FenceRenderer;

        impl MarkdownRenderer for FenceRenderer {
            fn render_code_block(&self, b: &mut BuildCx<'_>, block: &RenderBlock) -> El {
                let block = block.clone();
                let rows = fence_lines(b, move |r| block.read(r));
                col().test_id("fence").child(each(rows, |_, _, line| {
                    text(move |r: &mut ReadCx<'_>| r.try_get(line).unwrap_or_default())
                }))
            }
        }

        let mut driver = HeadlessDriver::default();
        let app = driver.app_mut();
        let buffer = app
            .build(|b| b.text_buffer("```rust\nlet α = 1;\nlet β = "))
            .unwrap();
        let window = app
            .open_window(WindowOptions::default(), move |b| {
                markdown_with(b, buffer, FenceRenderer)
            })
            .unwrap();
        let tree = app.runtime().window(window).unwrap().tree();
        let original = tree.children(tree.test_ids("fence")[0]).to_vec();
        assert_eq!(original.len(), 2);
        let first_revision = tree.text(original[0]).unwrap().text_rev;

        app.update(|w| w.append_text(buffer, "\"月 🌙\";\n終"))
            .unwrap();
        let tree = app.runtime().window(window).unwrap().tree();
        let rows = tree.children(tree.test_ids("fence")[0]);
        assert_eq!(rows.len(), 3);
        assert_eq!(&rows[..2], original.as_slice());
        assert_eq!(tree.text(rows[0]).unwrap().text_rev, first_revision);
        assert_eq!(
            tree.text(rows[1]).unwrap().text.as_ref(),
            "let β = \"月 🌙\";"
        );
        assert_eq!(tree.text(rows[2]).unwrap().text.as_ref(), "終");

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
        let tree = app.runtime().window(window).unwrap().tree();
        let rows = tree.children(tree.test_ids("fence")[0]);
        assert_eq!(&rows[..2], original.as_slice());
        assert_ne!(tree.text(rows[0]).unwrap().text_rev, first_revision);
    }

    #[test]
    fn fence_switches_highlighting_at_the_byte_limit() {
        let mut driver = HeadlessDriver::default();
        let app = driver.app_mut();
        let mut exact = String::from("let 項目 = 1;\n//");
        exact.push_str(&"x".repeat(SOURCE_PREVIEW_BYTES - exact.len()));
        let (source, lines, _) = fence_fixture(app, exact.clone());
        assert_fence_lines(app, lines, &exact);
        let over = format!("{exact}🌙");
        app.update(|w| w.set(source, fence_block(over.clone())))
            .unwrap();
        assert_fence_lines(app, lines, &over);
        app.update(|w| w.set(source, fence_block(exact.clone())))
            .unwrap();
        assert_fence_lines(app, lines, &exact);
    }

    #[test]
    fn plain_fence_append_after_5100_lines_writes_only_two_rows() {
        let mut driver = HeadlessDriver::default();
        let app = driver.app_mut();
        let initial = "let 項目 = 42; 🌙\r\n".repeat(5_100) + "未";
        let appended = initial.clone() + "完\r\n終 🌙";
        let (source, lines, mut cursor) = fence_fixture(app, initial);
        let started = Instant::now();
        app.update(|w| w.set(source, fence_block(appended.clone())))
            .unwrap();
        let elapsed = started.elapsed();
        let changes = app
            .update(|w| w.read(|r| r.list_changes(lines, &mut cursor)))
            .unwrap();
        assert_eq!(
            changes,
            Changes::Delta(vec![ListDelta::Update(5_100), ListDelta::Insert(5_101)])
        );
        assert_fence_lines(app, lines, &appended);
        eprintln!("5,102-line fence append: 2 list writes in {elapsed:?}");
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
                        .overflow_y(Overflow::Scroll),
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
