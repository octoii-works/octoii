//! End-to-end integration tests for `octoii-ffi` against real `octoii-daemon` over UDS and QUIC.

use octoii_core::{
    AccessMode, Caps, GrantBudget, GrantClaims, GrantId, GrantScope, KernelErrorCode, NetScope,
    SessionId, SignedGrant,
};
use octoii_daemon::Daemon;
use octoii_daemon::kernel::Microkernel;
use octoii_daemon::tunnel::TunnelServer;
use octoii_ffi::{FfiError, FfiSessionStatus, OctoiiClientFfi};
use octoii_layout::SessionLayout;
use octoii_runtime::{HostClock, NodeProfile};

#[tokio::test]
async fn ffi_uds_end_to_end_session_layout_and_fs_read() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let ws = root.join("workspace");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("notes.txt"), "alpha\nbeta\ngamma\ndelta\n").unwrap();

    let profile = NodeProfile::open(root.join("profile")).unwrap();
    let daemon = Daemon::start_with_clock(profile, HostClock::fixed(10_000))
        .await
        .unwrap();

    let client = OctoiiClientFfi::connect_unix(daemon.socket_path().to_string_lossy().into_owned())
        .await
        .unwrap();
    let node = client.node();

    // 1. Node info & metrics
    let info = node.info().await.unwrap();
    assert_eq!(info.host_id_hex, hex::encode(daemon.host_id().0));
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

    client.close().await;
    daemon.shutdown().await;
}

#[tokio::test]
async fn ffi_quic_tunnel_end_to_end_grant_auth_and_revocation() {
    let dir = tempfile::tempdir().unwrap();
    let host_profile = NodeProfile::open(dir.path().join("host")).unwrap();
    let client_profile = NodeProfile::open(dir.path().join("client")).unwrap();

    let clock = HostClock::fixed(50_000);
    let kernel = Microkernel::new(host_profile.clone(), clock).unwrap();
    let server = TunnelServer::bind(kernel.clone()).await.unwrap();

    let peer_addr_json = serde_json::to_string(&server.addr()).unwrap();
    let client_key = client_profile.signer().to_bytes().to_vec();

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
            issuer: host_profile.root_actor(),
            subject: client_profile.root_actor(),
            parent_grant_id: None,
            caps: Caps::READ,
            scope: GrantScope {
                sessions: None,
                allowed_nodes: Some([host_profile.host_id()].into_iter().collect()),
                max_access: AccessMode::ReadOnly,
                net_scope: NetScope::None,
                fs_scope: None,
                allowed_secrets: Default::default(),
            },
            budget: GrantBudget::default(),
            issued_ms: 40_000,
            expires_ms: Some(90_000),
        },
        host_profile.signer(),
    )
    .unwrap();
    let grant_chain_json = serde_json::to_string(&vec![grant]).unwrap();

    let auth_client =
        OctoiiClientFfi::connect_tunnel(client_key, peer_addr_json, grant_chain_json)
            .await
            .unwrap();
    let info = auth_client.node().info().await.unwrap();
    assert_eq!(info.host_id_hex, hex::encode(host_profile.host_id().0));

    // Scenario C: instant grant revocation immediately blocks subsequent calls with EPERM
    kernel.ring0().revoke_grant(grant_id);
    match auth_client.node().info().await.unwrap_err() {
        FfiError::Kernel { code, .. } => assert_eq!(code, KernelErrorCode::Eperm.as_str()),
        other => panic!("expected EPERM after grant revocation, got {other:?}"),
    }

    auth_client.close().await;
    server.shutdown().await;
}
