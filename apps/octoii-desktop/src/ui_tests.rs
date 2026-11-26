//! Product interactions through Octara Inspect and the resident daemon socket.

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
    BackPhase, EditorEvent, HostReply, Input, InteractionEvent, TextEdit,
    prelude::{A11yAction, Key, KeyEvent, Modifiers, Size, WindowId, WindowViewport, point},
};
use octara_inspect::{
    AgentAction, AgentCommand, AgentReceipt, AgentRequest, TargetRef,
    driver::HeadlessDriver,
    protocol::{NodeSnapshot, TreeSnapshot},
};
use octoii_ai::{
    drivers,
    models::{Host, Models, Provider},
};
use octoii_core::{
    agent::{ApprovalDecision, MessagePart, ThreadEvent},
    llm::{
        Body, Credential, CredentialStore, Credentials, MockTransport, Transport, TransportError,
    },
    permissions::Mode,
    view::{ViewAnchor, ViewEvidence, ViewKind, ViewRef},
};
use octoii_daemon::{Daemon, LocalProfile, TunnelServeConfig};
use octoii_runtime::{
    NewThread, NodeConfig, ReadProfile, RuntimeHandle, ipc::SOCKET_NAME, workspace::DiffScope,
};
use serde_json::{Value, json};
use tokio::{
    sync::oneshot,
    time::{Instant, sleep, timeout},
};

const SCREEN_WIDE: Size = Size::new(1280.0, 800.0);
const SCREEN_COMPACT: Size = Size::new(390.0, 844.0);
const UPDATE_TIMEOUT: Duration = Duration::from_secs(5);
const STREAMED: &str = "The daemon finished the resident turn.";

