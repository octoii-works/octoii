use octara::{ClipboardItem, PasteEvent};
use octara_modules::picker::{PickFiles, PickedFile};
use octoii_core::llm::ReasoningEffort;

use super::*;

#[tokio::test]
async fn composer_completes_at_the_caret_and_undoes_a_reference_as_one_token() {
    let (models, model) = fixture_models(Arc::new(MockTransport::default()));
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let thread = create_thread(&runtime, &model, "Reference target", None).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        let draft = "First line\nSee  after";
        ui.replace_text("composer", draft);
        ui.select_editor("First line\nSee ".len());
        ui.text("@Ref");
        ui.wait_for("the thread completion beside the caret", |tree| {
            tree.nodes.iter().any(|node| node.shown && node.role == Some(Role::ListBoxOption)
                && node.label.as_deref().is_some_and(|label| label.contains("Reference target")))
        }).await;
        let popup = ui.snapshot().nodes.iter().find(|node| {
            node.shown && node.role == Some(Role::ListBox) && node.label.as_deref() == Some("Suggestions")
        }).and_then(|node| node.target.node()).unwrap();
        let input = ui.node("composer").target.node().unwrap();
        let tree = ui.runtime_window().tree();
        assert!(tree.children(tree.overlay_root()).iter().any(|&id| {
            tree.overlay(id).and_then(|overlay| overlay.target)
                .is_some_and(|(anchor, _)| matches!(anchor, octara::prelude::AnchorTarget::EditorCaret(node) if node == input))
        }));
        let light_surface = tree.visual(popup).background;
        assert_eq!(ui.runtime_window().presentation().theme.scheme, ColorScheme::Light);
        ui.set_system_scheme(ColorScheme::Dark);
        let tree = ui.runtime_window().tree();
        assert!(tree.is_live(popup));
        assert_eq!(ui.runtime_window().presentation().theme.scheme, ColorScheme::Dark);
        assert_eq!(tree.theme_at(popup).scheme, ColorScheme::Dark);
        assert_ne!(tree.visual(popup).background, light_surface);
        ui.key(Key::Enter, Modifiers::empty());
        let inserted = ui.snapshot().editor.unwrap().value.unwrap();
        assert!(inserted.starts_with("First line\nSee [@Reference target]"));
        assert!(inserted.ends_with(&format!("(octoii-thread://{thread}) after")));
        let tree = ui.driver.app().runtime().window(ui.window).unwrap().tree();
        assert_eq!(tree.editor(input).unwrap().atoms().len(), 1);
        assert!(ui.has("new-thread-page"), "Enter accepted the suggestion without sending");

        ui.editor_command(EditorCommand::DeleteBackward);
        assert_eq!(ui.snapshot().editor.unwrap().value.as_deref(), Some(draft));
        ui.editor_command(EditorCommand::Undo);
        assert_eq!(ui.snapshot().editor.unwrap().value.as_deref(), Some(inserted.as_str()));

        ui.replace_text("composer", "/clear");
        ui.wait_for("the clear action", |tree| {
            tree.nodes.iter().any(|node| node.shown && node.role == Some(Role::ListBoxOption)
                && node.label.as_deref().is_some_and(|label| label.to_ascii_lowercase().contains("clear")))
        }).await;
        ui.key(Key::Enter, Modifiers::empty());
        assert_eq!(ui.snapshot().editor.unwrap().value.as_deref(), Some(""));
        ui.close();
        runtime.shutdown().await.unwrap();
    }).await;
}

