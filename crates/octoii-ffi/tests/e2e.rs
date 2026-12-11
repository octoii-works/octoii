//! End-to-end integration tests for `octoii-ffi` against real `octoii-daemon` over UDS and QUIC.

use std::time::Duration;

use octoii_core::{
    AccessMode, AskKind, Caps, FsScope, GrantBudget, GrantClaims, GrantId, GrantScope,
    KernelErrorCode, MAX_ARTIFACT_BYTES, NetScope, SessionId, SignedGrant,
};
use octoii_daemon::Daemon;
use octoii_daemon::kernel::Microkernel;
use octoii_daemon::tunnel::TunnelServer;
use octoii_ffi::{
    FfiAskKind, FfiAskStatus, FfiDeliveryMode, FfiError, FfiGrepQuery, FfiKernelEvent,
    FfiQueueItemStatus, FfiSessionStatus, FfiStopSignal, OctoiiClientFfi, OctoiiEventStreamFfi,
};
use octoii_layout::SessionLayout;
use octoii_protocol::{OpenAskRequest, RpcCall, RpcReply};
use octoii_runtime::{Clock, LocalNode};

#[tokio::test]
async fn ffi_uds_end_to_end_session_layout_and_fs_read() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("notes.txt"), "alpha\nbeta\ngamma\ndelta\n").unwrap();

    let node_dir = LocalNode::open(root.join("node")).unwrap();
    let daemon = Daemon::start_with_clock(node_dir, Clock::fixed(10_000))
        .await
        .unwrap();

    let client = OctoiiClientFfi::connect_unix(daemon.socket_path().to_string_lossy().into_owned())
        .await
        .unwrap();
    let node = client.node();

    // 1. Node info & metrics
    let info = node.info().await.unwrap();
    assert_eq!(info.node_id_hex, hex::encode(daemon.node_id().0));
    assert!(info.vault_proxy_addr.is_some());

    let metrics = node.metrics().await.unwrap();
    assert_eq!(metrics.active_local_procs, 0);
    assert_eq!(metrics.disk_pressure, "normal");

    // 2. Create, list, and open session
    let session = node
        .create_session(
            "ffi-e2e".to_string(),
            ws.to_string_lossy().into_owned(),
            false,
            vec!["e2e".to_string()],
        )
        .await
        .unwrap();

    let listed = node.list_sessions().await.unwrap();
    assert_eq!(listed.len(), 1);
    let session_id_hex = listed[0].id_hex.clone();
    assert_eq!(listed[0].rev, 1);
    assert_eq!(listed[0].status, FfiSessionStatus::Active);

    let reopened = node.open_session(session_id_hex.clone()).await.unwrap();
    assert_eq!(reopened.snapshot().await.unwrap().id_hex, session_id_hex);

    // 3. Bounded fs_read inside FsScope
    let slice = session.fs_read("notes.txt".to_string(), 2, 2).await.unwrap();
    assert_eq!(slice.content, "beta\ngamma\n");
    assert_eq!(slice.start_line, 2);
    assert_eq!(slice.total_lines, 4);

    // 4. Layout CAS update succeeds at rev 1 -> 2, and conflicts on stale rev 1
    let mut sid_bytes = [0u8; 16];
    hex::decode_to_slice(&session_id_hex, &mut sid_bytes).unwrap();
    let layout = SessionLayout::new(SessionId(sid_bytes));
    let layout_json = String::from_utf8(layout.to_metadata_bytes().unwrap()).unwrap();

    let updated = session
        .update_layout_json(1, layout_json.clone())
        .await
        .unwrap();
    assert_eq!(updated.rev, 2);
    assert_eq!(session.snapshot().await.unwrap().rev, 2);

    let conflict_err = session
        .update_layout_json(1, layout_json)
        .await
        .unwrap_err();
    match conflict_err {
        FfiError::Kernel { code, .. } => {
            assert_eq!(code, KernelErrorCode::ErevConflict.as_str());
        }
        other => panic!("expected EREV_CONFLICT kernel error, got {other:?}"),
    }

    // 5. Archive session via update_status
    let archived = session
        .update_status(2, FfiSessionStatus::Archived)
        .await
        .unwrap();
    assert_eq!(archived.rev, 3);
    assert_eq!(archived.status, FfiSessionStatus::Archived);

    // 6. read_proc / grep_proc / stop_proc validate hex arguments and map missing procs to ENOENT.
    assert!(matches!(
        session.read_proc("bad-hex".to_string(), 1, 10).await,
        Err(FfiError::InvalidArgument(_))
    ));
    let missing_proc_hex = "fe".repeat(16);
    assert!(matches!(
        session.read_proc(missing_proc_hex.clone(), 1, 10).await,
        Err(FfiError::Kernel { ref code, .. }) if code == KernelErrorCode::Enoent.as_str()
    ));
    assert!(matches!(
        session
            .grep_proc(
                missing_proc_hex.clone(),
                1,
                FfiGrepQuery {
                    pattern: "needle".to_string(),
                    regex: false,
                    case_insensitive: true,
                    smart_case: false,
                    word: false,
                    invert_match: false,
                    context_before: 0,
                    context_after: 0,
                    max_matches: 10,
                },
            )
            .await,
        Err(FfiError::Kernel { ref code, .. }) if code == KernelErrorCode::Enoent.as_str()
    ));
    assert!(matches!(
        session
            .stop_proc(missing_proc_hex, 1, FfiStopSignal::Interrupt, false)
            .await,
        Err(FfiError::Kernel { ref code, .. }) if code == KernelErrorCode::Enoent.as_str()
    ));

    client.close().await;
    daemon.shutdown().await;
}

