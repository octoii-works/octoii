//! Flat reading content for the Agent stream and certified directive slots.

use octara::prelude::*;
use octara_kit::{
    headless::DisclosureState,
    icons::{ARROW_UP_RIGHT, FILE_CODE, SHIELD_CHECK},
    theme::parts::focus_outline,
};

use crate::{
    directives::{Chart, ChartKind, Choice, ChoiceMode, Directive, Metric, MetricStatus},
    model::PeekTarget,
};

use super::{
    controls::{ActionTone, action_button, action_target, keycap},
    theme::GROUPED_RULE,
    tokens::CARD_RADIUS,
};

/// Apple-editorial Markdown theme for Agent stream replies (Zero-Line Glass Calm).
pub(crate) fn markdown_config() -> octara_markdown::MarkdownConfig {
    let mut theme = octara_markdown::MarkdownTheme::chat();
    theme.block_gap = spacing_steps(2.5);
    theme.line_height = Some(LineHeight::Relative(1.52));
    theme.code_block.background = ColorToken::Elevated.into();
    theme.code_block.header_background = ColorToken::FillHover.alpha(0.38);
    theme.code_block.border_color = Color::TRANSPARENT.into();
    theme.code_block.radius = Radius::from(CARD_RADIUS as f32);
    theme.code_block.padding = spacing_steps(2.5);
    theme.inline_code.background = Some(ColorToken::FillHover.into());
    theme.inline_code.radius = 5.0;
    theme.inline_code.padding_x = 4.0;
    theme.inline_code.padding_y = 1.0;
    theme.inline_code.font_size = Some(12.5);
    theme.quote.bar_width = logical_pixels(2.0);
    theme.quote.bar_color = ColorToken::LabelTertiary.into();
    theme.rule.color = GROUPED_RULE.into();
    theme.table.border_color = GROUPED_RULE.into();
    theme.table.header_background = ColorToken::Elevated.into();
    theme.table.row_background = ColorToken::Surface.into();
    theme.table.radius = Radius::from(CARD_RADIUS as f32);
    theme.link.color = Some(ColorToken::Accent.into());
    theme.link.underline = false;
    octara_markdown::MarkdownConfig::chat().theme(theme)
}

#[ui]
pub fn centered_reading_axis(content: impl IntoView) -> El {
    reading_axis(
        vstack()
            .fill_width()
            .min_width(0)
            .padding(Edges::vertical(14))
            .spacing(6)
            .child(content),
    )
}

#[ui]
pub(crate) fn reading_axis(content: impl IntoView) -> El {
    hstack()
        .fill_width()
        .min_width(0)
        .padding(Edges::horizontal(16))
        .distribute(Distribute::Center)
        .test_id("centered-reading-axis")
        .child(
            vstack()
                .grow(1.)
                .min_width(0)
                .max_width(720)
                .test_id("reading-column")
                .child(content),
        )
}

#[ui]
pub fn user_bubble(body: &str) -> El {
    user_bubble_content(text(body.to_owned()).text_wrap(TextWrap::Words))
}

#[ui]
pub(crate) fn user_bubble_content(content: impl IntoView) -> El {
    hstack()
        .fill_width()
        .min_width(0)
        .padding(Edges {
            top: Some(2.into()),
            bottom: Some(6.into()),
            ..Edges::default()
        })
        .distribute(Distribute::End)
        .test_id("user-bubble")
        .child(
            vstack()
                .test_id("user-bubble-content")
                .min_width(0)
                .max_width(560)
                .padding(Edges::xy(14, 10))
                .background(ColorToken::Elevated)
                .shape(Shape::Concentric)
                .corner_radius(CARD_RADIUS)
                .selectable(true)
                .cursor(CursorStyle::IBeam)
                .child(content),
        )
}

#[ui]
pub fn thinking_disclosure(b: &mut BuildCx<'_>, summary: &str, body: &str) -> El {
    let body = body.to_owned();
    thinking_panel(b, summary, move |b| {
        octara_markdown::markdown(b, body.clone()).selectable(true)
    })
}

