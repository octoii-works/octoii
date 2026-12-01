//! Claude Code TUI linear stream (`●` / `└` / `×` / `✳` / `▸`, zero cards & zero vertical rails).

use octara::prelude::*;
use octoii_core::{
    catalog::ThreadStatus,
    llm::ToolCall,
    view::{ViewPayload, ViewTarget},
};
use octoii_ui_views::panel::{PanelState, open_changes};

use super::{Call, SubagentRow, TimelineRow, match_delegated_child, subagent_arg_title};
use crate::{
    App, cards,
    design::{
        code::{source_language, source_lines},
        keyed_by,
        stream::{LinearEntry, mono_meta},
        surfaces::FloatingSurface,
    },
    views,
};

/// Renders a tool-call stretch in the transcript stream:
/// - `1..=3` calls render directly as crisp 2-line mono `LinearEntry` rows (`● Tool(...)` / `└ summary`).
/// - `4+` calls collapse into one quiet `LinearEntry::details` summary line expandable inline.
pub(in crate::thread) fn work(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    seq: u64,
    source: RowSignal<TimelineRow>,
) -> El {
    let open = super::super::viewport::anchored_disclosure(b);
    let collapsed_id = format!("work-{seq}-trigger");
    let calls_list = b.derive_list(move |r| {
        r.try_with(source, |row| match row {
            TimelineRow::Work(calls) => calls
                .0
                .iter()
                .enumerate()
                .map(|(index, call)| (index, call.clone()))
                .collect(),
            _ => Vec::new(),
        })
        .unwrap_or_default()
    });
    let count = b.memo(move |r| r.len(calls_list));
    let failed = b.memo(move |r| {
        r.try_with(source, |row| match row {
            TimelineRow::Work(calls) => calls.0.iter().any(call_failed),
            _ => false,
        })
        .unwrap_or(false)
    });
    let summary_title = b.memo(move |r| {
        r.try_with(source, |row| match row {
            TimelineRow::Work(calls) => stretch_title(&calls.0),
            _ => String::new(),
        })
        .unwrap_or_default()
    });

    let thread_owned = thread.to_owned();
    let scene_thread = thread.to_owned();
    let inline_thread = thread.to_owned();

    col()
        .w(rel(1.0))
        .min_w(0.0)
        .gap(4.0)
        .child(keyed_by(
            "work-linear-mode",
            move |r| r.get(count) <= 3,
            move |b, &inline_mode| {
                if inline_mode {
                    let t = inline_thread.clone();
                    col()
                        .w(rel(1.0))
                        .min_w(0.0)
                        .gap(4.0)
                        .child(each(calls_list, move |b, &index, call| {
                            call_entry(b, app, &t, seq, index, call)
                        }))
                } else {
                    let t = thread_owned.clone();
                    let label = b.sample(summary_title);
                    let is_err = b.sample(failed);
                    let entry = if is_err {
                        LinearEntry::error(label)
                    } else {
                        LinearEntry::details(label, open)
                    };
                    entry
                        .expandable(open, move |_| {
                            let t = t.clone();
                            col()
                                .w(rel(1.0))
                                .min_w(0.0)
                                .gap(4.0)
                                .child(each(calls_list, move |b, &index, call| {
                                    call_entry(b, app, &t, seq, index, call)
                                }))
                        })
                        .test_id(collapsed_id.clone())
                        .build()
                }
            },
        ))
        .child(run_scenes(b, app, &scene_thread, source))
}

fn call_entry(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    seq: u64,
    index: usize,
    call: RowSignal<Call>,
) -> El {
    let is_subagent = b.read(|r| {
        r.try_with(call, |c| {
            matches!(c.call().name.as_str(), "thread.delegate" | "thread.fork")
        })
        .unwrap_or(false)
    });
    if is_subagent {
        return subagent_call_row(app, thread, seq, call);
    }

    let open = super::super::viewport::anchored_disclosure(b);
    let panel = PanelState::from_context(b);
    let (headline, summary, is_failed, is_write) = b.read(|r| {
        r.try_with(call, |c| {
            let headline = call_title(c);
            let is_failed = call_failed(c);
            let summary = call_summary_line(c, is_failed);
            let is_write = is_write_tool(c.call());
            (headline, summary, is_failed, is_write)
        })
        .unwrap_or_else(|| ("Tool".into(), None, false, false))
    });

    let detail_thread = thread.to_owned();
    let mut entry = if is_failed {
        LinearEntry::error(headline)
    } else {
        LinearEntry::tool(headline)
    };
    if let Some(summary) = summary {
        entry = entry.summary(summary);
    }
    if is_write {
        entry = entry.on_press(move |w| open_changes(w, &app, panel, None));
    } else {
        entry = entry.expandable(open, move |b| {
            call_detail(b, app, &detail_thread, seq, index, call)
        });
    }
    entry.test_id(format!("call-{seq}-{index}-trigger")).build()
}

