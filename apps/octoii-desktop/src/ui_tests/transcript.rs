use super::*;

#[tokio::test]
async fn retry_button_resubmits_the_archived_turn_origin_after_a_steer() {
    use octoii_core::{agent::turn_checkpoint, llm::LlmResponse};
    use siphon_durable::{TurnCommit, archive_events, claim_and_commit_turn};
    use std::num::NonZeroU64;

    const PROMPT: &str = "Original request";
    const STEER: &str = "Steering input";
    const REPLY: &str = "Original reply";
    const RETRIED: &str = "Retried from the original request.";
    const REPLY_SEQ: u64 = 300;
    let transport = Arc::new(MockTransport::default());
    transport
        .responses
        .lock()
        .unwrap()
        .push_back(assistant_reply(RETRIED));
    let (models, model) = fixture_models(transport.clone());
    let directory = tempfile::Builder::new()
        .prefix("octoii-retry-")
        .tempdir_in("/tmp")
        .unwrap();
    let profile = directory.path().join("profile");
    let writer = LocalProfile::init(&profile).await.unwrap();
    let thread = writer
        .create_thread(NewThread {
            title: "Archived retry".into(),
            model,
            workspace: None,
            mode: Mode::Default,
        })
        .await
        .unwrap();
    {
        let scope = writer.scope(thread.scope_id).unwrap();
        let tx = scope.begin().await.unwrap();
        let at = writer.commit_time(tx.snapshot()).unwrap().physical_ms;
        let user = |text: &str| ThreadEvent::UserMessage {
            parts: vec![MessagePart::Content(InputContent::text(text))],
            active_view: None,
            sender_device: writer.device_id(),
        };
        let mut events = vec![user(PROMPT)];
        // Keep the initiating message outside the initial bounded history page.
        events.extend((2..REPLY_SEQ - 1).map(|seq| ThreadEvent::ThreadSignal(json!(seq))));
        events.extend([
            user(STEER),
            ThreadEvent::AssistantTurn(LlmResponse {
                text: REPLY.into(),
                turn_id: Some(1),
                generation: Some(REPLY_SEQ - 1),
                ..Default::default()
            }),
        ]);
        let receipt = claim_and_commit_turn(
            &scope,
            tx,
            at,
            NonZeroU64::new(1).unwrap(),
            TurnCommit {
                checkpoint_pin: Some(turn_checkpoint(1).unwrap()),
                event_appends: events.iter().map(|event| encode(event).unwrap()).collect(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(receipt.event_cursor_range, Some(1..=REPLY_SEQ));
        let segment = archive_events(&scope, 2, receipt.epoch, at)
            .await
            .unwrap()
            .unwrap()
            .segment;
        assert_eq!((segment.start_seq, segment.end_seq), (1, 1));
        let snapshot = scope.reader().snapshot().await.unwrap();
        assert!(
            scope
                .reader()
                .get(&snapshot, &event_key(1))
                .await
                .unwrap()
                .is_none()
        );
    }
    let daemon = Daemon::new(writer, None).with_models(models);
    let (stop, stopping) = oneshot::channel();
    let run = Box::pin(daemon.run_until(
        TunnelServeConfig {
            relays: vec![],
            stun: vec![],
        },
        None,
        async {
            let _ = stopping.await;
        },
    ));
    let exercise = async {
        let runtime = connect(&profile).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);
        ui.press(&sidebar_id(&thread.id));
        ui.wait_for_node(&format!("assistant-message-{REPLY_SEQ}"))
            .await;
        let projection = runtime.reactive().snapshot();
        let projected = &projection.threads[&thread.id];
        assert!(!projected.events.contains_key(&1));
        assert!(projected.events.contains_key(&(REPLY_SEQ - 1)));
        ui.press("assistant-hover-retry");
        ui.wait_for_within(turn_handoff_timeout(), "retried reply", |tree| {
            has_text(tree, RETRIED)
        })
        .await;

        let reader = ReadProfile::open(&profile).await.unwrap();
        let history = reader.history(&thread.id).await.unwrap();
        assert!(history.iter().any(|(_, event)| matches!(
            event,
            ThreadEvent::CheckpointReverted {
                turn_id: 1,
                through: 0
            }
        )));
        {
            let requests = transport.requests.lock().unwrap();
            let [request] = requests.as_slice() else {
                panic!("expected one retried turn")
            };
            let body = std::str::from_utf8(request.body()).unwrap();
            assert!(body.contains(PROMPT));
            assert!(!body.contains(STEER));
        }
        ui.close();
        runtime.shutdown().await.unwrap();
        stop.send(()).unwrap();
    };
    timeout(turn_handoff_timeout() + UPDATE_TIMEOUT, async {
        let (result, ()) = tokio::join!(run, exercise);
        result.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn transcript_pages_automatically_and_restores_the_single_reader() {
    use siphon_durable::{TurnCommit, archive_events, claim_and_commit_turn};
    use std::num::NonZeroU64;

    const LAST: u64 = 454;
    const PAGE: u64 = 48;
    const RECENT_START: u64 = LAST - PAGE + 1;
    const BOOKMARK: &str = "thread-row-23";
    const BOOKMARK_OFFSET: f32 = -11.0;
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
        let event_appends = (1..=LAST)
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
        assert_eq!(receipt.event_cursor_range, Some(1..=LAST));
        let archived = archive_events(&scope, 101, receipt.epoch, at.physical_ms)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (archived.segment.start_seq, archived.segment.end_seq),
            (1, 100)
        );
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
        let latest = format!("thread-row-{LAST}");
        ui.wait_for_node(&latest).await;
        let initial = runtime.reactive().snapshot();
        let recent = &initial.threads[&thread.id];
        assert_eq!(recent.history_before, Some(RECENT_START));
        assert_eq!(recent.events.len() as u64, PAGE);
        assert!(!ui.has("thread-load-earlier"));

        scroll_to_page_start(&mut ui);
        let initial_row = format!("thread-row-{RECENT_START}");
        let initial_anchor = ui.node(&initial_row);
        // Scrolling to the start places the first row at the top. Prepending and
        // the host's compensating scroll offset settle on separate feedback passes.
        let expected = 0.0;
        let store = runtime.reactive();
        let window = initial
            .windows
            .iter()
            .find_map(|(&window, focus)| {
                (focus.thread.as_deref() == Some(thread.id.as_str())).then_some(window)
            })
            .expect("the transcript owns its window focus");
        ui.wait_for("older events merge into the visible list", |tree| {
            store.snapshot().threads[&thread.id].transcript_before(window)
                == Some(RECENT_START - PAGE)
                && node(tree, &initial_row).is_some_and(|row| row.slot_origin.unwrap().0.y > 0.0)
                && transcript_row_offset(tree, &initial_row) == Some(expected)
        })
        .await;
        let older = ui.node(&initial_row);
        let scroll = ui.node("thread-transcript");
        assert_eq!(older.target, initial_anchor.target);
        assert_eq!(
            older.slot_origin.unwrap().0.y - scroll.scroll_offset.unwrap().y,
            expected
        );
        assert!(ui.has("thread-back-to-bottom"));

        let mut first = RECENT_START - PAGE;
        loop {
            scroll_to_page_start(&mut ui);
            let row = format!("thread-row-{first}");
            let earlier = first.checked_sub(PAGE);
            ui.wait_for("an earlier page preserves the previous first row", |tree| {
                store.snapshot().threads[&thread.id].transcript_before(window) == earlier
                    && node(tree, &row).is_some_and(|row| row.slot_origin.unwrap().0.y > 0.0)
                    && transcript_row_offset(tree, &row) == Some(0.0)
            })
            .await;
            let Some(earlier) = earlier else { break };
            first = earlier;
        }
        assert_eq!(transcript_row_offset(&ui.snapshot(), BOOKMARK), Some(0.0));
        ui.wheel_transcript(-BOOKMARK_OFFSET);
        assert_eq!(
            transcript_row_offset(&ui.snapshot(), BOOKMARK),
            Some(BOOKMARK_OFFSET)
        );

        ui.press(&sidebar_id(&other.id));
        ui.wait_for_title("Other transcript").await;
        ui.wait_for_node("thread-transcript").await;
        ui.wait_for("leaving releases the window’s older history", |_| {
            store.snapshot().threads[&thread.id].transcript_before(window) == Some(RECENT_START)
        })
        .await;
        ui.press(&sidebar_id(&thread.id));
        ui.wait_for_title("Long transcript").await;
        ui.wait_for("the restored reader settles on its bookmark", |tree| {
            transcript_row_offset(tree, BOOKMARK) == Some(BOOKMARK_OFFSET)
        })
        .await;
        let restored = store.snapshot();
        let restored = &restored.threads[&thread.id];
        assert_eq!(restored.transcript_before(window), None);
        assert_eq!(restored.transcript_after(window), Some(256));
        let events = restored.transcript_events(window);
        assert_eq!(events.len(), 256);
        assert_eq!(events.last_key_value().map(|(&seq, _)| seq), Some(256));
        let returned = ui.node("thread-transcript");
        assert_ne!(returned.target, scroll.target);
        ui.tap("composer");
        let composer = ui.snapshot().focus;
        assert!(composer.is_some());
        ui.press("thread-back-to-bottom");
        ui.wait_for("return to the tail", |tree| {
            let projection = store.snapshot();
            let projected = &projection.threads[&thread.id];
            Arc::ptr_eq(projected.transcript_events(window), &projected.events)
                && node(tree, "thread-back-to-bottom").is_none()
                && node(tree, &latest).is_some()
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
            offset: 0,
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
        let tree = ui.runtime_window().tree();
        let live_block = tree.test_ids("live-message")[0];
        let live_text = tree
            .subtree(live_block)
            .find(|&id| {
                tree.text(id)
                    .is_some_and(|text| text.text.as_ref() == "Late join")
            })
            .expect("live Markdown text node");
        assert!(tree.text_reveal(live_text).is_some_and(|reveal| {
            !reveal.finished && reveal.revealed_bytes == "Late join".len()
        }));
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
        ui.wait_for_node("thread-view-card-live-surface").await;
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
        assert!(!ui.has("right-panel"));
        ui.wait_for("the inline view content", |tree| {
            has_text(tree, "Streamed evidence")
        })
        .await;

        ui.press("thread-panel-toggle");
        ui.press("panel-view-switcher");
        ui.press("panel-view-switcher-option-terminals");
        ui.press("panel-terminals-fixture");
        live.publish(LiveEvent::TerminalChunk {
            terminal: "fixture".into(),
            offset: 11,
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
            offset: 14,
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
