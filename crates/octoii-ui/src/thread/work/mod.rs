//! Transcript timeline history projection, tool call grouping, and subagent linkage.

mod linear;

pub(super) use linear::{stretch_title, subagent_status_row, subagent_worker, work};

use std::{collections::BTreeSet, sync::Arc};

use octara::prelude::*;
use octoii_core::{
    agent::ThreadEvent,
    catalog::{ThreadStatus, ThreadSummary},
    llm::ToolCall,
    stream::AssistantItemId,
};

use super::viewport::MarkdownBlock;
use crate::{
    App,
    bridge::{EventChanges, SharedEvents},
};

pub(super) use octoii_client::timeline::{Call, EventRow, SharedCalls};
use octoii_client::timeline::{Timeline, TimelineItem};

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

/// Applies the client's incremental fold to the Octara list and preserves live row identity.
#[derive(Default)]
pub(super) struct History {
    source: Option<SharedEvents>,
    timeline: Timeline,
}

fn durable_row(seq: u64, item: &TimelineItem) -> TimelineRow {
    match item {
        TimelineItem::Event(event) => TimelineRow::Event(event.clone()),
        TimelineItem::Assistant(event) => TimelineRow::Assistant {
            sequence: seq,
            event: event.clone(),
        },
        TimelineItem::Work(calls) => TimelineRow::Work(calls.clone()),
    }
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
        let old_len = self.timeline.rows().len();
        let mut changed = BTreeSet::new();
        for (&seq, event) in range {
            if let Some(index) = self.timeline.push_event(seq, event)
                && index < old_len
            {
                changed.insert(index);
            }
        }
        self.source = Some(current.clone());

        if reset {
            replace_history(w, list, thread, self.timeline.rows());
            return;
        }
        for (index, (seq, item)) in self.timeline.rows().iter().enumerate().skip(old_len) {
            let row = durable_row(*seq, item);
            let key = history_key(thread, *seq, &row);
            if w.with_row(list, &key, |row| row.is_some()) {
                w.move_row(list, &key, index);
                w.update_row(list, &key, |current| *current = row.clone());
            } else {
                w.insert_row(list, index, key, row.clone());
            }
        }
        for index in changed {
            let (seq, item) = &self.timeline.rows()[index];
            let row = durable_row(*seq, item);
            w.update_row(list, &history_key(thread, *seq, &row), |current| {
                *current = row.clone();
            });
        }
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
    rows: &[(u64, TimelineItem)],
) {
    let mut next = Vec::with_capacity(rows.len());
    let mut items = BTreeSet::new();
    for (seq, item) in rows {
        let row = durable_row(*seq, item);
        let key = history_key(thread, *seq, &row);
        if let Entry::Assistant(id) = &key.entry {
            items.insert(*id);
        }
        next.push((key, row));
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

#[derive(Clone, PartialEq, Eq)]
pub(super) struct SubagentRow {
    pub(super) id: Option<String>,
    pub(super) title: String,
    pub(super) status: Option<ThreadStatus>,
    pub(super) failed: bool,
    pub(super) excerpt: Option<String>,
    pub(super) context_label: Option<String>,
}

pub(super) fn subagent_arg_title(tool: &ToolCall) -> String {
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
    let output = call.result_output();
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
                .find(|s| s.lineage.parent_thread() == Some(parent) && s.title == title)
                .cloned()
        })
    })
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
    use std::collections::BTreeMap;

    use super::linear::call_failed;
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
    fn linear_entry_toggles_details_cleanly_without_losing_target() {
        let mut driver = HeadlessDriver::default();
        let app = driver.app_mut();
        let window = app
            .open_window(WindowOptions::default(), move |b| {
                let open = b.signal(false);
                crate::design::stream::LinearEntry::details("Read(notes.txt)", open.into())
                    .expandable(open.into(), |_| {
                        text("Tool result").test_id("work-1-content")
                    })
                    .test_id("work-1")
                    .build()
            })
            .unwrap();
        let tree = app.runtime().window(window).unwrap().tree();
        let root = tree.test_ids("work-1")[0];
        let trigger = tree
            .subtree(root)
            .find(|&node| {
                tree.semantics(node)
                    .is_some_and(|s| s.role == Some(Role::Button))
            })
            .expect("linear entry header is a button");
        let target = tree.guard(trigger);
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
            let tree = app.runtime().window(window).unwrap().tree();
            assert_eq!(tree.test_ids("work-1-content").len(), usize::from(expanded));
        }
    }

    #[test]
    fn script_results_update_the_original_collapsible_batch_without_topology_changes() {
        let mut history = History::default();
        let mut events = SharedEvents {
            events: Arc::new(
                [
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
                ]
                .into_iter()
                .collect(),
            ),
            revision: Some(0),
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
            events: Arc::new(
                [
                    (1, Arc::new(ThreadEvent::ToolCall(tool("t1", "read")))),
                    (2, Arc::new(ThreadEvent::TurnCancelled)),
                ]
                .into_iter()
                .collect(),
            ),
            revision: Some(0),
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
            events: Arc::new([(2, user()), (4, user())].into_iter().collect()),
            revision: Some(0),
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
        events.revision = Some(1);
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
                    duration_ms: None,
                    file_diff: None,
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
            events: Arc::new(rows.into_iter().collect()),
            revision: Some(0),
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
}
