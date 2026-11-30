use std::{
    io::{BufRead as _, BufReader},
    num::NonZeroU64,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    rc::Rc,
    sync::Arc,
    time::Duration,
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
use octoii_runtime::{HubClient, NodeConfig, hosting::Node};
use serde_json::{Value, json};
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
        "arguments":json!({"action":"run","command":"printf approved > applied.txt","timeout_ms":1000}).to_string(),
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
async fn approved_thread_shell_runs_once_on_the_registered_remote_workspace() {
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
    let caller_path = root.path().join("caller");
    let enrollment = LocalProfile::device_request(&caller_path, "Caller".into()).unwrap();
    let grant = owner.add_device(&enrollment).await.unwrap();
    let caller = LocalProfile::join(&caller_path, grant, owner.authority_id())
        .await
        .unwrap();

    let mut rosters = Vec::new();
    for roster in owner.current_rosters().unwrap() {
        let path = root.path().join(hex::encode(roster.scope_id.0));
        std::fs::write(&path, roster.encode().unwrap()).unwrap();
        rosters.push(path);
    }
    let directory = root.path().join("hub");
    let authority = hex::encode(owner.authority_id().0);
    let (_hub, sync) =
        tokio::task::spawn_blocking(move || Hub::start(&directory, authority, rosters))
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
        let node = Rc::new(
            Node::new(
                caller,
                NodeConfig {
                    lease: NonZeroU64::new(30_000).unwrap(),
                    reviewer_model: None,
                },
                Rc::new(HostExecution),
            )
            .with_hub(sync)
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
        Box::pin(node.resolve_approval(&thread.id, intent, None, None))
            .await
            .unwrap();
        let history = node.profile().history(&thread.id).await.unwrap();
        assert!(history.iter().any(|(_, event)| matches!(event,
            ThreadEvent::ToolResult { call_id, output, is_error: false, .. }
                if call_id == "shell-approved" && output["status"] == "exited" && output["exit_code"] == 0
        )), "remote tool result in {history:#?}");
        assert_eq!(
            std::fs::read(working.join("applied.txt")).unwrap(),
            b"approved"
        );
        node.close_sessions().await;
        stop.send(()).unwrap();
    });
    LocalSet::new()
        .run_until(Box::pin(async {
            tokio::time::timeout(Duration::from_secs(30), async {
                let (server, ()) = tokio::join!(server, exercise);
                server.unwrap();
            })
            .await
            .unwrap();
        }))
        .await;
}
