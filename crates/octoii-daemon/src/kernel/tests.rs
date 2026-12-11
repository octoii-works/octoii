use std::time::Duration;

use super::*;
use octoii_core::{
    AccessMode, DeliveryMode, ExitReason, FsScope, GrantBudget, GrantClaims, GrantId, GrantScope,
    GrepQuery, KernelErrorCode, KernelEventKind, MAX_ARTIFACT_BYTES, MAX_QUEUE_TEXT_BYTES, MAX_SESSION_QUEUE_ITEMS,
    NetScope, ParentExitPolicy, ProcId, ProcIo, PtySize, QueueItemId, QueueItemStatus,
    SessionStatus, StopSignal,
};
use octoii_protocol::{
    ProcStateView, SendProcMessageRequest, SpawnProcRequest,
};
use octoii_runtime::{Clock, LocalNode};

#[tokio::test]
async fn artifact_put_quota_dedup_corruption_detection_and_restart_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let node = LocalNode::open(dir.path().join("node")).unwrap();
    let clock = Clock::fixed(42_000);
    let kernel = Microkernel::new(node.clone(), clock.clone()).unwrap();

    let scope = FsScope::empty(dir.path().to_path_buf()).unwrap();
    let sess_a = match kernel
        .dispatch(
            true,
            &[],
            RpcCall::SessionCreate {
                title: "a".to_string(),
                fs_scope: scope.clone(),
                tags: vec![],
            },
        )
        .await
        .unwrap()
        .reply
    {
        RpcReply::Session(s) => s,
        other => panic!("unexpected reply: {other:?}"),
    };
    let sess_b = match kernel
        .dispatch(
            true,
            &[],
            RpcCall::SessionCreate {
                title: "b".to_string(),
                fs_scope: scope,
                tags: vec![],
            },
        )
        .await
        .unwrap()
        .reply
    {
        RpcReply::Session(s) => s,
        other => panic!("unexpected reply: {other:?}"),
    };

    // 1. Deleted session rejects ArtifactPut with EPERM, missing session returns ENOENT.
    kernel
        .dispatch(
            true,
            &[],
            RpcCall::SessionUpdateState {
                session_id: sess_b.id,
                expected_rev: 1,
                status: SessionStatus::Deleted,
            },
        )
        .await
        .unwrap();
    let err_deleted = kernel
        .dispatch(
            true,
            &[],
            RpcCall::ArtifactPut {
                session_id: sess_b.id,
                mime: "text/plain".to_string(),
                name: None,
                bytes: b"hi".to_vec(),
                idempotency_key: None,
            },
        )
        .await
        .map(|o| o.reply)
        .unwrap_err();
    assert_eq!(err_deleted.code, KernelErrorCode::Eperm);

    let err_missing = kernel
        .dispatch(
            true,
            &[],
            RpcCall::ArtifactPut {
                session_id: SessionId([0x99; 16]),
                mime: "text/plain".to_string(),
                name: None,
                bytes: b"hi".to_vec(),
                idempotency_key: None,
            },
        )
        .await
        .map(|o| o.reply)
        .unwrap_err();
    assert_eq!(err_missing.code, KernelErrorCode::Enoent);

    // 2. Fill 32 MiB session quota with 16 distinct 2 MiB chunks; 17th fails with ENOSPC,
    //    while re-uploading an existing chunk still deduplicates cleanly!
    let mut last_meta = None;
    for i in 0u8..16 {
        let chunk = vec![i; MAX_ARTIFACT_BYTES];
        let meta = match kernel
            .dispatch(
                true,
                &[],
                RpcCall::ArtifactPut {
                    session_id: sess_a.id,
                    mime: "application/octet-stream".to_string(),
                    name: Some(format!("chunk-{i}.bin")),
                    bytes: chunk,
                    idempotency_key: Some(format!("idem-{i}")),
                },
            )
            .await
            .unwrap()
            .reply
        {
            RpcReply::ArtifactMeta(m) => m,
            other => panic!("unexpected reply: {other:?}"),
        };
        last_meta = Some(meta);
    }
    let quota_err = kernel
        .dispatch(
            true,
            &[],
            RpcCall::ArtifactPut {
                session_id: sess_a.id,
                mime: "application/octet-stream".to_string(),
                name: None,
                bytes: vec![0xff; 1],
                idempotency_key: None,
            },
        )
        .await
        .map(|o| o.reply)
        .unwrap_err();
    assert_eq!(quota_err.code, KernelErrorCode::Enospc);

    // Same content (without idempotency_key) still deduplicates at full quota.
    let dedup_meta = match kernel
        .dispatch(
            true,
            &[],
            RpcCall::ArtifactPut {
                session_id: sess_a.id,
                mime: "application/octet-stream".to_string(),
                name: Some("different-name".to_string()),
                bytes: vec![15u8; MAX_ARTIFACT_BYTES],
                idempotency_key: None,
            },
        )
        .await
        .unwrap()
        .reply
    {
        RpcReply::ArtifactMeta(m) => m,
        other => panic!("unexpected reply: {other:?}"),
    };
    assert_eq!(Some(dedup_meta), last_meta);

    // 3. Idempotency key returns cached ArtifactMeta.
    let idem_meta = match kernel
        .dispatch(
            true,
            &[],
            RpcCall::ArtifactPut {
                session_id: sess_a.id,
                mime: "text/plain".to_string(),
                name: None,
                bytes: b"ignored".to_vec(),
                idempotency_key: Some("idem-0".to_string()),
            },
        )
        .await
        .unwrap()
        .reply
    {
        RpcReply::ArtifactMeta(m) => m,
        other => panic!("unexpected reply: {other:?}"),
    };
    assert_eq!(idem_meta.size_bytes, MAX_ARTIFACT_BYTES as u64);

    // 4. Restart kernel and verify metadata recovery + secondary blake3 corruption detection.
    let target_hash = idem_meta.hash_hex.clone();
    drop(kernel);
    let restarted = Microkernel::new(node.clone(), clock).unwrap();
    let listed = match restarted
        .dispatch(true, &[], RpcCall::ArtifactList { session_id: sess_a.id })
        .await
        .unwrap()
        .reply
    {
        RpcReply::Artifacts(list) => list,
        other => panic!("unexpected reply: {other:?}"),
    };
    assert_eq!(listed.len(), 16);

    // Read-only grant cannot call ArtifactPut.
    let ro_actor = ActorId([0x77; 32]);
    let ro_grant = SignedGrant::sign(
        GrantClaims {
            id: GrantId([0x31; 16]),
            issuer: node.root_actor(),
            subject: ro_actor,
            parent_grant_id: None,
            caps: Caps::READ,
            scope: GrantScope {
                sessions: Some([sess_a.id].into_iter().collect()),
                allowed_nodes: Some([node.node_id()].into_iter().collect()),
                max_access: AccessMode::ReadOnly,
                net_scope: NetScope::None,
                fs_scope: None,
                allowed_secrets: Default::default(),
            },
            budget: GrantBudget::default(),
            issued_ms: 40_000,
            expires_ms: Some(90_000),
        },
        node.signer(),
    )
    .unwrap();
    let perm_err = restarted
        .dispatch(
            false,
            &[ro_grant],
            RpcCall::ArtifactPut {
                session_id: sess_a.id,
                mime: "text/plain".to_string(),
                name: None,
                bytes: b"x".to_vec(),
                idempotency_key: None,
            },
        )
        .await
        .map(|o| o.reply)
        .unwrap_err();
    assert_eq!(perm_err.code, KernelErrorCode::Eperm);

    // Corrupt the .blob on disk and verify ArtifactGet returns EINTERNAL.
    let blob_path = node
        .storage_dir()
        .join("artifacts")
        .join(format!("{target_hash}.blob"));
    std::fs::write(&blob_path, vec![0xee; MAX_ARTIFACT_BYTES]).unwrap();
    let corrupt_err = restarted
        .dispatch(
            true,
            &[],
            RpcCall::ArtifactGet {
                session_id: sess_a.id,
                hash_hex: target_hash,
            },
        )
        .await
        .map(|o| o.reply)
        .unwrap_err();
    assert_eq!(corrupt_err.code, KernelErrorCode::Einternal);
}

