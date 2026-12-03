//! Product interactions through Octara Inspect and the resident daemon socket.

mod appearance;
mod browser;
mod composer;
mod composer_sessions;
mod navigation;
mod previews;
mod reconnect;
mod replay;
mod security;
mod settings_automation;
mod transcript;
mod visual_capture;
mod workspaces;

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
    BackPhase, EditorCommand, EditorEvent, HostReply, Input, InteractionEvent, TextEdit,
    model::{
        diagnostics::codes,
        input::{WheelPhase, WheelStage},
    },
    prelude::{
        A11yAction, ColorScheme, Key, KeyEvent, Modifiers, Role, Size, SystemPreferences, Vec2,
        WindowId, point,
    },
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
use octoii_client::{
    NewThread, ReadProfile, RuntimeHandle, ipc::SOCKET_NAME, reactive::Source, workspace::DiffScope,
};
use octoii_core::{
    agent::{MessagePart, ThreadEvent},
    llm::{
        Body, Credential, CredentialStore, Credentials, InputContent, MockTransport, Transport,
        TransportError,
    },
    permissions::Mode,
    schema::{encode, event_key},
    stream::LiveEvent,
    view::ViewEvidence,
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

#[derive(Default)]
struct FixturePlatform {
    native_browser: bool,
    saved_theme: Mutex<Option<octoii_ui::theme::ThemeSettings>>,
    modifiers: Option<tokio::sync::watch::Sender<bool>>,
    notification_profile: Option<Arc<str>>,
}

impl octoii_ui::PlatformBridge for FixturePlatform {
    fn bind_window(&self, b: &mut octara::prelude::BuildCx<'_>, app: octoii_ui::App) {
        if let Some(profile) = &self.notification_profile {
            crate::macos::desktop_services::bind(b, app, profile.clone());
        }
    }

    fn notify_thread(
        &self,
        w: &mut octara::prelude::WriteCx<'_>,
        notification: octoii_ui::ThreadNotification,
    ) {
        if let Some(profile) = &self.notification_profile {
            crate::macos::desktop_services::post(w, profile, notification);
        }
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

fn fixture_app(
    runtime: RuntimeHandle,
    platform: Arc<dyn octoii_ui::PlatformBridge>,
    notifications: octara_modules::notifications::MockNotifications,
) -> octara::AppDefinition {
    crate::macos::gpu_passes::register();
    octoii_ui::app(runtime, platform)
        .with_module(octara_modules::biometrics::mock())
        .with_module(octara_modules::desktop_shell::mock())
        .with_module(octara_modules::haptics::mock())
        .with_module(octara_modules::network::mock())
        .with_module(notifications)
        .with_module(octara_modules::picker::mock())
        .with_module(octara_modules::webview::mock())
}

struct Ui {
    driver: Box<HeadlessDriver>,
    window: WindowId,
    carets: octoii_ui::EditorSelections,
}

impl Ui {
    fn new(driver: HeadlessDriver, window: WindowId) -> Self {
        Self {
            driver: Box::new(driver),
            window,
            carets: octoii_ui::EditorSelections::default(),
        }
    }

    fn runtime_window(&self) -> &octara::runtime::WindowRuntime {
        self.driver.app().runtime().window(self.window).unwrap()
    }

    fn launch(runtime: RuntimeHandle, size: Size) -> Self {
        Self::launch_on(runtime, size, Arc::new(FixturePlatform::default()))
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
        Self::launch_with_notifications(
            runtime,
            size,
            platform,
            octara_modules::notifications::mock(),
        )
    }

    fn launch_with_notifications(
        runtime: RuntimeHandle,
        size: Size,
        platform: Arc<dyn octoii_ui::PlatformBridge>,
        notifications: octara_modules::notifications::MockNotifications,
    ) -> Self {
        let context = octara_render_metal::GpuContext::system_default_frame()
            .expect("open direct Metal context");
        let capture = std::rc::Rc::new(std::cell::RefCell::new(
            octara_render_metal::MetalFrameSession::new(context)
                .expect("create offscreen Metal capture session"),
        ));
        let mut driver = HeadlessDriver::default().with_capture(
            octara_inspect::driver::PaintedCapture::new(move |frame, assets| {
                capture
                    .borrow_mut()
                    .capture(frame, assets)
                    .map_err(|error| error.to_string())
            }),
        );
        let app = fixture_app(runtime, platform, notifications);
        let windows = app
            .launch_with_window_options(driver.app_mut(), None, |options| {
                options.viewport.size = size;
            })
            .unwrap();
        driver.sync_native_views().unwrap();
        let [window] = windows.as_slice() else {
            panic!("expected one Octoii window")
        };
        let mut ui = Self::new(driver, *window);
        assert_eq!(ui.snapshot().viewport.size, size);
        ui
    }

    fn audit(&mut self, scene: &str) {
        let findings = self.execute(AgentCommand::Audit).findings.unwrap();
        let tree = self.runtime_window().tree();
        let mut failures = Vec::new();
        let mut clipped = Vec::new();
        let mut blocked_by_modal = 0;
        let mut covered = 0;
        let visible = |name| tree.test_ids(name).iter().any(|&node| tree.is_shown(node));
        let draft_covered = visible("ask-dock") || visible("new-thread-page");
        let workspace_covered = visible("right-panel") && !visible("conversation");
        let sidebar_covered = !visible("sidebar-shell");
        let panel_covered = !visible("right-panel");
        let inspector_covered = !visible("thread-details-float");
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
            // The workbench retains inactive regions to preserve their local state.
            if finding.code == codes::DEAD_FOCUS_TARGET.id
                && !tree.is_shown(id)
                && !tree.is_focusable(id)
                && tree.focus() != Some(id)
                && std::iter::successors(Some(id), |&node| tree.physical_parent(node))
                    .filter_map(|node| tree.provenance(node)?.test_id.as_deref())
                    .any(|name| {
                        (draft_covered && name == "thread-dock")
                            || (workspace_covered && name == "conversation")
                            || (sidebar_covered && name == "sidebar-shell")
                            || (panel_covered && name == "right-panel")
                            || (inspector_covered && name == "thread-details-float")
                    })
            {
                covered += 1;
                continue;
            }
            let ancestry = std::iter::successors(Some(id), |&node| tree.physical_parent(node))
                .filter_map(|node| tree.provenance(node)?.test_id.as_deref())
                .collect::<Vec<_>>();
            let label = tree
                .semantics(id)
                .and_then(|semantics| semantics.label.as_deref());
            failures.push((source, label, ancestry, finding));
        }
        println!(
            "Octara audit {scene}: {} clipped, {blocked_by_modal} outside modal, {covered} covered",
            clipped.len()
        );
        if !clipped.is_empty() {
            println!("{clipped:?}");
        }
        assert!(failures.is_empty(), "Octara audit {scene}: {failures:#?}");
    }

    fn snapshot(&mut self) -> TreeSnapshot {
        self.driver.app_mut().runtime_mut().settle().unwrap();
        self.sync_carets();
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
        self.carets
            .before_input(self.driver.app(), self.window, &input);
        self.driver.dispatch(self.window, input).unwrap();
        self.sync_carets();
    }

    fn act(&mut self, target: TargetRef, action: AgentAction) {
        let receipt = self.execute(AgentCommand::Act { target, action });
        assert_eq!(receipt.handled, Some(true), "{receipt:?}");
        self.sync_carets();
    }

    fn sync_carets(&mut self) {
        self.carets
            .sync(self.driver.app_mut(), self.window)
            .unwrap();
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
        for (stage, dy) in [(WheelStage::Start, vertical), (WheelStage::End, 0.0)] {
            self.dispatch(Input::Interaction(InteractionEvent::Wheel {
                pos: point(550.0, 200.0),
                delta: Vec2::new(0.0, dy),
                phase: WheelPhase::Direct(stage),
                mods: Modifiers::empty(),
            }));
        }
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
            .text_style(node.target.node().unwrap())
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
        let mut pos = point(rect.w / 2.0, rect.h / 2.0);
        let mut current = Some(target);
        while let Some(node) = current {
            let parent = node
                .parent
                .and_then(|parent| snapshot.nodes.iter().find(|node| node.target == parent));
            if let Some(geometry) = node.geometry {
                pos.x += geometry.rect.x;
                pos.y += geometry.rect.y;
            }
            if let Some(origin) = node.slot_origin {
                // A virtual slot starts at its scrollport's inner border.
                pos.x += origin.0.x;
                pos.y += origin.0.y;
                if let Some(geometry) = parent.and_then(|parent| parent.geometry) {
                    pos.x += geometry.border.left;
                    pos.y += geometry.border.top;
                }
            }
            if node.target != target.target
                && let Some(offset) = node.scroll_offset
            {
                pos.x -= offset.x;
                pos.y -= offset.y;
            }
            current = parent;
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
    let daemon = Daemon::new(LocalProfile::init(&profile).await.unwrap(), None)
        .with_models(models)
        .with_mock_approval_presence();
    let (stop, stopping) = oneshot::channel();
    // Keep the daemon and headless UI futures off each other's debug stack frames.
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
    let test = Box::pin(test(profile.clone()));
    let clients = async {
        test.await;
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
