//! Live end-to-end integration test exercising the full Ring 0 terminal pipeline:
//! real `/bin/sh` PTY (`octoii-term 0.1` + `libghostty-vt 1.1`) -> `octoii-daemon`
//! -> `octoii-osc` 4-bucket filter & HMAC verification -> `octoii-stream` batcher/codec
//! -> `octoii/v1` UDS -> `octoii-client`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use octoii_client::{OctoiiClient, Outbox, OutboxAction, OutboxFlushReport};
use octoii_core::{
    AccessMode, Caps, DeliveryMode, ExitReason, FsScope, GrantBudget, GrantClaims, GrantId,
    GrantScope, GrepQuery, KernelErrorCode, MountMode, NetScope, ParentExitPolicy, ProcIo, PtySize,
    SignedGrant, StopSignal, TerminalKey, TerminalRole, VerifiedMount,
};
use octoii_daemon::Daemon;
use octoii_osc::filter::StreamEvent;
use octoii_osc::osc7900::{BadgeOp, BadgePayload, BadgeScope, Osc7900Frame};
use octoii_osc::osc7901::Osc7901Op;
use octoii_protocol::{
    ProcStateView, RpcCall, RpcReply, SendProcMessageRequest, SpawnProcRequest, TerminalStreamEvent,
};
use octoii_runtime::{Clock, LocalNode};
use octoii_stream::codec::decode_payload;

#[tokio::test]
async fn live_pty_streams_osc8_verbatim_emits_osc7900_and_verifies_strips_osc7901() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();

    let holder_exe = PathBuf::from(env!("CARGO_BIN_EXE_octoii-daemon"));
    let node = LocalNode::open(root.join("node")).unwrap();
    let daemon = Daemon::start_with_holder_exe(node, Clock::system(), holder_exe)
        .await
        .unwrap();

    let client = OctoiiClient::connect(daemon.socket_path()).await.unwrap();

    let mount = VerifiedMount::new(ws.clone(), 1, 1, MountMode::ReadWrite).unwrap();
    let fs_scope = FsScope::new(ws.clone(), vec![mount]).unwrap();
    let session = client
        .session_create("live-pty-osc", fs_scope, vec!["e2e".into()])
        .await
        .unwrap();

    // Launch an interactive shell so we can attach before driving output deterministically.
    let proc_view = client
        .proc_spawn(SpawnProcRequest {
            session_id: session.id,
            program: "/bin/sh".into(),
            args: vec![],
            cwd: Some(ws.clone()),
            env: BTreeMap::new(),
            size: PtySize { cols: 100, rows: 30 },
            access_mode: AccessMode::Auto,
            sandboxed: false,
            parent: None,
            parent_exit_policy: ParentExitPolicy::Detached,
            io: ProcIo::Pty,
        })
        .await
        .unwrap();

    let (attached, mut rx) = client
        .terminal_attach(
            proc_view.instance,
            TerminalRole::Controller,
            Some(PtySize { cols: 100, rows: 30 }),
        )
        .await
        .unwrap();

    // Use python3 inside the live PTY child to emit:
    //   1. Bucket D: OSC 8 hyperlink (MUST pass through 100% verbatim in clean output)
    //   2. Bucket B: OSC 7900 badge (MUST emit StreamEvent::Osc7900)
    //   3. Bucket B+C: Valid HMAC-signed OSC 7901 using Ring-0-injected $OSC7901_TOKEN
    //      (MUST emit StreamEvent::Osc7901 AND MUST be completely stripped from clean output)
    //   4. Bucket C: Forged OSC 7901 with bad MAC (MUST be silently dropped & stripped)
    //   5. Clean exit 0
    let py_script = r#"import base64, hashlib, hmac, os, sys
