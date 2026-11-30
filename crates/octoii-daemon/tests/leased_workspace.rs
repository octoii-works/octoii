use std::{
    io::{BufRead as _, BufReader},
    num::NonZeroU64,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    rc::Rc,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use bytes::Bytes;
use octoii_ai::{
    catalogue, drivers,
    models::{Host, Models, Provider},
};
use octoii_client::NewThread;
use octoii_core::{
    agent::{
        AgentState, ApprovalDecision, ApprovalIntent, ApprovalResolution, InboxItem, MessagePart,
        ThreadEvent, UserMessage,
    },
    catalog::{DeviceProfile, device_key},
    llm::{Credential, CredentialStore, Credentials, InputContent, MockTransport},
    permissions::Mode,
    schema::{STATE, decode},
};
use octoii_daemon::{Daemon, HostExecution, LocalProfile, TunnelServeConfig};
use octoii_runtime::{Error, HubClient, NodeConfig, hosting::Node};
use serde_json::{Value, json};
use siphon_durable::ReadScopeCx;
use siphon_hub::HubError;
use siphon_store::{Durability, RefStore};
use tokio::{sync::oneshot, task::LocalSet};

struct Hub(Child);

impl Drop for Hub {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Hub {
    fn start(directory: &Path, authority: String, rosters: Vec<PathBuf>) -> (Self, HubClient) {
        let mut command = Command::new(env!("CARGO_BIN_EXE_octoii-hub"));
        command
            .arg("--pack")
            .arg(directory)
            .args([
                "--authority",
                &authority,
                "--listen",
                "127.0.0.1:0",
                "--transport",
                "tcp",
                "--gc-grace-ms",
                "120000",
            ])
            .stderr(Stdio::piped());
        for path in rosters {
            command.arg("--roster").arg(path);
        }
        let mut child = Self(command.spawn().unwrap());
        let mut log = BufReader::new(child.0.stderr.take().unwrap());
        let mut message = String::new();
        log.read_line(&mut message).unwrap();
        let address = message
            .trim()
            .strip_prefix("Octoii sync hub listening on ")
            .unwrap_or_else(|| panic!("Hub failed to start: {message}"))
            .parse()
            .unwrap();
        (child, HubClient::tcp(address))
    }
}

fn response(item: Value) -> Bytes {
    let added = json!({"type":"response.output_item.added","output_index":0,"item":item});
    let done = json!({"type":"response.output_item.done","output_index":0,"item":item});
    let completed = json!({"type":"response.completed","response":{"id":"fixture","status":"completed","output":[item],"usage":{"input_tokens":100,"output_tokens":10}}});
    format!("data: {added}\n\ndata: {done}\n\ndata: {completed}\n\n").into()
}

fn models() -> (Arc<Models>, String) {
    let call = response(json!({
        "type":"function_call","call_id":"shell-approved","name":"shell.process",
        "arguments":json!({"action":"run","command":"printf stdout-ready; printf stderr-ready >&2; while [ ! -f release-output ]; do sleep 0.02; done; printf approved > applied.txt","timeout_ms":5000}).to_string(),
        "status":"completed",
    }));
    let message = response(json!({
        "type":"message","id":"done","role":"assistant",
        "content":[{"type":"output_text","text":"Complete."}],
    }));
    let creds = Arc::new(CredentialStore::default());
    creds
        .keep(
            "openai",
            &Credential::ApiKey {
                api_key: "fixture".into(),
            },
        )
        .unwrap();
    let library = catalogue::bundled();
    let model = library
        .iter()
        .find(|model| {
            model.provider == "openai" && model.context_length.is_some_and(|len| len > 32 * 1024)
        })
        .unwrap()
        .reference();
    let transport = Arc::new(MockTransport::default());
    transport
        .responses
        .lock()
        .unwrap()
        .extend([vec![call], vec![message]]);
    let host = Host {
        credentials: creds,
        transport,
        new_id: Arc::new(|| "managed-shell-fixture".into()),
        clock: Arc::new(|| 1000),
    };
    (
        Arc::new(Models::new(
            host,
            vec![Provider::of(Arc::new(drivers::OPENAI))],
            library,
        )),
        model,
    )
}

#[tokio::test]
async fn journal_re3_and_offline_gc_recovery_share_the_production_profile() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let working = root.path().join("workspace");
    std::fs::create_dir(&working).unwrap();
    let owner = LocalProfile::init(&root.path().join("host")).await.unwrap();
    let (models, model) = models();
    let thread = owner
        .create_thread(NewThread {
            title: "Approved remote shell".into(),
            model,
            mode: Mode::Default,
            workspace: Some(working.clone()),
        })
        .await
        .unwrap();
    let bytes = "journal".repeat(20_000);
    let key = Bytes::from_static(b"fixture/large-value");
    owner.set_catalog(key.clone(), &bytes).await.unwrap();
    let catalog = owner.catalog();
    let journal = catalog.reader().snapshot().await.unwrap();
    assert!(matches!(
        catalog.reader().get(&journal, &key).await.unwrap(),
        Some(siphon_db::Value::Blob(_))
    ));
    let caller_path = root.path().join("caller");
    let mut rosters = Vec::new();
    for roster in owner.current_rosters().unwrap() {
        assert_eq!(roster.revision, 0);
        let path = root.path().join(hex::encode(roster.scope_id.0));
        std::fs::write(&path, roster.encode().unwrap()).unwrap();
        rosters.push(path);
    }
    let enrollment = LocalProfile::device_request(&caller_path, "Caller".into()).unwrap();
    let grant = owner.add_device(&enrollment).await.unwrap();
    let caller = LocalProfile::join(&caller_path, grant, owner.authority_id())
        .await
        .unwrap();
    let directory = root.path().join("hub");
    let authority = hex::encode(owner.authority_id().0);
    let initial = (directory.clone(), authority.clone(), rosters.clone());
    let (hub, sync) =
        tokio::task::spawn_blocking(move || Hub::start(&initial.0, initial.1, initial.2))
            .await
            .unwrap();
    let daemon = Daemon::new(owner, None);
    let (stop, stopped) = oneshot::channel();

    let server = Box::pin(daemon.run_until(
        TunnelServeConfig {
            relays: vec![],
            stun: vec![],
        },
        None,
        async {
            let _ = stopped.await;
        },
    ));
    let exercise = Box::pin(async {
        loop {
            let advertised = daemon
                .profile()
                .catalog_value::<DeviceProfile>(device_key(daemon.profile().device_id()))
                .await
                .unwrap()
                .unwrap();
            if !advertised.direct_addrs.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        daemon.profile().sync(&sync).await.unwrap();
        caller.sync(&sync).await.unwrap();
        assert_eq!(
            caller
                .catalog_value::<String>(key.clone())
                .await
                .unwrap()
                .unwrap(),
            bytes
        );
        let catalog = daemon.profile().catalog();
        let snapshot = catalog.reader().snapshot().await.unwrap();
        catalog
            .rollup(
                daemon.profile().commit_time(&snapshot).unwrap(),
                Durability::FullSync,
            )
            .await
            .unwrap()
            .expect("materialize the large journal value");
        daemon.profile().sync(&sync).await.unwrap();
        caller.sync(&sync).await.unwrap();
        assert_eq!(
            caller
                .catalog_value::<String>(key.clone())
                .await
                .unwrap()
                .unwrap(),
            bytes
        );
        let node = Rc::new(
            Node::new(
                caller,
                NodeConfig {
                    lease: NonZeroU64::new(30_000).unwrap(),
                    reviewer_model: None,
                },
                Rc::new(HostExecution),
            )
            .with_hub(sync.clone())
            .with_models(models),
        );
        Box::pin(node.submit(
            &thread.id,
            InboxItem::SubmitMessage(UserMessage {
                sender_device: node.profile().device_id(),
                parts: vec![MessagePart::Content(InputContent::text(
                    "Write the requested fixture file",
                ))],
                active_view: None,
            }),
        ))
        .await
        .unwrap();
        assert!(!working.join("applied.txt").exists());

        let scope = node.profile().scope(thread.scope_id).unwrap();
        let reader = scope.reader();
        let snapshot = reader.snapshot().await.unwrap();
        let state: AgentState = decode(
            reader
                .get(&snapshot, STATE)
                .await
                .unwrap()
                .unwrap()
                .as_ref(),
        )
        .unwrap();
        let pending = state.pending_approval.unwrap();
        let intent = ApprovalIntent::new(
            &pending,
            ApprovalResolution {
                id: pending.id.clone(),
                decision: ApprovalDecision::Approve,
                answer: None,
            },
        )
        .unwrap();
        let mut live = node.live(&thread.id).subscribe();
        let mut decision = Box::pin(node.resolve_approval(&thread.id, intent, None, None));
        let mut captured = String::new();
        loop {
            tokio::select! {
                early = &mut decision => panic!("remote command completed before live output was observed: {early:?}"),
                event = live.recv_envelope() => {
                    if let octoii_core::stream::LiveEvent::ToolProgress { call_id, message } = event.unwrap().event
                        && call_id == "shell-approved"
                    {
                        captured.push_str(&message);
                        if captured.contains("stdout-ready") && captured.contains("stderr-ready") {
                            break;
                        }
                    }
                }
            }
        }
        std::fs::write(working.join("release-output"), b"").unwrap();
        decision.await.unwrap();
        let history = node.profile().history(&thread.id).await.unwrap();
        assert!(history.iter().any(|(_, event)| matches!(event,
            ThreadEvent::ToolResult { call_id, output, is_error: false, .. }
                if call_id == "shell-approved" && output["status"] == "exited" && output["exit_code"] == 0
        )), "remote tool result in {history:#?}");
        assert_eq!(
            std::fs::read(working.join("applied.txt")).unwrap(),
            b"approved"
        );

        daemon.profile().sync(&sync).await.unwrap();
        let offline = InboxItem::SubmitMessage(UserMessage {
            sender_device: daemon.profile().device_id(),
            parts: vec![MessagePart::Content(InputContent::text(
                "Retain this offline message",
            ))],
            active_view: None,
        });
        daemon
            .profile()
            .enqueue(&thread.id, &offline)
            .await
            .unwrap();
        let local = daemon.profile().scope(thread.scope_id).unwrap();
        let writer = daemon.profile().device_id();
        let branch = local
            .reader()
            .refs()
            .get_branch_ref(thread.scope_id, writer)
            .await
            .unwrap()
            .unwrap();
        let old = local.reader().snapshot_non_fenced(writer).await.unwrap();
        let before = ReadScopeCx::at(local.reader(), &old)
            .read_detached_inbox()
            .await
            .unwrap();
        assert_eq!(before.len(), 1);
        node.close_sessions().await;
        drop(hub);

        // Seed the existing durable checkpoint so the fixture need not spend the GC grace window offline.
        let cutoff = unix_millis() + 8_000;
        assert!(branch.hlc.physical_ms <= cutoff);
        let checkpoint = directory
            .join("rosters")
            .join(format!("{}.gc", hex::encode(thread.scope_id.0)));
        std::fs::write(
            checkpoint,
            [&b"OGC\x01"[..], &thread.scope_id.0, &cutoff.to_le_bytes()].concat(),
        )
        .unwrap();
        let (_restarted, sync) =
            tokio::task::spawn_blocking(move || Hub::start(&directory, authority, rosters))
                .await
                .unwrap();
        assert!(
            matches!(daemon.profile().sync(&sync).await, Err(Error::Hub(HubError::GcPublicationFenced { cutoff_ms })) if cutoff_ms == cutoff)
        );
        assert_eq!(
            local
                .reader()
                .refs()
                .get_branch_ref(thread.scope_id, writer)
                .await
                .unwrap()
                .unwrap()
                .hash()
                .unwrap(),
            branch.hash().unwrap()
        );
        tokio::time::sleep(Duration::from_millis(
            (cutoff + 1).saturating_sub(unix_millis()),
        ))
        .await;
        daemon.profile().sync(&sync).await.unwrap();
        let rebased = local
            .reader()
            .refs()
            .get_branch_ref(thread.scope_id, writer)
            .await
            .unwrap()
            .unwrap();
        assert!(rebased.hlc.physical_ms > cutoff);
        let snapshot = local.reader().snapshot_non_fenced(writer).await.unwrap();
        let after = ReadScopeCx::at(local.reader(), &snapshot)
            .read_detached_inbox()
            .await
            .unwrap();
        assert_eq!(
            after
                .iter()
                .map(|signal| (&signal.id, &signal.payload))
                .collect::<Vec<_>>(),
            before
                .iter()
                .map(|signal| (&signal.id, &signal.payload))
                .collect::<Vec<_>>()
        );
        stop.send(()).unwrap();
    });
    LocalSet::new()
        .run_until(Box::pin(async {
            tokio::time::timeout(Duration::from_secs(55), async {
                let (server, ()) = tokio::join!(server, exercise);
                server.unwrap();
            })
            .await
            .unwrap();
        }))
        .await;
}

fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis()
        .try_into()
        .unwrap()
}
