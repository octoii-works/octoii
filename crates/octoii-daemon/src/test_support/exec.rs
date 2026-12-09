use crate::error::DaemonError;

use crate::hub::entry_stream::EntryTail;
use crate::{
    exec::{ExecContext, ProcManager, digest, drivers},
    test_support::hub::run_native_fixture,
};
use octoii_ai::models::Models;
use octoii_core::*;
use octoii_protocol::{
    rpc::RpcCredential,
    settings::ModelSelection,
    syscall::{Syscall, SyscallReply},
};
use std::{path::Path, rc::Rc, sync::Arc, time::Duration};
use tokio::sync::watch;
const POLL: Duration = Duration::from_millis(100);

use std::os::unix::fs::PermissionsExt;
use tokio::time::sleep;
use {
    octoii_client::client::{OctoiiClient, RpcClientError},
    octoii_protocol::rpc::EntryFrame,
};
use {
    octoii_core::schedule::{
        ScheduleReply, ScheduleRequest, ScheduleSpec, ScheduleTarget, Trigger,
    },
    octoii_core::{
        AccessMode, Capability, ContextMode, DirectProvider, DriverRequirements, EntryBody,
        EntryPosition, EntryProjection, NoticeKind, ProcEntry, WorkMode,
    },
    octoii_protocol::syscall::EntryPage,
};

const ACP_AGENT: &str = r#"
import json, os, sys

version = int(sys.argv[1])

def emit(**frame):
    print(json.dumps(dict(jsonrpc="2.0", **frame)), flush=True)

def update(**fields):
    emit(method="session/update", params=dict(sessionId="fixture", update=fields))

for line in sys.stdin:
    req = json.loads(line)
    method = req["method"]
    if method == "initialize":
        assert req["params"]["protocolVersion"] in (2, version)
        emit(id=req["id"], result=dict(protocolVersion=version, info=dict(name="fixture", version="1"), capabilities=dict(session=dict(mcp=dict(stdio={})))))
    elif method == "session/new":
        assert os.getcwd() == req["params"]["cwd"]
        servers = req["params"].get("mcpServers", [])
        if servers:
            assert len(servers) == 1 and servers[0]["name"] == "octoii"
            assert servers[0]["args"] == ["exec", "--proc-mcp"]
            values = {entry["name"]: entry["value"] for entry in servers[0]["env"]}
            with os.fdopen(os.open("fixture-tool-token", os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600), "w") as out:
                out.write(values["OCTOII_TOKEN"])
        emit(id=req["id"], result=dict(sessionId="fixture"))
    elif method == "session/prompt":
        text = req["params"]["prompt"][0]["text"]
        if version == 2:
            assert len(req["params"]["idempotencyKey"]) == 32
            emit(id=req["id"], result=dict(messageId="submitted"))
            update(sessionUpdate="user_message_chunk", messageId="submitted", content=dict(type="text", text=text))
            update(sessionUpdate="state_update", state="running")
        else:
            update(sessionUpdate="user_message_chunk", content=dict(type="text", text=text))
        if text == "hold":
            with open("prompt-received", "w"):
                pass
            continue
        chunks = ["x"] * 96 if text == "overflow" else ["durable answer"]
        if "--echo-prompt" in sys.argv[2:]:
            chunks = ["ACP received: " + text]
        if version == 2:
            for chunk in chunks:
                update(sessionUpdate="agent_message_chunk", messageId="answer", content=dict(type="text", text=chunk))
            update(sessionUpdate="state_update", state="idle", stopReason="end_turn")
        else:
            for chunk in chunks:
                update(sessionUpdate="agent_message_chunk", content=dict(type="text", text=chunk))
            emit(id=req["id"], result=dict(stopReason="end_turn"))
"#;

const DIRECT_AGENT: &str = r#"#!/usr/bin/env python3
import json, os, sys

args = sys.argv[1:]
is_claude = "app-server" not in args
if args == ["--version"]:
    print("2.1.332 (Claude Code)")
    sys.exit()
if is_claude and "--resume" in args:
    with open(".fixture-resume", "w") as marker:
        marker.write(args[args.index("--resume") + 1])

def send(**frame):
    print(json.dumps(frame), flush=True)

def notification(method, **params):
    send(method=method, params=params)

for line in sys.stdin:
    frame = json.loads(line)
    if not is_claude:
        if "method" not in frame:
            assert frame["id"] == 700
            assert frame["result"] == dict(answers=dict(choice=dict(answers=["Continue"])))
            notification("item/started", threadId=handle, turnId="turn", item=dict(id="cmd", type="commandExecution", command="fixture", status="inProgress"))
            notification("item/commandExecution/outputDelta", threadId=handle, turnId="turn", itemId="cmd", delta="".join(f"row {i}\n" for i in range(45)))
            notification("item/completed", threadId=handle, turnId="turn", item=dict(id="cmd", type="commandExecution", status="completed", exitCode=3))
            notification("item/agentMessage/delta", threadId=handle, turnId="turn", delta="response received")
            notification("turn/completed", threadId=handle, turn=dict(id="turn", status="completed"))
            continue
        method = frame["method"]
        params = frame.get("params", {})
        if method == "initialized":
            continue
        result = {}
        if method == "initialize":
            result = dict(userAgent="octoii_harness/0.172.0 (fixture)")
        elif method == "account/read":
            result = dict(account=dict(type="apiKey"), requiresOpenaiAuth=True)
        elif method == "config/read":
            result = dict(config={})
        elif method == "thread/start":
            assert params["sandbox"] == "workspace-write"
            with open(os.path.join(os.environ["CODEX_HOME"], "fixture-cwd"), "w") as state:
                state.write(params["cwd"])
            handle = "native-{}-{}".format(os.getpid(), frame["id"])
            result = dict(thread=dict(id=handle, cwd=params["cwd"], status=dict(type="idle")))
        elif method in ("thread/read", "thread/resume"):
            with open(os.path.join(os.environ["CODEX_HOME"], "fixture-cwd")) as state:
                cwd = state.read()
            if method == "thread/resume":
                with open(os.path.join(cwd, ".fixture-resume"), "w") as marker:
                    marker.write(params["threadId"])
            result = dict(thread=dict(id=params["threadId"], cwd=cwd, status=dict(type="idle")))
        elif method == "mcpServerStatus/list":
            result = dict(data=[dict(name="octoii", runtimeStatus="connected")], nextCursor=None)
        elif method == "turn/start":
            handle = params["threadId"]
            send(id=frame["id"], result=dict(turn=dict(id="turn", status="inProgress")))
            with open(os.path.join(os.environ["CODEX_HOME"], "fixture-cwd")) as state:
                if os.path.exists(os.path.join(state.read(), ".fixture-question")):
                    send(id=700, method="item/tool/requestUserInput", params=dict(threadId=handle, turnId="turn", questions=[
                        dict(id="choice", question="Continue the fixture?", options=[dict(label="Continue")])
                    ]))
                    continue
            notification("item/agentMessage/delta", threadId=handle, turnId="turn", delta="native output")
            with open(os.path.join(os.environ["CODEX_HOME"], "fixture-cwd")) as state:
                if os.path.exists(os.path.join(state.read(), ".fixture-hold")):
                    continue
            notification("turn/completed", threadId=handle, turn=dict(id="turn", status="completed"))
            continue
        elif method == "turn/interrupt":
            assert params == dict(threadId=handle, turnId="turn")
            send(id=frame["id"], result={})
            notification("turn/completed", threadId=handle, turn=dict(id="turn", status="interrupted"))
            continue
        send(id=frame["id"], result=result)
    elif frame["type"] == "control_request":
        request = frame["request"]["subtype"]
        response = {}
        if request == "initialize":
            response = dict(claude_code_version="2.1.332", current_permission_mode="default",
                            account=dict(apiProvider="firstParty", apiKeySource="ANTHROPIC_API_KEY"))
        elif request == "mcp_set_servers":
            assert list(frame["request"]["servers"]) == ["octoii"]
            response = dict(added=["octoii"], errors={})
        elif request == "mcp_status":
            response = dict(mcpServers=[dict(name="octoii", status="connected")])
        send(type="control_response", response=dict(subtype="success", request_id=frame["request_id"], response=response))
        if request == "interrupt":
            send(type="result", session_id=session, subtype="error_during_execution", is_error=True)
    elif frame["type"] == "user":
        session = frame["session_id"]
        send(type="assistant", session_id=session,
             message=dict(id="m1", content=[dict(type="text", text="native output")]))
        if not os.path.exists(".fixture-hold"):
            send(type="result", session_id=session, subtype="success", is_error=False)
"#;

pub(super) async fn call(runtime: &ProcManager, syscall: Syscall) -> SyscallReply {
    runtime
        .call(&CallerPrincipal::human_root(), syscall)
        .await
        .unwrap()
}

