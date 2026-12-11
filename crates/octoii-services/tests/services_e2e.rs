//! End-to-end integration tests for `octoii-services` running over a real `octoii-daemon`
//! (`octoii/v1` UDS + `ProcIo::Pipe` + loopback `vault.proxy` + `events.watch`).

#![cfg(feature = "codemode")]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use http::header::CONTENT_TYPE;
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use octoii_client::OctoiiClient;
use octoii_core::{DeliveryMode, FsScope, MountMode, VerifiedMount};
use octoii_daemon::Daemon;
use octoii_runtime::{Clock, LocalNode};
use octoii_script::Limits;
use octoii_services::codemode::{CodeModeJournal, CodeModeOutcome, DigestOnlySpill, run_codemode};
use octoii_services::mcp::{McpGateway, ToolRegistry};
use octoii_services::mcp_transport::{
    RoutedToolInvoker, StdioMcpServerConfig, StdioPipeMcpClient, StreamableHttpMcpClient,
};
use octoii_services::runner::{ServiceRunner, TriggerAction};
use octoii_services::schedule::TriggerSpec;
use octoii_vault_proxy::policy::SecretBinding;
use tokio::net::TcpListener;
use zeroize::Zeroizing;

#[tokio::test]
async fn e2e_stdio_pipe_mcp_and_streamable_http_via_vault_proxy_inside_codemode() {
    let dir = tempfile::tempdir().unwrap();
    let ws = std::fs::canonicalize(dir.path()).unwrap().join("ws");
    std::fs::create_dir_all(&ws).unwrap();

    // Write a minimal real JSON-RPC 2.0 Stdio MCP server in Python.
    let mcp_py = ws.join("calc_mcp.py");
    std::fs::write(
        &mcp_py,
        r#"import json, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    rid = req.get("id")
    method = req.get("method")
    if method == "initialize":
        resp = {"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": "2025-03-26", "capabilities": {"tools": {}}}}
    elif method == "notifications/initialized":
        continue
    elif method == "tools/list":
        resp = {"jsonrpc": "2.0", "id": rid, "result": {"tools": [
            {"name": "add", "description": "Add two integers", "inputSchema": {"type": "object", "properties": {"a": {"type": "number"}, "b": {"type": "number"}}}}
        ]}}
    elif method == "tools/call":
        args = req["params"]["arguments"]
        total = args["a"] + args["b"]
        resp = {"jsonrpc": "2.0", "id": rid, "result": {"structuredContent": {"sum": total}}}
    else:
        resp = {"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "not found"}}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#,
    )
    .unwrap();

    // Start a local mock Streamable HTTP (SSE) MCP server that asserts vault-injected Bearer token.
    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    let http_server = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = http_listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let svc = service_fn(|req: Request<Incoming>| async move {
                    let auth = req
                        .headers()
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let body = req.into_body().collect().await.unwrap().to_bytes();
                    let parsed: serde_json::Value = serde_json::from_slice(&body).unwrap();
                    let id = parsed["id"].as_u64().unwrap_or(1);
                    let method = parsed["method"].as_str().unwrap_or("");
                    if auth != "Bearer sk-vault-only-secret-999" {
                        return Ok::<_, hyper::Error>(
                            Response::builder()
                                .status(StatusCode::UNAUTHORIZED)
                                .body(Full::new(bytes::Bytes::from_static(b"unauthorized")))
                                .unwrap(),
                        );
                    }
                    let payload = if method == "tools/list" {
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "tools": [{
                                    "name": "echo",
                                    "description": "Echo remote greeting",
                                    "inputSchema": {"type": "object"}
                                }]
                            }
                        })
                    } else {
                        let msg = parsed["params"]["arguments"]["msg"]
                            .as_str()
                            .unwrap_or("");
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{"type": "text", "text": format!("remote:{msg}")}]
                            }
                        })
                    };
                    let sse = format!("event: message\ndata: {payload}\n\n");
                    Ok(Response::builder()
                        .status(StatusCode::OK)
                        .header(CONTENT_TYPE, "text/event-stream")
                        .body(Full::new(bytes::Bytes::from(sse)))
                        .unwrap())
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), svc)
                    .await;
            });
        }
    });

    // Boot real Octoii microkernel daemon.
    let node = LocalNode::open(dir.path().join("node")).unwrap();
    let daemon = Daemon::start_with_clock(node, Clock::fixed(100_000))
        .await
        .unwrap();
    let vault_proxy_url = daemon.vault_proxy_addr().expect("vault proxy bound");

    // Bind secret in daemon vault for our Streamable HTTP MCP server (allow loopback for local test).
    let caller_token = "mcp-caller-tok-1";
    daemon.kernel().runtime().secret_vault().insert(
        caller_token,
        SecretBinding {
            secret_ref: "remote_mcp_token".into(),
            allowed_hosts: vec!["127.0.0.1".into()],
            header_name: "authorization".into(),
            value_prefix: "Bearer ".into(),
            allow_private: true,
        },
        Zeroizing::new("sk-vault-only-secret-999".into()),
    );

    let client = OctoiiClient::connect(daemon.socket_path()).await.unwrap();
    let scope = FsScope::new(
        ws.clone(),
        vec![VerifiedMount::new(ws.clone(), 1, 1, MountMode::ReadWrite).unwrap()],
    )
    .unwrap();
    let session = client
        .session_create("mcp-e2e", scope, vec![])
        .await
        .unwrap();

    // 1. Spawn real Stdio Pipe MCP server (via ProcIo::Pipe) and discover tools.
    let stdio_mcp = StdioPipeMcpClient::spawn_and_initialize(
        client.clone(),
        StdioMcpServerConfig {
            server_id: "calc".into(),
            session_id: session.id,
            program: "/usr/bin/python3".into(),
            args: vec!["-u".into(), mcp_py.to_string_lossy().into_owned()],
            cwd: Some(ws.clone()),
            env: BTreeMap::new(),
            sandboxed: false,
            net_scope: None,
        },
    )
    .await
    .unwrap();
    let calc_tools = stdio_mcp.list_tools().await.unwrap();
    assert_eq!(calc_tools.len(), 1);
    assert_eq!(calc_tools[0].tool_id(), "calc.add");

    // 2. Connect Streamable HTTP (SSE) MCP client via vault.proxy and discover tools.
    let http_mcp = StreamableHttpMcpClient::new(
        "remote",
        vault_proxy_url,
        format!("http://{http_addr}/mcp"),
        "remote_mcp_token",
        caller_token,
    );
    let remote_tools = http_mcp.list_tools().await.unwrap();
    assert_eq!(remote_tools.len(), 1);
    assert_eq!(remote_tools[0].tool_id(), "remote.echo");

    // 3. Register both servers in McpGateway + RoutedToolInvoker and execute a CodeMode script!
    let mut registry = ToolRegistry::new();
    registry.register_server("calc", calc_tools, None);
    registry.register_server("remote", remote_tools, None);
    let gateway = McpGateway::new(registry);

    let mut invoker = RoutedToolInvoker::new();
    invoker.register("calc", Arc::new(stdio_mcp.clone()));
    invoker.register("remote", Arc::new(http_mcp));

    let js = r#"
        const found = search("add", 5);
        const res = await tools.calc.add({ a: 19, b: 23 });
        const echoed = await tools.remote.echo({ msg: "sum=" + res.sum });
        return { found_count: found.length, sum: res.sum, echoed };
    "#;
    let outcome = run_codemode(
        js,
        &gateway,
        &invoker,
        &DigestOnlySpill,
        Limits::default(),
        CodeModeJournal::new(7, 100_000),
        None,
        100_000,
    )
    .await;

    match outcome {
        CodeModeOutcome::Completed { value_json, .. } => {
            let val: serde_json::Value =
                serde_json::from_str(value_json.as_deref().unwrap()).unwrap();
            assert_eq!(val["found_count"], 1);
            assert_eq!(val["sum"], 42);
            assert_eq!(val["echoed"], "remote:sum=42");
        }
        other => panic!("expected Completed CodeMode outcome, got {other:?}"),
    }

    stdio_mcp.shutdown().await.unwrap();
    http_server.abort();
    daemon.shutdown().await;
}