#[tokio::test]
async fn ffi_quic_tunnel_end_to_end_grant_auth_and_revocation() {
    let dir = tempfile::tempdir().unwrap();
    let host_node = LocalNode::open(dir.path().join("host")).unwrap();
    let client_node = LocalNode::open(dir.path().join("client")).unwrap();

    let clock = Clock::fixed(50_000);
    let kernel = Microkernel::new(host_node.clone(), clock).unwrap();
    let server = TunnelServer::bind(kernel.clone()).await.unwrap();

    let peer_addr_json = serde_json::to_string(&server.addr()).unwrap();
    let client_key = client_node.signer().to_bytes().to_vec();

    // Scenario A: empty grant chain ("[]") must fail with EPERM
    let unauth_client =
        OctoiiClientFfi::connect_tunnel(client_key.clone(), peer_addr_json.clone(), "[]".into())
            .await
            .unwrap();
    match unauth_client.node().info().await.unwrap_err() {
        FfiError::Kernel { code, .. } => assert_eq!(code, KernelErrorCode::Eperm.as_str()),
        other => panic!("expected EPERM for empty grant chain, got {other:?}"),
    }
    unauth_client.close().await;

    // Scenario B: valid host-signed READ grant bound to client_profile.root_actor() succeeds
    let grant_id = GrantId([0x77; 16]);
    let grant = SignedGrant::sign(
        GrantClaims {
            id: grant_id,
            issuer: host_node.root_actor(),
            subject: client_node.root_actor(),
            parent_grant_id: None,
            caps: Caps::READ,
            scope: GrantScope {
                sessions: None,
                allowed_nodes: Some([host_node.node_id()].into_iter().collect()),
                max_access: AccessMode::ReadOnly,
                net_scope: NetScope::None,
                fs_scope: None,
                allowed_secrets: Default::default(),
            },
            budget: GrantBudget::default(),
            issued_ms: 40_000,
            expires_ms: Some(90_000),
        },
        host_node.signer(),
    )
    .unwrap();
    let grant_chain_json = serde_json::to_string(&vec![grant]).unwrap();

    let auth_client =
        OctoiiClientFfi::connect_tunnel(client_key, peer_addr_json, grant_chain_json)
            .await
            .unwrap();
    let info = auth_client.node().info().await.unwrap();
    assert_eq!(info.node_id_hex, hex::encode(host_node.node_id().0));

    // Scenario C: instant grant revocation immediately blocks subsequent calls with EPERM
    kernel.runtime().revoke_grant(grant_id);
    match auth_client.node().info().await.unwrap_err() {
        FfiError::Kernel { code, .. } => assert_eq!(code, KernelErrorCode::Eperm.as_str()),
        other => panic!("expected EPERM after grant revocation, got {other:?}"),
    }

    auth_client.close().await;
    server.shutdown().await;
}

async fn recv_event_timeout(stream: &OctoiiEventStreamFfi) -> FfiKernelEvent {
    tokio::time::timeout(Duration::from_secs(3), stream.next_event())
        .await
        .expect("timed out waiting for kernel event")
        .expect("kernel event stream closed unexpectedly")
}