async fn workspace_session(runtime: &ProcManager, path: &Path) -> SessionId {
    let SyscallReply::Workspace(workspace) = call(
        runtime,
        Syscall::WorkspaceRegister {
            path: path.to_owned(),
            id: None,
        },
    )
    .await
    else {
        panic!("expected a registered workspace");
    };
    let SyscallReply::Session(session) = call(
        runtime,
        Syscall::SessionCreate {
            workspace: workspace.id,
            title: "ACP fixture".into(),
        },
    )
    .await
    else {
        panic!("expected a Session");
    };
    session.id
}

pub(super) fn acp_spec(version: u8) -> SpawnRequest {
    SpawnRequest {
        program: "/usr/bin/env".into(),
        args: vec![
            "python3".into(),
            "-c".into(),
            ACP_AGENT.into(),
            version.to_string(),
        ],
        kind: ProcKind::Agent,
        driver: DriverKind::Acp {
            extension_id: "stdio".into(),
        },
        access_mode: AccessMode::Full,
        ..SpawnRequest::default()
    }
}

async fn spawn(runtime: &ProcManager, session: SessionId, version: u8) -> ProcRef {
    let SyscallReply::Spawned(proc) = call(
        runtime,
        Syscall::Spawn {
            session,
            spec: acp_spec(version),
        },
    )
    .await
    else {
        panic!("expected a spawned Proc");
    };
    assert_eq!(proc.state, ProcState::Starting);
    proc.id.to_string().parse().unwrap()
}

#[test]
fn acp_mounts_a_per_instance_gateway_with_session_scoped_access() {
    run_native_fixture(|| async {
        let directory = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let profile = crate::test_profile::init(directory.path()).await.unwrap();
        let runtime = ProcManager::open(
            &profile,
            directory.path().join(octoii_protocol::rpc::SOCKET_NAME),
            None,
        )
        .await
        .unwrap();
        let runtime = Rc::new(runtime);
        let _commands = runtime.start_tool_commands().await.unwrap();
        let session = workspace_session(&runtime, workspace.path()).await;
        let other = workspace_session(&runtime, workspace.path()).await;
        for version in [2, 1] {
            let target = spawn(&runtime, session, version).await;
            wait_idle(&runtime, &target).await;
            let path = workspace.path().join("fixture-tool-token");
            let credential = RpcCredential::Proc(
                ProcToken::parse_env(&std::fs::read_to_string(&path).unwrap()).unwrap(),
            );
            std::fs::remove_file(path).unwrap();
            let principal = runtime.principal(credential.clone()).await.unwrap();
            let SyscallReply::ToolValue { json } = runtime
                .call(
                    &principal,
                    Syscall::ExecuteProc {
                        code: format!(
                            r#"return await tools.session.read({{session:"{session}"}})"#
                        ),
                    },
                )
                .await
                .unwrap()
            else {
                panic!("expected tool output");
            };
            assert!(json.contains("ACP fixture"));
            assert!(matches!(
                runtime
                    .call(
                        &principal,
                        Syscall::ExecuteProc {
                            code: format!(
                                r#"return await tools.session.read({{session:"{other}"}})"#
                            ),
                        }
                    )
                    .await,
                Err(DaemonError::Gate(GateError::Driver(_)))
            ));
            call(
                &runtime,
                Syscall::Stop {
                    target,
                    cascade: Cascade::No,
                },
            )
            .await;
            assert!(matches!(
                runtime
                    .call(
                        &principal,
                        Syscall::ExecuteProc {
                            code: "return 1".into()
                        }
                    )
                    .await,
                Err(DaemonError::Gate(
                    GateError::Unauthorized | GateError::Stopping
                ))
            ));
        }
    });
}

#[test]
fn mailbox_message_and_schedule_dispatch_once_to_the_existing_instance() {
    run_native_fixture(|| async {
        let directory = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let profile = crate::test_profile::init(directory.path()).await.unwrap();
        let runtime = ProcManager::open(
            &profile,
            directory.path().join(octoii_protocol::rpc::SOCKET_NAME),
            None,
        )
        .await
        .unwrap();
        let source = workspace_session(&runtime, workspace.path()).await;
        let destination = workspace_session(&runtime, workspace.path()).await;
        let target = spawn(&runtime, destination, 2).await;
        wait_idle(&runtime, &target).await;
        let SyscallReply::Process(record) = call(
            &runtime,
            Syscall::Get {
                target: target.clone(),
            },
        )
        .await
        else {
            panic!("expected a Proc");
        };
        let id = octoii_core::DispatchId([91; 16]);
        let outbox = Syscall::EnqueueInput {
            source,
            target: target.clone(),
            id,
            text: "durably queued".into(),
        };
        let wake = Syscall::Schedule {
            request: ScheduleRequest::Create {
                schedule: ScheduleSpec {
                    session: destination,
                    host: None,
                    title: "Durable wake".into(),
                    trigger: Trigger::Once {
                        at_ms: runtime.now(),
                    },
                    target: ScheduleTarget::Wake {
                        target: record.instance(),
                        message: None,
                        fresh: false,
                    },
                    policy: Default::default(),
                },
            },
        };
        for (expected, count) in [(&outbox, 3), (&wake, 6)] {
            assert!(matches!(
                call(&runtime, expected.clone()).await,
                SyscallReply::Ack | SyscallReply::Schedule(ScheduleReply::Item(_))
            ));
            tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    runtime.tick_automation().await;
                    runtime.tick().await;
                    if read_entries(&runtime, &target, None)
                        .await
                        .entries
                        .iter()
                        .filter(|(_, entry)| entry.dispatch_id.is_some())
                        .count()
                        == count
                    {
                        break;
                    }
                    sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
            assert!(matches!(
                call(&runtime, expected.clone()).await,
                SyscallReply::Ack | SyscallReply::Schedule(ScheduleReply::Item(_))
            ));
        }
        for _ in 0..12 {
            runtime.tick().await;
            sleep(Duration::from_millis(20)).await;
        }
        let entries: Vec<_> = read_entries(&runtime, &target, None)
            .await
            .entries
            .into_iter()
            .filter(|(_, entry)| entry.dispatch_id.is_some())
            .collect();
        assert_eq!(entries.len(), 6);
        assert_eq!(entries[0].1.dispatch_id, Some(id));
        assert_eq!(entries[1].1.dispatch_id, Some(id));
        assert_eq!(entries[2].1.dispatch_id, Some(id));
        assert_ne!(entries[3].1.dispatch_id, Some(id));
        let SyscallReply::Process(after) = call(&runtime, Syscall::Get { target }).await else {
            panic!("expected a Proc");
        };
        assert_eq!(after.instance(), record.instance());
        assert_eq!(after.spawned_by, record.spawned_by);
    });
}

pub(super) async fn wait_idle(runtime: &ProcManager, target: &ProcRef) {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let SyscallReply::Process(proc) = call(
                runtime,
                Syscall::Get {
                    target: target.clone(),
                },
            )
            .await
            else {
                panic!("expected a Proc");
            };
            match proc.state {
                ProcState::Idle => return,
                ProcState::Starting | ProcState::Running => sleep(POLL).await,
                state => panic!("unexpected ACP Proc state {state:?}"),
            }
        }
    })
    .await
    .unwrap();
}

async fn read_entries(runtime: &ProcManager, target: &ProcRef, after: Option<u64>) -> EntryPage {
    let SyscallReply::Entries(page) = call(
        runtime,
        Syscall::Read {
            target: target.clone(),
            since: after,
            history_lines: 0,
        },
    )
    .await
    else {
        panic!("expected an entry page");
    };
    page
}

async fn proc_record(runtime: &ProcManager, target: &ProcRef) -> ProcRecord {
    let SyscallReply::Process(record) = call(
        runtime,
        Syscall::Get {
            target: target.clone(),
        },
    )
    .await
    else {
        panic!("expected a Proc");
    };
    record
}

async fn next_entry(runtime: &ProcManager, tail: &mut EntryTail) -> EntryFrame {
    tokio::time::timeout(Duration::from_secs(5), tail.next(runtime))
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}

async fn expect_live_message(
    runtime: &ProcManager,
    tail: &mut EntryTail,
    markdown: &str,
) -> (EntryProjection, Vec<(u64, ProcEntry)>) {
    let mut projection = EntryProjection::default();
    let mut committed = Vec::new();
    loop {
        let delta = match next_entry(runtime, tail).await {
            EntryFrame::Live(delta) => delta,
            EntryFrame::Committed { seq, item } if is_user_message(&item) => {
                committed.push((seq, item));
                continue;
            }
            frame => panic!("expected a live delta before its committed response, got {frame:?}"),
        };
        assert_eq!(
            projection.apply_live(delta),
            octoii_core::EntryApply::Updated
        );
        if projection.entries().any(|item| {
                matches!(&item.body, EntryBody::Message { markdown: text, .. } if text == markdown)
            }) {
                return (projection, committed);
            }
    }
}

fn is_user_message(item: &ProcEntry) -> bool {
    matches!(
        item.body,
        EntryBody::Message {
            role: MessageRole::User,
            ..
        }
    )
}