#[tokio::test]
async fn desktop_selects_threads_and_manages_panel_tabs() {
    let (models, model) = fixture_models(Arc::new(MockTransport::default()));
    with_daemon(models, move |profile| async move {
        let runtime = connect(&profile).await;
        let planner = create_thread(&runtime, &model, "Release planner", None).await;
        let notes = create_thread(&runtime, &model, "Architecture notes", None).await;
        let mut ui = Ui::launch(runtime.clone(), SCREEN_WIDE);

        ui.press(&sidebar_id(&planner));
        ui.wait_for_title("Release planner").await;
        ui.press(&sidebar_id(&notes));
        ui.wait_for_title("Architecture notes").await;
        ui.key(Key::Char('k'), Modifiers::META);
        ui.node("command-palette-search");
        ui.text("Release planner");
        ui.key(Key::Enter, Modifiers::empty());
        ui.wait_for_title("Release planner").await;
        assert!(!ui.has("command-palette"));

        ui.press("thread-details");
        assert!(ui.has("thread-details-float"));
        assert!(!ui.has("thread-details-popover"));
        ui.press("thread-details-close");
        assert!(!ui.has("thread-details-float"));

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

        let split_width = ui.width("right-panel");
        assert!(ui.has("conversation"));
        ui.press("panel-fill");
        assert!(!ui.has("conversation"));
        assert!(ui.width("right-panel") > split_width);
        ui.press("panel-fill");
        assert!(ui.has("conversation"));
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
        ui.wait_for_title("Resident turn").await;
        ui.wait_for_model(&model).await;
        assert!(!ui.has("sidebar-needs-you"));
        ui.send("Ask a question");
        ui.wait_for_node("ask-dock").await;
        assert!(!ui.has("composer"));
        assert!(has_text(&ui.snapshot(), "Continue this turn?"));
        ui.tap("ask-answer");
        ui.text("Continue.");
        ui.press("ask-allow");
        advance_past_lease().await;
        ui.wait_for("inline answer is resolved", |tree| {
            has_text(tree, "Question answered.") && node(tree, "sidebar-needs-you").is_none()
        })
        .await;
        assert!(!ui.has("ask-dock"));

        ui.send("Request permission");
        advance_past_lease().await;
        ui.wait_for_node("ask-effect-0").await;
        assert!(!ui.has("composer"));
        ui.press("sidebar-needs-you");
        ui.node(&format!("triage-request-{thread}"));
        ui.node("triage-evidence");
        ui.press("triage-allow");
        advance_past_lease().await;
        ui.wait_for_node("triage-empty").await;
        assert!(!ui.has("sidebar-needs-you"));
        ui.press("triage-close");

        ui.wait_for("the first SSE chunk reaches the transcript", |tree| {
            node(tree, "live-text").is_some() && has_text(tree, STREAMED)
        })
        .await;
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

struct FixturePlatform {
    variant: octoii_ui::theme::ThemeVariant,
}

impl Default for FixturePlatform {
    fn default() -> Self {
        Self {
            variant: octoii_ui::theme::ThemeVariant::Light,
        }
    }
}

impl octoii_ui::PlatformBridge for FixturePlatform {
    fn system_theme(&self) -> octoii_ui::theme::ThemeVariant {
        self.variant
    }
}

struct Ui {
    driver: HeadlessDriver,
    window: WindowId,
}

impl Ui {
    fn launch(runtime: RuntimeHandle, size: Size) -> Self {
        Self::launch_with_theme(runtime, size, octoii_ui::theme::ThemeVariant::Light)
    }

    fn launch_with_theme(
        runtime: RuntimeHandle,
        size: Size,
        variant: octoii_ui::theme::ThemeVariant,
    ) -> Self {
        let mut driver = HeadlessDriver::default();
        let windows = driver
            .launch(octoii_ui::app(
                runtime,
                Arc::new(FixturePlatform { variant }),
            ))
            .unwrap();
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
                safe_area: None,
            })));
        }
        assert_eq!(ui.snapshot().viewport.size, size);
        ui
    }

    fn capture_png(&mut self, path: &Path) {
        self.driver.app_mut().runtime_mut().settle().unwrap();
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
        self.act(
            target.target,
            AgentAction::Tap {
                pos,
                modifiers: Modifiers::empty(),
            },
        );
    }

    fn text(&mut self, value: &str) {
        let snapshot = self.snapshot();
        let editor = snapshot.editor.expect("focus must own an editor");
        self.act(
            snapshot.focus.unwrap(),
            AgentAction::Editor {
                event: EditorEvent::ProposeEdit {
                    session: editor.session,
                    expected_rev: editor.document_rev,
                    edit: TextEdit::Insert {
                        text: value.into(),
                        replacement: None,
                    },
                },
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
                    event: EditorEvent::KeyIntercept {
                        session: editor.session,
                        expected_rev: editor.document_rev,
                        key,
                    },
                },
            );
        } else {
            self.act(
                snapshot.focus.unwrap_or(snapshot.target),
                AgentAction::Key { event: key },
            );
        }
    }

    fn send(&mut self, message: &str) {
        let target = self.snapshot().target;
        self.act(
            target,
            AgentAction::MenuCommand {
                name: "octoii.focus".into(),
            },
        );
        self.text(message);
        self.press("composer-send");
    }

    fn back(&mut self) {
        for phase in [BackPhase::Started, BackPhase::Completed] {
            self.dispatch(Input::Interaction(InteractionEvent::BackGesture {
                id: 1,
                phase,
            }));
        }
    }

    async fn wait_for(&mut self, description: &str, mut ready: impl FnMut(&TreeSnapshot) -> bool) {
        let deadline = Instant::now() + UPDATE_TIMEOUT;
        loop {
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
            sleep(Duration::from_millis(10)).await;
        }
    }

    async fn wait_for_node(&mut self, id: &str) {
        self.wait_for(id, |tree| node(tree, id).is_some()).await;
    }

    async fn wait_for_title(&mut self, title: &str) {
        self.wait_for(title, |tree| text_of(tree, "thread-title") == Some(title))
            .await;
    }

    async fn wait_for_model(&mut self, model: &str) {
        let name = model.rsplit('/').next().unwrap();
        self.wait_for(model, |tree| {
            node(tree, "composer").is_some() && has_text(tree, name)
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

async fn advance_past_lease() {
    // Each daemon turn gets its own fenced epoch. Siphon measures expiry on Tokio's clock.
    tokio::time::pause();
    tokio::time::advance(Duration::from_millis(NodeConfig::default().lease.get() + 1)).await;
    tokio::time::resume();
}

async fn connect(profile: &Path) -> RuntimeHandle {
    timeout(UPDATE_TIMEOUT, async {
        loop {
            match RuntimeHandle::connect_daemon(profile).await {
                Ok(runtime) => return runtime,
                Err(octoii_runtime::Error::DaemonUnavailable(_)) => {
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
    let workspace = parent.join("workspace");
    fs::create_dir(&workspace).unwrap();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .current_dir(&workspace)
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
    };
    git(&["init", "--quiet"]);
    let path = workspace.join("notes.txt");
    fs::write(&path, "original notes\n").unwrap();
    git(&["add", "notes.txt"]);
    git(&[
        "-c",
        "user.name=Octoii UI fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "commit",
        "--quiet",
        "--no-gpg-sign",
        "-m",
        "Fixture baseline",
    ]);
    fs::write(path, "updated notes\n").unwrap();
    workspace.canonicalize().unwrap()
}

struct GatedTransport {
    transport: MockTransport,
    gate: Mutex<Option<oneshot::Receiver<()>>>,
}

impl Transport for GatedTransport {
    fn send(
        &self,
        request: http::Request<Bytes>,
    ) -> BoxFuture<'static, Result<http::Response<Body>, TransportError>> {
        let response = self.transport.send(request);
        let gate = if self.transport.responses.lock().unwrap().is_empty() {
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
        "with UID peer verification and falls back to spawning a detached `octoii-daemon`.\n\n",
        "- **Direct local reads**: Catalog, thread events, views, and artifacts stream via `TokioPackReader`.\n",
        "- **Detached lifecycle**: Closing desktop frees 100% of GPU/AppKit resources while turns stay alive.\n\n",
        "```rust\nlet handle = RuntimeHandle::connect_or_spawn_daemon(&data_dir, &daemon_bin).await?;\n```\n\n",
        "All **144 workspace tests** pass with zero warnings."
    );
    let (models, model) = fixture_models(mock([
        assistant_reply(reply_md),
        response(tool_call(
            "execute",
            "execute-1",
            json!({
                "code": "return await tools.terminal({action:'close', id:'fixture-terminal'})"
            }),
        )),
    ]));
    with_daemon(models, move |profile| async move {
        let workspace = git_workspace(profile.parent().unwrap());
        let runtime = connect(&profile).await;

        // 1. Empty / New Thread state (Dark)
        let mut empty_ui = Ui::launch_with_theme(runtime.clone(), SCREEN_WIDE, ThemeVariant::Dark);
        empty_ui.capture_png(&out_dir.join("01-v2-empty-dark.png"));
        empty_ui.close();

        // Populate realistic threads
        let main_thread = create_thread(
            &runtime,
            &model,
            "Resident daemon UDS + TokioPackReader",
            Some(workspace.clone()),
        )
        .await;
        let ask_thread = create_thread(
            &runtime,
            &model,
            "Approve LaunchAgent migration",
            Some(workspace.clone()),
        )
        .await;
        let _other = create_thread(
            &runtime,
            &model,
            "Wire octoii-tunnel 0.0.1 peer sync",
            Some(workspace.clone()),
        )
        .await;

        let mut ui = Ui::launch_with_theme(runtime.clone(), SCREEN_WIDE, ThemeVariant::Dark);
        ui.press(&sidebar_id(&main_thread));
        ui.wait_for_title("Resident daemon UDS + TokioPackReader")
            .await;
        ui.wait_for_model(&model).await;
        ui.send("Implement auto-spawn for the resident daemon over `<data_dir>/daemon.sock`.");
        ui.wait_for("assistant reply rendered", |tree| {
            has_text(tree, "All ")
                || tree.nodes.iter().any(|n| {
                    n.shown
                        && n.text
                            .as_deref()
                            .is_some_and(|t| t.contains("144 workspace tests"))
                })
        })
        .await;
        // Open DetailsFloat
        ui.press("thread-details");
        ui.wait_for_node("thread-details-float").await;
        ui.capture_png(&out_dir.join("02-v2-thread-details-dark.png"));

        // Close details and open RightPanel with Changes + Files tabs
        ui.press("thread-details-close");
        ui.press("thread-changes");
        ui.wait_for_node("panel-changes").await;
        if ui.has("panel-diff-file-notes.txt") {
            ui.press("panel-diff-file-notes.txt");
            let _ = timeout(
                Duration::from_secs(1),
                ui.wait_for_node("panel-diff-line-unified-2"),
            )
            .await;
        }
        ui.press("panel-new-tab");
        ui.press("panel-open-files");
        ui.wait_for_node("panel-files").await;
        ui.press("panel-tab-changes");
        ui.wait_for_node("panel-changes").await;
        ui.capture_png(&out_dir.join("07-v2-right-panel-changes-dark.png"));
        ui.press("panel-hide");

        // Trigger AskDock on ask_thread
        ui.press(&sidebar_id(&ask_thread));
        ui.wait_for_title("Approve LaunchAgent migration").await;
        ui.wait_for_model(&model).await;
        sleep(Duration::from_millis(150)).await;
        ui.send("Run workspace verification & restart resident daemon");
        advance_past_lease().await;
        ui.wait_for_node("ask-dock").await;
        ui.capture_png(&out_dir.join("03-v2-ask-dock-dark.png"));

        // Open Settings
        ui.press("sidebar-settings");
        ui.wait_for_node("appearance-dark").await;
        ui.capture_png(&out_dir.join("04-v2-settings-dark.png"));
        ui.close();

        // Light mode thread + details
        let mut light_ui = Ui::launch_with_theme(runtime.clone(), SCREEN_WIDE, ThemeVariant::Light);
        light_ui.press(&sidebar_id(&main_thread));
        light_ui
            .wait_for_title("Resident daemon UDS + TokioPackReader")
            .await;
        light_ui.press("thread-details");
        light_ui.wait_for_node("thread-details-float").await;
        light_ui.capture_png(&out_dir.join("06-v2-thread-light.png"));
        light_ui.close();

        // Mobile 390x844 Dark
        let mut mobile_ui =
            Ui::launch_with_theme(runtime.clone(), SCREEN_COMPACT, ThemeVariant::Dark);
        mobile_ui.press("show-sidebar");
        mobile_ui.press(&sidebar_id(&main_thread));
        mobile_ui
            .wait_for_title("Resident daemon UDS + TokioPackReader")
            .await;
        mobile_ui.capture_png(&out_dir.join("05-v2-mobile-dark.png"));
        mobile_ui.close();

        runtime.shutdown().await.unwrap();
    })
    .await;
}
