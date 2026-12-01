//! Incremental tool runs with lazy payloads and inline scene views.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::button;
use octoii_core::{
    agent::ThreadEvent,
    catalog::{ThreadStatus, ThreadSummary},
    llm::ToolCall,
    stream::AssistantItemId,
    view::{ViewPayload, ViewTarget},
};

use super::{cards::inline_view_card, viewport::MarkdownBlock};
use crate::{
    App,
    bridge::{EventChanges, SharedEvents, thread_title_text},
    design::{
        code::{CodeTone, tool_payload_card},
        disclosure::{disclosure_branch, disclosure_row},
        keyed_by,
        tokens::{SPACE_1, SPACE_2},
        workbench::{StatusGlyph, telemetry},
    },
};

#[derive(Clone)]
pub(super) struct EventRow(pub(super) Arc<ThreadEvent>);

impl PartialEq for EventRow {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// Pointer-compared shared batch of tool calls so untouched historical work
/// rows compare in O(1) without deep-comparing `Vec<Call>`.
#[derive(Clone, Default)]
pub(super) struct SharedCalls(pub(super) Arc<Vec<Call>>);

impl PartialEq for SharedCalls {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.0 == other.0
    }
}

#[derive(Clone, PartialEq)]
pub(super) enum TimelineRow {
    Event(EventRow),
    Work(SharedCalls),
    Assistant {
        sequence: u64,
        event: EventRow,
    },
    Provisional(ProvisionalReply),
    Markdown {
        sequence: Option<u64>,
        block: MarkdownBlock,
        last: bool,
    },
    Thought {
        text: Arc<str>,
        sequence: Option<u64>,
        has_text: bool,
    },
    LiveTools,
    Footer,
}

