use octara::{HostCommand, MenuItem, UserAttention};
use octoii_core::agent::{ApprovalDecision, ApprovalOutcome};

use super::*;

fn menu_enabled(commands: &[HostCommand], command: &str) -> Option<bool> {
    let menus = commands.iter().rev().find_map(|item| match item {
        HostCommand::Menus(menus) => Some(menus),
        _ => None,
    })?;
    menus
        .iter()
        .flat_map(|menu| &menu.items)
        .find_map(|item| match item {
            MenuItem::Action { id, enabled, .. } if id == command => Some(*enabled),
            _ => None,
        })
}

fn is_finished_reply(event: &ThreadEvent) -> bool {
    matches!(event, ThreadEvent::AssistantTurn(reply) if reply.text == STREAMED)
}

#[tokio::test]
async fn action_dock_pages_between_owner_heads_and_a_read_only_queued_question() {
    use octoii_core::{
        agent::{AgentPhase, AgentState, ApprovalKind, ApprovalRequest},
        catalog::{ThreadStatus, thread_key},
        schema::{STATE, ThreadLineage},
    };

    let (models, model) = fixture_models(Arc::new(MockTransport::default()));
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let parent = create_thread(&runtime, &model, "Review the report", None).await;
        let worker = create_thread(&runtime, &model, "Verifier", None).await;
        let fork = create_thread(&runtime, &model, "Fork", None).await;
        let group = create_thread(&runtime, &model, "Group member", None).await;
        for id in [&parent, &worker, &fork, &group] {
            runtime.open_thread(id).await.unwrap();
        }
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        ui.press(&sidebar_id(&parent));
        ui.wait_for_title("Review the report").await;

        let store = runtime.reactive();
        let catalog = store.snapshot().catalog.clone();
        let summary = |id: &str, lineage| {
            let mut summary = catalog.threads[id].clone();
            summary.status = ThreadStatus::WaitingApproval;
            summary.lineage = lineage;
            KeyDiff::Put {
                key: thread_key(id),
                value: encode(&summary).unwrap(),
            }
        };
        store
            .durable(
                &Source::Catalog,
                &[
                    summary(
                        &worker,
                        ThreadLineage::Subagent {
                            parent: parent.clone(),
                            parent_turn: 1,
                            batch_id: None,
                            role: Some("verifier".into()),
                        },
                    ),
                    summary(
                        &fork,
                        ThreadLineage::Fork {
                            source: parent.clone(),
                            source_seq: 1,
                        },
                    ),
                    summary(
                        &group,
                        ThreadLineage::GroupMember {
                            group_id: "report".into(),
                            coordinator: parent.clone(),
                            role: "reviewer".into(),
                        },
                    ),
                ],
            )
            .unwrap();
        let question = |id: &str, prompt: &str| ApprovalRequest {
            id: id.into(),
            kind: ApprovalKind::Question {
                call_id: id.into(),
                tool_name: "thread.ask".into(),
                prompt: prompt.into(),
                options: Vec::new(),
                multi_select: false,
                allow_custom: true,
            },
            review_reason: None,
        };
        let project = |thread: &str, pending, queued: &[ApprovalRequest]| {
            let mut state = AgentState::default();
            state.phase = AgentPhase::WaitingApproval;
            state.pending_approval = Some(pending);
            // Seed the serialized kernel record to exercise the standard client fold.
            let mut value = serde_json::to_value(state).unwrap();
            value["queued_approvals"] = json!(queued);
            store
                .durable(
                    &Source::Thread(thread.into()),
                    &[KeyDiff::Put {
                        key: Bytes::from_static(STATE),
                        value: encode(&value).unwrap(),
                    }],
                )
                .unwrap();
        };
        let queued = question("approval-1", "Include the appendix?");
        project(
            &parent,
            question("approval-0", "Review the first section?"),
            std::slice::from_ref(&queued),
        );
        project(&worker, question("approval-0", "Check the sources?"), &[]);
        project(&fork, question("approval-0", "Fork question?"), &[]);
        project(&group, question("approval-0", "Group question?"), &[]);

        ui.wait_for("the parent owns the first of three dock entries", |tree| {
            has_text(tree, "1 / 3") && has_text(tree, "Review the first section?")
        })
        .await;
        assert!(ui.has("ask-allow"));
        assert!(!ui.has("composer"));

        ui.press("action-dock-next");
        ui.wait_for_node("action-dock-queued").await;
        assert!(has_text(&ui.snapshot(), "2 / 3"));
        assert!(has_text(&ui.snapshot(), "Include the appendix?"));
        assert!(!ui.has("ask-allow"));
        assert!(!ui.has("ask-deny"));
        assert!(!ui.has("ask-answer"));
        assert!(!ui.has("approval-open-security"));
        assert!(ui.has("composer"));

        ui.press("action-dock-next");
        ui.wait_for_node("action-dock-origin").await;
        assert!(has_text(&ui.snapshot(), "3 / 3"));
        assert!(has_text(&ui.snapshot(), "Check the sources?"));
        assert_eq!(
            text_of(&ui.snapshot(), "action-dock-origin"),
            Some("↳ Verifier")
        );
        assert!(ui.has("ask-allow"));
        assert!(!ui.has("composer"));

        ui.press("action-dock-prev");
        ui.wait_for_node("action-dock-queued").await;
        project(&parent, queued, &[]);
        ui.wait_for("the selected question becomes actionable", |tree| {
            has_text(tree, "1 / 2")
                && has_text(tree, "Include the appendix?")
                && node(tree, "ask-allow").is_some()
        })
        .await;
        assert!(!ui.has("action-dock-queued"));
        assert!(!ui.has("composer"));
        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn approvals_and_streaming_survive_desktop_reconnect() {
    let (release, gate) = oneshot::channel();
    let transport = Arc::new(GatedTransport {
        transport: MockTransport::default(),
        gate: Mutex::new(Some(gate)),
        gate_on_remaining: 0,
    });
    transport.transport.responses.lock().unwrap().extend([
        response(tool_call(
            "execute",
            "question-1",
            json!({"code": "return await tools.thread.ask({prompt:'Continue this turn?'});"}),
        )),
        assistant_reply("Question answered."),
        response(tool_call(
            "execute",
            "execute-1",
            json!({
                "code": "return await tools.shell.terminal({action:'close', id:'fixture-terminal'})"
            }),
        )),
        assistant_reply(STREAMED),
    ]);
    let (models, model) = fixture_models(transport);
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let status = runtime.daemon_status().unwrap();
        let thread = create_thread(&runtime, &model, "Resident turn", None).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        ui.press(&sidebar_id(&thread));
        ui.wait_for_title("Resident turn").await;
        ui.wait_for_model(&model).await;
        assert!(!ui.has("sidebar-thread-needs-you"));
        assert_eq!(menu_enabled(&ui.driver.take_host_commands(), "octoii.stop"), Some(false));
        ui.send("Ask a question").await;
        ui.wait_for_node("security-inline-surface").await;
        let commands = ui.driver.take_host_commands();
        assert!(commands.iter().any(|command| matches!(command, HostCommand::SetAppBadge { badge: Some(badge) } if badge.as_ref() == "1")));
        assert!(commands.iter().any(|command| matches!(command, HostCommand::RequestUserAttention { attention: UserAttention::Informational, .. })));
        assert!(!ui.has("composer"));
        assert!(has_text(&ui.snapshot(), "Continue this turn?"));
        ui.capture_workbench_fixture("m4b-inline-question.png");
        ui.tap("ask-answer");
        ui.key(Key::Escape, Modifiers::empty());
        assert!(!ui.has("security-inline-surface"));
        assert!(ui.has("composer"));
        assert!(ui.has("thread-waiting"));
        assert_eq!(ui.snapshot().focus, Some(ui.node("approval-open-security").target));
        ui.press("approval-open-security");
        assert!(ui.has("security-inline-surface"));
        assert_eq!(ui.snapshot().focus, Some(ui.node("ask-answer").target));
        ui.text("Continue.");
        ui.press("ask-allow");
        ui.wait_for_within(
            turn_handoff_timeout(),
            "inline answer is resolved",
            |tree| {
                has_text(tree, "Question answered.") && node(tree, "sidebar-thread-needs-you").is_none()
            },
        )
        .await;
        assert!(!ui.has("ask-dock"));
        assert!(ui.driver.take_host_commands().iter().any(|command| matches!(command, HostCommand::SetAppBadge { badge: None })));

        ui.send("Request permission").await;
        ui.wait_for_within(
            turn_handoff_timeout(),
            "tool approval is requested",
            |tree| node(tree, "approval-open-security").is_some(),
        )
        .await;
        assert!(ui.has("composer"));
        assert!(ui.has("thread-waiting"));
        ui.key(Key::Char('a'), Modifiers::META | Modifiers::SHIFT);
        ui.wait_for_title("Resident turn").await;
        ui.press("approval-open-security");
        assert!(ui.has("ask-effect-0"));
        ui.capture_workbench_fixture("m4b-protected-approval.png");
        assert!(!ui.has("sidebar-thread-needs-you"));
        assert!(!ui.has("ask-effect-0-details-content"));
        ui.press("ask-effect-0-details-trigger");
        assert!(ui.has("ask-effect-0-details-content"));
        ui.press("ask-effect-0-details-trigger");
        assert!(!ui.has("ask-effect-0-details-content"));
        assert!(ui.has("ask-dock"));
        assert!(!ui.has("triage"));
        let mut attempts = 0;
        ui.driver.app_mut().runtime_mut().stub_module_call::<octara_modules::biometrics::GetBiometricCapability>(move |_| {
            attempts += 1;
            Ok(if attempts == 1 {
                octara_modules::biometrics::BiometricCapability::Unavailable
            } else {
                octara_modules::biometrics::BiometricCapability::Available(octara_modules::biometrics::BiometricKind::Fingerprint)
            })
        });
        ui.press("ask-allow");
        ui.wait_for_node("ask-feedback").await;
        assert_eq!(text_of(&ui.snapshot(), "ask-feedback"), Some("Device biometrics are unavailable on this host."));
        assert!(ui.has("ask-dock"));
        ui.press("ask-allow");
        ui.wait_for_within(
            turn_handoff_timeout(),
            "tool approval clears the inbox and catalog attention",
            |tree| {
                node(tree, "ask-dock").is_none()
                    && node(tree, "sidebar-thread-needs-you").is_none()
            },
        )
        .await;

        ui.wait_for("the first SSE chunk reaches the transcript", |tree| {
            node(tree, "live-text").is_some() && has_text(tree, STREAMED)
        })
        .await;
        assert_eq!(menu_enabled(&ui.driver.take_host_commands(), "octoii.stop"), Some(true));
        let reader = ReadProfile::open(&profile).await.unwrap();
        let history = reader.history(&thread).await.unwrap();
        assert!(!history.iter().any(|(_, event)| is_finished_reply(event)));
        let requested: Vec<_> = history
            .iter()
            .filter_map(|(_, event)| match event {
                ThreadEvent::ApprovalRequested(request) => Some(&request.id),
                _ => None,
            })
            .collect();
        let resolved: Vec<_> = history
            .iter()
            .filter_map(|(_, event)| match event {
                ThreadEvent::ApprovalResolved(resolution) => Some(resolution),
                _ => None,
            })
            .collect();
        assert_eq!(requested.len(), 2);
        assert_eq!(resolved.len(), 2);
        assert_eq!(&resolved[0].id, requested[0]);
        assert!(matches!(
            &resolved[0].outcome,
            ApprovalOutcome::Response { decision: ApprovalDecision::Approve, .. }
        ));
        assert_eq!(resolved[0].answer(), Some("Continue."));
        assert_eq!(&resolved[1].id, requested[1]);
        assert!(matches!(
            &resolved[1].outcome,
            ApprovalOutcome::ToolCalls { decisions, .. }
                if decisions.values().all(|decision| *decision == ApprovalDecision::Approve)
        ));
        assert_eq!(resolved[1].answer(), None);

        ui.close();
        runtime.shutdown().await.unwrap();
        release.send(()).unwrap();
        let committed = timeout(UPDATE_TIMEOUT, async {
            loop {
                if let Some((sequence, _)) = reader
                    .history(&thread)
                    .await
                    .unwrap()
                    .into_iter()
                    .find(|(_, event)| is_finished_reply(event))
                {
                    break sequence;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the daemon commits the reply while the desktop is disconnected");

        let reconnected = connect(&profile).await;
        let reconnected_status = reconnected.daemon_status().unwrap();
        assert_eq!(reconnected_status.pid, status.pid);
        assert_eq!(reconnected_status.device, status.device);
        let mut ui = Ui::launch(reconnected.clone(), SCREEN_WIDE);
        ui.press(&sidebar_id(&thread));
        let durable_row = format!("assistant-message-{committed}");
        ui.wait_for("a durable assistant row renders after reconnect", |tree| {
            node(tree, &durable_row).is_some() && has_text(tree, STREAMED)
        })
        .await;
        assert!(!ui.has("live-text"));
        assert!(ui.has("composer"));

        ui.close();
        reconnected.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn security_surface_submits_individual_batch_decisions() {
    let transport = Arc::new(MockTransport::default());
    transport.responses.lock().unwrap().extend([
        response(tool_call(
            "execute",
            "approval-batch",
            json!({"code": "return await Promise.allSettled([tools.shell.terminal({action:'close', id:'first-terminal'}), tools.shell.terminal({action:'close', id:'second-terminal'})])"}),
        )),
        assistant_reply("Batch reviewed."),
    ]);
    let (models, model) = fixture_models(transport);
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let thread = create_thread(&runtime, &model, "Batch approval", None).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        ui.driver
            .app_mut()
            .runtime_mut()
            .stub_module_call::<octara_modules::biometrics::GetBiometricCapability>(|_| {
                Ok(octara_modules::biometrics::BiometricCapability::Available(
                    octara_modules::biometrics::BiometricKind::Fingerprint,
                ))
            });
        ui.press(&sidebar_id(&thread));
        ui.wait_for_title("Batch approval").await;
        ui.wait_for_model(&model).await;
        ui.send("Close two terminals").await;
        ui.wait_for_node("approval-open-security").await;
        ui.press("approval-open-security");
        assert!(has_text(&ui.snapshot(), "first-terminal"));
        assert!(has_text(&ui.snapshot(), "second-terminal"));
        assert!(has_text(&ui.snapshot(), "Approve all"));
        assert!(!ui.has("ask-effect-0-always"));
        ui.press("ask-effect-0-approve");
        ui.press("ask-effect-1-deny");
        ui.press("ask-apply-decisions");
        ui.wait_for_within(turn_handoff_timeout(), "batch decision commits", |tree| {
            has_text(tree, "Batch reviewed.")
        })
        .await;
        let reader = ReadProfile::open(&profile).await.unwrap();
        let events = reader.history(&thread).await.unwrap();
        let resolution = events
            .iter()
            .find_map(|(_, event)| match event {
                ThreadEvent::ApprovalResolved(resolution) => Some(resolution),
                _ => None,
            })
            .unwrap();
        let ApprovalOutcome::ToolCalls { decisions, .. } = &resolution.outcome else {
            panic!("expected a batch resolution");
        };
        assert_eq!(decisions.len(), 2);
        let tools = events
            .iter()
            .filter_map(|(_, event)| match event {
                ThreadEvent::ScriptToolCall { call, .. } => Some(call),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(tools.len(), 2);
        assert_eq!(decisions[&tools[0].id], ApprovalDecision::Approve);
        assert_eq!(decisions[&tools[1].id], ApprovalDecision::Deny);
        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}
