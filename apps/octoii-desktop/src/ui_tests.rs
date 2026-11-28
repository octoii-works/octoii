//! Product interactions through Octara Inspect and the resident daemon socket.

mod composer_sessions;
mod navigation;
mod settings_automation;

use std::{
    fs,
    future::Future,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};

use bytes::Bytes;
use futures_util::{StreamExt, future::BoxFuture, stream};
use octara::{
    BackPhase, ClipboardItem, EditorCommand, EditorEvent, HostCommand, HostReply, Input,
    InteractionEvent, MenuItem, PasteEvent, TextEdit, UserAttention,
    model::{
        diagnostics::codes,
        native::{NativeSlot, TypedNativeEvent},
    },
    prelude::{
        A11yAction, ColorScheme, Key, KeyEvent, Modifiers, Role, Size, SystemPreferences, Vec2,
        VibrancyMaterial, WindowId, WindowMaterial, WindowViewport, point,
    },
};
use octara_inspect::{
    AgentAction, AgentCommand, AgentReceipt, AgentRequest, TargetRef,
    driver::HeadlessDriver,
    protocol::{NodeSnapshot, TreeSnapshot},
};
use octara_picker::{PickFiles, PickFolder, PickedFile, PickedFolder};
use octara_webview::{NavigationState, WebViewCommand, WebViewEvent};
use octoii_ai::{
    drivers,
    models::{Host, Models, Provider},
};
use octoii_client::{
    DeviceId, NewThread, ReadProfile, RuntimeHandle, ipc::SOCKET_NAME, reactive::Source,
    workspace::DiffScope,
};
use octoii_core::{
    agent::{ApprovalDecision, MessagePart, ThreadEvent},
    llm::{
        Body, Credential, CredentialStore, Credentials, InputContent, MockTransport,
        ReasoningEffort, Transport, TransportError,
    },
    permissions::Mode,
    schema::{encode, event_key},
    stream::LiveEvent,
    view::{CardRef, ViewAnchor, ViewEvidence, ViewKind, ViewRef},
};
use octoii_daemon::{Daemon, LocalProfile, TunnelServeConfig};
use octoii_runtime::NodeConfig;
use serde_json::{Value, json};
use siphon_db::KeyDiff;
use tokio::{
    sync::oneshot,
    time::{Instant, sleep, timeout},
};