#[derive(Clone, Default, PartialEq)]
pub(super) struct ProvisionalReply {
    pub(super) blocks: Vec<MarkdownBlock>,
    pub(super) reasoning: Arc<str>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) enum Entry {
    History(u64),
    Assistant(AssistantItemId),
    LiveTools,
    Footer,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct EntryKey {
    thread: Arc<str>,
    pub(super) entry: Entry,
}

impl EntryKey {
    pub(super) fn new(thread: &Arc<str>, entry: Entry) -> Self {
        Self {
            thread: thread.clone(),
            entry,
        }
    }
}

#[derive(Clone, PartialEq)]
pub(super) struct Call {
    pub(super) key: u64,
    source: EventRow,
    result: Option<EventRow>,
    progress: Option<EventRow>,
    children: SharedCalls,
}

impl Call {
    fn call(&self) -> &ToolCall {
        match self.source.0.as_ref() {
            ThreadEvent::ToolCall(call) | ThreadEvent::ScriptToolCall { call, .. } => call,
            _ => unreachable!("call source must be a tool call"),
        }
    }
}

type Row = (u64, TimelineRow);

/// Builds the work groups for the projected history. The watcher owns this state.
#[derive(Default)]
pub(super) struct History {
    source: Option<SharedEvents>,
    stretch: Option<usize>,
    positions: BTreeMap<String, (usize, usize, Option<usize>)>,
    rows: Vec<Row>,
}

impl History {
    pub(super) fn sync(
        &mut self,
        w: &mut WriteCx<'_>,
        list: StateList<EntryKey, TimelineRow>,
        thread: &Arc<str>,
        current: Option<&SharedEvents>,
    ) {
        let Some(current) = current else {
            if self.source.is_some() {
                *self = Self::default();
                replace_history(w, list, thread, &[]);
            }
            return;
        };
        let Some(changes) = current.changes_since(self.source.as_ref()) else {
            return;
        };
        let (range, reset) = match changes {
            EventChanges::Append(range) => (range, false),
            EventChanges::Reset(range) => {
                *self = Self::default();
                (range, true)
            }
        };
        let old_len = self.rows.len();
        let mut changed = BTreeSet::new();
        for (&seq, event) in range {
            if let Some(index) = self.push_event(seq, event)
                && index < old_len
            {
                changed.insert(index);
            }
        }
        self.source = Some(current.clone());

        if reset {
            replace_history(w, list, thread, &self.rows);
            return;
        }
        for (index, (seq, row)) in self.rows.iter().enumerate().skip(old_len) {
            let key = history_key(thread, *seq, row);
            if w.with_row(list, &key, |row| row.is_some()) {
                w.move_row(list, &key, index);
                w.update_row(list, &key, |current| *current = row.clone());
            } else {
                w.insert_row(list, index, key, row.clone());
            }
        }
        for index in changed {
            let (seq, row) = &self.rows[index];
            w.update_row(list, &history_key(thread, *seq, row), |current| {
                *current = row.clone();
            });
        }
    }

    fn add_row(&mut self, seq: u64, row: TimelineRow) -> usize {
        let index = self.rows.len();
        self.rows.push((seq, row));
        index
    }

    /// Returns the row index only when an existing work batch changes.
    fn push_event(&mut self, seq: u64, event: &Arc<ThreadEvent>) -> Option<usize> {
        let row = || EventRow(Arc::clone(event));
        let call_row = || Call {
            key: seq,
            source: row(),
            result: None,
            progress: None,
            children: SharedCalls::default(),
        };
        match event.as_ref() {
            ThreadEvent::ToolCall(call) => {
                let row_index = match self.stretch {
                    Some(index) => index,
                    None => {
                        let index = self.add_row(seq, TimelineRow::Work(SharedCalls::default()));
                        self.stretch = Some(index);
                        index
                    }
                };
                let calls = self.calls_mut(row_index);
                let index = calls.len();
                calls.push(call_row());
                self.positions
                    .insert(call.id.clone(), (row_index, index, None));
                Some(row_index)
            }
            ThreadEvent::ScriptToolCall {
                outer_call_id,
                call,
            } => {
                let &(row_index, index, _) = self.positions.get(outer_call_id.as_str())?;
                let children = Arc::make_mut(&mut self.calls_mut(row_index)[index].children.0);
                let child = children.len();
                children.push(call_row());
                self.positions
                    .insert(call.id.clone(), (row_index, index, Some(child)));
                Some(row_index)
            }
            ThreadEvent::ScriptProgress { outer_call_id, .. } => {
                let &(row_index, index, None) = self.positions.get(outer_call_id.as_str())? else {
                    return None;
                };
                self.calls_mut(row_index)[index].progress = Some(row());
                Some(row_index)
            }
            ThreadEvent::ToolResult { call_id, .. }
            | ThreadEvent::ScriptToolResult { call_id, .. } => {
                let &(row_index, index, child) = self.positions.get(call_id.as_str())?;
                let call = &mut self.calls_mut(row_index)[index];
                let target = match child {
                    Some(child) => &mut Arc::make_mut(&mut call.children.0)[child].result,
                    None => &mut call.result,
                };
                *target = Some(row());
                Some(row_index)
            }
            ThreadEvent::AssistantTurn(reply) => {
                self.stretch = None;
                if reply.generation.is_some()
                    || !reply.text.is_empty()
                    || reply
                        .reasoning
                        .as_ref()
                        .is_some_and(|text| !text.is_empty())
                {
                    self.add_row(
                        seq,
                        TimelineRow::Assistant {
                            sequence: seq,
                            event: row(),
                        },
                    );
                }
                None
            }
            ThreadEvent::UserMessage { .. } => {
                self.stretch = None;
                self.add_row(seq, TimelineRow::Event(row()));
                None
            }
            ThreadEvent::HarnessActivity(_)
            | ThreadEvent::TurnCancelled
            | ThreadEvent::TurnFailed { .. }
            | ThreadEvent::InterruptNotice { .. }
            | ThreadEvent::CompactionRecap { .. }
            | ThreadEvent::CheckpointReverted { .. } => {
                self.stretch = None;
                self.add_row(seq, TimelineRow::Event(row()));
                None
            }
            ThreadEvent::ApprovalResolved(resolution) if resolution.answer().is_some() => {
                self.stretch = None;
                self.add_row(seq, TimelineRow::Event(row()));
                None
            }
            _ => None,
        }
    }

    fn calls_mut(&mut self, index: usize) -> &mut Vec<Call> {
        let TimelineRow::Work(calls) = &mut self.rows[index].1 else {
            unreachable!("indexed tool call belongs to a work row")
        };
        Arc::make_mut(&mut calls.0)
    }
}

fn history_key(thread: &Arc<str>, seq: u64, row: &TimelineRow) -> EntryKey {
    let entry = match row {
        TimelineRow::Assistant { event, .. } => match event.0.as_ref() {
            ThreadEvent::AssistantTurn(reply) => {
                reply.generation.map(AssistantItemId).map(Entry::Assistant)
            }
            _ => unreachable!("assistant row has an assistant event"),
        },
        _ => None,
    };
    EntryKey::new(thread, entry.unwrap_or(Entry::History(seq)))
}

fn replace_history(
    w: &mut WriteCx<'_>,
    list: StateList<EntryKey, TimelineRow>,
    thread: &Arc<str>,
    rows: &[Row],
) {
    let mut next = Vec::with_capacity(rows.len());
    let mut items = BTreeSet::new();
    for (seq, row) in rows {
        let key = history_key(thread, *seq, row);
        if let Entry::Assistant(id) = &key.entry {
            items.insert(*id);
        }
        next.push((key, row.clone()));
    }
    let remaining = w.keys(list).into_iter().filter_map(|key| match key.entry {
        Entry::Footer | Entry::LiveTools => w.get_row(list, &key).map(|row| (key, row)),
        Entry::Assistant(id) if !items.contains(&id) => match w.get_row(list, &key) {
            Some(row @ TimelineRow::Provisional(_)) => Some((key, row)),
            _ => None,
        },
        _ => None,
    });
    next.extend(remaining);
    w.reconcile_list(list, next);
}

pub(super) fn work(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    seq: u64,
    source: RowSignal<TimelineRow>,
) -> El {
    let open = super::viewport::anchored_disclosure(b);
    let thread = thread.to_owned();
    let scenes = run_scenes(b, app, &thread, source);
    let indicator = move |r: &mut ReadCx<'_>| {
        r.try_with(source, |row| match row {
            TimelineRow::Work(calls) => {
                let failed = calls.0.iter().any(call_failed);
                let glyph = match calls.0.as_slice() {
                    [single] => tool_glyph(&single.call().name),
                    _ if failed => StatusGlyph::Failed.icon(),
                    _ => icons::TERMINAL,
                };
                (
                    glyph,
                    if failed {
                        ColorToken::Danger
                    } else {
                        ColorToken::TextMuted
                    },
                )
            }
            _ => (icons::TERMINAL, ColorToken::TextMuted),
        })
        .unwrap_or((icons::TERMINAL, ColorToken::TextMuted))
    };
    col()
        .min_w(0.0)
        .child(disclosure_row(
            b,
            &format!("work-{seq}"),
            open,
            dynamic_work_label(indicator, move |r: &mut ReadCx<'_>| {
                r.try_with(source, |row| match row {
                    TimelineRow::Work(calls) => stretch_title(&calls.0),
                    _ => String::new(),
                })
                .unwrap_or_default()
            }),
            move |b| {
                let calls = call_rows(b, move |r| {
                    r.try_with(source, |row| match row {
                        TimelineRow::Work(calls) => Some(calls.clone()),
                        _ => None,
                    })
                    .flatten()
                });
                let thread = thread.clone();
                disclosure_branch(keyed(
                    move |r| r.len(calls) == 1,
                    move |b, single| {
                        if *single {
                            let call = b.row_signal(calls, seq);
                            call_detail(b, app, &thread, seq, call)
                        } else {
                            let thread = thread.clone();
                            col()
                                .w(rel(1.0))
                                .min_w(0.0)
                                .gap(SPACE_1)
                                .child(each(calls, move |b, &seq, call| {
                                    call_line(b, app, &thread, seq, call)
                                }))
                        }
                    },
                ))
                .contain_content()
            },
        ))
        .child(scenes)
}