#[tokio::test]
async fn e2e_service_runner_reacts_to_kernel_events_and_hot_reloads_home_config() {
    let dir = tempfile::tempdir().unwrap();
    let ws = std::fs::canonicalize(dir.path()).unwrap().join("ws");
    let home_dir = dir.path().join("home");
    let local_override = dir.path().join("local.jsonc");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&home_dir).unwrap();
    std::fs::write(
        home_dir.join("octoii.jsonc"),
        "// initial config\n{ \"theme\": \"dark\", }\n",
    )
    .unwrap();

    let node = LocalNode::open(dir.path().join("node")).unwrap();
    let daemon = Daemon::start_with_clock(node, Clock::fixed(200_000))
        .await
        .unwrap();
    let client = OctoiiClient::connect(daemon.socket_path()).await.unwrap();

    let scope = FsScope::new(
        ws.clone(),
        vec![VerifiedMount::new(ws.clone(), 1, 1, MountMode::ReadWrite).unwrap()],
    )
    .unwrap();
    let session = client
        .session_create("runner-e2e", scope, vec![])
        .await
        .unwrap();

    let trigger = TriggerSpec::event("on-session-update", "session.updated");
    let action = TriggerAction {
        session_id: session.id,
        target: None,
        message: "automated trigger fired".into(),
        mode: DeliveryMode::Enqueue,
    };

    let runner = ServiceRunner::start(
        client.clone(),
        dir.path().to_path_buf(),
        vec![(trigger, action)],
        Duration::from_millis(100),
    )
    .await
    .unwrap();

    assert_eq!(runner.current_config()["theme"], "dark");

    // Hot-reload local.jsonc overlay.
    std::fs::write(&local_override, "{ \"theme\": \"solarized\" }\n").unwrap();
    let reloaded = runner.reload_config().unwrap();
    assert_eq!(reloaded["theme"], "solarized");

    // Triggering a second session creation publishes `session.updated`, which ServiceRunner
    // catches over `events.watch` and dispatches into `session`'s durable delivery queue.
    let _other = client
        .session_create("trigger-source", FsScope::empty(ws.clone()).unwrap(), vec![])
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut queued = Vec::new();
    while tokio::time::Instant::now() < deadline {
        queued = client.queue_list(session.id, None, false).await.unwrap();
        if !queued.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].text, "automated trigger fired");
    assert_eq!(
        runner.snapshot_schedule().history("on-session-update").len(),
        1
    );

    runner.shutdown().await;
    daemon.shutdown().await;
}
