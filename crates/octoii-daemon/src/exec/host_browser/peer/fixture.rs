use std::convert::Infallible;

use crate::peer_mesh::transport::grants::ExecPeerGrant;
use http_body_util::Full;
use hyper::{Response, header, server::conn::http1, service::service_fn};
use hyper_util::rt::TokioIo;
use tokio::{net::TcpListener, task::JoinSet, time::sleep};
use {
    octoii_core::{Cascade, ProcHost, ProcRef},
    octoii_protocol::syscall::{Syscall, SyscallReply},
};

use super::*;
use crate::exec::{
    browser_port::tests::{WORKSPACE, browser_agent, node, register},
    host_chrome,
    test_hub::run_native_fixture,
};
use crate::store::files;

#[test]
fn authenticated_peer_browser_checks_scope_captures_and_reaps() {
    run_native_fixture(|| async { Box::pin(exercise()).await });
}

async fn exercise() {
    let root = tempfile::tempdir().unwrap();
    let (origin, origin_daemon, outbound) = node(root.path(), "origin").await;
    let (receiver, receiver_daemon, inbound) = node(root.path(), "receiver").await;
    let actor = CallerPrincipal::human_root();
    let host = receiver.host_id();
    let peer = origin.host_id();
    let mut contact = inbound.default_profile();
    contact.name = "browser-receiver".into();
    origin_daemon
        .accept_host_contact(
            host,
            inbound
                .signed_contact(contact, None, origin_daemon.now())
                .unwrap(),
        )
        .await
        .unwrap();
    crate::peer_mesh::transport::grants::grant_exec_peer(
        &origin,
        host,
        receiver.agreement_key(),
        ExecPeerGrant {
            workspace: WORKSPACE,
            generation: 1,
            ceiling: AccessMode::ReadOnly,
        },
    )
    .unwrap();
    let grant = |ceiling| {
        crate::peer_mesh::transport::grants::grant_exec_peer(
            &receiver,
            peer,
            origin.agreement_key(),
            ExecPeerGrant {
                workspace: WORKSPACE,
                generation: 1,
                ceiling,
            },
        )
        .unwrap()
    };

    let SyscallReply::Session(session) = origin_daemon
        .call(
            &actor,
            Syscall::SessionCreate {
                workspace: WORKSPACE,
                title: "Remote browser fixture".into(),
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected origin Session")
    };
    let wrong_workspace = WorkspaceId([0x83; 16]);
    register(
        &receiver_daemon,
        root.path().join("other-checkout"),
        wrong_workspace,
    )
    .await;
    let receiver_daemon = Rc::new(receiver_daemon);
    let dispatcher = tokio::task::spawn_local({
        let receiver_daemon = receiver_daemon.clone();
        async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    connection = inbound.accept() => {
                        let Ok(connection) = connection else { return };
                        let daemon = receiver_daemon.clone();
                        connections.spawn_local(async move { daemon.receive_exec(connection).await });
                    }
                    Some(_) = connections.join_next(), if !connections.is_empty() => {}
                }
            }
        }
    });

    let primary = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let secondary = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .unwrap();
    let port = primary.local_addr().unwrap().port();
    let secondary_port = secondary.local_addr().unwrap().port();
    let layout = Bytes::from(format!(
        r#"<!doctype html><title>Peer workspace</title><button onclick="document.title='Clicked';history.pushState(null,'','/inspected?ephemeral=yes#current')">Primary action</button><iframe src="http://127.0.0.1:{secondary_port}/"></iframe>"#
    ));
    let primary = tokio::task::spawn_local(http(primary, layout));
    let secondary = tokio::task::spawn_local(http(
        secondary,
        Bytes::from_static(b"<!doctype html><button>Secondary frame action</button>"),
    ));

    let rule = |workspace: WorkspaceId, generation, port| {
        serde_json::json!({
            "peer": peer.to_string(), "workspace": workspace.to_string(), "generation": generation, "port": port
        })
    };
    let publication = receiver.directory().join("browser-ports.json");
    let publish =
        |rules| files::publish(&publication, &serde_json::to_vec(&rules).unwrap()).unwrap();
    publish(vec![
        rule(WORKSPACE, 1, port),
        rule(WORKSPACE, 1, secondary_port),
        rule(wrong_workspace, 1, port),
        rule(WORKSPACE, 2, port),
    ]);
    let target = BrowserTarget::HostPort {
        host,
        port,
        path: "/".into(),
    };
    let open = || BrowserRequest::Open {
        session: Some(session.id),
        location: BrowserLocation::Host(host),
        target: target.clone(),
        profile: BrowserProfile::Ephemeral,
        viewport: None,
    };

    assert!(origin_daemon.browser_request(&actor, open()).await.is_err());
    grant(AccessMode::ReadOnly);
    assert!(origin_daemon.browser_request(&actor, open()).await.is_err());
    grant(AccessMode::Full);
    let scope = Scope {
        executor: host,
        handle: BrowserHandle {
            session: session.id,
            id: [0xe3; 16],
        },
        workspace: WORKSPACE,
        generation: 1,
        owner: BrowserOwner::Human,
    };
    for forged in [
        Scope {
            workspace: wrong_workspace,
            ..scope
        },
        Scope {
            generation: 2,
            ..scope
        },
    ] {
        assert!(matches!(
            RemoteChrome::open(&outbound, forged, target.clone(), None).await,
            Err(crate::error::DaemonError::Gate(GateError::Unauthorized))
        ));
    }

    if host_chrome::available() {
        let BrowserReply::Opened(handle) =
            origin_daemon.browser_request(&actor, open()).await.unwrap()
        else {
            panic!("expected a Host Browser")
        };
        // Send the operation over the authenticated stream directly to verify
        // the receiver denies this capability before resolving any file path.
        {
            let entry = origin_daemon
                .browsers
                .host_rows()
                .into_iter()
                .find(|row| row.handle() == handle)
                .expect("missing peer Browser");
            let mut browser = entry.private.lock().await;
            let Engine::Peer(peer) = &mut browser.engine else {
                panic!("expected the peer browser backend");
            };
            let upload = BrowserOp::Upload {
                target: "file-input".into(),
                paths: vec!["must-not-be-read.txt".into()],
            };
            assert!(matches!(
                peer.call(Command::Act(upload)).await,
                Err(crate::error::DaemonError::Gate(GateError::Browser(
                    BrowserError::UnsupportedInScopedBrowser
                )))
            ));
        }
        let view = timeout(Duration::from_secs(8), async {
            loop {
                match origin_daemon
                    .browser_request(
                        &actor,
                        BrowserRequest::Observe {
                            handle,
                            opts: ObserveOptions::default(),
                        },
                    )
                    .await
                {
                    Ok(BrowserReply::Observed(view)) => {
                        if view
                            .elements
                            .iter()
                            .any(|element| element.name == "Secondary frame action")
                        {
                            break view;
                        }
                    }
                    Err(crate::error::DaemonError::Gate(GateError::Browser(
                        BrowserError::StaleElement,
                    ))) => (),
                    result => panic!("observing loaded peer page failed: {result:?}"),
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("approved secondary frame never appeared");
        let reference = view
            .elements
            .iter()
            .find(|element| element.name == "Primary action")
            .expect("primary button missing")
            .reference
            .clone();
        let BrowserReply::Acted(_) = origin_daemon
            .browser_request(
                &actor,
                BrowserRequest::Act {
                    handle,
                    op: BrowserOp::Click { target: reference },
                },
            )
            .await
            .unwrap()
        else {
            panic!("expected click result")
        };
        let view = observe(&origin_daemon, &actor, handle, true).await;
        assert_eq!(view.state.title, "Clicked");
        let screenshot = view
            .screenshot
            .expect("expected signed screenshot evidence");
        let pointer = screenshot.evidence.artifact.content;
        assert_eq!(pointer.origin, host);
        assert_eq!(
            screenshot.evidence.target,
            BrowserTarget::HostPort {
                host,
                port,
                path: "/inspected".into()
            }
        );
        let SyscallReply::ArtifactData(bytes) = origin_daemon
            .call(
                &actor,
                Syscall::ReadArtifact {
                    session: Some(session.id),
                    host: Some(ProcHost::Id(host)),
                    digest: pointer.digest,
                },
            )
            .await
            .unwrap()
        else {
            panic!("expected detached screenshot bytes")
        };
        assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

        assert_eq!(
            origin_daemon
                .browser_request(&actor, BrowserRequest::Close { handle })
                .await
                .unwrap(),
            BrowserReply::Ack,
        );
        assert_reaped(&origin_daemon, &receiver_daemon, handle).await;
        let BrowserReply::Opened(policy_lease) =
            origin_daemon.browser_request(&actor, open()).await.unwrap()
        else {
            panic!("expected a Host Browser with the secondary policy")
        };
        publish(vec![rule(WORKSPACE, 1, port)]);
        assert_reaped(&origin_daemon, &receiver_daemon, policy_lease).await;
        let managed = browser_agent(&origin_daemon, session.id).await;
        let BrowserReply::Opened(owned) = origin_daemon
            .browser_request(&managed, open())
            .await
            .unwrap()
        else {
            panic!("expected a Proc-owned Host Browser")
        };
        let owner = managed.proc_claims().unwrap().instance;
        origin_daemon
            .call(
                &actor,
                Syscall::Stop {
                    target: ProcRef::local(owner.proc_id.to_string()),
                    cascade: Cascade::No,
                },
            )
            .await
            .unwrap();
        assert_reaped(&origin_daemon, &receiver_daemon, owned).await;
        let BrowserReply::Opened(second) =
            origin_daemon.browser_request(&actor, open()).await.unwrap()
        else {
            panic!("expected a second Host Browser")
        };
        crate::peer_mesh::transport::grants::revoke_exec_peer(&receiver, peer, Some(WORKSPACE))
            .unwrap();
        assert_reaped(&origin_daemon, &receiver_daemon, second).await;
    } else {
        eprintln!("system Chrome unavailable, verified authenticated peer scope checks");
    }
    dispatcher.abort();
    primary.abort();
    secondary.abort();
}

async fn observe(
    origin: &ProcManager,
    actor: &CallerPrincipal,
    handle: BrowserHandle,
    screenshot: bool,
) -> Box<PageView> {
    let BrowserReply::Observed(view) = origin
        .browser_request(
            actor,
            BrowserRequest::Observe {
                handle,
                opts: ObserveOptions {
                    screenshot,
                    after: None,
                },
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected PageView")
    };
    view
}

async fn assert_reaped(origin: &ProcManager, receiver: &ProcManager, handle: BrowserHandle) {
    timeout(Duration::from_secs(8), async {
        loop {
            origin.reap_host_browsers().await;
            if !origin.browsers.has_host(handle) && receiver.browsers.inbound_is_empty() {
                return;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("revoked Host Browser still had a live lease");
}

async fn http(listener: TcpListener, body: Bytes) {
    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            connection = listener.accept() => {
                let (stream, _) = connection.unwrap();
                let body = body.clone();
                tasks.spawn_local(async move {
                    let handler = service_fn(move |_| {
                        let body = body.clone();
                        async move {
                            let mut response = Response::new(Full::new(body));
                            response.headers_mut().insert(header::CONTENT_TYPE, header::HeaderValue::from_static("text/html"));
                            Ok::<_, Infallible>(response)
                        }
                    });
                    let _ = http1::Builder::new().keep_alive(false).serve_connection(TokioIo::new(stream), handler).await;
                });
            }
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
        }
    }
}
