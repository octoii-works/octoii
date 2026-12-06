//! Terminal presentation of shared Markdown directives in watch history.

use std::sync::Arc;

use octara::prelude::*;
use octara_markdown::{BlockSlot, BlockSlotRenderer, BlockSlotRendererKey};
use octara_tui_kit::{
    CodeOptions, DiffLayout, DiffOptions, DiffSource, KeyValue, SparklineOptions, code_view,
    diff_view, key_value_view, markdown_view, sparkline,
};
use octoii_core::{BlockKind, BlockRef, DriverKind, ProcHost, ProcId, ProcRecord, SessionId};
use octoii_ui::{
    directives::{Chart, ChartKind, Directive, DirectiveIndex},
    model::{Catalog, PeekTarget},
};

pub(super) fn message(markdown: String, session: SessionId, records: Arc<[ProcRecord]>) -> View {
    scoped(move |b| {
        let mut index = DirectiveIndex::new();
        index.update(&markdown, true);
        b.provide_env::<BlockSlotRendererKey>(Arc::new(HistorySlots {
            index,
            session,
            records,
        }));
        markdown_view(b, markdown)
    })
}

struct HistorySlots {
    index: DirectiveIndex,
    session: SessionId,
    records: Arc<[ProcRecord]>,
}

impl BlockSlotRenderer for HistorySlots {
    fn render_slot(&self, b: &mut BuildCx<'_>, slot: &BlockSlot) -> Option<El> {
        let BlockSlot::Directive {
            id,
            name,
            attrs,
            body,
            is_complete,
            ..
        } = slot
        else {
            return None;
        };
        // Each history message is mounted from an immutable committed snapshot.
        let (body, complete) = b.read(|r| (r.get(*body), r.get(*is_complete)));
        let directive = self.index.parse_slot(id, name, attrs, &body, complete);
        Some(self.render(b, directive))
    }
}

impl HistorySlots {
    fn render(&self, b: &mut BuildCx<'_>, directive: Directive) -> El {
        match directive {
            Directive::Metrics(metrics) => key_values(
                b,
                metrics.into_iter().map(|metric| {
                    KeyValue::new(
                        safe_text(&metric.label),
                        format!(
                            "{} · {}",
                            safe_text(&metric.value),
                            safe_text(&metric.detail)
                        ),
                    )
                }),
            ),
            Directive::Chart(chart) => chart_view(b, chart),
            Directive::Diff(diff) => diff_view(
                b,
                DiffSource::Patch(safe_text(&diff.patch).into()),
                DiffOptions {
                    title: safe_text(&diff.path).into(),
                    layout: DiffLayout::Unified,
                },
            ),
            Directive::Choice(choice) => vstack()
                .min_width(0)
                .semantic_role(SemanticRole::List)
                .child(text(choice.title.as_deref().map_or_else(
                    || format!("Choice {}", safe_text(&choice.id)),
                    safe_text,
                )))
                .children(choice.options.into_iter().map(|option| {
                    text(format!(
                        "[{}] {}",
                        safe_text(&option.id),
                        safe_text(&option.label)
                    ))
                    .semantic_role(SemanticRole::Item)
                })),
            Directive::Ref(reference) => {
                let status = reference_status(&reference.target, self.session, &self.records)
                    .unwrap_or("Unavailable");
                text(format!("{} · {status}", safe_text(&reference.label)))
            }
            Directive::Scene(scene) => {
                // The shared parser verifies both the static host policy and
                // the native ScenePacket before it can construct this variant.
                let title = scene
                    .title
                    .as_deref()
                    .map_or_else(|| "Scene".into(), safe_text);
                text(format!("{title} · View on desktop"))
            }
            Directive::Code { name, body } => literal(b, &name, &body),
            Directive::Pending(message) => text(message).semantic_role(SemanticRole::Status),
        }
    }
}