fn is_write_tool(tool: &ToolCall) -> bool {
    matches!(
        tool.name.as_str(),
        "fs.write" | "fs.edit" | "write" | "edit" | "update"
    ) || (tool.name == "execute"
        && tool
            .arguments
            .get("code")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|code| code.contains("tools.fs.write") || code.contains("tools.fs.edit")))
}

fn call_summary_line(call: &Call, is_failed: bool) -> Option<String> {
    let output = call.result_output()?;
    if is_failed {
        let text = result_text(output);
        let first = text.lines().next().unwrap_or("Failed").trim();
        return Some(first.chars().take(120).collect());
    }
    if let Some(err) = output.get("error").and_then(serde_json::Value::as_str) {
        return Some(err.chars().take(120).collect());
    }
    let raw = result_text(output);
    let line_count = raw.lines().count();
    if raw.trim().is_empty() {
        Some("Done".into())
    } else if line_count <= 1 {
        Some(raw.trim().chars().take(120).collect())
    } else {
        Some(format!("{line_count} lines"))
    }
}

fn call_detail(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    seq: u64,
    index: usize,
    call: RowSignal<Call>,
) -> El {
    let (code_text, code_lang, output_text, output_lang, is_err, views) = b.read(|r| {
        r.try_with(call, |c| {
            let (lang, src) = script_language(c.call());
            let input_src = if !src.is_empty() {
                src.to_owned()
            } else {
                serde_json::to_string_pretty(&c.call().arguments).unwrap_or_default()
            };
            let is_err = call_failed(c);
            let (out_text, out_lang) = match c.result_output() {
                Some(output) => {
                    let txt = result_text(output);
                    let ol = output_language(output, &txt).to_owned();
                    (Some(txt), ol)
                }
                None => (None, String::new()),
            };
            let mut ids = Vec::new();
            collect_view_ids(std::slice::from_ref(c), &mut ids);
            (input_src, lang.to_owned(), out_text, out_lang, is_err, ids)
        })
        .unwrap_or_else(|| {
            (
                String::new(),
                String::new(),
                None,
                String::new(),
                false,
                Vec::new(),
            )
        })
    });

    let mut stack = col()
        .test_id(format!("call-{seq}-{index}-detail"))
        .w(rel(1.0))
        .min_w(0.0)
        .gap_2();

    if !code_text.is_empty() {
        stack = stack.child(mono_snippet(b, &code_text, &code_lang, false));
    }
    if let Some(out) = output_text.filter(|t| !t.trim().is_empty()) {
        stack = stack.child(mono_snippet(b, &out, &output_lang, is_err));
    }
    for view_id in views {
        stack = stack.child(non_scene_view(app, thread, &view_id));
    }
    stack
}

fn mono_snippet(_b: &mut BuildCx<'_>, source: &str, language: &str, is_error: bool) -> El {
    let preview: String = source.lines().take(24).collect::<Vec<_>>().join("\n");
    let lines = source_lines(&preview, language);
    let mut surface = FloatingSurface::block().padding_steps(2.0).build();
    if is_error {
        surface = surface.bg(ColorToken::Danger.alpha(0.10));
    }
    surface
        .w(rel(1.0))
        .max_h(220.0)
        .overflow_y(Overflow::Scroll)
        .selectable(true)
        .text_family(FontFamilyToken::Mono)
        .text_xs()
        .text_wrap(TextWrap::Words)
        .children(lines.into_iter().map(text))
}

fn run_scenes(b: &mut BuildCx<'_>, app: App, thread: &str, source: RowSignal<TimelineRow>) -> El {
    let thread_row = b.row_signal(app.data.threads, thread.to_owned());
    let scene_ids = b.memo(move |r| {
        let mut ids = Vec::new();
        r.try_with(source, |row| {
            if let TimelineRow::Work(calls) = row {
                collect_view_ids(&calls.0, &mut ids);
            }
        });
        if ids.is_empty() {
            return ids;
        }
        r.try_with(thread_row, |thread| {
            ids.retain(|id| {
                thread
                    .views
                    .get(id)
                    .is_some_and(|view| is_scene(&view.content))
            });
        });
        ids
    });
    let thread = thread.to_owned();
    col().w(rel(1.0)).min_w(0.0).child(keyed_by(
        "work-run-scenes",
        move |r| r.get(scene_ids),
        move |b, ids| {
            if ids.is_empty() {
                return el();
            }
            col().w(rel(1.0)).min_w(0.0).gap_2().children(
                ids.iter()
                    .map(|id| cards::inline_view_card(b, app, &thread, id)),
            )
        },
    ))
}

fn is_scene(content: &ViewPayload) -> bool {
    matches!(content, ViewPayload::Target(ViewTarget::Scene { .. }))
}

fn collect_view_ids(calls: &[Call], ids: &mut Vec<String>) {
    for call in calls {
        let Some(output) = call.result_output() else {
            continue;
        };
        if let Some(id) = output.get("view_id").and_then(serde_json::Value::as_str)
            && !ids.iter().any(|existing| existing == id)
        {
            ids.push(id.to_owned());
        }
    }
}

