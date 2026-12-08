use std::{
    net::{IpAddr, SocketAddr},
    os::unix::fs::PermissionsExt as _,
    path::PathBuf,
    sync::Arc,
};

use crate::peer_mesh::transport::grants::ExecPeerGrant;
use octoii_ai::{
    drivers,
    models::{Host, Models, Provider},
};
use octoii_runtime::llm::{Credential, CredentialStore, Credentials, MockTransport};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    sync::mpsc,
};
use {
    octoii_core::{Capability, DriverKind, ProcKind, SpawnRequest},
    octoii_protocol::syscall::{Syscall, SyscallReply},
};

use super::*;
use crate::LocalProfile;

pub(in crate::exec) const WORKSPACE: WorkspaceId = WorkspaceId([0x72; 16]);
const OTHER: WorkspaceId = WorkspaceId([0x73; 16]);

#[test]
fn browser_port_limits_and_registration_are_per_resident() {
    let first = PortLeasePool::default();
    let second = PortLeasePool::default();
    let mut leases = Vec::new();
    for port in 8000..8000 + MAX_LEASES as u16 {
        let mut lease = first.reserve().unwrap();
        lease.bind(port, 1000).unwrap();
        leases.push(lease);
    }
    assert!(first.reserve().is_err());

    let mut second_lease = second.reserve().unwrap();
    second_lease.bind(8000, 2000).unwrap();
    leases.pop();
    let mut replacement = first.reserve().unwrap();
    assert!(replacement.bind(8000, 3000).is_err());
    replacement
        .bind(8000 + MAX_LEASES as u16 - 1, 3000)
        .unwrap();
}

#[test]
fn independent_peers_enforce_browser_port_scope_and_lifetime() {
    super::super::test_hub::run_native_fixture(|| async {
        Box::pin(verify_port()).await;
    });
}

