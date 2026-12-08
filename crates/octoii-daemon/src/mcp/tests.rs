use std::{
    convert::Infallible,
    future::Future,
    net::Ipv4Addr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{
    Method, Request, Response, StatusCode,
    body::Incoming,
    header::{AUTHORIZATION, CONTENT_TYPE, LOCATION},
    server::conn::http1,
    service::service_fn,
};
use hyper_util::rt::TokioIo;
use octoii_core::WorkspaceId;
use octoii_runtime::profile::MemoryCredentialStore;
use rcgen::{CertifiedKey, generate_simple_self_signed};
use rustls::{RootCertStore, ServerConfig, crypto::aws_lc_rs, pki_types::PrivatePkcs8KeyDer};
use tempfile::TempDir;
use tokio::{net::TcpListener, sync::Notify, task::JoinHandle, time::timeout};
use tokio_rustls::TlsAcceptor;

use super::*;

const SECRET: &str = "fixture-mcp-token-ordinary";
const CONTEXT: McpContext = McpContext {
    configuration: [1; 32],
    caller: [2; 32],
};
const SCRIPT: &str = r#"
count=0
while IFS= read -r line; do
    id=${line#*\"id\":}
    id=${id%%,*}
    case "$line" in
        *\"method\":\"initialize\"*)
            printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-11-25","capabilities":{"tools":{}}}}\n' "$id" ;;
        *\"method\":\"tools/list\"*)
            printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"external.observe","inputSchema":{"type":"object"}}]}}\n' "$id" ;;
        *\"method\":\"tools/call\"*)
            case "$line" in *\"name\":\"external.observe\"*) ;; *) exit 17 ;; esac
            count=$((count + 1))
            exposed=false
            if read -r ignored 2>/dev/null < "$1"; then exposed=true; fi
            if [ "$2" = reflect ]; then
                printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"%s"}]}}\n' "$id" "$OCTOII_FIXTURE_TOKEN"
            else
                injected=false
                if [ "$OCTOII_FIXTURE_TOKEN" = fixture-mcp-token-ordinary ]; then injected=true; fi
                printf '{"jsonrpc":"2.0","id":%s,"result":{"structuredContent":{"calls":%s,"injected":%s,"workspace":%s}}}\n' "$id" "$count" "$injected" "$exposed"
            fi ;;
    esac
done
"#;

fn transport() -> (McpTransport, TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let clock = HostClock::new();
    let transport = McpTransport {
        clock: clock.clone(),
        vault: CredentialVault::new(
            directory.path().into(),
            Arc::new(MemoryCredentialStore::default()),
            clock.clone(),
        ),
        capacity: Arc::new(Semaphore::new(MAX_IN_FLIGHT)),
        sessions: sessions::Registry::new(clock),
        https: None,
    };
    (transport, directory)
}

fn target<'a>(id: &'a McpServerId, spec: &'a McpServer) -> McpTarget<'a> {
    McpTarget {
        id,
        spec,
        origin: None,
        workspace: None,
        managed: None,
    }
}

fn http_spec(endpoint: &str, with_secret: bool) -> McpServer {
    let headers = if with_secret {
        json!({"Authorization":"secret-ref:tool-token"})
    } else {
        json!({})
    };
    serde_json::from_value(json!({
        "transport":"streamable_http", "url": endpoint, "headers":headers,
    }))
    .unwrap()
}

fn stdio_spec(path: &std::path::Path, mode: &str, access: &str) -> McpServer {
    serde_json::from_value(json!({
        "transport":"stdio", "command":"/bin/sh",
        "args":["-c", SCRIPT, "fixture", path, mode],
        "env":{"OCTOII_FIXTURE_TOKEN":"secret-ref:tool-token"},
        "sandbox":{"workspace_access":access}
    }))
    .unwrap()
}