#[test]
fn can_deliver_to_pty_respects_alt_screen_osc7501_idle_and_mode_2004() {
    let dir = tempfile::tempdir().unwrap();
    let node = LocalNode::open(dir.path().join("node")).unwrap();
    let kernel = Microkernel::new(node, Clock::fixed(10_000)).unwrap();

    let p1 = ProcId([0xaa; 16]);
    let p_unregistered = ProcId([0xbb; 16]);

    // Unregistered/sandboxed proc defaults to (allowed=true, bracketed_paste=false).
    assert_eq!(kernel.can_deliver_to_pty(p_unregistered), (true, false));

    let _ = kernel.runtime().register_pty(p1, "0.0.1");
    assert_eq!(kernel.can_deliver_to_pty(p1), (true, false));

    // Enter Alt-Screen (?1049h) -> paused!
    let _ = kernel.runtime().feed_pty_output(p1, b"\x1b[?1049h", 100);
    assert_eq!(kernel.can_deliver_to_pty(p1), (false, false));

    // Enable Mode 2004 (?2004h) while in Alt-Screen -> still paused, bracketed_paste=true.
    let _ = kernel.runtime().feed_pty_output(p1, b"\x1b[?2004h", 101);
    assert_eq!(kernel.can_deliver_to_pty(p1), (false, true));

    // Explicit OSC 7501 state=idle allows delivery even inside Alt-Screen!
    let _ = kernel
        .runtime()
        .feed_pty_output(p1, b"\x1b]7501;state=idle\x07", 102);
    assert_eq!(kernel.can_deliver_to_pty(p1), (true, true));

    // Moving back to OSC 7501 state=working pauses delivery again in Alt-Screen.
    let _ = kernel
        .runtime()
        .feed_pty_output(p1, b"\x1b]7501;state=working\x07", 103);
    assert_eq!(kernel.can_deliver_to_pty(p1), (false, true));

    // Exiting Alt-Screen (?1049l) unblocks delivery while keeping Mode 2004 enabled.
    let _ = kernel.runtime().feed_pty_output(p1, b"\x1b[?1049l", 104);
    assert_eq!(kernel.can_deliver_to_pty(p1), (true, true));

    // Disabling Mode 2004 (?2004l) clears bracketed_paste.
    let _ = kernel.runtime().feed_pty_output(p1, b"\x1b[?2004l", 105);
    assert_eq!(kernel.can_deliver_to_pty(p1), (true, false));
}

