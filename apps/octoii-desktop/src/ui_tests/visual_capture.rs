use octoii_core::{llm::ReasoningEffort, view::CardRef};
use octoii_ui::theme::ThemeVariant;

use super::*;

impl Ui {
    fn launch_with_theme(runtime: RuntimeHandle, size: Size, variant: ThemeVariant) -> Self {
        let mut ui = Self::launch(runtime, size);
        let scheme = match variant {
            ThemeVariant::Light => ColorScheme::Light,
            ThemeVariant::Dark => ColorScheme::Dark,
        };
        ui.set_system_scheme(scheme);
        ui
    }

    fn capture_png(&mut self, path: &Path) {
        let ready = self.driver.app().runtime().now() + Duration::from_millis(300);
        self.driver.advance_to(ready).unwrap();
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

#[tokio::test]
#[ignore = "capture fixtures with RUST_MIN_STACK=16777216 and OCTOII_CAPTURE_DIR set"]
async fn capture_v2_screens() {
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
        "return await tools.fs.write({});",
        json!({"path":"ipc.rs","content":after})
    );
    let view = || {
        tool_call(
            "execute",
            "capture-view",
            json!({"code":"return await tools.view.open({title:'IPC review',content:{kind:'diff',old:'HEAD',path:'ipc.rs'}});"}),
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
                    "code":"return await tools.shell.terminal({action:'close', id:'cargo-test'})"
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
        ui.wait_for_node("approval-open-security").await;
        assert!(has_text(&ui.snapshot(), "Waiting for you"));
        ui.press("approval-open-security");
        assert!(ui.has("ask-dock"));
        ui.capture_png(&out_dir.join("03-v2-ask-dock-dark.png"));
        ui.press("security-close");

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