/// Resolves a unique target in the caller's authorized session snapshot.
pub(super) fn reference_status(
    target: &PeekTarget,
    session: SessionId,
    records: &[ProcRecord],
) -> Option<&'static str> {
    let proc_id = match target {
        PeekTarget::Proc(reference) => reference.handle.parse::<ProcId>().ok(),
        PeekTarget::Block(block) if block.session_id != session => return None,
        PeekTarget::Block(_) => None,
    };
    let mut matches = records.iter().filter(|record| {
        record.session_id == session
            && match target {
                PeekTarget::Block(block) => {
                    let kind = if matches!(record.driver, DriverKind::Pty { .. }) {
                        BlockKind::Terminal(record.id)
                    } else {
                        BlockKind::Agent(record.id)
                    };
                    *block == BlockRef::for_kind(session, &kind)
                }
                PeekTarget::Proc(reference) => {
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
    let catalog = Catalog {
        sequence: 0,
        hosts: &[],
        workspaces: &[],
        sessions: &[],
        procs: records,
        terminal: &Default::default(),
    };
    Some(catalog.status(record).label())
}

fn chart_view(b: &mut BuildCx<'_>, chart: Chart) -> El {
    let title = chart
        .title
        .as_deref()
        .map_or_else(|| chart.kind.label().into(), safe_text);
    let mut view = vstack().min_width(0).child(text(title.clone()));
    if chart.kind == ChartKind::Bar {
        let numbers = chart.points.iter().map(|point| point.value);
        let negative = numbers.clone().any(|value| value < 0.0);
        let magnitude = numbers.map(f64::abs).fold(0.0, f64::max);
        let rows = chart.points.into_iter().map(|point| {
            let bar = signed_bar(point.value, magnitude, negative);
            KeyValue::new(
                safe_text(&point.label),
                format!("{bar} {}", safe_text(&point.number)),
            )
        });
        return view.child(key_values(b, rows));
    }

    let numbers = b.signal(
        chart
            .points
            .iter()
            .map(|point| point.value)
            .collect::<Vec<_>>(),
    );
    view = view.child(sparkline(
        b,
        title,
        numbers.read_only(),
        SparklineOptions {
            rows: if chart.kind == ChartKind::Line { 2 } else { 1 },
            ..Default::default()
        },
    ));
    view.child(key_values(
        b,
        chart
            .points
            .into_iter()
            .map(|point| KeyValue::new(safe_text(&point.label), safe_text(&point.number))),
    ))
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

fn key_values(b: &mut BuildCx<'_>, items: impl Iterator<Item = KeyValue>) -> El {
    let rows = b.list_from(items.enumerate());
    key_value_view(b, rows)
}

fn literal(b: &mut BuildCx<'_>, name: &str, body: &str) -> El {
    vstack()
        .min_width(0)
        .semantic_role(SemanticRole::Code)
        .child(text(format!(":::{}", safe_text(name))))
        .child(code_view(
            b,
            safe_text(body),
            CodeOptions {
                wrap: true,
                ..Default::default()
            },
        ))
}

fn safe_text(value: &str) -> String {
    value
        .chars()
        .filter(|&ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        .collect()
}

#[cfg(test)]
mod tests {
    use octara_host_tui::{Capabilities, ScreenMode, TuiOptions, testing::TestHarness};
    use octoii_core::{HostId, ProcKind, ProcState};

    use super::*;

    const SESSION: SessionId = SessionId([1; 16]);

    fn render(markdown: String, records: Vec<ProcRecord>) -> TestHarness {
        TestHarness::new(
            TuiOptions {
                screen: ScreenMode::MainScreen { height: 48 },
                ..Default::default()
            },
            Capabilities::default(),
            (96, 48),
            move |_| message(markdown, SESSION, records.into()),
        )
        .unwrap()
    }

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
        let harness = render(
            markdown.into(),
            vec![proc_record(SESSION, 7, ProcState::Idle)],
        );
        let output = harness.snapshot().unwrap().plain_text();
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
        let harness = render(
            markdown,
            vec![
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
        let output = harness.snapshot().unwrap().plain_text();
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
        let harness = render(markdown, vec![]);
        let output = harness.snapshot().unwrap().plain_text();
        assert!(output.contains(":::scene"), "{output}");
        assert!(!output.contains("View on desktop"), "{output}");
        assert!(output.contains(":::approval"), "{output}");
        assert!(output.contains(":::metrics"), "{output}");
        assert!(output.contains("Overflow | 99 | success"), "{output}");
        for line in harness.cast().lines().skip(1) {
            let event: serde_json::Value = serde_json::from_str(line).unwrap();
            if event[1] == "o" {
                let emitted = event[2].as_str().unwrap();
                assert!(!emitted.contains("\x1b]52;c;SGVsbG8="));
                assert!(!emitted.contains('\u{009b}'));
                assert!(!emitted.contains('\x07'));
            }
        }
    }
}
