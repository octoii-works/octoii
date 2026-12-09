#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::{io, time::Duration};

use octoii_term::{PtySize, TermSpawnSpec, process::PtyProcess};
use tokio::{
    net::{UnixListener, UnixStream},
    sync::{mpsc, oneshot},
    task::JoinHandle,
    time::{sleep, timeout},
};
use {
    octoii_client::transport::{read_frame, write_frame},
    octoii_protocol::rpc::{EntryFrame, RpcCall, RpcFrame, RpcRequest},
};
use {
    octoii_core::{
        AccessMode, DriverKind, EntryBody, EntryId, EntryKey, HostId, MessageRole, ProcEntry,
        ProcId, ProcKind, ProcRecord, ProcState, ProcWait, RunId, SendReceipt, SessionId, WorkMode,
    },
    octoii_protocol::syscall::{Syscall, SyscallReply},
};

const CLI: &str = env!("CARGO_BIN_EXE_octoii");
const WAIT: Duration = Duration::from_secs(12);
const HISTORY: &str = "NATIVE_HISTORY_SENTINEL";
const INPUT: &str = "an explicit ordinary reply";

fn fixture_proc(state: ProcState) -> ProcRecord {
    ProcRecord {
        id: ProcId([1; 16]),
        instance_gen: 4,
        display_ref: "p1".into(),
        name: None,
        depth: 0,
        budget: Default::default(),
        isolation: Default::default(),
        session_id: SessionId([2; 16]),
        kind: ProcKind::Agent,
        spawned_by: None,
        host: HostId([3; 32]),
        driver: DriverKind::Builtin,
        provider_binding: None,
        account_source: Default::default(),
        access_mode: AccessMode::Full,
        work_mode: WorkMode::Execute,
        state,
        cwd_hint: String::new(),
        created_ms: 1,
        exited_ms: None,
    }
}

struct Fixture {
    directory: tempfile::TempDir,
    listener: UnixListener,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir_in("/tmp").unwrap();
        let listener = UnixListener::bind(directory.path().join("p.sock")).unwrap();
        Self {
            directory,
            listener,
        }
    }

    fn cli(&self) -> TermSpawnSpec {
        let mut spec = TermSpawnSpec::new(CLI);
        spec.env.insert("TERM".into(), "xterm-256color".into());
        spec.env.insert(
            "OCTOII_SOCK".into(),
            self.listener
                .local_addr()
                .unwrap()
                .as_pathname()
                .unwrap()
                .into(),
        );
        spec.env
            .insert("OCTOII_TOKEN".into(), "07".repeat(32).into());
        spec.args = [
            "--data-dir",
            self.directory.path().to_str().unwrap(),
            "proc",
            "watch",
            "p1",
        ]
        .into_iter()
        .map(Into::into)
        .collect();
        spec.size = PtySize { cols: 96, rows: 24 };
        spec
    }

    fn serve_listen(
        self,
        interactive: bool,
        input: mpsc::Sender<String>,
        mut finished: oneshot::Receiver<()>,
    ) -> JoinHandle<()> {
        tokio::spawn(async move {
            let _directory = self.directory;
            let proc = fixture_proc(ProcState::Idle);
            let mut feed: Option<UnixStream> = None;
            loop {
                tokio::select! {
                    stream = self.listener.accept() => {
                        let (mut stream, _) = stream.unwrap();
                        let request: RpcRequest = read_frame(&mut stream).await.unwrap();
                        assert!(request.is_current());
                        let response = match request.call {
                            RpcCall::Syscall(call) => match *call {
                                Syscall::Get { .. } => SyscallReply::Process(proc.clone()),
                                Syscall::List { session } if interactive => {
                                    assert_eq!(session, Some(proc.session_id));
                                    SyscallReply::Processes(vec![proc.clone()])
                                }
                                Syscall::Send { target, text, .. } if interactive => {
                                    assert_eq!(target, octoii_core::ProcTarget::Exact(proc.instance()));
                                    input.send(text).await.unwrap();
                                    SyscallReply::Sent(SendReceipt::Queued)
                                }
                                _ => panic!("unexpected companion syscall"),
                            },
                            RpcCall::ObserveEntries { target, after } => {
                                assert_eq!(target, proc.instance());
                                assert_eq!(after, None);
                                write_frame(&mut stream, &RpcFrame::syscall(Ok(SyscallReply::Ack))).await.unwrap();
                                let item = ProcEntry {
                                    key: EntryKey { run_id: RunId("r1".into()), entry_id: EntryId("m1".into()) },
                                    dispatch_id: None,
                                    revision: 1,
                                    timestamp_ms: None,
                                    body: EntryBody::Message {
                                        role: MessageRole::Assistant,
                                        markdown: format!("{HISTORY}\n\n:::metrics\nCount | 42 | success\n:::\n\n\u{1b}]52;c;fake\u{7}\u{9b}2J"),
                                        attachments: Vec::new(),
                                    },
                                };
                                write_frame(&mut stream, &RpcFrame::Entry(Box::new(EntryFrame::Committed { seq: 1, item }))).await.unwrap();
                                if !interactive {
                                    write_frame(&mut stream, &RpcFrame::Entry(Box::new(EntryFrame::Ended))).await.unwrap();
                                    return;
                                }
                                feed = Some(stream);
                                continue;
                            }
                            _ => panic!("unexpected companion request"),
                        };
                        write_frame(&mut stream, &RpcFrame::syscall(Ok(response))).await.unwrap();
                    }
                    _ = &mut finished => {
                        let mut feed = feed.take().expect("observing the structured Proc");
                        write_frame(&mut feed, &RpcFrame::Entry(Box::new(EntryFrame::Ended))).await.unwrap();
                        return;
                    }
                }
            }
        })
    }
}

