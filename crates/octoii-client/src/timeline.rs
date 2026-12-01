//! Pure read-side client projections for Octoii's Thread Stream:
//! - [`action_dock_queue`]: unifies pending approvals and structured `Choice` / `SecretRequest`
//!   interactions across the focused Thread and its active Subagents into one ordered dock queue.
//! - [`project_timeline`]: deterministic Plan B chronological timeline fold over durable
//!   [`ThreadEvent`]s + [`CatalogProjection`].

use octoii_core::{
    agent::{ApprovalRequest, PeerExchangeDirection, StepFileDiff, ThreadEvent},
    catalog::ThreadStatus,
    schema::{ArtifactId, ThreadId},
};

use crate::reactive::{CatalogProjection, Projection, ThreadProjection};

/// Origin of a pending item inside the unified bottom Action Dock.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ActionDockOrigin {
    CurrentThread,
    Subagent {
        thread_id: ThreadId,
        title: String,
        role: Option<String>,
    },
}

/// One actionable approval, structured `Choice`, or `SecretRequest` waiting in the bottom dock.
#[derive(Clone, Debug)]
pub struct ActionDockItem {
    pub target_thread: ThreadId,
    pub origin: ActionDockOrigin,
    pub request: ApprovalRequest,
}

/// Aggregates pending requests from `focused_thread` (head + queued) and all active
/// `ThreadLineage::Subagent` children of `focused_thread` into one deterministic queue.
pub fn action_dock_queue(projection: &Projection, focused_thread: &str) -> Vec<ActionDockItem> {
    let mut items = Vec::new();
    if let Some(thread) = projection.threads.get(focused_thread) {
        for request in thread
            .pending_approval
            .iter()
            .chain(thread.queued_approvals.iter())
        {
            items.push(ActionDockItem {
                target_thread: focused_thread.to_owned(),
                origin: ActionDockOrigin::CurrentThread,
                request: request.clone(),
            });
        }
    }

    let mut subagents: Vec<_> = projection
        .catalog
        .threads
        .values()
        .filter(|summary| {
            !summary.archived
                && summary.lineage.subagent_parent() == Some(focused_thread)
                && matches!(
                    summary.status,
                    ThreadStatus::WaitingApproval | ThreadStatus::Running
                )
        })
        .collect();
    subagents.sort_by_key(|left| left.updated_hlc);

    for child in subagents {
        let Some(child_thread) = projection.threads.get(&child.id) else {
            continue;
        };
        let origin = ActionDockOrigin::Subagent {
            thread_id: child.id.clone(),
            title: child.title.clone(),
            role: child.lineage.role().map(str::to_owned),
        };
        for request in child_thread
            .pending_approval
            .iter()
            .chain(child_thread.queued_approvals.iter())
        {
            items.push(ActionDockItem {
                target_thread: child.id.clone(),
                origin: origin.clone(),
                request: request.clone(),
            });
        }
    }

    items
}

/// Plan B chronological timeline item derived purely from durable thread events.
#[derive(Clone, Debug)]
pub enum TimelineItem {
    ExploredBurst {
        first_seq: u64,
        last_seq: u64,
        file_count: usize,
        thinking_ms: u64,
    },
    FileEdit {
        seq: u64,
        call_id: String,
        diff: StepFileDiff,
        duration_ms: Option<u64>,
    },
    CommandRun {
        seq: u64,
        call_id: String,
        tool_name: String,
        is_error: bool,
        duration_ms: Option<u64>,
    },
    PeerDispatch {
        seq: u64,
        direction: PeerExchangeDirection,
        peer_thread: ThreadId,
        peer_title: String,
        peer_context: Option<String>,
        excerpt: String,
        artifact_ids: Vec<ArtifactId>,
        diff_stat: Option<(u64, u64)>,
    },
    ArtifactChip {
        seq: u64,
        artifact_id: ArtifactId,
        title: String,
        revision: u64,
    },
    AssistantReply {
        seq: u64,
        text: String,
        model_id: Option<String>,
        duration_ms: Option<u64>,
    },
}