async fn committed_items(
    runtime: &ProcManager,
    tail: &mut EntryTail,
    count: usize,
) -> Vec<(u64, ProcEntry)> {
    let mut got = Vec::new();
    while got.len() < count {
        match next_entry(runtime, tail).await {
            EntryFrame::Live(_) => {}
            EntryFrame::Committed { seq, item } => got.push((seq, item)),
            other => panic!("unexpected entry frame {other:?}"),
        }
    }
    got
}

#[test]
fn acp_stdio_procs_commit_and_reopen_v2_and_v1_runs() {
    run_native_fixture(acp_stdio_round_trip);
}

async fn acp_stdio_round_trip() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let profile = crate::test_profile::init(directory.path()).await.unwrap();
    let socket = directory.path().join(octoii_protocol::rpc::SOCKET_NAME);
    let runtime = ProcManager::open(&profile, socket.clone(), None)
        .await
        .unwrap();
    let mut records = Vec::new();
    for version in [2, 1] {
        let session = workspace_session(&runtime, workspace.path()).await;
        let target = spawn(&runtime, session, version).await;
        wait_idle(&runtime, &target).await;
        let proc = proc_record(&runtime, &target).await;
        let host = CallerPrincipal::human_root();
        let mut live = runtime
            .open_entries(&host, proc.instance(), None)
            .await
            .unwrap();
        let mut committed = Vec::new();
        for run in 0..2 {
            let reply = call(
                &runtime,
                Syscall::Send {
                    target: ProcTarget::Ref(target.clone()),
                    text: "searchable user input".into(),
                    artifacts: vec![],
                    fresh: false,
                    wait: false,
                },
            )
            .await;
            assert_eq!(reply, SyscallReply::Sent(SendReceipt::Queued));
            if run == 0 {
                committed.extend(
                    expect_live_message(&runtime, &mut live, "durable answer")
                        .await
                        .1,
                );
                let mut joined = runtime
                    .open_entries(&host, proc.instance(), None)
                    .await
                    .unwrap();
                expect_live_message(&runtime, &mut joined, "durable answer").await;
            }
            wait_idle(&runtime, &target).await;
        }
        let page = read_entries(&runtime, &target, None).await;
        assert!(!page.cold_gap);
        committed.extend(committed_items(&runtime, &mut live, 6 - committed.len()).await);
        assert_eq!(committed, page.entries);
        assert_eq!(
            page.entries.iter().map(|(seq, _)| *seq).collect::<Vec<_>>(),
            [1, 2, 3, 4, 5, 6]
        );
        assert_eq!(
            read_entries(&runtime, &target, Some(3)).await.entries,
            page.entries[3..]
        );
        for run in page.entries.as_chunks::<3>().0 {
            assert!(is_user_message(&run[0].1));
            assert!(
                matches!(&run[1].1.body, EntryBody::Message { role: MessageRole::Assistant, markdown, .. } if markdown == "durable answer")
            );
            assert_eq!(run[0].1.dispatch_id, run[1].1.dispatch_id);
            assert_eq!(run[0].1.dispatch_id, run[2].1.dispatch_id);
            assert!(run[0].1.dispatch_id.is_some());
        }
        assert_ne!(page.entries[0].1.dispatch_id, page.entries[3].1.dispatch_id);
        records.push((target, page));
    }
    let continuation_source = records[0].0.clone();
    runtime.store.shutdown().await.unwrap();
    drop(runtime);
    let reopened = ProcManager::open(&profile, socket, None).await.unwrap();
    for (target, page) in records {
        assert_eq!(read_entries(&reopened, &target, None).await, page);
        reopened.tick().await;
    }
    let SyscallReply::SessionSearch(reply) = call(
        &reopened,
        Syscall::SessionSearch(octoii_protocol::syscall::SessionSearch {
            query: "DURABLE".into(),
            session_id: None,
            workspace_id: None,
            limit: None,
        }),
    )
    .await
    else {
        panic!("expected entry matches");
    };
    assert_eq!(reply.matches.len(), 4);
    assert_ne!(reply.matches[0].session_id, reply.matches[3].session_id);
    let SyscallReply::SessionSearch(reply) = call(
        &reopened,
        Syscall::SessionSearch(octoii_protocol::syscall::SessionSearch {
            query: "searchable user input".into(),
            session_id: None,
            workspace_id: None,
            limit: None,
        }),
    )
    .await
    else {
        panic!("expected user entry matches")
    };
    assert_eq!(reply.matches.len(), 4);
    let session = proc_record(&reopened, &continuation_source)
        .await
        .session_id;
    let mut spec = acp_spec(2);
    spec.context = ContextMode::Resume {
        from: continuation_source,
    };
    spec.args.push("--echo-prompt".into());
    let SyscallReply::Spawned(continuation) =
        call(&reopened, Syscall::Spawn { session, spec }).await
    else {
        panic!("expected an ACP handoff");
    };
    let continuation: ProcRef = continuation.id.to_string().parse().unwrap();
    wait_idle(&reopened, &continuation).await;
    call(
        &reopened,
        Syscall::Send {
            target: ProcTarget::Ref(continuation.clone()),
            text: "Follow-up task".into(),
            artifacts: vec![],
            fresh: false,
            wait: false,
        },
    )
    .await;
    wait_idle(&reopened, &continuation).await;
    assert!(read_entries(&reopened, &continuation, None).await.entries.iter().any(|(_, entry)| matches!(
        &entry.body, EntryBody::Message { role: octoii_core::MessageRole::Assistant, markdown, .. }
            if markdown.contains("Previous task handoff") && markdown.contains("durable answer") && markdown.contains("Follow-up task")
    )));
}

#[test]
fn entries_replay_once_after_lag_with_credentials_bound_to_the_proc() {
    run_native_fixture(entry_lag_round_trip);
}

async fn entry_lag_round_trip() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let profile = crate::test_profile::init(directory.path()).await.unwrap();
    let socket = directory.path().join(octoii_protocol::rpc::SOCKET_NAME);
    let runtime = Rc::new(
        ProcManager::open(&profile, socket.clone(), None)
            .await
            .unwrap(),
    );
    let session = workspace_session(&runtime, workspace.path()).await;
    let target = spawn(&runtime, session, 2).await;
    wait_idle(&runtime, &target).await;
    let instance = proc_record(&runtime, &target).await.instance();
    let other_session = workspace_session(&runtime, workspace.path()).await;
    let other = spawn(&runtime, other_session, 2).await;
    wait_idle(&runtime, &other).await;
    let other = proc_record(&runtime, &other).await.instance();
    let token = ProcToken::from_bytes([23; 32]);
    runtime.state.clone().bearers.insert(
        digest(&token),
        ProcClaims::pty(instance, session, runtime.now() + 30_000),
    );
    assert!(matches!(
        runtime.principal(RpcCredential::Host([0; 32])).await,
        Err(DaemonError::Unauthorized)
    ));
    let credential = RpcCredential::Proc(token);
    let principal = runtime.principal(credential.clone()).await.unwrap();
    let stale = ProcInstance {
        instance_gen: instance.instance_gen + 1,
        ..instance
    };
    for denied in [other, stale] {
        assert!(matches!(
            runtime.open_entries(&principal, denied, None).await,
            Err(DaemonError::Gate(GateError::Unauthorized))
        ));
    }
    let mut slow = runtime
        .open_entries(&principal, instance, None)
        .await
        .unwrap();
    for prompt in ["first", "overflow"] {
        call(
            &runtime,
            Syscall::Send {
                target: ProcTarget::Ref(target.clone()),
                text: prompt.into(),
                artifacts: vec![],
                fresh: false,
                wait: false,
            },
        )
        .await;
        wait_idle(&runtime, &target).await;
    }
    let page = read_entries(&runtime, &target, None).await;
    assert_eq!(page.entries.len(), 6);
    assert_eq!(committed_items(&runtime, &mut slow, 6).await, page.entries);
    assert_eq!(
        next_entry(&runtime, &mut slow).await,
        EntryFrame::ResyncRequired
    );
    assert!(slow.next(&runtime).await.unwrap().is_none());
    assert!(
        matches!(&page.entries[4].1.body, EntryBody::Message { markdown, .. } if markdown == &"x".repeat(96))
    );

    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let client = octoii_client::client::OctoiiClient::new(socket, credential);
    let serve = async {
        let (stream, _) = listener.accept().await.unwrap();
        let (_closing, receiver) = watch::channel(());
        crate::rpc::dispatch::connection(stream, runtime.clone(), receiver)
            .await
            .unwrap();
    };
    let replay = async {
        let mut resumed = client.observe_entries(instance, Some(3)).await.unwrap();
        for (seq, item) in page.entries.into_iter().skip(3) {
            assert_eq!(
                resumed.next_frame().await.unwrap(),
                Some(EntryFrame::Committed { seq, item })
            );
        }
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(serve, replay);
    })
    .await
    .unwrap();
}

#[test]
fn acp_refuses_unverified_native_subagent_barriers_and_never_replays_pending_input() {
    run_native_fixture(acp_recovery);
}