tok = os.environ['OSC7901_TOKEN'].encode('utf-8')
b64 = lambda s: base64.urlsafe_b64encode(s.encode('utf-8')).rstrip(b'=').decode('ascii')
body = b64('Hello from live PTY')
prefix = f'v=1:op=upsert:id=msg1:to=user:body={body}'
mac = hmac.new(tok, b'osc7901-v1\x00' + prefix.encode('utf-8'), hashlib.sha256).hexdigest()
valid_7901 = f'\x1b]7901;{prefix}:mac={mac}\x1b\\'
forged_7901 = f'\x1b]7901;v=1:op=upsert:id=evil:to=user:body={body}:mac=' + ('0' * 64) + '\x1b\\'
osc8 = '\x1b]8;;https://octoii.dev\x1b\\ClickHere\x1b]8;;\x1b\\'
osc7900 = f'\x1b]7900;t=badge:op=set:k=model:v={b64("claude-4")}\x1b\\'
sys.stdout.write('MARKER_START ' + osc8 + osc7900 + valid_7901 + forged_7901 + ' MARKER_END\r\n')
sys.stdout.flush()
"#;
    let script_path = ws.join("emit_osc.py");
    std::fs::write(&script_path, py_script).unwrap();

    let cmd = format!("python3 '{}' && exit 0\n", script_path.display());
    client
        .terminal_input(
            proc_view.instance,
            attached.attachment_id,
            vec![TerminalKey::Bytes(cmd.into_bytes())],
        )
        .await
        .unwrap();

    let mut clean_bytes = Vec::new();
    let mut saw_badge = false;
    let mut saw_valid_7901 = false;
    let mut saw_forged_7901 = false;
    let mut exited_code: Option<Option<i32>> = None;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Some(TerminalStreamEvent::Output(frame))) => {
                let decoded = decode_payload(&frame).unwrap();
                clean_bytes.extend_from_slice(&decoded);
            }
            Ok(Some(TerminalStreamEvent::OscEvent(StreamEvent::Osc7900(Osc7900Frame::Badge(
                BadgePayload {
                    op: BadgeOp::Set,
                    id,
                    scope: BadgeScope::Cmd,
                    value,
                    ..
                },
            ))))) if id == "model" && value.as_deref() == Some("claude-4") => {
                saw_badge = true;
            }
            Ok(Some(TerminalStreamEvent::OscEvent(StreamEvent::Osc7901(msg)))) => {
                if msg.id == "msg1"
                    && msg.op == Osc7901Op::Upsert
                    && msg.body.as_deref() == Some("Hello from live PTY")
                {
                    saw_valid_7901 = true;
                } else if msg.id == "evil" {
                    saw_forged_7901 = true;
                }
            }
            Ok(Some(TerminalStreamEvent::Exited { code, .. })) => {
                exited_code = Some(code);
                break;
            }
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(_) => panic!("timed out waiting for live PTY OSC events"),
        }
    }

    let clean_text = String::from_utf8_lossy(&clean_bytes);
    assert!(
        clean_text.contains("\x1b]8;;https://octoii.dev\x1b\\ClickHere\x1b]8;;\x1b\\"),
        "OSC 8 hyperlink must pass through 100% verbatim, got: {clean_text:?}"
    );
    assert!(
        clean_text.contains("MARKER_START") && clean_text.contains("MARKER_END"),
        "expected markers in clean output, got: {clean_text:?}"
    );
    assert!(
        !clean_text.contains("7901;") && !clean_text.contains("mac="),
        "OSC 7901 (both valid and forged) MUST be stripped from clean output, got: {clean_text:?}"
    );
    assert!(saw_badge, "expected verified OSC 7900 badge event");
    assert!(saw_valid_7901, "expected verified OSC 7901 message event");
    assert!(
        !saw_forged_7901,
        "forged OSC 7901 with invalid MAC must be silently dropped"
    );
    assert_eq!(exited_code, Some(Some(0)), "expected shell exit code 0");

    daemon.shutdown().await;
}

