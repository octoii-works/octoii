use octara_inspect::{
    replay::{Channel, Event, Replay},
    repro::{Archive, Initial, ReproError},
};

use super::*;

#[tokio::test]
async fn credential_entry_keeps_secret_text_out_of_inspect_captures_and_repros() {
    const NAME: &str = "sentinel-vault-key";
    const SECRET: &str = "octoii-credential-sentinel-aa7c";
    const ENTRY: &str = "octoii_desktop::startup";
    let (models, _) = fixture_models(Arc::new(MockTransport::default()));
    with_daemon(models, |profile| async move {
        let runtime = connect(&profile).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        ui.press("sidebar-settings");
        ui.press("settings-secrets");
        ui.press("credential-open-security");
        assert!(ui.has("security-surface"));
        assert!(!ui.has("settings"));
        assert!(!ui.has("sidebar-settings"));
        ui.replace_text("credential-name", NAME);
        ui.tap("credential-value");

        let snapshot = ui.snapshot();
        let editor = snapshot.editor.unwrap();
        assert!(editor.secure && editor.value.is_none() && editor.selection.is_none());
        let app = ui.driver.app();
        let initial = Initial::capture(app);
        let mut trace = Replay::new(app.runtime().namespace());
        let request = AgentRequest::new(
            Some(ui.window),
            AgentCommand::Act {
                target: snapshot.focus.unwrap(),
                action: AgentAction::Editor {
                    event: Box::new(EditorEvent::Edit {
                        session: editor.session,
                        expected_rev: editor.document_rev,
                        edit: TextEdit::Insert {
                            text: SECRET.into(),
                            replacement: None,
                        },
                    }),
                },
            },
        );
        trace.record_request(app, &request);
        let receipt = ui.driver.execute(request);
        assert!(receipt.ok && receipt.handled == Some(true));
        assert!(!format!("{receipt:?}").contains(SECRET));
        assert_eq!(trace.entries()[0].event, Event::Redacted(Channel::Agent));
        let snapshot = ui.snapshot();
        assert!(!serde_json::to_string(&snapshot).unwrap().contains(SECRET));
        assert!(!format!("{snapshot:?}").contains(SECRET));
        assert!(
            !serde_json::to_string(&ui.driver.app().export_persisted())
                .unwrap()
                .contains(SECRET)
        );

        let reference = ui.driver.repro_reference().unwrap();
        let original_pixels = reference.windows[0].pixels;
        let archive = Archive {
            app: ENTRY.into(),
            initial,
            trace,
            cycles: Vec::new(),
            reference,
        };
        let mut archive_bytes = Vec::new();
        archive.write(&mut archive_bytes).unwrap();
        let captured = Archive::read(archive_bytes.as_slice()).unwrap();
        assert!(!serde_json::to_string(&captured).unwrap().contains(SECRET));
        let definition = octoii_ui::app(runtime.clone(), Arc::new(FixturePlatform::default()));
        assert!(matches!(
            captured.verify(ENTRY, definition),
            Err(ReproError::Redacted { count: 1 })
        ));

        ui.editor_command(EditorCommand::SelectAll);
        ui.text(&"W".repeat(SECRET.len()));
        assert_eq!(
            ui.driver.repro_reference().unwrap().windows[0].pixels,
            original_pixels
        );
        ui.editor_command(EditorCommand::SelectAll);
        ui.text(SECRET);
        let mut attempts = 0;
        ui.driver
            .app_mut()
            .runtime_mut()
            .stub_module_call::<octara_modules::biometrics::GetBiometricCapability>(move |_| {
                attempts += 1;
                Ok(if attempts == 1 {
                    octara_modules::biometrics::BiometricCapability::Unavailable
                } else {
                    octara_modules::biometrics::BiometricCapability::Available(
                        octara_modules::biometrics::BiometricKind::Fingerprint,
                    )
                })
            });
        ui.driver
            .app_mut()
            .runtime_mut()
            .stub_module_call::<octara_modules::biometrics::Authenticate>(|request| {
                assert!(matches!(
                    request,
                    octara_modules::biometrics::Authenticate::Native { .. }
                ));
                Ok(octara_modules::biometrics::Authentication::NativeVerified)
            });
        ui.press("credential-save");
        ui.wait_for_node("credential-feedback").await;
        assert!(ui.has("security-surface"));
        ui.press("credential-save");
        ui.wait_for("the vault key is visible after saving", |tree| {
            node(tree, "security-surface").is_none() && has_text(tree, NAME)
        })
        .await;
        assert!(
            !serde_json::to_string(&ui.snapshot())
                .unwrap()
                .contains(SECRET)
        );
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn collect_new_security_surface_redacts_input_and_rejects_a_replaced_request() {
    use octoii_client::reactive::Source;
    use octoii_core::{
        agent::{
            AgentPhase, AgentState, ApprovalKind, ApprovalRequest, Invocation, SecretRequestMode,
            ToolEffectInput,
        },
        declarations::ToolCaller,
        llm::ToolCall,
        permissions::Writes,
        routing::DeviceSelector,
        schema::{Audience, STATE, encode},
    };
    use siphon_db::KeyDiff;

    const SECRET: &str = "octoii-collect-sentinel-b72c";
    let (models, model) = fixture_models(Arc::new(MockTransport::default()));
    with_daemon(models, |profile| async move {
        let runtime = connect(&profile).await;
        let thread = create_thread(&runtime, &model, "Collect secret", None).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        ui.press(&sidebar_id(&thread));
        ui.wait_for_title("Collect secret").await;
        let store = runtime.reactive();
        let project = |purpose: &str| {
            let mut state = AgentState::default();
            state.phase = AgentPhase::WaitingApproval;
            state.pending_approval = Some(ApprovalRequest {
                id: "approval-1".into(),
                kind: ApprovalKind::SecretRequest {
                    call: Box::new(ToolEffectInput {
                        call: ToolCall {
                            id: "secret-call".into(),
                            name: "secret.request".into(),
                            arguments: json!({}),
                        },
                        caller: ToolCaller::OctoiiNative,
                        invocation: Invocation::Host,
                        selector: DeviceSelector::Local,
                        writes: Writes::Workspace,
                        mode: Mode::Default,
                        approval_requirement: None,
                        managed_approval: None,
                        approval: None,
                        idempotency: None,
                        audience: Audience::Root,
                        workspace_id: None,
                    }),
                    label: "new-key".into(),
                    purpose: purpose.into(),
                    consumer: "fixture.publish @ https://example.test".into(),
                    mode: SecretRequestMode::CollectNew,
                },
                review_reason: None,
            });
            store
                .durable(
                    &Source::Thread(thread.clone()),
                    &[KeyDiff::Put {
                        key: Bytes::from_static(STATE),
                        value: encode(&state).unwrap(),
                    }],
                )
                .unwrap();
        };

        project("First purpose");
        ui.wait_for_node("approval-open-security").await;
        ui.press("approval-open-security");
        ui.tap("ask-secret-value");
        let initial = ui.snapshot();
        let editor = initial.editor.unwrap();
        assert!(editor.secure && editor.value.is_none() && editor.selection.is_none());
        let app = ui.driver.app();
        let mut trace = Replay::new(app.runtime().namespace());
        let request = AgentRequest::new(
            Some(ui.window),
            AgentCommand::Act {
                target: initial.focus.unwrap(),
                action: AgentAction::Editor {
                    event: Box::new(EditorEvent::Edit {
                        session: editor.session,
                        expected_rev: editor.document_rev,
                        edit: TextEdit::Insert {
                            text: SECRET.into(),
                            replacement: None,
                        },
                    }),
                },
            },
        );
        trace.record_request(app, &request);
        assert!(ui.driver.execute(request).ok);
        assert_eq!(trace.entries()[0].event, Event::Redacted(Channel::Agent));
        assert!(
            !serde_json::to_string(&ui.snapshot())
                .unwrap()
                .contains(SECRET)
        );

        project("Replacement purpose");
        ui.wait_for("the replaced request closes the security surface", |tree| {
            node(tree, "security-surface").is_none()
        })
        .await;
        ui.press("approval-open-security");
        assert!(has_text(
            &ui.snapshot(),
            "Replacement purpose · fixture.publish @ https://example.test"
        ));
        assert!(
            !serde_json::to_string(&ui.snapshot())
                .unwrap()
                .contains(SECRET)
        );
        runtime.shutdown().await.unwrap();
    })
    .await;
}
