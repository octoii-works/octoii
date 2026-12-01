//! Convert durable thread events into the model's multimodal message history.
use std::collections::BTreeSet;

use octoii_core::{
    agent::{MessagePart, ThreadEvent},
    llm::{InputContent, LlmMessage},
    view::ViewEvidence,
};
use serde::Deserialize;
use siphon_db::{DbError, ScopeSnapshot};
use siphon_durable::{ArchivableScope, Clock, DurableError, ReadScopeCx, archive_events};

use crate::Result;

const HOT_EVENT_WINDOW: u64 = 768;
const ARCHIVE_INCREMENT: u64 = 256;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ArchiveWork {
    Idle,
    Pending,
}

#[derive(Default)]
pub(crate) struct ThreadArchive {
    archived_through: u64,
}

impl ThreadArchive {
    /// Archive at most one Siphon segment under the session's existing lease.
    pub(crate) async fn step(
        &mut self,
        scope: &impl ArchivableScope,
        snapshot: &ScopeSnapshot,
        epoch: u64,
        clock: &impl Clock,
    ) -> Result<ArchiveWork> {
        if !snapshot
            .head()
            .and_then(|head| head.lease)
            .is_some_and(|lease| {
                lease.owner == scope.writer()
                    && lease.epoch == epoch
                    && lease.expires_at.physical_ms > clock.now_ms()
            })
        {
            return Ok(ArchiveWork::Idle);
        }
        let end = ReadScopeCx::at(scope, snapshot).event_cursor().await?;
        // Move the target in increments so a short turn does not seal a tiny segment.
        let through = end.saturating_sub(HOT_EVENT_WINDOW) / ARCHIVE_INCREMENT * ARCHIVE_INCREMENT;
        if through <= self.archived_through {
            return Ok(ArchiveWork::Idle);
        }
        let archived = match archive_events(scope, through + 1, epoch, clock.now_ms()).await {
            Ok(Some(receipt)) => receipt.segment.end_seq,
            Ok(None) => through,
            Err(DurableError::Db(DbError::Conflict(_))) => return Ok(ArchiveWork::Pending),
            Err(DurableError::EpochFenced(_)) => return Ok(ArchiveWork::Idle),
            Err(error) => return Err(error.into()),
        };
        self.archived_through = archived;
        Ok(if archived < through {
            ArchiveWork::Pending
        } else {
            ArchiveWork::Idle
        })
    }
}

pub(crate) fn result_media(value: &serde_json::Value) -> Vec<InputContent> {
    fn images(value: &serde_json::Value, output: &mut Vec<InputContent>) {
        if let Ok(content) = InputContent::deserialize(value)
            && !matches!(content, InputContent::InputText { .. })
        {
            output.push(content);
            return;
        }
        if value["type"] == "image"
            && let (Some(blob), Some(media_type)) =
                (value["blob"].as_str(), value["media_type"].as_str())
        {
            output.push(InputContent::InputImage {
                file: octoii_core::llm::FileRef {
                    reference: format!("blob:{blob}"),
                    media_type: media_type.into(),
                    filename: None,
                },
                detail: Default::default(),
            });
        }
        if let Some(resource) = value.get("resource") {
            images(resource, output);
        }
        if let Some(blocks) = value["images"].as_array() {
            for image in blocks {
                images(image, output);
            }
        }
    }
    let mut output = Vec::new();
    images(value, &mut output);
    output
}

fn result_content(value: &serde_json::Value) -> Vec<InputContent> {
    let mut output = result_media(value);
    if output.is_empty() {
        return vec![InputContent::text(value.to_string())];
    }
    let mut metadata = value.clone();
    if let Some(object) = metadata.as_object_mut() {
        object.remove("blob");
        object.remove("images");
    }
    output.insert(0, InputContent::text(metadata.to_string()));
    output
}