#[ui]
pub(crate) fn quiet_disclosure(
    b: &mut BuildCx<'_>,
    id: &str,
    trigger_id: &str,
    title_id: &str,
    content_id: &str,
    summary: impl IntoText + 'static,
    body: impl Fn(&mut BuildCx<'_>) -> El + 'static,
) -> El {
    let disclosure = DisclosureState::new(b, false);
    let content_id = content_id.to_owned();
    vstack()
        .min_width(0)
        .fill_width()
        .test_id(id.to_owned())
        .child(
            disclosure.button(focus_outline(
                hstack()
                    .test_id(trigger_id.to_owned())
                    .align(Align::Center)
                    .min_height(22)
                    .padding(Edges::xy(0, 1))
                    .foreground(ColorToken::LabelSecondary)
                    .hover(|s| s.foreground(ColorToken::Label))
                    .cursor(CursorStyle::PointingHand)
                    .select_none()
                    .child(
                        text(summary)
                            .test_id(title_id.to_owned())
                            .font(Font::Caption),
                    ),
            )),
        )
        .child(disclosure.panel(move |b| {
            hstack()
                .test_id(content_id.clone())
                .fill_width()
                .min_width(0)
                .spacing(12)
                .padding(Edges {
                    left: Some(2.into()),
                    top: Some(4.into()),
                    bottom: Some(6.into()),
                    right: None,
                })
                .child(
                    vstack()
                        .width(hairline())
                        .align_self(AlignItems::Stretch)
                        .fixed()
                        .background(GROUPED_RULE)
                        .decorative(),
                )
                .child(vstack().grow(1.).min_width(0).child(body(b)))
        }))
}

#[ui]
pub(crate) fn thinking_panel(
    b: &mut BuildCx<'_>,
    summary: &str,
    body: impl Fn(&mut BuildCx<'_>) -> El + 'static,
) -> El {
    quiet_disclosure(
        b,
        "thinking-entry",
        "thinking-disclosure-trigger",
        "thinking-disclosure-title",
        "thinking-disclosure-content",
        summary.to_owned(),
        body,
    )
}

#[ui]
pub fn tool_row(title: &str, detail: &str) -> El {
    tool_entry(
        text(title.to_owned())
            .test_id("tool-row-title")
            .font(Font::Subheadline)
            .foreground(ColorToken::LabelSecondary)
            .select_none()
            .text_wrap(TextWrap::Words),
        text(detail.to_owned())
            .font(Font::Caption)
            .foreground(ColorToken::LabelTertiary)
            .text_wrap(TextWrap::Words),
    )
}

#[ui]
pub(crate) fn tool_entry(title: impl IntoView, detail: impl IntoView) -> El {
    vstack()
        .fill_width()
        .min_width(0)
        .spacing(2)
        .padding(Edges::vertical(3))
        .test_id("tool-row")
        .child(title)
        .child(detail)
}

#[ui]
pub fn frameless_inline_diff(
    title: &str,
    patch: &str,
    on_open: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    inline_diff(title, patch, "inline-diff-open", true, on_open)
}

#[ui]
pub(crate) fn diff_header(
    title: &str,
    added: usize,
    removed: usize,
    trigger_id: &str,
    enabled: bool,
    on_open: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    let label = format!("{title}, {added} additions, {removed} deletions");
    let header_row = hstack()
        .fill_width()
        .min_width(0)
        .min_height(28)
        .align(Align::Center)
        .spacing(8)
        .child(
            icon(FILE_CODE.to_icon())
                .test_id("inline-diff-icon")
                .size(14)
                .fixed()
                .foreground(ColorToken::LabelTertiary)
                .decorative(),
        )
        .child(
            text(title.to_owned())
                .test_id("inline-diff-title")
                .font(Font::Subheadline)
                .min_width(0)
                .truncate()
                .decorative(),
        )
        .child((added > 0 || removed > 0).then(|| {
            hstack()
                .test_id("inline-diff-stats")
                .fixed()
                .spacing(6)
                .foreground(ColorToken::LabelSecondary)
                .decorative()
                .child((
                    text(format!("+{added}"))
                        .font(Font::Caption)
                        .foreground(ColorToken::Success)
                        .monospaced_digits(true),
                    text(format!("−{removed}"))
                        .font(Font::Caption)
                        .foreground(ColorToken::Danger)
                        .monospaced_digits(true),
                ))
        }))
        .child(hstack().expand())
        .child(enabled.then(|| {
            icon(ARROW_UP_RIGHT.to_icon())
                .test_id("inline-diff-link")
                .size(12)
                .fixed()
                .foreground(ColorToken::LabelSecondary)
                .decorative()
        }));
    if enabled {
        action_target(trigger_id, &label, header_row, on_open).cursor(CursorStyle::PointingHand)
    } else {
        header_row.test_id(trigger_id.to_owned()).select_none()
    }
}

#[ui]
pub(crate) fn inline_diff(
    title: &str,
    patch: &str,
    trigger_id: &str,
    enabled: bool,
    on_open: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    let (added, removed) =
        diff_lines(patch).fold((0, 0), |(added, removed), line| match diff_line(line).0 {
            Some(('+', _)) => (added + 1, removed),
            Some(('-', _)) => (added, removed + 1),
            _ => (added, removed),
        });
    vstack()
        .fill_width()
        .min_width(0)
        .spacing(4)
        .padding(Edges::vertical(4))
        .test_id("inline-diff")
        .child(diff_header(
            title, added, removed, trigger_id, enabled, on_open,
        ))
        .child(diff_body(title, patch))
}

pub(crate) fn diff_counts<'a>(lines: impl Iterator<Item = &'a str>) -> (usize, usize) {
    lines.fold((0, 0), |(added, removed), line| match diff_line(line).0 {
        Some(('+', _)) => (added + 1, removed),
        Some(('-', _)) => (added, removed + 1),
        _ => (added, removed),
    })
}

#[ui]
pub(crate) fn diff_body(title: &str, patch: &str) -> El {
    diff_rows(title, diff_lines(patch))
}

pub(crate) fn diff_rows<'a>(title: &str, lines: impl Iterator<Item = &'a str>) -> El {
    vstack()
        .test_id(format!("diff-body-{title}"))
        .fill_width()
        .min_width(0)
        .shape(Shape::Concentric)
        .corner_radius(CARD_RADIUS)
        .clipped()
        .background(ColorToken::Elevated)
        .padding(Edges::vertical(6))
        .selectable(true)
        .cursor(CursorStyle::IBeam)
        .children(lines.enumerate().map(|(index, line)| {
            let (change, code) = diff_line(line);
            let gutter = hstack()
                .width(16)
                .fixed()
                .test_id(format!("inline-diff-gutter-{index}"));
            let row = hstack()
                .test_id(format!("inline-diff-row-{index}"))
                .fill_width()
                .min_width(0)
                .align(Align::Start)
                .padding(Edges::xy(12, 2))
                .child(match change {
                    Some((marker, tone)) => gutter.child(
                        text(marker.to_string())
                            .monospaced()
                            .foreground(tone)
                            .select_none(),
                    ),
                    None => gutter.decorative(),
                })
                .child(
                    text(code.to_owned())
                        .test_id(format!("inline-diff-code-{index}"))
                        .expand()
                        .min_width(0)
                        .monospaced()
                        .text_wrap(TextWrap::Words),
                );
            match change {
                Some((_, tone)) => row
                    .background(tone.alpha(0.075))
                    .when(StyleCondition::Dark, |style| {
                        style.background(tone.alpha(0.065))
                    }),
                None => row,
            }
        }))
}