const SCREEN_WIDE: Size = Size::new(1280.0, 800.0);
const SCREEN_COMPACT: Size = Size::new(390.0, 844.0);
const UPDATE_TIMEOUT: Duration = Duration::from_secs(5);
const STREAMED: &str = "The daemon finished the resident turn.";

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
        ui.command("octoii.focus");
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
        assert!(ui.has("new-thread-page"));
        ui.edit(TextEdit::Insert {
            text: "你".into(),
            replacement: None,
        });
        assert_eq!(ui.snapshot().editor.unwrap().value.as_deref(), Some("你"));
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
async fn workspace_browse_requests_one_native_directory_and_registers_it() {
    let (models, _) = fixture_models(Arc::new(MockTransport::default()));
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let workspace = profile.parent().unwrap().join("picked-workspace");
        fs::create_dir(&workspace).unwrap();
        let workspace = workspace.canonicalize().unwrap();
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        let picked = workspace.clone();
        ui.driver.stub_module_call::<PickFolder>(move |options| {
            assert_eq!(options.title.as_deref(), Some("Choose workspace folder"));
            assert_eq!(options.directory, None);
            assert_eq!(options.max_bytes, None);
            Ok(PickedFolder::Path(picked.clone().into()))
        });
        ui.command("octoii.settings");
        ui.press("settings-workspaces");
        ui.press("settings-browse-workspace");
        let registered = format!("picked-workspace  ·  {}", workspace.display());
        ui.wait_for("the chosen workspace is registered", |tree| {
            has_text(tree, &registered)
        })
        .await;
        assert!(
            runtime
                .reactive()
                .snapshot()
                .catalog
                .workspaces
                .values()
                .any(|entry| Path::new(&entry.root_path) == workspace)
        );
        ui.audit("workspace settings");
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
async fn system_preferences_retheme_the_window_and_its_modal_in_place() {
    let (models, _) = fixture_models(Arc::new(MockTransport::default()));
    with_daemon(models, |profile| async move {
        let runtime = connect(&profile).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        ui.press("sidebar-settings");
        let root = ui.node("octoii").target.node().unwrap();
        let modal = ui.node("settings").target.node().unwrap();
        let tree = ui.driver.app().runtime().window(ui.window).unwrap().tree();
        assert_eq!(tree.theme_at(root).scheme, ColorScheme::Light);
        assert_eq!(tree.theme_at(modal).scheme, ColorScheme::Light);
        let light = tree.visual(modal).background;

        ui.set_system_scheme(ColorScheme::Dark);
        assert_eq!(ui.node("octoii").target.node(), Some(root));
        assert_eq!(ui.node("settings").target.node(), Some(modal));
        let tree = ui.driver.app().runtime().window(ui.window).unwrap().tree();
        assert_eq!(tree.theme_at(root).scheme, ColorScheme::Dark);
        assert_eq!(tree.theme_at(modal).scheme, ColorScheme::Dark);
        assert_ne!(tree.visual(modal).background, light);

        ui.press("settings-close");
        ui.press("composer-model");
        let picker = ui.node("composer-model-popover").target.node().unwrap();
        let tree = ui.driver.app().runtime().window(ui.window).unwrap().tree();
        assert_eq!(tree.theme_at(picker).scheme, ColorScheme::Dark);
        ui.set_system_scheme(ColorScheme::Light);
        assert_eq!(
            ui.node("composer-model-popover").target.node(),
            Some(picker)
        );
        let tree = ui.driver.app().runtime().window(ui.window).unwrap().tree();
        assert_eq!(tree.theme_at(picker).scheme, ColorScheme::Light);

        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn transcript_pages_by_turn_and_keeps_its_position_as_new_messages_arrive() {
    let (models, model) = fixture_models(Arc::new(MockTransport::default()));
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let thread = create_thread(&runtime, &model, "Long transcript", None).await;
        let other = create_thread(&runtime, &model, "Other transcript", None).await;
        let third = create_thread(&runtime, &model, "Third transcript", None).await;
        runtime.open_thread(&thread).await.unwrap();
        let store = runtime.reactive();
        let source = Source::Thread(thread.clone());
        let user_message = |seq| KeyDiff::Put {
            key: event_key(seq),
            value: encode(&ThreadEvent::UserMessage {
                parts: vec![MessagePart::Content(InputContent::InputText {
                    text: format!("History turn {seq:02}"),
                })],
                active_view: None,
                sender_device: DeviceId([0; 32]),
            })
            .unwrap(),
        };
        store
            .durable(&source, &(1..=28).map(user_message).collect::<Vec<_>>())
            .unwrap();
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        ui.press(&sidebar_id(&thread));
        ui.wait_for_node("thread-row-28").await;
        let initial = ui.snapshot();
        assert!(has_text(&initial, "Load earlier turns · 16 earlier"));
        assert!(node(&initial, "thread-row-17").is_some());
        assert!(node(&initial, "thread-row-16").is_none());
        ui.wheel_transcript(-10_000.0);
        let prior_row = ui.node("thread-row-17").target;
        ui.press("thread-load-earlier");

        let loaded = ui.snapshot();
        assert!(has_text(&loaded, "Load earlier turns · 4 earlier"));
        assert!(node(&loaded, "thread-row-16").is_some());
        assert!(node(&loaded, "thread-row-28").is_some());
        assert_eq!(node(&loaded, "thread-row-17").unwrap().target, prior_row);
        let scroll = node(&loaded, "thread-transcript")
            .unwrap()
            .scroll_offset
            .unwrap()
            .y;
        assert!(scroll > 0.0);
        store.durable(&source, &[user_message(29)]).unwrap();
        ui.wait_for_node("thread-row-29").await;
        assert!(has_text(&ui.snapshot(), "Load earlier turns · 4 earlier"));
        assert!(ui.has("thread-row-16"));
        assert_eq!(
            ui.node("thread-transcript").scroll_offset.unwrap().y,
            scroll
        );

        // The first turn of the previous page becomes available when scrolling back.
        ui.wheel_transcript(-10_000.0);
        assert!(ui.has("thread-row-5"));
        assert!(!ui.has("thread-row-4"));
        assert!(ui.has("thread-back-to-bottom"));
        ui.press("thread-back-to-bottom");
        ui.wait_for("the reader returns to the bottom", |tree| {
            node(tree, "thread-back-to-bottom").is_none() && node(tree, "thread-row-29").is_some()
        })
        .await;
        ui.wheel_transcript(-300.0);
        let transcript = ui.node("thread-transcript");
        assert!(ui.has("thread-back-to-bottom"));
        ui.press(&sidebar_id(&other));
        ui.wait_for_title("Other transcript").await;
        assert!(!ui.has("thread-load-earlier"));
        ui.press(&sidebar_id(&third));
        ui.wait_for_title("Third transcript").await;
        ui.press(&sidebar_id(&thread));
        ui.wait_for_title("Long transcript").await;
        assert_eq!(ui.node("thread-transcript").target, transcript.target);
        assert_eq!(
            ui.node("thread-transcript").scroll_offset,
            transcript.scroll_offset
        );
        assert!(has_text(&ui.snapshot(), "Load earlier turns · 4 earlier"));
        assert!(ui.has("thread-back-to-bottom"));

        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn high_frequency_live_tokens_keep_the_history_and_tool_rows_mounted() {
    use octoii_core::{
        llm::LlmResponse,
        schema::view_key,
        view::{DurableView, SurfaceContent, ViewPayload},
    };

    let (models, model) = fixture_models(Arc::new(MockTransport::default()));
    let directory = tempfile::Builder::new()
        .prefix("octoii-ui-")
        .tempdir_in("/tmp")
        .unwrap();
    let profile = directory.path().join("profile");
    let daemon = Daemon::new(LocalProfile::init(&profile).await.unwrap(), None).with_models(models);
    let (stop, stopping) = oneshot::channel();
    let run = daemon.run_until(
        TunnelServeConfig {
            relays: vec![],
            stun: vec![],
        },
        None,
        async {
            let _ = stopping.await;
        },
    );
    let exercise = async {
        let runtime = connect(&profile).await;
        let thread = create_thread(&runtime, &model, "Streaming rows", None).await;
        runtime.open_thread(&thread).await.unwrap();
        let store = runtime.reactive();
        let source = Source::Thread(thread.clone());
        let prelude = KeyDiff::Put {
            key: event_key(0),
            value: encode(&ThreadEvent::TurnFailed {
                summary: "Previous run".into(),
            })
            .unwrap(),
        };
        store.durable(&source, &[prelude]).unwrap();
        let live = daemon.live(&thread).for_generation(1);
        live.publish(LiveEvent::TurnStateChanged {
            phase: "running_llm".into(),
        });
        live.publish(LiveEvent::ToolProgress {
            call_id: "task".into(),
            message: "Working".into(),
        });
        live.publish(LiveEvent::TokenDelta("Late join".into()));
        live.publish(LiveEvent::TerminalChunk {
            terminal: "fixture".into(),
            data: b"terminal \xf0\x9f".to_vec(),
        });
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        ui.press(&sidebar_id(&thread));
        ui.wait_for_node("thread-row-0").await;
        let history = ui.node("thread-row-0").target;
        ui.wait_for_node("live-call-task").await;
        let tool = ui.node("live-call-task").target;
        ui.wait_for("the snapshot's text", |tree| has_text(tree, "Late join"))
            .await;
        let report = Instant::now();
        let mut expected = String::from("Late join");
        for _ in 0..16 {
            for _ in 0..32 {
                live.publish(LiveEvent::TokenDelta("λ".into()));
                expected.push('λ');
            }
            ui.wait_for("the complete streamed prefix", |tree| {
                has_text(tree, &expected)
            })
            .await;
            assert_eq!(ui.node("thread-row-0").target, history);
            assert_eq!(ui.node("live-call-task").target, tool);
        }
        eprintln!(
            "512 text chunks across 16 Octara UI advances: {:?}",
            report.elapsed()
        );
        live.publish(LiveEvent::TurnStateChanged {
            phase: "running_llm".into(),
        });
        live.publish(LiveEvent::TokenDelta("New stream".into()));
        ui.wait_for("replacement stream after a coalesced reset", |tree| {
            has_text(tree, "New stream")
        })
        .await;
        assert!(!has_text(&ui.snapshot(), &expected));
        assert_eq!(ui.node("thread-row-0").target, history);
        assert_eq!(ui.node("live-call-task").target, tool);

        // Publish past the daemon mailbox capacity without yielding to its IPC task.
        for _ in 0..512 {
            live.publish(LiveEvent::TokenDelta("μ".into()));
        }
        let recovered = format!("New stream{}", "μ".repeat(512));
        timeout(UPDATE_TIMEOUT, async {
            loop {
                let now = ui.driver.app().runtime().now();
                ui.driver
                    .advance_to(now + Duration::from_millis(50))
                    .unwrap();
                if has_text(&ui.snapshot(), &recovered) {
                    break;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("a new snapshot restores the complete stream after lag");
        assert_eq!(ui.node("thread-row-0").target, history);
        assert_eq!(ui.node("live-call-task").target, tool);

        let view = DurableView {
            id: "live-surface".into(),
            title: "Streamed status".into(),
            revision: 1,
            open: true,
            content: ViewPayload::Surface(SurfaceContent::Detail {
                summary: None,
                markdown: "Streamed evidence".into(),
                metadata: vec![],
            }),
        };
        store
            .durable(
                &source,
                &[KeyDiff::Put {
                    key: view_key(&view.id),
                    value: encode(&view).unwrap(),
                }],
            )
            .unwrap();
        live.publish(LiveEvent::TurnStateChanged {
            phase: "running_llm".into(),
        });
        for text in [
            "Use notes.txt:42 and $E=mc^2$ with [status](octoii-view://live-surface).\n\n",
            ":::view{id=live-surface}\n",
            ":::\n",
        ] {
            live.publish(LiveEvent::TokenDelta(text.into()));
        }
        ui.wait_for_node("thread-view-live-surface").await;
        ui.wait_for_link("octoii-view://live-surface").await;
        let tree = ui.driver.app().runtime().window(ui.window).unwrap().tree();
        assert!(
            tree.subtree(tree.root())
                .any(|id| tree.text(id).is_some_and(|text| {
                    text.text.contains("E=mc^2") && !text.attachments.is_empty()
                })),
            "streamed LaTeX should contain a vector attachment"
        );
        assert!(
            tree.subtree(tree.root()).any(|id| tree
                .link(id)
                .is_some_and(|link| { link.href.starts_with("octoii-file://notes.txt") })),
            "streamed file path should expose an internal link"
        );
        ui.press("thread-view-live-surface");
        assert!(!ui.has("right-panel"));
        ui.wait_for("the inline view content", |tree| {
            has_text(tree, "Streamed evidence")
        })
        .await;

        ui.press("thread-panel-toggle");
        ui.press("panel-new-tab");
        ui.press("panel-open-terminals");
        ui.press("panel-terminals-fixture");
        live.publish(LiveEvent::TerminalChunk {
            terminal: "fixture".into(),
            data: b"\x8c\x99\n".to_vec(),
        });
        ui.wait_for("the streamed terminal line", |tree| {
            has_text(tree, "terminal 🌙")
        })
        .await;

        let watermark = live.watermark();
        store
            .durable(
                &source,
                &[KeyDiff::Put {
                    key: event_key(1),
                    value: encode(&ThreadEvent::AssistantTurn(LlmResponse {
                        text: "Committed answer".into(),
                        generation: Some(1),
                        live_watermark: Some(watermark),
                        ..Default::default()
                    }))
                    .unwrap(),
                }],
            )
            .unwrap();
        live.publish(LiveEvent::TokenDelta("Stale token".into()));
        live.publish(LiveEvent::TerminalChunk {
            terminal: "fixture".into(),
            data: b"still connected".to_vec(),
        });
        ui.wait_for("committed transcript and retained terminal", |tree| {
            has_text(tree, "Committed answer")
                && has_text(tree, "still connected")
                && node(tree, "thread-live").is_none()
        })
        .await;
        assert!(has_text(&ui.snapshot(), "terminal 🌙"));
        assert_eq!(ui.node("thread-row-0").target, history);
        ui.close();
        runtime.shutdown().await.unwrap();
        stop.send(()).unwrap();
    };
    timeout(Duration::from_secs(90), async {
        let (result, ()) = tokio::join!(run, exercise);
        result.unwrap();
    })
    .await
    .expect("test and daemon shutdown complete");
}

#[tokio::test]
async fn markdown_links_peek_inline_promote_files_and_leave_https_to_the_host() {
    let reply = "[First line](notes.txt:2), [Next line](notes.txt#L4), and [Documentation](https://example.invalid/docs).\n\nSee ./Cargo.toml#L10-L20 and src/lib.rs#L12-L30.";
    let (models, model) = fixture_models(mock([assistant_reply(reply)]));
    with_daemon(models, move |profile| async move {
        let workspace = changed_workspace(
            profile.parent().unwrap(),
            "notes.txt",
            "alpha\nbravo\ncharlie\ndelta\necho\n",
            "alpha\nbravo\ncharlie\ndelta\necho\nfoxtrot\n",
        );
        fs::write(
            workspace.join("Cargo.toml"),
            (1..=35)
                .map(|n| format!("# config {n}\n"))
                .collect::<String>(),
        )
        .unwrap();
        fs::create_dir(workspace.join("src")).unwrap();
        fs::write(
            workspace.join("src/lib.rs"),
            (1..=35)
                .map(|n| format!("// source {n}\n"))
                .collect::<String>(),
        )
        .unwrap();
        fixture_git(&workspace, &["add", "Cargo.toml", "src/lib.rs"]);
        fixture_commit(&workspace, "Add line link fixtures");
        let runtime = connect(&profile).await;
        let thread =
            create_thread(&runtime, &model, "Open a workspace link", Some(workspace)).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        ui.press(&sidebar_id(&thread));
        ui.wait_for_title("Open a workspace link").await;
        ui.send("Show the workspace links").await;
        ui.wait_for_link("notes.txt:2").await;
        ui.tap_link("notes.txt:2", Modifiers::empty());
        ui.wait_for_node("thread-inline-peek").await;
        assert!(!ui.has("right-panel"));
        ui.wait_for("the file excerpt", |tree| has_text(tree, "bravo"))
            .await;
        ui.press("thread-inline-peek-open-panel");
        ui.wait_for("Files selects the first link's line", |tree| {
            node(tree, "panel-files").is_some()
                && text_of(tree, "panel-file-selection") == Some("Line 2")
                && node(tree, "panel-file-line-2").is_some()
        })
        .await;
        ui.press("panel-hide");
        ui.tap_link("notes.txt#L4", Modifiers::META);
        assert!(!ui.has("thread-inline-peek"));
        ui.wait_for("Command-click repositions the already-open file", |tree| {
            text_of(tree, "panel-file-selection") == Some("Line 4")
                && node(tree, "panel-file-line-4").is_some()
        })
        .await;
        ui.press("panel-hide");
        let config = "octoii-file://./Cargo.toml#L10-L20";
        let source = "octoii-file://src/lib.rs#L12-L30";
        ui.wait_for_link(config).await;
        ui.tap_link(config, Modifiers::empty());
        ui.wait_for_node("thread-inline-peek").await;
        assert!(!ui.has("right-panel"));
        ui.wait_for("the config range is available in Quick-Peek", |tree| {
            has_text(tree, "# config 10")
        })
        .await;
        ui.tap_link(source, Modifiers::CTRL);
        assert!(!ui.has("thread-inline-peek"));
        ui.wait_for("Control-click opens the source range", |tree| {
            node(tree, "panel-files").is_some()
                && text_of(tree, "panel-file-selection") == Some("Lines 12–30")
                && node(tree, "panel-file-line-12").is_some()
        })
        .await;
        ui.audit("highlighted file range");
        assert!(
            !ui.driver
                .take_host_commands()
                .iter()
                .any(|command| matches!(command, HostCommand::OpenUrl { .. }))
        );

        ui.follow_link("https://example.invalid/docs");
        assert!(
            ui.driver
                .take_host_commands()
                .iter()
                .any(|command| matches!(command,
                    HostCommand::OpenUrl { url } if url == "https://example.invalid/docs"
                ))
        );
        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn browser_underlay_keeps_commands_and_palette_interactive() {
    let (models, model) = fixture_models(Arc::new(MockTransport::default()));
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let thread = create_thread(&runtime, &model, "Native browsing", None).await;
        let mut ui = Ui::launch_on(
            runtime.clone(),
            SCREEN_WIDE,
            Arc::new(FixturePlatform {
                native_browser: true,
                ..FixturePlatform::default()
            }),
        );
        ui.press(&sidebar_id(&thread));
        ui.wait_for_title("Native browsing").await;
        ui.press("thread-panel-toggle");
        ui.press("panel-new-tab");
        ui.press("panel-open-browser");
        ui.tap("panel-browser-url");
        ui.text("https://example.invalid/start");
        ui.press("panel-browser-go");
        ui.wait_for_node("panel-browser-native").await;

        {
            let tree = ui.driver.app().runtime().window(ui.window).unwrap().tree();
            let id = tree.test_ids("panel-browser-native")[0];
            let native = tree.native(id).unwrap();
            assert_eq!(native.slot, NativeSlot::Underlay);
            assert!(native.live);
        }
        ui.replace_text("panel-browser-url", "https://example.invalid/current");
        ui.press("panel-browser-go");
        assert_eq!(
            ui.node("panel-browser-url").value.as_deref(),
            Some("https://example.invalid/current")
        );
        assert!(!ui.node("panel-browser-forward").interactive);

        ui.press("panel-browser-back");
        assert_eq!(
            ui.node("panel-browser-url").value.as_deref(),
            Some("https://example.invalid/start")
        );
        ui.press("panel-browser-forward");
        assert_eq!(
            ui.node("panel-browser-url").value.as_deref(),
            Some("https://example.invalid/current")
        );
        let native = ui.runtime_window().tree().test_ids("panel-browser-native")[0];
        ui.driver
            .app()
            .runtime()
            .module_dispatcher()
            .emit_native_event(
                ui.window,
                native.into(),
                TypedNativeEvent::new(
                    "navigation",
                    WebViewEvent::Navigation(NavigationState {
                        url: Some("https://example.invalid/current".into()),
                        title: Some("Current page".into()),
                        can_go_back: true,
                        ..NavigationState::default()
                    }),
                    None,
                ),
            )
            .unwrap();
        ui.driver.app_mut().runtime_mut().settle().unwrap();
        assert_eq!(
            ui.node("panel-browser-title").text.as_deref(),
            Some("Current page")
        );
        ui.key(Key::Char('k'), Modifiers::META);
        assert!(ui.has("panel-browser-native"));
        ui.wait_for_node("command-palette-search").await;
        ui.text("New thread");
        assert!(has_text(&ui.snapshot(), "New thread"));
        ui.key(Key::Escape, Modifiers::empty());
        assert!(!ui.has("command-palette"));
        ui.key(Key::Char('f'), Modifiers::META);
        ui.wait_for_node("panel-browser-find-query").await;
        ui.tap("panel-browser-find-query");
        ui.text("fixture");
        ui.expect_browser_command(
            "panel-browser-find-next",
            WebViewCommand::Find {
                query: "fixture".into(),
                backwards: false,
                case_sensitive: false,
            },
        );
        ui.expect_browser_command(
            "panel-browser-find-previous",
            WebViewCommand::Find {
                query: "fixture".into(),
                backwards: true,
                case_sensitive: false,
            },
        );
        ui.expect_browser_command("panel-browser-find-close", WebViewCommand::ClearFind);
        assert!(!ui.has("panel-browser-find-query"));

        let split_width = ui.width("panel-browser-native");
        ui.press("panel-fill");
        assert_eq!(ui.node("panel-browser-native").target.node(), Some(native));
        assert!(ui.width("panel-browser-native") > split_width);
        ui.press("panel-fill");
        assert_eq!(ui.width("panel-browser-native"), split_width);

        ui.press("panel-hide");
        assert!(!ui.runtime_window().tree().is_live(native));
        ui.press("thread-panel-toggle");
        assert_ne!(ui.node("panel-browser-native").target.node(), Some(native));

        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn opaque_window_setting_applies_in_place_and_persists() {
    let (models, _) = fixture_models(Arc::new(MockTransport::default()));
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let platform = Arc::new(FixturePlatform::default());
        let mut ui = Ui::launch_on(runtime.clone(), SCREEN_WIDE, platform.clone());
        assert_eq!(
            ui.driver
                .app()
                .runtime()
                .window(ui.window)
                .unwrap()
                .presentation()
                .material,
            WindowMaterial::Vibrancy(VibrancyMaterial::Sidebar)
        );
        ui.press("sidebar-settings");
        ui.press("appearance-advanced");
        ui.press("settings-opaque-windows");
        assert_eq!(
            ui.driver
                .app()
                .runtime()
                .window(ui.window)
                .unwrap()
                .presentation()
                .material,
            WindowMaterial::Opaque
        );
        assert!(ui.driver.take_host_commands().iter().any(|command| matches!(command,
            HostCommand::UpdateWindowPresentation { window, material: WindowMaterial::Opaque, .. }
                if *window == ui.window
        )));
        ui.wait_for("the opaque window preference is saved", |_| {
            platform.saved_theme.lock().unwrap().is_some()
        })
        .await;
        ui.close();

        let ui = Ui::launch_on(runtime.clone(), SCREEN_WIDE, platform);
        assert_eq!(
            ui.driver
                .app()
                .runtime()
                .window(ui.window)
                .unwrap()
                .presentation()
                .material,
            WindowMaterial::Opaque
        );
        ui.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn appearance_preferences_apply_to_the_open_thread() {
    use octoii_ui::theme::{DiffMarkers, ReduceMotion, ThemePreset, ThemeSettings, ThemeVariant};

    let reply = "Review the `change`.\n\n```rust\nlet change = true;\n```";
    let write = tool_call(
        "execute",
        "change-notes",
        json!({"code": "return await tools.write({path:'notes.txt', content:'updated notes\\n'});"}),
    );
    let (models, model) = fixture_models(mock([response(write), assistant_reply(reply)]));
    with_daemon(models, move |profile| async move {
        let workspace = git_workspace(profile.parent().unwrap());
        let runtime = connect(&profile).await;
        let thread = create_thread(&runtime, &model, "Customize appearance", Some(workspace)).await;
        let platform = Arc::new(FixturePlatform::default());
        let mut ui = Ui::launch_on(runtime.clone(), SCREEN_WIDE, platform.clone());
        ui.press(&sidebar_id(&thread));
        ui.wait_for_title("Customize appearance").await;
        ui.press("thread-details");
        ui.send("Review the changes").await;
        ui.wait_for_code("let change = true;").await;
        let dock_width = ui.width("thread-dock");
        assert_eq!(ui.font_size("Review the change."), 14.0);
        assert_eq!(ui.font_size("let change = true;"), 12.0);

        ui.press("sidebar-settings");
        assert!(has_text(&ui.snapshot(), "Default"));
        assert!(!ui.has("appearance-content-font-size"));
        ui.press("appearance-advanced");
        ui.replace_text("appearance-ui-font-size", "16");
        ui.replace_text("appearance-content-font-size", "19");
        ui.replace_text("appearance-code-font-size", "14");
        ui.press("appearance-reduce-motion-on");
        ui.press("appearance-separate-modes");
        ui.press("appearance-full-width");
        ui.press("appearance-diff-markers-plus-minus");
        ui.wait_for("appearance preferences are saved", |_| {
            platform
                .saved_theme
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|theme| {
                    theme.ui_font_size == 16
                        && theme.content_font_size == 19
                        && theme.code_font_size == 14
                        && theme.reduce_motion == ReduceMotion::On
                        && theme.separate_modes
                        && theme.full_width_pages
                        && theme.diff_markers == DiffMarkers::PlusMinus
                })
        })
        .await;
        ui.press("settings-close");
        assert!(ui.width("thread-dock") > dock_width);
        assert_eq!(ui.font_size("Review the change."), 19.0);
        assert_eq!(ui.font_size("let change = true;"), 14.0);
        let tree = ui.driver.app().runtime().window(ui.window).unwrap().tree();
        assert_eq!(tree.visual(tree.test_ids("octoii")[0]).font_size, 16.0);
        assert_eq!(
            tree.visual(tree.test_ids("composer-send")[0]).motion.color,
            octara::prelude::Curve::Instant
        );

        ui.press("thread-changes");
        ui.wait_for_node("panel-diff-file-notes.txt").await;
        ui.press("panel-diff-file-notes.txt");
        let line = "panel-diff-line-unified-2";
        ui.wait_for_node(line).await;
        let row = ui.node(line).target.node().unwrap();
        let tree = ui.driver.app().runtime().window(ui.window).unwrap().tree();
        let marker = tree
            .subtree(row)
            .find(|&id| tree.text(id).is_some_and(|text| text.text.as_ref() == "+"))
            .expect("the added line has a plus marker");
        assert_eq!(tree.visual(marker).font_size, 14.0);
        assert!(
            tree.visual(row)
                .background
                .is_none_or(|color| color.components[3] == 0.0)
        );

        ui.press("sidebar-settings");
        ui.press("appearance-reset");
        ui.wait_for("appearance defaults are restored", |_| {
            platform.saved_theme.lock().unwrap().as_ref() == Some(&ThemeSettings::default())
        })
        .await;
        assert!(has_text(&ui.snapshot(), "Default"));
        ui.press("theme-copy");
        let exported =
            octoii_ui::theme::export_codex_theme(&ThemePreset::Default.spec(ThemeVariant::Light));
        assert!(
            ui.driver
                .take_host_commands()
                .iter()
                .any(|command| matches!(command,
                    HostCommand::Service {
                        request: octara::prelude::ServiceRequest::WriteClipboard { items }, ..
                    } if matches!(items.as_slice(), [ClipboardItem::Text(text)] if text == &exported)
                ))
        );

        ui.press("theme-import-open");
        ui.wait_for_node("theme-import-text").await;
        let imported = ThemePreset::Nord.spec(ThemeVariant::Dark);
        ui.replace_text(
            "theme-import-text",
            &octoii_ui::theme::export_codex_theme(&imported),
        );
        ui.press("theme-import");
        ui.wait_for("the imported Dark theme is active", |tree| {
            has_text(tree, "Theme imported")
                && platform
                    .saved_theme
                    .lock()
                    .unwrap()
                    .as_ref()
                    .is_some_and(|theme| {
                        theme.active(ThemeVariant::Light) == &imported
                            && theme.light == ThemePreset::Default.spec(ThemeVariant::Light)
                    })
        })
        .await;
        ui.close();

        let mut compact = Ui::launch_on(runtime.clone(), SCREEN_COMPACT, platform);
        compact.press("show-sidebar");
        compact.press("sidebar-settings");
        assert!(compact.width("settings") <= SCREEN_COMPACT.width);
        assert!(compact.has("theme-preset"));
        compact.press("appearance-advanced");
        assert!(compact.has("appearance-diff-markers-color"));
        compact.press("settings-close");
        assert!(!compact.has("settings"));
        compact.close();
        runtime.shutdown().await.unwrap();
    })
    .await;
}

#[tokio::test]
async fn desktop_selects_threads_and_manages_panel_tabs() {
    let (models, model) = fixture_models(Arc::new(MockTransport::default()));
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let planner = create_thread(&runtime, &model, "Release planner", None).await;
        let notes = create_thread(&runtime, &model, "Architecture notes", None).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);

        assert!(ui.has("new-thread-page"));
        assert_eq!(ui.runtime_window().presentation().title.as_ref(), "Octoii");
        ui.press(&sidebar_id(&planner));
        ui.wait_for_title("Release planner").await;
        assert_eq!(
            ui.runtime_window().presentation().title.as_ref(),
            "Release planner — Octoii"
        );
        ui.wait_for_node("thread-details-float").await;
        let shell = ["thread-header", "composer-card", "thread-details-float"];
        let shell_nodes = shell.map(|id| ui.node(id).target.node().unwrap());
        let transcript = ui.node("thread-transcript").target.node().unwrap();
        let notes_title = format!("sidebar-thread-title-{notes}");
        let notes_actions = format!("sidebar-thread-actions-{notes}");
        let title_width = ui.width(&notes_title);
        assert!(!ui.has(&notes_actions));
        let notes_target = ui.node(&sidebar_id(&notes)).target;
        ui.act(
            notes_target,
            AgentAction::Accessibility {
                action: A11yAction::Focus,
            },
        );
        ui.wait_for_node(&notes_actions).await;
        assert_eq!(ui.width(&notes_title), title_width);
        ui.press(&sidebar_id(&notes));
        ui.wait_for_title("Architecture notes").await;
        assert_eq!(
            shell.map(|id| ui.node(id).target.node().unwrap()),
            shell_nodes
        );
        assert_ne!(
            ui.node("thread-transcript").target.node().unwrap(),
            transcript
        );
        assert_eq!(
            ui.runtime_window().presentation().title.as_ref(),
            "Architecture notes — Octoii"
        );
        ui.key(Key::Char('k'), Modifiers::META);
        ui.node("command-palette-search");
        ui.text("Release planner");
        ui.key(Key::Enter, Modifiers::empty());
        ui.wait_for_title("Release planner").await;
        assert!(!ui.has("command-palette"));

        ui.wait_for_node("thread-details-float").await;
        assert!(ui.has("thread-details-float"));
        assert!(!ui.has("thread-details-popover"));
        ui.press("thread-details-close");
        assert!(!ui.has("thread-details-float"));
        ui.press("thread-details");
        assert!(ui.has("thread-details-float"));
        ui.press("thread-details-close");

        ui.press("sidebar-peers");
        let connected = format!("Local socket connected · PID {}", std::process::id());
        ui.wait_for("daemon footer shows the running daemon's PID", |tree| {
            text_of(tree, "sidebar-daemon-status") == Some(&connected)
        })
        .await;
        assert!(ui.has("sidebar-peers-popover"));
        ui.key(Key::Escape, Modifiers::empty());
        assert!(!ui.has("sidebar-peers-popover"));

        ui.press("thread-panel-toggle");
        assert!(ui.has("panel-empty"));
        ui.press("panel-new-tab");
        ui.press("panel-open-files");
        assert!(ui.has("panel-files"));
        ui.press("panel-new-tab");
        ui.press("panel-open-changes");
        assert!(ui.has("panel-tab-files"));
        assert!(ui.has("panel-changes"));

        let sidebar_width = ui.width("sidebar");
        let conversation = ui.node("conversation").target.node().unwrap();
        let splitter = ui.node("panel-splitter").target;
        let split_width = ui.width("right-panel");
        assert_eq!(ui.width("panel-splitter"), 7.0);
        assert_eq!(
            ui.width("conversation"),
            SCREEN_WIDE.width - sidebar_width - 7.0 - split_width
        );
        ui.act(
            splitter,
            AgentAction::Accessibility {
                action: A11yAction::Focus,
            },
        );
        ui.key(Key::Left, Modifiers::empty());
        assert_eq!(ui.width("right-panel"), split_width + 8.0);
        ui.key(Key::Right, Modifiers::empty());
        assert_eq!(ui.width("right-panel"), split_width);
        ui.press("panel-fill");
        assert!(!ui.has("conversation"));
        assert!(!ui.has("panel-splitter"));
        assert_eq!(ui.width("right-panel"), SCREEN_WIDE.width - sidebar_width);
        ui.press("panel-fill");
        assert_eq!(ui.node("conversation").target.node(), Some(conversation));
        assert_eq!(ui.width("right-panel"), split_width);

        ui.press("panel-tab-files");
        assert!(ui.has("panel-files"));
        assert!(!ui.has("panel-changes"));
        ui.press("panel-close-files");
        assert!(!ui.has("panel-tab-files"));
        assert!(ui.has("panel-changes"));
        ui.press("panel-close-changes");
        assert!(ui.has("panel-empty"));
        ui.press("panel-hide");
        assert!(!ui.has("right-panel"));
        ui.dispatch(Input::Host(HostReply::MenuCommand {
            name: "octoii.changes".into(),
            chord: None,
        }));
        assert!(ui.has("panel-changes"));
        ui.press("panel-hide");

        ui.dispatch(Input::Host(HostReply::MenuCommand {
            name: "octoii.settings".into(),
            chord: None,
        }));
        ui.wait_for_node("settings").await;
        assert!(ui.has("settings-search"));
        assert!(ui.has("appearance-system"));
        assert!(ui.has("conversation"));
        ui.press("settings-close");
        assert!(!ui.has("settings"));
        ui.wait_for_title("Release planner").await;

        let notes_id = sidebar_id(&notes);
        let menu = format!("sidebar-thread-menu-{notes}");
        assert!(!ui.has(&menu));
        let target = ui.node(&notes_id).target;
        ui.act(
            target,
            AgentAction::Accessibility {
                action: A11yAction::ShowContextMenu,
            },
        );
        ui.wait_for_node(&menu).await;
        ui.press(&format!("sidebar-settle-{notes}"));
        ui.wait_for_node("sidebar-settled-toggle").await;
        assert!(!ui.has(&notes_id));
        ui.press("sidebar-settled-toggle");
        let target = ui.node(&notes_id).target;
        ui.act(
            target,
            AgentAction::Accessibility {
                action: A11yAction::ShowContextMenu,
            },
        );
        ui.press(&format!("sidebar-restore-{notes}"));
        ui.wait_for("the restored thread returns to the active list", |tree| {
            node(tree, &notes_id).is_some() && node(tree, "sidebar-settled-toggle").is_none()
        })
        .await;

        ui.tap("sidebar-search");
        ui.text("Architecture");
        ui.wait_for("sidebar search narrows the thread list", |tree| {
            node(tree, &sidebar_id(&notes)).is_some() && node(tree, &sidebar_id(&planner)).is_none()
        })
        .await;
        ui.press("sidebar-search-clear");
        assert!(ui.has(&sidebar_id(&planner)));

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
        assert!(node(&immediate, "user-message-0").is_none());

        ui.wait_for(
            "the committed message replaces the optimistic row",
            |tree| {
                node(tree, "user-message-0").is_some()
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
        assert!(has_text(&ui.snapshot(), "What should we work on?"));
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

#[tokio::test]
async fn compact_changes_comment_submits_exact_view_reference() {
    let (models, model) = fixture_models(mock([assistant_reply("Comment received.")]));
    with_daemon(models, move |profile| async move {
        let workspace = git_workspace(profile.parent().unwrap());
        let runtime = connect(&profile).await;
        let thread = create_thread(&runtime, &model, "Review this change", Some(workspace)).await;
        let diff = runtime.workspace_diff(&thread, DiffScope::Uncommitted).await.unwrap();
        let (old, new) = (diff.old.unwrap(), diff.new.unwrap());
        let mut ui = Ui::launch(runtime.clone(), SCREEN_COMPACT);

        assert!(!ui.has("sidebar"));
        ui.press("show-sidebar");
        assert!(ui.has("sidebar-drawer"));
        ui.press(&sidebar_id(&thread));
        assert!(!ui.has("sidebar-drawer"));
        ui.wait_for_title("Review this change").await;
        ui.press("thread-details");
        assert!(ui.has("thread-details-popover"));
        assert!(!ui.has("thread-details-float"));
        ui.press("thread-details-close");
        assert!(!ui.has("thread-details-popover"));

        ui.press("thread-changes");
        assert_eq!(ui.width("right-panel"), SCREEN_COMPACT.width);
        assert!(!ui.has("conversation"));
        assert!(!ui.has("panel-fill"));
        ui.back();
        assert!(!ui.has("right-panel"));
        assert!(ui.has("conversation"));
        ui.press("thread-changes");
        ui.wait_for_node("panel-diff-file-notes.txt").await;
        ui.press("panel-diff-file-notes.txt");
        let line = "panel-diff-line-unified-2";
        ui.wait_for_node(line).await;
        assert_eq!(ui.node(line).label.as_deref(), Some("Comment on new line 1"));
        let theme = octoii_ui::theme::ThemeSettings::default();
        let [r, g, b, _] = theme.light.color(octara::prelude::ColorToken::Surface).components;
        let [tr, tg, tb, _] = theme.light.color(octoii_ui::theme::DIFF_ADDED).components;
        let tint = octara::prelude::Color::new([
            r + (tr - r) * 0.16,
            g + (tg - g) * 0.16,
            b + (tb - b) * 0.16,
            1.0,
        ]);
        let tree = ui.driver.app().runtime().window(ui.window).unwrap().tree();
        assert_eq!(tree.visual(tree.test_ids(line)[0]).background, Some(tint));
        ui.tap(line);
        ui.node("panel-diff-comment-input");
        ui.text("Clarify these notes.");
        ui.press("panel-diff-comment-add");

        assert!(!ui.has("right-panel"));
        assert!(ui.has("composer-view-ref-0"));
        ui.wait_for_model(&model).await;
        ui.press("composer-send");
        ui.wait_for("committed reply", |tree| has_text(tree, "Comment received.")).await;
        let history = ReadProfile::open(&profile).await.unwrap().history(&thread).await.unwrap();
        let expected = ViewRef {
            view_id: "diff:notes.txt".into(),
            kind: ViewKind::Diff,
            anchor: ViewAnchor::Lines { start: 1, end: 1 },
            evidence: ViewEvidence::Text {
                snippet: format!("notes.txt:1 (new) ({old} → {new})\n+updated notes"),
            },
            note: Some("Clarify these notes.".into()),
        };
        let submitted: Vec<_> = history.iter().filter_map(|(_, event)| match event {
            ThreadEvent::UserMessage { parts, .. } => Some(parts.as_slice()),
            _ => None,
        }).collect();
        assert!(matches!(submitted.as_slice(), [[MessagePart::ViewRef(reference)]] if reference == &expected), "{submitted:?}");

        ui.close();
        runtime.shutdown().await.unwrap();
    }).await;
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
            "question",
            "question-1",
            json!({"prompt": "Continue this turn?"}),
        )),
        assistant_reply("Question answered."),
        response(tool_call(
            "execute",
            "execute-1",
            json!({
                "code": "return await tools.terminal({action:'close', id:'fixture-terminal'})"
            }),
        )),
        assistant_reply(STREAMED),
    ]);
    let (models, model) = fixture_models(transport);
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let status = runtime.daemon_status().await.unwrap();
        let thread = create_thread(&runtime, &model, "Resident turn", None).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        ui.press(&sidebar_id(&thread));
        ui.wait_for_title("Resident turn").await;
        ui.wait_for_model(&model).await;
        assert!(!ui.has("sidebar-needs-you"));
        assert_eq!(menu_enabled(&ui.driver.take_host_commands(), "octoii.stop"), Some(false));
        ui.send("Ask a question").await;
        ui.wait_for_node("ask-dock").await;
        let commands = ui.driver.take_host_commands();
        assert!(commands.iter().any(|command| matches!(command, HostCommand::SetAppBadge { badge: Some(badge) } if badge.as_ref() == "1")));
        assert!(commands.iter().any(|command| matches!(command, HostCommand::RequestUserAttention { attention: UserAttention::Informational, .. })));
        assert!(!ui.has("composer"));
        assert!(has_text(&ui.snapshot(), "Continue this turn?"));
        ui.tap("ask-answer");
        ui.text("Continue.");
        ui.press("ask-allow");
        ui.wait_for_within(
            turn_handoff_timeout(),
            "inline answer is resolved",
            |tree| {
                has_text(tree, "Question answered.") && node(tree, "sidebar-needs-you").is_none()
            },
        )
        .await;
        assert!(!ui.has("ask-dock"));
        assert!(ui.driver.take_host_commands().iter().any(|command| matches!(command, HostCommand::SetAppBadge { badge: None })));

        ui.send("Request permission").await;
        ui.wait_for_within(
            turn_handoff_timeout(),
            "tool approval is requested",
            |tree| node(tree, "ask-effect-0").is_some(),
        )
        .await;
        assert!(!ui.has("composer"));
        assert!(ui.has("thread-waiting"));
        assert!(!ui.has("ask-effect-0-details"));
        ui.press("ask-effect-0-details-toggle");
        assert!(ui.has("ask-effect-0-details"));
        ui.press("ask-effect-0-details-toggle");
        assert!(!ui.has("ask-effect-0-details"));
        ui.press("sidebar-needs-you");
        ui.wait_for_title("Resident turn").await;
        assert!(ui.has("ask-dock"));
        assert!(!ui.has("triage"));
        ui.press("ask-allow");
        ui.wait_for_within(
            turn_handoff_timeout(),
            "tool approval clears the inbox",
            |tree| node(tree, "ask-dock").is_none(),
        )
        .await;
        assert!(!ui.has("sidebar-needs-you"));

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
        assert_eq!(resolved[0].decision, ApprovalDecision::Approve);
        assert_eq!(resolved[0].answer.as_deref(), Some("Continue."));
        assert_eq!(&resolved[1].id, requested[1]);
        assert_eq!(resolved[1].decision, ApprovalDecision::Approve);
        assert_eq!(resolved[1].answer, None);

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
        let reconnected_status = reconnected.daemon_status().await.unwrap();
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

#[derive(Default)]
struct FixturePlatform {
    native_browser: bool,
    saved_theme: Mutex<Option<octoii_ui::theme::ThemeSettings>>,
    modifiers: Option<tokio::sync::watch::Sender<bool>>,
    routes: Option<tokio::sync::watch::Sender<Option<String>>>,
    notifications: Mutex<Vec<octoii_ui::ThreadNotification>>,
}

impl octoii_ui::PlatformBridge for FixturePlatform {
    fn notify_thread(&self, notification: octoii_ui::ThreadNotification) -> Result<(), String> {
        self.notifications.lock().unwrap().push(notification);
        Ok(())
    }

    fn notification_activations(&self) -> Option<tokio::sync::watch::Receiver<Option<String>>> {
        self.routes
            .as_ref()
            .map(tokio::sync::watch::Sender::subscribe)
    }

    fn primary_modifier_changes(&self) -> Option<tokio::sync::watch::Receiver<bool>> {
        self.modifiers
            .as_ref()
            .map(tokio::sync::watch::Sender::subscribe)
    }

    fn load_theme(&self) -> Option<octoii_ui::theme::ThemeSettings> {
        self.saved_theme.lock().unwrap().clone()
    }

    fn save_theme(&self, settings: &octoii_ui::theme::ThemeSettings) -> Result<(), String> {
        *self.saved_theme.lock().unwrap() = Some(settings.clone());
        Ok(())
    }

    fn native_browser(&self) -> bool {
        self.native_browser
    }
}

struct Ui {
    driver: HeadlessDriver,
    window: WindowId,
}

impl Ui {
    fn runtime_window(&self) -> &octara::runtime::WindowRuntime {
        self.driver.app().runtime().window(self.window).unwrap()
    }

    fn launch(runtime: RuntimeHandle, size: Size) -> Self {
        Self::launch_on(runtime, size, Arc::new(FixturePlatform::default()))
    }

    fn launch_with_theme(
        runtime: RuntimeHandle,
        size: Size,
        variant: octoii_ui::theme::ThemeVariant,
    ) -> Self {
        let mut ui = Self::launch(runtime, size);
        let scheme = match variant {
            octoii_ui::theme::ThemeVariant::Light => ColorScheme::Light,
            octoii_ui::theme::ThemeVariant::Dark => ColorScheme::Dark,
        };
        ui.set_system_scheme(scheme);
        ui
    }

    fn set_system_scheme(&mut self, color_scheme: ColorScheme) {
        self.driver
            .app_mut()
            .runtime_mut()
            .set_system_preferences(SystemPreferences {
                color_scheme,
                ..SystemPreferences::default()
            })
            .unwrap();
    }

    fn launch_on(
        runtime: RuntimeHandle,
        size: Size,
        platform: Arc<dyn octoii_ui::PlatformBridge>,
    ) -> Self {
        let mut driver = HeadlessDriver::default();
        let app = octoii_ui::app(runtime, platform)
            .with_module(octara_picker::mock())
            .with_module(octara_webview::mock());
        let windows = driver.launch(app).unwrap();
        let [window] = windows.as_slice() else {
            panic!("expected one Octoii window")
        };
        let mut ui = Self {
            driver,
            window: *window,
        };
        if ui.snapshot().viewport.size != size {
            ui.dispatch(Input::Host(HostReply::ViewportChanged(WindowViewport {
                size,
                scale: 1.0,
                ..WindowViewport::default()
            })));
        }
        assert_eq!(ui.snapshot().viewport.size, size);
        ui
    }

    fn capture_png(&mut self, path: &Path) {
        self.driver.app_mut().runtime_mut().settle().unwrap();
        self.audit(path.file_name().unwrap().to_str().unwrap());
        let receipt = self.execute(AgentCommand::Capture {
            source: octara::model::capture::CaptureSource::Painted,
            settle_ms: 0,
        });
        let picture = receipt.capture.expect("painted capture receipt").picture;
        let image =
            image::RgbaImage::from_raw(picture.width(), picture.height(), picture.into_rgba())
                .expect("RGBA dimensions match");
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        image.save(path).unwrap();
    }

    fn audit(&mut self, scene: &str) {
        let findings = self.execute(AgentCommand::Audit).findings.unwrap();
        let tree = self.runtime_window().tree();
        let mut failures = Vec::new();
        let mut clipped = Vec::new();
        let mut blocked_by_modal = 0;
        let mut parked = 0;
        let visible = |name| tree.test_ids(name).iter().any(|&node| tree.is_shown(node));
        let draft_covered = visible("ask-dock") || visible("new-thread-page");
        let workspace_covered = visible("right-panel") && !visible("conversation");
        for finding in findings {
            let id = finding.node.node().unwrap();
            let source = tree
                .provenance(id)
                .and_then(|source| source.test_id.as_deref());
            if finding.code == codes::CLIPPED_TEXT.id {
                clipped.push((
                    source,
                    tree.text(id).map(|text| text.text.as_ref()),
                    finding,
                ));
                continue;
            }
            // Octara also reports authored tab stops behind a modal. Its focus trap
            // deliberately makes these inactive until the dialog is dismissed.
            if finding.code == codes::DEAD_FOCUS_TARGET.id
                && tree
                    .front_modal()
                    .is_some_and(|modal| !tree.is_in_modal_scope(id, modal))
                && tree.focus() != Some(id)
            {
                blocked_by_modal += 1;
                continue;
            }
            // A retained conversation keeps its authored tab stops. Octara reports them even
            // while their branch is parked; the runtime must still exclude them from focus.
            if finding.code == codes::DEAD_FOCUS_TARGET.id
                && !tree.is_shown(id)
                && !tree.is_focusable(id)
                && tree.focus() != Some(id)
                && std::iter::successors(Some(id), |&node| tree.physical_parent(node))
                    .filter_map(|node| tree.provenance(node)?.test_id.as_deref())
                    .any(|name| {
                        name.starts_with("composer/")
                            || name.starts_with("thread-transcript/")
                            || (draft_covered && name == "thread-dock")
                            || (workspace_covered && name == "conversation")
                    })
            {
                parked += 1;
                continue;
            }
            failures.push((source, finding));
        }
        println!(
            "Octara audit {scene}: {} clipped, {blocked_by_modal} outside modal, {parked} parked",
            clipped.len()
        );
        if !clipped.is_empty() {
            println!("{clipped:?}");
        }
        assert!(failures.is_empty(), "Octara audit {scene}: {failures:#?}");
    }

    fn snapshot(&mut self) -> TreeSnapshot {
        self.driver.app_mut().runtime_mut().settle().unwrap();
        self.execute(AgentCommand::Observe).snapshot.unwrap()
    }

    fn execute(&mut self, command: AgentCommand) -> AgentReceipt {
        let receipt = self
            .driver
            .execute(AgentRequest::new(Some(self.window), command));
        assert!(receipt.ok, "{receipt:?}");
        assert!(receipt.diagnostics.is_empty(), "{:?}", receipt.diagnostics);
        receipt
    }

    fn dispatch(&mut self, input: Input) {
        self.driver.dispatch(self.window, input).unwrap();
    }

    fn act(&mut self, target: TargetRef, action: AgentAction) {
        let receipt = self.execute(AgentCommand::Act { target, action });
        assert_eq!(receipt.handled, Some(true), "{receipt:?}");
    }

    fn has(&mut self, id: &str) -> bool {
        node(&self.snapshot(), id).is_some()
    }

    fn node(&mut self, id: &str) -> NodeSnapshot {
        let snapshot = self.snapshot();
        node(&snapshot, id).cloned().unwrap_or_else(|| {
            let ids = snapshot
                .nodes
                .iter()
                .filter(|node| node.shown)
                .filter_map(|node| node.test_id.as_deref())
                .collect::<Vec<_>>();
            panic!("missing visible node {id:?}, visible IDs: {ids:?}");
        })
    }

    fn width(&mut self, id: &str) -> f32 {
        self.node(id).geometry.unwrap().rect.w
    }

    fn wheel_transcript(&mut self, vertical: f32) {
        self.dispatch(Input::Interaction(InteractionEvent::Wheel {
            pos: point(550.0, 200.0),
            delta: Vec2::new(0.0, vertical),
            phase: octara::model::input::WheelPhase::Discrete,
            mods: Modifiers::empty(),
        }));
    }

    fn font_size(&mut self, text: &str) -> f32 {
        let node = self
            .snapshot()
            .nodes
            .into_iter()
            .find(|node| node.shown && node.text.as_deref() == Some(text))
            .unwrap_or_else(|| panic!("missing text {text:?}"));
        self.driver
            .app()
            .runtime()
            .window(self.window)
            .unwrap()
            .tree()
            .visual(node.target.node().unwrap())
            .font_size
    }

    fn press(&mut self, id: &str) {
        let target = self.node(id).target;
        self.act(
            target,
            AgentAction::Accessibility {
                action: A11yAction::Press,
            },
        );
    }

    fn tap(&mut self, id: &str) {
        let snapshot = self.snapshot();
        let target = node(&snapshot, id).unwrap_or_else(|| panic!("missing tap target {id:?}"));
        self.tap_node(&snapshot, target, Modifiers::empty());
    }

    fn tap_node(&mut self, snapshot: &TreeSnapshot, target: &NodeSnapshot, modifiers: Modifiers) {
        let rect = target.geometry.unwrap().rect;
        let mut pos = point(rect.x + rect.w / 2.0, rect.y + rect.h / 2.0);
        let mut parent = target.parent;
        while let Some(ancestor) =
            parent.and_then(|parent| snapshot.nodes.iter().find(|node| node.target == parent))
        {
            if let Some(geometry) = ancestor.geometry {
                pos.x += geometry.rect.x;
                pos.y += geometry.rect.y;
            }
            if let Some(offset) = ancestor.scroll_offset {
                pos.x -= offset.x;
                pos.y -= offset.y;
            }
            parent = ancestor.parent;
        }
        self.act(target.target, AgentAction::Tap { pos, modifiers });
    }

    fn tap_link(&mut self, href: &str, modifiers: Modifiers) {
        let snapshot = self.snapshot();
        let target = self
            .link_target(href)
            .unwrap_or_else(|| panic!("missing link {href:?}"));
        let node = snapshot
            .nodes
            .iter()
            .find(|node| node.target.node() == target.node())
            .unwrap();
        self.tap_node(&snapshot, node, modifiers);
    }

    fn text(&mut self, value: &str) {
        self.edit(TextEdit::Insert {
            text: value.into(),
            replacement: None,
        });
    }

    fn edit(&mut self, edit: TextEdit) {
        let snapshot = self.snapshot();
        let editor = snapshot.editor.expect("focus must own an editor");
        self.act(
            snapshot.focus.unwrap(),
            AgentAction::Editor {
                event: Box::new(EditorEvent::Edit {
                    session: editor.session,
                    expected_rev: editor.document_rev,
                    edit,
                }),
            },
        );
    }

    fn replace_text(&mut self, id: &str, value: &str) {
        let target = self.node(id).target;
        self.act(
            target,
            AgentAction::Accessibility {
                action: A11yAction::Focus,
            },
        );
        let editor = self.snapshot().editor.expect("focus must own an editor");
        self.act(
            target,
            AgentAction::Editor {
                event: Box::new(EditorEvent::Edit {
                    session: editor.session,
                    expected_rev: editor.document_rev,
                    edit: TextEdit::Insert {
                        text: value.into(),
                        replacement: Some(0..editor.value.unwrap().len()),
                    },
                }),
            },
        );
    }

    fn key(&mut self, key: Key, modifiers: Modifiers) {
        let snapshot = self.snapshot();
        let key = KeyEvent::new(key, modifiers);
        if let Some(editor) = snapshot.editor {
            self.act(
                snapshot.focus.unwrap(),
                AgentAction::Editor {
                    event: Box::new(EditorEvent::KeyIntercept {
                        session: editor.session,
                        expected_rev: editor.document_rev,
                        key,
                    }),
                },
            );
        } else {
            self.act(
                snapshot.focus.unwrap_or(snapshot.target),
                AgentAction::Key { event: key },
            );
        }
    }

    fn select_editor(&mut self, caret: usize) {
        let snapshot = self.snapshot();
        let editor = snapshot.editor.expect("focus must own an editor");
        self.act(
            snapshot.focus.unwrap(),
            AgentAction::Editor {
                event: Box::new(EditorEvent::Select {
                    session: editor.session,
                    expected_rev: editor.document_rev,
                    selection: (caret, caret),
                }),
            },
        );
    }

    fn editor_command(&mut self, command: EditorCommand) {
        let snapshot = self.snapshot();
        let editor = snapshot.editor.expect("focus must own an editor");
        self.act(
            snapshot.focus.unwrap(),
            AgentAction::Editor {
                event: Box::new(EditorEvent::Command {
                    session: editor.session,
                    expected_rev: editor.document_rev,
                    command,
                }),
            },
        );
    }

    async fn send(&mut self, message: &str) {
        self.command("octoii.focus");
        self.text(message);
        self.wait_for("the composer is ready to send", |tree| {
            node(tree, "composer-send").is_some_and(|node| node.interactive)
        })
        .await;
        self.press("composer-send");
    }

    fn command(&mut self, name: &str) {
        let target = self.snapshot().target;
        self.act(target, AgentAction::MenuCommand { name: name.into() });
    }

    fn link_target(&self, href: &str) -> Option<TargetRef> {
        let window = self.driver.app().runtime().window(self.window).unwrap();
        let tree = window.tree();
        tree.subtree(tree.root()).find_map(|id| {
            tree.link(id)
                .filter(|link| link.href.as_ref() == href)
                .map(|_| tree.guard(id))
        })
    }

    async fn wait_for_link(&mut self, href: &str) {
        timeout(UPDATE_TIMEOUT, async {
            loop {
                self.advance_frame();
                self.snapshot();
                if self.link_target(href).is_some() {
                    break;
                }
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("missing link {href:?}"));
    }

    fn follow_link(&mut self, href: &str) {
        self.snapshot();
        let target = self
            .link_target(href)
            .unwrap_or_else(|| panic!("missing link {href:?}"));
        self.act(
            target,
            AgentAction::Accessibility {
                action: A11yAction::Focus,
            },
        );
        self.key(Key::Enter, Modifiers::empty());
    }

    fn expect_browser_command(&mut self, button: &str, expected: WebViewCommand) {
        let tree = self.runtime_window().tree();
        let target = tree.guard(tree.test_ids(button)[0]);
        let app = self.driver.app_mut();
        // Read the typed request before the headless WebView mock consumes it.
        app.dispatch(
            self.window,
            Input::Host(HostReply::AccessibilityAction {
                target,
                action: A11yAction::Press,
            }),
        )
        .unwrap();
        let commands = app.runtime_mut().take_typed_native_commands();
        assert!(
            commands.iter().any(|(window, command)| {
                *window == self.window
                    && command.payload.downcast_ref::<WebViewCommand>() == Some(&expected)
            }),
            "expected Browser command {expected:?}: {commands:?}"
        );
    }

    fn back(&mut self) {
        for phase in [BackPhase::Started, BackPhase::Completed] {
            self.dispatch(Input::Interaction(InteractionEvent::BackGesture {
                id: 1,
                phase,
            }));
        }
    }

    fn advance_frame(&mut self) {
        let now = self.driver.app().runtime().now();
        self.driver
            .advance_to(now + Duration::from_millis(100))
            .unwrap();
    }

    async fn wait_for(&mut self, description: &str, ready: impl FnMut(&TreeSnapshot) -> bool) {
        self.wait_for_within(UPDATE_TIMEOUT, description, ready)
            .await;
    }

    async fn wait_for_within(
        &mut self,
        duration: Duration,
        description: &str,
        mut ready: impl FnMut(&TreeSnapshot) -> bool,
    ) {
        let deadline = Instant::now() + duration;
        loop {
            self.advance_frame();
            let snapshot = self.snapshot();
            if let Some(error) = node(&snapshot, "runtime-error") {
                let message = snapshot
                    .nodes
                    .iter()
                    .filter(|node| node.parent == Some(error.target))
                    .find_map(|node| node.text.as_deref());
                panic!("runtime error while waiting for {description}: {message:?}");
            }
            if ready(&snapshot) {
                return;
            }
            if Instant::now() >= deadline {
                let visible = snapshot
                    .nodes
                    .iter()
                    .filter(|node| node.shown)
                    .filter_map(|node| node.text.as_deref().or(node.label.as_deref()))
                    .collect::<Vec<_>>();
                panic!("timed out waiting for {description}; visible text: {visible:?}");
            }
            sleep(Duration::from_millis(20)).await;
        }
    }

    async fn wait_for_node(&mut self, id: &str) {
        self.wait_for(id, |tree| node(tree, id).is_some()).await;
    }

    async fn wait_for_code(&mut self, source: &str) {
        self.wait_for("the settled Rust code block", |tree| {
            tree.nodes
                .iter()
                .any(|node| node.shown && node.role == Some(Role::Code))
                && tree.nodes.iter().any(|node| {
                    node.shown
                        && node
                            .text
                            .as_deref()
                            .is_some_and(|text| text.contains(source))
                })
        })
        .await;
    }

    async fn wait_for_title(&mut self, title: &str) {
        self.wait_for(title, |tree| text_of(tree, "thread-title") == Some(title))
            .await;
    }

    async fn wait_for_model(&mut self, model: &str) {
        let name = model.rsplit('/').next().unwrap();
        self.wait_for(model, |tree| {
            node(tree, "composer").is_some()
                && tree.nodes.iter().any(|node| {
                    node.shown
                        && node.text.as_deref().is_some_and(|text| {
                            text == name
                                || text
                                    .rsplit_once(" / ")
                                    .is_some_and(|(_, label)| label == name)
                        })
                })
        })
        .await;
    }

    fn close(mut self) {
        self.driver.app_mut().close_window(self.window).unwrap();
        let diagnostics = self.driver.app_mut().runtime_mut().take_diagnostics();
        assert!(diagnostics.is_empty(), "{diagnostics:?}");
    }
}

fn node<'a>(tree: &'a TreeSnapshot, id: &str) -> Option<&'a NodeSnapshot> {
    tree.nodes
        .iter()
        .find(|node| node.shown && node.test_id.as_deref() == Some(id))
}

fn text_of<'a>(tree: &'a TreeSnapshot, id: &str) -> Option<&'a str> {
    node(tree, id)?.text.as_deref()
}

fn has_text(tree: &TreeSnapshot, value: &str) -> bool {
    tree.nodes
        .iter()
        .any(|node| node.shown && node.text.as_deref() == Some(value))
}

fn sidebar_id(thread: &str) -> String {
    format!("sidebar-thread-{thread}")
}

async fn create_thread(
    runtime: &RuntimeHandle,
    model: &str,
    title: &str,
    workspace: Option<PathBuf>,
) -> String {
    runtime
        .create_thread(NewThread {
            title: title.into(),
            model: model.into(),
            workspace,
            mode: Mode::Default,
        })
        .await
        .unwrap()
        .id
}

async fn with_daemon<F: Future<Output = ()>>(models: Arc<Models>, test: impl FnOnce(PathBuf) -> F) {
    let directory = tempfile::Builder::new()
        .prefix("octoii-ui-")
        .tempdir_in("/tmp")
        .unwrap();
    let profile = directory.path().join("profile");
    let daemon = Daemon::new(LocalProfile::init(&profile).await.unwrap(), None).with_models(models);
    let (stop, stopping) = oneshot::channel();
    let run = daemon.run_until(
        TunnelServeConfig {
            relays: vec![],
            stun: vec![],
        },
        None,
        async {
            let _ = stopping.await;
        },
    );
    let clients = async {
        test(profile.clone()).await;
        stop.send(()).unwrap();
    };
    timeout(Duration::from_secs(90), async {
        let (result, ()) = tokio::join!(run, clients);
        result.unwrap();
    })
    .await
    .expect("test and daemon shutdown complete");
    assert!(!profile.join(SOCKET_NAME).exists());
}

fn turn_handoff_timeout() -> Duration {
    // A fresh turn can wait for the incumbent daemon lease to expire.
    Duration::from_millis(NodeConfig::default().lease.get()) + UPDATE_TIMEOUT
}

async fn connect(profile: &Path) -> RuntimeHandle {
    timeout(UPDATE_TIMEOUT, async {
        loop {
            match RuntimeHandle::connect_daemon(profile).await {
                Ok(runtime) => return runtime,
                Err(octoii_client::Error::DaemonUnavailable(_)) => {
                    sleep(Duration::from_millis(10)).await
                }
                Err(error) => panic!("failed to connect to the fixture daemon: {error}"),
            }
        }
    })
    .await
    .expect("the fixture daemon listens")
}

fn git_workspace(parent: &Path) -> PathBuf {
    changed_workspace(parent, "notes.txt", "original notes\n", "updated notes\n")
}

fn changed_workspace(parent: &Path, file: &str, before: &str, after: &str) -> PathBuf {
    let workspace = parent.join("workspace");
    fs::create_dir(&workspace).unwrap();
    fixture_git(&workspace, &["init", "--quiet", "--initial-branch=main"]);
    let path = workspace.join(file);
    fs::write(&path, before).unwrap();
    fixture_git(&workspace, &["add", file]);
    fixture_commit(&workspace, "Fixture baseline");
    fs::write(path, after).unwrap();
    workspace.canonicalize().unwrap()
}

fn fixture_commit(workspace: &Path, message: &str) {
    fixture_git(
        workspace,
        &[
            "-c",
            "user.name=Octoii UI fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--quiet",
            "--no-gpg-sign",
            "-m",
            message,
        ],
    );
}

fn fixture_git(workspace: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(workspace)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["-c", "core.hooksPath=/dev/null"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

struct GatedTransport {
    transport: MockTransport,
    gate: Mutex<Option<oneshot::Receiver<()>>>,
    gate_on_remaining: usize,
}

impl Transport for GatedTransport {
    fn send(
        &self,
        request: http::Request<Bytes>,
    ) -> BoxFuture<'static, Result<http::Response<Body>, TransportError>> {
        let response = self.transport.send(request);
        let gate = if self.transport.responses.lock().unwrap().len() == self.gate_on_remaining {
            self.gate.lock().unwrap().take()
        } else {
            None
        };
        Box::pin(async move {
            let response = response.await?;
            let Some(gate) = gate else {
                return Ok(response);
            };
            let (parts, body) = response.into_parts();
            let prefix = sse([
                json!({"type":"response.output_item.added","output_index":0,"item":assistant_item("")}),
                json!({"type":"response.output_text.delta","output_index":0,"delta":STREAMED}),
            ]);
            let suffix = stream::once(async move {
                let _ = gate.await;
                body
            })
            .flatten();
            let stream: Body = Box::pin(stream::iter([Ok(prefix)]).chain(suffix));
            Ok(http::Response::from_parts(parts, stream))
        })
    }
}

fn mock(replies: impl IntoIterator<Item = Vec<Bytes>>) -> Arc<MockTransport> {
    let transport = Arc::new(MockTransport::default());
    transport.responses.lock().unwrap().extend(replies);
    transport
}

fn fixture_models(transport: Arc<dyn Transport>) -> (Arc<Models>, String) {
    let catalogue = octoii_ai::catalogue::bundled();
    let model = catalogue
        .iter()
        .find(|model| {
            model.provider == "openai"
                && model
                    .context_length
                    .is_some_and(|length| length > 32 * 1024)
        })
        .unwrap()
        .reference();
    let credentials = Arc::new(CredentialStore::default());
    credentials
        .keep(
            "openai",
            &Credential::ApiKey {
                api_key: "fixture".into(),
            },
        )
        .unwrap();
    let models = Models::new(
        Host {
            credentials,
            transport,
            new_id: Arc::new(|| "fixture".into()),
            clock: Arc::new(|| 1000),
        },
        vec![Provider::of(Arc::new(drivers::OPENAI))],
        catalogue,
    );
    (Arc::new(models), model)
}

fn is_finished_reply(event: &ThreadEvent) -> bool {
    matches!(event, ThreadEvent::AssistantTurn(reply) if reply.text == STREAMED)
}

fn tool_call(name: &str, id: &str, arguments: Value) -> Value {
    json!({"type":"function_call","call_id":id,"name":name,"arguments":arguments.to_string(),"status":"completed"})
}

fn assistant_item(text: &str) -> Value {
    json!({"type":"message","id":"message","role":"assistant","content":[{"type":"output_text","text":text}]})
}

fn assistant_reply(text: &str) -> Vec<Bytes> {
    response(assistant_item(text))
}

fn response(item: Value) -> Vec<Bytes> {
    vec![sse([
        json!({"type":"response.output_item.added","output_index":0,"item":item}),
        json!({"type":"response.output_item.done","output_index":0,"item":item}),
        json!({"type":"response.completed","response":{"id":"reply","status":"completed","output":[item],"usage":{"input_tokens":100,"output_tokens":10}}}),
    ])]
}

fn capture_response(items: Vec<Value>) -> Vec<Bytes> {
    let events = items.iter().enumerate().flat_map(|(index, item)| {
        [
            json!({"type":"response.output_item.added","output_index":index,"item":item}),
            json!({"type":"response.output_item.done","output_index":index,"item":item}),
        ]
    });
    vec![sse(events.chain([json!({
        "type":"response.completed",
        "response": {"id":"reply","status":"completed","output":items,"usage":{"input_tokens":48200,"output_tokens":3800}}
    })]))]
}

/// Link the visible caption to the live View ID returned by the fixture daemon.
struct VisualTransport(Arc<MockTransport>);

impl Transport for VisualTransport {
    fn send(
        &self,
        request: http::Request<Bytes>,
    ) -> BoxFuture<'static, Result<http::Response<Body>, TransportError>> {
        const MARK: &str = "CAPTURE_VIEW_ID";
        if let Some(next) = self.0.responses.lock().unwrap().front_mut() {
            for frame in next {
                let text = std::str::from_utf8(frame).expect("fixture SSE is UTF-8");
                if text.contains(MARK) {
                    let body: Value =
                        serde_json::from_slice(request.body()).expect("fixture request body");
                    let id = returned_view_id(&body)
                        .expect("the daemon acknowledged the presented View");
                    *frame = text.replace(MARK, &id).into();
                }
            }
        }
        self.0.send(request)
    }
}

fn returned_view_id(value: &Value) -> Option<String> {
    match value {
        Value::Object(fields) => fields
            .get("view_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or_else(|| fields.values().find_map(returned_view_id)),
        Value::Array(items) => items.iter().find_map(returned_view_id),
        Value::String(text) if text.starts_with('{') || text.starts_with('[') => {
            serde_json::from_str::<Value>(text)
                .ok()
                .and_then(|value| returned_view_id(&value))
        }
        _ => None,
    }
}

fn sse(events: impl IntoIterator<Item = Value>) -> Bytes {
    events
        .into_iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect::<String>()
        .into()
}

#[tokio::test]
#[ignore = "visual parity capture harness; run with OCTOII_CAPTURE_DIR=... -- --ignored"]
async fn capture_v2_screens() {
    use octoii_ui::theme::ThemeVariant;

    let out_dir = PathBuf::from(
        std::env::var("OCTOII_CAPTURE_DIR").expect("set OCTOII_CAPTURE_DIR to save PNGs"),
    );
    let reply_md = concat!(
        "Done. `RuntimeHandle::connect_or_spawn_daemon` now connects to `<data_dir>/daemon.sock` ",
        "with UID peer verification and falls back to spawning a detached `octoii-daemon` when the socket is absent or stale.\n\n",
        "- **Direct local reads:** Catalog, thread events, views, and artifacts stream directly through lock-free `TokioPackReader` into the O(1) `ReactiveStore`.\n",
        "- **Detached lifecycle:** Closing the desktop window frees 100% of GPU/AppKit resources while active turns and `octoii-tunnel` peers stay alive.\n\n",
        "```rust\nlet handle = RuntimeHandle::connect_or_spawn_daemon(&data_dir, &daemon_bin).await?;\n```\n\n",
        "All **144 workspace tests** pass with zero warnings."
    );
    let before = "use tokio::net::UnixStream;\n\nasync fn connect(path: &Path) -> Result<UnixStream> {\n    Ok(UnixStream::connect(path).await?)\n}\n";
    let after = "use tokio::net::UnixStream;\n\nasync fn connect(path: &Path) -> Result<UnixStream> {\n    let socket = UnixStream::connect(path).await?;\n    verify_peer_uid(&socket)?;\n    Ok(socket)\n}\n";
    let write = format!(
        "return await tools.write({});",
        json!({"path":"ipc.rs","content":after})
    );
    let view = || {
        tool_call(
            "view",
            "capture-view",
            json!({"action":"present", "title":"IPC review",
        "content":{"kind":"diff","old":"HEAD","path":"ipc.rs"}}),
        )
    };
    let inline_view = CardRef::InlineView("CAPTURE_VIEW_ID".into()).markdown_link("IPC review");
    let view_card = CardRef::BlockView("CAPTURE_VIEW_ID".into());
    let linked_reply = format!("{reply_md}\n\n{inline_view} and $E=mc^2$.\n\n{view_card}");
    let (models, model) = fixture_models(Arc::new(VisualTransport(mock([
        capture_response(vec![
            tool_call("execute", "write-1", json!({"code":write})),
            view(),
        ]),
        capture_response(vec![assistant_item(&linked_reply)]),
        response(view()),
        capture_response(vec![
            assistant_item(&linked_reply),
            tool_call(
                "execute",
                "approval-1",
                json!({
                    "code":"return await tools.terminal({action:'close', id:'cargo-test'})"
                }),
            ),
        ]),
    ]))));

    with_daemon(models, move |profile| async move {
        let workspace = changed_workspace(profile.parent().unwrap(), "ipc.rs", before, after);
        let named_workspace = workspace.with_file_name("octoii");
        fs::rename(workspace, &named_workspace).unwrap();
        let runtime = connect(&profile).await;
        runtime
            .set_model_defaults(model.clone(), Some(ReasoningEffort::High))
            .await
            .unwrap();
        create_thread(
            &runtime,
            &model,
            "Wire octoii-tunnel 0.0.1 peer sync",
            Some(named_workspace.clone()),
        )
        .await;
        let ask_thread = create_thread(
            &runtime,
            &model,
            "Approve LaunchAgent migration",
            Some(named_workspace.clone()),
        )
        .await;
        let main_thread = create_thread(
            &runtime,
            &model,
            "Resident daemon UDS + TokioPackReader",
            Some(named_workspace),
        )
        .await;

        let mut ui = Ui::launch_with_theme(runtime.clone(), SCREEN_WIDE, ThemeVariant::Dark);
        ui.press(&sidebar_id(&main_thread));
        ui.wait_for_title("Resident daemon UDS + TokioPackReader")
            .await;
        ui.wait_for_model(&model).await;
        ui.send("Implement auto-spawn for the resident daemon.")
            .await;
        ui.wait_for_code("let handle = RuntimeHandle::connect_or_spawn_daemon")
            .await;
        ui.wait_for_node("thread-details-float").await;
        ui.wait_for_node("turn-change-summary").await;
        ui.wait_for("the linked Diff card", |tree| {
            tree.nodes.iter().any(|node| {
                node.shown
                    && node
                        .test_id
                        .as_deref()
                        .is_some_and(|id| id.starts_with("thread-view-card-"))
            })
        })
        .await;
        let view = ui
            .snapshot()
            .nodes
            .iter()
            .find_map(|node| {
                node.test_id
                    .as_deref()?
                    .strip_prefix("thread-view-card-")
                    .map(str::to_owned)
            })
            .expect("the inline diff view has a stable ID");
        let view_header = format!("thread-view-{view}");
        ui.press(&view_header);
        ui.wait_for_node(&format!("thread-view-content-{view}"))
            .await;
        ui.wait_for("inline diff rows", |tree| {
            tree.nodes.iter().any(|node| {
                node.text
                    .as_deref()
                    .is_some_and(|line| line.contains("verify_peer_uid(&socket)?;"))
                    && node.role != Some(Role::Code)
            })
        })
        .await;
        assert!(!ui.has("right-panel"));
        ui.capture_png(&out_dir.join("02-v2-thread-details-dark.png"));
        ui.press(&format!("thread-view-panel-{view}"));
        ui.wait_for_node(&format!("panel-tab-view-{view}")).await;
        ui.press("panel-hide");
        ui.tap_link(&CardRef::InlineView(view.clone()).url(), Modifiers::META);
        ui.wait_for_node(&format!("panel-tab-view-{view}")).await;
        assert!(!ui.has("thread-inline-peek"));
        ui.press("panel-hide");
        ui.press(&view_header);

        if let Some(work_trigger) = ui
            .snapshot()
            .nodes
            .iter()
            .filter_map(|node| node.test_id.as_deref())
            .find(|id| id.starts_with("work-") && id.ends_with("-trigger"))
            .map(str::to_owned)
        {
            ui.press(&work_trigger);
            if let Some(call_trigger) = ui
                .snapshot()
                .nodes
                .iter()
                .filter_map(|node| node.test_id.as_deref())
                .find(|id| id.starts_with("call-") && id.ends_with("-trigger"))
                .map(str::to_owned)
            {
                ui.press(&call_trigger);
            }
            ui.capture_png(&out_dir.join("08-v2-thread-tools-expanded-dark.png"));
            ui.press(&work_trigger);
        }

        ui.press("turn-change-summary");
        ui.wait_for_node("turn-change-content").await;
        assert!(!ui.has("right-panel"));
        ui.capture_png(&out_dir.join("10-v2-turn-changes-inline-dark.png"));
        ui.press("turn-change-open-panel");
        ui.wait_for_node("panel-diff-file-ipc.rs").await;
        ui.press("panel-diff-file-ipc.rs");
        ui.wait_for_node("panel-diff-line-unified-2").await;
        ui.press("panel-new-tab");
        ui.press("panel-open-files");
        ui.wait_for_node("panel-files").await;
        ui.press("panel-tab-changes");
        ui.wait_for_node("panel-diff-line-unified-2").await;
        ui.capture_png(&out_dir.join("07-v2-right-panel-changes-dark.png"));
        ui.press("panel-hide");

        ui.press(&sidebar_id(&ask_thread));
        ui.wait_for_title("Approve LaunchAgent migration").await;
        ui.wait_for_model(&model).await;
        ui.send("Run workspace verification in the fixture").await;
        ui.wait_for_node("ask-dock").await;
        assert!(has_text(&ui.snapshot(), "Waiting for you"));
        ui.capture_png(&out_dir.join("03-v2-ask-dock-dark.png"));

        ui.press(&sidebar_id(&main_thread));
        ui.wait_for_title("Resident daemon UDS + TokioPackReader")
            .await;
        ui.press("composer-model");
        ui.wait_for_node("composer-model-popover").await;
        ui.capture_png(&out_dir.join("09-v2-model-picker-dark.png"));
        ui.press("composer-model");
        ui.press("sidebar-settings");
        ui.wait_for_node("appearance-dark").await;
        ui.capture_png(&out_dir.join("04-v2-settings-dark.png"));
        ui.close();

        let mut new_ui = Ui::launch_with_theme(runtime.clone(), SCREEN_WIDE, ThemeVariant::Dark);
        new_ui.wait_for_node("new-thread-page").await;
        new_ui.wait_for_model(&model).await;
        new_ui.capture_png(&out_dir.join("01-v2-new-thread-dark.png"));
        new_ui.replace_text("composer", "Compare @Resident");
        new_ui
            .wait_for("recent thread completion", |tree| {
                tree.nodes.iter().any(|node| {
                    node.shown
                        && node.role == Some(Role::ListBoxOption)
                        && node
                            .label
                            .as_deref()
                            .is_some_and(|label| label.contains("Resident daemon"))
                })
            })
            .await;
        new_ui.key(Key::Enter, Modifiers::empty());
        new_ui.text(" with @Wire");
        new_ui
            .wait_for("a reference pill and a second completion", |tree| {
                tree.editor
                    .as_ref()
                    .and_then(|editor| editor.value.as_deref())
                    .is_some_and(|value| value.contains("octoii-thread://"))
                    && tree.nodes.iter().any(|node| {
                        node.shown
                            && node.role == Some(Role::ListBoxOption)
                            && node
                                .label
                                .as_deref()
                                .is_some_and(|label| label.contains("Wire octoii-tunnel"))
                    })
            })
            .await;
        new_ui.capture_png(&out_dir.join("11-v2-composer-completion-dark.png"));
        new_ui.close();

        let mut light_ui = Ui::launch_with_theme(runtime.clone(), SCREEN_WIDE, ThemeVariant::Light);
        light_ui.press(&sidebar_id(&main_thread));
        light_ui
            .wait_for_title("Resident daemon UDS + TokioPackReader")
            .await;
        light_ui.wait_for_node("thread-details-float").await;
        light_ui
            .wait_for_code("let handle = RuntimeHandle::connect_or_spawn_daemon")
            .await;
        light_ui.wait_for_node("turn-change-summary").await;
        light_ui
            .wait_for("the light workspace is projected", |tree| {
                has_text(tree, "Worktree") && has_text(tree, "Detached HEAD")
            })
            .await;
        light_ui.capture_png(&out_dir.join("06-v2-thread-light.png"));
        light_ui.close();

        let mut mobile_ui =
            Ui::launch_with_theme(runtime.clone(), SCREEN_COMPACT, ThemeVariant::Dark);
        mobile_ui.press("show-sidebar");
        mobile_ui.press(&sidebar_id(&main_thread));
        mobile_ui
            .wait_for_title("Resident daemon UDS + TokioPackReader")
            .await;
        mobile_ui
            .wait_for_code("let handle = RuntimeHandle::connect_or_spawn_daemon")
            .await;
        mobile_ui.wait_for_node("turn-change-summary").await;
        mobile_ui
            .wait_for("the compact workspace is projected", |tree| {
                has_text(tree, "Worktree")
            })
            .await;
        assert!(!mobile_ui.has("thread-details-float"));
        mobile_ui.capture_png(&out_dir.join("05-v2-mobile-dark.png"));
        mobile_ui.close();

        runtime.shutdown().await.unwrap();
    })
    .await;
}
