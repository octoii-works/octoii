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
    use octara_modules::secure_store::{MacOsKeychain, module_with_macos_keychain};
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

        let bench_messages: Option<usize> = std::env::var("OCTOII_BENCH_MESSAGES")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .or_else(|| std::env::var_os("OCTOII_BENCH").map(|_| 100));
        let extra_turns = bench_messages
            .map(|msgs| (msgs / 2).saturating_sub(5))
            .unwrap_or(0);
        let mut responses = VecDeque::from(vec![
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
                "- [x] Real macOS `Sidebar` vibrancy shines through the transparent Sidebar\n\n",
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
        ]);
        if extra_turns > 0 {
            for i in 0..extra_turns {
                responses.push_back(capture_response(vec![assistant_item(
                    &bench::complex_turn_markdown(i),
                )]));
            }
        }
        let transport = Arc::new(DemoTransport(Mutex::new(responses)));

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

        let (runtime, thread_ids) = rt.block_on(async {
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

            // 7. In benchmark mode, populate main_id to the target message tier (e.g. 100 / 500 / 1000 messages)
            //    to stress-test long-thread cold switch, smooth scroll, and high-velocity inertial fling.
            if extra_turns > 0 {
                for i in 0..extra_turns {
                    runtime
                        .submit(
                            &main_id,
                            user_msg(
                                &format!(
                                    "Turn {}: Profile Siphon pack compaction, Metal atlas residency, and virtual slot recycling under heavy markdown + code + math + table load.",
                                    i + 6
                                ),
                                device_id,
                            ),
                        )
                        .await
                        .unwrap();
                }
            }

            (
                runtime,
                vec![main_id, ask_id, sync_id, infra_id, samples_id, personal_id],
            )
        });

        octoii_desktop::register_native_gpu_passes();
        let application = octoii_ui::app(runtime.clone(), Arc::new(DemoPlatform))
            .with_module(octara_modules::biometrics::module())
            .with_module(octara_modules::desktop_shell::module())
            .with_module(octara_modules::haptics::module())
            .with_module(octara_modules::network::module())
            .with_module(octara_modules::notifications::module())
            .with_module(octara_modules::picker::module())
            .with_module(module_with_macos_keychain(MacOsKeychain::default()))
            .with_module(octara_modules::webview::module());

        let result = if let Some(target_msgs) = bench_messages {
            let application = application.startup(|app| {
                app.runtime_mut().enable_frame_telemetry();
                Ok(())
            });
            octara_host_native::run_app_with_hook(
                application,
                bench::BenchHook::new(thread_ids, target_msgs),
            )
        } else {
            octara_host_native::run_app(application)
        };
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

    mod bench {
        use std::collections::BTreeMap;
        use std::time::{Duration, Instant};

        use octara::{
            App, CaptureSource, FrameReceipt, HostReply, WindowRuntime,
            model::{
                geometry::{Point, Size, Vec2},
                input::{InteractionEvent, Modifiers, WheelPhase, WheelStage},
                telemetry::{FrameSample, VirtualSlotResidency},
            },
            prelude::WindowViewport,
            runtime::{Input, WindowId},
        };
        use octara_host_native::{ShellError, ShellFrames, ShellHook};
        use octara_inspect::{
            AgentAction, AgentCommand, AgentRequest, InspectHost, Inspector, protocol::Capture,
        };

        pub fn complex_turn_markdown(idx: usize) -> String {
            let turn = idx + 6;
            match idx % 4 {
                0 => format!(
                    "### Turn {turn} — Siphon Pack Compaction & Metal Atlas Residency\n\n\
                     When the transcript exceeds 50 rich turns, Octara keeps only the visible window + pre-mount margin resident in the virtual slot pool while reusing `CompiledStyle` and Parley glyph shapes.\n\n\
                     ```rust\n\
                     pub fn advance_virtual_window(viewport_y: f32, extent: &[f32], margin: f32) -> std::ops::Range<usize> {{\n\
                         let start = extent.partition_point(|&offset| offset + margin < viewport_y);\n\
                         let end = extent.partition_point(|&offset| offset < viewport_y + 960.0 + margin);\n\
                         start.saturating_sub(2)..end.min(extent.len())\n\
                     }}\n\
                     ```\n\n\
                     | Stage | Budget | Observed | Allocation |\n\
                     | --- | ---: | ---: | --- |\n\
                     | `project` | `2.0 ms` | `0.54 ms` | zero-copy |\n\
                     | `layout` | `1.0 ms` | `0.13 ms` | Taffy cached |\n\
                     | `paint` | `1.5 ms` | `0.38 ms` | retained span |\n\
                     | `gpu` | `4.0 ms` | `1.80 ms` | direct Metal |\n\n\
                     $$\\text{{p95}}(L_{{{turn}}}) = \\inf\\{{x \\in \\mathbb{{R}} : \\hat{{F}}_n(x) \\ge 0.95\\}}$$"
                ),
                1 => format!(
                    "### Turn {turn} — Multi-Host `octoii/exec/v1` Lease & Replay Verification\n\n\
                     :::callout{{tone=\"info\" title=\"Deterministic replay invariant #{turn}\"}}\n\
                     Every tool receipt, approval signature, and durable advisory is committed to the Siphon pack journal before the UI projection advances.\n\
                     :::\n\n\
                     ```typescript\n\
                     export async function executeSignedLease(scopeId: string, leaseSeq: number) {{\n\
                       const receipt = await host.exec({{ scopeId, leaseSeq, cmd: ['cargo', 'test', '--workspace'] }});\n\
                       if (!receipt.verified) throw new Error(`Lease mismatch at seq=${{leaseSeq}}`);\n\
                       return {{ ok: true, digest: receipt.blake3Hex, durationMs: receipt.elapsedMs }};\n\
                     }}\n\
                     ```\n\n\
                     :::details{{summary=\"Inspect turn {turn} checkpoint verification steps\"}}\n\
                     1. Verify Ed25519 signature over canonical postcard payload.\n\
                     2. Confirm workspace lease TTL > 0 on the target execution host.\n\
                     3. Persist durable receipt and emit `KeyDiff` to subscribed `ReactiveStore` readers.\n\
                     :::"
                ),
                2 => format!(
                    "### Turn {turn} — Inertial Scroll & Virtual Slot Recycling\n\n\
                     During high-velocity trackpad flings ($v_0 > 900\\text{{ px/frame}}$), scroll-offset updates must rewrite only the retained scroll wrapper without rebuilding child paint subtrees.\n\n\
                     ```sql\n\
                     SELECT scope_id, COUNT(*) AS events, SUM(payload_bytes) AS bytes\n\
                     FROM siphon_pack_journal\n\
                     WHERE seq > {seq} AND sensitivity = 'standard'\n\
                     GROUP BY scope_id\n\
                     ORDER BY bytes DESC\n\
                     LIMIT 16;\n\
                     ```\n\n\
                     :::artifact{{title=\"Frame Telemetry Trace #{turn}\" subtitle=\"12.4 KB · JSON\"}}\n\
                     Captured Retina 2560x1600 Metal presentation timestamps, atlas upload bytes, and virtual slot residency.\n\
                     :::\n\n\
                     > Note: parked virtual slots remain warm in the pool so reversing fling direction avoids cold Parley shaping.",
                    seq = turn * 128
                ),
                _ => format!(
                    "### Turn {turn} — Zero-Line Glass Surface & Concentric Radius Audit\n\n\
                     - [x] Verify `Radius::Concentric` nesting across L0/L1/L2 surfaces\n\
                     - [x] Confirm `ExternalTextSource` borrows diff/file lines without cloning\n\
                     - [x] Validate `HapticToken` feedback on approval dock actions\n\
                     - [x] Keep `octoii-ui` free of `wgpu`, `naga`, and `winit` on Apple targets\n\n\
                     ```diff\n\
                     - let copy = lines[start..end].to_vec();\n\
                     + let window = external_extent_window(source, viewport);\n\
                     + frame.draw_borrowed_lines(window, &COMPILED_DIFF_ROW_STYLE);\n\
                     ```\n\n\
                     Inline math check: $\\Delta y_k = v_0 \\cdot \\alpha^k$ where $\\alpha = 0.94$ for macOS trackpad inertia."
                ),
            }
        }

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Phase {
            WaitFirstFrame,
            SelectMain,
            RightPanel,
            Sidebar,
            ThreadSwitch,
            SmoothScroll,
            InertialFling,
            SoftwareResize,
            Done,
        }

        pub struct BenchHook {
            thread_ids: Vec<String>,
            target_messages: usize,
            inspector: Inspector,
            phase: Phase,
            step: usize,
            waiting_rev: Option<(u64, Instant)>,
            last_presented_ns: Option<u64>,
            right_panel_ms: Vec<f64>,
            sidebar_ms: Vec<f64>,
            thread_switch_ms: Vec<f64>,
            smooth_scroll_ms: Vec<f64>,
            fling_ms: Vec<f64>,
            fling_gaps_ms: Vec<f64>,
            resize_ms: Vec<f64>,
            resize_positive_ts: usize,
            samples: BTreeMap<u64, (Phase, FrameSample)>,
            done: bool,
        }

        impl BenchHook {
            pub fn new(thread_ids: Vec<String>, target_messages: usize) -> Self {
                Self {
                    thread_ids,
                    target_messages,
                    inspector: Inspector::default(),
                    phase: Phase::WaitFirstFrame,
                    step: 0,
                    waiting_rev: None,
                    last_presented_ns: None,
                    right_panel_ms: Vec::new(),
                    sidebar_ms: Vec::new(),
                    thread_switch_ms: Vec::new(),
                    smooth_scroll_ms: Vec::new(),
                    fling_ms: Vec::new(),
                    fling_gaps_ms: Vec::new(),
                    resize_ms: Vec::new(),
                    resize_positive_ts: 0,
                    samples: BTreeMap::new(),
                    done: false,
                }
            }

            fn harvest_telemetry(&mut self, app: &App, win: WindowId) {
                let Some(window) = app.window(win) else {
                    return;
                };
                let Some(telemetry) = window.runtime().frame_telemetry() else {
                    return;
                };
                let snap = telemetry.snapshot();
                for sample in snap.frames {
                    self.samples
                        .entry(sample.revision)
                        .and_modify(|(_, existing)| *existing = sample)
                        .or_insert((self.phase, sample));
                }
            }

            fn press_test_id(
                &mut self,
                app: &mut App,
                win: WindowId,
                frames: &ShellFrames<'_>,
                test_id: &str,
            ) -> Option<Instant> {
                let mut host = NoopHost { frames };
                let obs = self.inspector.execute(
                    app,
                    &mut host,
                    AgentRequest::new(Some(win), AgentCommand::Observe),
                );
                let tree = obs.snapshot?;
                let node = tree
                    .nodes
                    .into_iter()
                    .find(|n| n.shown && n.test_id.as_deref() == Some(test_id))?;
                // Start timing AFTER Observe so dispatch->present excludes snapshot serialization.
                let started = Instant::now();
                let act = self.inspector.execute(
                    app,
                    &mut host,
                    AgentRequest::new(
                        Some(win),
                        AgentCommand::Act {
                            target: node.target,
                            action: AgentAction::Accessibility {
                                action: octara::prelude::A11yAction::Press,
                            },
                        },
                    ),
                );
                act.ok.then_some(started)
            }

            fn phase_samples(&self, phase: Phase) -> Vec<FrameSample> {
                self.samples
                    .values()
                    .filter(|(p, _)| *p == phase)
                    .map(|(_, s)| *s)
                    .collect()
            }

            fn print_report(&self) {
                let all: Vec<FrameSample> = self.samples.values().map(|(_, s)| *s).collect();
                let collect_stage = |samples: &[FrameSample],
                                     f: fn(&FrameSample) -> Option<Duration>|
                 -> Vec<f64> {
                    samples
                        .iter()
                        .filter_map(|s| f(s).map(|d| d.as_secs_f64() * 1000.0))
                        .collect()
                };

                println!(
                    "\n=== M4B Apple Silicon Release FrameTelemetry Report ({}-msg Rich Thread) ===",
                    self.target_messages
                );
                println!("Total telemetry frame samples: {}", all.len());
                report_metric(
                    "Right panel open/close (target p95 < 20ms)",
                    &self.right_panel_ms,
                );
                report_metric("Sidebar open/close", &self.sidebar_ms);
                report_metric(
                    "Cold thread switch (target p95 < 25ms)",
                    &self.thread_switch_ms,
                );
                report_metric(
                    "Smooth scroll (60 Direct steps) dispatch->present",
                    &self.smooth_scroll_ms,
                );
                report_metric(
                    "Fast inertial fling (80 Momentum steps) dispatch->present",
                    &self.fling_ms,
                );
                report_metric("Fast inertial fling presentation gaps", &self.fling_gaps_ms);

                for (label, phase) in [
                    ("Smooth scroll", Phase::SmoothScroll),
                    ("Fast inertial fling", Phase::InertialFling),
                    ("Cold thread switch", Phase::ThreadSwitch),
                ] {
                    let ps = self.phase_samples(phase);
                    let wrappers: u64 = ps
                        .iter()
                        .filter_map(|s| s.work.paint.map(|p| p.scroll_wrappers_updated))
                        .sum();
                    let subtrees: u64 = ps
                        .iter()
                        .filter_map(|s| s.work.paint.map(|p| p.subtrees_rebuilt))
                        .sum();
                    let slots: Vec<VirtualSlotResidency> =
                        ps.iter().filter_map(|s| s.work.virtual_slots).collect();
                    let active_min = slots.iter().map(|v| v.active).min().unwrap_or(0);
                    let active_max = slots.iter().map(|v| v.active).max().unwrap_or(0);
                    let parked_max = slots.iter().map(|v| v.parked).max().unwrap_or(0);
                    println!(
                        "  [{label}] frames={}, scroll_wrappers_updated={wrappers}, subtrees_rebuilt={subtrees}, virtual_slots(active={active_min}..={active_max}, parked_max={parked_max})",
                        ps.len()
                    );
                    report_metric(
                        &format!("  [{label}] CPU project"),
                        &collect_stage(&ps, |s| s.stages.project),
                    );
                    report_metric(
                        &format!("  [{label}] GPU"),
                        &collect_stage(&ps, |s| s.stages.gpu),
                    );
                }

                report_metric("Software resize (121 updates)", &self.resize_ms);
                println!(
                    "Software resize positive presented_at_ns: {}/{}",
                    self.resize_positive_ts,
                    self.resize_ms.len()
                );
                report_metric(
                    "All frames — Whole-frame GPU",
                    &collect_stage(&all, |s| s.stages.gpu),
                );
                report_metric(
                    "All frames — CPU project",
                    &collect_stage(&all, |s| s.stages.project),
                );
                report_metric(
                    "All frames — CPU layout",
                    &collect_stage(&all, |s| s.stages.layout),
                );
                report_metric(
                    "All frames — CPU text",
                    &collect_stage(&all, |s| s.stages.text),
                );
                report_metric(
                    "All frames — CPU paint",
                    &collect_stage(&all, |s| s.stages.paint),
                );
                report_metric(
                    "All frames — CPU encode",
                    &collect_stage(&all, |s| s.stages.encode),
                );
                let renders: Vec<_> = all.iter().filter_map(|s| s.work.render).collect();
                if !renders.is_empty() {
                    let retained = renders.iter().filter(|r| r.retained_prepare).count();
                    let reused_chunks: u64 = renders
                        .iter()
                        .map(|r| u64::from(r.scheduled_chunks_reused))
                        .sum();
                    let built_chunks: u64 = renders
                        .iter()
                        .map(|r| u64::from(r.scheduled_chunks_built))
                        .sum();
                    let total_chunks = reused_chunks + built_chunks;
                    let reuse_pct = if total_chunks > 0 {
                        (reused_chunks as f64 / total_chunks as f64) * 100.0
                    } else {
                        0.0
                    };
                    let max_batches = renders.iter().map(|r| r.draw_batches).max().unwrap_or(0);
                    let max_passes = renders.iter().map(|r| r.render_passes).max().unwrap_or(0);
                    let max_atlas = renders
                        .iter()
                        .map(|r| r.atlas_upload_bytes)
                        .max()
                        .unwrap_or(0);
                    println!(
                        "RenderWork (n={}): retained_prepare={retained}/{}, chunks_reused={reused_chunks}/{total_chunks} ({reuse_pct:.1}%), max_draw_batches={max_batches}, max_render_passes={max_passes}, max_atlas_upload={} KiB",
                        renders.len(),
                        renders.len(),
                        max_atlas / 1024
                    );
                }
                println!(
                    "============================================================================\n"
                );
            }
            fn advance_step(&mut self, app: &App, win: WindowId, receipt: Option<FrameReceipt>) {
                match self.phase {
                    Phase::SelectMain => {
                        self.phase = Phase::RightPanel;
                        self.step = 0;
                    }
                    Phase::RightPanel => {
                        self.step += 1;
                        if self.step >= 40 {
                            self.phase = Phase::Sidebar;
                            self.step = 0;
                        }
                    }
                    Phase::Sidebar => {
                        self.step += 1;
                        if self.step >= 40 {
                            self.phase = Phase::ThreadSwitch;
                            self.step = 0;
                        }
                    }
                    Phase::ThreadSwitch => {
                        self.step += 1;
                        if self.step >= 24 {
                            self.phase = Phase::SmoothScroll;
                            self.step = 0;
                        }
                    }
                    Phase::SmoothScroll => {
                        self.step += 1;
                        if self.step >= 60 {
                            self.phase = Phase::InertialFling;
                            self.step = 0;
                            self.last_presented_ns = receipt.and_then(|r| r.presented_at_ns);
                        }
                    }
                    Phase::InertialFling => {
                        self.step += 1;
                        if self.step >= 80 {
                            self.phase = Phase::SoftwareResize;
                            self.step = 0;
                        }
                    }
                    Phase::SoftwareResize => {
                        self.step += 1;
                        if self.step >= 121 {
                            self.phase = Phase::Done;
                            self.harvest_telemetry(app, win);
                            self.print_report();
                            self.done = true;
                        }
                    }
                    Phase::WaitFirstFrame | Phase::Done => {}
                }
            }
        }

        fn percentile(sorted: &[f64], p: f64) -> f64 {
            if sorted.is_empty() {
                return 0.0;
            }
            let idx = ((sorted.len() - 1) as f64 * p).round() as usize;
            sorted[idx.min(sorted.len() - 1)]
        }

        fn report_metric(name: &str, values: &[f64]) {
            if values.is_empty() {
                println!("{name}: n=0");
                return;
            }
            let mut sorted = values.to_vec();
            sorted.sort_by(|a, b| a.total_cmp(b));
            let p50 = percentile(&sorted, 0.50);
            let p95 = percentile(&sorted, 0.95);
            let max = *sorted.last().unwrap_or(&0.0);
            println!(
                "{name}: n={} | p50={p50:.2}ms | p95={p95:.2}ms | max={max:.2}ms",
                sorted.len()
            );
        }

        impl ShellHook for BenchHook {
            fn tick(
                &mut self,
                app: &mut App,
                frames: &ShellFrames<'_>,
            ) -> Result<Option<Duration>, ShellError> {
                let Some((&win, _)) = app.runtime().windows().next() else {
                    return Ok(Some(Duration::from_millis(16)));
                };
                self.harvest_telemetry(app, win);
                let receipt = frames.presented(win);

                if let Some((prev_rev, started)) = self.waiting_rev {
                    let Some(r) = receipt else {
                        return Ok(Some(Duration::from_millis(2)));
                    };
                    if r.stamp.native_rev > prev_rev && r.gpu_complete {
                        let elapsed = started.elapsed().as_secs_f64() * 1000.0;
                        self.waiting_rev = None;
                        match self.phase {
                            Phase::RightPanel => self.right_panel_ms.push(elapsed),
                            Phase::Sidebar => self.sidebar_ms.push(elapsed),
                            Phase::ThreadSwitch => self.thread_switch_ms.push(elapsed),
                            Phase::SmoothScroll => self.smooth_scroll_ms.push(elapsed),
                            Phase::InertialFling => {
                                self.fling_ms.push(elapsed);
                                if let (Some(prev_ns), Some(cur_ns)) =
                                    (self.last_presented_ns, r.presented_at_ns)
                                    && cur_ns > prev_ns
                                {
                                    self.fling_gaps_ms
                                        .push((cur_ns - prev_ns) as f64 / 1_000_000.0);
                                }
                                self.last_presented_ns = r.presented_at_ns;
                            }
                            Phase::SoftwareResize => {
                                self.resize_ms.push(elapsed);
                                if r.presented_at_ns.is_some_and(|ns| ns > 0) {
                                    self.resize_positive_ts += 1;
                                }
                            }
                            Phase::WaitFirstFrame | Phase::SelectMain | Phase::Done => {}
                        }
                        self.advance_step(app, win, Some(r));
                        if self.done {
                            return Ok(None);
                        }
                    } else if started.elapsed() > Duration::from_millis(120) {
                        self.waiting_rev = None;
                        self.advance_step(app, win, receipt);
                        if self.done {
                            return Ok(None);
                        }
                    } else {
                        return Ok(Some(Duration::from_millis(1)));
                    }
                }

                let cur_rev = receipt.map_or(0, |r| r.stamp.native_rev);
                match self.phase {
                    Phase::WaitFirstFrame => {
                        if receipt.is_some_and(|r| r.gpu_complete) {
                            self.phase = Phase::SelectMain;
                        }
                        Ok(Some(Duration::from_millis(16)))
                    }
                    Phase::SelectMain => {
                        let main_id = self.thread_ids[0].clone();
                        if let Some(started) = self.press_test_id(
                            app,
                            win,
                            frames,
                            &format!("sidebar-thread-{main_id}"),
                        ) {
                            self.waiting_rev = Some((cur_rev, started));
                        } else {
                            self.phase = Phase::RightPanel;
                        }
                        Ok(Some(Duration::from_millis(1)))
                    }
                    Phase::RightPanel => {
                        let started = Instant::now();
                        let _ = app.dispatch(
                            win,
                            Input::Host(HostReply::MenuCommand {
                                name: "octoii.panel".into(),
                                chord: None,
                            }),
                        );
                        self.waiting_rev = Some((cur_rev, started));
                        Ok(Some(Duration::from_millis(1)))
                    }
                    Phase::Sidebar => {
                        let started = Instant::now();
                        let _ = app.dispatch(
                            win,
                            Input::Host(HostReply::MenuCommand {
                                name: "octoii.sidebar".into(),
                                chord: None,
                            }),
                        );
                        self.waiting_rev = Some((cur_rev, started));
                        Ok(Some(Duration::from_millis(1)))
                    }
                    Phase::ThreadSwitch => {
                        // Ends on index 0 (main_id, the heavy thread) at step 23!
                        let idx = (self.step + 1) % self.thread_ids.len();
                        let tid = self.thread_ids[idx].clone();
                        let started = self
                            .press_test_id(app, win, frames, &format!("sidebar-thread-{tid}"))
                            .unwrap_or_else(Instant::now);
                        self.waiting_rev = Some((cur_rev, started));
                        Ok(Some(Duration::from_millis(1)))
                    }
                    Phase::SmoothScroll => {
                        let dy = if self.step < 30 { 140.0 } else { -140.0 };
                        let started = Instant::now();
                        for (stage, delta_y) in [(WheelStage::Start, dy), (WheelStage::End, 0.0)] {
                            let _ = app.dispatch(
                                win,
                                Input::Interaction(InteractionEvent::Wheel {
                                    pos: Point::new(680.0, 420.0),
                                    delta: Vec2::new(0.0, delta_y),
                                    phase: WheelPhase::Direct(stage),
                                    mods: Modifiers::empty(),
                                }),
                            );
                        }
                        self.waiting_rev = Some((cur_rev, started));
                        Ok(Some(Duration::from_millis(1)))
                    }
                    Phase::InertialFling => {
                        // Two 40-step high-velocity momentum flings: scroll UP from bottom through 80 messages, then fling back DOWN.
                        let local = self.step % 40;
                        let sign = if self.step < 40 { 1.0_f32 } else { -1.0_f32 };
                        let dy = sign * 960.0 * 0.94_f32.powi(local as i32);
                        let stage = match local {
                            0 => WheelStage::Start,
                            39 => WheelStage::End,
                            _ => WheelStage::Move,
                        };
                        let started = Instant::now();
                        let _ = app.dispatch(
                            win,
                            Input::Interaction(InteractionEvent::Wheel {
                                pos: Point::new(680.0, 420.0),
                                delta: Vec2::new(
                                    0.0,
                                    if stage == WheelStage::End { 0.0 } else { dy },
                                ),
                                phase: WheelPhase::Momentum(stage),
                                mods: Modifiers::empty(),
                            }),
                        );
                        self.waiting_rev = Some((cur_rev, started));
                        Ok(Some(Duration::from_millis(1)))
                    }
                    Phase::SoftwareResize => {
                        let width = 1280.0 - (self.step as f32);
                        let started = Instant::now();
                        let _ = app.dispatch(
                            win,
                            Input::Host(HostReply::ViewportChanged(WindowViewport {
                                size: Size::new(width, 800.0),
                                scale: 2.0,
                                ..Default::default()
                            })),
                        );
                        self.waiting_rev = Some((cur_rev, started));
                        Ok(Some(Duration::from_millis(1)))
                    }
                    Phase::Done => Ok(None),
                }
            }

            fn shutdown_requested(&self) -> bool {
                self.done
            }
        }

        struct NoopHost<'a> {
            frames: &'a ShellFrames<'a>,
        }

        impl InspectHost for NoopHost<'_> {
            fn presented_frame(&self, window: WindowId) -> Option<u64> {
                self.frames.presented(window).map(|f| f.stamp.native_rev)
            }

            fn capture(
                &mut self,
                _window: &WindowRuntime,
                _source: CaptureSource,
                _now: Duration,
            ) -> Result<Capture, String> {
                Err("capture unused in bench".into())
            }
        }
    }
}