fn run_scenes(b: &mut BuildCx<'_>, app: App, thread: &str, source: RowSignal<TimelineRow>) -> El {
    let thread = Arc::<str>::from(thread);
    let read_thread = thread.clone();
    let scenes = b.list();
    b.watch(
        move |r| {
            let mut ids = Vec::new();
            let _ = r.try_with(source, |row| {
                if let TimelineRow::Work(calls) = row {
                    collect_view_ids(&calls.0, &mut ids);
                }
            });
            if !ids.is_empty() {
                if let Some(thread) = app.data.thread(r, &read_thread) {
                    ids.retain(|id| {
                        thread
                            .views
                            .get(id)
                            .is_some_and(|view| is_scene(&view.content))
                    });
                } else {
                    ids.clear();
                }
            }
            ids
        },
        move |w, ids, _| w.reconcile_list(scenes, ids.iter().cloned().map(|id| (id, ())).collect()),
    );
    col().min_w(0.0).child(each(scenes, move |b, id, _| {
        inline_view_card(b, app, &thread, id)
    }))
}

fn is_scene(content: &ViewPayload) -> bool {
    matches!(content, ViewPayload::Target(ViewTarget::Scene { .. }))
}

fn collect_view_ids(calls: &[Call], ids: &mut Vec<String>) {
    for call in calls {
        let view = call
            .result
            .as_ref()
            .and_then(|result| match result.0.as_ref() {
                ThreadEvent::ToolResult { view_id, .. } => view_id.as_deref(),
                ThreadEvent::ScriptToolResult { output, .. } => output.get("view_id")?.as_str(),
                _ => None,
            });
        if let Some(id) = view
            && !ids.iter().any(|existing| existing == id)
        {
            ids.push(id.to_owned());
        }
        collect_view_ids(&call.children.0, ids);
    }
}