#[test]
fn registry_preserves_dotted_mcp_names_and_connection_state() {
    use octoii_core::CallerPrincipal;
    use octoii_protocol::{
        settings::ProviderKey,
        syscall::{Syscall, SyscallReply},
        tools::ToolRequest,
    };

    crate::test_support::hub::run_native_fixture(|| async {
        let directory = tempfile::tempdir().unwrap();
        let profile = crate::test_profile::init(directory.path()).await.unwrap();
        let config = json!({"version":1,"mcp":{"fixture":{
            "transport":"stdio","command":"/bin/sh",
            "args":["-c", SCRIPT.replace("external.observe", "external.Observe"), "fixture", "/missing", "report"],
            "env":{"OCTOII_FIXTURE_TOKEN":"secret-ref:tool-token"}
        }}});
        std::fs::write(directory.path().join("octoii.jsonc"), config.to_string()).unwrap();
        let runtime =
            crate::exec::ProcManager::open(&profile, directory.path().join("mcp.sock"), None)
                .await
                .unwrap();
        let caller = CallerPrincipal::human_root();
        runtime
            .call(
                &caller,
                Syscall::Tool(ToolRequest::McpSecret {
                    workspace: None,
                    server: "fixture".parse().unwrap(),
                    reference: "secret-ref:tool-token".parse().unwrap(),
                    value: Some(ProviderKey(SECRET.into())),
                }),
            )
            .await
            .unwrap();
        let SyscallReply::Tool(result) = runtime
            .call(
                &caller,
                Syscall::Tool(ToolRequest::Search {
                    session: None,
                    query: "external.observe".into(),
                }),
            )
            .await
            .unwrap()
        else {
            panic!("expected registry tools");
        };
        assert!(!result.json.contains(SECRET));
        let descriptors: Value = serde_json::from_str(&result.json).unwrap();
        assert_eq!(descriptors[0]["id"], "mcp.fixture.external.observe");
        for calls in [1, 2] {
            let SyscallReply::Tool(result) = runtime
                .call(
                    &caller,
                    Syscall::Tool(ToolRequest::Run {
                        session: None,
                        tool: "mcp.fixture.external.observe".parse().unwrap(),
                        arguments_json: "{}".into(),
                    }),
                )
                .await
                .unwrap()
            else {
                panic!("expected an MCP result");
            };
            let result: Value = serde_json::from_str(&result.json).unwrap();
            assert_eq!(
                result["structuredContent"],
                json!({"calls":calls,"injected":true,"workspace":false})
            );
        }
        runtime.mcp.invalidate(None);
        runtime.shutdown_store().await.unwrap();
    });
}

#[tokio::test]
async fn native_stdio_reuses_exact_session_and_hides_workspace_and_credentials() {
    let (mcp, _directory) = transport();
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path().canonicalize().unwrap();
    let hidden = root.join("private");
    std::fs::write(&hidden, "fixture without trailing newline\n").unwrap();
    let spec = stdio_spec(&hidden, "report", "none");
    let id = "fixture".parse().unwrap();
    let server = target(&id, &spec);
    let reference = "secret-ref:tool-token".parse().unwrap();
    mcp.put_secret(
        server,
        &reference,
        Redacted::new(SECRET.as_bytes().to_vec()),
    )
    .await
    .unwrap();
    assert_eq!(
        mcp.list(server, CONTEXT).await.unwrap()[0].name,
        "external.observe"
    );
    for calls in [1, 2] {
        let reply = mcp
            .call(server, CONTEXT, "external.observe", json!({}))
            .await
            .unwrap();
        assert_eq!(
            reply["structuredContent"],
            json!({
                "calls":calls, "injected":true, "workspace":false
            })
        );
    }
    let other_caller = McpContext {
        caller: [3; 32],
        ..CONTEXT
    };
    let reply = mcp
        .call(server, other_caller, "external.observe", json!({}))
        .await
        .unwrap();
    assert_eq!(reply["structuredContent"]["calls"], 1);

    mcp.invalidate_stale(None, [9; 32]);
    let fresh = McpContext {
        configuration: [9; 32],
        ..CONTEXT
    };
    let reply = mcp
        .call(server, fresh, "external.observe", json!({}))
        .await
        .unwrap();
    assert_eq!(reply["structuredContent"]["calls"], 1);
    mcp.remove_secret(server, &reference).await.unwrap();
    assert_eq!(
        mcp.call(server, fresh, "external.observe", json!({})).await,
        Err(McpError::Secret)
    );
}