async fn acp_recovery() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let profile = crate::test_profile::init(directory.path()).await.unwrap();
    let socket = directory.path().join(octoii_protocol::rpc::SOCKET_NAME);
    let runtime = ProcManager::open(&profile, socket.clone(), None)
        .await
        .unwrap();
    let session = workspace_session(&runtime, workspace.path()).await;
    let error = runtime
        .call(
            &CallerPrincipal::human_root(),
            Syscall::Spawn {
                session,
                spec: SpawnRequest {
                    requirements: DriverRequirements {
                        blocks_native_subagents: true,
                        ..DriverRequirements::default()
                    },
                    ..acp_spec(2)
                },
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        DaemonError::Gate(GateError::NativeSubagentsUnverified)
    ));
    let target = spawn(&runtime, session, 2).await;
    wait_idle(&runtime, &target).await;
    call(
        &runtime,
        Syscall::Send {
            target: ProcTarget::Ref(target.clone()),
            text: "hold".into(),
            artifacts: vec![],
            fresh: false,
            wait: false,
        },
    )
    .await;
    let marker = workspace.path().join("prompt-received");
    tokio::time::timeout(Duration::from_secs(10), async {
        while !marker.exists() {
            sleep(POLL).await;
        }
    })
    .await
    .unwrap();
    runtime.store.shutdown().await.unwrap();
    drop(runtime);
    std::fs::remove_file(&marker).unwrap();
    let reopened = ProcManager::open(&profile, socket, None).await.unwrap();
    let SyscallReply::Process(proc) = call(
        &reopened,
        Syscall::Get {
            target: target.clone(),
        },
    )
    .await
    else {
        panic!("expected a Proc");
    };
    assert_eq!(proc.state, ProcState::Unknown);
    let page = read_entries(&reopened, &target, None).await;
    let [(_, input)] = page.entries.as_slice() else {
        panic!("expected only the accepted input")
    };
    assert!(
        matches!(&input.body, EntryBody::Message { role: MessageRole::User, markdown, .. } if markdown == "hold")
    );
    assert!(!marker.exists());
}

#[test]
fn expired_acp_lease_stops_local_execution_without_fencing_other_sessions() {
    run_native_fixture(acp_expired_lease);
}

async fn acp_expired_lease() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let profile = crate::test_profile::init(directory.path()).await.unwrap();
    let runtime = ProcManager::open(
        &profile,
        directory.path().join(octoii_protocol::rpc::SOCKET_NAME),
        None,
    )
    .await
    .unwrap();
    let session = workspace_session(&runtime, workspace.path()).await;
    let target = spawn(&runtime, session, 2).await;
    wait_idle(&runtime, &target).await;
    call(
        &runtime,
        Syscall::Send {
            target: ProcTarget::Ref(target.clone()),
            text: "hold".into(),
            artifacts: vec![],
            fresh: false,
            wait: false,
        },
    )
    .await;
    let marker = workspace.path().join("prompt-received");
    tokio::time::timeout(Duration::from_secs(10), async {
        while !marker.exists() {
            sleep(POLL).await;
        }
    })
    .await
    .unwrap();

    // The native lease clock advances independently of Tokio time.
    sleep(Duration::from_secs(31)).await;
    let request = Syscall::Get { target };
    let error = runtime
        .call(&CallerPrincipal::human_root(), request.clone())
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        DaemonError::Store(octoii_storage::StoreError::EpochFenced(_))
    ));
    let SyscallReply::Process(proc) = call(&runtime, request).await else {
        panic!("expected a Proc");
    };
    assert_eq!(proc.state, ProcState::Unknown);
    assert_ne!(session, workspace_session(&runtime, workspace.path()).await);
}

#[test]
fn direct_native_providers_commit_normalized_entries() {
    run_native_fixture(direct_round_trip);
}

async fn direct_round_trip() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let profile = crate::test_profile::init(directory.path()).await.unwrap();
    let root = profile.directory().canonicalize().unwrap();
    let program = root.join("direct-provider");
    private_file(&program, DIRECT_AGENT, 0o700);
    let socket = root.join(octoii_protocol::rpc::SOCKET_NAME);
    let mut runtime = ProcManager::open(&profile, socket.clone(), None)
        .await
        .unwrap();
    let session = workspace_session(&runtime, workspace.path()).await;
    for (name, provider) in [
        ("codex", DirectProvider::Codex),
        ("claude", DirectProvider::Claude),
    ] {
        let account = root.join("harness").join(name).join("test");
        let credentials = account.join("profile");
        std::fs::create_dir_all(&credentials).unwrap();
        for path in [&account, &credentials] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let config = serde_json::json!({"executable": program, "credential_files": ["auth"] });
        private_file(&account.join("instance.json"), &config.to_string(), 0o600);
        private_file(&credentials.join("auth"), "fixture credential only", 0o600);
        let SyscallReply::Spawned(proc) = call(
            &runtime,
            Syscall::Spawn {
                session,
                spec: SpawnRequest {
                    kind: ProcKind::Agent,
                    driver: DriverKind::Direct { provider },
                    access_mode: AccessMode::Full,
                    account_source: AccountSource::Isolated("test".into()),
                    ..SpawnRequest::default()
                },
            },
        )
        .await
        else {
            panic!("expected a Direct Proc");
        };
        let target = proc.id.to_string().parse().unwrap();
        wait_idle(&runtime, &target).await;
        let mut live = runtime
            .open_entries(&CallerPrincipal::human_root(), proc.instance(), None)
            .await
            .unwrap();
        call(
            &runtime,
            Syscall::Send {
                target: ProcTarget::Ref(target.clone()),
                text: "fixture request".into(),
                artifacts: vec![],
                fresh: false,
                wait: false,
            },
        )
        .await;
        let (_, mut committed) = expect_live_message(&runtime, &mut live, "native output").await;
        wait_idle(&runtime, &target).await;
        let page = read_entries(&runtime, &target, None).await;
        committed.extend(committed_items(&runtime, &mut live, 3 - committed.len()).await);
        assert_eq!(committed, page.entries);
        assert!(
            matches!(&page.entries[1].1.body, EntryBody::Message { markdown, .. } if markdown == "native output")
        );
        assert_eq!(page.entries.len(), 3);
        let record = proc_record(&runtime, &target).await;
        let binding = record.provider_binding.unwrap();
        assert_eq!(binding.last_clean_seq, 3);
        assert!(!binding.tainted);
        let handle = binding.native_session_id.unwrap();
        drop(live);
        runtime.store.shutdown().await.unwrap();
        drop(runtime);
        runtime = ProcManager::open(&profile, socket.clone(), None)
            .await
            .unwrap();

        let resume = SpawnRequest {
            kind: ProcKind::Agent,
            driver: DriverKind::Direct { provider },
            access_mode: AccessMode::Full,
            account_source: AccountSource::Isolated("test".into()),
            context: ContextMode::Resume {
                from: target.clone(),
            },
            ..SpawnRequest::default()
        };
        let SyscallReply::Spawned(resumed) = call(
            &runtime,
            Syscall::Spawn {
                session,
                spec: resume.clone(),
            },
        )
        .await
        else {
            panic!("expected a resumed Proc");
        };
        let resumed: ProcRef = resumed.id.to_string().parse().unwrap();
        wait_idle(&runtime, &resumed).await;
        let marker = workspace.path().join(".fixture-resume");
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), handle);
        assert!(
            proc_record(&runtime, &target)
                .await
                .provider_binding
                .unwrap()
                .tainted
        );
        std::fs::remove_file(&marker).unwrap();

        let SyscallReply::Spawned(handed_off) = call(
            &runtime,
            Syscall::Spawn {
                session,
                spec: resume,
            },
        )
        .await
        else {
            panic!("expected a handoff Proc");
        };
        let handed_off: ProcRef = handed_off.id.to_string().parse().unwrap();
        wait_idle(&runtime, &handed_off).await;
        assert!(!marker.exists());
        assert!(matches!(
            &read_entries(&runtime, &handed_off, None).await.entries[0].1.body,
            EntryBody::Checkpoint { summary, .. } if summary.contains("fixture request") && summary.contains("native output")
        ));

        let held = workspace.path().join(".fixture-hold");
        std::fs::write(&held, []).unwrap();
        let before = read_entries(&runtime, &handed_off, None).await;
        let record = proc_record(&runtime, &handed_off).await;
        let mut live = runtime
            .open_entries(
                &CallerPrincipal::human_root(),
                record.instance(),
                before.entries.last().map(|(seq, _)| *seq),
            )
            .await
            .unwrap();
        assert_eq!(
            call(
                &runtime,
                Syscall::Send {
                    target: ProcTarget::Ref(handed_off.clone()),
                    text: "wake interruption fixture".into(),
                    artifacts: vec![],
                    fresh: false,
                    wait: false,
                }
            )
            .await,
            SyscallReply::Sent(SendReceipt::Queued)
        );
        expect_live_message(&runtime, &mut live, "native output").await;
        runtime.recover_network(true, Duration::ZERO).await;
        let interrupted = proc_record(&runtime, &handed_off).await;
        assert_eq!(interrupted.state, ProcState::Unknown);
        assert!(interrupted.provider_binding.unwrap().tainted);
        let interrupted_log = read_entries(&runtime, &handed_off, None).await;
        assert_eq!(
            &interrupted_log.entries[..before.entries.len()],
            &before.entries
        );
        let [(_, input)] = &interrupted_log.entries[before.entries.len()..] else {
            panic!("expected the admitted input")
        };
        assert!(
            matches!(&input.body, EntryBody::Message { role: MessageRole::User, markdown, .. } if markdown == "wake interruption fixture")
        );

        let before = proc_record(&runtime, &resumed).await;
        let instance = before.instance();
        let last_seq = read_entries(&runtime, &resumed, None)
            .await
            .entries
            .last()
            .map(|(seq, _)| *seq);
        let mut live = runtime
            .open_entries(&CallerPrincipal::human_root(), instance, last_seq)
            .await
            .unwrap();
        live.track_turn();
        assert_eq!(
            call(
                &runtime,
                Syscall::Send {
                    target: ProcTarget::Exact(instance),
                    text: "Composer interruption fixture".into(),
                    artifacts: vec![],
                    fresh: false,
                    wait: false,
                }
            )
            .await,
            SyscallReply::Sent(SendReceipt::Queued),
        );
        let EntryFrame::ActiveTurn(Some(dispatch)) = next_entry(&runtime, &mut live).await else {
            panic!("expected a cancellable Direct dispatch");
        };
        expect_live_message(&runtime, &mut live, "native output").await;
        assert_eq!(
            runtime
                .call(
                    &CallerPrincipal::human_root(),
                    Syscall::CancelTurn {
                        target: instance,
                        dispatch
                    }
                )
                .await
                .unwrap(),
            SyscallReply::Ack,
        );
        wait_idle(&runtime, &resumed).await;
        let cancelled = proc_record(&runtime, &resumed).await;
        assert_eq!(cancelled.instance(), instance);
        assert_eq!(cancelled.provider_binding, before.provider_binding);
        assert!(
            read_entries(&runtime, &resumed, last_seq)
                .await
                .entries
                .iter()
                .any(|(_, item)| {
                    item.dispatch_id == Some(dispatch)
                        && matches!(
                            item.body,
                            EntryBody::Status(octoii_core::StatusEntry::Notice {
                                kind: NoticeKind::Cancelled,
                                ..
                            })
                        )
                })
        );
        std::fs::remove_file(held).unwrap();
        send_builtin(&runtime, &resumed).await;
        assert_eq!(proc_record(&runtime, &resumed).await.instance(), instance);
        if provider == DirectProvider::Codex {
            let marker = workspace.path().join(".fixture-question");
            std::fs::write(&marker, []).unwrap();
            let after = read_entries(&runtime, &resumed, None)
                .await
                .entries
                .last()
                .map(|(seq, _)| *seq);
            call(
                &runtime,
                Syscall::Send {
                    target: ProcTarget::Exact(instance),
                    text: "Question fixture".into(),
                    artifacts: vec![],
                    fresh: false,
                    wait: false,
                },
            )
            .await;
            let request_id = tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if let ProcState::Blocked {
                        reason: BlockReason::Question { request_id },
                        ..
                    } = runtime.kernel.proc(instance).unwrap().state
                    {
                        break request_id;
                    }
                    sleep(POLL).await;
                }
            })
            .await
            .expect("provider never blocked for the question");
            assert_eq!(
                call(
                    &runtime,
                    Syscall::RespondInteraction {
                        request_id,
                        response: octoii_protocol::interaction::InteractionReply::Option(
                            "Continue".into()
                        ),
                    }
                )
                .await,
                SyscallReply::Ack
            );
            tokio::time::timeout(Duration::from_secs(5), async {
                while matches!(
                    runtime.kernel.proc(instance).unwrap().state,
                    ProcState::Blocked { .. }
                ) {
                    sleep(POLL).await;
                }
            })
            .await
            .expect("provider question was not resolved");
            wait_idle(&runtime, &resumed).await;
            let page = read_entries(&runtime, &resumed, after).await;
            assert!(page.entries.iter().any(|(_, item)| matches!(&item.body,
                EntryBody::Action(ProcAction::Command { exit_code: Some(3), output_tail: Some(tail), .. })
                if tail.lines().count() == 40 && tail.starts_with("row 5\n") && tail.ends_with("row 44\n")
            )));
            assert!(page.entries.iter().any(|(_, item)| matches!(&item.body,
                EntryBody::Message { markdown, .. } if markdown == "response received"
            )));
            std::fs::remove_file(marker).unwrap();
        }
    }
}