#[tokio::test]
async fn proc_send_enforces_limits_sanitization_auth_and_cancel_clear_states() {
    let dir = tempfile::tempdir().unwrap();
    let node = LocalNode::open(dir.path().join("node")).unwrap();
    let kernel = Microkernel::new(node.clone(), Clock::fixed(50_000)).unwrap();

    let scope = FsScope::empty(dir.path().to_path_buf()).unwrap();
    let sess = match kernel
        .dispatch(
            true,
            &[],
            RpcCall::SessionCreate {
                title: "q-test".to_string(),
                fs_scope: scope,
                tags: vec![],
            },
        )
        .await
        .unwrap()
        .reply
    {
        RpcReply::Session(s) => s,
        other => panic!("unexpected reply: {other:?}"),
    };

    // 1. Oversized text (> MAX_QUEUE_TEXT_BYTES) returns ENOSPC.
    let err_big = kernel
        .dispatch(
            true,
            &[],
            RpcCall::ProcSend(SendProcMessageRequest {
                session_id: sess.id,
                target: None,
                text: "x".repeat(MAX_QUEUE_TEXT_BYTES + 1),
                mode: DeliveryMode::Enqueue,
                idempotency_key: None,
                attribute_sender: false,
            }),
        )
        .await
        .map(|o| o.reply)
        .unwrap_err();
    assert_eq!(err_big.code, KernelErrorCode::Enospc);

    // 2. Text that becomes empty after sanitization returns EPERM.
    let err_empty = kernel
        .dispatch(
            true,
            &[],
            RpcCall::ProcSend(SendProcMessageRequest {
                session_id: sess.id,
                target: None,
                text: "\x1b[31m\x1b]7901;evil\x07\x00".to_string(),
                mode: DeliveryMode::Enqueue,
                idempotency_key: None,
                attribute_sender: false,
            }),
        )
        .await
        .map(|o| o.reply)
        .unwrap_err();
    assert_eq!(err_empty.code, KernelErrorCode::Eperm);

    // 3. Read-only grant cannot send/cancel/clear, but can list.
    let ro_grant = SignedGrant::sign(
        GrantClaims {
            id: GrantId([0x61; 16]),
            issuer: node.root_actor(),
            subject: ActorId([0x62; 32]),
            parent_grant_id: None,
            caps: Caps::READ,
            scope: GrantScope {
                sessions: Some([sess.id].into_iter().collect()),
                allowed_nodes: Some([node.node_id()].into_iter().collect()),
                max_access: AccessMode::ReadOnly,
                net_scope: NetScope::None,
                fs_scope: None,
                allowed_secrets: Default::default(),
            },
            budget: GrantBudget::default(),
            issued_ms: 40_000,
            expires_ms: Some(90_000),
        },
        node.signer(),
    )
    .unwrap();

    let err_ro = kernel
        .dispatch(
            false,
            std::slice::from_ref(&ro_grant),
            RpcCall::ProcSend(SendProcMessageRequest {
                session_id: sess.id,
                target: None,
                text: "blocked".to_string(),
                mode: DeliveryMode::Enqueue,
                idempotency_key: None,
                attribute_sender: false,
            }),
        )
        .await
        .map(|o| o.reply)
        .unwrap_err();
    assert_eq!(err_ro.code, KernelErrorCode::Eperm);

    // 4. Fill MAX_SESSION_QUEUE_ITEMS (256); 257th Enqueue fails with ENOSPC,
    //    while Coalesce still merges up to MAX_QUEUE_TEXT_BYTES.
    for i in 0..MAX_SESSION_QUEUE_ITEMS {
        kernel
            .dispatch(
                true,
                &[],
                RpcCall::ProcSend(SendProcMessageRequest {
                    session_id: sess.id,
                    target: None,
                    text: format!("msg-{i}"),
                    mode: DeliveryMode::Enqueue,
                    idempotency_key: None,
                    attribute_sender: false,
                }),
            )
            .await
            .unwrap();
    }
    let err_full = kernel
        .dispatch(
            true,
            &[],
            RpcCall::ProcSend(SendProcMessageRequest {
                session_id: sess.id,
                target: None,
                text: "overflow".to_string(),
                mode: DeliveryMode::Enqueue,
                idempotency_key: None,
                attribute_sender: false,
            }),
        )
        .await
        .map(|o| o.reply)
        .unwrap_err();
    assert_eq!(err_full.code, KernelErrorCode::Enospc);

    // Coalesce overflowing MAX_QUEUE_TEXT_BYTES returns ENOSPC.
    let err_coalesce_big = kernel
        .dispatch(
            true,
            &[],
            RpcCall::ProcSend(SendProcMessageRequest {
                session_id: sess.id,
                target: None,
                text: "a".repeat(MAX_QUEUE_TEXT_BYTES),
                mode: DeliveryMode::Coalesce,
                idempotency_key: None,
                attribute_sender: false,
            }),
        )
        .await
        .map(|o| o.reply)
        .unwrap_err();
    assert_eq!(err_coalesce_big.code, KernelErrorCode::Enospc);

    let list_reply = kernel
        .dispatch(
            false,
            &[ro_grant],
            RpcCall::QueueList {
                session_id: sess.id,
                target: None,
                pending_only: true,
            },
        )
        .await
        .unwrap()
        .reply;
    let items = match list_reply {
        RpcReply::QueueItems(v) => v,
        other => panic!("unexpected reply: {other:?}"),
    };
    assert_eq!(items.len(), MAX_SESSION_QUEUE_ITEMS);

    // Cancel one item -> second cancel returns EBUSY, unknown id returns ENOENT.
    let cancelled = match kernel
        .dispatch(
            true,
            &[],
            RpcCall::QueueCancel {
                session_id: sess.id,
                item_id: items[0].id,
            },
        )
        .await
        .unwrap()
        .reply
    {
        RpcReply::QueueItem(i) => i,
        other => panic!("unexpected reply: {other:?}"),
    };
    assert_eq!(cancelled.status, QueueItemStatus::Cancelled);

    let err_busy = kernel
        .dispatch(
            true,
            &[],
            RpcCall::QueueCancel {
                session_id: sess.id,
                item_id: items[0].id,
            },
        )
        .await
        .map(|o| o.reply)
        .unwrap_err();
    assert_eq!(err_busy.code, KernelErrorCode::Ebusy);

    let err_missing = kernel
        .dispatch(
            true,
            &[],
            RpcCall::QueueCancel {
                session_id: sess.id,
                item_id: QueueItemId([0xfe; 16]),
            },
        )
        .await
        .map(|o| o.reply)
        .unwrap_err();
    assert_eq!(err_missing.code, KernelErrorCode::Enoent);

    // Clear remaining 255 items.
    let cleared = match kernel
        .dispatch(
            true,
            &[],
            RpcCall::QueueClear {
                session_id: sess.id,
                target: None,
            },
        )
        .await
        .unwrap()
        .reply
    {
        RpcReply::ClearedCount(c) => c,
        other => panic!("unexpected reply: {other:?}"),
    };
    assert_eq!(cleared as usize, MAX_SESSION_QUEUE_ITEMS - 1);
}

