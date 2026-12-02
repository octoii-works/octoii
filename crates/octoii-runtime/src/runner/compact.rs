use std::num::NonZeroUsize;

use bytes::Bytes;
use octoii_core::{
    agent::read_window_events,
    compaction::{self, Compaction, CompactionInput, Retention, Window},
    llm::{LlmMessage, LlmProvider, LlmRequest},
    schema::{decode, encode},
    stream::LiveEventBus,
};

use crate::{Error, Result};

use super::ThreadRunner;

impl ThreadRunner {
    pub(super) async fn compact(&self, payload: &[u8]) -> Result<Bytes> {
        let input: CompactionInput = decode(payload)?;
        let snapshot = self.scope.reader().snapshot().await?;
        let timeline = read_window_events(
            self.scope.reader(),
            &snapshot,
            input.window_start..=u64::MAX,
            self.context_read_mode,
        )
        .await?;
        let mut window = Window::new(&timeline, input.window_start);
        let cut = match input.retention {
            Retention::TokenBudget { initiating_user } => {
                if let Some(user) = initiating_user {
                    window = window.with_initiating_user(user);
                }
                compaction::cut(&window)
            }
            Retention::LatestTurn => compaction::requested_cut(&window),
        }
        .ok_or(Error::InvalidService(
            "context has no compactable completed step",
        ))?;
        #[cfg(debug_assertions)]
        octoii_core::verify::StateVerifier::compaction(&window, cut)
            .map_err(|error| Error::Extension(error.to_string()))?;
        let provider = self.provider(&input.model).await?;
        let entries = window.compacted_entries(cut).collect::<Vec<_>>();
        let context = format!(
            "{}\n{}",
            window.recap.unwrap_or_default(),
            serde_json::to_string(&entries)?
        );
        let response = provider.ai.complete_turn(
            LlmRequest {
                model: provider.model.clone(),
                reasoning: provider.reasoning,
                system: "Summarize the completed work, decisions, evidence and remaining tasks for continuing this conversation. Preserve critical paths and tool outcomes.".into(),
                messages: vec![LlmMessage::User(context)],
                tools: vec![],
                max_output_tokens: 4096,
            },
            &LiveEventBus::new(NonZeroUsize::MIN),
        ).await?;
        provider.persist(&self.profile).await?;
        Ok(encode(&Compaction {
            cut,
            summary: response.text,
        })?)
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use crate::{
        LocalProfile, Node, NodeConfig,
        node::tests::{TestHost, message, models, response, words},
        session::state,
    };
    use octoii_client::{NewThread, TurnOutcome};
    use octoii_core::{
        agent::{AgentPhase, InboxItem, ThreadEvent},
        permissions::{Mode, Sandbox},
    };
    use serde_json::json;
    use siphon_db::KeyRange;
    use std::{num::NonZeroU64, rc::Rc};

    #[tokio::test]
    async fn requested_compaction_writes_a_recap_without_starting_an_assistant_turn() {
        let root = tempfile::tempdir().unwrap();
        let (models, transport, references) = models(vec![
            response(words(&"older response ".repeat(2200))),
            response(words(&"recent response ".repeat(2200))),
            response(words("manual summary")),
        ]);
        let profile = LocalProfile::init(root.path()).await.unwrap();
        let device = profile.device_id();
        let thread = profile
            .create_thread(NewThread {
                title: "Manual compaction".to_owned(),
                model: references[0].clone(),
                workspace: None,
                mode: Mode::Default,
            })
            .await
            .unwrap();
        let node = Rc::new(
            Node::new(
                profile,
                NodeConfig {
                    context_read_mode: crate::ContextReadMode::FullHistory,
                    ..NodeConfig::default()
                },
                Rc::new(TestHost {
                    sandbox: Sandbox::Confined,
                }),
            )
            .with_models(models),
        );
        let open = node.open_thread(&thread.id).await.unwrap();
        let mut session = node.thread_session(&open).await.unwrap();
        session
            .submit(&node, message(device, "Old step"))
            .await
            .unwrap();
        session
            .submit(&node, message(device, "Recent step"))
            .await
            .unwrap();
        let TurnOutcome::Complete(events) = session
            .submit(&node, InboxItem::CompactContext)
            .await
            .unwrap()
        else {
            panic!("manual compaction should finish while this client owns the lease");
        };
        assert!(events.iter().any(|(_, event)| {
            matches!(event, ThreadEvent::CompactionRecap { summary, .. } if summary == "manual summary")
        }), "{events:?}");
        assert!(
            !events
                .iter()
                .any(|(_, event)| matches!(event, ThreadEvent::AssistantTurn(_)))
        );
        assert_eq!(state(&open.scope).await.unwrap().phase, AgentPhase::Idle);
        assert_eq!(transport.requests.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn repeated_compaction_only_summarizes_the_latest_window_slice() {
        let root = tempfile::tempdir().unwrap();
        let workspace = root.path().join("work");
        std::fs::create_dir(&workspace).unwrap();
        let overflow = Bytes::from(format!(
            "data: {}\n\n",
            json!({"type":"error","error":{"code":"context_length_exceeded","message":"maximum context length exceeded"}})
        ));
        let (models, transport, references) = models(vec![
            response(words(&"expired work ".repeat(3000))),
            response(words(&"retained work ".repeat(3000))),
            overflow.clone(),
            response(words("completed work recap")),
            response(words(&"now-retained work ".repeat(2200))),
            overflow,
            response(words("second continuity summary")),
            response(words("continued again")),
        ]);
        let profile = LocalProfile::init(&root.path().join("profile"))
            .await
            .unwrap();
        let device = profile.device_id();
        let thread = profile
            .create_thread(NewThread {
                title: "compact".into(),
                model: references[0].clone(),
                workspace: Some(workspace),
                mode: Mode::Default,
            })
            .await
            .unwrap();
        let node = Rc::new(
            Node::new(
                profile,
                NodeConfig {
                    lease: NonZeroU64::new(2000).unwrap(),
                    reviewer_model: None,
                    ..NodeConfig::default()
                },
                Rc::new(TestHost {
                    sandbox: Sandbox::Confined,
                }),
            )
            .with_models(models),
        );
        let open = node.open_thread(&thread.id).await.unwrap();
        let mut session = node.thread_session(&open).await.unwrap();
        session
            .submit(&node, message(device, "first task"))
            .await
            .unwrap();
        session
            .submit(&node, message(device, "retained task"))
            .await
            .unwrap();
        let first = open.scope.reader().snapshot().await.unwrap();
        let before = open
            .scope
            .reader()
            .range(&first, KeyRange::prefix(octoii_core::schema::EVENTS))
            .await
            .unwrap();
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.submit(&node, message(device, "continue the work")),
        )
        .await
        .unwrap()
        .unwrap();
        let TurnOutcome::Complete(events) = result else {
            panic!("compaction queued")
        };
        assert!(events.iter().any(|(_,event)|matches!(event,ThreadEvent::CompactionRecap {cut,summary} if cut.from==3&&cut.through==2&&summary=="completed work recap")));
        let current = state(&open.scope).await.unwrap();
        assert_eq!(current.active_window_start, 3);
        assert_eq!(current.phase, AgentPhase::Idle);

        let next = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            session.submit(&node, message(device, "resume after the first compaction")),
        )
        .await
        .unwrap()
        .unwrap();
        let TurnOutcome::Complete(events) = next else {
            panic!("second compaction queued")
        };
        assert!(events.iter().any(
            |(_, event)| matches!(event, ThreadEvent::CompactionRecap {cut,summary}
                if cut.from == 5 && cut.through == 4 && summary == "second continuity summary")
        ));
        assert_eq!(state(&open.scope).await.unwrap().active_window_start, 5);
        let snapshot = open.scope.reader().snapshot().await.unwrap();
        for (key, bytes) in before {
            assert_eq!(
                open.scope
                    .reader()
                    .get(&snapshot, &key)
                    .await
                    .unwrap()
                    .unwrap()
                    .as_ref(),
                bytes.as_ref()
            );
        }
        let requests = transport.requests.lock().unwrap();
        assert_eq!(requests.len(), 8);
        let second_summary: serde_json::Value = serde_json::from_slice(requests[6].body()).unwrap();
        let second_summary = second_summary.to_string();
        assert!(!second_summary.contains("expired work"));
        assert!(!second_summary.contains("first task"));
        assert!(!second_summary.contains("compaction_recap"));
        assert_eq!(second_summary.matches("completed work recap").count(), 1);
        assert!(second_summary.contains("retained task"));
        assert!(second_summary.contains("retained work"));
        let last: serde_json::Value =
            serde_json::from_slice(requests.last().unwrap().body()).unwrap();
        assert!(last.to_string().contains("second continuity summary"));
        assert!(!last.to_string().contains("expired work"));
        assert!(last.to_string().contains("now-retained work"));
    }
}
