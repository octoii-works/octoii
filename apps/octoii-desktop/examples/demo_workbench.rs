//! Launches a real interactive macOS Metal Octoii Desktop window pre-populated
//! with realistic workspaces, threads, rich Markdown/Code/Math/Diff turns, and
//! a live `Needs You` approval thread in an isolated temporary profile.

#[cfg(target_os = "macos")]
fn main() {
    macos::run().expect("run demo workbench");
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("demo_workbench requires macOS");
}

#[cfg(target_os = "macos")]
mod macos {
    use std::{
        collections::VecDeque,
        fs,
        path::{Path, PathBuf},
        process::Command,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use bytes::Bytes;
    use futures_util::future::BoxFuture;
    use octara_secure_store::{MacOsKeychain, module_with_macos_keychain};
    use octoii_ai::{
        drivers,
        models::{Host, Models, Provider},
    };
    use octoii_client::{NewThread, RuntimeHandle};
    use octoii_core::{
        agent::{MessagePart, UserMessage},
        catalog::{ThreadStatus, WorkspaceColor, WorkspaceMarker},
        llm::{
            Body, Credential, CredentialStore, Credentials, InputContent, ReasoningEffort,
            Transport, TransportError,
        },
        permissions::Mode,
        view::CardRef,
    };
    use octoii_daemon::{Daemon, LocalProfile, TunnelServeConfig};
    use serde_json::{Value, json};
    use tokio::sync::oneshot;

    struct DemoPlatform;

    impl octoii_ui::PlatformBridge for DemoPlatform {}

    struct DemoTransport(Mutex<VecDeque<Vec<Bytes>>>);

    impl Transport for DemoTransport {
        fn send(
            &self,
            request: http::Request<Bytes>,
        ) -> BoxFuture<'static, Result<http::Response<Body>, TransportError>> {
            const MARK: &str = "CAPTURE_VIEW_ID";
            let mut frames = self.0.lock().unwrap().pop_front().unwrap_or_else(|| {
                capture_response(vec![assistant_item("Ready for your next instruction.")])
            });
            for frame in &mut frames {
                if let Ok(text) = std::str::from_utf8(frame)
                    && text.contains(MARK)
                    && let Ok(body) = serde_json::from_slice::<Value>(request.body())
                    && let Some(id) = returned_view_id(&body)
                {
                    *frame = text.replace(MARK, &id).into();
                }
            }
            let stream: Body = Box::pin(futures_util::stream::iter(frames.into_iter().map(Ok)));
            let response = http::Response::builder()
                .status(200)
                .header("content-type", "text/event-stream")
                .body(stream)
                .expect("valid mock response");
            Box::pin(async move { Ok(response) })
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
                    .and_then(|v| returned_view_id(&v))
            }
            _ => None,
        }
    }

    fn sse(events: impl IntoIterator<Item = Value>) -> Bytes {
        let mut out = String::new();
        for event in events {
            out.push_str("data: ");
            out.push_str(&event.to_string());
            out.push_str("\n\n");
        }
        out.into()
    }

    fn tool_call(name: &str, call_id: &str, arguments: Value) -> Value {
        json!({
            "type": "function_call",
            "id": format!("fc_{call_id}"),
            "call_id": call_id,
            "name": name,
            "arguments": arguments.to_string()
        })
    }

    fn assistant_item(text: &str) -> Value {
        json!({
            "type": "message",
            "id": "msg_reply",
            "role": "assistant",
            "status": "completed",
            "content": [{ "type": "output_text", "text": text }]
        })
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
            "response": {
                "id": "reply",
                "status": "completed",
                "output": items,
                "usage": {"input_tokens": 48200, "output_tokens": 3800}
            }
        })]))]
    }

    fn user_msg(text: &str, sender_device: siphon_store::DeviceId) -> UserMessage {
        UserMessage {
            parts: vec![MessagePart::Content(InputContent::text(text))],
            active_view: None,
            sender_device,
        }
    }

    fn init_git_workspace(dir: &Path, file: &str, before: &str, after: &str) {
        fs::create_dir_all(dir).expect("create workspace");
        let run = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(dir)
                .env("GIT_AUTHOR_NAME", "Octoii")
                .env("GIT_AUTHOR_EMAIL", "dev@octoii.local")
                .env("GIT_COMMITTER_NAME", "Octoii")
                .env("GIT_COMMITTER_EMAIL", "dev@octoii.local")
                .status()
                .expect("run git");
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init", "-q"]);
        fs::write(dir.join(file), before).expect("write initial file");
        run(&["add", file]);
        run(&["commit", "-q", "-m", "Initial commit"]);
        fs::write(dir.join(file), after).expect("write modified file");
    }

    pub fn run() -> Result<(), Box<dyn std::error::Error>> {
        let root = tempfile::Builder::new()
            .prefix("octoii-demo-")
            .tempdir_in("/tmp")?;
        let profile = root.path().join("profile");
        let octoii_ws = root.path().join("octoii");
        let infra_ws = root.path().join("infra-deploy");
        let samples_ws = root.path().join("samples");

        let before = "use tokio::net::UnixStream;\n\nasync fn connect(path: &Path) -> Result<UnixStream> {\n    Ok(UnixStream::connect(path).await?)\n}\n";
        let after = "use tokio::net::UnixStream;\n\nasync fn connect(path: &Path) -> Result<UnixStream> {\n    let socket = UnixStream::connect(path).await?;\n    verify_peer_uid(&socket)?;\n    Ok(socket)\n}\n";
        init_git_workspace(&octoii_ws, "ipc.rs", before, after);
        fs::create_dir_all(&infra_ws)?;
        fs::create_dir_all(&samples_ws)?;

        let reply_md = concat!(
            "## Resident Daemon Convergence\n\n",
            "Done. `RuntimeHandle::connect_or_spawn_daemon` now connects to `<data_dir>/daemon.sock` ",
            "with UID peer verification and falls back to spawning a detached `octoii-daemon` when the socket is absent or stale.\n\n",
            "### Key Guarantees\n\n",
            "- **Direct local reads:** Catalog, thread events, views, and artifacts stream directly through lock-free `TokioPackReader` into the O(1) `ReactiveStore`.\n",
            "- **Detached lifecycle:** Closing the desktop window frees 100% of GPU/AppKit resources while active turns and `octoii-tunnel` peers stay alive.\n\n",
            "| Layer | Transport | Latency | Persistence |\n",
            "| --- | --- | ---: | --- |\n",
            "| Desktop UI | `TokioPackReader` | `0.2 ms` | Siphon pack |\n",
            "| Peer Sync | `siphon/sync/v1` | `14 ms` | E2EE roster |\n",
            "| Remote Exec | `octoii/exec/v1` | `18 ms` | Signed receipt |\n\n",
            "---\n\n",
            "$$\\Delta_{\\text{watermark}} = \\max(t_{\\text{local}}, t_{\\text{peer}}) - t_{\\text{ack}}$$\n\n",
            "> Keep Siphon directly on the native hot path — never interpose an HTTP bridge between the desktop/mobile client and the resident writer.\n\n",
            "- [x] Verify UID peer credentials on UDS accept\n",
            "- [x] Stream live deltas directly into `ReactiveStore`\n",
            "- [ ] Benchmark 10k-event transcript cold open\n\n",
            ":::callout{tone=\"info\" title=\"Zero-copy native hot path\"}\n",
            "Local desktop and mobile reads bypass JSON-RPC entirely and map Siphon frames straight into Octara's virtualized viewport.\n",
            ":::\n\n",
            ":::details{summary=\"Inspect LaunchAgent recovery checklist\"}\n",
            "1. Probe `<data_dir>/daemon.sock` with a 200ms connect timeout.\n",
            "2. Verify peer UID matches the current user.\n",
            "3. Spawn detached `octoii daemon` if stale or absent.\n",
            ":::\n\n",
            ":::artifact{title=\"IPC Protocol Spec\" subtitle=\"4.2 KB · Markdown\"}\n",
            "Canonical frame layout for `daemon.sock` and `octoii/exec/v1`.\n",
            ":::\n\n",
            "```rust\nlet handle = RuntimeHandle::connect_or_spawn_daemon(&data_dir, &daemon_bin).await?;\nlet snapshot = handle.reactive().subscribe().borrow().clone();\n```\n\n",
            "The daemon keeps active turns alive after the desktop window closes."
        );
        let write_code = format!(
            "return await tools.fs.write({});",
            json!({"path": "ipc.rs", "content": after})
        );
        let view_call = tool_call(
            "execute",
            "demo-view",
            json!({"code": "return await tools.view.open({title:'IPC review',content:{kind:'diff',old:'HEAD',path:'ipc.rs'}});"}),
        );
        let inline_view = CardRef::InlineView("CAPTURE_VIEW_ID".into()).markdown_link("IPC review");
        let view_card = CardRef::BlockView("CAPTURE_VIEW_ID".into());
        let linked_reply = format!("{reply_md}\n\n{inline_view} and $E=mc^2$.\n\n{view_card}");

        let transport = Arc::new(DemoTransport(Mutex::new(VecDeque::from([
            // 1. main_id: 5-turn long conversation so scrolling, spacing, and virtualized transcript can be felt live
            capture_response(vec![
                tool_call("execute", "write-1", json!({"code": write_code})),
                view_call,
            ]),
            capture_response(vec![assistant_item(&linked_reply)]),
            capture_response(vec![assistant_item(concat!(
                "### Turn 2 — Watermark & Backpressure Analysis\n\n",
                "Under bursty token streams (120+ deltas/sec), the `ReactiveStore` coalesces incoming text frames on the frame boundary while keeping mounted markdown blocks stable.\n\n",
                "```rust\npub fn pace_live_delta(pending: &mut String, budget: usize) -> String {\n    let split = pending.floor_char_boundary(budget.min(pending.len()));\n    pending.drain(..split).collect()\n}\n```\n\n",
                "- **Zero layout thrash:** Historical blocks stay unmounted outside the virtualized overscan window.\n",
                "- **Exact UTF-8 boundaries:** `floor_char_boundary` guarantees CJK and emoji never split mid-codepoint.\n",
                "- **Reduced motion:** Automatically bypasses pacing and commits full deltas immediately."
            ))]),
            capture_response(vec![assistant_item(concat!(
                "### Turn 3 — Multi-Host Exec Contract (`octoii/exec/v1`)\n\n",
                "When a workspace lives on a remote peer such as `vps-sg-01`, the desktop client never opens an ad-hoc shell. Instead, the kernel signs the exact command intent and routes it over the dedicated `octoii/exec/v1` lane:\n\n",
                "| Check | Owner | Failure Behavior |\n",
                "| --- | --- | --- |\n",
                "| E2EE Roster Admission | `octoii-tunnel` | Drop handshake |\n",
                "| Workspace Registration | Exec Host | Reject `ScopeDenied` |\n",
                "| Live Lease Verification | Siphon | Reject `LeaseExpired` |\n",
                "| Exact Signed Command | Exec Host | Reject `SignatureMismatch` |\n\n",
                "> Every protected execution emits a durable receipt back into the thread scope so mobile and desktop devices converge on the exact same timeline."
            ))]),
            capture_response(vec![assistant_item(concat!(
                "### Turn 4 — Crash Recovery & Reconnect Semantics\n\n",
                "If the desktop window closes or the Mac sleeps mid-turn:\n\n",
                "1. The resident `octoii-daemon` keeps the provider stream and tool sandbox alive.\n",
                "2. Siphon appends each committed event to the local pack with monotonic HLC watermarks.\n",
                "3. Reopening the desktop attaches `TokioPackReader` at the last verified watermark and seamlessly resumes the live tail without duplicating blocks.\n\n",
                "$$T_{\\text{reconnect}} = T_{\\text{uds}} + T_{\\text{pack\\_seek}} \\approx 1.4\\,\\text{ms}$$"
            ))]),
            capture_response(vec![assistant_item(concat!(
                "### Turn 5 — Verification Summary\n\n",
                "All four invariants are verified in both headless `SimCluster` DST and native macOS Metal captures:\n\n",
                "- [x] `python3 tools/check_layers.py` passes cleanly\n",
                "- [x] `cargo clippy --workspace --all-targets -- -D warnings` is 0-warning green\n",
                "- [x] 115/115 UI & Desktop tests pass, including pixel-identical `workbench.octara-repro` replay\n",
                "- [x] Real macOS `UnderWindowBackground` vibrancy shines through the transparent Sidebar\n\n",
                ":::callout{tone=\"tip\" title=\"Zero-copy native hot path\"}\n",
                "Local desktop and mobile reads bypass JSON-RPC entirely and stream Siphon frames straight into Octara's virtualized viewport.\n",
                ":::\n\n",
                ":::details{summary=\"Inspect LaunchAgent recovery checklist\"}\n",
                "1. Probe `<data_dir>/daemon.sock` with a 200ms connect timeout.\n",
                "2. Verify peer UID matches the current user.\n",
                "3. Spawn detached `octoii daemon` if stale or absent.\n",
                ":::\n\n",
                ":::artifact{title=\"IPC Protocol Spec\" subtitle=\"4.2 KB · Markdown\"}\n",
                "Canonical frame layout for `daemon.sock` and `octoii/exec/v1`.\n",
                ":::\n\n",
                "Ready whenever you want to ship this batch to `ui`."
            ))]),
            // 2. sync_id: tunnel peer sync discussion
            capture_response(vec![assistant_item(concat!(
                "## Peer Sync Lane Separation\n\n",
                "Control frames stay on `siphon/sync/v1` while bulk checkpoints use credit-bound `siphon/sync-bulk/v1`.\n\n",
                "```rust\nlet lane = tunnel.open_lane(\"siphon/sync/v1\", peer_id).await?;\n```\n\n",
                "- [x] Enforce E2EE roster admission before opening lanes\n",
                "- [x] Bound inflight bulk frames by receiver credits"
            ))]),
            // 3. infra_id: edge TLS rotation runbook
            capture_response(vec![assistant_item(concat!(
                "## Edge TLS Certificate Rotation\n\n",
                ":::callout{tone=\"warning\" title=\"Staging first\"}\n",
                "Rotate `vps-sg-01` staging edge before rolling production certificates.\n",
                ":::\n\n",
                "```sh\noctoii exec --host vps-sg-01 -- certbot renew --deploy-hook 'systemctl reload caddy'\n```\n\n",
                "- [x] Verify OCSP stapling after reload\n",
                "- [ ] Confirm `home-linux` backup tunnel reconnects"
            ))]),
            // 4. samples_id: compact diff gutter notes
            capture_response(vec![assistant_item(concat!(
                "## Compact Diff Gutter Calibration\n\n",
                "Tightened the line-number gutter from `28px` to `20px` and anchored the `2px` semantic bar flush on the left edge, reclaiming ~37px of horizontal code budget.\n\n",
                "| Theme | Added Fill | Removed Fill |\n",
                "| --- | ---: | ---: |\n",
                "| Dark (Linear) | `0.015` | `0.015` |\n",
                "| Light (Linear) | `0.145` | `0.125` |"
            ))]),
            // 5. personal_id: Q3 architecture notes
            capture_response(vec![assistant_item(concat!(
                "## Q3 Architecture Priorities\n\n",
                "1. Keep Siphon directly on the native hot path with zero HTTP bridge.\n",
                "2. Isolate multi-host workspace execution behind `octoii/exec/v1`.\n",
                "3. Keep paired iOS/iPadOS devices in the E2EE roster with biometric signing.\n\n",
                "> Simplicity wins: own every concept once and delete obsolete paths in the same migration."
            ))]),
            // 6. ask_id: live Needs You approval
            capture_response(vec![
                assistant_item(
                    "Ready to migrate the LaunchAgent plist. Requesting approval to close the active `cargo-test` terminal before reloading.",
                ),
                tool_call(
                    "execute",
                    "approval-1",
                    json!({"code": "return await tools.shell.terminal({action:'close', id:'cargo-test'})"}),
                ),
            ]),
        ]))));

        let catalogue = octoii_ai::catalogue::bundled();
        let model_id = catalogue
            .iter()
            .find(|model| {
                model.provider == "openai"
                    && model
                        .context_length
                        .is_some_and(|length| length > 32 * 1024)
            })
            .expect("bundled openai model")
            .reference();
        let credentials = Arc::new(CredentialStore::default());
        credentials
            .keep(
                "openai",
                &Credential::ApiKey {
                    api_key: "demo".into(),
                },
            )
            .expect("keep demo credential");
        let models = Arc::new(Models::new(
            Host {
                credentials,
                transport,
                new_id: Arc::new(|| "demo".into()),
                clock: Arc::new(|| 1000),
            },
            vec![Provider::of(Arc::new(drivers::OPENAI))],
            catalogue,
        ));

        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let daemon_profile = profile.clone();
        std::thread::spawn(move || {
            let daemon_rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("daemon runtime");
            daemon_rt.block_on(async move {
                let daemon = Daemon::new(LocalProfile::init(&daemon_profile).await.unwrap(), None)
                    .with_models(models)
                    .with_mock_approval_presence();
                let _ = daemon
                    .run_until(
                        TunnelServeConfig {
                            relays: vec![],
                            stun: vec![],
                        },
                        None,
                        async {
                            let _ = stop_rx.await;
                        },
                    )
                    .await;
            });
        });

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;

        let (runtime, _main_id) = rt.block_on(async {
            // Wait briefly for daemon.sock to bind.
            let runtime = loop {
                match RuntimeHandle::connect_daemon(&profile).await {
                    Ok(handle) => break handle,
                    Err(_) => tokio::time::sleep(Duration::from_millis(25)).await,
                }
            };

            let ws_octoii = runtime.register_workspace(octoii_ws.clone()).await.unwrap();
            let ws_infra = runtime.register_workspace(infra_ws.clone()).await.unwrap();
            let ws_samples = runtime
                .register_workspace(samples_ws.clone())
                .await
                .unwrap();

            runtime
                .set_workspace_marker(
                    &ws_octoii.id,
                    WorkspaceMarker::new("🐙", Some(WorkspaceColor::Teal)).unwrap(),
                )
                .await
                .unwrap();
            runtime
                .set_workspace_marker(
                    &ws_infra.id,
                    WorkspaceMarker::new("", Some(WorkspaceColor::Teal)).unwrap(),
                )
                .await
                .unwrap();
            runtime
                .set_workspace_marker(&ws_samples.id, WorkspaceMarker::new("🧪", None).unwrap())
                .await
                .unwrap();
            runtime
                .set_model_defaults(model_id.clone(), Some(ReasoningEffort::High))
                .await
                .unwrap();

            let create = |title: &str, ws: Option<PathBuf>| {
                let runtime = runtime.clone();
                let model = model_id.clone();
                let title = title.to_owned();
                async move {
                    let t = runtime
                        .create_thread(NewThread {
                            title,
                            model,
                            workspace: ws,
                            mode: Mode::Default,
                        })
                        .await
                        .unwrap();
                    runtime.open_thread(&t.id).await.unwrap();
                    t.id
                }
            };

            let personal_id = create("Q3 architecture notes", None).await;
            let samples_id = create("Explore compact diff gutter", Some(samples_ws.clone())).await;
            let infra_id = create("Rotate edge TLS certificates", Some(infra_ws.clone())).await;
            let sync_id = create("Wire octoii-tunnel peer sync", Some(octoii_ws.clone())).await;
            let ask_id = create("Approve LaunchAgent migration", Some(octoii_ws.clone())).await;
            let main_id = create(
                "Resident daemon UDS + TokioPackReader",
                Some(octoii_ws.clone()),
            )
            .await;

            let device_id = runtime.device_id();
            // 1. Main showcase thread: 5-turn long conversation so scrolling & action spacing feel real.
            for prompt in [
                "Implement auto-spawn for the resident daemon and open an IPC diff review.",
                "How does ReactiveStore handle bursty 120Hz token streams without layout thrash?",
                "Walk me through the multi-host octoii/exec/v1 authorization checks.",
                "What happens if the desktop window closes or the Mac sleeps mid-turn?",
                "Give me the final verification checklist before we merge to ui.",
            ] {
                runtime
                    .submit(&main_id, user_msg(prompt, device_id))
                    .await
                    .unwrap();
            }

            // 2. Peer sync thread.
            runtime
                .submit(
                    &sync_id,
                    user_msg("Summarize the v4 peer sync lane separation.", device_id),
                )
                .await
                .unwrap();

            // 3. Infra deploy thread.
            runtime
                .submit(
                    &infra_id,
                    user_msg(
                        "Prepare the edge TLS rotation checklist for vps-sg-01.",
                        device_id,
                    ),
                )
                .await
                .unwrap();

            // 4. Samples thread.
            runtime
                .submit(
                    &samples_id,
                    user_msg(
                        "Document the compact diff gutter linear-light calibration.",
                        device_id,
                    ),
                )
                .await
                .unwrap();

            // 5. Personal notes thread.
            runtime
                .submit(
                    &personal_id,
                    user_msg("Summarize our Q3 architecture priorities.", device_id),
                )
                .await
                .unwrap();

            // 6. Trigger a live Needs You approval on ask_id (runs in background while waiting on approval).
            let ask_rt = runtime.clone();
            let ask_thread_id = ask_id.clone();
            tokio::spawn(async move {
                let _ = ask_rt
                    .submit(
                        &ask_thread_id,
                        user_msg(
                            "Migrate LaunchAgent and close the cargo-test terminal.",
                            device_id,
                        ),
                    )
                    .await;
            });
            wait_for_status(&runtime, &ask_id, ThreadStatus::WaitingApproval).await;

            (runtime, main_id)
        });

        let application = octoii_ui::app(runtime.clone(), Arc::new(DemoPlatform))
            .with_module(octara_biometrics::module())
            .with_module(octara_desktop_shell::module())
            .with_module(octara_haptics::module())
            .with_module(octara_network::module())
            .with_module(octara_notifications::module())
            .with_module(octara_picker::module())
            .with_module(module_with_macos_keychain(MacOsKeychain::default()))
            .with_module(octara_webview::module());

        let result = octara_host_native::run_app(application);
        let _ = stop_tx.send(());
        let _ = rt.block_on(runtime.shutdown());
        result?;
        Ok(())
    }

    async fn wait_for_status(runtime: &RuntimeHandle, thread_id: &str, target: ThreadStatus) {
        let mut sub = runtime.reactive().subscribe();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            if sub
                .borrow()
                .catalog
                .threads
                .get(thread_id)
                .is_some_and(|t| t.status == target)
            {
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                return;
            }
            let _ = tokio::time::timeout(Duration::from_millis(200), sub.changed()).await;
        }
    }
}