#[tokio::test]
async fn e2e_pipe_proc_raw_bytes_stdin_close_stderr_eof_events_and_vault_env() {
    use octoii_client::OctoiiClient;
    use octoii_core::{FsScope, MountMode, VerifiedMount};

    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();

    let node = LocalNode::open(root.join("node")).unwrap();
    let daemon = crate::Daemon::start_with_clock(node, Clock::fixed(60_000))
        .await
        .unwrap();
    let client = OctoiiClient::connect(daemon.socket_path()).await.unwrap();

    let mount = VerifiedMount::new(ws.clone(), 1, 1, MountMode::ReadWrite).unwrap();
    let fs_scope = FsScope::new(ws.clone(), vec![mount]).unwrap();
    let session = client
        .session_create("pipe-e2e", fs_scope, vec![])
        .await
        .unwrap();

    // Reserved env keys cannot be forged by caller.
    for reserved in ["OCTOII_VAULT_PROXY", "OSC7577_TOKEN", "OSC7901_TOKEN"] {
        let err = client
            .proc_spawn(SpawnProcRequest {
                session_id: session.id,
                program: "/bin/sh".into(),
                args: vec!["-c".into(), "true".into()],
                cwd: Some(ws.clone()),
                env: BTreeMap::from([(reserved.to_string(), "forged".to_string())]),
                size: PtySize::default(),
                access_mode: AccessMode::Auto,
                parent: None,
                parent_exit_policy: ParentExitPolicy::Detached,
                sandboxed: false,
                io: ProcIo::Pipe,
                idempotency_key: None,
                secret_refs: Vec::new(),
            net_scope: None,
            })
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            octoii_client::ClientError::Kernel(ref k) if k.code == KernelErrorCode::Eperm
        ));
    }

    let (_sub, mut ev_rx) = client.events_watch(0, Some(session.id)).await.unwrap();

    let py_script = r#"import json, os, sys
raw_in = sys.stdin.buffer.read()
assert os.environ.get('OCTOII_PROC')
assert os.environ.get('OCTOII_SESSION')
assert os.environ.get('OCTOII_NODE')
assert os.environ.get('OCTOII_SOCK')
assert os.environ.get('OCTOII_VAULT_PROXY')
assert 'OSC7577_TOKEN' not in os.environ
assert 'OSC7901_TOKEN' not in os.environ
sys.stdout.buffer.write(b'OUT:' + raw_in)
sys.stdout.buffer.flush()
sys.stderr.buffer.write(b'ERR:' + json.dumps({'ok': True}).encode('utf-8') + b'\n\x00\xfe')
sys.stderr.buffer.flush()
"#;
    let proc_view = client
        .proc_spawn(SpawnProcRequest {
            session_id: session.id,
            program: "python3".into(),
            args: vec!["-u".into(), "-c".into(), py_script.into()],
            cwd: Some(ws.clone()),
            env: BTreeMap::new(),
            size: PtySize { cols: 0, rows: 0 },
            access_mode: AccessMode::Auto,
            parent: None,
            parent_exit_policy: ParentExitPolicy::Detached,
            sandboxed: false,
            io: ProcIo::Pipe,
            idempotency_key: None,
            secret_refs: Vec::new(),
            net_scope: None,
        })
        .await
        .unwrap();
    assert_eq!(proc_view.io, ProcIo::Pipe);
    let inst = proc_view.instance;

    let part1 = b"{\"jsonrpc\":\"2.0\",\"id\":1}\n";
    let part2: &[u8] = &[0x00, 0x01, b'\n', b'\r', b'\n', 0xfe, 0xff];
    client
        .proc_pipe_write(inst, part1.to_vec(), false)
        .await
        .unwrap();
    client
        .proc_pipe_write(inst, part2.to_vec(), true)
        .await
        .unwrap();

    // Writing after stdin was closed returns EBUSY.
    let closed_err = client
        .proc_pipe_write(inst, b"late".to_vec(), false)
        .await
        .unwrap_err();
    assert!(matches!(
        closed_err,
        octoii_client::ClientError::Kernel(ref k) if k.code == KernelErrorCode::Ebusy
    ));

    let mut got_stdout = Vec::new();
    let mut got_stderr = Vec::new();
    let mut saw_eof = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let chunk = client.proc_pipe_read(inst, 65_536, Some(1_000)).await.unwrap();
        got_stdout.extend_from_slice(&chunk.stdout);
        got_stderr.extend_from_slice(&chunk.stderr);
        if chunk.eof {
            saw_eof = true;
            break;
        }
    }
    assert!(saw_eof, "expected eof=true from proc_pipe_read");

    let mut expected_stdout = b"OUT:".to_vec();
    expected_stdout.extend_from_slice(part1);
    expected_stdout.extend_from_slice(part2);
    assert_eq!(
        got_stdout, expected_stdout,
        "Pipe stdout must preserve LF and binary bytes verbatim without PTY CRLF translation"
    );
    assert_eq!(got_stderr, b"ERR:{\"ok\": true}\n\x00\xfe");

    let waited = client.proc_wait(None, vec![inst], Some(5_000)).await.unwrap();
    assert_eq!(waited.io, ProcIo::Pipe);
    assert!(matches!(
        waited.state,
        ProcStateView::Exited {
            code: Some(0),
            reason: ExitReason::Code(0),
        }
    ));

    let mut saw_exited_event = false;
    let ev_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < ev_deadline {
        let rem = ev_deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(rem, ev_rx.recv()).await {
            Ok(Some(ev)) => {
                if matches!(
                    ev.kind,
                    KernelEventKind::ProcExited {
                        instance,
                        code: Some(0),
                        reason: ExitReason::Code(0),
                        ..
                    } if instance == inst
                ) {
                    saw_exited_event = true;
                    break;
                }
            }
            _ => break,
        }
    }
    assert!(saw_exited_event, "expected KernelEventKind::ProcExited");

    daemon.shutdown().await;
}

