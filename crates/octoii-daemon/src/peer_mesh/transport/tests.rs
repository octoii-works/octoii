use super::*;
use crate::peer_mesh::protocol::{ExecAuthority, ExecRequest, ExecTarget, OriginFence};
use crate::peer_mesh::transport::grants::ExecPeerGrant;
use octoii_core::{ProcId, ProcInstance, SessionId};
use octoii_exec_proto::frame::{RemoteFrame, RemoteRequest, RemoteResponse};
use octoii_tunnel::Via;
use std::{fs, os::unix::fs::PermissionsExt, path::Path};

const WORKSPACE: WorkspaceId = WorkspaceId([0x24; 16]);
const GENERATION: u64 = 7;

async fn profile(root: &Path, name: &str) -> LocalProfile {
    crate::test_profile::init(&root.join(name)).await.unwrap()
}

fn id(profile: &LocalProfile) -> HostId {
    profile.host_id()
}

fn grant(receiver: &LocalProfile, caller: &LocalProfile, ceiling: AccessMode) {
    crate::peer_mesh::transport::grants::grant_exec_peer(
        receiver,
        id(caller),
        caller.agreement_key(),
        ExecPeerGrant {
            workspace: WORKSPACE,
            generation: GENERATION,
            ceiling,
        },
    )
    .unwrap();
}

fn direct(endpoint: &ExecEndpoint) -> PeerAddr {
    let address = endpoint.0.tunnel.addr();
    let socket = address
        .direct
        .iter()
        .copied()
        .find(|addr| addr.is_ipv4() && !addr.ip().is_loopback())
        .or_else(|| address.direct.iter().copied().find(|addr| addr.is_ipv4()))
        .or_else(|| address.direct.first().copied())
        .expect("tunnel is bound to a real UDP socket");
    PeerAddr::new(address.peer).with_direct(socket)
}

fn contact(endpoint: &ExecEndpoint, name: &str) -> HostContact {
    let mut profile = endpoint.default_profile();
    profile.name = name.into();
    endpoint.signed_contact(profile, None, 10).unwrap()
}