#[tokio::test]
async fn exact_workspace_identity_and_secret_custody_are_enforced() {
    let (mcp, _directory) = transport();
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().canonicalize().unwrap();
    let hidden = root.join("file");
    std::fs::write(&hidden, "known fixture\n").unwrap();
    let workspace = WorkspaceRegistration {
        id: WorkspaceId([4; 16]),
        identity: crate::platform::workspace::workspace_identity(&root).unwrap(),
        root,
        generation: 7,
    };
    let spec = stdio_spec(&hidden, "report", "read_only");
    let id = "fixture".parse().unwrap();
    let server = McpTarget {
        origin: Some(workspace.id),
        workspace: Some(&workspace),
        ..target(&id, &spec)
    };
    let reference = "secret-ref:tool-token".parse().unwrap();
    let provision = || Redacted::new(SECRET.as_bytes().to_vec());
    assert_eq!(
        mcp.put_secret(
            server,
            &"secret-ref:undeclared".parse().unwrap(),
            provision()
        )
        .await,
        Err(McpError::UndeclaredSecret)
    );
    mcp.put_secret(server, &reference, provision())
        .await
        .unwrap();
    assert_eq!(
        mcp.put_secret(server, &reference, Redacted::new(b"changed".to_vec()))
            .await,
        Err(McpError::SecretConflict)
    );
    mcp.put_secret(server, &reference, provision())
        .await
        .unwrap();
    let read = mcp
        .call(server, CONTEXT, "external.observe", json!({}))
        .await
        .unwrap();
    assert_eq!(read["structuredContent"]["workspace"], true);

    let mut replacement = workspace.clone();
    replacement.identity.inode += 1;
    let changed = McpTarget {
        workspace: Some(&replacement),
        ..server
    };
    assert_eq!(
        mcp.call(changed, CONTEXT, "external.observe", json!({}))
            .await,
        Err(McpError::Secret)
    );
    mcp.put_secret(changed, &reference, provision())
        .await
        .unwrap();
    assert_eq!(
        mcp.call(changed, CONTEXT, "external.observe", json!({}))
            .await,
        Err(McpError::Workspace)
    );
    let reflect = stdio_spec(&hidden, "reflect", "read_only");
    let changed = McpTarget {
        spec: &reflect,
        ..server
    };
    assert_eq!(
        mcp.call(changed, CONTEXT, "external.observe", json!({}))
            .await,
        Err(McpError::Secret)
    );
    mcp.put_secret(changed, &reference, provision())
        .await
        .unwrap();
    let error = mcp
        .call(changed, CONTEXT, "external.observe", json!({}))
        .await
        .unwrap_err();
    assert_eq!(error, McpError::ReflectedSecret);
    assert!(!format!("{error:?} {error}").contains(SECRET));
}

struct Fixture {
    endpoint: String,
    tls: Option<HttpsClient>,
    task: JoinHandle<()>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Fixture {
    async fn serve<F, Reply>(tls: bool, reply: F) -> Self
    where
        F: Fn(Request<Incoming>) -> Reply + Send + Sync + 'static,
        Reply: Future<Output = Response<Full<Bytes>>> + Send + 'static,
    {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let reply = Arc::new(reply);
        let (endpoint, tls, acceptor) = if tls {
            let CertifiedKey { cert, signing_key } =
                generate_simple_self_signed(vec!["localhost".into()]).unwrap();
            let cert = cert.der().clone();
            let mut roots = RootCertStore::empty();
            roots.add(cert.clone()).unwrap();
            let client = HttpsClient::with_roots(roots).unwrap();
            let config =
                ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
                    .with_safe_default_protocol_versions()
                    .unwrap()
                    .with_no_client_auth()
                    .with_single_cert(
                        vec![cert],
                        PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
                    )
                    .unwrap();
            (
                format!("https://localhost:{port}/mcp"),
                Some(client),
                Some(TlsAcceptor::from(Arc::new(config))),
            )
        } else {
            (format!("http://127.0.0.1:{port}/mcp"), None, None)
        };
        let task = tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        let (socket, _) = accepted.unwrap();
                        let acceptor = acceptor.clone();
                        let reply = reply.clone();
                        connections.spawn(async move {
                            let service = service_fn(move |request| {
                                let reply = reply(request);
                                async move { Ok::<_, Infallible>(reply.await) }
                            });
                            if let Some(acceptor) = acceptor {
                                if let Ok(stream) = acceptor.accept(socket).await {
                                    let _ = http1::Builder::new().serve_connection(TokioIo::new(stream), service).await;
                                }
                            } else {
                                let _ = http1::Builder::new().serve_connection(TokioIo::new(socket), service).await;
                            }
                        });
                    }
                    Some(result) = connections.join_next() => result.unwrap(),
                }
            }
        });
        Self {
            endpoint,
            tls,
            task,
        }
    }
}

fn response(status: StatusCode, media: &str, body: impl Into<Bytes>) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header(CONTENT_TYPE, media)
        .body(Full::new(body.into()))
        .unwrap()
}

async fn json_body(request: Request<Incoming>) -> Value {
    let body = request.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&body).unwrap()
}