#[tokio::test]
async fn e2e_pipe_proc_rejects_pty_ops_supports_pause_interrupt_kill_and_cascade_stop() {
    use octoii_client::OctoiiClient;
    use octoii_core::{FsScope, MountMode, VerifiedMount};

    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();

    let node = LocalNode::open(root.join("node")).unwrap();
    let daemon = crate::Daemon::start_with_clock(node, Clock::fixed(70_000))
        .await
        .unwrap();
    let client = OctoiiClient::connect(daemon.socket_path()).await.unwrap();

    let mount = VerifiedMount::new(ws.clone(), 1, 1, MountMode::ReadWrite).unwrap();
    let fs_scope = FsScope::new(ws.clone(), vec![mount]).unwrap();
    let session = client
        .session_create("pipe-lifecycle", fs_scope, vec![])
        .await
        .unwrap();

    // Spawn long-lived parent Pipe proc and a CascadeStop child Pipe proc trapping SIGINT.
    let parent = client
        .proc_spawn(SpawnProcRequest {
            session_id: session.id,
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "exec sleep 30".into()],
            cwd: Some(ws.clone()),
            env: BTreeMap::new(),
            size: PtySize::default(),
            access_mode: AccessMode::Auto,
            parent: None,
            parent_exit_policy: ParentExitPolicy::Detached,
            sandboxed: false,
            io: ProcIo::Pipe,
            idempotency_key: None,
            secret_refs: Vec::new(),
            net_scope: None,
        })
        .await
        .unwrap();

    let trap_script = r#"import signal, sys, time
def on_int(signum, frame):
    sys.stdout.buffer.write(b"GOT_INT\n")
    sys.stdout.buffer.flush()
signal.signal(signal.SIGINT, on_int)
sys.stdout.buffer.write(b"READY\n")
sys.stdout.buffer.flush()
while True:
    time.sleep(0.05)
