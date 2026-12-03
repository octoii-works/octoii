use super::*;
use octara::model::semantics::TextPosition;
use octoii_core::schema::{STATE, decode};

#[tokio::test]
async fn returning_to_a_thread_keeps_its_editor_cursor_and_draft() {
    let (models, model) = fixture_models(mock([]));
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let first = create_thread(&runtime, &model, "First draft", None).await;
        let second = create_thread(&runtime, &model, "Second draft", None).await;
        let third = create_thread(&runtime, &model, "Third draft", None).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);

        ui.press(&sidebar_id(&first));
        ui.wait_for_title("First draft").await;
        ui.replace_text("composer", "alpha beta");
        ui.select_editor(9);
        let first_editor = ui.snapshot().editor.unwrap();
        assert_eq!(first_editor.selection, Some((9, 9)));

        ui.press(&sidebar_id(&second));
        ui.wait_for_title("Second draft").await;
        ui.replace_text("composer", "second draft");
        ui.press(&sidebar_id(&third));
        ui.wait_for_title("Third draft").await;
        ui.key(Key::Char('l'), Modifiers::META);
        assert_eq!(ui.snapshot().editor.unwrap().value.as_deref(), Some(""));
        ui.audit("retained thread editors");

        ui.press(&sidebar_id(&first));
        ui.wait_for_title("First draft").await;
        ui.key(Key::Char('l'), Modifiers::META);
        let restored = ui.snapshot().editor.unwrap();
        assert_ne!(restored.session.node, first_editor.session.node);
        assert_eq!(restored.selection, first_editor.selection);
        assert_eq!(restored.value.as_deref(), Some("alpha beta"));
        ui.text("!");
        assert_eq!(
            ui.snapshot().editor.unwrap().value.as_deref(),
            Some("alpha bet!a")
        );

        ui.press(&sidebar_id(&second));
        ui.wait_for_title("Second draft").await;
        ui.key(Key::Char('l'), Modifiers::META);
        assert_eq!(
            ui.snapshot().editor.unwrap().value.as_deref(),
            Some("second draft")
        );

        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn branch_toolbar_switches_the_workspace_without_discarding_edits() {
    let (models, model) = fixture_models(mock([]));
    with_daemon(models, move |profile| async move {
        let workspace = git_workspace(profile.parent().unwrap());
        fixture_git(&workspace, &["branch", "other-branch"]);
        let runtime = connect(&profile).await;
        let thread = create_thread(
            &runtime,
            &model,
            "Workspace branches",
            Some(workspace.clone()),
        )
        .await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        ui.press(&sidebar_id(&thread));
        ui.wait_for_node("composer-branches").await;
        ui.press("composer-branches");
        ui.wait_for_node("composer-branch-option-other-branch")
            .await;
        ui.press("composer-branch-option-other-branch");
        ui.wait_for("the branch toolbar is refreshed", |tree| {
            has_text(tree, "other-branch") && node(tree, "composer-branches-popover").is_none()
        })
        .await;
        assert_eq!(
            runtime
                .workspace_diff(&thread, DiffScope::Uncommitted)
                .await
                .unwrap()
                .branch
                .as_deref(),
            Some("other-branch")
        );
        assert_eq!(
            fs::read_to_string(workspace.join("notes.txt")).unwrap(),
            "updated notes\n"
        );
        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn background_completion_marks_a_thread_unread_and_notification_routes_back() {
    let (release, gate) = oneshot::channel();
    let transport = Arc::new(GatedTransport {
        transport: MockTransport::default(),
        gate: Mutex::new(Some(gate)),
        gate_on_remaining: 0,
    });
    transport
        .transport
        .responses
        .lock()
        .unwrap()
        .push_back(assistant_reply("Background result"));
    let (models, model) = fixture_models(transport);
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let thread = create_thread(&runtime, &model, "Background job", None).await;
        let other = create_thread(&runtime, &model, "Other view", None).await;
        let notifications = octara_modules::notifications::mock();
        let notification_profile: Arc<str> = "fixture-profile".into();
        let platform = Arc::new(FixturePlatform {
            notification_profile: Some(notification_profile.clone()),
            ..FixturePlatform::default()
        });
        let mut ui = Ui::launch_with_notifications(
            runtime.clone(),
            SCREEN_WIDE,
            platform,
            notifications.clone(),
        );
        ui.press(&sidebar_id(&thread));
        ui.wait_for_model(&model).await;
        ui.send("Run in the background").await;
        let sidebar = sidebar_id(&thread);
        ui.wait_for("the catalog shows the working thread", |tree| {
            node(tree, &sidebar).is_some_and(|row| {
                row.label
                    .as_deref()
                    .is_some_and(|label| label.contains("Running"))
            })
        })
        .await;
        octoii_ui::set_window_active(ui.driver.app_mut(), ui.window, false).unwrap();
        ui.press(&sidebar_id(&other));
        release.send(()).unwrap();
        ui.wait_for("the thread is marked unread", |tree| {
            node(tree, &sidebar)
                .and_then(|row| row.label.as_deref())
                .is_some_and(|label| label.contains("Unread"))
        })
        .await;
        let notification = crate::macos::desktop_services::notification_id(
            &notification_profile,
            &thread,
            octoii_ui::ThreadNotificationKind::Completed,
        );
        ui.wait_for("the platform delivers the notification", |_| {
            notifications.delivered(&notification)
        })
        .await;
        octoii_ui::set_window_active(ui.driver.app_mut(), ui.window, true).unwrap();
        assert!(notifications.tap(&notification).unwrap());
        ui.wait_for_title("Background job").await;
        assert!(
            !ui.node(&sidebar)
                .label
                .as_deref()
                .unwrap()
                .contains("Unread")
        );
        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn running_composer_switches_actions_and_handles_promote_cancel_and_steer() {
    let (release, gate) = oneshot::channel();
    let transport = Arc::new(GatedTransport {
        transport: MockTransport::default(),
        gate: Mutex::new(Some(gate)),
        gate_on_remaining: 1,
    });
    transport.transport.responses.lock().unwrap().extend([
        assistant_reply("While the turn is active"),
        assistant_reply("Steering applied"),
    ]);
    let (models, model) = fixture_models(transport);
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let thread = create_thread(&runtime, &model, "Steer and queue", None).await;
        let (mods, _) = tokio::sync::watch::channel(false);
        let platform = Arc::new(FixturePlatform {
            modifiers: Some(mods.clone()),
            ..FixturePlatform::default()
        });
        let mut ui = Ui::launch_on(runtime.clone(), SCREEN_WIDE, platform);
        ui.press(&sidebar_id(&thread));
        ui.wait_for_model(&model).await;
        ui.send("Begin the gated turn").await;
        ui.wait_for_node("live-text").await;
        assert_eq!(ui.node("composer-stop").label.as_deref(), Some("Stop"));

        ui.replace_text("composer", "Never submit this");
        let send = ui.node("composer-send").target;
        assert_eq!(ui.node("composer-send").label.as_deref(), Some("Send"));
        assert_eq!(ui.node("composer-stop").label.as_deref(), Some("Stop"));
        mods.send_replace(true);
        ui.wait_for(
            "the modifier switches the primary action to Queue",
            |tree| {
                node(tree, "composer-send")
                    .is_some_and(|button| button.label.as_deref() == Some("Queue"))
            },
        )
        .await;
        assert_eq!(ui.node("composer-send").target, send);
        ui.key(Key::Enter, Modifiers::META);
        ui.wait_for_node("queue-cancel").await;
        ui.capture_workbench_fixture("m4b-queue.png");
        ui.press("queue-cancel");
        ui.wait_for("the queued follow-up is cancelled", |tree| {
            node(tree, "composer-queued").is_none()
        })
        .await;

        ui.replace_text("composer", "Promote this guidance");
        ui.key(Key::Enter, Modifiers::CTRL);
        ui.wait_for_node("queue-promote").await;
        ui.press("queue-promote");
        ui.wait_for("promotion removes the queued row", |tree| {
            node(tree, "composer-queued").is_none()
        })
        .await;
        mods.send_replace(false);
        ui.replace_text("composer", "Steer with Enter");
        ui.key(Key::Enter, Modifiers::empty());
        assert!(!ui.has("composer-queued"));
        let reader = ReadProfile::open(&profile).await.unwrap();
        let scope = reader
            .scope(reader.thread(&thread).await.unwrap().scope_id)
            .unwrap();
        timeout(UPDATE_TIMEOUT, async {
            loop {
                ui.advance_frame();
                let pending = runtime.reactive().snapshot().threads.get(&thread).is_some_and(|thread| {
                    thread.pending_inbox_messages.iter().any(|input| input.message.parts.iter().any(|part| {
                        matches!(part, MessagePart::Content(InputContent::InputText { text }) if text == "Steer with Enter")
                    }))
                });
                if pending {
                    break;
                }
                let snapshot = scope.snapshot().await.unwrap();
                if let Some(bytes) = scope.get(&snapshot, STATE).await.unwrap() {
                    let state: Value = decode(bytes.as_ref()).unwrap();
                    if state["queued_inputs"]
                        .to_string()
                        .contains("Steer with Enter")
                    {
                        break;
                    }
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("Enter admits a steer while the first model call is still gated");
        release.send(()).unwrap();
        ui.wait_for("the next model cycle incorporates the steers", |tree| {
            has_text(tree, "Steering applied")
        })
        .await;

        let turns = reader.history(&thread).await.unwrap();
        let inputs = turns
            .iter()
            .flat_map(|(_, event)| match event {
                ThreadEvent::UserMessage { parts, .. } => parts.as_slice(),
                _ => &[],
            })
            .filter_map(|part| match part {
                MessagePart::Content(InputContent::InputText { text }) => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            inputs,
            [
                "Begin the gated turn",
                "Promote this guidance",
                "Steer with Enter"
            ]
        );
        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn selecting_reply_text_attaches_a_frozen_quote() {
    let (models, model) = fixture_models(mock([
        assistant_reply("The exact evidence remains in this response."),
        assistant_reply("I received the citation."),
    ]));
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let thread = create_thread(&runtime, &model, "Quote a reply", None).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        ui.press(&sidebar_id(&thread));
        ui.wait_for_model(&model).await;
        ui.send("Give me evidence").await;
        let answer = "The exact evidence remains in this response.";
        ui.wait_for("assistant text is committed", |tree| {
            has_text(tree, answer) && node(tree, "live-text").is_none()
        })
        .await;
        let snapshot = ui.snapshot();
        let text_node = snapshot
            .nodes
            .iter()
            .find(|node| node.shown && node.text.as_deref() == Some(answer))
            .unwrap()
            .target
            .node()
            .unwrap();
        let region = ui.node("thread-transcript").target;
        let excerpt = "exact evidence";
        let offset = answer.find(excerpt).unwrap();
        ui.dispatch(Input::Host(HostReply::DocumentSelection {
            selection: Some((
                region,
                [
                    TextPosition {
                        node: text_node,
                        offset,
                    },
                    TextPosition {
                        node: text_node,
                        offset: offset + excerpt.len(),
                    },
                ],
            )),
        }));
        octoii_ui::sync_reply_selection(ui.driver.app_mut(), ui.window).unwrap();
        ui.press("quote-assistant-selection");
        ui.press("composer-reply-quote-0");
        assert!(has_text(&ui.snapshot(), excerpt));
        ui.key(Key::Escape, Modifiers::empty());
        assert!(!ui.has("quote-assistant-selection"));
        ui.send("Explain this selection").await;
        ui.wait_for("the cited reply is accepted", |tree| {
            has_text(tree, "I received the citation.")
        })
        .await;
        let reader = ReadProfile::open(&profile).await.unwrap();
        let history = reader.history(&thread).await.unwrap();
        assert!(history.iter().any(|(_, event)| {
            matches!(event, ThreadEvent::UserMessage { parts, .. } if parts.iter().any(|part| {
                matches!(part, MessagePart::ViewRef(reference)
                    if reference.view_id.starts_with("reply:")
                    && reference.evidence == ViewEvidence::Text { snippet: excerpt.into() })
            }))
        }));
        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn conversation_rewind_recovers_a_prompt_only_into_an_empty_draft() {
    let (models, model) = fixture_models(mock([
        assistant_reply("First answer."),
        assistant_reply("Second answer."),
    ]));
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let thread = create_thread(&runtime, &model, "Conversation rewind", None).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        ui.press(&sidebar_id(&thread));
        ui.wait_for_model(&model).await;
        let prior_prompt = "The prior prompt";
        for (prompt, answer) in [
            ("The first prompt", "First answer."),
            (prior_prompt, "Second answer."),
        ] {
            ui.send(prompt).await;
            ui.wait_for("the turn settles", |tree| {
                has_text(tree, answer) && node(tree, "composer-stop").is_none()
            })
            .await;
        }
        let reader = ReadProfile::open(&profile).await.unwrap();
        let checkpoints = reader.thread_checkpoints(&thread).await.unwrap();
        let turn = *checkpoints.last().unwrap();
        let message_id = format!("user-message-{turn}");
        let trigger_rewind = |ui: &mut Ui| {
            let target = ui.node(&message_id).target;
            ui.act(
                target,
                AgentAction::Accessibility {
                    action: A11yAction::ShowContextMenu,
                },
            );
        };
        let current_draft = "Keep the new draft";
        ui.replace_text("composer", current_draft);
        trigger_rewind(&mut ui);
        ui.wait_for_node("rewind-conversation").await;
        ui.press("rewind-conversation");
        ui.wait_for("the checkpoint is restored", |tree| {
            has_text(tree, &format!("Restored checkpoint before turn {turn}"))
        })
        .await;
        ui.command("octoii.focus");
        assert_eq!(
            ui.snapshot().editor.unwrap().value.as_deref(),
            Some(current_draft)
        );

        ui.replace_text("composer", "");
        trigger_rewind(&mut ui);
        ui.wait_for_node("rewind-conversation").await;
        ui.press("rewind-conversation");
        ui.command("octoii.focus");
        ui.wait_for("the prior prompt is recovered", |tree| {
            tree.editor
                .as_ref()
                .and_then(|editor| editor.value.as_deref())
                == Some(prior_prompt)
        })
        .await;
        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}