async fn verify_port() {
    let temp = tempfile::tempdir().unwrap();
    let (origin, origin_daemon, outbound) = node(temp.path(), "origin").await;
    let (receiver, receiver_daemon, inbound) = node(temp.path(), "receiver").await;
    let human = CallerPrincipal::human_root();
    let SyscallReply::Session(session) = origin_daemon
        .call(
            &human,
            Syscall::SessionCreate {
                workspace: WORKSPACE,
                title: "Browser fixture".into(),
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected Session");
    };
    let host = receiver.host_id();
    let peer = origin.host_id();
    let mut profile = inbound.default_profile();
    profile.name = "browser-host".into();
    origin_daemon
        .accept_host_contact(
            host,
            inbound
                .signed_contact(profile, None, origin_daemon.now())
                .unwrap(),
        )
        .await
        .unwrap();
    grant(&origin, &receiver);

    let service = TcpListener::bind(loopback(0)).await.unwrap();
    let allowed = service.local_addr().unwrap().port();
    let scope = Scope {
        host,
        workspace: WORKSPACE,
        generation: 1,
        port: allowed,
    };
    register(&receiver_daemon, temp.path().join("ungranted-work"), OTHER).await;
    let other_scope = Scope {
        workspace: OTHER,
        ..scope
    };
    let stale_scope = Scope {
        generation: 2,
        ..scope
    };
    let outside = bind_nonloopback(&inbound).await;
    let outside_port = outside
        .as_ref()
        .map(|socket| socket.local_addr().unwrap().port());
    publish(
        &receiver,
        peer,
        [scope, other_scope, stale_scope]
            .into_iter()
            .chain(outside_port.map(|port| Scope { port, ..scope })),
    );

    let (seen_tx, mut seen) = mpsc::unbounded_channel();
    let (closed_tx, mut closed) = mpsc::unbounded_channel();
    let web = tokio::task::spawn_local(serve_fixture(service, seen_tx, closed_tx));
    let dispatch = tokio::task::spawn_local(async move {
        let mut requests = JoinSet::new();
        let daemon = Rc::new(receiver_daemon);
        loop {
            tokio::select! {
                connection = inbound.accept() => {
                    let Ok(connection) = connection else { return };
                    let daemon = daemon.clone();
                    requests.spawn_local(async move { daemon.receive_exec(connection).await });
                }
                Some(_) = requests.join_next(), if !requests.is_empty() => {}
            }
        }
    });

    assert!(
        origin_daemon
            .open_browser_port(&human, session.id, host, allowed)
            .await
            .is_err(),
        "a port publication does not authenticate an ungranted inbound peer",
    );
    grant(&receiver, &origin);
    for scope in [
        other_scope,
        stale_scope,
        Scope {
            port: if allowed == 3000 { 3001 } else { 3000 },
            ..scope
        },
    ] {
        assert!(matches!(
            exchange(&outbound, scope, PortRequest::Probe)
                .await
                .unwrap(),
            Reply::Denied
        ));
    }
    let mut connection = outbound.dial(host).await.unwrap();
    let mut wire = HOST_PORT_TAG.to_vec();
    wire.extend(
        postcard::to_stdvec(&Query {
            scope: Scope {
                host: peer,
                ..scope
            },
            request: PortRequest::Probe,
        })
        .unwrap(),
    );
    connection.send(wire.into()).await.unwrap();
    let reply = timeout(CONNECT_LIMIT, connection.recv())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(
        postcard::from_bytes(&reply).unwrap(),
        Reply::Denied
    ));
    drop(connection);
    if let Some(port) = outside_port {
        assert_ne!(port, allowed);
        assert!(matches!(
            exchange(
                &outbound,
                Scope { port, ..scope },
                PortRequest::Read {
                    method: ReadMethod::Get,
                    path: "/".into()
                }
            )
            .await
            .unwrap(),
            Reply::Unavailable
        ));
    }

    let browser = origin_daemon
        .open_browser_port(&human, session.id, host, allowed)
        .await
        .unwrap();
    let authority = browser.origin().strip_prefix("http://").unwrap().to_owned();
    let token_path = browser
        .base_url()
        .strip_prefix(browser.origin())
        .unwrap()
        .to_owned();
    for (method, path, host, extra) in [
        ("GET", "/path", authority.as_str(), ""),
        ("GET", token_path.as_str(), "foreign.test", ""),
        (
            "GET",
            token_path.as_str(),
            authority.as_str(),
            "Origin: https://foreign.test\r\n",
        ),
        (
            "GET",
            token_path.as_str(),
            authority.as_str(),
            "Sec-Fetch-Site: cross-site\r\n",
        ),
        (
            "POST",
            token_path.as_str(),
            authority.as_str(),
            "Content-Length: 0\r\n",
        ),
    ] {
        assert!(
            request(&authority, method, path, host, extra)
                .await
                .starts_with("HTTP/1.1 403")
        );
    }
    assert!(seen.try_recv().is_err());

    let path = format!("{token_path}page?fixture=yes");
    let response = request(
        &authority,
        "GET",
        &path,
        &authority,
        "Cookie: local=secret\r\nAuthorization: Bearer secret\r\nProxy-Authorization: Basic secret\r\n",
    ).await;
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(response.ends_with("fixture content"), "{response}");
    assert!(response.contains("referrer-policy: no-referrer"));
    assert!(response.contains("script-src 'none'"));
    assert!(!response.to_ascii_lowercase().contains("set-cookie"));
    assert!(
        !response
            .to_ascii_lowercase()
            .contains("access-control-allow-origin")
    );
    let forwarded = event(&mut seen).await;
    assert!(forwarded.starts_with("GET /page?fixture=yes HTTP/1.1\r\n"));
    assert!(forwarded.contains(&format!("host: 127.0.0.1:{allowed}\r\n")));
    assert!(!forwarded.contains("secret"));
    assert!(!forwarded.contains(&token_path));
    let response = request(&authority, "HEAD", &path, &authority, "").await;
    assert!(response.starts_with("HTTP/1.1 200"));
    assert!(response.ends_with("\r\n\r\n"));
    assert!(
        event(&mut seen)
            .await
            .starts_with("HEAD /page?fixture=yes ")
    );
    let response = request(
        &authority,
        "GET",
        &format!("{token_path}redirect"),
        &authority,
        "",
    )
    .await;
    assert!(response.starts_with("HTTP/1.1 502"));
    assert!(!response.to_ascii_lowercase().contains("location:"));
    assert!(event(&mut seen).await.starts_with("GET /redirect "));

    let mut pending = start_request(
        &authority,
        "GET",
        &format!("{token_path}hold"),
        &authority,
        "",
    )
    .await;
    assert!(event(&mut seen).await.starts_with("GET /hold "));
    drop(browser);
    let mut discarded = Vec::new();
    let result = timeout(Duration::from_secs(2), pending.read_to_end(&mut discarded)).await;
    assert!(matches!(result, Ok(Ok(0)) | Ok(Err(_))));
    assert!(
        timeout(Duration::from_secs(3), closed.recv())
            .await
            .unwrap()
            .is_some()
    );
    assert!(TcpStream::connect(&authority).await.is_err());

    let browser = origin_daemon
        .open_browser_port(&human, session.id, host, allowed)
        .await
        .unwrap();
    let authority = browser.origin().strip_prefix("http://").unwrap();
    let url = browser.base_url();
    let path = url.strip_prefix(browser.origin()).unwrap();
    publish(&receiver, peer, []);
    assert!(
        request(authority, "GET", path, authority, "")
            .await
            .starts_with("HTTP/1.1 403")
    );
    assert!(seen.try_recv().is_err());

    publish(&receiver, peer, [scope]);
    let mut pending = start_request(authority, "GET", &format!("{path}hold"), authority, "").await;
    assert!(event(&mut seen).await.starts_with("GET /hold "));
    crate::peer_mesh::transport::grants::revoke_exec_peer(&receiver, peer, Some(WORKSPACE))
        .unwrap();
    let mut response = Vec::new();
    timeout(Duration::from_secs(3), pending.read_to_end(&mut response))
        .await
        .unwrap()
        .unwrap();
    assert!(!response.starts_with(b"HTTP/1.1 200"));
    assert!(
        timeout(Duration::from_secs(3), closed.recv())
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        origin_daemon
            .open_browser_port(&human, session.id, host, allowed)
            .await
            .is_err()
    );
    assert!(seen.try_recv().is_err());

    grant(&receiver, &origin);
    let agent = browser_agent(&origin_daemon, session.id).await;
    let SyscallReply::Session(other_session) = origin_daemon
        .call(
            &human,
            Syscall::SessionCreate {
                workspace: WORKSPACE,
                title: "Wrong Browser Session".into(),
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected another Session");
    };
    assert!(matches!(
        origin_daemon
            .open_browser_port(&agent, other_session.id, host, allowed)
            .await,
        Err(crate::error::DaemonError::Gate(GateError::Unauthorized))
    ));
    let mut browser = origin_daemon
        .open_browser_port(&agent, session.id, host, allowed)
        .await
        .unwrap();
    let (window, active) = watch::channel(());
    browser.bind_window(active).unwrap();
    let authority = browser.origin().strip_prefix("http://").unwrap();
    let url = browser.base_url();
    let path = url.strip_prefix(browser.origin()).unwrap();
    let mut pending = start_request(authority, "GET", &format!("{path}hold"), authority, "").await;
    assert!(event(&mut seen).await.starts_with("GET /hold "));
    drop(window);
    let mut discarded = Vec::new();
    let result = timeout(Duration::from_secs(2), pending.read_to_end(&mut discarded)).await;
    assert!(matches!(result, Ok(Ok(0)) | Ok(Err(_))));
    assert!(
        timeout(Duration::from_secs(3), closed.recv())
            .await
            .unwrap()
            .is_some()
    );
    assert!(TcpStream::connect(authority).await.is_err());
    dispatch.abort();
    web.abort();
}

pub(in crate::exec) async fn browser_agent(
    daemon: &ProcManager,
    session: SessionId,
) -> CallerPrincipal {
    let SyscallReply::Spawned(agent) = daemon
        .call(
            &CallerPrincipal::human_root(),
            Syscall::Spawn {
                session,
                spec: SpawnRequest {
                    kind: ProcKind::Agent,
                    driver: DriverKind::Builtin,
                    granted_caps: [Capability::BrowserOpen].into_iter().collect(),
                    ..Default::default()
                },
            },
        )
        .await
        .unwrap()
    else {
        panic!("expected a managed Agent");
    };
    let claims = timeout(Duration::from_secs(3), async {
        loop {
            {
                let mut state = ExecContext::clone(&daemon.state);
                let instance = agent.instance();
                state.refresh(instance, daemon.now()).await.unwrap();
                if state.kernel.proc(instance).unwrap().state.accepts_input() {
                    break state
                        .kernel
                        .proc_claims(instance, daemon.now() + 60_000)
                        .unwrap();
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    CallerPrincipal::from_proc_claims(claims)
}

pub(in crate::exec) async fn node(
    root: &Path,
    label: &str,
) -> (LocalProfile, ProcManager, ExecEndpoint) {
    let profile = crate::test_profile::init(&root.join(label)).await.unwrap();
    let endpoint = ExecEndpoint::bind(&profile, vec![]).await.unwrap();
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
    let models = Arc::new(Models::new(
        Host {
            credentials,
            transport: Arc::new(MockTransport::default()),
            new_id: Arc::new(|| "fixture".into()),
            clock: Arc::new(|| 1_000),
        },
        vec![Provider::of(Arc::new(drivers::OPENAI))],
        catalogue,
    ));
    let mut daemon = ProcManager::open(
        &profile,
        profile.directory().join(octoii_protocol::rpc::SOCKET_NAME),
        Some((models, model)),
    )
    .await
    .unwrap();
    daemon
        .install_exec_endpoint(endpoint.clone())
        .await
        .unwrap();
    register(&daemon, root.join(format!("{label}-work")), WORKSPACE).await;
    (profile, daemon, endpoint)
}

pub(in crate::exec) async fn register(daemon: &ProcManager, path: PathBuf, id: WorkspaceId) {
    std::fs::create_dir(&path).unwrap();
    daemon
        .call(
            &CallerPrincipal::human_root(),
            Syscall::WorkspaceRegister { path, id: Some(id) },
        )
        .await
        .unwrap();
}

fn grant(receiver: &LocalProfile, caller: &LocalProfile) {
    crate::peer_mesh::transport::grants::grant_exec_peer(
        receiver,
        caller.host_id(),
        caller.agreement_key(),
        ExecPeerGrant {
            workspace: WORKSPACE,
            generation: 1,
            ceiling: AccessMode::ReadOnly,
        },
    )
    .unwrap();
}

fn publish(profile: &LocalProfile, peer: HostId, scopes: impl IntoIterator<Item = Scope>) {
    let path: PathBuf = profile.directory().join(POLICY_FILE);
    let rules = scopes
        .into_iter()
        .map(|scope| {
            serde_json::json!({
                "peer": peer.to_string(),
                "workspace": scope.workspace.to_string(),
                "generation": scope.generation,
                "port": scope.port,
            })
        })
        .collect::<Vec<_>>();
    files::publish(&path, &serde_json::to_vec(&rules).unwrap()).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

async fn bind_nonloopback(endpoint: &ExecEndpoint) -> Option<TcpListener> {
    let address = endpoint
        .interface_addrs()
        .into_iter()
        .find(|ip| matches!(ip, IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified()))?;
    Some(
        TcpListener::bind(SocketAddr::new(address, 0))
            .await
            .unwrap(),
    )
}

async fn event(receiver: &mut mpsc::UnboundedReceiver<String>) -> String {
    timeout(Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .unwrap()
}

async fn serve_fixture(
    listener: TcpListener,
    seen: mpsc::UnboundedSender<String>,
    closed: mpsc::UnboundedSender<()>,
) {
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (mut stream, _) = accepted.unwrap();
                let seen = seen.clone();
                let closed = closed.clone();
                clients.spawn_local(async move {
                    let mut request = Vec::new();
                    let mut byte = [0];
                    while !request.ends_with(b"\r\n\r\n") {
                        stream.read_exact(&mut byte).await.unwrap();
                        request.push(byte[0]);
                    }
                    let head = request.starts_with(b"HEAD ");
                    let redirect = request.starts_with(b"GET /redirect ");
                    let hold = request.starts_with(b"GET /hold ");
                    seen.send(String::from_utf8(request).unwrap()).unwrap();
                    if hold {
                        assert!(matches!(stream.read(&mut byte).await, Ok(0) | Err(_)));
                        closed.send(()).unwrap();
                    } else if redirect {
                        stream.write_all(b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").await.unwrap();
                    } else {
                        stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 15\r\nConnection: close\r\nSet-Cookie: upstream=private\r\nAccess-Control-Allow-Origin: *\r\n\r\n").await.unwrap();
                        if !head {
                            stream.write_all(b"fixture content").await.unwrap();
                        }
                    }
                });
            }
            Some(result) = clients.join_next(), if !clients.is_empty() => result.unwrap(),
        }
    }
}

async fn start_request(
    authority: &str,
    method: &str,
    path: &str,
    host: &str,
    fields: &str,
) -> TcpStream {
    let mut stream = TcpStream::connect(authority).await.unwrap();
    stream
        .write_all(
            format!(
                "{method} {path} HTTP/1.1\r\nHost: {host}\r\n{fields}Connection: close\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
    stream
}

async fn request(authority: &str, method: &str, path: &str, host: &str, fields: &str) -> String {
    let mut stream = start_request(authority, method, path, host, fields).await;
    let mut response = String::new();
    timeout(
        Duration::from_secs(14),
        stream.read_to_string(&mut response),
    )
    .await
    .unwrap()
    .unwrap();
    response
}

#[test]
fn transport_paths_cannot_override_the_loopback_destination() {
    assert_eq!(loopback(3000).ip(), &Ipv4Addr::LOCALHOST);
    assert!(valid_path("/file?name=a"));
    for path in [
        "http://foreign.test/",
        "//foreign.test/",
        "/%2f%2fforeign.test",
        "/foo/../other",
        "/foo\\bar",
        "/foo#fragment",
        "/foo\nInjected: yes",
    ] {
        assert!(!valid_path(path), "{path}");
    }
    assert!(
        serde_json::from_str::<PublishedPort>(
            r#"{"peer":"a","workspace":"b","generation":1,"port":3000,"address":"192.0.2.1"}"#
        )
        .is_err()
    );
}