"#;
    let child = client
        .proc_spawn(SpawnProcRequest {
            session_id: session.id,
            program: "python3".into(),
            args: vec!["-u".into(), "-c".into(), trap_script.into()],
            cwd: Some(ws.clone()),
            env: BTreeMap::new(),
            size: PtySize::default(),
            access_mode: AccessMode::Auto,
            parent: Some(parent.instance),
            parent_exit_policy: ParentExitPolicy::CascadeStop,
            sandboxed: false,
            io: ProcIo::Pipe,
            idempotency_key: None,
            secret_refs: Vec::new(),
            net_scope: None,
        })
        .await
        .unwrap();

    // PTY-only RPCs MUST return EPERM on Pipe procs.
    let attach_err = client
        .terminal_attach(child.instance, TerminalRole::Observer, None)
        .await
        .unwrap_err();
    assert!(matches!(
        attach_err,
        octoii_client::ClientError::Kernel(ref k) if k.code == KernelErrorCode::Eperm
    ));
    let read_err = client.proc_read(child.instance, 10).await.unwrap_err();
    assert!(matches!(
        read_err,
        octoii_client::ClientError::Kernel(ref k) if k.code == KernelErrorCode::Eperm
    ));
    let grep_err = client
        .proc_grep(child.instance, GrepQuery::literal("READY"))
        .await
        .unwrap_err();
    assert!(matches!(
        grep_err,
        octoii_client::ClientError::Kernel(ref k) if k.code == KernelErrorCode::Eperm
    ));
    let hist_err = client
        .terminal_history(child.instance, u64::MAX, 10)
        .await
        .unwrap_err();
    assert!(matches!(
        hist_err,
        octoii_client::ClientError::Kernel(ref k) if k.code == KernelErrorCode::Eperm
    ));
    let detach_err = client
        .terminal_detach(child.instance, TerminalAttachmentId(999))
        .await
        .unwrap_err();
    assert!(matches!(
        detach_err,
        octoii_client::ClientError::Kernel(ref k) if k.code == KernelErrorCode::Eperm
    ));
    let input_err = client
        .terminal_input(child.instance, TerminalAttachmentId(999), vec![])
        .await
        .unwrap_err();
    assert!(matches!(
        input_err,
        octoii_client::ClientError::Kernel(ref k) if k.code == KernelErrorCode::Eperm
    ));

    // Wait until child signals READY.
    let mut buf = Vec::new();
    let ready_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !buf.windows(6).any(|w| w == b"READY\n") {
        assert!(tokio::time::Instant::now() < ready_deadline);
        let chunk = client
            .proc_pipe_read(child.instance, 1024, Some(1_000))
            .await
            .unwrap();
        buf.extend_from_slice(&chunk.stdout);
    }

    // Pause & Resume work on Pipe proc.
    client.proc_pause(child.instance).await.unwrap();
    let paused_list = client.proc_list(Some(session.id)).await.unwrap();
    assert!(
        paused_list
            .iter()
            .any(|p| p.instance == child.instance && p.state == ProcStateView::Paused)
    );
    client.proc_resume(child.instance).await.unwrap();

    // Interrupt delivers SIGINT without killing the trapping Pipe proc.
    let signaled = client
        .proc_stop(child.instance, StopSignal::Interrupt, false)
        .await
        .unwrap();
    assert_eq!(signaled, vec![child.instance]);

    let mut int_buf = Vec::new();
    let int_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !int_buf.windows(8).any(|w| w == b"GOT_INT\n") {
        assert!(tokio::time::Instant::now() < int_deadline);
        let chunk = client
            .proc_pipe_read(child.instance, 1024, Some(1_000))
            .await
            .unwrap();
        assert!(!chunk.eof);
        int_buf.extend_from_slice(&chunk.stdout);
    }
    let running_list = client.proc_list(Some(session.id)).await.unwrap();
    assert!(
        running_list
            .iter()
            .any(|p| p.instance == child.instance && p.state == ProcStateView::Running)
    );

    // Stopping parent with Kill (cascade=false) MUST trigger CascadeStop on child!
    let stopped_parent = client
        .proc_stop(parent.instance, StopSignal::Kill, false)
        .await
        .unwrap();
    assert_eq!(stopped_parent, vec![parent.instance]);

    let child_exited = client
        .proc_wait(None, vec![child.instance], Some(5_000))
        .await
        .unwrap();
    assert!(matches!(
        child_exited.state,
        ProcStateView::Exited {
            reason: ExitReason::StoppedByCaller,
            ..
        }
    ));

    // Interrupting an already-exited Pipe proc returns EBUSY.
    let int_exited_err = client
        .proc_stop(child.instance, StopSignal::Interrupt, false)
        .await
        .unwrap_err();
    assert!(matches!(
        int_exited_err,
        octoii_client::ClientError::Kernel(ref k) if k.code == KernelErrorCode::Ebusy
    ));

    daemon.shutdown().await;
}

#[tokio::test]
async fn e2e_two_phase_proc_token_uds_auth_and_exit_revocation() {
    use octoii_client::OctoiiClient;
    use octoii_core::{FsScope, MountMode, VerifiedMount};
    use crate::runtime::ProcTokenState;

    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();

    let node = LocalNode::open(root.join("node")).unwrap();
    let daemon = crate::Daemon::start_with_clock(node, Clock::fixed(80_000))
        .await
        .unwrap();
    let root_client = OctoiiClient::connect(daemon.socket_path()).await.unwrap();

    let mount = VerifiedMount::new(ws.clone(), 1, 1, MountMode::ReadWrite).unwrap();
    let fs_scope = FsScope::new(ws.clone(), vec![mount]).unwrap();
    let session = root_client
        .session_create("proc-token-e2e", fs_scope, vec![])
        .await
        .unwrap();

    // Spawn a Pipe child that prints its kernel-issued OCTOII_TOKEN and waits for stdin EOF.
    let py = "import os, sys; sys.stdout.write(os.environ['OCTOII_TOKEN'] + '\\n'); sys.stdout.flush(); sys.stdin.read()";
    let child = root_client
        .proc_spawn(SpawnProcRequest {
            session_id: session.id,
            program: "python3".into(),
            args: vec!["-u".into(), "-c".into(), py.into()],
            cwd: Some(ws.clone()),
            env: BTreeMap::new(),
            size: PtySize::default(),
            access_mode: AccessMode::ReadOnly,
            parent: None,
            parent_exit_policy: ParentExitPolicy::Detached,
            sandboxed: false,
            io: ProcIo::Pipe,
            idempotency_key: None,
            secret_refs: Vec::new(),
            net_scope: None,
        })
        .await
        .unwrap();

    assert_eq!(
        daemon.kernel().runtime().proc_tokens().state_of(child.instance),
        Some(ProcTokenState::Pending)
    );

    let chunk = root_client
        .proc_pipe_read(child.instance, 256, Some(3_000))
        .await
        .unwrap();
    let token = String::from_utf8(chunk.stdout).unwrap().trim().to_string();
    assert_eq!(token.len(), 64);

    // Connect over UDS using the child's OCTOII_TOKEN -> transitions Pending -> Active.
    let proc_client = OctoiiClient::connect_with_proc_token(daemon.socket_path(), &token)
        .await
        .unwrap();
    let info = proc_client.node_info().await.unwrap();
    assert_eq!(info.node_id, daemon.node_id());
    assert_eq!(
        daemon.kernel().runtime().proc_tokens().state_of(child.instance),
        Some(ProcTokenState::Active)
    );

    // Child proc token can read its own session, but NEVER perform ADMIN operations.
    assert_eq!(proc_client.session_get(session.id).await.unwrap().id, session.id);
    let admin_err = proc_client
        .session_update_state(session.id, session.rev, SessionStatus::Archived)
        .await
        .unwrap_err();
    assert!(matches!(
        admin_err,
        octoii_client::ClientError::Kernel(ref k) if k.code == KernelErrorCode::Eperm
    ));

    // Child proc with ReadOnly access_mode cannot escalate a sub-spawn to Auto.
    let esc_err = proc_client
        .proc_spawn(SpawnProcRequest {
            session_id: session.id,
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "true".into()],
            cwd: Some(ws.clone()),
            env: BTreeMap::new(),
            size: PtySize::default(),
            access_mode: AccessMode::Auto,
            parent: Some(child.instance),
            parent_exit_policy: ParentExitPolicy::CascadeStop,
            sandboxed: false,
            io: ProcIo::Pipe,
            idempotency_key: None,
            secret_refs: Vec::new(),
            net_scope: None,
        })
        .await
        .unwrap_err();
    assert!(matches!(
        esc_err,
        octoii_client::ClientError::Kernel(ref k) if k.code == KernelErrorCode::Eperm
    ));

    // Remote non-local calls presenting a proc_token MUST be rejected with EPERM.
    let remote_err = daemon
        .kernel()
        .dispatch_with_token(false, &[], Some(&token), RpcCall::NodeInfo)
        .await
        .map(|o| o.reply)
        .unwrap_err();
    assert_eq!(remote_err.code, KernelErrorCode::Eperm);

    // Closing child stdin causes child exit -> token is immediately Revoked.
    root_client
        .proc_pipe_write(child.instance, Vec::new(), true)
        .await
        .unwrap();
    let _ = root_client
        .proc_wait(None, vec![child.instance], Some(5_000))
        .await
        .unwrap();
    assert_eq!(
        daemon.kernel().runtime().proc_tokens().state_of(child.instance),
        Some(ProcTokenState::Revoked)
    );
    let revoked_err = proc_client.node_info().await.unwrap_err();
    assert!(matches!(
        revoked_err,
        octoii_client::ClientError::Kernel(ref k) if k.code == KernelErrorCode::Eperm
    ));

    daemon.shutdown().await;
}