#[tokio::test]
async fn independent_profiles_exchange_exec_frames_and_revalidate_live_grants() {
    let root = tempfile::tempdir().unwrap();
    let origin = profile(root.path(), "origin").await;
    let receiver = profile(root.path(), "receiver").await;
    let publication = receiver.directory().join("host-publication.json");
    fs::write(&publication, br#"{"name":"vps","ceiling":"Auto"}"#).unwrap();
    fs::set_permissions(&publication, fs::Permissions::from_mode(0o600)).unwrap();
    let left = ExecEndpoint::bind(&origin, vec![]).await.unwrap();
    let right = ExecEndpoint::bind(&receiver, vec![]).await.unwrap();
    // Even a previously issued, wider grant is bounded by the loaded ceiling.
    grant(&receiver, &origin, AccessMode::Full);
    let published = contact(&right, "fixture");
    assert_eq!(published.profile.name, "vps");
    assert_eq!(published.profile.ceiling, AccessMode::Auto);
    left.replace_contacts(vec![published]).unwrap();
    assert!(matches!(
        left.dial(id(&receiver)).await,
        Err(ExecPeerError::Unauthorized)
    ));
    grant(&origin, &receiver, AccessMode::ReadOnly);
    let resolved = left.resolve("vps").unwrap();
    assert_eq!(resolved, id(&receiver));

    let mut outgoing = left.dial(resolved).await.unwrap();
    let mut incoming = right.accept().await.unwrap();
    assert_eq!(outgoing.session.path().unwrap().via, Via::Direct);
    assert_eq!(outgoing.peer(), id(&receiver));
    assert_eq!(incoming.peer(), id(&origin));
    assert_eq!(incoming.challenge(), outgoing.challenge());
    assert_ne!(incoming.challenge(), [0; 32]);
    assert!(
        incoming
            .authorize(WORKSPACE, GENERATION, AccessMode::ReadOnly)
            .is_ok()
    );
    assert!(
        incoming
            .authorize(WORKSPACE, GENERATION, AccessMode::Auto)
            .is_ok()
    );
    for (workspace, generation, mode) in [
        (WorkspaceId([0x25; 16]), GENERATION, AccessMode::Auto),
        (WORKSPACE, GENERATION + 1, AccessMode::Auto),
        (WORKSPACE, GENERATION, AccessMode::Full),
    ] {
        assert!(matches!(
            incoming.authorize(workspace, generation, mode),
            Err(ExecPeerError::Unauthorized)
        ));
    }

    let target = ExecTarget {
        executor: id(&receiver),
        session: SessionId([2; 16]),
        volume: [3; 16],
        workspace: WORKSPACE,
        checkout_generation: GENERATION,
        instance: ProcInstance {
            proc_id: ProcId([4; 16]),
            instance_gen: 1,
        },
    };
    let fence = OriginFence {
        authority: ExecAuthority {
            writer: id(&origin),
            writer_generation: 1,
            lease_epoch: 9,
        },
        target,
        caller_ceiling: AccessMode::Auto,
        expires_ms: 10,
    };
    let request = RemoteFrame::Request {
        id: 1,
        request: RemoteRequest::Poll {
            key: target.effect_key(9),
        },
    };
    let payload = ExecRequest::sign(fence, &outgoing.challenge(), left.signer(), &request)
        .unwrap()
        .encode()
        .unwrap();
    outgoing.send(payload.clone()).await.unwrap();
    let received = incoming.recv().await.unwrap().unwrap();
    assert_eq!(
        ExecRequest::decode(&received)
            .unwrap()
            .verify(incoming.peer(), &incoming.challenge(), 1)
            .unwrap(),
        (fence, request)
    );
    let reply = RemoteFrame::Response {
        id: 1,
        response: RemoteResponse::Ack,
    };
    incoming.send(reply.encode().unwrap()).await.unwrap();
    assert_eq!(
        RemoteFrame::decode(outgoing.recv().await.unwrap().unwrap()).unwrap(),
        reply
    );

    // Regranting the same operation cannot resurrect the connection's old revision.
    let (closed, ()) = tokio::join!(timeout(Duration::from_secs(3), incoming.recv()), async {
        tokio::task::yield_now().await;
        crate::peer_mesh::transport::grants::revoke_exec_peer(&receiver, id(&origin), None)
            .unwrap();
        grant(&receiver, &origin, AccessMode::Full);
    },);
    assert!(matches!(closed, Ok(Err(ExecPeerError::Unauthorized))));
    let renewed = left.dial(resolved).await.unwrap();
    let second_server = right.accept().await.unwrap();
    assert_eq!(renewed.challenge(), second_server.challenge());
    assert_ne!(renewed.challenge(), incoming.challenge());
    assert!(
        ExecRequest::decode(&payload)
            .unwrap()
            .verify(second_server.peer(), &second_server.challenge(), 1)
            .is_err()
    );
    crate::peer_mesh::transport::grants::revoke_exec_peer(&origin, id(&receiver), None).unwrap();
    assert!(matches!(
        renewed.current_grants(),
        Err(ExecPeerError::Unauthorized)
    ));
}

#[tokio::test]
async fn exact_peer_pinning_and_admission_reject_wrong_identities() {
    let root = tempfile::tempdir().unwrap();
    let origin = profile(root.path(), "origin").await;
    let expected = profile(root.path(), "expected").await;
    let impostor = profile(root.path(), "impostor").await;
    let misrouted = profile(root.path(), "misrouted").await;
    let left = ExecEndpoint::bind(&origin, vec![]).await.unwrap();
    let right = ExecEndpoint::bind(&expected, vec![]).await.unwrap();
    let wrong = ExecEndpoint::bind(&impostor, vec![]).await.unwrap();
    let bad_route_dialer = ExecEndpoint::bind(&misrouted, vec![]).await.unwrap();
    grant(&impostor, &misrouted, AccessMode::Auto);

    let mut forged = contact(&wrong, "expected");
    forged.host_id = id(&expected);
    assert!(matches!(
        bad_route_dialer.dial_contact(&forged).await,
        Err(ExecPeerError::Contact(_))
    ));
    grant(&misrouted, &expected, AccessMode::ReadOnly);
    let wrong_addr = direct(&wrong).direct[0];
    let signed_but_wrong_address = HostContact::sign(
        right.default_profile(),
        vec![EndpointCandidate::direct(wrong_addr)],
        Some(wrong_addr.to_string()),
        false,
        10,
        right.signer(),
    )
    .unwrap();
    assert!(!matches!(
        timeout(
            Duration::from_secs(2),
            bad_route_dialer.dial_contact(&signed_but_wrong_address)
        )
        .await,
        Ok(Ok(_))
    ));
    assert!(
        timeout(Duration::from_millis(100), wrong.accept())
            .await
            .is_err()
    );

    let address = direct(&right);
    let rejected = left.0.tunnel.connect(address.clone(), ALPN).await.unwrap();
    assert!(matches!(
        timeout(Duration::from_secs(2), rejected.closed()).await.unwrap(),
        octoii_tunnel::SessionError::ApplicationClosed { code, .. } if code == u64::from(UNAUTHORIZED_CODE)
    ));
    assert!(
        timeout(Duration::from_millis(100), right.accept())
            .await
            .is_err()
    );

    grant(&expected, &origin, AccessMode::Auto);
    grant(&origin, &expected, AccessMode::ReadOnly);
    left.replace_contacts(vec![contact(&right, "expected")])
        .unwrap();
    let caller = left.dial(id(&expected)).await.unwrap();
    let receiver = right.accept().await.unwrap();
    assert_eq!(caller.peer(), id(&expected));
    assert_eq!(receiver.peer(), id(&origin));
}

#[tokio::test]
async fn exec_rejects_an_enrolled_peer_that_only_offers_classical_key_exchange() {
    use iroh::{Endpoint, EndpointAddr, PublicKey, RelayMode, SecretKey, endpoint::presets};
    use rustls::NamedGroup;

    let root = tempfile::tempdir().unwrap();
    let origin = profile(root.path(), "classical-origin").await;
    let receiver = profile(root.path(), "receiver").await;
    grant(&receiver, &origin, AccessMode::Full);
    let right = ExecEndpoint::bind(&receiver, vec![]).await.unwrap();

    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    provider
        .kx_groups
        .retain(|group| group.name() == NamedGroup::X25519);
    let classical = Endpoint::builder(presets::Empty)
        .crypto_provider(Arc::new(provider))
        .secret_key(SecretKey::from_bytes(&origin.device_signer().to_bytes()))
        .relay_mode(RelayMode::Disabled)
        .bind()
        .await
        .unwrap();
    let address = direct(&right);
    let target = EndpointAddr::new(PublicKey::from_bytes(address.peer.as_bytes()).unwrap())
        .with_ip_addr(address.direct[0]);
    let connection = timeout(DIAL_TIMEOUT, classical.connect(target, ALPN))
        .await
        .unwrap()
        .unwrap();
    let handshake = connection
        .handshake_data()
        .unwrap()
        .downcast::<noq::crypto::rustls::HandshakeData>()
        .unwrap();
    assert_eq!(
        handshake.negotiated_key_exchange_group,
        Some(NamedGroup::X25519)
    );

    let error = timeout(HANDSHAKE_TIMEOUT, connection.closed())
        .await
        .unwrap();
    assert!(
        matches!(error, noq::ConnectionError::ApplicationClosed(close)
        if close.error_code.into_inner() == u64::from(UNAUTHORIZED_CODE))
    );
    assert!(
        timeout(Duration::from_millis(50), right.accept())
            .await
            .is_err()
    );
    classical.close().await;
    right.close().await;
}

#[tokio::test]
async fn no_relay_filters_relay_candidates_and_resolves_tailnet_pins_without_dns() {
    let key = SigningKey::from_bytes(&[18; 32]);
    let id = HostId::from_verifying_key(&key.verifying_key());
    let lan: SocketAddr = "192.168.1.3:4182".parse().unwrap();
    let tailnet: SocketAddr = "100.87.99.5:4182".parse().unwrap();
    let public: SocketAddr = "192.0.2.7:4182".parse().unwrap();
    let contact = HostContact::sign(
        HostProfile {
            host_id: id,
            name: "workstation".into(),
            os: "linux".into(),
            arch: "aarch64".into(),
            tags: vec![],
            repos: vec![],
            online: true,
            ceiling: AccessMode::ReadOnly,
            updated_at_ms: 0,
        },
        vec![
            EndpointCandidate::Lan(lan),
            EndpointCandidate::Tailnet(tailnet),
            EndpointCandidate::Public(public),
            EndpointCandidate::Relay("https://relay.example/".into()),
        ],
        None,
        true,
        10,
        &key,
    )
    .unwrap();
    let peer = PeerId::from_bytes(id.0).unwrap();
    let (lan_group, public_group, relay_group) = route_candidates(&contact, peer, false, vec![]);
    assert_eq!(
        lan_group.direct,
        [lan, tailnet]
            .into_iter()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>()
    );
    assert_eq!(public_group.direct, [public]);
    assert!(relay_group.relays.is_empty());
    assert_eq!(
        pinned_addresses(&contact, "workstation.tailnet.ts.net:41642", false, &[])
            .await
            .unwrap(),
        ["100.87.99.5:41642".parse::<SocketAddr>().unwrap()]
    );
    assert!(
        pinned_addresses(&contact, "unresolved.example:41642", false, &[])
            .await
            .is_err()
    );
}