/// Projects raw thread events into Plan B chronological timeline items, collapsing
/// consecutive read/search/thought bursts and joining live peer thread titles from `catalog`.
pub fn project_timeline(
    thread: &ThreadProjection,
    catalog: &CatalogProjection,
) -> Vec<TimelineItem> {
    let mut items = Vec::new();
    let mut burst: Option<(u64, u64, usize, u64)> = None;

    let flush_burst = |burst: &mut Option<(u64, u64, usize, u64)>, out: &mut Vec<TimelineItem>| {
        if let Some((first_seq, last_seq, file_count, thinking_ms)) = burst.take() {
            out.push(TimelineItem::ExploredBurst {
                first_seq,
                last_seq,
                file_count,
                thinking_ms,
            });
        }
    };

    for (&seq, event) in thread.events.iter() {
        match event.as_ref() {
            ThreadEvent::ToolResult {
                call_id,
                tool_name,
                is_error,
                duration_ms,
                file_diff,
                ..
            } => {
                if let Some(diff) = file_diff {
                    flush_burst(&mut burst, &mut items);
                    items.push(TimelineItem::FileEdit {
                        seq,
                        call_id: call_id.clone(),
                        diff: diff.clone(),
                        duration_ms: *duration_ms,
                    });
                } else if is_read_only_exploration(tool_name) {
                    let entry = burst.get_or_insert((seq, seq, 0, 0));
                    entry.1 = seq;
                    entry.2 += 1;
                } else {
                    flush_burst(&mut burst, &mut items);
                    items.push(TimelineItem::CommandRun {
                        seq,
                        call_id: call_id.clone(),
                        tool_name: tool_name.clone(),
                        is_error: *is_error,
                        duration_ms: *duration_ms,
                    });
                }
            }
            ThreadEvent::PeerExchange {
                direction,
                peer_thread,
                excerpt,
                artifact_ids,
                diff_stat,
            } => {
                flush_burst(&mut burst, &mut items);
                let summary = catalog.threads.get(peer_thread);
                items.push(TimelineItem::PeerDispatch {
                    seq,
                    direction: *direction,
                    peer_thread: peer_thread.clone(),
                    peer_title: summary.map_or_else(|| peer_thread.clone(), |s| s.title.clone()),
                    peer_context: summary.and_then(|s| s.context_label.clone()),
                    excerpt: excerpt.clone(),
                    artifact_ids: artifact_ids.clone(),
                    diff_stat: *diff_stat,
                });
            }
            ThreadEvent::ArtifactUpdated {
                artifact_id,
                title,
                revision,
            } => {
                flush_burst(&mut burst, &mut items);
                items.push(TimelineItem::ArtifactChip {
                    seq,
                    artifact_id: artifact_id.clone(),
                    title: title.clone(),
                    revision: *revision,
                });
            }
            ThreadEvent::AssistantTurn(response) => {
                if let Some(ms) = response.thinking_ms
                    && ms > 0
                {
                    let entry = burst.get_or_insert((seq, seq, 0, 0));
                    entry.1 = seq;
                    entry.3 += ms;
                }
                if !response.text.trim().is_empty() {
                    flush_burst(&mut burst, &mut items);
                    items.push(TimelineItem::AssistantReply {
                        seq,
                        text: response.text.clone(),
                        model_id: response.model_id.clone(),
                        duration_ms: response.duration_ms,
                    });
                }
            }
            _ => {}
        }
    }
    flush_burst(&mut burst, &mut items);
    items
}