#[tokio::test]
async fn composer_commits_marked_text_without_submitting_the_draft() {
    let (models, _) = fixture_models(Arc::new(MockTransport::default()));
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        ui.replace_text("composer", "Draft ");
        ui.edit(TextEdit::Mark {
            text: "ni".into(),
            selection: Some(0..2),
            replacement: None,
            clauses: Default::default(),
        });
        ui.dispatch(Input::Interaction(InteractionEvent::Key(KeyEvent::new(
            Key::Enter,
            Modifiers::empty(),
        ))));
        for modifiers in [Modifiers::META, Modifiers::CTRL] {
            let editor = ui.snapshot().editor.unwrap();
            assert!(editor.marked.is_some());
            ui.dispatch(Input::Editor(EditorEvent::KeyIntercept {
                session: editor.session,
                expected_rev: editor.document_rev,
                key: KeyEvent::new(Key::Enter, modifiers),
            }));
        }
        assert!(ui.has("new-thread-page"));
        ui.edit(TextEdit::Insert {
            text: "你".into(),
            replacement: None,
        });
        assert_eq!(
            ui.snapshot().editor.unwrap().value.as_deref(),
            Some("Draft 你")
        );
        assert!(runtime.reactive().snapshot().catalog.threads.is_empty());
        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn composer_pastes_media_as_attachments_and_leaves_text_to_the_editor() {
    let (models, model) = fixture_models(Arc::new(MockTransport::default()));
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let thread = create_thread(&runtime, &model, "Paste into a thread", None).await;
        let file = profile.parent().unwrap().join("clipboard-notes.txt");
        fs::write(&file, "An attachment from the clipboard").unwrap();
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(1, 1)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let image = ClipboardItem::Image {
            media_type: "image/png".into(),
            bytes: png.into_inner(),
        };
        let files = ClipboardItem::Files(vec![file]);
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);

        for selection in [None, Some(&thread)] {
            if let Some(thread) = selection {
                ui.press(&sidebar_id(thread));
                ui.wait_for_title("Paste into a thread").await;
            }
            ui.replace_text("composer", "Draft");
            ui.dispatch(Input::Host(HostReply::Paste(PasteEvent {
                items: vec![ClipboardItem::Text(" fallback".into()), image.clone()],
            })));
            ui.wait_for("the clipboard image chip", |tree| {
                has_text(tree, "pasted-image.png")
            })
            .await;
            assert!(ui.has("composer-file-0"));
            assert_eq!(
                ui.snapshot().editor.unwrap().value.as_deref(),
                Some("Draft")
            );

            ui.dispatch(Input::Host(HostReply::Paste(PasteEvent {
                items: vec![files.clone()],
            })));
            ui.wait_for("the clipboard file chip", |tree| {
                has_text(tree, "clipboard-notes.txt")
            })
            .await;
            assert!(ui.has("composer-file-1"));
            assert_eq!(
                ui.snapshot().editor.unwrap().value.as_deref(),
                Some("Draft")
            );

            ui.dispatch(Input::Host(HostReply::Paste(PasteEvent {
                items: vec![ClipboardItem::Text(" text".into())],
            })));
            assert_eq!(
                ui.snapshot().editor.unwrap().value.as_deref(),
                Some("Draft text")
            );
            assert!(!ui.has("composer-file-2"));
            ui.audit("clipboard attachments");
        }

        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn composer_attaches_a_file_from_the_picker_module() {
    let (models, model) = fixture_models(Arc::new(MockTransport::default()));
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let thread = create_thread(&runtime, &model, "Picker attachment", None).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        ui.driver.stub_module_call::<PickFiles>(|options| {
            assert_eq!(
                options.max_bytes,
                Some(octoii_client::workspace::ATTACHMENT_LIMIT)
            );
            assert!(!options.multiple);
            Ok(vec![PickedFile {
                path: None,
                name: "picker.txt".into(),
                media_type: "text/plain".into(),
                bytes: Some(b"A file chosen by the picker".to_vec()),
            }])
        });
        ui.press(&sidebar_id(&thread));
        ui.wait_for_title("Picker attachment").await;
        ui.press("composer-attach");
        ui.press("composer-dropzone");
        ui.wait_for_node("composer-file-0").await;
        assert!(has_text(&ui.snapshot(), "picker.txt"));
        assert!(!ui.has("composer-dropzone"));
        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn composer_shows_pending_send_hands_off_once_and_restores_a_rejected_draft() {
    let (models, model) = fixture_models(mock([assistant_reply("Received once.")]));
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let accepted = create_thread(&runtime, &model, "Accepted delivery", None).await;
        let unavailable = "openai/model-not-in-the-fixture";
        let rejected = create_thread(&runtime, unavailable, "Rejected delivery", None).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        ui.press(&sidebar_id(&accepted));
        ui.wait_for_title("Accepted delivery").await;
        ui.wait_for_model(&model).await;

        let sent = "Keep one copy of this message";
        ui.replace_text("composer", sent);
        let feedback_started = std::time::Instant::now();
        ui.key(Key::Enter, Modifiers::empty());
        let immediate = ui.snapshot();
        println!(
            "Optimistic feedback in headless input and snapshot: {:?}",
            feedback_started.elapsed()
        );
        assert!(node(&immediate, "optimistic-user-message-0").is_some());
        assert!(node(&immediate, "message-sending-0").is_some());
        assert!(has_text(&immediate, sent));
        assert!(node(&immediate, "user-message-1").is_none());

        ui.wait_for(
            "the committed message replaces the optimistic row",
            |tree| {
                node(tree, "user-message-1").is_some()
                    && node(tree, "optimistic-user-message-0").is_none()
                    && has_text(tree, "Received once.")
            },
        )
        .await;
        assert_eq!(
            ui.snapshot()
                .nodes
                .iter()
                .filter(|node| node.shown && node.text.as_deref() == Some(sent))
                .count(),
            1
        );

        ui.press(&sidebar_id(&rejected));
        ui.wait_for_title("Rejected delivery").await;
        ui.wait_for_model(unavailable).await;
        let draft = "Restore this rejected draft";
        ui.replace_text("composer", draft);
        ui.key(Key::Enter, Modifiers::empty());
        assert!(ui.has("optimistic-user-message-1"));
        timeout(UPDATE_TIMEOUT, async {
            while !ui.has("runtime-error") {
                ui.advance_frame();
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the daemon rejects the unavailable model");
        assert!(!ui.has("optimistic-user-message-1"));
        ui.command("octoii.focus");
        assert_eq!(ui.snapshot().editor.unwrap().value.as_deref(), Some(draft));
        let reader = ReadProfile::open(&profile).await.unwrap();
        assert!(
            !reader
                .history(&rejected)
                .await
                .unwrap()
                .iter()
                .any(|(_, event)| matches!(event, ThreadEvent::UserMessage { .. }))
        );

        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn new_thread_submits_first_message_and_recalls_history_after_queueing() {
    let (release, gate) = oneshot::channel();
    let transport = Arc::new(GatedTransport {
        transport: MockTransport::default(),
        gate: Mutex::new(Some(gate)),
        gate_on_remaining: 1,
    });
    transport.transport.responses.lock().unwrap().extend([
        assistant_reply(STREAMED),
        assistant_reply("The queued follow-up was received."),
    ]);
    let (models, model) = fixture_models(transport);
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        runtime
            .set_model_defaults(model, Some(ReasoningEffort::Low))
            .await
            .unwrap();
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        assert!(ui.has("new-thread-page"));
        assert!(!ui.has("new-thread-title"));
        assert!(!has_text(&ui.snapshot(), "What should we work on?"));
        assert!(ui.has("composer"));
        ui.send("Plan the first task").await;
        assert!(ui.has("new-thread-sending"));
        ui.wait_for_title("Plan the first task").await;
        ui.wait_for_node("live-text").await;
        assert!(!ui.has("new-thread-page"));
        ui.command("octoii.focus");
        ui.text("Remember the follow-up");
        ui.key(Key::Enter, Modifiers::META);
        ui.wait_for_node("composer-queued").await;
        assert!(has_text(&ui.snapshot(), "Remember the follow-up"));
        ui.press("queue-edit");
        let editor = ui
            .snapshot()
            .nodes
            .into_iter()
            .find_map(|node| node.test_id.filter(|id| id.starts_with("queued-editor-")))
            .unwrap();
        ui.replace_text(&editor, "Discard this edit");
        ui.key(Key::Escape, Modifiers::empty());
        assert!(has_text(&ui.snapshot(), "Remember the follow-up"));
        ui.press("queue-edit");
        ui.replace_text(&editor, "Keep the edited follow-up");
        ui.press("composer-queued-trigger");
        assert!(ui.has("composer-queued"));
        assert!(!ui.has(&editor));
        ui.press("composer-queued-trigger");
        assert_eq!(
            ui.snapshot().editor.unwrap().value.as_deref(),
            Some("Keep the edited follow-up")
        );
        ui.press("queue-edit-save");
        ui.wait_for("the queued message updates in place", |tree| {
            has_text(tree, "Keep the edited follow-up")
        })
        .await;
        release.send(()).unwrap();
        ui.wait_for("the first turn settles", |tree| {
            node(tree, "live-text").is_none() && has_text(tree, STREAMED)
        })
        .await;
        ui.wait_for_within(
            turn_handoff_timeout(),
            "queued follow-up renders as a settled response",
            |tree| {
                node(tree, "composer-queued").is_none()
                    && has_text(tree, "The queued follow-up was received.")
            },
        )
        .await;

        let reader = ReadProfile::open(&profile).await.unwrap();
        let threads = reader.threads().await.unwrap();
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].title, "Plan the first task");
        let history = reader.history(&threads[0].id).await.unwrap();
        assert_eq!(
            history
                .iter()
                .filter(|(_, event)| matches!(event, ThreadEvent::UserMessage { .. }))
                .count(),
            2
        );
        ui.command("octoii.focus");
        ui.key(Key::Up, Modifiers::empty());
        assert_eq!(
            ui.snapshot().editor.unwrap().value.as_deref(),
            Some("Keep the edited follow-up")
        );
        ui.key(Key::Up, Modifiers::empty());
        assert_eq!(
            ui.snapshot().editor.unwrap().value.as_deref(),
            Some("Plan the first task")
        );
        ui.key(Key::Down, Modifiers::empty());
        ui.key(Key::Down, Modifiers::empty());
        assert_eq!(ui.snapshot().editor.unwrap().value.as_deref(), Some(""));
        ui.key(Key::Char('n'), Modifiers::META);
        assert!(ui.has("new-thread-page"));
        assert!(ui.has(&sidebar_id(&threads[0].id)));
        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}