#[tokio::test]
async fn ffi_uds_events_watch_cursor_replay_and_ask_lifecycle() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();

    let node_dir = LocalNode::open(root.join("node")).unwrap();
    let expected_root_actor_hex = hex::encode(node_dir.root_actor().0);
    let daemon = Daemon::start_with_clock(node_dir, Clock::fixed(20_000))
        .await
        .unwrap();

    let client = OctoiiClientFfi::connect_unix(daemon.socket_path().to_string_lossy().into_owned())
        .await
        .unwrap();
    let node = client.node();

    // Watch from cursor 0 before session/ask mutations
    let stream = client.watch_events(0, None).await.unwrap();
    assert!(stream.sub_id() > 0);
    assert_eq!(stream.latest_seq(), 0);

    let session = node
        .create_session(
            "ask-e2e".to_string(),
            ws.to_string_lossy().into_owned(),
            false,
            vec![],
        )
        .await
        .unwrap();
    let sid_hex = session.snapshot().await.unwrap().id_hex;

    // Open Confirm ask with idempotency_key; duplicate open returns the same record.
    let confirm_digest_hex = "11".repeat(32);
    let ask1 = session
        .open_ask(
            FfiAskKind::Confirm,
            "Approve release deploy?".to_string(),
            vec!["allow".to_string(), "deny".to_string()],
            confirm_digest_hex.clone(),
            vec![],
            Some("open-confirm-1".to_string()),
        )
        .await
        .unwrap();
    assert_eq!(ask1.status, FfiAskStatus::Pending);
    assert_eq!(ask1.kind, FfiAskKind::Confirm);

    let ask1_idem = session
        .open_ask(
            FfiAskKind::Confirm,
            "Approve release deploy?".to_string(),
            vec!["allow".to_string(), "deny".to_string()],
            confirm_digest_hex.clone(),
            vec![],
            Some("open-confirm-1".to_string()),
        )
        .await
        .unwrap();
    assert_eq!(ask1_idem.id_hex, ask1.id_hex);
    assert_eq!(node.list_asks(Some(sid_hex.clone()), true).await.unwrap().len(), 1);

    // Wrong digest_hex must be rejected with EREV_CONFLICT.
    let wrong_digest_err = session
        .reply_ask(
            ask1.id_hex.clone(),
            "99".repeat(32),
            "allow".to_string(),
            None,
        )
        .await
        .unwrap_err();
    match wrong_digest_err {
        FfiError::Kernel { code, .. } => {
            assert_eq!(code, KernelErrorCode::ErevConflict.as_str());
        }
        other => panic!("expected EREV_CONFLICT, got {other:?}"),
    }

    // Valid Confirm approval with idempotency_key succeeds and replays cleanly.
    let replied = session
        .reply_ask(
            ask1.id_hex.clone(),
            confirm_digest_hex.clone(),
            "allow".to_string(),
            Some("reply-confirm-1".to_string()),
        )
        .await
        .unwrap();
    assert_eq!(replied.status, FfiAskStatus::Replied);
    assert_eq!(replied.answer.as_deref(), Some("allow"));
    assert_eq!(
        replied.approver_hex.as_deref(),
        Some(expected_root_actor_hex.as_str())
    );
    assert_eq!(replied.replied_ms, Some(20_000));

    let replied_idem = session
        .reply_ask(
            ask1.id_hex.clone(),
            confirm_digest_hex,
            "deny".to_string(),
            Some("reply-confirm-1".to_string()),
        )
        .await
        .unwrap();
    assert_eq!(replied_idem, replied);

    // Initial stream receives session_updated -> ask_opened -> ask_replied in order.
    let ev1 = recv_event_timeout(&stream).await;
    assert_eq!(ev1.kind, "session_updated");
    assert_eq!(ev1.session_id_hex.as_deref(), Some(sid_hex.as_str()));

    let ev2 = recv_event_timeout(&stream).await;
    assert_eq!(ev2.kind, "ask_opened");
    assert!(ev2.seq > ev1.seq);

    let ev3 = recv_event_timeout(&stream).await;
    assert_eq!(ev3.kind, "ask_replied");
    assert!(ev3.seq > ev2.seq);

    stream.unwatch().await.unwrap();

    // Recreate watch starting at intermediate cursor `ev2.seq` -> replays only subsequent events.
    let replay_stream = client.watch_events(ev2.seq, None).await.unwrap();
    assert!(replay_stream.latest_seq() >= ev3.seq);
    let replayed_ev = recv_event_timeout(&replay_stream).await;
    assert_eq!(replayed_ev.seq, ev3.seq);
    assert_eq!(replayed_ev.kind, "ask_replied");

    // Secret ask redacts `answer` and drops from `pending_only = true` after reply.
    let secret_digest_hex = "22".repeat(32);
    let secret_ask = session
        .open_ask(
            FfiAskKind::Secret,
            "Enter deploy token".to_string(),
            vec![],
            secret_digest_hex.clone(),
            vec![],
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        node.list_asks(Some(sid_hex.clone()), true)
            .await
            .unwrap()
            .into_iter()
            .map(|a| a.id_hex)
            .collect::<Vec<_>>(),
        vec![secret_ask.id_hex.clone()]
    );

    let secret_value = "sk-e2e-never-persist-plaintext";
    let secret_replied = session
        .reply_ask(
            secret_ask.id_hex.clone(),
            secret_digest_hex,
            secret_value.to_string(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(secret_replied.status, FfiAskStatus::Replied);
    assert_eq!(secret_replied.answer, None);

    assert!(
        node.list_asks(Some(sid_hex.clone()), true)
            .await
            .unwrap()
            .is_empty()
    );
    let all_asks = node.list_asks(Some(sid_hex), false).await.unwrap();
    assert_eq!(all_asks.len(), 2);
    assert!(
        all_asks
            .iter()
            .find(|a| a.id_hex == secret_ask.id_hex)
            .unwrap()
            .answer
            .is_none()
    );

    let ev4 = recv_event_timeout(&replay_stream).await;
    assert_eq!(ev4.kind, "ask_opened");
    assert!(!ev4.payload_json.contains(secret_value));
    let ev5 = recv_event_timeout(&replay_stream).await;
    assert_eq!(ev5.kind, "ask_replied");
    assert!(!ev5.payload_json.contains(secret_value));

    replay_stream.unwatch().await.unwrap();
    client.close().await;
    daemon.shutdown().await;
}

#[tokio::test]
async fn ffi_quic_events_and_ask_enforce_grant_session_isolation_and_approve_cap() {
    let dir = tempfile::tempdir().unwrap();
    let host_node = LocalNode::open(dir.path().join("host")).unwrap();
    let client_node = LocalNode::open(dir.path().join("client")).unwrap();

    let clock = Clock::fixed(60_000);
    let kernel = Microkernel::new(host_node.clone(), clock).unwrap();
    let server = TunnelServer::bind(kernel.clone()).await.unwrap();

    let scope = FsScope::empty(dir.path().to_path_buf()).unwrap();
    let sess_a = match kernel
        .dispatch(
            true,
            &[],
            RpcCall::SessionCreate {
                title: "session-a".to_string(),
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
                title: "session-b".to_string(),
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

    let digest_a = [0xa1; 32];
    let digest_b = [0xb2; 32];
    let ask_a = match kernel
        .dispatch(
            true,
            &[],
            RpcCall::AskRequest(OpenAskRequest {
                session_id: sess_a.id,
                proc: None,
                kind: AskKind::Confirm,
                summary: "Approve action in A".to_string(),
                choices: vec!["allow".to_string(), "deny".to_string()],
                digest: digest_a,
                allowed_approvers: vec![],
                idempotency_key: None,
            }),
        )
        .await
        .unwrap()
        .reply
    {
        RpcReply::Ask(a) => a,
        other => panic!("unexpected reply: {other:?}"),
    };
    let ask_b = match kernel
        .dispatch(
            true,
            &[],
            RpcCall::AskRequest(OpenAskRequest {
                session_id: sess_b.id,
                proc: None,
                kind: AskKind::Confirm,
                summary: "Approve action in B".to_string(),
                choices: vec!["allow".to_string(), "deny".to_string()],
                digest: digest_b,
                allowed_approvers: vec![],
                idempotency_key: None,
            }),
        )
        .await
        .unwrap()
        .reply
    {
        RpcReply::Ask(b) => b,
        other => panic!("unexpected reply: {other:?}"),
    };

    let sess_a_hex = hex::encode(sess_a.id.0);
    let ask_a_id_hex = hex::encode(ask_a.request.id.0);
    let digest_a_hex = hex::encode(digest_a);
    let ask_b_id_hex = hex::encode(ask_b.request.id.0);
    let digest_b_hex = hex::encode(digest_b);

    let peer_addr_json = serde_json::to_string(&server.addr()).unwrap();
    let client_key = client_node.signer().to_bytes().to_vec();

    // Grant 1: scoped ONLY to {Session A} and Caps::READ (no APPROVE).
    let read_grant = SignedGrant::sign(
        GrantClaims {
            id: GrantId([0x81; 16]),
            issuer: host_node.root_actor(),
            subject: client_node.root_actor(),
            parent_grant_id: None,
            caps: Caps::READ,
            scope: GrantScope {
                sessions: Some([sess_a.id].into_iter().collect()),
                allowed_nodes: Some([host_node.node_id()].into_iter().collect()),
                max_access: AccessMode::ReadOnly,
                net_scope: NetScope::None,
                fs_scope: None,
                allowed_secrets: Default::default(),
            },
            budget: GrantBudget::default(),
            issued_ms: 50_000,
            expires_ms: Some(90_000),
        },
        host_node.signer(),
    )
    .unwrap();
    let read_grant_json = serde_json::to_string(&vec![read_grant]).unwrap();

    let read_client = OctoiiClientFfi::connect_tunnel(
        client_key.clone(),
        peer_addr_json.clone(),
        read_grant_json,
    )
    .await
    .unwrap();

    // 1. `watch_events(0, None)` receives ONLY Session A events, never Session B events.
    let stream = read_client.watch_events(0, None).await.unwrap();

    // Publish one more Session B event strictly before a marker Session A event.
    kernel
        .dispatch(
            true,
            &[],
            RpcCall::AskRequest(OpenAskRequest {
                session_id: sess_b.id,
                proc: None,
                kind: AskKind::Text,
                summary: "Secret B update".to_string(),
                choices: vec![],
                digest: [0xb3; 32],
                allowed_approvers: vec![],
                idempotency_key: None,
            }),
        )
        .await
        .unwrap();
    kernel
        .dispatch(
            true,
            &[],
            RpcCall::AskRequest(OpenAskRequest {
                session_id: sess_a.id,
                proc: None,
                kind: AskKind::Text,
                summary: "Marker A2".to_string(),
                choices: vec![],
                digest: [0xa2; 32],
                allowed_approvers: vec![],
                idempotency_key: None,
            }),
        )
        .await
        .unwrap();

    let mut seen_events = Vec::new();
    for _ in 0..3 {
        seen_events.push(recv_event_timeout(&stream).await);
    }
    assert_eq!(seen_events[0].kind, "session_updated");
    assert_eq!(seen_events[1].kind, "ask_opened");
    assert_eq!(seen_events[2].kind, "ask_opened");
    assert!(seen_events[2].payload_json.contains("Marker A2"));
    assert!(
        seen_events
            .iter()
            .all(|ev| ev.session_id_hex.as_deref() == Some(sess_a_hex.as_str()))
    );

    // 2. `list_asks(None, false)` returns only Session A asks.
    let visible_asks = read_client.node().list_asks(None, false).await.unwrap();
    assert_eq!(visible_asks.len(), 2);
    assert!(
        visible_asks
            .iter()
            .all(|a| a.session_id_hex == sess_a_hex && a.id_hex != ask_b_id_hex)
    );

    // 3. `reply_ask` with READ-only grant is rejected with EPERM.
    let sess_a_ro = read_client
        .node()
        .open_session(sess_a_hex.clone())
        .await
        .unwrap();
    match sess_a_ro
        .reply_ask(
            ask_a_id_hex.clone(),
            digest_a_hex.clone(),
            "allow".to_string(),
            None,
        )
        .await
        .unwrap_err()
    {
        FfiError::Kernel { code, .. } => assert_eq!(code, KernelErrorCode::Eperm.as_str()),
        other => panic!("expected EPERM on READ-only grant reply_ask, got {other:?}"),
    }

    stream.unwatch().await.unwrap();
    read_client.close().await;

    // Grant 2: scoped to {Session A} with Caps::READ | Caps::APPROVE succeeds on Ask A
    // while still blocked on Ask B.
    let approve_grant = SignedGrant::sign(
        GrantClaims {
            id: GrantId([0x82; 16]),
            issuer: host_node.root_actor(),
            subject: client_node.root_actor(),
            parent_grant_id: None,
            caps: Caps::READ.union(Caps::APPROVE),
            scope: GrantScope {
                sessions: Some([sess_a.id].into_iter().collect()),
                allowed_nodes: Some([host_node.node_id()].into_iter().collect()),
                max_access: AccessMode::ReadOnly,
                net_scope: NetScope::None,
                fs_scope: None,
                allowed_secrets: Default::default(),
            },
            budget: GrantBudget::default(),
            issued_ms: 50_000,
            expires_ms: Some(90_000),
        },
        host_node.signer(),
    )
    .unwrap();
    let approve_grant_json = serde_json::to_string(&vec![approve_grant]).unwrap();

    let approve_client =
        OctoiiClientFfi::connect_tunnel(client_key, peer_addr_json, approve_grant_json)
            .await
            .unwrap();
    let sess_a_rw = approve_client.node().open_session(sess_a_hex).await.unwrap();

    let approved = sess_a_rw
        .reply_ask(ask_a_id_hex, digest_a_hex, "allow".to_string(), None)
        .await
        .unwrap();
    assert_eq!(approved.status, FfiAskStatus::Replied);
    assert_eq!(approved.answer.as_deref(), Some("allow"));
    assert_eq!(
        approved.approver_hex.as_deref(),
        Some(hex::encode(client_node.root_actor().0).as_str())
    );

    // Cross-session reply on Ask B must still be rejected with EPERM.
    match sess_a_rw
        .reply_ask(ask_b_id_hex, digest_b_hex, "allow".to_string(), None)
        .await
        .unwrap_err()
    {
        FfiError::Kernel { code, .. } => assert_eq!(code, KernelErrorCode::Eperm.as_str()),
        other => panic!("expected EPERM on cross-session reply_ask, got {other:?}"),
    }

    approve_client.close().await;
    server.shutdown().await;
}

#[tokio::test]
async fn ffi_uds_artifacts_content_addressed_quota_and_session_isolation() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();

    let node_dir = LocalNode::open(root.join("node")).unwrap();
    let daemon = Daemon::start_with_clock(node_dir, Clock::fixed(30_000))
        .await
        .unwrap();

    let client = OctoiiClientFfi::connect_unix(daemon.socket_path().to_string_lossy().into_owned())
        .await
        .unwrap();
    let node = client.node();

    let session_a = node
        .create_session(
            "artifacts-a".to_string(),
            ws.to_string_lossy().into_owned(),
            false,
            vec![],
        )
        .await
        .unwrap();
    let sess_a_hex = session_a.snapshot().await.unwrap().id_hex;

    let session_b = node
        .create_session(
            "artifacts-b".to_string(),
            ws.to_string_lossy().into_owned(),
            false,
            vec![],
        )
        .await
        .unwrap();

    let stream = client.watch_events(0, Some(sess_a_hex.clone())).await.unwrap();
    // Consume initial SessionUpdated event for Session A.
    let ev_sess = recv_event_timeout(&stream).await;
    assert_eq!(ev_sess.kind, "session_updated");

    // 1. put_artifact writes blob, returns blake3:<64-hex> URI, and emits artifact_stored event.
    let payload_1 = b"hello content-addressed artifact".to_vec();
    let meta_1 = session_a
        .put_artifact(
            "text/plain".to_string(),
            Some("hello.txt".to_string()),
            payload_1.clone(),
            Some("idem-put-1".to_string()),
        )
        .await
        .unwrap();
    assert_eq!(meta_1.hash_hex.len(), 64);
    assert!(
        meta_1
            .hash_hex
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    );
    assert_eq!(meta_1.uri, format!("blake3:{}", meta_1.hash_hex));
    assert_eq!(meta_1.session_id_hex, sess_a_hex);
    assert_eq!(meta_1.size_bytes, payload_1.len() as u64);
    assert_eq!(meta_1.mime, "text/plain");
    assert_eq!(meta_1.name.as_deref(), Some("hello.txt"));
    assert_eq!(meta_1.created_ms, 30_000);

    let ev_stored_1 = recv_event_timeout(&stream).await;
    assert_eq!(ev_stored_1.kind, "artifact_stored");
    assert_eq!(
        ev_stored_1.session_id_hex.as_deref(),
        Some(sess_a_hex.as_str())
    );
    let payload_json: serde_json::Value = serde_json::from_str(&ev_stored_1.payload_json).unwrap();
    assert_eq!(
        payload_json["artifact_stored"]["hash_hex"].as_str(),
        Some(meta_1.hash_hex.as_str())
    );
    assert_eq!(
        payload_json["artifact_stored"]["size_bytes"].as_u64(),
        Some(payload_1.len() as u64)
    );
    assert_eq!(
        payload_json["artifact_stored"]["mime"].as_str(),
        Some("text/plain")
    );

    // 2. get_artifact / stat_artifact / list_artifacts roundtrip consistently.
    let blob_1 = session_a
        .get_artifact(meta_1.hash_hex.clone())
        .await
        .unwrap();
    assert_eq!(blob_1.meta, meta_1);
    assert_eq!(blob_1.bytes, payload_1);

    let stat_1 = session_a
        .stat_artifact(meta_1.hash_hex.clone())
        .await
        .unwrap();
    assert_eq!(stat_1, meta_1);

    let listed_1 = session_a.list_artifacts().await.unwrap();
    assert_eq!(listed_1, vec![meta_1.clone()]);

    // 3. Duplicate upload with same content deduplicates (1 record only, no duplicate event).
    let dup_meta = session_a
        .put_artifact(
            "text/plain".to_string(),
            Some("renamed.txt".to_string()),
            payload_1.clone(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(dup_meta, meta_1);

    let idem_meta = session_a
        .put_artifact(
            "application/octet-stream".to_string(),
            None,
            b"ignored".to_vec(),
            Some("idem-put-1".to_string()),
        )
        .await
        .unwrap();
    assert_eq!(idem_meta, meta_1);
    assert_eq!(session_a.list_artifacts().await.unwrap(), vec![meta_1.clone()]);

    // Put a second distinct artifact so we can assert no extra event slipped between meta_1 and meta_2.
    let payload_2 = b"second artifact".to_vec();
    let meta_2 = session_a
        .put_artifact(
            "application/octet-stream".to_string(),
            None,
            payload_2.clone(),
            None,
        )
        .await
        .unwrap();
    assert_ne!(meta_2.hash_hex, meta_1.hash_hex);
    let ev_stored_2 = recv_event_timeout(&stream).await;
    assert_eq!(ev_stored_2.kind, "artifact_stored");
    let payload_json_2: serde_json::Value = serde_json::from_str(&ev_stored_2.payload_json).unwrap();
    assert_eq!(
        payload_json_2["artifact_stored"]["hash_hex"].as_str(),
        Some(meta_2.hash_hex.as_str())
    );
    assert_eq!(session_a.list_artifacts().await.unwrap().len(), 2);

    // 4. Exceeding MAX_ARTIFACT_BYTES (2 MiB + 1) fails with ENOSPC.
    let oversized_err = session_a
        .put_artifact(
            "application/octet-stream".to_string(),
            Some("too-big.bin".to_string()),
            vec![0x42; MAX_ARTIFACT_BYTES + 1],
            None,
        )
        .await
        .unwrap_err();
    match oversized_err {
        FfiError::Kernel { code, .. } => {
            assert_eq!(code, KernelErrorCode::Enospc.as_str());
        }
        other => panic!("expected ENOSPC for oversized artifact, got {other:?}"),
    }

    // 5. Cross-session isolation: Session B cannot get or stat Session A's hash_hex (ENOENT).
    match session_b
        .get_artifact(meta_1.hash_hex.clone())
        .await
        .unwrap_err()
    {
        FfiError::Kernel { code, .. } => {
            assert_eq!(code, KernelErrorCode::Enoent.as_str());
        }
        other => panic!("expected ENOENT on cross-session get_artifact, got {other:?}"),
    }
    match session_b
        .stat_artifact(meta_1.hash_hex.clone())
        .await
        .unwrap_err()
    {
        FfiError::Kernel { code, .. } => {
            assert_eq!(code, KernelErrorCode::Enoent.as_str());
        }
        other => panic!("expected ENOENT on cross-session stat_artifact, got {other:?}"),
    }
    assert!(session_b.list_artifacts().await.unwrap().is_empty());

    // Malformed hash is also rejected with ENOENT.
    match session_a.get_artifact("not-a-hash".to_string()).await.unwrap_err() {
        FfiError::Kernel { code, .. } => {
            assert_eq!(code, KernelErrorCode::Enoent.as_str());
        }
        other => panic!("expected ENOENT on malformed hash, got {other:?}"),
    }

    stream.unwatch().await.unwrap();
    client.close().await;
    daemon.shutdown().await;
}

#[tokio::test]
async fn ffi_uds_queue_send_steer_coalesce_sanitize_and_persistence() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();

    let node_path = root.join("node");
    let node_dir = LocalNode::open(node_path.clone()).unwrap();
    let daemon = Daemon::start_with_clock(node_dir, Clock::fixed(40_000))
        .await
        .unwrap();

    let client = OctoiiClientFfi::connect_unix(daemon.socket_path().to_string_lossy().into_owned())
        .await
        .unwrap();
    let node = client.node();

    let session = node
        .create_session(
            "queue-e2e".to_string(),
            ws.to_string_lossy().into_owned(),
            false,
            vec![],
        )
        .await
        .unwrap();
    let sid_hex = session.snapshot().await.unwrap().id_hex;

    let stream = client.watch_events(0, Some(sid_hex.clone())).await.unwrap();
    let ev_sess = recv_event_timeout(&stream).await;
    assert_eq!(ev_sess.kind, "session_updated");

    // 1. Untrusted text with forged OSC 7901 + bracketed-paste breakout `\x1b[201~` is stripped cleanly.
    let item1 = session
        .send_message(
            None,
            None,
            "hello \x1b]7901;evil\x07\x1b[201~world".to_string(),
            FfiDeliveryMode::Enqueue,
            Some("queue-idem-1".to_string()),
        )
        .await
        .unwrap();
    assert_eq!(item1.text, "hello world");
    assert!(!item1.text.contains('\x1b'));
    assert_eq!(item1.mode, FfiDeliveryMode::Enqueue);
    assert_eq!(item1.status, FfiQueueItemStatus::Queued);
    assert_eq!(item1.created_ms, 40_000);
    assert_eq!(item1.delivered_ms, None);

    let ev_q1 = recv_event_timeout(&stream).await;
    assert_eq!(ev_q1.kind, "queue_enqueued");
    assert_eq!(ev_q1.session_id_hex.as_deref(), Some(sid_hex.as_str()));

    // Idempotent retry returns the cached QueueItem without duplicating.
    let item1_dup = session
        .send_message(
            None,
            None,
            "ignored duplicate text".to_string(),
            FfiDeliveryMode::Enqueue,
            Some("queue-idem-1".to_string()),
        )
        .await
        .unwrap();
    assert_eq!(item1_dup, item1);

    // 2. `Steer` cuts in front of pending `Enqueue` items.
    let item2_steer = session
        .send_message(
            None,
            None,
            "urgent steer".to_string(),
            FfiDeliveryMode::Steer,
            None,
        )
        .await
        .unwrap();
    assert_eq!(item2_steer.mode, FfiDeliveryMode::Steer);
    let ev_q2 = recv_event_timeout(&stream).await;
    assert_eq!(ev_q2.kind, "queue_enqueued");

    let pending = session.list_queue(None, None, true).await.unwrap();
    assert_eq!(
        pending.iter().map(|i| i.id_hex.clone()).collect::<Vec<_>>(),
        vec![item2_steer.id_hex.clone(), item1.id_hex.clone()]
    );

    // 3. `Coalesce` merges onto the last matching `Queued` item from the same sender + target.
    let coalesced = session
        .send_message(
            None,
            None,
            "second line\x1b[31m!\x1b[0m".to_string(),
            FfiDeliveryMode::Coalesce,
            Some("queue-idem-coalesce".to_string()),
        )
        .await
        .unwrap();
    assert_eq!(coalesced.id_hex, item1.id_hex);
    assert_eq!(coalesced.text, "hello world\nsecond line!");

    let coalesced_idem = session
        .send_message(
            None,
            None,
            "should not append again".to_string(),
            FfiDeliveryMode::Coalesce,
            Some("queue-idem-coalesce".to_string()),
        )
        .await
        .unwrap();
    assert_eq!(coalesced_idem, coalesced);

    let pending_after_coalesce = session.list_queue(None, None, true).await.unwrap();
    assert_eq!(pending_after_coalesce.len(), 2);
    assert_eq!(pending_after_coalesce[0].id_hex, item2_steer.id_hex);
    assert_eq!(pending_after_coalesce[1].id_hex, item1.id_hex);
    assert_eq!(pending_after_coalesce[1].text, "hello world\nsecond line!");

    // 4. `cancel_queue_item` marks item Cancelled; repeating returns EBUSY.
    let cancelled = session
        .cancel_queue_item(item2_steer.id_hex.clone())
        .await
        .unwrap();
    assert_eq!(cancelled.status, FfiQueueItemStatus::Cancelled);

    match session.cancel_queue_item(item2_steer.id_hex.clone()).await.unwrap_err() {
        FfiError::Kernel { code, .. } => assert_eq!(code, KernelErrorCode::Ebusy.as_str()),
        other => panic!("expected EBUSY cancelling already-cancelled item, got {other:?}"),
    }

    // 5. `clear_queue` clears all pending items matching (session, target) while leaving other targets intact.
    let target_hex = "ab".repeat(16);
    let _target_item_a = session
        .send_message(
            Some(target_hex.clone()),
            Some(1),
            "target-msg-a".to_string(),
            FfiDeliveryMode::Enqueue,
            None,
        )
        .await
        .unwrap();
    let _target_item_b = session
        .send_message(
            Some(target_hex.clone()),
            Some(1),
            "target-msg-b".to_string(),
            FfiDeliveryMode::Enqueue,
            None,
        )
        .await
        .unwrap();
    let cleared = session
        .clear_queue(Some(target_hex.clone()), Some(1))
        .await
        .unwrap();
    assert_eq!(cleared, 2);
    assert!(
        session
            .list_queue(Some(target_hex.clone()), Some(1), true)
            .await
            .unwrap()
            .is_empty()
    );

    // One pending item (`coalesced`) remains queued alongside 3 cancelled items.
    assert_eq!(session.list_queue(None, None, true).await.unwrap().len(), 1);
    assert_eq!(session.list_queue(None, None, false).await.unwrap().len(), 4);

    stream.unwatch().await.unwrap();
    client.close().await;
    daemon.shutdown().await;

    // 6. Restart Daemon and verify persisted queue state recovers from disk cleanly.
    let node_reopened = LocalNode::open(node_path).unwrap();
    let daemon2 = Daemon::start_with_clock(node_reopened, Clock::fixed(41_000))
        .await
        .unwrap();
    let client2 = OctoiiClientFfi::connect_unix(daemon2.socket_path().to_string_lossy().into_owned())
        .await
        .unwrap();
    let session2 = client2.node().open_session(sid_hex).await.unwrap();

    let recovered_pending = session2.list_queue(None, None, true).await.unwrap();
    assert_eq!(recovered_pending, vec![coalesced]);

    let recovered_all = session2.list_queue(None, None, false).await.unwrap();
    assert_eq!(recovered_all.len(), 4);
    assert_eq!(
        recovered_all
            .iter()
            .filter(|i| i.status == FfiQueueItemStatus::Cancelled)
            .count(),
        3
    );

    client2.close().await;
    daemon2.shutdown().await;
}
