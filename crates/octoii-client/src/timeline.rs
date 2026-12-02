//! Incremental read-side projections for the Thread Stream and Action Dock.

use std::{collections::BTreeMap, sync::Arc};

use crate::reactive::ThreadProjection;
use octoii_core::{
    agent::ThreadEvent,
    catalog::{ThreadStatus, ThreadSummary},
    llm::ToolCall,
    schema::ThreadId,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ActionDockOrigin {
    CurrentThread,
    Subagent { title: String, role: Option<String> },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RequestPosition {
    Head,
    Queued,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionDockItem {
    pub target_thread: ThreadId,
    pub origin: ActionDockOrigin,
    pub request_id: String,
    pub position: RequestPosition,
}

/// The focused thread's queue precedes active subagents, oldest update first.
/// Resolve only the head of each owning thread's queue.
pub fn action_dock_queue<'a>(
    focused: &str,
    summaries: impl Iterator<Item = &'a ThreadSummary>,
    mut thread: impl FnMut(&str) -> Option<Arc<ThreadProjection>>,
) -> Vec<ActionDockItem> {
    let mut items = Vec::new();
    let mut append = |id: &str, origin: ActionDockOrigin| {
        let Some(state) = thread(id) else {
            return;
        };
        items.extend(
            state
                .pending_approval
                .iter()
                .map(|r| (RequestPosition::Head, r))
                .chain(
                    state
                        .queued_approvals
                        .iter()
                        .map(|r| (RequestPosition::Queued, r)),
                )
                .map(|(position, request)| ActionDockItem {
                    target_thread: id.to_owned(),
                    origin: origin.clone(),
                    request_id: request.id.clone(),
                    position,
                }),
        );
    };
    append(focused, ActionDockOrigin::CurrentThread);
    let mut children: Vec<_> = summaries
        .filter(|s| {
            !s.archived
                && s.lineage.subagent_parent() == Some(focused)
                && matches!(
                    s.status,
                    ThreadStatus::WaitingApproval | ThreadStatus::Running
                )
        })
        .collect();
    children.sort_by_key(|s| (s.updated_hlc, &s.id));
    for s in children {
        append(
            &s.id,
            ActionDockOrigin::Subagent {
                title: s.title.clone(),
                role: s.lineage.role().map(str::to_owned),
            },
        );
    }
    items
}

#[derive(Clone)]
pub struct EventRow(pub Arc<ThreadEvent>);

impl PartialEq for EventRow {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// Pointer-compared shared batch of tool calls so untouched historical work
/// rows compare in O(1) without deep-comparing `Vec<Call>`.
#[derive(Clone, Default)]
pub struct SharedCalls(pub Arc<Vec<Call>>);

impl PartialEq for SharedCalls {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.0 == other.0
    }
}

#[derive(Clone, PartialEq)]
pub struct Call {
    pub key: u64,
    source: EventRow,
    result: Option<EventRow>,
    pub progress: Option<EventRow>,
    pub children: SharedCalls,
}

impl Call {
    pub fn call(&self) -> &ToolCall {
        match self.source.0.as_ref() {
            ThreadEvent::ToolCall(call) | ThreadEvent::ScriptToolCall { call, .. } => call,
            _ => unreachable!("call source must be a tool call"),
        }
    }

    pub fn result_output(&self) -> Option<&serde_json::Value> {
        match self.result.as_ref()?.0.as_ref() {
            ThreadEvent::ToolResult { output, .. }
            | ThreadEvent::ScriptToolResult { output, .. } => Some(output),
            _ => None,
        }
    }

    pub fn duration_ms(&self) -> Option<u64> {
        match self.result.as_ref()?.0.as_ref() {
            ThreadEvent::ToolResult { duration_ms, .. } => *duration_ms,
            _ => None,
        }
    }

    pub fn file_diff(&self) -> Option<&octoii_core::agent::StepFileDiff> {
        match self.result.as_ref()?.0.as_ref() {
            ThreadEvent::ToolResult { file_diff, .. } => file_diff.as_ref(),
            _ => None,
        }
    }

    pub fn failed(&self) -> bool {
        self.result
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
                        && output.get("status").and_then(serde_json::Value::as_str)
                            != Some("cancelled")
                }
                _ => false,
            })
            || self.children.0.iter().any(Call::failed)
    }
}