fn is_read_only_exploration(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "fs.read" | "fs.glob" | "fs.grep" | "fs.list" | "memory.read" | "memory.search"
    )
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeMap, sync::Arc};

    use octoii_core::{
        agent::{ApprovalKind, ApprovalRequest, StepFileDiff},
        catalog::ThreadSummary,
        llm::LlmResponse,
        schema::ThreadLineage,
    };
    use serde_json::json;
    use siphon_store::{HlcTimestamp, ScopeId};

    use super::*;

    #[test]
    fn action_dock_aggregates_parent_and_waiting_subagent_requests() {
        let mut catalog = CatalogProjection::default();
        catalog.threads.insert(
            "child-1".into(),
            ThreadSummary {
                id: "child-1".into(),
                scope_id: ScopeId([2; 16]),
                title: "DB migration verification".into(),
                pinned: false,
                archived: false,
                status: ThreadStatus::WaitingApproval,
                workspace_id: None,
                lineage: ThreadLineage::Subagent {
                    parent: "parent".into(),
                    parent_turn: 1,
                    batch_id: Some("b1".into()),
                    role: Some("verifier".into()),
                },
                latest_excerpt: None,
                context_label: None,
                active_watch_count: 0,
                completed_turn: None,
                active_view_id: None,
                updated_hlc: HlcTimestamp::default(),
            },
        );
        let mut threads = BTreeMap::new();
        let mut parent = ThreadProjection::default();
        parent.pending_approval = Some(ApprovalRequest {
            id: "req-parent".into(),
            kind: ApprovalKind::Question {
                call_id: "c1".into(),
                tool_name: "thread.ask".into(),
                prompt: "Proceed?".into(),
                options: Vec::new(),
                multi_select: false,
                allow_custom: true,
            },
            review_reason: None,
        });
        let mut child = ThreadProjection::default();
        child.pending_approval = Some(ApprovalRequest {
            id: "req-child".into(),
            kind: ApprovalKind::Question {
                call_id: "c2".into(),
                tool_name: "thread.ask".into(),
                prompt: "Run migration?".into(),
                options: Vec::new(),
                multi_select: false,
                allow_custom: true,
            },
            review_reason: None,
        });
        threads.insert("parent".into(), Arc::new(parent));
        threads.insert("child-1".into(), Arc::new(child));

        let projection = Projection {
            catalog: Arc::new(catalog),
            threads,
            ..Default::default()
        };
        let dock = action_dock_queue(&projection, "parent");
        assert_eq!(dock.len(), 2);
        assert_eq!(dock[0].target_thread, "parent");
        assert_eq!(dock[0].origin, ActionDockOrigin::CurrentThread);
        assert_eq!(dock[1].target_thread, "child-1");
        assert_eq!(
            dock[1].origin,
            ActionDockOrigin::Subagent {
                thread_id: "child-1".into(),
                title: "DB migration verification".into(),
                role: Some("verifier".into()),
            }
        );
    }

    #[test]
    fn timeline_folds_read_bursts_and_keeps_edits_chronological() {
        let mut events = BTreeMap::new();
        events.insert(
            1,
            Arc::new(ThreadEvent::ToolResult {
                call_id: "r1".into(),
                tool_name: "fs.read".into(),
                output: json!({}),
                is_error: false,
                interrupted: false,
                view_id: None,
                duration_ms: Some(12),
                file_diff: None,
            }),
        );
        events.insert(
            2,
            Arc::new(ThreadEvent::ToolResult {
                call_id: "r2".into(),
                tool_name: "fs.grep".into(),
                output: json!({}),
                is_error: false,
                interrupted: false,
                view_id: None,
                duration_ms: Some(18),
                file_diff: None,
            }),
        );
        events.insert(
            3,
            Arc::new(ThreadEvent::ToolResult {
                call_id: "e1".into(),
                tool_name: "fs.edit".into(),
                output: json!({"path": "src/lib.rs"}),
                is_error: false,
                interrupted: false,
                view_id: None,
                duration_ms: Some(4),
                file_diff: Some(StepFileDiff {
                    path: "src/lib.rs".into(),
                    added: 3,
                    removed: 1,
                    lines: Vec::new(),
                    truncated_lines: 0,
                }),
            }),
        );
        events.insert(
            4,
            Arc::new(ThreadEvent::AssistantTurn(LlmResponse {
                text: "Done.".into(),
                model_id: Some("claude-opus-4".into()),
                duration_ms: Some(1400),
                ..Default::default()
            })),
        );
        let mut thread = ThreadProjection::default();
        thread.events = Arc::new(events);
        let items = project_timeline(&thread, &CatalogProjection::default());
        assert_eq!(items.len(), 3);
        assert!(matches!(
            items[0],
            TimelineItem::ExploredBurst { file_count: 2, .. }
        ));
        assert!(matches!(items[1], TimelineItem::FileEdit { .. }));
        assert!(matches!(
            items[2],
            TimelineItem::AssistantReply {
                duration_ms: Some(1400),
                ..
            }
        ));
    }
}
