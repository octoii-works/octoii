//! Terminal presentation of the protocol's shared Markdown directives.

use std::fmt::Write as _;

use octoii_core::{BlockKind, BlockRef, DriverKind, ProcHost, ProcId, ProcRecord, SessionId};
use octoii_protocol::directives::{
    Chart, ChartKind, Directive, Part, ReferenceTarget, parse_document,
};
use pulldown_cmark::{Event, Parser, Tag, TagEnd};

use super::clean;

pub(super) fn message(markdown: &str, session: SessionId, records: &[ProcRecord]) -> String {
    let mut output = String::new();
    for part in parse_document(markdown) {
        match part {
            Part::Markdown(text) => render_markdown(&mut output, text),
            Part::Directive(directive) => {
                render_directive(&mut output, directive, session, records)
            }
        }
    }
    output
}

fn render_markdown(output: &mut String, text: &str) {
    for event in Parser::new(text) {
        match event {
            Event::Text(text) | Event::Code(text) | Event::Html(text) | Event::InlineHtml(text) => {
                output.push_str(&clean(&text));
            }
            Event::SoftBreak | Event::HardBreak => output.push('\n'),
            Event::Start(Tag::Item) => output.push_str("- "),
            Event::End(
                TagEnd::Paragraph | TagEnd::Heading(_) | TagEnd::CodeBlock | TagEnd::Item,
            ) => {
                if !output.ends_with('\n') {
                    output.push('\n');
                }
            }
            Event::Rule => output.push_str("───\n"),
            _ => {}
        }
    }
}

fn render_directive(
    output: &mut String,
    directive: Directive,
    session: SessionId,
    records: &[ProcRecord],
) {
    if !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
    match directive {
        Directive::Metrics(metrics) => {
            for metric in metrics {
                let _ = writeln!(
                    output,
                    "{}: {} · {}",
                    clean(&metric.label),
                    clean(&metric.value),
                    clean(&metric.detail)
                );
            }
        }
        Directive::Chart(chart) => chart_view(output, chart),
        Directive::Diff(diff) => {
            let _ = writeln!(output, "{}", clean(&diff.path));
            for line in clean(&diff.patch).lines() {
                if let Some(removed) = line.strip_prefix('-').filter(|_| !line.starts_with("---")) {
                    let _ = writeln!(output, "− {removed}");
                } else if let Some(added) =
                    line.strip_prefix('+').filter(|_| !line.starts_with("+++"))
                {
                    let _ = writeln!(output, "+ {added}");
                } else {
                    let _ = writeln!(output, "{line}");
                }
            }
        }
        Directive::Choice(choice) => {
            let title = choice
                .title
                .as_deref()
                .map_or_else(|| format!("Choice {}", clean(&choice.id)), clean);
            let _ = writeln!(output, "{title}");
            for option in choice.options {
                let _ = writeln!(output, "[{}] {}", clean(&option.id), clean(&option.label));
            }
        }
        Directive::Ref(reference) => {
            let status =
                reference_status(&reference.target, session, records).unwrap_or("Unavailable");
            let _ = writeln!(output, "{} · {status}", clean(&reference.label));
        }
        Directive::Scene(scene) => {
            let title = scene.title.as_deref().map_or_else(|| "Scene".into(), clean);
            let _ = writeln!(output, "{title} · View on desktop");
        }
        Directive::Code { name, body } => {
            let _ = writeln!(output, ":::{}\n{}", clean(&name), clean(&body));
        }
        Directive::Pending(message) => {
            let _ = writeln!(output, "{}", clean(message));
        }
    }
}

