//! Live end-to-end integration test exercising the full Ring 0 terminal pipeline:
//! real `/bin/sh` PTY (`octoii-term 0.1` + `libghostty-vt 1.1`) -> `octoii-daemon`
//! -> `octoii-osc` 4-bucket filter & HMAC verification -> `octoii-stream` batcher/codec
//! -> `octoii/v1` UDS -> `octoii-client`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use octoii_client::OctoiiClient;
use octoii_core::{
    AccessMode, FsScope, MountMode, ParentExitPolicy, PtySize, TerminalKey, TerminalRole,
    VerifiedMount,
};
use octoii_daemon::Daemon;
use octoii_osc::filter::StreamEvent;
use octoii_osc::osc7900::{BadgeOp, BadgePayload, BadgeScope, Osc7900Frame};
use octoii_osc::osc7901::Osc7901Op;
use octoii_protocol::{SpawnProcRequest, TerminalStreamEvent};
use octoii_runtime::{HostClock, NodeProfile};
use octoii_stream::codec::decode_payload;

#[tokio::test]
async fn live_pty_streams_osc8_verbatim_emits_osc7900_and_verifies_strips_osc7901() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();

    let holder_exe = PathBuf::from(env!("CARGO_BIN_EXE_octoii-daemon"));
    let profile = NodeProfile::open(root.join("profile")).unwrap();
    let daemon = Daemon::start_with_holder_exe(profile, HostClock::system(), holder_exe)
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
