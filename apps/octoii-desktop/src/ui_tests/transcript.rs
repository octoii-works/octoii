use super::*;

#[tokio::test]
async fn transcript_pages_automatically_and_restores_the_single_reader() {
    use siphon_durable::{TurnCommit, claim_and_commit_turn};
    use std::num::NonZeroU64;

    let (models, model) = fixture_models(Arc::new(MockTransport::default()));
    let dir = tempfile::Builder::new()
        .prefix("octoii-history-")
        .tempdir_in("/tmp")
        .unwrap();
    let profile = dir.path().join("profile");
    let writer = LocalProfile::init(&profile).await.unwrap();
    let new = |title| NewThread {
        title,
        model: model.clone(),
        workspace: None,
        mode: Mode::Default,
    };
    let thread = writer
        .create_thread(new("Long transcript".into()))
        .await
        .unwrap();
    let other = writer
        .create_thread(new("Other transcript".into()))
        .await
        .unwrap();
    {
        let scope = writer.scope(thread.scope_id).unwrap();
        let base = scope.begin().await.unwrap();
        let at = writer.commit_time(base.snapshot()).unwrap();
        let event_appends = (1..=166)
            .map(|seq| {
                encode(&ThreadEvent::UserMessage {
                    parts: vec![MessagePart::Content(InputContent::InputText {
                        text: format!("History turn {seq:03}"),
                    })],
                    active_view: None,
                    sender_device: writer.device_id(),
                })
                .unwrap()
            })
            .collect();
        let receipt = claim_and_commit_turn(
            &scope,
            base,
            at.physical_ms,
            NonZeroU64::new(1).unwrap(),
            TurnCommit {
                event_appends,
                ..TurnCommit::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(receipt.event_cursor_range, Some(1..=166));
    }

    let daemon = Daemon::new(writer, None).with_models(models);
    let (stop, stopping) = oneshot::channel();
    let serve = daemon.run_until(
        TunnelServeConfig {
            relays: vec![],
            stun: vec![],
        },
        None,
        async {
            let _ = stopping.await;
        },
    );
    let readers = async {
        let runtime = connect(&profile).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        ui.press(&sidebar_id(&thread.id));
        ui.wait_for_node("thread-row-166").await;
        let initial = runtime.reactive().snapshot();
        let recent = &initial.threads[&thread.id];
        assert_eq!(recent.history_before, Some(119));
        assert_eq!(recent.events.len(), 48);
        assert!(!ui.has("thread-load-earlier"));

        scroll_to_page_start(&mut ui);
        let initial_anchor = ui.node("thread-row-119");
        // Scrolling to the start places the first row at the top. Prepending and
        // the host's compensating scroll offset settle on separate feedback passes.
        let expected = 0.0;
        let store = runtime.reactive();
        ui.wait_for("older events merge into the visible list", |tree| {
            store.snapshot().threads[&thread.id].history_before == Some(71)
                && node(tree, "thread-row-119")
                    .is_some_and(|row| row.slot_origin.unwrap().0.y > 0.0)
                && transcript_row_offset(tree, "thread-row-119") == Some(expected)
        })
        .await;
        let older = ui.node("thread-row-119");
        let scroll = ui.node("thread-transcript");
        assert_eq!(older.target, initial_anchor.target);
        assert_eq!(
            older.slot_origin.unwrap().0.y - scroll.scroll_offset.unwrap().y,
            expected
        );
        assert!(ui.has("thread-back-to-bottom"));

        scroll_to_page_start(&mut ui);
        ui.wait_for("the second earlier page arrives", |tree| {
            store.snapshot().threads[&thread.id].history_before == Some(23)
                && node(tree, "thread-row-71").is_some_and(|row| row.slot_origin.unwrap().0.y > 0.0)
                && transcript_row_offset(tree, "thread-row-71") == Some(0.0)
        })
        .await;
        scroll_to_page_start(&mut ui);
        ui.wait_for("history reaches its beginning", |tree| {
            store.snapshot().threads[&thread.id]
                .history_before
                .is_none()
                && node(tree, "thread-row-23").is_some_and(|row| row.slot_origin.unwrap().0.y > 0.0)
                && transcript_row_offset(tree, "thread-row-23") == Some(0.0)
        })
        .await;
        let last_anchor = ui.node("thread-row-23");
        let last_offset = ui.node("thread-transcript").scroll_offset.unwrap().y;
        let anchor_in_view = last_anchor.slot_origin.unwrap().0.y - last_offset;

        ui.press(&sidebar_id(&other.id));
        ui.wait_for_title("Other transcript").await;
        ui.wait_for_node("thread-transcript").await;
        ui.wait_for("leaving trims the long history", |_| {
            store.snapshot().threads[&thread.id].history_before == Some(47)
        })
        .await;
        ui.press(&sidebar_id(&thread.id));
        ui.wait_for_title("Long transcript").await;
        ui.wait_for("the restored reader settles on its bookmark", |tree| {
            transcript_row_offset(tree, "thread-row-23") == Some(anchor_in_view)
        })
        .await;
        let returned = ui.node("thread-transcript");
        assert_ne!(returned.target, scroll.target);
        assert_eq!(
            ui.node("thread-row-23").slot_origin.unwrap().0.y - returned.scroll_offset.unwrap().y,
            anchor_in_view,
        );
        ui.tap("composer");
        let composer = ui.snapshot().focus;
        ui.press("thread-back-to-bottom");
        ui.wait_for("return to the tail", |tree| {
            node(tree, "thread-back-to-bottom").is_none() && node(tree, "thread-row-166").is_some()
        })
        .await;
        assert_eq!(ui.snapshot().focus, composer);
        let before = ui.node("thread-transcript").scroll_offset.unwrap().y;
        ui.wheel_transcript(-32.0);
        let after = ui.node("thread-transcript").scroll_offset.unwrap().y;
        assert!(
            ui.has("thread-back-to-bottom"),
            "offset {before} -> {after}"
        );
        ui.wheel_transcript(29.0);
        ui.wait_for("reattach within four pixels", |tree| {
            node(tree, "thread-back-to-bottom").is_none()
        })
        .await;

        ui.press("prompt-ruler-119");
        ui.wait_for("the ruler reveals a prompt", |tree| {
            transcript_row_offset(tree, "thread-row-119") == Some(0.0)
        })
        .await;
        assert_eq!(ui.snapshot().focus, composer);
        ui.driver
            .app_mut()
            .update_window(ui.window, |w| w.focus("prompt-ruler"))
            .unwrap();
        ui.key(Key::Down, Modifiers::empty());
        ui.wait_for("keyboard navigation reveals the next prompt", |tree| {
            transcript_row_offset(tree, "thread-row-120") == Some(0.0)
        })
        .await;
        ui.close();
        runtime.shutdown().await.unwrap();
        stop.send(()).unwrap();
    };
    timeout(Duration::from_secs(30), async {
        let (result, ()) = tokio::join!(serve, readers);
        result.unwrap();
    })
    .await
    .unwrap();
}

fn scroll_to_page_start(ui: &mut Ui) {
    let offset = ui.node("thread-transcript").scroll_offset.unwrap();
    ui.wheel_transcript(-offset.y);
}

fn transcript_row_offset(tree: &TreeSnapshot, id: &str) -> Option<f32> {
    let row = node(tree, id)?.slot_origin?.0.y;
    let scroll = node(tree, "thread-transcript")?.scroll_offset?.y;
    Some(row - scroll)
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
        ui.wait_for_node("live-tool-run-trigger").await;
        assert!(!ui.has("live-call-task"));
        ui.press("live-tool-run-trigger");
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
        ui.capture_workbench_fixture("m4b-terminal.png");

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