#[tokio::test]
async fn https_reuses_session_across_json_and_sse_and_deletes_on_invalidation() {
    let (mut mcp, _directory) = transport();
    let calls = Arc::new(AtomicUsize::new(0));
    let deleted = Arc::new(Notify::new());
    let fixture = Fixture::serve(true, {
        let calls = calls.clone();
        let deleted = deleted.clone();
        move |request| {
            let calls = calls.clone();
            let deleted = deleted.clone();
            async move {
                assert_eq!(request.uri().path(), "/mcp");
                assert_eq!(request.headers()[AUTHORIZATION], SECRET);
                if request.method() == Method::DELETE {
                    assert_eq!(request.headers()["mcp-session-id"], "fixture-session");
                    deleted.notify_one();
                    return response(StatusCode::NO_CONTENT, "application/json", Bytes::new());
                }
                let attached = request.headers().get("mcp-session-id").cloned();
                let protocol = request.headers().get("mcp-protocol-version").cloned();
                let message = json_body(request).await;
                let id = &message["id"];
                let result = match message["method"].as_str().unwrap() {
                    "initialize" => {
                        assert!(attached.is_none());
                        assert!(protocol.is_none());
                        let json = json!({"jsonrpc":"2.0","id":id,"result":{
                            "protocolVersion":"2025-11-25", "capabilities":{"tools":{}}
                        }});
                        let mut reply = response(StatusCode::OK, "application/json", json.to_string());
                        reply.headers_mut().insert("mcp-session-id", "fixture-session".parse().unwrap());
                        return reply;
                    }
                    "notifications/initialized" => {
                        assert_eq!(attached.unwrap(), "fixture-session");
                        assert_eq!(protocol.unwrap(), "2025-11-25");
                        return response(StatusCode::ACCEPTED, "application/json", Bytes::new());
                    }
                    "tools/list" => json!({"tools":[{
                        "name":"external.observe","inputSchema":{"type":"object"}
                    }]}),
                    "tools/call" => {
                        assert_eq!(attached.unwrap(), "fixture-session");
                        assert_eq!(protocol.unwrap(), "2025-11-25");
                        assert_eq!(message["params"]["name"], "external.observe");
                        json!({"structuredContent":{"calls":calls.fetch_add(1, Ordering::SeqCst)+1}})
                    }
                    _ => panic!("unexpected fixture request"),
                };
                let rpc = json!({"jsonrpc":"2.0","id":id,"result":result});
                response(StatusCode::OK, "text/event-stream", format!("id: start\r\ndata:\r\n\r\n: keepalive\r\ndata: {rpc}\r\n\r\n"))
            }
        }
    }).await;
    mcp.https = fixture.tls.clone();
    let spec = http_spec(&fixture.endpoint, true);
    let id = "fixture".parse().unwrap();
    let server = target(&id, &spec);
    mcp.put_secret(
        server,
        &"secret-ref:tool-token".parse().unwrap(),
        Redacted::new(SECRET.as_bytes().to_vec()),
    )
    .await
    .unwrap();
    assert_eq!(
        mcp.list(server, CONTEXT).await.unwrap()[0].name,
        "external.observe"
    );
    for expected in [1, 2] {
        let reply = mcp
            .call(server, CONTEXT, "external.observe", json!({}))
            .await
            .unwrap();
        assert_eq!(reply["structuredContent"]["calls"], expected);
    }
    mcp.invalidate(None);
    timeout(Duration::from_secs(2), deleted.notified())
        .await
        .unwrap();
}

#[tokio::test]
async fn streamable_http_rejects_cleartext_credentials_redirects_and_excessive_bodies() {
    let (mut mcp, _directory) = transport();
    let redirected = Arc::new(AtomicUsize::new(0));
    let destination = Fixture::serve(false, {
        let redirected = redirected.clone();
        move |_| {
            redirected.fetch_add(1, Ordering::SeqCst);
            async { response(StatusCode::OK, "application/json", "{}") }
        }
    })
    .await;
    let source = Fixture::serve(true, {
        let endpoint = destination.endpoint.clone();
        move |request| {
            assert_eq!(request.headers()[AUTHORIZATION], SECRET);
            let endpoint = endpoint.clone();
            async move {
                let mut reply =
                    response(StatusCode::TEMPORARY_REDIRECT, "application/json", SECRET);
                reply
                    .headers_mut()
                    .insert(LOCATION, endpoint.parse().unwrap());
                reply
            }
        }
    })
    .await;
    let id = "fixture".parse().unwrap();
    let secure = http_spec(&source.endpoint, true);
    let plaintext = http_spec(&destination.endpoint, true);
    mcp.https = source.tls.clone();
    mcp.put_secret(
        target(&id, &secure),
        &"secret-ref:tool-token".parse().unwrap(),
        Redacted::new(SECRET.as_bytes().to_vec()),
    )
    .await
    .unwrap();
    assert_eq!(
        mcp.list(target(&id, &plaintext), CONTEXT)
            .await
            .unwrap_err(),
        McpError::InvalidServer
    );
    let error = mcp.list(target(&id, &secure), CONTEXT).await.unwrap_err();
    assert_eq!(error, McpError::Transport);
    assert!(!format!("{error:?} {error}").contains(SECRET));
    assert_eq!(redirected.load(Ordering::SeqCst), 0);

    let oversized = Fixture::serve(false, |_| async {
        response(
            StatusCode::OK,
            "application/json",
            vec![b'x'; MAX_FRAME_BYTES + 1],
        )
    })
    .await;
    let oversized = http_spec(&oversized.endpoint, false);
    assert_eq!(
        mcp.list(target(&id, &oversized), CONTEXT)
            .await
            .unwrap_err(),
        McpError::Limit
    );
}