/// One chronological durable row. Tool results and progress update their original call in place.
#[derive(Clone, PartialEq)]
pub enum TimelineItem {
    Event(EventRow),
    Assistant(EventRow),
    Work(SharedCalls),
}

#[derive(Default)]
pub struct Timeline {
    stretch: Option<usize>,
    positions: BTreeMap<String, (usize, usize, Option<usize>)>,
    rows: Vec<(u64, TimelineItem)>,
}

impl Timeline {
    pub fn rows(&self) -> &[(u64, TimelineItem)] {
        &self.rows
    }
    fn add_row(&mut self, seq: u64, row: TimelineItem) -> usize {
        let index = self.rows.len();
        self.rows.push((seq, row));
        index
    }

    /// Returns the index of the work batch affected by this event, if any.
    pub fn push_event(&mut self, seq: u64, event: &Arc<ThreadEvent>) -> Option<usize> {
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
                        let index = self.add_row(seq, TimelineItem::Work(SharedCalls::default()));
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
                let &(row_index, index, None) = self.positions.get(outer_call_id.as_str())? else {
                    return None;
                };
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
                    self.add_row(seq, TimelineItem::Assistant(row()));
                }
                None
            }
            ThreadEvent::UserMessage { .. }
            | ThreadEvent::HarnessActivity(_)
            | ThreadEvent::TurnCancelled
            | ThreadEvent::TurnFailed { .. }
            | ThreadEvent::InterruptNotice { .. }
            | ThreadEvent::CompactionRecap { .. }
            | ThreadEvent::CheckpointReverted { .. }
            | ThreadEvent::PeerExchange { .. }
            | ThreadEvent::ArtifactUpdated { .. }
            | ThreadEvent::DriverHandoffCommitted { .. }
            | ThreadEvent::WorkspaceMoved { .. } => {
                self.stretch = None;
                self.add_row(seq, TimelineItem::Event(row()));
                None
            }
            ThreadEvent::ApprovalResolved(resolution) if resolution.answer().is_some() => {
                self.stretch = None;
                self.add_row(seq, TimelineItem::Event(row()));
                None
            }
            _ => None,
        }
    }

    fn calls_mut(&mut self, index: usize) -> &mut Vec<Call> {
        let TimelineItem::Work(calls) = &mut self.rows[index].1 else {
            unreachable!("indexed tool call belongs to a work row")
        };
        Arc::make_mut(&mut calls.0)
    }
}

#[cfg(test)]
mod tests {
    use octoii_core::{
        agent::{
            ApprovalDecision, ApprovalKind, ApprovalRequest, ApprovalResolution,
            ScriptProgressEvent,
        },
        llm::LlmResponse,
        schema::ThreadLineage,
    };
    use serde_json::json;
    use siphon_store::{HlcTimestamp, ScopeId};

    use super::*;

    fn summary(id: &str, lineage: ThreadLineage, status: ThreadStatus) -> ThreadSummary {
        ThreadSummary {
            id: id.into(),
            scope_id: ScopeId([0; 16]),
            title: id.into(),
            pinned: false,
            archived: false,
            status,
            workspace_id: None,
            lineage,
            latest_excerpt: None,
            context_label: None,
            active_watch_count: 0,
            completed_turn: None,
            active_view_id: None,
            updated_hlc: HlcTimestamp::default(),
        }
    }

    fn question(id: &str) -> ApprovalRequest {
        ApprovalRequest {
            id: id.into(),
            kind: ApprovalKind::Question {
                call_id: id.into(),
                tool_name: "thread.ask".into(),
                prompt: "Continue?".into(),
                options: Vec::new(),
                multi_select: false,
                allow_custom: true,
            },
            review_reason: None,
        }
    }