fn call_rows(
    b: &mut BuildCx<'_>,
    read: impl Fn(&mut ReadCx<'_>) -> Option<SharedCalls> + 'static,
) -> StateList<u64, Call> {
    let list = b.list();
    b.watch(read, move |w, next, previous| {
        let mut old = previous
            .and_then(Option::as_ref)
            .into_iter()
            .flat_map(|calls| calls.0.iter())
            .peekable();
        for (index, call) in next.iter().flat_map(|calls| calls.0.iter()).enumerate() {
            while let Some(removed) = old.next_if(|previous| previous.key < call.key) {
                w.remove_row(list, &removed.key);
            }
            match old.next_if(|previous| previous.key == call.key) {
                None => w.insert_row(list, index, call.key, call.clone()),
                Some(previous) if previous != call => {
                    w.update_row(list, &call.key, |row| row.clone_from(call));
                }
                Some(_) => {}
            }
        }
        for removed in old {
            w.remove_row(list, &removed.key);
        }
    });
    list
}

pub(super) fn stretch_title(calls: &[Call]) -> String {
    if let [call] = calls {
        return call_title(call);
    }
    let failed = calls.iter().filter(|call| call_failed(call)).count();
    let count = calls.len();
    if failed == 0 {
        format!("{count} tool calls")
    } else {
        format!("{count} tool calls · {failed} failed")
    }
}

fn call_failed(call: &Call) -> bool {
    call.result
        .as_ref()
        .is_some_and(|event| match event.0.as_ref() {
            ThreadEvent::ToolResult {
                is_error: true,
                interrupted: false,
                ..
            } => true,
            ThreadEvent::ScriptToolResult {
                is_error, output, ..
            } => {
                *is_error
                    && output.get("status").and_then(serde_json::Value::as_str) != Some("cancelled")
            }
            _ => false,
        })
        || call.children.0.iter().any(call_failed)
}

fn tool_glyph(name: &str) -> icons::LucideIcon {
    match name {
        "execute" => icons::CODE,
        "fs.read" => icons::FILE_TEXT,
        "fs.write" | "fs.edit" => icons::PENCIL,
        "shell.process" => icons::TERMINAL,
        "shell.terminal" => icons::SQUARE_TERMINAL,
        "web.search" => icons::SEARCH,
        "web.fetch" | "browser.open" => icons::GLOBE,
        "view" | "surface" => icons::PANEL_TOP,
        _ => icons::WRENCH,
    }
}

fn call_title(call: &Call) -> String {
    let tool = call.call();
    let mut title = if tool.name == "execute" {
        let (label, _) = script_language(tool);
        let count = call.children.0.len();
        match count {
            0 => label.to_owned(),
            1 => format!("{label} · 1 call"),
            _ => format!("{label} · {count} calls"),
        }
    } else {
        let subject = ["path", "command", "query", "title", "url"]
            .iter()
            .find_map(|key| tool.arguments.get(key).and_then(|value| value.as_str()));
        subject.map_or_else(
            || tool.name.clone(),
            |subject| {
                let end = subject
                    .char_indices()
                    .find(|&(index, ch)| index >= 160 || matches!(ch, '\n' | '\r'));
                match end {
                    Some((index, _)) => format!("{} · {}…", tool.name, &subject[..index]),
                    None => format!("{} · {subject}", tool.name),
                }
            },
        )
    };
    if matches!(
        call.result.as_ref().map(|event| event.0.as_ref()),
        Some(ThreadEvent::ToolResult {
            interrupted: true,
            ..
        })
    ) {
        title.push_str(" · Stopped");
    } else if call_failed(call) {
        title.push_str(" · Failed");
    }
    title
}

fn script_language(tool: &ToolCall) -> (&'static str, &'static str) {
    let typescript = tool
        .arguments
        .get("language")
        .and_then(serde_json::Value::as_str)
        == Some("typescript")
        || tool
            .arguments
            .get("code")
            .and_then(serde_json::Value::as_str)
            .and_then(|code| code.lines().next())
            .is_some_and(|line| line.trim() == "// @typescript");
    if typescript {
        ("TypeScript", "ts")
    } else {
        ("JavaScript", "js")
    }
}

fn call_line(b: &mut BuildCx<'_>, app: App, thread: &str, seq: u64, call: RowSignal<Call>) -> El {
    if b.read(|r| {
        r.try_with(call, |call| {
            matches!(call.call().name.as_str(), "thread.delegate" | "thread.fork")
        })
        .unwrap_or(false)
    }) {
        return subagent_call_row(app, thread, seq, call);
    }
    let indicator = move |r: &mut ReadCx<'_>| {
        r.try_with(call, |call| {
            (
                tool_glyph(&call.call().name),
                if call_failed(call) {
                    ColorToken::Danger
                } else {
                    ColorToken::TextMuted
                },
            )
        })
        .unwrap_or((icons::WRENCH, ColorToken::TextMuted))
    };
    let open = super::viewport::anchored_disclosure(b);
    let thread = thread.to_owned();
    disclosure_row(
        b,
        &format!("call-{seq}"),
        open,
        dynamic_work_label(indicator, move |r: &mut ReadCx<'_>| {
            r.try_with(call, call_title).unwrap_or_default()
        }),
        move |b| disclosure_branch(call_detail(b, app, &thread, seq, call)),
    )
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct SubagentRow {
    pub(super) id: Option<String>,
    pub(super) title: String,
    pub(super) status: Option<ThreadStatus>,
    pub(super) failed: bool,
}

fn subagent_arg_title(tool: &ToolCall) -> String {
    ["title", "role", "task"]
        .iter()
        .find_map(|key| tool.arguments.get(key).and_then(|v| v.as_str()))
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map_or_else(
            || "Subagent".to_owned(),
            |s| {
                let end = s.char_indices().find(|&(i, c)| i >= 60 || c == '\n');
                match end {
                    Some((i, _)) => format!("{}…", &s[..i]),
                    None => s.to_owned(),
                }
            },
        )
}

pub(super) fn match_delegated_child(
    r: &mut ReadCx<'_>,
    app: App,
    parent: &str,
    call: &Call,
) -> Option<ThreadSummary> {
    let output = call
        .result
        .as_ref()
        .and_then(|event| match event.0.as_ref() {
            ThreadEvent::ToolResult { output, .. }
            | ThreadEvent::ScriptToolResult { output, .. } => Some(output),
            _ => None,
        });
    let thread_id = output
        .and_then(|v| v.get("thread_id").and_then(|s| s.as_str()))
        .map(str::to_owned);
    let scope_hex = output
        .and_then(|v| v.get("scope_id").and_then(|s| s.as_str()))
        .map(str::to_owned);
    let fallback_title = call
        .call()
        .arguments
        .get("title")
        .and_then(|v| v.as_str())
        .map(str::to_owned);
    r.with(app.data.catalog, |catalog| {
        if let Some(id) = thread_id.as_deref()
            && let Some(summary) = catalog.threads.get(id)
        {
            return Some(summary.clone());
        }
        if let Some(hex_id) = scope_hex.as_deref()
            && let Some(summary) = catalog.threads.values().find(|s| {
                let encoded: String = s.scope_id.0.iter().map(|b| format!("{b:02x}")).collect();
                encoded == hex_id
            })
        {
            return Some(summary.clone());
        }
        fallback_title.as_deref().and_then(|title| {
            catalog
                .threads
                .values()
                .find(|s| s.parent_thread_id.as_deref() == Some(parent) && s.title == title)
                .cloned()
        })
    })
}