fn non_scene_view(app: App, thread: &str, view: &str) -> El {
    let read_thread = thread.to_owned();
    let read_view = view.to_owned();
    let show_thread = thread.to_owned();
    let show_view_id = view.to_owned();
    col().w(rel(1.0)).min_w(0.0).child(keyed_by(
        "work-view-preview",
        move |r| {
            app.data.thread(r, &read_thread).is_some_and(|t| {
                t.views
                    .get(&read_view)
                    .is_some_and(|v| !is_scene(&v.content))
            })
        },
        move |b, &show_view| {
            if show_view {
                views::inline_view(b, app, &show_thread, &show_view_id)
            } else {
                el()
            }
        },
    ))
}

fn subagent_call_row(app: App, parent: &str, seq: u64, call: RowSignal<Call>) -> El {
    let parent = parent.to_owned();
    let test_id = format!("call-{seq}-subagent");
    col().w(rel(1.0)).min_w(0.0).child(keyed_by(
        "subagent-call-row",
        move |r| {
            let c = r.try_get(call)?;
            let title = subagent_arg_title(c.call());
            let child = match_delegated_child(r, app, &parent, &c).map(|summary| SubagentRow {
                id: Some(summary.id.clone()),
                title: crate::bridge::thread_title_text(Some(&summary)).to_owned(),
                status: Some(summary.status),
                failed: summary.status == ThreadStatus::Failed,
            });
            Some((title, child))
        },
        move |_, matched| {
            let Some((title, child)) = matched else {
                return el();
            };
            match child {
                Some(info) => subagent_status_row(app, test_id.clone(), info),
                None => LinearEntry::subagent(format!("subagent · {title}"))
                    .test_id(test_id.clone())
                    .build(),
            }
        },
    ))
}

pub(in crate::thread) fn subagent_status_row(app: App, test_id: String, info: &SubagentRow) -> El {
    let (status_glyph, status_label, tone) = match info.status {
        Some(ThreadStatus::Running) => ("◐", "running", ColorToken::Accent),
        Some(ThreadStatus::WaitingApproval) => ("●", "needs you", ColorToken::Warning),
        Some(ThreadStatus::Failed) => ("×", "failed", ColorToken::Danger),
        Some(ThreadStatus::Idle | ThreadStatus::Dormant) | None => {
            ("✓", "done", ColorToken::TextMuted)
        }
    };
    let mut entry = LinearEntry::subagent(format!("subagent · {}", info.title))
        .trailing(mono_meta(format!("{status_glyph} {status_label}")).text_color(tone))
        .test_id(test_id);
    if let Some(child_id) = info.id.clone() {
        entry = entry.on_press(move |w| app.select(w, &child_id));
    }
    entry.build()
}

pub(in crate::thread) fn stretch_title(calls: &[Call]) -> String {
    if calls.len() == 1 {
        return call_title(&calls[0]);
    }
    let failed = calls.iter().filter(|c| call_failed(c)).count();
    if failed > 0 {
        format!("Explored {} tools ({failed} failed)", calls.len())
    } else {
        format!("Explored {} tools", calls.len())
    }
}

pub(super) fn call_failed(call: &Call) -> bool {
    call.failed()
}

pub(super) fn call_title(call: &Call) -> String {
    let tool = call.call();
    if let Some(path) = tool
        .arguments
        .get("path")
        .and_then(serde_json::Value::as_str)
    {
        let verb = match tool.name.as_str() {
            "fs.read" | "read" => "Read",
            "fs.write" | "write" => "Write",
            "fs.edit" | "edit" | "update" => "Update",
            other => other,
        };
        return format!("{verb}({path})");
    }
    if let Some(cmd) = tool
        .arguments
        .get("command")
        .and_then(serde_json::Value::as_str)
    {
        let short: String = cmd.lines().next().unwrap_or(cmd).chars().take(60).collect();
        return format!("Bash({short})");
    }
    if tool.name == "execute"
        && let Some(code) = tool
            .arguments
            .get("code")
            .and_then(serde_json::Value::as_str)
    {
        let first = code.lines().next().unwrap_or(code).trim();
        let short: String = first.chars().take(60).collect();
        return format!("Execute({short})");
    }
    tool.name.clone()
}

pub(super) fn script_language(tool: &ToolCall) -> (&str, &str) {
    if let Some(code) = tool
        .arguments
        .get("code")
        .and_then(serde_json::Value::as_str)
    {
        return ("js", code);
    }
    if let Some(command) = tool
        .arguments
        .get("command")
        .and_then(serde_json::Value::as_str)
    {
        return ("sh", command);
    }
    if let Some(path) = tool
        .arguments
        .get("path")
        .and_then(serde_json::Value::as_str)
    {
        return (
            source_language(path),
            tool.arguments
                .get("content")
                .and_then(serde_json::Value::as_str)
                .unwrap_or(""),
        );
    }
    ("json", "")
}

pub(super) fn output_language(value: &serde_json::Value, text: &str) -> &'static str {
    if (value.is_object() || value.is_array())
        && (text.trim_start().starts_with('{') || text.trim_start().starts_with('['))
    {
        return "json";
    }
    ""
}

pub(super) fn result_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    }
}