    #[test]
    fn action_dock_marks_each_owner_head_and_filters_unrelated_or_inactive_threads() {
        use ThreadStatus::{Idle, Running, WaitingApproval};
        let subagent = ThreadLineage::Subagent {
            parent: "parent".into(),
            parent_turn: 5,
            batch_id: None,
            role: Some("verifier".into()),
        };
        let mut archived = summary("archived", subagent.clone(), WaitingApproval);
        archived.archived = true;
        let summaries = [
            summary("worker-b", subagent.clone(), WaitingApproval),
            summary("worker-a", subagent.clone(), Running),
            summary("idle", subagent, Idle),
            archived,
            summary(
                "fork",
                ThreadLineage::Fork {
                    source: "parent".into(),
                    source_seq: 5,
                },
                WaitingApproval,
            ),
            summary(
                "group",
                ThreadLineage::GroupMember {
                    group_id: "group".into(),
                    coordinator: "parent".into(),
                    role: "peer".into(),
                },
                WaitingApproval,
            ),
        ];
        let dock = action_dock_queue("parent", summaries.iter(), |id| {
            let mut thread = ThreadProjection::default();
            thread.pending_approval = Some(question(id));
            thread.queued_approvals = Arc::new(vec![question(&format!("{id}-queued"))]);
            Some(Arc::new(thread))
        });
        let items = dock
            .iter()
            .map(|item| {
                (
                    item.target_thread.as_str(),
                    item.request_id.as_str(),
                    item.position,
                )
            })
            .collect::<Vec<_>>();
        use RequestPosition::{Head, Queued};
        assert_eq!(
            items,
            [
                ("parent", "parent", Head),
                ("parent", "parent-queued", Queued),
                ("worker-a", "worker-a", Head),
                ("worker-a", "worker-a-queued", Queued),
                ("worker-b", "worker-b", Head),
                ("worker-b", "worker-b-queued", Queued),
            ]
        );
        assert_eq!(dock[0].origin, ActionDockOrigin::CurrentThread);
        assert_eq!(
            dock[2].origin,
            ActionDockOrigin::Subagent {
                title: "worker-a".into(),
                role: Some("verifier".into()),
            }
        );
    }

    #[test]
    fn canonical_timeline_routes_script_updates_and_keeps_visible_boundaries() {
        let tool = |id: &str| ToolCall {
            id: id.into(),
            name: "execute".into(),
            arguments: json!({}),
        };
        let empty = ThreadEvent::AssistantTurn(LlmResponse::default());
        let events = [
            ThreadEvent::ToolCall(tool("outer")),
            ThreadEvent::ScriptToolCall {
                outer_call_id: "outer".into(),
                call: tool("child"),
            },
            ThreadEvent::ScriptProgress {
                outer_call_id: "outer".into(),
                generation: 0,
                event: ScriptProgressEvent {
                    id: 1,
                    data: json!("working"),
                },
            },
            ThreadEvent::ScriptToolResult {
                outer_call_id: "outer".into(),
                call_id: "child".into(),
                output: json!({"status": "cancelled"}),
                is_error: true,
            },
            empty,
            ThreadEvent::ToolCall(tool("second")),
            ThreadEvent::ApprovalResolved(ApprovalResolution::uniform(
                &question("question"),
                ApprovalDecision::Approve,
                Some("Continue.".into()),
            )),
            ThreadEvent::ToolCall(tool("third")),
            ThreadEvent::TurnFailed {
                summary: "Failed".into(),
            },
            ThreadEvent::ToolCall(tool("fourth")),
            ThreadEvent::AssistantTurn(LlmResponse {
                generation: Some(10),
                ..Default::default()
            }),
        ];
        let mut timeline = Timeline::default();
        for (seq, event) in (1..).zip(events) {
            let changed = timeline.push_event(seq, &Arc::new(event));
            if (2..=4).contains(&seq) {
                assert_eq!(changed, Some(0));
            }
        }
        let rows = timeline.rows();
        assert_eq!(
            rows.iter().map(|row| row.0).collect::<Vec<_>>(),
            [1, 6, 7, 8, 9, 10, 11]
        );
        let TimelineItem::Work(calls) = &rows[0].1 else {
            panic!("expected script work")
        };
        let [outer] = calls.0.as_slice() else {
            panic!("expected one outer call")
        };
        assert!(outer.progress.is_some());
        assert_eq!(
            outer.children.0[0].result_output(),
            Some(&json!({"status": "cancelled"}))
        );
        assert!(!outer.failed());
        assert!(matches!(&rows[2].1, TimelineItem::Event(event)
            if matches!(event.0.as_ref(), ThreadEvent::ApprovalResolved(resolution)
                if resolution.answer() == Some("Continue."))));
        assert!(matches!(rows[6].1, TimelineItem::Assistant(_)));
    }
}