fn subagent_call_row(app: App, parent: &str, seq: u64, call: RowSignal<Call>) -> El {
    let parent = parent.to_owned();
    row().w(rel(1.0)).min_w(0.0).child(keyed_by(
        "subagent-call-row",
        move |r| {
            let call_val = r.try_with(call, Clone::clone)?;
            let matched = match_delegated_child(r, app, &parent, &call_val);
            let title = matched
                .as_ref()
                .map(|s| thread_title_text(Some(s)).to_owned())
                .unwrap_or_else(|| subagent_arg_title(call_val.call()));
            Some(SubagentRow {
                id: matched.as_ref().map(|s| s.id.clone()),
                title,
                status: matched.map(|s| s.status),
                failed: call_failed(&call_val),
            })
        },
        move |_, row| match row {
            Some(row) => subagent_status_row(app, format!("subagent-call-{seq}"), row),
            None => el(),
        },
    ))
}

pub(super) fn subagent_status_row(app: App, test_id: String, info: &SubagentRow) -> El {
    let (status_label, status_tone) = if info.failed || info.status == Some(ThreadStatus::Failed) {
        ("× failed", ColorToken::Danger)
    } else {
        match info.status {
            Some(ThreadStatus::WaitingApproval) => ("! waiting", ColorToken::Warning),
            Some(ThreadStatus::Idle | ThreadStatus::Dormant) => {
                ("✓ settled", ColorToken::TextMuted)
            }
            Some(ThreadStatus::Running) | None => ("◐ running", ColorToken::TextMuted),
            Some(ThreadStatus::Failed) => ("× failed", ColorToken::Danger),
        }
    };
    let target = info.id.clone();
    let label = format!("▸ subagent · {}", info.title);
    let inner = row()
        .w(rel(1.0))
        .min_w(0.0)
        .min_h(26.0)
        .px(SPACE_2)
        .rounded(6.0)
        .gap(SPACE_2)
        .align(AlignItems::Center)
        .child(
            telemetry(label)
                .min_w(0.0)
                .grow(1.0)
                .max_lines(1)
                .text_overflow(TextOverflow::Ellipsis)
                .text_size(12.0)
                .text_color(ColorToken::TextMuted),
        )
        .child(
            telemetry(status_label)
                .shrink(0.0)
                .text_size(11.5)
                .text_color(status_tone),
        )
        .child(show(
            move |_| target.is_some(),
            |_| {
                telemetry("↗")
                    .text_size(11.5)
                    .text_color(ColorToken::TextMuted)
            },
        ));
    if let Some(child_id) = info.id.clone() {
        button("")
            .sm()
            .ghost()
            .on_press(move |w| app.select(w, &child_id))
            .build()
            .test_id(test_id)
            .label(format!("Open subagent {}", info.title))
            .w(rel(1.0))
            .min_h(26.0)
            .p(0.0)
            .border(0.0)
            .bg(Color::TRANSPARENT)
            .hover(|style| style.bg(ColorToken::Text.alpha(0.04)))
            .child(inner)
    } else {
        inner.test_id(test_id)
    }
}

