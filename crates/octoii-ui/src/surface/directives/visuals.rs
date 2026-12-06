//! Themed metrics cards and native vector charts.

use octara::prelude::*;

use crate::directives::{Chart, ChartKind, Metric, MetricStatus};

pub(super) fn metrics(metrics: &[Metric]) -> El {
    hstack()
        .fill_width()
        .min_width(0)
        .wrap(FlexWrap::Wrap)
        .spacing(spacing_steps(2.0))
        .children(metrics.iter().map(|metric| {
            let status_color = match metric.status() {
                Some(MetricStatus::Success) => ColorToken::Success,
                Some(MetricStatus::Warning) => ColorToken::Warning,
                Some(MetricStatus::Error) => ColorToken::Danger,
                None => ColorToken::LabelSecondary,
            };
            vstack()
                .basis(spacing_steps(24.0))
                .grow(1.0)
                .min_width(0)
                .padding(spacing_steps(2.0))
                .spacing(spacing_steps(1.0))
                .background(ColorToken::Surface)
                .corner_radius(RadiusToken::Medium)
                .child(wrapped_text(
                    metric.label.clone(),
                    ColorToken::LabelSecondary,
                ))
                .child(wrapped_text(metric.value.clone(), ColorToken::Label))
                .child(wrapped_text(metric.detail.clone(), status_color))
        }))
}

pub(super) fn chart(chart: &Chart) -> El {
    let kind = chart.kind;
    let labels = chart
        .points
        .iter()
        .map(|point| format!("{}, {}", point.label, point.number))
        .collect::<Vec<_>>();
    let mut view = vstack()
        .min_width(0)
        .fill_width()
        .spacing(spacing_steps(1.0));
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
            .semantic_role(SemanticRole::Media)
            .label(description)
            .fill_width()
            .min_width(0)
            .height(spacing_steps(if kind == ChartKind::Spark {
                8.0
            } else {
                24.0
            })),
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
    const INSET: f32 = 3.0;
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

#[cfg(test)]
mod tests {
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