/// Resolves a unique target in the caller's authorized session snapshot.
pub(super) fn reference_status(
    target: &ReferenceTarget,
    session: SessionId,
    records: &[ProcRecord],
) -> Option<&'static str> {
    let proc_id = match target {
        ReferenceTarget::Proc(reference) => reference.handle.parse::<ProcId>().ok(),
        ReferenceTarget::Block(block) if block.session_id != session => return None,
        ReferenceTarget::Block(_) => None,
    };
    let mut matches = records.iter().filter(|record| {
        record.session_id == session
            && match target {
                ReferenceTarget::Block(block) => {
                    let kind = if matches!(record.driver, DriverKind::Pty { .. }) {
                        BlockKind::Terminal(record.id)
                    } else {
                        BlockKind::Agent(record.id)
                    };
                    *block == BlockRef::for_kind(session, &kind)
                }
                ReferenceTarget::Proc(reference) => {
                    let host_matches = match &reference.host {
                        None => true,
                        Some(ProcHost::Id(host)) => *host == record.host,
                        Some(ProcHost::Name(name)) => record
                            .display_ref
                            .split_once('/')
                            .is_some_and(|(host, _)| host == name),
                    };
                    let handle = reference.handle.as_str();
                    host_matches
                        && (record.display_ref.rsplit('/').next() == Some(handle)
                            || record.name.as_deref() == Some(handle)
                            || proc_id == Some(record.id))
                }
            }
    });
    let record = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    use octoii_core::ProcState;
    Some(match record.state {
        ProcState::Blocked { .. } | ProcState::NeedsHandoff { .. } => "Blocked",
        ProcState::Starting | ProcState::Running => "Working",
        ProcState::Exited { code: Some(0) } => "Done",
        ProcState::Failed { .. }
        | ProcState::Lost
        | ProcState::Unknown
        | ProcState::Exited { .. } => "Error",
        ProcState::Idle => "Idle",
    })
}

fn chart_view(output: &mut String, chart: Chart) {
    let title = chart
        .title
        .as_deref()
        .map_or_else(|| chart.kind.label().into(), clean);
    let _ = writeln!(output, "{title}");
    let numbers = chart.points.iter().map(|point| point.value);
    let magnitude = numbers.clone().map(f64::abs).fold(0.0, f64::max);
    if chart.kind == ChartKind::Bar {
        let negative = numbers.clone().any(|value| value < 0.0);
        for point in chart.points {
            let bar = signed_bar(point.value, magnitude, negative);
            let _ = writeln!(
                output,
                "{}: {bar} {}",
                clean(&point.label),
                clean(&point.number)
            );
        }
    } else {
        let scale = if magnitude > 0.0 { magnitude } else { 1.0 };
        let scaled = numbers.map(|number| number / scale);
        let low = scaled.clone().fold(f64::INFINITY, f64::min);
        let high = scaled.clone().fold(f64::NEG_INFINITY, f64::max);
        let levels = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
        for value in scaled {
            let index = if high > low {
                (((value - low) / (high - low) * 7.0).round() as usize).min(7)
            } else {
                0
            };
            output.push(levels[index]);
        }
        output.push('\n');
        for point in chart.points {
            let _ = writeln!(output, "{}: {}", clean(&point.label), clean(&point.number));
        }
    }
}

fn signed_bar(value: f64, magnitude: f64, negative: bool) -> String {
    const WIDTH: usize = 8;
    let width = if value == 0.0 {
        0
    } else {
        ((value.abs() / magnitude * WIDTH as f64).round() as usize).max(1)
    };
    let marks = "█".repeat(width);
    if value < 0.0 {
        format!("{marks:>WIDTH$}│")
    } else if negative {
        format!("{:WIDTH$}│{marks}", "")
    } else {
        format!("│{marks}")
    }
}

#[cfg(test)]
mod tests {
    use octoii_core::{HostId, ProcKind, ProcState};

    use super::*;

    const SESSION: SessionId = SessionId([1; 16]);

    fn proc_record(session_id: SessionId, id: u8, state: ProcState) -> ProcRecord {
        ProcRecord {
            id: ProcId([id; 16]),
            instance_gen: 1,
            display_ref: "test-host/p7".into(),
            name: None,
            depth: 0,
            budget: Default::default(),
            isolation: Default::default(),
            session_id,
            kind: ProcKind::Command,
            spawned_by: None,
            host: HostId([7; 32]),
            driver: DriverKind::Builtin,
            provider_binding: None,
            account_source: Default::default(),
            access_mode: Default::default(),
            work_mode: Default::default(),
            state,
            cwd_hint: String::new(),
            created_ms: 0,
            exited_ms: None,
        }
    }

