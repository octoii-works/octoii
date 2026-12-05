use super::*;
use crate::exec_protocol::{ExecAuthority, ExecRequest, ExecTarget, OriginFence};
use octoii_core::proc_kernel::{ProcId, ProcInstance, SessionId};
use octoii_runtime::ExecPeerGrant;
use octoii_sandbox::remote::{RemoteFrame, RemoteRequest, RemoteResponse};
use octoii_tunnel::Via;

const WORKSPACE: WorkspaceId = WorkspaceId([0x24; 16]);
const GENERATION: u64 = 7;

async fn profile(root: &Path, name: &str) -> LocalProfile {
    LocalProfile::init(&root.join(name)).await.unwrap()
}

fn id(profile: &LocalProfile) -> HostId {
    HostId(profile.device_id().0)
}

fn grant(receiver: &LocalProfile, caller: &LocalProfile, ceiling: AccessMode) {
    receiver
        .grant_exec_peer(
            id(caller),
            ExecPeerGrant {
                workspace: WORKSPACE,
                generation: GENERATION,
                ceiling,
            },
        )
        .unwrap();
}

fn direct(endpoint: &ExecEndpoint) -> PeerAddr {
    let address = endpoint.address();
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

#[tokio::test]
async fn independent_profiles_exchange_exec_frames_and_revalidate_live_grants() {
    let root = tempfile::tempdir().unwrap();
    let origin = profile(root.path(), "origin").await;
    let receiver = profile(root.path(), "receiver").await;
    let left = ExecEndpoint::bind(&origin, vec![]).await.unwrap();
    let right = ExecEndpoint::bind(&receiver, vec![]).await.unwrap();
    grant(&receiver, &origin, AccessMode::Auto);
    right.publish_address(&direct(&right)).unwrap();
    set_route(
        &origin,
        id(&receiver),
        &receiver.directory().join(ADDRESS_FILE),
        Some("vps"),
    )
    .unwrap();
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
        receiver.revoke_exec_peer(id(&origin), None).unwrap();
        grant(&receiver, &origin, AccessMode::Auto);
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

    let actual = direct(&wrong);
    assert!(matches!(
        bad_route_dialer
            .dial_at(id(&expected), actual.clone())
            .await,
        Err(ExecPeerError::WrongPeer)
    ));
    let forged = PeerAddr {
        peer: right.address().peer,
        ..actual
    };
    // Route claims the right identity, but the UDP listener owns a different key.
    assert!(!matches!(
        timeout(
            Duration::from_secs(2),
            bad_route_dialer.dial_at(id(&expected), forged)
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
    let caller = left.dial_at(id(&expected), address).await.unwrap();
    let receiver = right.accept().await.unwrap();
    assert_eq!(caller.peer(), id(&expected));
    assert_eq!(receiver.peer(), id(&origin));
}