pub(crate) fn history<'a>(events: impl Iterator<Item = &'a ThreadEvent>) -> Vec<LlmMessage> {
    let mut messages = Vec::new();
    let mut deferred = Vec::new();
    let mut pending = BTreeSet::new();
    for event in events {
        let message = match event {
            ThreadEvent::UserMessage {
                parts, active_view, ..
            } => {
                let mut content = Vec::new();
                for part in parts {
                    match part {
                        MessagePart::Content(part) => content.push(part.clone()),
                        MessagePart::Quote { label, excerpt, .. } => {
                            content.push(InputContent::text(format!(
                                "Quoted from {label}:\n> {excerpt}"
                            )));
                        }
                        MessagePart::ViewRef(reference) => {
                            if let Some(note) = &reference.note {
                                content.push(InputContent::text(format!(
                                    "Comment on view {}: {note}",
                                    reference.view_id
                                )));
                            }
                            match &reference.evidence {
                                ViewEvidence::Text { snippet } => content.push(InputContent::text(
                                    format!("View {}: {snippet}", reference.view_id),
                                )),
                                ViewEvidence::Snapshot { blob, media_type } => {
                                    content.push(InputContent::InputImage {
                                        file: octoii_core::llm::FileRef {
                                            reference: format!(
                                                "blob:{}",
                                                hex::encode(blob.encode())
                                            ),
                                            media_type: media_type.clone(),
                                            filename: None,
                                        },
                                        detail: Default::default(),
                                    })
                                }
                            }
                        }
                    }
                }
                if let Some(active) = active_view {
                    content.push(InputContent::text(format!(
                        "Active view {}",
                        serde_json::json!(active)
                    )));
                }
                LlmMessage::Content(content)
            }
            ThreadEvent::ThreadSignal(payload) => LlmMessage::Content(vec![InputContent::text(
                format!("Message from another thread:\n{payload}"),
            )]),
            ThreadEvent::PeerExchange {
                direction,
                peer_thread,
                excerpt,
                ..
            } if matches!(
                direction,
                octoii_core::agent::PeerExchangeDirection::Received
                    | octoii_core::agent::PeerExchangeDirection::MergedBack
            ) =>
            {
                let label = match direction {
                    octoii_core::agent::PeerExchangeDirection::MergedBack => {
                        "Fork merged back output"
                    }
                    _ => "Message from peer thread",
                };
                LlmMessage::Content(vec![InputContent::text(format!(
                    "{label} ({peer_thread}):\n{excerpt}"
                ))])
            }
            ThreadEvent::ChildSettled {
                child_id,
                completed_turn,
            } => LlmMessage::Content(vec![InputContent::text(format!(
                "Child thread {child_id} settled at cursor {completed_turn}. Use thread.read or thread.send with include_output_from for its result."
            ))]),
            ThreadEvent::WatchTriggered {
                reason, payload, ..
            } => {
                let mut input = vec![InputContent::text(format!("Watch triggered: {reason}"))];
                if let Some(payload) = payload {
                    input.push(InputContent::text(format!("Watch event data:\n{payload}")));
                }
                LlmMessage::Content(input)
            }
            ThreadEvent::AssistantTurn(reply) => LlmMessage::Assistant {
                text: reply.text.clone(),
                tool_calls: reply.tool_calls.clone(),
            },
            ThreadEvent::ToolResult {
                call_id,
                output,
                is_error,
                ..
            } => LlmMessage::Tool {
                call_id: call_id.clone(),
                output: result_content(output),
                is_error: *is_error,
            },
            _ => continue,
        };
        match &message {
            LlmMessage::Assistant { tool_calls, .. } => {
                pending.extend(tool_calls.iter().map(|call| call.id.clone()))
            }
            LlmMessage::Tool { call_id, .. } => {
                pending.remove(call_id);
            }
            LlmMessage::User(_) | LlmMessage::Content(_) if !pending.is_empty() => {
                deferred.push(message);
                continue;
            }
            _ => {}
        }
        messages.push(message);
        if pending.is_empty() {
            messages.append(&mut deferred);
        }
    }
    messages
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU64;

    use octoii_client::NewThread;
    use octoii_core::{agent::UserMessage, llm::Usage};
    use serde_json::json;
    use siphon_durable::{TurnCommit, claim_and_commit_turn};
    use siphon_store::DeviceId;

    #[tokio::test]
    async fn archive_keeps_the_hot_window_and_paged_cursors_across_segments() {
        let dir = tempfile::tempdir().unwrap();
        let profile = crate::LocalProfile::init(dir.path()).await.unwrap();
        let thread = profile
            .create_thread(NewThread {
                title: "Long session".into(),
                model: "openai/gpt-4.1-mini".into(),
                workspace: None,
                mode: octoii_core::permissions::Mode::Default,
            })
            .await
            .unwrap();
        let scope = profile.scope(thread.scope_id).unwrap();
        let clock = profile.clock();
        let events: Vec<_> = (1_u64..=2200)
            .map(|seq| bytes::Bytes::copy_from_slice(&seq.to_be_bytes()))
            .collect();
        let claim = claim_and_commit_turn(
            &scope,
            scope.begin().await.unwrap(),
            clock.now_ms(),
            NonZeroU64::new(60_000).unwrap(),
            TurnCommit {
                event_appends: events,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let reader = scope.reader();
        let snapshot = reader.snapshot().await.unwrap();
        let mut archive = ThreadArchive::default();
        assert!(matches!(
            archive
                .step(&scope, &snapshot, claim.epoch + 1, &clock)
                .await
                .unwrap(),
            ArchiveWork::Idle
        ));
        assert_eq!(
            reader.snapshot().await.unwrap().ref_hash(),
            snapshot.ref_hash()
        );

        for (expected_hot_start, progress) in
            [(1025, ArchiveWork::Pending), (1281, ArchiveWork::Idle)]
        {
            let snapshot = reader.snapshot().await.unwrap();
            assert_eq!(
                archive
                    .step(&scope, &snapshot, claim.epoch, &clock)
                    .await
                    .unwrap(),
                progress,
            );
            let snapshot = reader.snapshot().await.unwrap();
            let read = ReadScopeCx::at(reader, &snapshot);
            assert_eq!(read.event_cursor().await.unwrap(), 2200);
            assert_eq!(
                read.read_latest_events(2200).await.unwrap()[0].0,
                expected_hot_start
            );
            let start = expected_hot_start - 2;
            let end = expected_hot_start + 2;
            let page = read.read_events_range(start..=end).await.unwrap();
            let expected: Vec<_> = (start..=end)
                .map(|seq| (seq, bytes::Bytes::copy_from_slice(&seq.to_be_bytes())))
                .collect();
            assert_eq!(page, expected);
        }

        let snapshot = reader.snapshot().await.unwrap();
        assert!(matches!(
            archive
                .step(&scope, &snapshot, claim.epoch, &clock)
                .await
                .unwrap(),
            ArchiveWork::Idle
        ));
        assert_eq!(
            reader.snapshot().await.unwrap().ref_hash(),
            snapshot.ref_hash()
        );
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn idle_thread_session_archives_history_under_its_lease() {
        use std::{rc::Rc, time::Duration};

        use octoii_client::TurnOutcome;
        use octoii_core::{agent::InboxItem, permissions::Sandbox, schema::encode};
        use siphon_db::KeyRange;
        use siphon_durable::EVENT_ARCHIVE_PREFIX;

        use crate::{LocalProfile, Node, NodeConfig, node::tests::TestHost};

        tokio::task::LocalSet::new()
            .run_until(Box::pin(async {
                let dir = tempfile::tempdir().unwrap();
                let profile = LocalProfile::init(dir.path()).await.unwrap();
                let thread = profile
                    .create_thread(NewThread {
                        title: "Idle archive".into(),
                        model: "openai/gpt-4.1-mini".into(),
                        workspace: None,
                        mode: octoii_core::permissions::Mode::Default,
                    })
                    .await
                    .unwrap();
                let scope = profile.scope(thread.scope_id).unwrap();
                let clock = profile.clock();
                let seed = claim_and_commit_turn(
                    &scope,
                    scope.begin().await.unwrap(),
                    clock.now_ms(),
                    NonZeroU64::MIN,
                    TurnCommit {
                        event_appends: vec![encode(&ThreadEvent::TurnCancelled).unwrap(); 1024],
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
                let reader = scope.reader();
                let mut changes = reader.watch_range(KeyRange::prefix(EVENT_ARCHIVE_PREFIX)).await.unwrap();
                let node = Rc::new(Node::new(profile, NodeConfig::default(), Rc::new(TestHost { sandbox: Sandbox::Confined })));
                let outcome = node.submit(&thread.id, InboxItem::Cancel).await.unwrap();
                assert!(matches!(outcome, TurnOutcome::Complete(events) if events.len() == 1 && events[0].0 == 1025));

                let snapshot = tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        changes.recv().await.unwrap().unwrap();
                        let snapshot = reader.snapshot().await.unwrap();
                        // A lease epoch change can reset any watch before the archive is ready.
                        if !reader
                            .range(&snapshot, KeyRange::prefix(EVENT_ARCHIVE_PREFIX))
                            .await
                            .unwrap()
                            .is_empty()
                        {
                            break snapshot;
                        }
                    }
                })
                .await
                .unwrap();
                assert_eq!(snapshot.head().unwrap().epoch, seed.epoch + 1);
                assert_eq!(ReadScopeCx::at(reader, &snapshot).read_latest_events(1025).await.unwrap()[0].0, 257);
                node.close_sessions().await;
            }))
            .await;
    }

    #[test]
    fn history_defers_steers_until_all_parallel_tool_results_are_paired() {
        let call = octoii_core::llm::ToolCall {
            id: "c".into(),
            name: "read".into(),
            arguments: json!({}),
        };
        let events = [
            ThreadEvent::AssistantTurn(octoii_core::llm::LlmResponse {
                tool_calls: vec![call],
                usage: Usage::default(),
                ..Default::default()
            }),
            ThreadEvent::from(UserMessage {
                parts: vec![MessagePart::Content(octoii_core::llm::InputContent::text(
                    "steer",
                ))],
                active_view: None,
                sender_device: DeviceId([0; 32]),
            }),
            ThreadEvent::ToolResult {
                call_id: "c".into(),
                tool_name: "read".into(),
                output: json!("ok"),
                is_error: false,
                interrupted: false,
                view_id: None,
                duration_ms: None,
                file_diff: None,
            },
        ];
        let history = history(events.iter());
        assert!(matches!(history[1], LlmMessage::Tool { .. }));
        assert!(matches!(history[2], LlmMessage::Content(_)));
    }
}