fn diff_line(line: &str) -> (Option<(char, ColorToken)>, &str) {
    match line.as_bytes().first() {
        Some(b'+') => (Some(('+', ColorToken::Success)), &line[1..]),
        Some(b'-') => (Some(('-', ColorToken::Danger)), &line[1..]),
        Some(b' ') => (None, &line[1..]),
        _ => (None, line),
    }
}

fn diff_lines(patch: &str) -> impl Iterator<Item = &str> {
    let mut in_hunk = false;
    patch.lines().filter(move |line| {
        if line.starts_with("diff --git ") {
            in_hunk = false;
            return false;
        }
        if line.starts_with("@@") {
            in_hunk = true;
            return false;
        }
        in_hunk
            || !["index ", "--- ", "+++ "]
                .iter()
                .any(|header| line.starts_with(header))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use octara::{
        model::input::{InteractionEvent, Key, KeyEvent, Modifiers},
        runtime::Input,
    };
    use octara_inspect::HeadlessDriver;

    #[test]
    fn all_six_directives_render_their_typed_gallery_components() {
        use crate::directives::parse;
        use octara_markdown::DirectiveAttrs;
        use std::sync::Arc;

        type Fixture = (
            &'static str,
            &'static [(&'static str, &'static str)],
            &'static str,
        );
        let fixtures: [Fixture; 6] = [
            ("metrics", &[], "Preview | Ready | success\n"),
            ("chart", &[("kind", "bar")], "A | 3\nB | -1\n"),
            (
                "diff",
                &[("path", "review.rs")],
                "@@ -1 +1 @@\n-old\n+new\n",
            ),
            (
                "choice",
                &[("id", "review"), ("mode", "single")],
                "- [continue] Continue\n- [stop] Stop\n",
            ),
            ("ref", &[("proc", "p2")], ""),
            (
                "scene",
                &[],
                r#"{"format":"octara.scene/1","nodes":[{"content":{"kind":"text","value":"Checked fixture"}}]}"#,
            ),
        ];
        let mut driver = HeadlessDriver::default();
        let window = driver
            .launch(AppDefinition::new().window(WindowDefinition::new(
                WindowOptions::default(),
                move |b| {
                    vstack().children(fixtures.iter().map(|(name, attributes, body)| {
                        let attributes: DirectiveAttrs = attributes
                            .iter()
                            .map(|(key, value)| (Arc::from(*key), Arc::from(*value)))
                            .collect();
                        directive_card(b, &parse(name, &attributes, body, true, true), |_, _| {})
                    }))
                },
            )))
            .unwrap()[0];
        let tree = driver.app().runtime().window(window).unwrap().tree();
        for (name, _, _) in fixtures {
            let id = format!("directive-{name}");
            assert_eq!(tree.test_ids(&id).len(), 1, "missing {id}");
        }
    }

    #[test]
    fn diff_omits_hunk_chrome_and_preserves_code_that_resembles_a_header() {
        let patch = "diff --git a/src b/src\n--- a/src\n+++ b/src\n@@ -1 +1 @@\n--- literal code\n++ replacement\n context\n";
        assert_eq!(
            diff_lines(patch).collect::<Vec<_>>(),
            ["--- literal code", "++ replacement", " context"]
        );
    }

    #[test]
    fn stream_rows_and_diff_code_share_their_respective_axes() {
        let mut driver = HeadlessDriver::default();
        let window = driver
            .launch(AppDefinition::new().window(WindowDefinition::new(
                WindowOptions::default(),
                |b| {
                    vstack().width(440).padding(12).child((
                        user_bubble("Check the retry budget"),
                        thinking_disclosure(b, "Review retry budget", "Read the worker."),
                        tool_row("Run checks", "Finished"),
                        frameless_inline_diff(
                            "src/retry.rs",
                            "@@ -1,2 +1,2 @@\n fn retry() {\n-    2\n+    4",
                            |_| {},
                        ),
                    ))
                },
            )))
            .unwrap()[0];
        let runtime = driver.app().runtime().window(window).unwrap();
        let tree = runtime.tree();
        let bounds = |id: &str| runtime.devtools_node_bounds(tree.test_ids(id)[0]).unwrap();
        let diff = bounds("inline-diff-open");
        assert_eq!(bounds("user-bubble-content").right(), diff.right());
        for id in [
            "thinking-disclosure-title",
            "tool-row-title",
            "inline-diff-icon",
        ] {
            assert_eq!(bounds(id).x, diff.x, "{id}");
        }
        assert_eq!(bounds("inline-diff-title").x, diff.x + 22.);
        assert_eq!(bounds("inline-diff-link").right(), diff.right());
        for (index, code) in ["fn retry() {", "    2", "    4"].into_iter().enumerate() {
            let gutter = bounds(&format!("inline-diff-gutter-{index}"));
            let code_id = format!("inline-diff-code-{index}");
            assert_eq!((gutter.x, gutter.w), (diff.x + 12., 16.));
            assert_eq!(bounds(&code_id).x, diff.x + 28.);
            assert_eq!(
                tree.text(tree.test_ids(&code_id)[0]).unwrap().text.as_ref(),
                code
            );
        }
        let status = tree
            .semantics(tree.test_ids("inline-diff-open")[0])
            .unwrap();
        assert_eq!(
            status.label.as_deref(),
            Some("src/retry.rs, 1 additions, 1 deletions")
        );
    }

    #[test]
    fn sensitive_fixture_only_confirms_an_explicit_gesture() {
        let mut driver = HeadlessDriver::default();
        let window = driver
            .launch(AppDefinition::new().window(WindowDefinition::new(
                WindowOptions::default(),
                security_surface_card,
            )))
            .unwrap()[0];
        driver
            .app_mut()
            .update_window(window, |w| w.focus("fixture-approval-confirm"))
            .unwrap();
        let press = |driver: &mut HeadlessDriver, key, modifiers| {
            driver
                .dispatch(
                    window,
                    Input::Interaction(InteractionEvent::Key(KeyEvent::new(key, modifiers))),
                )
                .unwrap();
        };
        let status = |driver: &HeadlessDriver| {
            let tree = driver.app().runtime().window(window).unwrap().tree();
            tree.text(tree.test_ids("fixture-approval-status")[0])
                .unwrap()
                .text
                .to_string()
        };
        press(&mut driver, Key::Space, Modifiers::empty());
        press(&mut driver, Key::Enter, Modifiers::empty());
        assert!(status(&driver).starts_with("Gallery fixture"));
        press(&mut driver, Key::Enter, Modifiers::META);
        assert_eq!(status(&driver), "Fixture confirmed");
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DirectiveAction {
    OpenDiff(String),
    OpenReference(PeekTarget),
    Choose { id: String, options: Vec<String> },
}

#[ui]
pub fn directive_card(
    b: &mut BuildCx<'_>,
    directive: &Directive,
    on_action: impl Fn(&mut WriteCx<'_>, DirectiveAction) + 'static,
) -> El {
    let (id, body) = match directive {
        Directive::Metrics(values) => ("directive-metrics", metrics(values)),
        Directive::Chart(value) => ("directive-chart", chart(value)),
        Directive::Diff(value) => {
            let path = value.path.clone();
            (
                "directive-diff",
                frameless_inline_diff(&value.path, &value.patch, move |w| {
                    on_action(w, DirectiveAction::OpenDiff(path.clone()))
                }),
            )
        }
        Directive::Choice(value) => ("directive-choice", choice(b, value.clone(), on_action)),
        Directive::Ref(value) => {
            let target = value.target.clone();
            (
                "directive-ref",
                action_target(
                    "directive-reference-open",
                    &value.label,
                    hstack()
                        .min_height(32)
                        .min_width(0)
                        .padding(Edges::horizontal(8))
                        .spacing(6)
                        .align(Align::Center)
                        .shape(Shape::Capsule)
                        .background(ColorToken::Elevated)
                        .hover(|p| p.background(ColorToken::FillHover))
                        .child(icon(ARROW_UP_RIGHT.to_icon()).size(14).decorative())
                        .child(text(value.label.clone()).truncate().decorative()),
                    move |w| on_action(w, DirectiveAction::OpenReference(target.clone())),
                )
                .cursor(CursorStyle::PointingHand),
            )
        }
        Directive::Scene(value) => {
            let view = value
                .decoded
                .clone()
                .into_view::<fn(&mut WriteCx<'_>)>(|_| None);
            let frame =
                vstack()
                    .fill_width()
                    .min_width(0)
                    .spacing(6)
                    .child(value.title.as_ref().map(|title| {
                        text(title.clone())
                            .font(Font::Caption)
                            .foreground(ColorToken::LabelSecondary)
                    }));
            (
                "directive-scene",
                match view {
                    Ok(view) => frame.child(view),
                    Err(_) => frame
                        .child(text("Scene unavailable").foreground(ColorToken::LabelSecondary)),
                },
            )
        }
        Directive::Code { name, body } => (
            "directive-text",
            vstack()
                .fill_width()
                .min_width(0)
                .padding(8)
                .spacing(4)
                .background(ColorToken::Elevated)
                .shape(Shape::Concentric)
                .corner_radius(8)
                .child(
                    text(name.clone())
                        .font(Font::Caption)
                        .foreground(ColorToken::LabelSecondary),
                )
                .child(
                    text(body.clone())
                        .monospaced()
                        .text_wrap(TextWrap::Words)
                        .selectable(true),
                ),
        ),
        Directive::Pending(message) => (
            "directive-pending",
            text(*message)
                .font(Font::Caption)
                .foreground(ColorToken::LabelSecondary),
        ),
    };
    vstack().fill_width().min_width(0).test_id(id).child(body)
}

#[ui]
pub(crate) fn metrics(values: &[Metric]) -> El {
    hstack()
        .test_id("metric-grid")
        .fill_width()
        .min_width(0)
        .wrap(FlexWrap::Wrap)
        .spacing(8)
        .children(values.iter().map(|metric| {
            let detail = match metric.status() {
                Some(MetricStatus::Success) => ColorToken::Success,
                Some(MetricStatus::Warning) => ColorToken::Warning,
                Some(MetricStatus::Error) => ColorToken::Danger,
                None => ColorToken::LabelSecondary,
            };
            vstack()
                .basis(128)
                .grow(1.)
                .min_width(0)
                .padding(12)
                .spacing(4)
                .background(ColorToken::Elevated)
                .shape(Shape::Concentric)
                .corner_radius(CARD_RADIUS)
                .child(
                    text(metric.label.clone())
                        .font(Font::Caption)
                        .foreground(ColorToken::LabelSecondary)
                        .text_wrap(TextWrap::Words),
                )
                .child(
                    text(metric.value.clone())
                        .font(Font::Title3)
                        .text_wrap(TextWrap::Words),
                )
                .child((!metric.detail.is_empty()).then(|| {
                    text(metric.detail.clone())
                        .font(Font::Caption)
                        .foreground(detail)
                        .text_wrap(TextWrap::Words)
                }))
        }))
}

#[ui]
pub(crate) fn chart(chart: &Chart) -> El {
    let kind = chart.kind;
    let labels = chart
        .points
        .iter()
        .map(|point| format!("{}, {}", point.label, point.number))
        .collect::<Vec<_>>();
    let mut view = directive_surface().spacing(8);
    let Some(first) = labels.first() else {
        return view;
    };
    let title = chart.title.as_deref();
    if let Some(title) = title {
        view = view.child(wrapped_text(title.to_owned(), ColorToken::Label));
    }
    let description = format!("{}. {}", title.unwrap_or(kind.label()), labels.join(". "));
    let mut captions = hstack()
        .min_width(0)
        .distribute(Distribute::Between)
        .spacing(spacing_steps(2.0))
        .child(wrapped_text(first.clone(), ColorToken::LabelSecondary));
    if let Some(last) = labels.last().filter(|_| labels.len() > 1) {
        captions = captions.child(wrapped_text(last.clone(), ColorToken::LabelSecondary));
    }
    let numbers = chart
        .points
        .iter()
        .map(|point| point.value)
        .collect::<Vec<_>>();
    let (values, baseline) = scale(kind, &numbers);
    view.child(
        canvas(move |_, canvas| plot(canvas, kind, &values, baseline))
            .test_id("directive-chart-plot")
            .semantic_role(SemanticRole::Media)
            .label(description)
            .fill_width()
            .min_width(0)
            .height(if kind == ChartKind::Spark { 48 } else { 96 }),
    )
    .child(captions)
}

fn wrapped_text(value: String, color: ColorToken) -> El {
    text(value)
        .min_width(0)
        .text_wrap(TextWrap::Words)
        .foreground(color)
}

fn scale(kind: ChartKind, numbers: &[f64]) -> (Vec<f32>, Option<f32>) {
    let (mut low, mut high) = numbers
        .iter()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), &value| {
            (low.min(value), high.max(value))
        });
    if kind == ChartKind::Bar {
        low = low.min(0.0);
        high = high.max(0.0);
    }
    let spread = high - low;
    let fraction = |value: f64| {
        if spread == 0.0 {
            0.5
        } else if spread.is_finite() {
            ((value - low) / spread) as f32
        } else {
            // A finite series can span more than f64::MAX across zero.
            ((value / 2.0 - low / 2.0) / (high / 2.0 - low / 2.0)) as f32
        }
    };
    (
        numbers.iter().copied().map(fraction).collect(),
        (kind == ChartKind::Bar).then(|| fraction(0.0)),
    )
}

fn plot(canvas: &mut Canvas, kind: ChartKind, values: &[f32], baseline: Option<f32>) {
    const INSET: f32 = 4.0;
    let width = canvas.width() - 2.0 * INSET;
    let height = canvas.height() - 2.0 * INSET;
    if width <= 0.0 || height <= 0.0 {
        return;
    }
    let y = |value: f32| INSET + (1.0 - value) * height;
    if let Some(baseline) = baseline {
        let zero = y(baseline);
        canvas.rect(
            Rect::new(INSET, zero - 0.5, width, 1.0),
            ColorToken::Separator,
        );
        let span = width / values.len() as f32;
        for (index, &value) in values.iter().enumerate() {
            let end = y(value);
            canvas.rect(
                Rect::new(
                    INSET + (index as f32 + 0.15) * span,
                    zero.min(end),
                    0.7 * span,
                    (zero - end).abs(),
                ),
                ColorToken::Accent,
            );
        }
        return;
    }
    let [first, tail @ ..] = values else { return };
    if tail.is_empty() {
        canvas.fill(
            &Path::circle((INSET + width / 2.0, y(*first)), 2.5),
            ColorToken::Accent,
        );
        return;
    }
    let step = width / tail.len() as f32;
    let path = tail.iter().enumerate().fold(
        Path::new().move_to((INSET, y(*first))),
        |path, (index, &value)| path.line_to((INSET + (index + 1) as f32 * step, y(value))),
    );
    canvas.stroke(
        &path,
        &Stroke::new(2.0).cap(LineCap::Round).join(LineJoin::Round),
        ColorToken::Accent,
    );
    if kind == ChartKind::Line {
        for (index, &value) in values.iter().enumerate() {
            canvas.fill(
                &Path::circle((INSET + index as f32 * step, y(value)), 2.5),
                ColorToken::Accent,
            );
        }
    }
}

#[ui]
pub(crate) fn directive_surface() -> El {
    vstack()
        .fill_width()
        .min_width(0)
        .padding(8)
        .spacing(4)
        .background(ColorToken::Elevated)
        .shape(Shape::Concentric)
        .corner_radius(CARD_RADIUS)
}

#[ui]
fn choice(
    b: &mut BuildCx<'_>,
    choice: Choice,
    on_action: impl Fn(&mut WriteCx<'_>, DirectiveAction) + 'static,
) -> El {
    let selected = b.signal(Vec::<String>::new());
    let mut content = directive_surface()
        .test_id(format!("choice-options-{}", choice.id))
        .child(
            text(
                choice
                    .title
                    .clone()
                    .unwrap_or_else(|| "Choose an option".into()),
            )
            .font(Font::Subheadline),
        );
    if !choice.complete {
        return content.child(
            text("Waiting for options…")
                .font(Font::Caption)
                .foreground(ColorToken::LabelSecondary),
        );
    }
    for option in &choice.options {
        let id = option.id.clone();
        let toggle = id.clone();
        let multiple = choice.mode == ChoiceMode::Multi;
        content = content.child(
            action_target(
                &format!("choice-{}-{}", choice.id, id),
                &option.label,
                hstack()
                    .fill_width()
                    .min_height(28)
                    .padding(Edges::horizontal(8))
                    .align(Align::Center)
                    .shape(Shape::Capsule)
                    .hover(|p| p.background(ColorToken::FillHover))
                    .for_state(State::SELECTED, |p| p.background(ColorToken::FillSelected))
                    .child(
                        text(option.label.clone())
                            .text_wrap(TextWrap::Words)
                            .decorative(),
                    ),
                move |w| {
                    w.update(selected, |values| {
                        if let Some(index) = values.iter().position(|value| value == &toggle) {
                            values.remove(index);
                        } else {
                            if !multiple {
                                values.clear();
                            }
                            values.push(toggle.clone());
                        }
                    })
                },
            )
            .selected(move |r: &mut ReadCx<'_>| r.with(selected, |values| values.contains(&id))),
        );
    }
    let accepts = choice.clone();
    content.child(
        action_button(
            "directive-choice-submit",
            "Submit choice",
            ActionTone::Primary,
            move |w| {
                let options = w.get(selected);
                if choice.accepts(&options) {
                    on_action(
                        w,
                        DirectiveAction::Choose {
                            id: choice.id.clone(),
                            options,
                        },
                    );
                }
            },
        )
        .disabled(move |r: &mut ReadCx<'_>| !r.with(selected, |options| accepts.accepts(options))),
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FixtureReview {
    Pending,
    Confirmed,
    Dismissed,
}

#[ui]
pub fn security_surface_card(b: &mut BuildCx<'_>) -> El {
    use octara::model::input::{Key, Modifiers};

    let review = b.signal(FixtureReview::Pending);
    let confirm = move |w: &mut WriteCx<'_>| {
        if w.get(review) == FixtureReview::Pending {
            w.set(review, FixtureReview::Confirmed);
        }
    };
    vstack()
        .fill_width()
        .min_width(0)
        .padding(14)
        .spacing(8)
        .background(ColorToken::Elevated)
        .shape(Shape::Concentric)
        .corner_radius(CARD_RADIUS)
        .test_id("fixture-security-surface")
        .sensitive()
        .child(
            hstack()
                .align(Align::Center)
                .spacing(8)
                .child(
                    icon(SHIELD_CHECK.filled())
                        .size(20)
                        .foreground(ColorToken::Accent)
                        .decorative(),
                )
                .child(text("Review fixture approval").font(Font::Subheadline)),
        )
        .child(
            text("Allow the example workspace to open a read-only preview.")
                .text_wrap(TextWrap::Words),
        )
        .child(
            hstack()
                .align(Align::Center)
                .spacing(6)
                .child(
                    text(move |r: &mut ReadCx<'_>| match r.get(review) {
                        FixtureReview::Pending => "Gallery fixture · Click Confirm or press",
                        FixtureReview::Confirmed => "Fixture confirmed",
                        FixtureReview::Dismissed => "Fixture dismissed",
                    })
                    .foreground(ColorToken::LabelSecondary)
                    .font(Font::Caption)
                    .test_id("fixture-approval-status"),
                )
                .child(keycap("fixture-approval-key", "⌘ ↩").visible_when(
                    move |r: &mut ReadCx<'_>| r.get(review) == FixtureReview::Pending,
                )),
        )
        .child(
            hstack()
                .spacing(8)
                .distribute(Distribute::End)
                .visible_when(move |r: &mut ReadCx<'_>| r.get(review) == FixtureReview::Pending)
                .child(action_button(
                    "fixture-approval-dismiss",
                    "Dismiss",
                    ActionTone::Ghost,
                    move |w| w.set(review, FixtureReview::Dismissed),
                ))
                .child(
                    action_button(
                        "fixture-approval-confirm",
                        "Confirm fixture",
                        ActionTone::Primary,
                        confirm,
                    )
                    .on_key(move |w, event| {
                        if event.key == Key::Enter && event.modifiers == Modifiers::META {
                            confirm(w);
                        }
                        matches!(event.key, Key::Enter | Key::Space)
                    }),
                ),
        )
}

#[cfg(test)]
mod chart_tests {
    use super::*;

    #[test]
    fn native_chart_exposes_all_sample_labels_and_draws_vectors() {
        let mut driver = octara_inspect::HeadlessDriver::default();
        let window = driver
            .launch(AppDefinition::new().window(WindowDefinition::new(
                WindowOptions::default(),
                |_| {
                    let attrs = [
                        ("kind".into(), "line".into()),
                        ("title".into(), "Queue depth".into()),
                    ]
                    .into();
                    let crate::directives::Directive::Chart(data) = crate::directives::parse(
                        "chart",
                        &attrs,
                        "Mon | 1.0\nTue | 7\nWed | 2",
                        true,
                        true,
                    ) else {
                        panic!("expected a parsed chart")
                    };
                    chart(&data)
                },
            )))
            .unwrap()[0];
        let snapshot = driver.app_mut().semantic_snapshot(window).unwrap();
        let media = snapshot
            .nodes
            .iter()
            .find(|node| node.role == SemanticRole::Media)
            .unwrap();
        assert_eq!(
            media.label.as_deref(),
            Some("Queue depth. Mon, 1.0. Tue, 7. Wed, 2")
        );
        let tree = driver.app().runtime().window(window).unwrap().tree();
        let ops = tree
            .nodes()
            .find_map(|(node, _)| tree.canvas(node))
            .unwrap();
        assert_eq!(ops.len(), 4);
    }

    #[test]
    fn vector_plots_handle_negative_extreme_and_constant_series() {
        let (values, baseline) = scale(ChartKind::Bar, &[-f64::MAX, 0.0, f64::MAX]);
        assert_eq!(values, [0.0, 0.5, 1.0]);
        assert_eq!(baseline, Some(0.5));
        let mut bars = Canvas::new(100.0, 80.0);
        plot(&mut bars, ChartKind::Bar, &values, baseline);
        assert_eq!(bars.ops().len(), 4);

        let (values, baseline) = scale(ChartKind::Line, &[7.0, 7.0]);
        assert_eq!(values, [0.5, 0.5]);
        let mut line = Canvas::new(100.0, 80.0);
        plot(&mut line, ChartKind::Line, &values, baseline);
        assert_eq!(line.ops().len(), 3);
        let mut spark = Canvas::new(100.0, 32.0);
        plot(&mut spark, ChartKind::Spark, &[0.5], None);
        assert_eq!(spark.ops().len(), 1);
    }
}