#[tokio::test]
async fn live_pty_read_grep_interrupt_and_client_outbox_replay() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();

    let holder_exe = PathBuf::from(env!("CARGO_BIN_EXE_octoii-daemon"));
    let node = LocalNode::open(root.join("node")).unwrap();
    let daemon = Daemon::start_with_holder_exe(node, Clock::system(), holder_exe)
        .await
        .unwrap();

    let client = OctoiiClient::connect(daemon.socket_path()).await.unwrap();

    let mount = VerifiedMount::new(ws.clone(), 1, 1, MountMode::ReadWrite).unwrap();
    let fs_scope = FsScope::new(ws.clone(), vec![mount]).unwrap();
    let session = client
        .session_create("live-pty-read-grep", fs_scope, vec!["e2e".into()])
        .await
        .unwrap();

    let proc_view = client
        .proc_spawn(SpawnProcRequest {
            session_id: session.id,
            program: "/bin/sh".into(),
            args: vec![],
            cwd: Some(ws.clone()),
            env: BTreeMap::new(),
            size: PtySize { cols: 100, rows: 30 },
            access_mode: AccessMode::Auto,
            sandboxed: false,
            parent: None,
            parent_exit_policy: ParentExitPolicy::Detached,
            io: ProcIo::Pty,
        })
        .await
        .unwrap();
    let inst = proc_view.instance;

    let (attached, mut rx) = client
        .terminal_attach(
            inst,
            TerminalRole::Controller,
            Some(PtySize { cols: 100, rows: 30 }),
        )
        .await
        .unwrap();

    // Emit signed OSC 7577 resume anchor plus ordinary logs and a single target needle line.
    let py_script = r#"import hashlib, hmac, os, sys
tok7577 = os.environ['OSC7577_TOKEN'].encode('utf-8')
prefix = 'id=res-42;tool=codex'
mac = hmac.new(tok7577, b'osc7577-v1\x00' + prefix.encode('utf-8'), hashlib.sha256).hexdigest()
sys.stdout.write(f'\x1b]7577;{prefix};mac={mac}\x1b\\')
for i in range(4):
    sys.stdout.write(f'plain info line {i}\r\n')
sys.stdout.write('ERR_NEEDLE_42: failed step\r\n')
for i in range(4, 8):
    sys.stdout.write(f'plain info line {i}\r\n')