fn call_detail(b: &mut BuildCx<'_>, app: App, thread: &str, seq: u64, call: RowSignal<Call>) -> El {
    let Some(tool) = b.read(|r| r.try_with(call, |call| call.call().clone())) else {
        return el();
    };
    let children = call_rows(b, move |r| r.try_with(call, |call| call.children.clone()));
    let result_thread = thread.to_owned();
    let child_thread = thread.to_owned();
    let (input_label, input_lang, input) = if tool.name == "execute" {
        let source = result_text(tool.arguments.get("code").unwrap_or(&tool.arguments));
        let (label, language) = script_language(&tool);
        (label, language, source)
    } else if matches!(tool.name.as_str(), "shell" | "shell.process")
        && let Some(command) = tool.arguments.get("command").and_then(|v| v.as_str())
    {
        ("Command", "sh", command.to_owned())
    } else {
        (
            "Input",
            "json",
            serde_json::to_string_pretty(&tool.arguments)
                .unwrap_or_else(|_| tool.arguments.to_string()),
        )
    };
    col()
        .w(rel(1.0))
        .min_w(0.0)
        .gap(SPACE_2)
        .child(tool_payload_card(
            b,
            app,
            input_label,
            input,
            input_lang,
            CodeTone::Neutral,
            format!("call-input-{seq}"),
        ))
        .child(each(children, move |b, &seq, child| {
            call_line(b, app, &child_thread, seq, child)
        }))
        .child(keyed_by(
            "script-progress",
            move |r| r.try_with(call, |call| call.progress.clone()).flatten(),
            move |b, event| match event.as_ref().map(|event| event.0.as_ref()) {
                Some(ThreadEvent::ScriptProgress { event, .. }) => {
                    let body = result_text(&event.data);
                    let lang = output_language(&event.data, &body);
                    tool_payload_card(
                        b,
                        app,
                        "Progress",
                        body,
                        lang,
                        CodeTone::Neutral,
                        format!("call-progress-{seq}"),
                    )
                }
                _ => el(),
            },
        ))
        .child(keyed_by(
            "tool-result",
            move |r| r.try_with(call, |call| call.result.clone()).flatten(),
            move |b, event| match event.as_ref().map(|event| event.0.as_ref()) {
                Some(ThreadEvent::ToolResult {
                    output,
                    view_id,
                    is_error,
                    interrupted,
                    ..
                }) => {
                    let (label, tone) = if *interrupted {
                        ("Output · Stopped", CodeTone::Neutral)
                    } else if *is_error {
                        ("Output · Error", CodeTone::Error)
                    } else {
                        ("Output", CodeTone::Neutral)
                    };
                    let body = result_text(output);
                    let lang = output_language(output, &body);
                    let card = tool_payload_card(
                        b,
                        app,
                        label,
                        body,
                        lang,
                        tone,
                        format!("call-result-{seq}"),
                    );
                    match view_id {
                        Some(view) => col()
                            .w(rel(1.0))
                            .min_w(0.0)
                            .gap(SPACE_2)
                            .child(card)
                            .child(non_scene_view(app, &result_thread, view)),
                        None => card,
                    }
                }
                Some(ThreadEvent::ScriptToolResult {
                    output, is_error, ..
                }) => {
                    let (label, tone) = if output.get("status").and_then(serde_json::Value::as_str)
                        == Some("cancelled")
                    {
                        ("Output · Stopped", CodeTone::Neutral)
                    } else if *is_error {
                        ("Output · Error", CodeTone::Error)
                    } else {
                        ("Output", CodeTone::Neutral)
                    };
                    let body = result_text(output);
                    let lang = output_language(output, &body);
                    tool_payload_card(
                        b,
                        app,
                        label,
                        body,
                        lang,
                        tone,
                        format!("call-result-{seq}"),
                    )
                }
                _ => el(),
            },
        ))
}

fn non_scene_view(app: App, thread: &str, view: &str) -> El {
    let thread = thread.to_owned();
    let view = view.to_owned();
    let scene_thread = thread.clone();
    let scene_view = view.clone();
    col().min_w(0.0).child(show(
        move |r| {
            !app.data.thread(r, &scene_thread).is_some_and(|thread| {
                thread
                    .views
                    .get(&scene_view)
                    .is_some_and(|view| is_scene(&view.content))
            })
        },
        move |b| inline_view_card(b, app, &thread, &view),
    ))
}

fn output_language(value: &serde_json::Value, text: &str) -> &'static str {
    if !value.is_string() || text.trim_start().starts_with(['{', '[']) {
        "json"
    } else {
        ""
    }
}

fn result_text(value: &serde_json::Value) -> String {
    value.as_str().map(str::to_owned).unwrap_or_else(|| {
        serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string())
    })
}