#[tokio::test]
async fn e2e_scoped_sandbox_enforces_multi_mount_ro_rw_and_access_mode_clamp() {
    use octoii_core::{MountMode, VerifiedMount};
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let rw_dir = root.join("rw");
    let ro_dir = root.join("ro");
    let outside_dir = root.join("secret");
    std::fs::create_dir_all(&rw_dir).unwrap();
    std::fs::create_dir_all(&ro_dir).unwrap();
    std::fs::create_dir_all(&outside_dir).unwrap();
    std::fs::write(ro_dir.join("ref.txt"), b"ro-ok").unwrap();
    std::fs::write(outside_dir.join("hidden.txt"), b"nope").unwrap();

    let node = LocalNode::open(dir.path().join("node")).unwrap();
    let daemon = crate::Daemon::start_with_clock(node, Clock::fixed(91_000))
        .await
        .unwrap();
    let client = octoii_client::OctoiiClient::connect(daemon.socket_path())
        .await
        .unwrap();

    // Negotiate WireFrame::Hello over UDS as well.
    let features = client.negotiate_hello().await.unwrap();
    assert!(features.iter().any(|f| f == "scoped_sandbox"));

    let scope = FsScope::new(
        rw_dir.clone(),
        vec![
            VerifiedMount::new(rw_dir.clone(), 1, 1, MountMode::ReadWrite).unwrap(),
            VerifiedMount::new(ro_dir.clone(), 1, 2, MountMode::ReadOnly).unwrap(),
        ],
    )
    .unwrap();
    let session = client
        .session_create("multi-mount", scope, vec![])
        .await
        .unwrap();

    // 1. Auto access_mode: RW mount writable, RO mount readable-only, sibling blocked.
    let script = format!(
        "set -e; [ \"$(/bin/cat '{ro}/ref.txt')\" = 'ro-ok' ]; \
         if (printf x > '{ro}/deny.txt') 2>/dev/null; then exit 21; fi; \
         if /bin/cat '{out}/hidden.txt' >/dev/null 2>&1; then exit 22; fi; \
         printf ok > '{rw}/wrote.txt'; echo MULTI_OK",
        ro = ro_dir.display(),
        out = outside_dir.display(),
        rw = rw_dir.display(),
    );
    let p1 = client
        .proc_spawn(SpawnProcRequest {
            session_id: session.id,
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script],
            cwd: Some(rw_dir.clone()),
            env: BTreeMap::new(),
            size: PtySize::default(),
            access_mode: AccessMode::Auto,
            parent: None,
            parent_exit_policy: ParentExitPolicy::Detached,
            sandboxed: true,
            io: ProcIo::Pipe,
            idempotency_key: None,
            secret_refs: Vec::new(),
            net_scope: Some(NetScope::None),
        })
        .await
        .unwrap();
    let p1_done = client
        .proc_wait(None, vec![p1.instance], Some(5_000))
        .await
        .unwrap();
    assert_eq!(
        p1_done.state,
        ProcStateView::Exited {
            code: Some(0),
            reason: ExitReason::Code(0),
        }
    );
    assert_eq!(std::fs::read(rw_dir.join("wrote.txt")).unwrap(), b"ok");
    assert!(!ro_dir.join("deny.txt").exists());

    // 2. AccessMode::ReadOnly clamps EVEN the RW mount to ReadOnly inside OS sandbox!
    let p2 = client
        .proc_spawn(SpawnProcRequest {
            session_id: session.id,
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                format!(
                    "if (printf bad > '{rw}/clamped.txt') 2>/dev/null; then exit 31; fi; echo CLAMPED_OK",
                    rw = rw_dir.display()
                ),
            ],
            cwd: Some(rw_dir.clone()),
            env: BTreeMap::new(),
            size: PtySize::default(),
            access_mode: AccessMode::ReadOnly,
            parent: None,
            parent_exit_policy: ParentExitPolicy::Detached,
            sandboxed: true,
            io: ProcIo::Pipe,
            idempotency_key: None,
            secret_refs: Vec::new(),
            net_scope: None,
        })
        .await
        .unwrap();
    let p2_done = client
        .proc_wait(None, vec![p2.instance], Some(5_000))
        .await
        .unwrap();
    assert_eq!(
        p2_done.state,
        ProcStateView::Exited {
            code: Some(0),
            reason: ExitReason::Code(0),
        }
    );
    assert!(!rw_dir.join("clamped.txt").exists());

    daemon.shutdown().await;
}