sys.stdout.write('LOG_EMIT_DONE\r\n')
sys.stdout.flush()
"#;
    let script_path = ws.join("emit_logs.py");
    std::fs::write(&script_path, py_script).unwrap();

    let cmd = format!("python3 '{}'\n", script_path.display());
    client
        .terminal_input(
            inst,
            attached.attachment_id,
            vec![TerminalKey::Bytes(cmd.into_bytes())],
        )
        .await
        .unwrap();

    // Wait until VT has processed LOG_EMIT_DONE and stream pump captured OSC 7577.
    let mut snapshot = None;
    let read_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < read_deadline {
        let snap = client.proc_read(inst, 100).await.unwrap();
        if snap.visible_text.contains("LOG_EMIT_DONE") && snap.last_resume_id.is_some() {
            snapshot = Some(snap);
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let snapshot = snapshot.expect("timed out waiting for proc_read output and OSC 7577");
    assert_eq!(snapshot.target, inst);
    assert_eq!(snapshot.cols, 100);
    assert_eq!(snapshot.rows, 30);
    assert!(!snapshot.in_alt_screen);
    assert!(snapshot.visible_text.contains("ERR_NEEDLE_42: failed step"));
    assert_eq!(snapshot.last_resume_tool.as_deref(), Some("codex"));
    assert_eq!(snapshot.last_resume_id.as_deref(), Some("res-42"));

    // Verify server-side proc.grep matches ONLY the needle line (regex + case-insensitive + spans).
    let mut rx_query = GrepQuery::regex(r"needle_\d+");
    rx_query.case_insensitive = true;
    rx_query.max_matches = 10;
    let matches = client.proc_grep(inst, rx_query).await.unwrap();
    assert_eq!(
        matches.len(),
        1,
        "expected only the single needle line, got: {matches:?}"
    );
    assert!(matches[0].is_match);
    assert!(matches[0].text.contains("ERR_NEEDLE_42: failed step"));
    assert_eq!(matches[0].spans.len(), 1);
    let sp = matches[0].spans[0];
    assert_eq!(
        &matches[0].text[sp.start as usize..sp.end as usize],
        "NEEDLE_42"
    );
    assert!(
        client
            .proc_grep(inst, GrepQuery::literal("needle_42"))
            .await
            .unwrap()
            .is_empty()
    );

    // Start foreground `sleep 30`, verify SLEEP_READY, then interrupt without killing `/bin/sh`.
    client
        .terminal_input(
            inst,
            attached.attachment_id,
            vec![TerminalKey::Bytes(
                b"sh -c 'echo SLEEP_READY; exec sleep 30' && printf 'NEVER_%s\\n' REACHED\n"
                    .to_vec(),
            )],
        )
        .await
        .unwrap();

    let sleep_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if client
            .proc_read(inst, 0)
            .await
            .unwrap()
            .visible_text
            .contains("SLEEP_READY")
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < sleep_deadline,
            "timed out waiting for foreground sleep start"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;

    let signaled = client
        .proc_stop(inst, StopSignal::Interrupt, false)
        .await
        .unwrap();
    assert_eq!(signaled, vec![inst]);

    // Shell remains alive (Running) after interrupting foreground sleep.
    let procs = client.proc_list(Some(session.id)).await.unwrap();
    assert_eq!(procs.len(), 1);
    assert_eq!(procs[0].state, ProcStateView::Running);

    // Enqueue a ProcSend in CBOR Outbox, reload from disk, and flush idempotently.
    let outbox_path = root.join("client-outbox.cbor");
    let mut outbox = Outbox::open(&outbox_path).unwrap();
    assert!(
        outbox
            .enqueue(
                "e2e-outbox-steer-1",
                OutboxAction::ProcSend(SendProcMessageRequest {
                    session_id: session.id,
                    target: Some(inst),
                    text: "echo OUTBOX_OK && exit 0".to_string(),
                    mode: DeliveryMode::Steer,
                    idempotency_key: None,
                }),
                5_000,
            )
            .unwrap()
    );
    assert!(
        !outbox
            .enqueue(
                "e2e-outbox-steer-1",
                OutboxAction::ProcSend(SendProcMessageRequest {
                    session_id: session.id,
                    target: Some(inst),
                    text: "echo DUPLICATE_LOCAL".to_string(),
                    mode: DeliveryMode::Steer,
                    idempotency_key: None,
                }),
                5_001,
            )
            .unwrap()
    );
    drop(outbox);

    let mut reopened_outbox = Outbox::open(&outbox_path).unwrap();
    assert_eq!(reopened_outbox.len(), 1);
    let report = reopened_outbox.flush(&client).await.unwrap();
    assert_eq!(
        report,
        OutboxFlushReport {
            delivered: 1,
            dropped_permanent: 0,
            remaining: 0,
        }
    );
    assert!(reopened_outbox.is_empty());

    // Server-side idempotency replay returns the cached QueueItem without injecting duplicate text.
    let replayed = client
        .proc_send(SendProcMessageRequest {
            session_id: session.id,
            target: Some(inst),
            text: "echo SHOULD_NOT_REPLAY".to_string(),
            mode: DeliveryMode::Steer,
            idempotency_key: Some("e2e-outbox-steer-1".to_string()),
        })
        .await
        .unwrap();
    assert_eq!(replayed.text, "echo OUTBOX_OK && exit 0");

    let waited = client
        .proc_wait(None, vec![inst], Some(5_000))
        .await
        .unwrap();
    assert!(matches!(
        waited.state,
        ProcStateView::Exited { code: Some(0), .. }
    ));

    let mut clean_bytes = Vec::new();
    let mut stream_exit_code = None;
    let stream_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < stream_deadline {
        let remaining = stream_deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Some(TerminalStreamEvent::Output(frame))) => {
                let decoded = decode_payload(&frame).unwrap();
                clean_bytes.extend_from_slice(&decoded);
            }
            Ok(Some(TerminalStreamEvent::Exited { code, .. })) => {
                stream_exit_code = Some(code);
                break;
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
    }
    assert_eq!(stream_exit_code, Some(Some(0)));
    let clean_text = String::from_utf8_lossy(&clean_bytes);
    assert!(
        clean_text.contains("OUTBOX_OK"),
        "expected OUTBOX_OK in output, got: {clean_text:?}"
    );
    assert!(
        !clean_text.contains("NEVER_REACHED"),
        "sleep 30 should have been interrupted before NEVER_REACHED: {clean_text:?}"
    );
    assert!(
        !clean_text.contains("SHOULD_NOT_REPLAY"),
        "idempotent replay must not inject duplicate command: {clean_text:?}"
    );

    daemon.shutdown().await;
}

#[tokio::test]
async fn live_pty_grep_scrollback_limits_and_stop_signal_caps() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();

    let holder_exe = PathBuf::from(env!("CARGO_BIN_EXE_octoii-daemon"));
    let node = LocalNode::open(root.join("node")).unwrap();
    let daemon = Daemon::start_with_holder_exe(node.clone(), Clock::fixed(100_000), holder_exe)
        .await
        .unwrap();

    let client = OctoiiClient::connect(daemon.socket_path()).await.unwrap();
    let mount = VerifiedMount::new(ws.clone(), 1, 1, MountMode::ReadWrite).unwrap();
    let fs_scope = FsScope::new(ws.clone(), vec![mount]).unwrap();
    let session = client
        .session_create("scrollback-caps", fs_scope, vec![])
        .await
        .unwrap();

    let proc_view = client
        .proc_spawn(SpawnProcRequest {
            session_id: session.id,
            program: "/bin/sh".into(),
            args: vec![],
            cwd: Some(ws.clone()),
            env: BTreeMap::new(),
            size: PtySize { cols: 80, rows: 10 },
            access_mode: AccessMode::Auto,
            sandboxed: false,
            parent: None,
            parent_exit_policy: ParentExitPolicy::Detached,
            io: ProcIo::Pty,
        })
        .await
        .unwrap();
    let inst = proc_view.instance;

    let (attached, _rx) = client
        .terminal_attach(inst, TerminalRole::Controller, Some(PtySize { cols: 80, rows: 10 }))
        .await
        .unwrap();

    let py_script = r#"import sys
sys.stdout.write('SCROLL_NEEDLE_TOP\r\n')
for i in range(35):
    sys.stdout.write(f'filler row {i}\r\n')
sys.stdout.write('VISIBLE_NEEDLE_BOT\r\n')
sys.stdout.write('SCROLL_DONE\r\n')
sys.stdout.flush()
"#;
    let script_path = ws.join("scroll.py");
    std::fs::write(&script_path, py_script).unwrap();
    let cmd = format!("python3 '{}'\n", script_path.display());
    client
        .terminal_input(
            inst,
            attached.attachment_id,
            vec![TerminalKey::Bytes(cmd.into_bytes())],
        )
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut read_with_hist = None;
    while tokio::time::Instant::now() < deadline {
        let snap = client.proc_read(inst, 50).await.unwrap();
        if snap.visible_text.contains("SCROLL_DONE") && snap.history_tail.is_some() {
            read_with_hist = Some(snap);
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let read_with_hist = read_with_hist.expect("timed out waiting for scrollback history");
    assert!(
        read_with_hist
            .history_tail
            .as_deref()
            .is_some_and(|h| h.contains("SCROLL_NEEDLE_TOP"))
    );

    // Grep spans scrollback + visible screen in strictly ascending line order.
    let mut all_q = GrepQuery::literal("NEEDLE");
    all_q.max_matches = 10;
    let all_matches = client.proc_grep(inst, all_q).await.unwrap();
    assert_eq!(all_matches.len(), 2, "got matches: {all_matches:?}");
    assert!(all_matches[0].text.contains("SCROLL_NEEDLE_TOP"));
    assert!(all_matches[1].text.contains("VISIBLE_NEEDLE_BOT"));
    assert!(all_matches[0].line < all_matches[1].line);

    let mut lim_q = GrepQuery::literal("NEEDLE");
    lim_q.max_matches = 1;
    let limited = client.proc_grep(inst, lim_q).await.unwrap();
    assert_eq!(limited.len(), 1);
    assert!(limited[0].text.contains("SCROLL_NEEDLE_TOP"));

    // Pattern validation rejects empty, >256-byte, and malformed regex patterns with EPERM.
    for bad_query in [
        GrepQuery::literal(""),
        GrepQuery::literal("x".repeat(257)),
        GrepQuery::regex("[unclosed"),
    ] {
        let err = client.proc_grep(inst, bad_query).await.unwrap_err();
        assert!(matches!(
            err,
            octoii_client::ClientError::Kernel(ref k) if k.code == KernelErrorCode::Eperm
        ));
    }

    // Delegated grant with READ | SEND may read, grep, and interrupt, but NOT terminate or kill.
    let send_grant = SignedGrant::sign(
        GrantClaims {
            id: GrantId([0x91; 16]),
            issuer: node.root_actor(),
            subject: octoii_core::ActorId([0x92; 32]),
            parent_grant_id: None,
            caps: Caps::READ.union(Caps::SEND),
            scope: GrantScope {
                sessions: Some([session.id].into_iter().collect()),
                allowed_nodes: Some([node.node_id()].into_iter().collect()),
                max_access: AccessMode::Auto,
                net_scope: NetScope::None,
                fs_scope: None,
                allowed_secrets: Default::default(),
            },
            budget: GrantBudget::default(),
            issued_ms: 90_000,
            expires_ms: Some(150_000),
        },
        node.signer(),
    )
    .unwrap();

    let kernel = daemon.kernel().clone();
    assert!(matches!(
        kernel
            .dispatch(
                false,
                std::slice::from_ref(&send_grant),
                RpcCall::ProcRead {
                    target: inst,
                    history_lines: 10,
                },
            )
            .await
            .unwrap()
            .reply,
        RpcReply::ProcSnapshot(_)
    ));
    assert!(matches!(
        kernel
            .dispatch(
                false,
                std::slice::from_ref(&send_grant),
                RpcCall::ProcGrep {
                    target: inst,
                    query: GrepQuery {
                        max_matches: 5,
                        ..GrepQuery::literal("NEEDLE")
                    },
                },
            )
            .await
            .unwrap()
            .reply,
        RpcReply::GrepMatches(_)
    ));
    assert!(matches!(
        kernel
            .dispatch(
                false,
                std::slice::from_ref(&send_grant),
                RpcCall::ProcStop {
                    target: inst,
                    signal: StopSignal::Interrupt,
                    cascade: false,
                },
            )
            .await
            .unwrap()
            .reply,
        RpcReply::Stopped(_)
    ));
    for admin_sig in [StopSignal::Terminate, StopSignal::Kill] {
        let err = kernel
            .dispatch(
                false,
                std::slice::from_ref(&send_grant),
                RpcCall::ProcStop {
                    target: inst,
                    signal: admin_sig,
                    cascade: false,
                },
            )
            .await
            .map(|o| o.reply)
            .unwrap_err();
        assert_eq!(err.code, KernelErrorCode::Eperm);
    }

    // Immediate StopSignal::Kill terminates the process as StoppedByCaller.
    // Also verify Pipe RPCs reject PTY procs with EPERM.
    let pipe_write_err = client
        .proc_pipe_write(inst, b"hi".to_vec(), false)
        .await
        .unwrap_err();
    assert!(matches!(
        pipe_write_err,
        octoii_client::ClientError::Kernel(ref k) if k.code == KernelErrorCode::Eperm
    ));
    let pipe_read_err = client
        .proc_pipe_read(inst, 64, Some(100))
        .await
        .unwrap_err();
    assert!(matches!(
        pipe_read_err,
        octoii_client::ClientError::Kernel(ref k) if k.code == KernelErrorCode::Eperm
    ));

    let killed = client
        .proc_stop(inst, StopSignal::Kill, false)
        .await
        .unwrap();
    assert_eq!(killed, vec![inst]);
    let exited = client
        .proc_wait(None, vec![inst], Some(5_000))
        .await
        .unwrap();
    assert!(matches!(
        exited.state,
        ProcStateView::Exited {
            reason: ExitReason::StoppedByCaller,
            ..
        }
    ));

    daemon.shutdown().await;
}
