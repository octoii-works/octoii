//! Tool call timeline grouping (incremental O(Δ) cache with Arc-shared rows),
//! flush-left disclosure rows, semantic tool icons, and syntax-highlighted payload cards.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use octara::prelude::*;
use octara_icons as icons;
use octoii_core::{agent::ThreadEvent, llm::ToolCall};

use super::cards::inline_view_card;
use crate::{
    App,
    bridge::{EventChanges, Events, SharedEvents},
    design::{
        code::{CodeTone, tool_payload_card},
        disclosure::{disclosure_branch, disclosure_row},
        keyed_by,
        tokens::{SPACE_1, SPACE_2},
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
        Arc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Clone, PartialEq)]
pub(super) enum TimelineRow {
    Event(EventRow),
    Work(SharedCalls),
}

#[derive(Clone, PartialEq)]
pub(super) struct Call {
    pub(super) key: u64,
    source: EventRow,
    result: Option<EventRow>,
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

pub(super) const INITIAL_VISIBLE_TURNS: usize = 12;
const TURN_PAGE_SIZE: usize = 12;

type Row = (u64, TimelineRow);

pub(super) enum HistoryEdit<'a> {
    Push(&'a [Row]),
    Prepend(&'a [Row]),
    Update(&'a Row),
    Reset(&'a [Row]),
}

impl HistoryEdit<'_> {
    pub(super) fn apply(self, w: &mut WriteCx<'_>, list: StateList<u64, TimelineRow>) {
        let new_rows = match self {
            Self::Reset(rows) => {
                for key in w.keys(list) {
                    w.remove_row(list, &key);
                }
                rows
            }
            Self::Push(rows) => rows,
            Self::Prepend(rows) => {
                for (index, (seq, row)) in rows.iter().enumerate() {
                    w.insert_row(list, index, *seq, row.clone());
                }
                return;
            }
            Self::Update((seq, row)) => {
                w.update_row(list, seq, |current| *current = row.clone());
                return;
            }
        };
        for (seq, row) in new_rows {
            w.push_row(list, *seq, row.clone());
        }
    }
}

/// Indexes committed events once. The first visible turn stays fixed as events arrive.
#[derive(Default)]
pub(super) struct HistoryCache {
    source: Option<SharedEvents>,
    stretch: Option<usize>,
    positions: BTreeMap<String, (usize, usize, Option<usize>)>,
    rows: Vec<Row>,
    turn_starts: Vec<usize>,
    first_visible: usize,
}

impl HistoryCache {
    pub(super) fn hidden_turns(&self) -> usize {
        self.first_visible
    }

    fn visible_start(&self) -> usize {
        self.turn_starts
            .get(self.first_visible)
            .copied()
            .unwrap_or(0)
    }

    pub(super) fn load_earlier(&mut self, apply: impl FnOnce(HistoryEdit<'_>)) -> Option<u64> {
        let previous = self.first_visible.checked_sub(1)?;
        let end = self.visible_start();
        self.first_visible = self.first_visible.saturating_sub(TURN_PAGE_SIZE);
        apply(HistoryEdit::Prepend(&self.rows[self.visible_start()..end]));
        // Show the preceding turn alongside the part of the transcript we just left.
        Some(self.rows[self.turn_starts[previous]].0)
    }

    pub(super) fn update(
        &mut self,
        events: Option<&Events>,
        revision: u64,
        mut apply: impl FnMut(HistoryEdit<'_>),
    ) {
        let Some(events) = events else {
            if self.source.is_some() {
                *self = Self::default();
                apply(HistoryEdit::Reset(&[]));
            }
            return;
        };
        let current = SharedEvents {
            events: events.clone(),
            revision,
        };
        let Some(changes) = current.changes_since(self.source.as_ref()) else {
            return;
        };
        let (range, reset_window) = match changes {
            EventChanges::Append(range) => (range, None),
            EventChanges::Reset(range) => {
                let visible_turns = self.turn_starts.len() - self.first_visible;
                *self = Self::default();
                (range, Some(INITIAL_VISIBLE_TURNS.max(visible_turns)))
            }
        };
        let visible_start = self.visible_start();
        let old_len = self.rows.len();
        let mut changed = BTreeSet::new();
        for (&seq, event) in range {
            let index = self.push_event(seq, event);
            if let Some(index) = index
                && (visible_start..old_len).contains(&index)
            {
                changed.insert(index);
            }
        }
        self.source = Some(current);

        if let Some(window) = reset_window {
            self.first_visible = self.turn_starts.len().saturating_sub(window);
            apply(HistoryEdit::Reset(&self.rows[self.visible_start()..]));
            return;
        }
        if old_len < self.rows.len() {
            apply(HistoryEdit::Push(&self.rows[old_len..]));
        }
        for index in changed {
            apply(HistoryEdit::Update(&self.rows[index]));
        }
    }

    fn add_row(&mut self, seq: u64, row: TimelineRow) -> usize {
        let index = self.rows.len();
        if self.turn_starts.is_empty()
            || matches!(&row, TimelineRow::Event(event) if matches!(event.0.as_ref(), ThreadEvent::UserMessage { .. }))
        {
            self.turn_starts.push(index);
        }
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
                if !reply.text.is_empty()
                    || reply
                        .reasoning
                        .as_ref()
                        .is_some_and(|text| !text.is_empty())
                {
                    self.add_row(seq, TimelineRow::Event(row()));
                }
                None
            }
            ThreadEvent::UserMessage { .. }
            | ThreadEvent::TurnCancelled
            | ThreadEvent::TurnFailed { .. }
            | ThreadEvent::InterruptNotice { .. }
            | ThreadEvent::CompactionRecap { .. } => {
                self.stretch = None;
                self.add_row(seq, TimelineRow::Event(row()));
                None
            }
            ThreadEvent::ApprovalResolved(resolution) if resolution.answer.is_some() => {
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

pub(super) fn work(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    seq: u64,
    source: RowSignal<TimelineRow>,
) -> El {
    let open = b.signal(false);
    let thread = thread.to_owned();
    let indicator = move |r: &mut ReadCx<'_>| {
        r.try_with(source, |row| match row {
            TimelineRow::Work(calls) => {
                let failed = calls.0.iter().any(call_failed);
                let glyph = match calls.0.as_slice() {
                    [single] => tool_glyph(&single.call().name),
                    _ if failed => icons::CIRCLE_X,
                    _ => icons::LAYERS,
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
            _ => (icons::LAYERS, ColorToken::TextMuted),
        })
        .unwrap_or((icons::LAYERS, ColorToken::TextMuted))
    };
    disclosure_row(
        b,
        &format!("work-{seq}"),
        open.into(),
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
    )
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
    call.result.as_ref().is_some_and(|event| {
        matches!(
            event.0.as_ref(),
            ThreadEvent::ToolResult {
                is_error: true,
                interrupted: false,
                ..
            } | ThreadEvent::ScriptToolResult { is_error: true, .. }
        )
    }) || call.children.0.iter().any(call_failed)
}

fn tool_glyph(name: &str) -> icons::LucideIcon {
    match name {
        "execute" => icons::CODE,
        "read" => icons::FILE_TEXT,
        "write" | "edit" => icons::PENCIL,
        "shell" => icons::TERMINAL,
        "terminal" => icons::SQUARE_TERMINAL,
        "web_search" | "search" => icons::SEARCH,
        "web_fetch" | "browser" => icons::GLOBE,
        "view" | "surface" => icons::PANEL_TOP,
        _ => icons::WRENCH,
    }
}

fn call_title(call: &Call) -> String {
    let tool = call.call();
    let mut title = if tool.name == "execute" {
        let count = call.children.0.len();
        match count {
            0 => "JavaScript".to_owned(),
            1 => "JavaScript · 1 call".to_owned(),
            _ => format!("JavaScript · {count} calls"),
        }
    } else {
        let subject = ["path", "command", "query", "title", "url"]
            .iter()
            .find_map(|key| tool.arguments.get(key).and_then(|value| value.as_str()));
        subject.map_or_else(
            || tool.name.clone(),
            |subject| format!("{} · {subject}", tool.name),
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

fn call_line(b: &mut BuildCx<'_>, app: App, thread: &str, seq: u64, call: RowSignal<Call>) -> El {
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
    let open = b.signal(false);
    let thread = thread.to_owned();
    disclosure_row(
        b,
        &format!("call-{seq}"),
        open.into(),
        dynamic_work_label(indicator, move |r: &mut ReadCx<'_>| {
            r.try_with(call, call_title).unwrap_or_default()
        }),
        move |b| disclosure_branch(call_detail(b, app, &thread, seq, call)),
    )
}

fn call_detail(b: &mut BuildCx<'_>, app: App, thread: &str, seq: u64, call: RowSignal<Call>) -> El {
    let Some(tool) = b.read(|r| r.try_with(call, |call| call.call().clone())) else {
        return el();
    };
    let children = call_rows(b, move |r| r.try_with(call, |call| call.children.clone()));
    let result_thread = thread.to_owned();
    let child_thread = thread.to_owned();
    let (input_label, input_lang, input) = if tool.name == "execute" {
        (
            "JavaScript",
            "js",
            result_text(tool.arguments.get("code").unwrap_or(&tool.arguments)),
        )
    } else if tool.name == "shell"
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
                            .child(inline_view_card(b, app, &result_thread, view)),
                        None => card,
                    }
                }
                Some(ThreadEvent::ScriptToolResult {
                    output, is_error, ..
                }) => {
                    let (label, tone) = if *is_error {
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

fn work_header(leading: impl IntoView, caption: impl IntoText) -> impl IntoView {
    let caption = text(caption)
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
    use std::time::Instant;

    use octara::{
        model::input::HostReply,
        runtime::{
            Input, ReactiveWorld,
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
        let &[_, caption, _] = tree.children(trigger) else {
            panic!("work header should mount directly in the trigger");
        };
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
            assert_eq!(tree.children(trigger)[1], caption);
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
        let mut cache = HistoryCache::default();
        let mut events = Arc::new(BTreeMap::from([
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
        ]));
        let mut world = ReactiveWorld::new();
        let scope = world.root_scope();
        let list = world.build(scope, None).list();
        let mut write = world.write(scope, None);
        cache.update(Some(&events), 0, |edit| edit.apply(&mut write, list));
        assert_eq!(world.read().keys(list), [3]);
        let mut topology = world.read().list_topology_cursor(list);
        let mut values = world.read().list_cursor(list);
        Arc::make_mut(&mut events).insert(
            6,
            Arc::new(ThreadEvent::ScriptToolResult {
                outer_call_id: "script".into(),
                call_id: "child".into(),
                output: serde_json::json!("missing file"),
                is_error: true,
            }),
        );
        let mut write = world.write(scope, None);
        cache.update(Some(&events), 0, |edit| edit.apply(&mut write, list));
        assert!(matches!(
            world.read().list_topology_changes(list, &mut topology),
            Changes::Delta(changes) if changes.is_empty()
        ));
        assert!(matches!(
            world.read().list_changes(list, &mut values),
            Changes::Delta(changes) if matches!(changes.as_slice(), [ListDelta::Update(3)])
        ));
        let Some(TimelineRow::Work(calls)) = world.read().get_row(list, &3) else {
            panic!("expected work row");
        };
        assert_eq!(calls.0.len(), 2);
        assert_eq!(calls.0[0].children.0[0].key, 4);
        assert!(call_failed(&calls.0[0]));
        assert!(!call_failed(&calls.0[1]));
    }

    #[test]
    fn incremental_history_preserves_pointer_identity_for_earlier_work_batches() {
        let mut cache = HistoryCache::default();
        let mut events = Arc::new(BTreeMap::from([
            (1, Arc::new(ThreadEvent::ToolCall(tool("t1", "read")))),
            (2, Arc::new(ThreadEvent::TurnCancelled)),
        ]));
        cache.update(Some(&events), 0, |_| {});
        let TimelineRow::Work(calls) = &cache.rows[0].1 else {
            panic!("expected first work row");
        };
        let first_batch = calls.0.clone();

        Arc::make_mut(&mut events).insert(3, Arc::new(ThreadEvent::ToolCall(tool("t2", "shell"))));
        cache.update(Some(&events), 0, |edit| {
            assert!(matches!(
                edit,
                HistoryEdit::Push([(3, TimelineRow::Work(_))])
            ));
        });
        assert_eq!(cache.rows.len(), 3);
        let TimelineRow::Work(still_first) = &cache.rows[0].1 else {
            panic!("expected first work row");
        };
        assert!(Arc::ptr_eq(&first_batch, &still_first.0));
    }

    #[test]
    fn windows_group_prelude_and_load_older_turns_without_trimming_on_append() {
        let mut history = (2..=27)
            .map(|seq| (seq, user()))
            .collect::<BTreeMap<_, _>>();
        history.insert(0, Arc::new(ThreadEvent::TurnCancelled));
        history.insert(
            1,
            Arc::new(ThreadEvent::TurnFailed {
                summary: "Prelude".into(),
            }),
        );
        let mut events = Arc::new(history);
        let mut cache = HistoryCache::default();
        let mut world = ReactiveWorld::new();
        let scope = world.root_scope();
        let list = world.build(scope, None).list();

        let mut write = world.write(scope, None);
        cache.update(Some(&events), 0, |edit| edit.apply(&mut write, list));
        assert_eq!(cache.turn_starts[..2], [0, 2]);
        assert_eq!(cache.hidden_turns(), 15);
        assert_eq!(world.read().keys(list), (16..=27).collect::<Vec<_>>());
        let mut topology = world.read().list_topology_cursor(list);
        {
            let mut write = world.write(scope, None);
            let anchor = cache.load_earlier(|edit| edit.apply(&mut write, list));
            assert_eq!(anchor, Some(15));
        }
        let Changes::Delta(changes) = world.read().list_topology_changes(list, &mut topology)
        else {
            panic!("paging must emit incremental insertions");
        };
        assert_eq!(changes, (4..16).map(ListDelta::Insert).collect::<Vec<_>>());
        assert_eq!(cache.hidden_turns(), 3);

        Arc::make_mut(&mut events).insert(28, user());
        let mut write = world.write(scope, None);
        cache.update(Some(&events), 0, |edit| edit.apply(&mut write, list));
        assert_eq!(cache.hidden_turns(), 3);
        assert_eq!(world.read().keys(list), (4..=28).collect::<Vec<_>>());
        let mut write = world.write(scope, None);
        assert_eq!(
            cache.load_earlier(|edit| edit.apply(&mut write, list)),
            Some(3)
        );
        assert_eq!(cache.hidden_turns(), 0);
        assert_eq!(world.read().keys(list), (0..=28).collect::<Vec<_>>());
        assert_eq!(
            cache.load_earlier(|_| panic!("history is fully loaded")),
            None
        );
    }

    #[test]
    fn a_backfill_or_rewrite_reindexes_even_with_a_coalesced_append() {
        let mut cache = HistoryCache::default();
        let mut events = Arc::new(BTreeMap::from([(2, user()), (4, user())]));
        cache.update(Some(&events), 0, |_| {});
        let next = Arc::make_mut(&mut events);
        next.insert(1, Arc::new(ThreadEvent::TurnCancelled));
        next.insert(5, user());
        cache.update(Some(&events), 1, |edit| {
            let HistoryEdit::Reset(rows) = edit else {
                panic!("a new history revision must reset the window");
            };
            assert_eq!(
                rows.iter().map(|row| row.0).collect::<Vec<_>>(),
                [1, 2, 4, 5]
            );
        });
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
        let mut events = Arc::new(rows);
        let mut cache = HistoryCache::default();
        let mut world = ReactiveWorld::new();
        let scope = world.root_scope();
        let list = world.build(scope, None).list();
        let mut write = world.write(scope, None);
        cache.update(Some(&events), 0, |edit| edit.apply(&mut write, list));
        assert_eq!(world.read().len(list), INITIAL_VISIBLE_TURNS * 4);
        assert_eq!(cache.hidden_turns(), turns as usize - INITIAL_VISIBLE_TURNS);
        let old_list = world
            .build(scope, None)
            .list_from(cache.rows.iter().cloned());
        Arc::make_mut(&mut events).insert(5 * turns, user());

        let start = Instant::now();
        let mut write = world.write(scope, None);
        cache.update(Some(&events), 0, |edit| {
            assert!(matches!(edit, HistoryEdit::Push([_])));
            edit.apply(&mut write, list);
        });
        let delta_elapsed = start.elapsed();
        let start = Instant::now();
        world
            .write(scope, None)
            .reconcile_list(old_list, cache.rows.clone());
        let reconcile_elapsed = start.elapsed();
        assert_eq!(world.read().len(list), INITIAL_VISIBLE_TURNS * 4 + 1);
        assert_eq!(cache.hidden_turns(), turns as usize - INITIAL_VISIBLE_TURNS);
        eprintln!(
            "{} committed events: push 1 row in {delta_elapsed:?}, full reconcile of {} rows in {reconcile_elapsed:?}",
            events.len(),
            cache.rows.len()
        );
    }
}