fn drain_pty(pty: &PtyProcess, output: &mut Vec<u8>) {
    let mut bytes = [0; 4096];
    for _ in 0..64 {
        match pty.read_output(&mut bytes) {
            Ok(0) => break,
            Ok(count) => output.extend_from_slice(&bytes[..count]),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) => panic!("read terminal output: {error}"),
        }
    }
}

fn contains(output: &[u8], needle: &[u8]) -> bool {
    output.windows(needle.len()).any(|window| window == needle)
}

#[tokio::test]
async fn inline_preserves_the_main_screen_and_requires_explicit_send() {
    let fixture = Fixture::new();
    let (input, mut received) = mpsc::channel(2);
    let (finish, finished) = oneshot::channel();
    let mut child = PtyProcess::spawn(&fixture.cli()).unwrap();
    let server = fixture.serve_listen(true, input, finished);
    let mut output = Vec::new();
    timeout(WAIT, async {
        let mut reported_cursor = false;
        while !contains(&output, HISTORY.as_bytes()) {
            drain_pty(&child, &mut output);
            if !reported_cursor && contains(&output, b"\x1b[6n") {
                child.write_input(b"\x1b[22;1R").unwrap();
                reported_cursor = true;
            }
            assert!(
                child.is_alive().unwrap(),
                "companion exited: {}",
                String::from_utf8_lossy(&output)
            );
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("committed entry appears in terminal history");
    let keys = format!("{INPUT}\r");
    assert_eq!(child.write_input(keys.as_bytes()).unwrap(), keys.len());
    timeout(WAIT, async {
        let offset = output.len();
        loop {
            drain_pty(&child, &mut output);
            assert!(
                received.try_recv().is_err(),
                "plain Enter dispatched the prepared draft"
            );
            if contains(&output[offset..], b"confirm this draft") {
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "explicit confirmation was not shown: {}",
            String::from_utf8_lossy(&output)
        )
    });
    child.write_input(b"\x13").unwrap();
    let sent = timeout(WAIT, async {
        loop {
            drain_pty(&child, &mut output);
            if let Ok(sent) = received.try_recv() {
                return sent;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("Ctrl+S did not send: {}", String::from_utf8_lossy(&output)));
    assert_eq!(sent, INPUT);
    finish.send(()).unwrap();
    timeout(WAIT, server).await.unwrap().unwrap();
    timeout(WAIT, async {
        loop {
            drain_pty(&child, &mut output);
            if let Some(exit) = child.try_wait().unwrap() {
                assert_eq!(exit.code, Some(0), "{}", String::from_utf8_lossy(&output));
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Inline footer restored the terminal and exited");
    for escape in [
        b"\x1b[?1049h".as_slice(),
        b"\x1b[?1049l",
        b"\x1b[?1000h",
        b"\x1b]52;c;fake",
    ] {
        assert!(
            !contains(&output, escape),
            "unexpected control sequence: {escape:?}"
        );
    }
    assert_eq!(
        output
            .windows(HISTORY.len())
            .filter(|bytes| *bytes == HISTORY.as_bytes())
            .count(),
        1
    );
}

#[tokio::test]
async fn redirected_companion_is_ndjson_without_terminal_controls() {
    let fixture = Fixture::new();
    let spec = fixture.cli();
    let (input, _) = mpsc::channel(1);
    let (_finish, finished) = oneshot::channel();
    let server = fixture.serve_listen(false, input, finished);
    let output = timeout(
        WAIT,
        tokio::process::Command::new(CLI)
            .env_clear()
            .envs(spec.env)
            .args(spec.args)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    let text = String::from_utf8(output.stdout).unwrap();
    let line = text.strip_suffix('\n').unwrap();
    assert!(line.chars().all(|ch| !ch.is_control()));
    let event: serde_json::Value = serde_json::from_str(line).unwrap();
    assert_eq!(event["seq"], 1);
    assert!(line.contains(HISTORY));
    timeout(WAIT, server).await.unwrap().unwrap();
}

#[tokio::test]
async fn proc_send_uses_exit_two_for_exact_blocked_ticket() {
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let socket = directory.path().join("proc.sock");
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    let serve = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request: RpcRequest = read_frame(&mut stream).await.unwrap();
        assert!(request.is_current());
        assert!(matches!(
            request.call,
            RpcCall::Syscall(call) if matches!(*call, Syscall::Send { wait: true, .. })
        ));
        write_frame(
            &mut stream,
            &RpcFrame::syscall(Err(octoii_core::GateError::ProcBlocked {
                ticket_id: Some("approval-fixture".into()),
            }
            .into())),
        )
        .await
        .unwrap();
    };
    let run = async {
        let output = tokio::process::Command::new(env!("CARGO_BIN_EXE_octoii"))
            .env("OCTOII_SOCK", &socket)
            .env("OCTOII_TOKEN", "31".repeat(32))
            .args(["proc", "send", "reviewer", "--wait", "--json", "next"])
            .output()
            .await
            .unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["ProcBlocked"]["ticket_id"], "approval-fixture");
        assert!(!output.stderr.contains(&27));
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(serve, run);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn proc_wait_returns_a_waiting_parent_without_a_blocked_ticket() {
    let fixture = Fixture::new();
    let socket = fixture.listener.local_addr().unwrap();
    let pending_children = [ProcId([8; 16])].into();
    let reply = ProcWait {
        processes: vec![fixture_proc(ProcState::Waiting { pending_children })],
        turn: None,
    };
    let serve = async {
        let (mut stream, _) = fixture.listener.accept().await.unwrap();
        let request: RpcRequest = read_frame(&mut stream).await.unwrap();
        assert!(request.is_current());
        assert!(matches!(
            request.call,
            RpcCall::Syscall(call) if matches!(*call, Syscall::Wait { .. })
        ));
        write_frame(
            &mut stream,
            &RpcFrame::syscall(Ok(SyscallReply::Waited(reply.clone()))),
        )
        .await
        .unwrap();
    };
    let run = async {
        let output = tokio::process::Command::new(CLI)
            .env("OCTOII_SOCK", socket.as_pathname().unwrap())
            .env("OCTOII_TOKEN", "31".repeat(32))
            .args(["proc", "wait", "p1", "--json"])
            .kill_on_drop(true)
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(output.stderr.is_empty());
        assert_eq!(
            serde_json::from_slice::<ProcWait>(&output.stdout).unwrap(),
            reply
        );
    };
    timeout(WAIT, async { tokio::join!(serve, run) })
        .await
        .unwrap();
}

#[tokio::test]
async fn watch_reports_the_protocol_storage_fence() {
    use octoii_protocol::{
        rpc::RpcError,
        storage::{FenceState, HlcTimestamp, StorageError},
    };

    let fixture = Fixture::new();
    let spec = fixture.cli();
    let server = tokio::spawn(async move {
        let (mut stream, _) = fixture.listener.accept().await.unwrap();
        let request: RpcRequest = read_frame(&mut stream).await.unwrap();
        assert!(request.is_current());
        assert!(matches!(
            request.call,
            RpcCall::Syscall(call) if matches!(*call, Syscall::Get { .. })
        ));
        write_frame(
            &mut stream,
            &RpcFrame::syscall(Err(RpcError::Store(StorageError::EpochFenced(
                FenceState::Held {
                    holder: HostId([0x25; 32]),
                    epoch: 3,
                    expires_hlc: HlcTimestamp {
                        physical_ms: 10,
                        logical: 0,
                        node_id: 1,
                    },
                },
            )))),
        )
        .await
        .unwrap();
    });
    let output = timeout(
        WAIT,
        tokio::process::Command::new(CLI)
            .args(spec.args)
            .arg("--json")
            .envs(spec.env)
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    server.await.unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("lease fenced"), "{error}");
}
