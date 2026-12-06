//! Flat reading content for the Agent stream and certified directive slots.

use octara::prelude::*;
use octara_kit::{
    headless::DisclosureState,
    icons::{ARROW_UP_RIGHT, CARET_RIGHT, FILE_CODE, SHIELD_CHECK, TERMINAL},
    theme::parts::focus_outline,
};

use crate::{
    directives::{Chart, ChartKind, Choice, ChoiceMode, Directive, Metric, MetricStatus},
    model::PeekTarget,
};

use super::controls::{ActionTone, action_button, action_target, keycap};

#[ui]
pub fn centered_reading_axis(content: impl IntoView) -> El {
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
                .padding(Edges::vertical(12))
                .spacing(12)
                .test_id("reading-column")
                .child(content),
        )
}

#[ui]
pub fn user_bubble(body: &str) -> El {
    hstack()
        .fill_width()
        .min_width(0)
        .distribute(Distribute::Start)
        .test_id("user-bubble")
        .child(
            vstack()
                .test_id("user-bubble-content")
                .min_width(0)
                .max_width(560)
                .padding(Edges::xy(14, 10))
                .background(ColorToken::Elevated)
                .shape(Shape::Concentric)
                .corner_radius(14)
                .child(
                    text(body.to_owned())
                        .selectable(true)
                        .text_wrap(TextWrap::Words)
                        .cursor(CursorStyle::IBeam),
                ),
        )
}

#[ui]
pub fn thinking_disclosure(b: &mut BuildCx<'_>, summary: &str, body: &str) -> El {
    let body = body.to_owned();
    let disclosure = DisclosureState::new(b, false);
    vstack()
        .min_width(0)
        .fill_width()
        .test_id("thinking-entry")
        .child(
            disclosure.button(focus_outline(
                hstack()
                    .test_id("thinking-disclosure-trigger")
                    .label(summary.to_owned())
                    .align(Align::Center)
                    .min_height(28)
                    .spacing(8)
                    .padding(Edges::xy(0, 4))
                    .select_none()
                    .child(
                        icon(CARET_RIGHT.to_icon())
                            .test_id("thinking-disclosure-icon")
                            .size(16)
                            .fixed()
                            .foreground(ColorToken::LabelSecondary)
                            .decorative()
                            .animation(Animation::snappy_with(0.20, 0.0))
                            .style_with(move |read, style| {
                                style.rotation(if disclosure.is_open(read) { 90.0 } else { 0.0 })
                            }),
                    )
                    .child(
                        text(summary.to_owned())
                            .test_id("thinking-disclosure-title")
                            .font(Font::Caption)
                            .foreground(ColorToken::LabelSecondary)
                            .decorative(),
                    ),
            )),
        )
        .child(disclosure.panel(move |b| {
            vstack()
                .test_id("thinking-disclosure-content")
                .child(octara_markdown::markdown(b, body.clone()).selectable(true))
        }))
}

#[ui]
pub fn tool_row(title: &str, detail: &str) -> El {
    hstack()
        .fill_width()
        .min_width(0)
        .align(Align::Start)
        .spacing(8)
        .padding(Edges::vertical(4))
        .test_id("tool-row")
        .child(
            icon(TERMINAL.to_icon())
                .test_id("tool-row-icon")
                .size(16)
                .fixed()
                .foreground(ColorToken::LabelSecondary)
                .decorative(),
        )
        .child(
            vstack()
                .grow(1.)
                .min_width(0)
                .spacing(2)
                .child(
                    text(title.to_owned())
                        .test_id("tool-row-title")
                        .font(Font::Subheadline)
                        .select_none()
                        .text_wrap(TextWrap::Words),
                )
                .child(
                    text(detail.to_owned())
                        .font(Font::Caption)
                        .foreground(ColorToken::LabelSecondary)
                        .text_wrap(TextWrap::Words),
                ),
        )
}

#[ui]
pub fn frameless_inline_diff(
    title: &str,
    patch: &str,
    on_open: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    let (added, removed) =
        diff_lines(patch).fold((0, 0), |(added, removed), line| match diff_line(line).0 {
            Some(('+', _)) => (added + 1, removed),
            Some(('-', _)) => (added, removed + 1),
            _ => (added, removed),
        });
    let label = format!("{title}, {added} additions, {removed} deletions");
    vstack()
        .fill_width()
        .min_width(0)
        .spacing(4)
        .test_id("inline-diff")
        .child(
            action_target(
                "inline-diff-open",
                &label,
                hstack()
                    .fill_width()
                    .min_width(0)
                    .min_height(28)
                    .align(Align::Center)
                    .spacing(8)
                    .child(
                        icon(FILE_CODE.to_icon())
                            .test_id("inline-diff-icon")
                            .size(16)
                            .fixed()
                            .foreground(ColorToken::LabelSecondary)
                            .decorative(),
                    )
                    .child(
                        text(title.to_owned())
                            .test_id("inline-diff-title")
                            .min_width(0)
                            .truncate()
                            .decorative(),
                    )
                    .child(
                        hstack()
                            .test_id("inline-diff-stats")
                            .fixed()
                            .spacing(6)
                            .foreground(ColorToken::LabelSecondary)
                            .decorative()
                            .child((
                                text(format!("+{added}"))
                                    .font(Font::Caption)
                                    .monospaced_digits(true),
                                text(format!("−{removed}"))
                                    .font(Font::Caption)
                                    .monospaced_digits(true),
                            )),
                    )
                    .child(hstack().expand())
                    .child(
                        icon(ARROW_UP_RIGHT.to_icon())
                            .test_id("inline-diff-link")
                            .size(12)
                            .fixed()
                            .foreground(ColorToken::LabelSecondary)
                            .decorative(),
                    ),
                on_open,
            )
            .cursor(CursorStyle::PointingHand),
        )
        .child(diff_body(title, patch))
}