fn private_file(path: &Path, text: &str, mode: u32) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[test]
fn builtin_rewind_changes_only_the_selected_proc_context() {
    run_native_fixture(builtin_round_trip);
}

#[test]
fn composer_attachments_require_host_authority_and_dispatch_exact_session_artifacts() {
    run_native_fixture(async || {
        use octoii_ai::{
            drivers as provider_drivers,
            models::{Host, Provider},
        };
        use octoii_protocol::attachments::ComposerAttachment;
        use octoii_runtime::llm::{Credential, CredentialStore, Credentials, MockTransport};

        let directory = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let profile = crate::test_profile::init(directory.path()).await.unwrap();
        let socket = directory.path().join(octoii_protocol::rpc::SOCKET_NAME);
        let catalogue = octoii_ai::catalogue::bundled();
        let model = catalogue
            .iter()
            .find(|model| model.provider == "openai" && model.reads_images && model.reads_files)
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
        let transport = Arc::new(MockTransport::default());
        transport.responses.lock().unwrap().push_back(vec![
            bytes::Bytes::from_static(b"data: {\"type\":\"response.completed\",\"response\":{\"id\":\"attachment-turn\",\"status\":\"completed\",\"output\":[]}}\n\n")
        ]);
        let models = Arc::new(Models::new(
            Host {
                credentials,
                transport: transport.clone(),
                new_id: Arc::new(|| "fixture".into()),
                clock: Arc::new(|| 0),
            },
            vec![Provider::of(Arc::new(provider_drivers::OPENAI))],
            catalogue,
        ));
        let runtime = Rc::new(
            ProcManager::open(&profile, socket.clone(), Some((models, model)))
                .await
                .unwrap(),
        );
        let session = workspace_session(&runtime, workspace.path()).await;
        let other_session = workspace_session(&runtime, workspace.path()).await;
        let target =
            spawn_builtin(&runtime, session, WorkMode::Execute, AccessMode::Ask, &[]).await;
        let instance = proc_record(&runtime, &target).await.instance();
        let image = b"\x89PNG\r\n\x1a\n";
        let text = b"nonpublic fixture text";
        let attachments = vec![
            ComposerAttachment::new("selected.png".into(), image.to_vec()).unwrap(),
            ComposerAttachment::new("selected.txt".into(), text.to_vec()).unwrap(),
        ];
        assert!(!format!("{attachments:?}").contains("selected"));
        let client = OctoiiClient::new(
            socket.clone(),
            RpcCredential::Host(crate::test_profile::load_host(&profile).unwrap()),
        );
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();

        let (_closing, closing) = watch::channel(());
        let daemon = tokio::task::spawn_local({
            let runtime = runtime.clone();
            async move {
                loop {
                    let (stream, _) = listener.accept().await.unwrap();
                    tokio::task::spawn_local(crate::rpc::dispatch::connection(
                        stream,
                        runtime.clone(),
                        closing.clone(),
                    ));
                }
            }
        });

        let invalid = OctoiiClient::new(socket, RpcCredential::Host([0; 32]));
        let managed = proc_client(&runtime, instance);
        assert!(matches!(
            invalid.send_with_attachments(instance, String::new(), attachments.clone()).await,
            Err(RpcClientError::Remote(error)) if matches!(*error, octoii_protocol::rpc::RpcError::Unauthorized)
        ));
        assert!(matches!(
            managed.send_with_attachments(instance, String::new(), attachments.clone()).await,
            Err(RpcClientError::Remote(error)) if matches!(*error, octoii_protocol::rpc::RpcError::Gate(GateError::Unauthorized))
        ));
        let stale = ProcInstance {
            instance_gen: instance.instance_gen + 1,
            ..instance
        };
        assert!(matches!(
            client.send_with_attachments(stale, String::new(), attachments.clone()).await,
            Err(RpcClientError::Remote(error)) if matches!(*error, octoii_protocol::rpc::RpcError::Gate(GateError::StaleInstance))
        ));
        let forged = serde_json::from_value(serde_json::json!({
            "name": "/private/unauthorized.txt",
            "bytes": [65],
        }))
        .unwrap();
        assert!(matches!(
            client.send_with_attachments(instance, String::new(), vec![attachments[0].clone(), forged]).await,
            Err(RpcClientError::Remote(error)) if matches!(*error, octoii_protocol::rpc::RpcError::Gate(GateError::InvalidRequest(_)))
        ));
        assert!(matches!(
            client.send_with_attachments(instance, "x".repeat(drivers::MAX_PROMPT_BYTES + 1), attachments.clone()).await,
            Err(RpcClientError::Remote(error)) if matches!(*error, octoii_protocol::rpc::RpcError::Gate(GateError::InvalidRequest(_)))
        ));
        assert!(transport.requests.lock().unwrap().is_empty());
        let image_digest = *blake3::hash(image).as_bytes();
        assert!(
            runtime
                .state
                .clone()
                .store
                .artifact_manifest(session, image_digest, false)
                .await
                .unwrap()
                .is_none()
        );

        assert_eq!(
            client
                .send_with_attachments(instance, String::new(), attachments)
                .await
                .unwrap(),
            SendReceipt::Queued
        );
        wait_idle(&runtime, &target).await;
        let entries = read_entries(&runtime, &target, None).await;
        let transcript = format!("{entries:?}");
        let EntryBody::Message {
            role: MessageRole::User,
            markdown,
            attachments,
        } = &entries.entries[0].1.body
        else {
            panic!("expected the committed attachment-only User message");
        };
        assert!(markdown.is_empty());
        assert_eq!(attachments.len(), 2);
        for (link, (name, content)) in attachments.iter().zip([
            ("selected.png", image.as_slice()),
            ("selected.txt", text.as_slice()),
        ]) {
            assert!(link.is_valid_for(session));
            assert_eq!(link.title, name);
            assert!(link.content.matches_bytes(content));
        }
        assert!(!transcript.contains("nonpublic fixture text"));
        {
            let requests = transport.requests.lock().unwrap();
            let [request] = requests.as_slice() else {
                panic!("expected one provider request");
            };
            let body = std::str::from_utf8(request.body()).unwrap();
            assert!(body.contains("data:image/png;base64,iVBORw0KGgo="));
            assert!(
                body.contains("nonpublic fixture text")
                    || body.contains("data:text/plain;base64,bm9ucHVibGljIGZpeHR1cmUgdGV4dA==")
            );
        }
        let state = runtime.state.clone();
        for content in [image.as_slice(), text.as_slice()] {
            let digest = *blake3::hash(content).as_bytes();
            let manifest = state
                .store
                .artifact_manifest(session, digest, false)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(manifest.owner, instance);
            assert_eq!(
                state
                    .store
                    .artifact_bytes(manifest.pointer)
                    .await
                    .unwrap()
                    .as_deref(),
                Some(content)
            );
            assert!(
                state
                    .store
                    .artifact_manifest(other_session, digest, false)
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        daemon.abort();
    });
}

async fn builtin_round_trip() {
    use futures_util::{StreamExt, future::BoxFuture, stream};
    use octoii_ai::{
        drivers,
        models::{Host, Models, Provider},
        transport::{Body, Transport, TransportError},
    };
    use octoii_runtime::llm::{Credential, CredentialStore, Credentials, MockTransport};
    use std::sync::Arc;
    const PROMPT_TOKENS: u64 = 50_000;
    const HOLD: &str = "Hold the response for cancellation";
    const PARTIAL: &str = "Unfinished model output";

    struct HoldResponse(Arc<MockTransport>);

    impl Transport for HoldResponse {
        fn send(
            &self,
            request: http::Request<bytes::Bytes>,
        ) -> BoxFuture<'static, std::result::Result<http::Response<Body>, TransportError>> {
            if !String::from_utf8_lossy(request.body()).contains(HOLD) {
                return self.0.send(request);
            }
            let frames = [
                serde_json::json!({"type":"response.output_item.added","output_index":0,
                    "item":{"type":"message","id":"message","role":"assistant","content":[]}}),
                serde_json::json!({"type":"response.output_text.delta","output_index":0,"delta":PARTIAL}),
            ]
            .map(|frame| Ok(bytes::Bytes::from(format!("data: {frame}\n\n"))));
            let body: Body = Box::pin(stream::iter(frames).chain(stream::pending()));
            Box::pin(async {
                Ok(http::Response::builder()
                    .header("content-type", "text/event-stream")
                    .body(body)
                    .unwrap())
            })
        }
    }

    let directory = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let profile = crate::test_profile::init(directory.path()).await.unwrap();
    let catalogue = octoii_ai::catalogue::bundled();
    let model = catalogue
        .iter()
        .find(|model| model.provider == "openai")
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
    let transport = Arc::new(MockTransport::default());
    let long_answer = vec!["bounded continuity text"; 1000].join(" ");
    let tool_call = serde_json::json!({
        "type": "function_call",
        "id": "tool",
        "call_id": "lookup-session",
        "name": "execute",
        "arguments": serde_json::json!({"code": "return (await tools.session.list()).Sessions.length;"}).to_string(),
    });
    transport.responses.lock().unwrap().push_back(vec![
            bytes::Bytes::from(format!("data: {}\n\ndata: {}\n\ndata: {}\n\n",
                serde_json::json!({"type": "response.output_item.added", "output_index": 0, "item": tool_call}),
                serde_json::json!({"type": "response.output_item.done", "output_index": 0, "item": tool_call}),
                serde_json::json!({"type": "response.completed", "response": {"id": "turn-with-tool", "status": "completed", "output": [tool_call]}})
            )),
        ]);
    for answer in [
        "first answer",
        "second answer",
        "sibling answer",
        "after rewind",
        "sibling follow-up",
        "child prior context",
        "child fresh answer",
        &long_answer,
        "answer after cancellation",
    ] {
        let message = serde_json::json!({
            "type":"message","id":"message","role":"assistant","content":[{"type":"output_text","text":answer}]
        });
        let frames = [
                serde_json::json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"message","role":"assistant","content":[]}}),
                serde_json::json!({"type":"response.output_text.delta","output_index":0,"delta":answer}),
                serde_json::json!({"type":"response.output_item.done","output_index":0,"item":message}),
                serde_json::json!({"type":"response.completed","response":{"id":"reply","status":"completed","output":[message],"usage":{"input_tokens":PROMPT_TOKENS,"output_tokens":10}}}),
            ].into_iter().map(|frame| bytes::Bytes::from(format!("data: {frame}\n\n"))).collect();
        transport.responses.lock().unwrap().push_back(frames);
    }
    let models = Arc::new(Models::new(
        Host {
            credentials,
            transport: Arc::new(HoldResponse(transport.clone())),
            new_id: Arc::new(|| "fixture".into()),
            clock: Arc::new(|| 1000),
        },
        vec![Provider::of(Arc::new(drivers::OPENAI))],
        catalogue,
    ));
    let runtime = Rc::new(
        ProcManager::open(
            &profile,
            directory.path().join(octoii_protocol::rpc::SOCKET_NAME),
            Some((models.clone(), model)),
        )
        .await
        .unwrap(),
    );
    let _commands = runtime.start_tool_commands().await.unwrap();
    let session = workspace_session(&runtime, workspace.path()).await;
    let first = spawn_builtin(
        &runtime,
        session,
        WorkMode::Execute,
        AccessMode::Ask,
        &[Capability::Spawn, Capability::SendInput],
    )
    .await;
    let sibling = spawn_builtin(&runtime, session, WorkMode::Plan, AccessMode::ReadOnly, &[]).await;
    let first_record = proc_record(&runtime, &first).await;
    let first_instance = first_record.instance();
    let listener = tokio::net::UnixListener::bind(&runtime.socket).unwrap();
    let server = {
        let runtime = Rc::clone(&runtime);

        tokio::task::spawn_local(async move {
            let (_keep_open, closing) = watch::channel(());
            while let Ok((stream, _)) = listener.accept().await {
                tokio::task::spawn_local(crate::rpc::dispatch::connection(
                    stream,
                    runtime.clone(),
                    closing.clone(),
                ));
            }
        })
    };
    let host_client = OctoiiClient::new(
        runtime.socket.clone(),
        RpcCredential::Host(crate::test_profile::load_host(&profile).unwrap()),
    );
    let managed = proc_client(&runtime, first_instance);
    assert!(matches!(
        managed.model(first_instance, None).await,
        Err(RpcClientError::Remote(error)) if matches!(*error, octoii_protocol::rpc::RpcError::Unauthorized)
    ));
    let human = CallerPrincipal::human_root();
    let available = host_client
        .model(first_instance, None)
        .await
        .unwrap()
        .unwrap();
    let choice = available
        .choices
        .iter()
        .find(|choice| {
            choice.reference != available.selected.reference
                && !choice.efforts.is_empty()
                && models
                    .model(&choice.reference)
                    .is_some_and(|model| model.context_length.is_some())
        })
        .expect("the authorized OpenAI directory has another configurable model");
    let selected = ModelSelection {
        reference: choice.reference.clone(),
        effort: choice.efforts.last().copied(),
    };
    assert!(matches!(
        managed.model(first_instance, Some(selected.clone())).await,
        Err(RpcClientError::Remote(error)) if matches!(*error, octoii_protocol::rpc::RpcError::Unauthorized)
    ));
    let cross_provider = ModelSelection {
        reference: "anthropic/claude-sonnet-4".into(),
        effort: None,
    };
    assert!(matches!(
        runtime
            .call(
                &human,
                Syscall::SelectModel {
                    target: first_instance,
                    selection: cross_provider
                }
            )
            .await,
        Err(DaemonError::Gate(GateError::InvalidRequest(_)))
    ));
    let sibling_record = proc_record(&runtime, &sibling).await;
    assert_eq!(
        (sibling_record.work_mode, sibling_record.access_mode),
        (WorkMode::Plan, AccessMode::ReadOnly)
    );
    let stale = ProcInstance {
        instance_gen: first_instance.instance_gen + 1,
        ..first_instance
    };
    assert!(matches!(
        runtime
            .call(
                &human,
                Syscall::SelectModel {
                    target: stale,
                    selection: selected.clone()
                }
            )
            .await,
        Err(DaemonError::Gate(GateError::StaleInstance))
    ));
    let model_info = host_client
        .model(first_instance, Some(selected.clone()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(model_info.selected, selected);
    assert_eq!(model_info.context_percent, None);
    assert!(matches!(
        runtime
            .call(
                &human,
                Syscall::Send {
                    target: ProcTarget::Exact(stale),
                    text: "stale composer input".into(),
                    artifacts: vec![],
                    fresh: false,
                    wait: false,
                }
            )
            .await,
        Err(DaemonError::Gate(GateError::StaleInstance))
    ));
    assert!(matches!(
        runtime
            .call(
                &human,
                Syscall::ConfigureExact {
                    target: stale,
                    work_mode: first_record.work_mode,
                    access_mode: AccessMode::Full,
                }
            )
            .await,
        Err(DaemonError::Gate(GateError::StaleInstance))
    ));
    let configure = |work_mode, access_mode| Syscall::ConfigureExact {
        target: first_instance,
        work_mode,
        access_mode,
    };
    assert_eq!(
        call(&runtime, configure(WorkMode::Plan, AccessMode::ReadOnly)).await,
        SyscallReply::Ack
    );
    {
        let now = runtime.now();
        let state = runtime.state.clone();
        let stored = state.store.load_kernel(state.kernel.host()).await.unwrap();
        let plan = stored.proc(first_instance).unwrap();
        assert_eq!(
            (plan.work_mode, plan.access_mode),
            (WorkMode::Plan, AccessMode::ReadOnly)
        );
        assert_eq!(
            stored.policy(first_instance).unwrap().clone(),
            state.kernel.policy(first_instance).unwrap()
        );
        let mut claims = ProcClaims::pty(first_instance, session, now + 1000);
        claims.capabilities.insert(Capability::WriteArtifact);
        let agent = CallerPrincipal::from_proc_claims(claims);
        assert_eq!(
            state
                .kernel
                .authorize(&agent, Operation::WriteArtifact(session), now),
            Err(GateError::Unauthorized)
        );
    }
    let mut live = runtime
        .open_entries(&CallerPrincipal::human_root(), first_instance, None)
        .await
        .unwrap();
    assert_eq!(
        call(
            &runtime,
            Syscall::Send {
                target: ProcTarget::Exact(first_instance),
                text: "fixture prompt".into(),
                artifacts: vec![],
                fresh: false,
                wait: false,
            }
        )
        .await,
        SyscallReply::Sent(SendReceipt::Queued)
    );
    assert!(matches!(
        runtime
            .call(
                &human,
                Syscall::SelectModel {
                    target: first_instance,
                    selection: selected.clone()
                }
            )
            .await,
        Err(DaemonError::Gate(GateError::InvalidTransition))
    ));
    assert!(matches!(
        runtime
            .call(&human, configure(WorkMode::Execute, AccessMode::Full))
            .await,
        Err(DaemonError::Gate(GateError::InvalidTransition))
    ));
    let (mut projection, mut committed) =
        expect_live_message(&runtime, &mut live, "first answer").await;
    wait_idle(&runtime, &first).await;
    let info = host_client
        .model(first_instance, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(info.selected, selected);
    let context_length = models
        .model(&selected.reference)
        .unwrap()
        .context_length
        .unwrap();
    assert_eq!(
        info.context_percent,
        Some((PROMPT_TOKENS * 100 / context_length).min(100) as u8)
    );
    assert_eq!(
        call(&runtime, configure(WorkMode::Execute, AccessMode::Full)).await,
        SyscallReply::Ack
    );
    let first_record = proc_record(&runtime, &first).await;
    assert_eq!(
        (
            first_record.instance(),
            first_record.work_mode,
            first_record.access_mode
        ),
        (first_instance, WorkMode::Execute, AccessMode::Full)
    );
    let page = read_entries(&runtime, &first, None).await;
    committed
        .extend(committed_items(&runtime, &mut live, page.entries.len() - committed.len()).await);
    assert_eq!(committed, page.entries);
    for (source_seq, item) in page.entries.iter().cloned() {
        projection.apply_committed(
            EntryPosition {
                source_seq,
                entry_offset: 0,
            },
            item,
        );
    }
    assert_eq!(
        projection.into_entries().collect::<Vec<_>>(),
        page.entries
            .iter()
            .map(|(_, item)| item.clone())
            .collect::<Vec<_>>()
    );
    let checkpoint = page.entries.last().unwrap().0;
    send_builtin(&runtime, &first).await;
    send_builtin(&runtime, &sibling).await;
    let sibling_before = read_entries(&runtime, &sibling, None).await;
    assert_eq!(
        call(
            &runtime,
            Syscall::RewindBuiltin {
                target: first.clone(),
                checkpoint
            }
        )
        .await,
        SyscallReply::Ack
    );
    assert_eq!(read_entries(&runtime, &sibling, None).await, sibling_before);
    send_builtin(&runtime, &first).await;
    send_builtin(&runtime, &sibling).await;
    let parent = {
        let state = runtime.state.clone();
        CallerPrincipal::from_proc_claims(
            state
                .kernel
                .proc_claims(first_instance, runtime.now() + 60_000)
                .unwrap(),
        )
    };
    let SyscallReply::Spawned(child) = runtime
        .call(
            &parent,
            Syscall::Spawn {
                session,
                spec: SpawnRequest {
                    kind: ProcKind::Agent,
                    driver: DriverKind::Builtin,
                    ..SpawnRequest::default()
                },
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected a managed child");
    };
    let child_ref: ProcRef = child.id.to_string().parse().unwrap();
    wait_idle(&runtime, &child_ref).await;
    send_builtin(&runtime, &child_ref).await;
    let before = read_entries(&runtime, &child_ref, None).await;
    let count = runtime.state.clone().kernel.snapshot().processes.len();
    assert_eq!(
        runtime
            .call(
                &parent,
                Syscall::Send {
                    target: ProcTarget::Exact(child.instance()),
                    text: "Independent task".into(),
                    artifacts: vec![],
                    fresh: true,
                    wait: false,
                }
            )
            .await
            .unwrap(),
        SyscallReply::Sent(SendReceipt::Queued)
    );
    {
        let state = runtime.state.clone();
        let stored = state.store.load_kernel(state.kernel.host()).await.unwrap();
        assert!(
            stored
                .proc(child.instance())
                .unwrap()
                .provider_binding
                .as_ref()
                .unwrap()
                .tainted
        );
        assert_eq!(stored.snapshot().processes.len(), count);
    }
    wait_idle(&runtime, &child_ref).await;
    let after = read_entries(&runtime, &child_ref, None).await;
    assert_eq!(before.entries, after.entries[..before.entries.len()]);
    assert!(matches!(
        &after.entries[before.entries.len()].1.body,
        EntryBody::Checkpoint { summary, covers_up_to_seq }
            if summary.is_empty() && *covers_up_to_seq == before.entries.last().unwrap().0
    ));
    assert_eq!(
        proc_record(&runtime, &child_ref).await.instance(),
        child.instance()
    );
    send_builtin(&runtime, &child_ref).await;
    let compacted = read_entries(&runtime, &child_ref, None).await;
    let (checkpoint, entry) = compacted.entries.last().unwrap();
    assert!(matches!(
        &entry.body,
        EntryBody::Checkpoint { summary, covers_up_to_seq }
            if summary.len() <= 16 * 1024 && *covers_up_to_seq == checkpoint - 1
    ));
    assert!(compacted.entries.iter().any(|(_, entry)| matches!(
        &entry.body, EntryBody::Message { markdown, .. } if markdown == &long_answer
    )));
    let SyscallReply::Spawned(fork) = call(
        &runtime,
        Syscall::Spawn {
            session,
            spec: SpawnRequest {
                kind: ProcKind::Agent,
                driver: DriverKind::Builtin,
                context: ContextMode::Fork {
                    from: child_ref.clone(),
                    at_seq: Some(before.entries.last().unwrap().0),
                },
                ..SpawnRequest::default()
            },
        },
    )
    .await
    else {
        panic!("expected a Builtin fork");
    };
    let fork: ProcRef = fork.id.to_string().parse().unwrap();
    wait_idle(&runtime, &fork).await;
    assert!(matches!(
        &read_entries(&runtime, &fork, None).await.entries[0].1.body,
        EntryBody::Checkpoint { summary, .. }
            if summary.contains("child prior context") && !summary.contains("child fresh answer")
    ));
    let prior = read_entries(&runtime, &first, None).await;
    let last_seq = prior.entries.last().map(|(seq, _)| *seq);
    let prior_record = proc_record(&runtime, &first).await;
    let mut feed = host_client
        .observe_entries(first_instance, last_seq)
        .await
        .unwrap();
    async fn next_frame(feed: &mut octoii_client::client::EntryFeed) -> EntryFrame {
        tokio::time::timeout(Duration::from_secs(5), feed.next_frame())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
    }
    let mut previous = None;
    for _ in 0..2 {
        assert_eq!(
            host_client.send(first_instance, HOLD.into()).await.unwrap(),
            SendReceipt::Queued,
        );
        let dispatch = loop {
            match next_frame(&mut feed).await {
                EntryFrame::ActiveTurn(Some(dispatch)) => break dispatch,
                EntryFrame::Committed { item, .. } if is_user_message(&item) => {}
                frame => panic!("expected exact live dispatch, got {frame:?}"),
            }
        };
        loop {
            match next_frame(&mut feed).await {
                EntryFrame::Committed { item, .. } if is_user_message(&item) => {}
                EntryFrame::Live(delta) if matches!(delta.update, octoii_core::EntryPatch::Append { ref text, .. } if text == PARTIAL) =>
                {
                    break;
                }
                frame => panic!("expected provisional output, got {frame:?}"),
            }
        }
        assert!(matches!(
            managed.cancel_turn(first_instance, dispatch).await,
            Err(RpcClientError::Remote(error)) if matches!(*error, octoii_protocol::rpc::RpcError::Unauthorized)
        ));
        if let Some(stale_dispatch) = previous {
            assert!(matches!(
                host_client.cancel_turn(first_instance, stale_dispatch).await,
                Err(RpcClientError::Remote(error))
                    if matches!(*error, octoii_protocol::rpc::RpcError::Gate(GateError::InvalidTransition))
            ));
        }
        host_client
            .cancel_turn(first_instance, dispatch)
            .await
            .unwrap();
        wait_idle(&runtime, &first).await;
        let closed = proc_record(&runtime, &first).await;
        assert_eq!(closed.instance(), first_instance);
        assert_eq!(closed.provider_binding, prior_record.provider_binding);
        let page = read_entries(&runtime, &first, last_seq).await;
        let entry = &page.entries.last().unwrap().1;
        assert_eq!(entry.dispatch_id, Some(dispatch));
        assert!(matches!(
            &entry.body,
            EntryBody::Status(octoii_core::StatusEntry::Notice {
                kind: NoticeKind::Cancelled,
                ..
            })
        ));
        assert!(
            page.entries
                .iter()
                .all(|(_, item)| is_user_message(item) || matches!(item.body, EntryBody::Status(_)))
        );
        loop {
            match next_frame(&mut feed).await {
                EntryFrame::ActiveTurn(None) | EntryFrame::ResyncRequired => break,
                EntryFrame::Live(_) => {}
                EntryFrame::Committed { item, .. } if is_user_message(&item) => {}
                frame => panic!("expected the active dispatch to clear, got {frame:?}"),
            }
        }
        feed = host_client
            .observe_entries(first_instance, page.entries.last().map(|(seq, _)| *seq))
            .await
            .unwrap();
        previous = Some(dispatch);
    }
    send_builtin(&runtime, &first).await;
    assert!(read_entries(&runtime, &first, last_seq).await.entries.iter().any(|(_, entry)| {
        matches!(&entry.body, EntryBody::Message { markdown, .. } if markdown == "answer after cancellation")
    }));
    server.abort();
    let requests = transport.requests.lock().unwrap();
    let first = serde_json::from_slice::<serde_json::Value>(requests[0].body()).unwrap();
    let intended = models.model(&selected.reference).unwrap();
    assert_eq!(first["model"], intended.id);
    assert_eq!(
        first["reasoning"]["effort"],
        serde_json::to_value(selected.effort).unwrap()
    );
    let tool_request: serde_json::Value = serde_json::from_slice(requests[1].body()).unwrap();
    let tool_result = tool_request["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["call_id"] == "lookup-session" && item["type"] == "function_call_output")
        .expect("model received the session lookup reply");
    let value: serde_json::Value =
        serde_json::from_str(tool_result["output"].as_str().unwrap()).unwrap();
    assert_eq!(value["value"], 1);
    let after_rewind = std::str::from_utf8(requests[4].body()).unwrap();
    let sibling_follow_up = std::str::from_utf8(requests[5].body()).unwrap();
    assert!(after_rewind.contains("first answer"));
    assert!(!after_rewind.contains("second answer"));
    assert!(sibling_follow_up.contains("sibling answer"));
    let fresh = requests
        .iter()
        .map(|request| std::str::from_utf8(request.body()).unwrap())
        .find(|request| request.contains("Independent task"))
        .unwrap();
    assert!(!fresh.contains("child prior context"));
}

fn proc_client(runtime: &ProcManager, target: ProcInstance) -> OctoiiClient {
    let state = runtime.state.clone();
    let token = ProcToken::from_bytes(rand::random());
    let claims = state
        .kernel
        .proc_claims(target, runtime.now() + 60_000)
        .unwrap();
    state.bearers.insert(digest(&token), claims);
    OctoiiClient::new(runtime.socket.clone(), RpcCredential::Proc(token))
}

async fn spawn_builtin(
    runtime: &ProcManager,
    session: SessionId,
    work_mode: WorkMode,
    access_mode: AccessMode,
    grants: &[Capability],
) -> ProcRef {
    let SyscallReply::Spawned(proc) = call(
        runtime,
        Syscall::Spawn {
            session,
            spec: SpawnRequest {
                kind: ProcKind::Agent,
                driver: DriverKind::Builtin,
                work_mode,
                access_mode,
                granted_caps: grants.iter().copied().collect(),
                requirements: DriverRequirements {
                    blocks_native_subagents: true,
                    ..Default::default()
                },
                ..SpawnRequest::default()
            },
        },
    )
    .await
    else {
        panic!("expected a Builtin Proc");
    };
    let target = proc.id.to_string().parse().unwrap();
    wait_idle(runtime, &target).await;
    target
}

async fn send_builtin(runtime: &ProcManager, target: &ProcRef) {
    call(
        runtime,
        Syscall::Send {
            target: ProcTarget::Ref(target.clone()),
            text: "fixture prompt".into(),
            artifacts: vec![],
            fresh: false,
            wait: false,
        },
    )
    .await;
    wait_idle(runtime, target).await;
}

#[test]
fn wait_pins_the_dispatched_turn_and_send_preserves_a_blocked_ticket() {
    run_native_fixture(|| {
        Box::pin(async {
            let dir = tempfile::tempdir().unwrap();
            let workspace = tempfile::tempdir().unwrap();
            let profile = crate::test_profile::init(dir.path()).await.unwrap();
            let runtime = ProcManager::open(
                &profile,
                dir.path().join(octoii_protocol::rpc::SOCKET_NAME),
                None,
            )
            .await
            .unwrap();
            let session = workspace_session(&runtime, workspace.path()).await;
            let target = spawn(&runtime, session, 2).await;
            wait_idle(&runtime, &target).await;
            let principal = CallerPrincipal::human_root();
            let send = || Syscall::Send {
                target: ProcTarget::Ref(target.clone()),
                text: "explicit turn".into(),
                artifacts: Vec::new(),
                fresh: false,
                wait: true,
            };
            let result = tokio::time::timeout(Duration::from_secs(8), async {
                let result = runtime.call(&principal, send());
                tokio::pin!(result);
                loop {
                    tokio::select! {
                        result = &mut result => break result,
                        () = sleep(POLL) => runtime.tick().await,
                    }
                }
            })
            .await
            .unwrap()
            .unwrap();
            let SyscallReply::Waited(waited) = result else {
                panic!("missing turn completion");
            };
            let turn = waited.turn.unwrap();
            assert_eq!(turn.outcome, NoticeKind::Completed);
            let entries = read_entries(&runtime, &target, None).await;
            assert!(
                entries
                    .entries
                    .iter()
                    .all(|(_, entry)| entry.dispatch_id == Some(turn.dispatch))
            );

            let instance = waited.processes[0].instance();
            ExecContext::clone(&runtime.state)
                .transition(
                    instance,
                    ProcState::Blocked {
                        reason: octoii_core::BlockReason::Approval {
                            approval_id: "exact-ticket".into(),
                        },
                        summary: "waiting".into(),
                    },
                    runtime.now(),
                )
                .await
                .unwrap();
            assert!(matches!(
                runtime.call(&principal, send()).await,
                Err(DaemonError::Gate(GateError::ProcBlocked { ticket_id: Some(ticket) }))
                    if ticket == "exact-ticket"
            ));
            assert_eq!(read_entries(&runtime, &target, None).await, entries);
        })
    });
}