#[tokio::test]
async fn e2e_pressure_guard_freezes_kills_unfocused_and_protects_disk_wal() {
    use crate::runtime::pressure::HostPressureSnapshot;
    use octoii_core::{BlockedKind, MountMode, PressureAction, ProcActivity, VerifiedMount};

    let dir = tempfile::tempdir().unwrap();
    let ws = std::fs::canonicalize(dir.path()).unwrap().join("ws");
    std::fs::create_dir_all(&ws).unwrap();

    let node = LocalNode::open(dir.path().join("node")).unwrap();
    let daemon = crate::Daemon::start_with_clock(node, Clock::fixed(92_000))
        .await
        .unwrap();
    let client = octoii_client::OctoiiClient::connect(daemon.socket_path())
        .await
        .unwrap();

    let scope = FsScope::new(
        ws.clone(),
        vec![VerifiedMount::new(ws.clone(), 1, 1, MountMode::ReadWrite).unwrap()],
    )
    .unwrap();
    let session = client
        .session_create("pressure-test", scope, vec![])
        .await
        .unwrap();

    let bg = client
        .proc_spawn(SpawnProcRequest {
            session_id: session.id,
            program: "/bin/sh".into(),
            args: vec!["-c".into(), "exec /bin/sleep 30".into()],
            cwd: Some(ws.clone()),
            env: BTreeMap::new(),
            size: PtySize::default(),
            access_mode: AccessMode::Auto,
            parent: None,
            parent_exit_policy: ParentExitPolicy::Detached,
            sandboxed: false,
            io: ProcIo::Pipe,
            idempotency_key: None,
            secret_refs: Vec::new(),
            net_scope: None,
        })
        .await
        .unwrap();

    let (_, mut ev_rx) = client.events_watch(0, None).await.unwrap();

    // 1. Disk Critical -> PauseNonCriticalWrites flag enabled + NodePressure event published.
    let disk_act = daemon
        .kernel()
        .enforce_pressure_snapshot(
            HostPressureSnapshot {
                memory: PressureLevel::Normal,
                cpu_io: PressureLevel::Normal,
                disk: PressureLevel::Critical,
                disk_available_percent: Some(2),
            },
            false,
        )
        .await;
    assert_eq!(disk_act, PressureAction::PauseNonCriticalWrites);
    assert!(daemon.kernel().non_critical_writes_paused());

    // 2. CpuIo Critical -> freezes unfocused background proc (`Paused` + `BlockedKind::ResourcePaused`).
    let cpu_act = daemon
        .kernel()
        .enforce_pressure_snapshot(
            HostPressureSnapshot {
                memory: PressureLevel::Normal,
                cpu_io: PressureLevel::Critical,
                disk: PressureLevel::Normal,
                disk_available_percent: Some(60),
            },
            false,
        )
        .await;
    assert_eq!(cpu_act, PressureAction::Freeze(bg.instance.proc_id));
    let paused_view = client.proc_get(bg.instance).await.unwrap();
    assert_eq!(paused_view.state, ProcStateView::Paused);
    assert!(matches!(
        paused_view.activity,
        ProcActivity::Blocked {
            kind: BlockedKind::ResourcePaused,
            ..
        }
    ));

    // Resume before memory-critical kill test so child can handle SIGTERM cleanly.
    client.proc_resume(bg.instance).await.unwrap();

    // 3. Memory Critical -> kills unfocused background proc with `ExitReason::HostPressureKilled`.
    let mem_act = daemon
        .kernel()
        .enforce_pressure_snapshot(
            HostPressureSnapshot {
                memory: PressureLevel::Critical,
                cpu_io: PressureLevel::Normal,
                disk: PressureLevel::Normal,
                disk_available_percent: Some(60),
            },
            false,
        )
        .await;
    assert_eq!(mem_act, PressureAction::Kill(bg.instance.proc_id));
    let killed_view = client
        .proc_wait(None, vec![bg.instance], Some(5_000))
        .await
        .unwrap();
    assert!(matches!(
        killed_view.state,
        ProcStateView::Exited {
            reason: ExitReason::HostPressureKilled,
            ..
        }
    ));

    // Confirm at least one NodePressure event arrived on EventBus.
    let mut saw_pressure = false;
    while let Ok(Some(ev)) =
        tokio::time::timeout(std::time::Duration::from_millis(200), ev_rx.recv()).await
    {
        if matches!(ev.kind, KernelEventKind::NodePressure { .. }) {
            saw_pressure = true;
            break;
        }
    }
    assert!(saw_pressure, "expected NodePressure event on EventBus");

    // 4. Normal snapshot clears non_critical_writes_paused.
    let normal_act = daemon
        .kernel()
        .enforce_pressure_snapshot(HostPressureSnapshot::default(), false)
        .await;
    assert_eq!(normal_act, PressureAction::None);
    assert!(!daemon.kernel().non_critical_writes_paused());

    daemon.shutdown().await;
}