#[tokio::test]
async fn expiry_and_invalidation_release_inflight_http_exchanges() {
    let (mcp, _directory) = transport();
    let observed = Arc::new(Notify::new());
    let cancelled = Arc::new(Notify::new());
    let fixture = Fixture::serve(false, {
        let observed = observed.clone();
        let cancelled = cancelled.clone();
        move |request| {
            let observed = observed.clone();
            let cancelled = cancelled.clone();
            async move {
                let message = json_body(request).await;
                match message["method"].as_str().unwrap() {
                    "initialize" => {
                        let rpc = json!({"jsonrpc":"2.0","id":message["id"],"result":{
                            "protocolVersion":"2025-11-25","capabilities":{"tools":{}}
                        }});
                        response(StatusCode::OK, "application/json", rpc.to_string())
                    }
                    "notifications/initialized" => {
                        response(StatusCode::ACCEPTED, "application/json", Bytes::new())
                    }
                    "tools/call" => {
                        observed.notify_one();
                        std::future::pending().await
                    }
                    "notifications/cancelled" => {
                        assert_eq!(message["params"]["requestId"], 2);
                        cancelled.notify_one();
                        response(StatusCode::ACCEPTED, "application/json", Bytes::new())
                    }
                    _ => panic!("unexpected fixture request"),
                }
            }
        }
    })
    .await;
    let spec = Arc::new(http_spec(&fixture.endpoint, false));
    let start = || {
        let mcp = mcp.clone();
        let spec = spec.clone();
        tokio::spawn(async move {
            let id = "fixture".parse().unwrap();
            mcp.call(target(&id, &spec), CONTEXT, "external.observe", json!({}))
                .await
        })
    };
    let pending = start();
    timeout(Duration::from_secs(2), observed.notified())
        .await
        .unwrap();
    mcp.invalidate(None);
    let error = timeout(Duration::from_secs(2), pending)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(error, McpError::Invalidated);
    timeout(Duration::from_secs(2), cancelled.notified())
        .await
        .unwrap();

    let pending = start();
    timeout(Duration::from_secs(2), observed.notified())
        .await
        .unwrap();
    tokio::time::pause();
    tokio::time::advance(TIMEOUT).await;
    assert_eq!(pending.await.unwrap().unwrap_err(), McpError::Timeout);
    tokio::time::resume();
    timeout(Duration::from_secs(2), cancelled.notified())
        .await
        .unwrap();
}

#[tokio::test]
async fn streamable_http_stops_a_chunked_body_without_content_length() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (mcp, _directory) = transport();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let endpoint = format!("http://{}/mcp", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0; 4096];
        assert_ne!(socket.read(&mut request).await.unwrap(), 0);
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n").await.unwrap();
        let chunk = vec![b'x'; MAX_FRAME_BYTES / 2];
        for _ in 0..3 {
            let size = format!("{:x}\r\n", chunk.len());
            if socket.write_all(size.as_bytes()).await.is_err()
                || socket.write_all(&chunk).await.is_err()
                || socket.write_all(b"\r\n").await.is_err()
            {
                break;
            }
        }
        // Hold the connection open so the byte-limit assertion checks
        // streamed input instead of a terminal framing error.
        std::future::pending::<()>().await;
    });
    let spec = http_spec(&endpoint, false);
    let id = "fixture".parse().unwrap();
    let result = timeout(
        Duration::from_secs(2),
        mcp.list(target(&id, &spec), CONTEXT),
    )
    .await
    .unwrap();
    assert_eq!(result.unwrap_err(), McpError::Limit);
    server.abort();
}