#[ui]
fn diff_body(title: &str, patch: &str) -> El {
    vstack()
        .test_id(format!("diff-body-{title}"))
        .fill_width()
        .min_width(0)
        .shape(Shape::Concentric)
        .corner_radius(10)
        .clipped()
        .background(ColorToken::Elevated)
        .padding(Edges::vertical(6))
        .selectable(true)
        .cursor(CursorStyle::IBeam)
        .children(diff_lines(patch).enumerate().map(|(index, line)| {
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
                    .background(tone.alpha(0.11))
                    .when(StyleCondition::Dark, |style| {
                        style.background(tone.alpha(0.15))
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
        for id in [
            "user-bubble-content",
            "thinking-disclosure-icon",
            "tool-row-icon",
            "inline-diff-icon",
        ] {
            assert_eq!(bounds(id).x, diff.x, "{id}");
        }
        for id in [
            "thinking-disclosure-title",
            "tool-row-title",
            "inline-diff-title",
        ] {
            assert_eq!(bounds(id).x, diff.x + 24., "{id}");
        }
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
fn metrics(values: &[Metric]) -> El {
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
                .corner_radius(12)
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
fn chart(chart: &Chart) -> El {
    let title = chart
        .title
        .clone()
        .unwrap_or_else(|| chart.kind.label().into());
    let description = chart
        .points
        .iter()
        .map(|point| format!("{} {}", point.label, point.number))
        .collect::<Vec<_>>()
        .join(", ");
    let anchor = chart
        .points
        .first()
        .map(|point| point.label.clone())
        .unwrap_or_default();
    let end = chart
        .points
        .last()
        .map(|point| point.label.clone())
        .unwrap_or_default();
    let kind = chart.kind;
    let maximum = chart
        .points
        .iter()
        .map(|point| point.value.abs())
        .fold(0.0_f64, f64::max);
    let values: Vec<f64> = chart
        .points
        .iter()
        .map(|point| {
            if maximum > 0.0 {
                point.value / maximum
            } else {
                0.0
            }
        })
        .collect();
    vstack()
        .fill_width()
        .min_width(0)
        .padding(12)
        .spacing(8)
        .background(ColorToken::Elevated)
        .shape(Shape::Concentric)
        .corner_radius(12)
        .child(
            text(title.clone())
                .font(Font::Subheadline)
                .text_wrap(TextWrap::Words),
        )
        .child(
            canvas(move |_, canvas| draw_chart(canvas, kind, &values))
                .fill_width()
                .min_width(0)
                .height(if kind == ChartKind::Spark { 48 } else { 96 })
                .test_id("directive-chart-plot")
                .semantic_role(SemanticRole::Media)
                .label(format!("{title}. {description}")),
        )
        .child(
            hstack()
                .fill_width()
                .distribute(Distribute::Between)
                .child(
                    text(anchor)
                        .font(Font::Caption)
                        .foreground(ColorToken::LabelSecondary),
                )
                .child(
                    text(end)
                        .font(Font::Caption)
                        .foreground(ColorToken::LabelSecondary),
                ),
        )
}

fn draw_chart(canvas: &mut Canvas, kind: ChartKind, values: &[f64]) {
    if values.is_empty()
        || values.iter().any(|value| !value.is_finite())
        || canvas.width() < 8.
        || canvas.height() < 8.
    {
        return;
    }
    let (low, high) = values.iter().copied().fold(
        if kind == ChartKind::Bar {
            (0., 0.)
        } else {
            (f64::INFINITY, f64::NEG_INFINITY)
        },
        |(low, high), sample| (low.min(sample), high.max(sample)),
    );
    let width = canvas.width() - 8.;
    let height = canvas.height() - 8.;
    let y = |value: f64| {
        4. + height
            * if high == low {
                0.5
            } else {
                ((high - value) / (high - low)) as f32
            }
    };
    if kind == ChartKind::Bar {
        let stride = width / values.len() as f32;
        let baseline = y(0.);
        for (index, value) in values.iter().enumerate() {
            let end = y(*value);
            canvas.rect(
                Rect::new(
                    4. + stride * (index as f32 + 0.16),
                    end.min(baseline),
                    stride * 0.68,
                    (baseline - end).abs(),
                ),
                ColorToken::Accent,
            );
        }
    } else if let [first, rest @ ..] = values {
        if rest.is_empty() {
            canvas.fill(
                &Path::circle((4. + width / 2., y(*first)), 2.),
                ColorToken::Accent,
            );
        } else {
            let step = width / rest.len() as f32;
            let path = rest.iter().enumerate().fold(
                Path::new().move_to((4., y(*first))),
                |path, (index, value)| path.line_to((4. + (index + 1) as f32 * step, y(*value))),
            );
            canvas.stroke(
                &path,
                &Stroke::new(2.).cap(LineCap::Round).join(LineJoin::Round),
                ColorToken::Accent,
            );
        }
    }
}

#[ui]
fn choice(
    b: &mut BuildCx<'_>,
    choice: Choice,
    on_action: impl Fn(&mut WriteCx<'_>, DirectiveAction) + 'static,
) -> El {
    let selected = b.signal(Vec::<String>::new());
    let mut content = vstack()
        .test_id(format!("choice-options-{}", choice.id))
        .fill_width()
        .min_width(0)
        .spacing(4)
        .padding(8)
        .background(ColorToken::Elevated)
        .shape(Shape::Concentric)
        .corner_radius(12)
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
        .corner_radius(14)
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