    #[test]
    fn inline_history_uses_native_slots_for_all_supported_directives() {
        let markdown = concat!(
            ":::metrics\nRequests | 24 | +3\n:::\n\n",
            ":::chart kind=bar title=Balance\nLoss | -8\nGain | 4\n:::\n\n",
            ":::chart kind=line title=Trend\nYesterday | -3\nToday | 5\n:::\n\n",
            ":::chart kind=spark title=Spark\nEarlier | 4\nLatest | 8\n:::\n\n",
            ":::diff path=test.txt\n@@ -1 +1 @@\n-before\n+after\n:::\n\n",
            ":::choice id=deploy mode=single title=Target\n- [dev] Development\n:::\n\n",
            ":::ref proc=p7\n:::\n\n",
            ":::scene title=Overview\n",
            "{\"format\":\"octara.scene/1\",\"nodes\":[{\"content\":{\"kind\":\"text\",\"value\":\"Scene contents\"}}]}\n:::\n",
        );
        let output = message(
            markdown,
            SESSION,
            &[proc_record(SESSION, 7, ProcState::Idle)],
        );
        for expected in [
            "24 · +3",
            "████████│ -8",
            "│████ 4",
            "Yesterday",
            "Latest",
            "test.txt",
            "− before",
            "+ after",
            "[dev] Development",
            "p7 · Idle",
            "Overview · View on desktop",
        ] {
            assert!(
                output.contains(expected),
                "missing {expected:?} in:\n{output}"
            );
        }
        assert!(!output.contains("Scene contents"));
        assert!(!output.contains(":::"));
    }

    #[test]
    fn references_report_only_unique_in_session_records() {
        let outside = SessionId([2; 16]);
        let target = proc_record(SESSION, 7, ProcState::Running);
        let mut also = proc_record(SESSION, 8, ProcState::Idle);
        also.display_ref = "other-host/p7".into();
        let matching_block = BlockRef::agent(SESSION, target.id);
        let outside_block = BlockRef::agent(outside, ProcId([9; 16]));
        let markdown = format!(
            ":::ref proc=p7\n:::\n\n:::ref proc=test-host/p7\n:::\n\n:::ref block={matching_block}\n:::\n\n:::ref block={outside_block}\n:::\n"
        );
        let output = message(
            &markdown,
            SESSION,
            &[
                target,
                also,
                proc_record(
                    outside,
                    9,
                    ProcState::Failed {
                        reason: String::new(),
                    },
                ),
            ],
        );
        assert!(output.contains("p7 · Unavailable"), "{output}");
        assert!(output.contains("test-host/p7 · Working"), "{output}");
        assert!(
            output.contains(&format!("{matching_block} · Working")),
            "{output}"
        );
        assert!(
            output.contains(&format!("{outside_block} · Unavailable")),
            "{output}"
        );
    }

    #[test]
    fn overflow_and_forbidden_slots_fall_back_without_emitting_controls() {
        let injected = "\x1b]52;c;SGVsbG8=\x07\u{009b}2J";
        let invalid_scene = concat!(
            ":::scene\n",
            r#"{"format":"octara.scene/1","nodes":[{"content":{"kind":"box"},"press":"invoke"}]}"#,
            "\n:::",
        );
        let markdown = format!(
            "Normal text {injected}\n\n{}{invalid_scene}\n\n:::approval\nLiteral {injected}\n:::\n\n:::metrics\nOverflow | 99 | success\n:::\n",
            ":::metrics\nCount | 1 | +1\n:::\n\n".repeat(6),
        );
        let output = message(&markdown, SESSION, &[]);
        assert!(output.contains(":::scene"), "{output}");
        assert!(!output.contains("View on desktop"), "{output}");
        assert!(output.contains(":::approval"), "{output}");
        assert!(output.contains(":::metrics"), "{output}");
        assert!(output.contains("Overflow | 99 | success"), "{output}");
        assert!(!output.contains("\x1b]52;c;SGVsbG8="));
        assert!(!output.contains('\u{009b}'));
        assert!(!output.contains('\x07'));
    }
}