fn dynamic_work_label(
    indicator: impl Fn(&mut ReadCx<'_>) -> (icons::LucideIcon, ColorToken) + 'static,
    caption: impl IntoText,
) -> impl IntoView {
    work_header(
        keyed_by("work-icon", indicator, |_, &(glyph, tone)| {
            work_icon(glyph, tone)
        }),
        caption,
    )
}

pub(super) fn work_label(
    glyph: icons::LucideIcon,
    icon_tone: ColorToken,
    caption: impl IntoText,
) -> impl IntoView {
    work_header(work_icon(glyph, icon_tone), caption)
}

fn work_icon(glyph: icons::LucideIcon, tone: ColorToken) -> El {
    icon(glyph.into())
        .w(14.0)
        .h(13.0)
        .me(SPACE_2)
        .shrink(0.0)
        .text_color(tone)
        .a11y_hidden()
}

#[ui]
fn work_header(leading: impl IntoView, caption: impl IntoText) -> impl IntoView {
    let caption = telemetry(caption)
        .min_h(20.0)
        .min_w(0.0)
        .align(AlignItems::Center)
        .max_lines(1)
        .text_overflow(TextOverflow::Ellipsis)
        .text_size(12.5)
        .text_color(ColorToken::TextMuted);
    (leading, caption)
}

#[cfg(test)]
mod tests {
    use octara::{
        Input,
        model::input::HostReply,
        runtime::{
            ReactiveWorld,
            graph::{delta::Changes, list::ListDelta},
        },
    };
    use octara_inspect::HeadlessDriver;
    use octoii_client::DeviceId;
    use octoii_core::llm::LlmResponse;

    use super::*;

    fn tool(id: &str, name: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            name: name.into(),
            arguments: serde_json::json!({}),
        }
    }

    fn user() -> Arc<ThreadEvent> {
        Arc::new(ThreadEvent::UserMessage {
            parts: vec![],
            active_view: None,
            sender_device: DeviceId([0; 32]),
        })
    }

    #[test]
    fn work_disclosure_retains_click_target_and_caption_through_updates() {
        let mut driver = HeadlessDriver::default();
        let app = driver.app_mut();
        let failed = app.build(|b| b.signal(false)).unwrap();
        let window = app
            .open_window(WindowOptions::default(), move |b| {
                let open = b.signal(false);
                disclosure_row(
                    b,
                    "work-1",
                    open.into(),
                    dynamic_work_label(
                        move |r| {
                            let tone = if r.get(failed) {
                                ColorToken::Danger
                            } else {
                                ColorToken::TextMuted
                            };
                            (icons::FILE_TEXT, tone)
                        },
                        move |r: &mut ReadCx<'_>| {
                            if r.get(failed) {
                                "read · notes.txt · Failed"
                            } else {
                                "read · notes.txt"
                            }
                        },
                    ),
                    |_| text("Tool result"),
                )
            })
            .unwrap();
        let tree = app.runtime().window(window).unwrap().tree();
        let trigger = tree.test_ids("work-1-trigger")[0];
        let target = tree.guard(trigger);
        let caption = tree
            .subtree(trigger)
            .find(|&node| {
                tree.text(node)
                    .is_some_and(|slot| slot.text.as_ref() == "read · notes.txt")
            })
            .expect("caption is part of the disclosure button");
        assert_eq!(tree.semantics(trigger).unwrap().expanded, Some(false));
        assert!(tree.test_ids("work-1-content").is_empty());

        for expanded in [true, false] {
            app.dispatch(
                window,
                Input::Host(HostReply::AccessibilityAction {
                    target,
                    action: A11yAction::Press,
                }),
            )
            .unwrap();
            app.update(|w| w.set(failed, expanded)).unwrap();

            let tree = app.runtime().window(window).unwrap().tree();
            assert_eq!(tree.test_ids("work-1-trigger"), &[trigger]);
            assert_eq!(tree.semantics(trigger).unwrap().expanded, Some(expanded));
            assert_eq!(tree.test_ids("work-1-content").len(), usize::from(expanded));
            assert!(tree.subtree(trigger).any(|node| node == caption));
            assert_eq!(
                tree.text(caption).unwrap().text.as_ref(),
                if expanded {
                    "read · notes.txt · Failed"
                } else {
                    "read · notes.txt"
                }
            );
        }
    }

    #[test]
    fn script_results_update_the_original_collapsible_batch_without_topology_changes() {
        let mut history = History::default();
        let mut events = SharedEvents {
            events: Arc::new(BTreeMap::from([
                (
                    3,
                    Arc::new(ThreadEvent::ToolCall(tool("script", "execute"))),
                ),
                (
                    4,
                    Arc::new(ThreadEvent::ScriptToolCall {
                        outer_call_id: "script".into(),
                        call: tool("child", "read"),
                    }),
                ),
                (5, Arc::new(ThreadEvent::ToolCall(tool("next", "read")))),
            ])),
            revision: 0,
        };
        let thread = Arc::from("thread");
        let batch = EntryKey::new(&thread, Entry::History(3));
        let mut world = ReactiveWorld::new();
        let scope = world.root_scope();
        let list = world.build(scope, None).list();
        history.sync(&mut world.write(scope, None), list, &thread, Some(&events));
        assert_eq!(
            world.read().keys(list).as_slice(),
            std::slice::from_ref(&batch)
        );

        let mut topology = world.read().list_topology_cursor(list);
        let mut values = world.read().list_cursor(list);
        Arc::make_mut(&mut events.events).insert(
            6,
            Arc::new(ThreadEvent::ScriptProgress {
                outer_call_id: "script".into(),
                generation: 1,
                event: octoii_core::agent::ScriptProgressEvent {
                    id: 2,
                    data: serde_json::json!("Reading the file"),
                },
            }),
        );
        Arc::make_mut(&mut events.events).insert(
            7,
            Arc::new(ThreadEvent::ScriptToolResult {
                outer_call_id: "script".into(),
                call_id: "child".into(),
                output: serde_json::json!("missing file"),
                is_error: true,
            }),
        );
        history.sync(&mut world.write(scope, None), list, &thread, Some(&events));
        assert!(matches!(
            world.read().list_topology_changes(list, &mut topology),
            Changes::Delta(changes) if changes.is_empty()
        ));
        assert!(matches!(
            world.read().list_changes(list, &mut values),
            Changes::Delta(changes) if changes == [ListDelta::Update(batch.clone())]
        ));
        let Some(TimelineRow::Work(calls)) = world.read().get_row(list, &batch) else {
            panic!("expected work row");
        };
        assert_eq!(calls.0.len(), 2);
        assert_eq!(calls.0[0].children.0[0].key, 4);
        assert!(
            matches!(calls.0[0].progress.as_ref().map(|event| event.0.as_ref()),
            Some(ThreadEvent::ScriptProgress { generation: 1, event, .. })
                if event.id == 2 && event.data == "Reading the file")
        );
        assert!(call_failed(&calls.0[0]));
        assert!(!call_failed(&calls.0[1]));
    }

    #[test]
    fn incremental_history_preserves_pointer_identity_for_earlier_work_batches() {
        let mut history = History::default();
        let mut events = SharedEvents {
            events: Arc::new(BTreeMap::from([
                (1, Arc::new(ThreadEvent::ToolCall(tool("t1", "read")))),
                (2, Arc::new(ThreadEvent::TurnCancelled)),
            ])),
            revision: 0,
        };
        let thread = Arc::from("thread");
        let first = EntryKey::new(&thread, Entry::History(1));
        let next = EntryKey::new(&thread, Entry::History(3));
        let mut world = ReactiveWorld::new();
        let scope = world.root_scope();
        let list = world.build(scope, None).list();
        history.sync(&mut world.write(scope, None), list, &thread, Some(&events));
        let Some(TimelineRow::Work(first_batch)) = world.read().get_row(list, &first) else {
            panic!("expected first work row");
        };

        let mut values = world.read().list_cursor(list);
        Arc::make_mut(&mut events.events)
            .insert(3, Arc::new(ThreadEvent::ToolCall(tool("t2", "shell"))));
        history.sync(&mut world.write(scope, None), list, &thread, Some(&events));
        assert!(matches!(
            world.read().list_changes(list, &mut values),
            Changes::Delta(changes) if changes == [ListDelta::Insert(next)]
        ));
        let Some(TimelineRow::Work(still_first)) = world.read().get_row(list, &first) else {
            panic!("expected retained work row");
        };
        assert!(Arc::ptr_eq(&first_batch.0, &still_first.0));
    }

    #[test]
    fn a_backfill_or_rewrite_reindexes_even_with_a_coalesced_append() {
        let mut history = History::default();
        let mut events = SharedEvents {
            events: Arc::new(BTreeMap::from([(2, user()), (4, user())])),
            revision: 0,
        };
        let thread = Arc::from("thread");
        let key = |seq| EntryKey::new(&thread, Entry::History(seq));
        let footer = EntryKey::new(&thread, Entry::Footer);
        let mut world = ReactiveWorld::new();
        let scope = world.root_scope();
        let list = world
            .build(scope, None)
            .list_from([(footer.clone(), TimelineRow::Footer)]);
        history.sync(&mut world.write(scope, None), list, &thread, Some(&events));

        let next = Arc::make_mut(&mut events.events);
        next.insert(1, Arc::new(ThreadEvent::TurnCancelled));
        next.insert(4, Arc::new(ThreadEvent::TurnCancelled));
        next.insert(5, user());
        events.revision += 1;
        history.sync(&mut world.write(scope, None), list, &thread, Some(&events));
        assert_eq!(
            world.read().keys(list),
            [key(1), key(2), key(4), key(5), footer]
        );
        assert!(matches!(
            world.read().get_row(list, &key(4)),
            Some(TimelineRow::Event(EventRow(event))) if matches!(event.as_ref(), ThreadEvent::TurnCancelled)
        ));
    }

    #[test]
    fn long_history_append_writes_only_the_new_rows() {
        let turns = 250;
        let mut rows = BTreeMap::new();
        for turn in 0..turns {
            let seq = 5 * turn;
            let id = format!("tool-{turn}");
            rows.insert(seq, user());
            rows.insert(seq + 1, Arc::new(ThreadEvent::ToolCall(tool(&id, "read"))));
            rows.insert(
                seq + 2,
                Arc::new(ThreadEvent::ToolResult {
                    call_id: id,
                    tool_name: "read".into(),
                    output: serde_json::Value::Null,
                    is_error: false,
                    interrupted: false,
                    view_id: None,
                }),
            );
            rows.insert(
                seq + 3,
                Arc::new(ThreadEvent::AssistantTurn(LlmResponse {
                    text: "Result".into(),
                    ..Default::default()
                })),
            );
            rows.insert(seq + 4, Arc::new(ThreadEvent::TurnCancelled));
        }
        let mut events = SharedEvents {
            events: Arc::new(rows),
            revision: 0,
        };
        let mut history = History::default();
        let thread = Arc::from("thread");
        let mut world = ReactiveWorld::new();
        let scope = world.root_scope();
        let list = world.build(scope, None).list();
        history.sync(&mut world.write(scope, None), list, &thread, Some(&events));
        assert_eq!(world.read().len(list), turns as usize * 4);

        let next_seq = 5 * turns;
        let mut values = world.read().list_cursor(list);
        Arc::make_mut(&mut events.events).insert(next_seq, user());
        history.sync(&mut world.write(scope, None), list, &thread, Some(&events));
        assert_eq!(world.read().len(list), turns as usize * 4 + 1);
        assert!(matches!(
            world.read().list_changes(list, &mut values),
            Changes::Delta(changes)
                if changes == [ListDelta::Insert(EntryKey::new(&thread, Entry::History(next_seq)))]
        ));
    }

    #[test]
    fn a_user_boundary_closes_the_current_work_group() {
        let mut history = History::default();
        let failed = Arc::new(ThreadEvent::TurnFailed {
            summary: "Failed".into(),
        });
        history.push_event(4, &failed);
        let stopped = Arc::new(ThreadEvent::TurnCancelled);
        history.push_event(5, &stopped);
        assert_eq!(
            history.rows.iter().map(|row| row.0).collect::<Vec<_>>(),
            [4, 5]
        );
        assert!(history.stretch.is_none());
    }
}
