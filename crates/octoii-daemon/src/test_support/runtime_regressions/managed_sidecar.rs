use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use octoii_client::client::RpcClientError;
use octoii_protocol::{
    config::McpServer,
    rpc::{RpcError, SidecarOperation, SidecarPayload, SidecarTarget},
};
use serde_json::{Value, json};

use super::*;

const DISABLED: &str = r#"{"version":1,"mcp":{"browser":{"transport":"stdio","command":"/bin/true","enabled":false}}}"#;
const TOOL: &str = "mcp.browser.browser.observe";

fn sibling() -> (tempfile::TempDir, PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let daemon = directory.path().join("octoii-daemon");
    (directory, daemon)
}

async fn search(client: &OctoiiClient) -> Value {
    let found = client
        .tool(ToolRequest::Search {
            session: None,
            query: "mcp.browser".into(),
        })
        .await
        .unwrap();
    serde_json::from_str(&found.json).unwrap()
}

#[test]
fn missing_sibling_skips_and_explicit_disable_removes_managed_inventory() {
    crate::test_support::hub::run_native_fixture(|| async {
        let (_directory, daemon) = sibling();
        let missing = crate::mcp::managed_declaration(Some(&daemon), None);
        assert!(missing.is_none());
        let (_profile, _work, runtime, _, host) = runtime_with_sidecar(missing).await;
        let (client, server) = fixture_server(&runtime, host).await;
        assert_eq!(search(&client).await, json!([]));
        server.abort();
        runtime.shutdown_store().await.unwrap();

        let managed = install_fake_sibling(&daemon);
        let (profile, _work, runtime, _, host) = runtime_with_sidecar(Some(managed)).await;
        fs::write(profile.path().join("octoii.jsonc"), DISABLED).unwrap();
        let (client, server) = fixture_server(&runtime, host).await;
        assert_eq!(search(&client).await, json!([]));
        let result = client
            .tool(ToolRequest::McpList { workspace: None })
            .await
            .unwrap();
        let result: Value = serde_json::from_str(&result.json).unwrap();
        assert_eq!(
            result["servers"],
            json!([{"id":"browser","origin":"Profile","enabled":false}])
        );
        server.abort();
        runtime.shutdown_store().await.unwrap();
    });
}

fn install_fake_sibling(daemon: &Path) -> McpServer {
    let program = daemon.with_file_name("octoii-browser");
    fs::write(&program, include_str!("managed_sidecar.rb")).unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    crate::mcp::managed_declaration(Some(daemon), None).unwrap()
}

#[test]
fn managed_sidecar_routes_tools_control_and_cascade_to_the_exact_proc() {
    crate::test_support::hub::run_native_fixture(|| async {
        let (_directory, daemon) = sibling();
        let managed = install_fake_sibling(&daemon);
        let (profile, work, runtime, workspace, host) = runtime_with_sidecar(Some(managed)).await;
        let workspace_file = work.path().join("private.txt");
        fs::write(&workspace_file, "workspace private").unwrap();
        let session = new_session(&runtime, workspace, "Managed sidecar fixture").await;
        let SyscallReply::Spawned(proc) = call(
            &runtime,
            Syscall::Spawn {
                session,
                spec: SpawnRequest {
                    granted_caps: [Capability::InvokeMcp].into(),
                    ..builtin()
                },
            },
        )
        .await
        .unwrap() else {
            panic!("expected Proc")
        };
        let instance = proc.instance();
        let now = runtime.now();
        let (_, delta) = runtime
            .kernel
            .stage(|tx| {
                tx.complete_start(
                    instance,
                    DriverAdmission {
                        account_authorized: true,
                        ..Default::default()
                    },
                    now,
                )
            })
            .unwrap();
        ExecContext::clone(&runtime.state)
            .publish(delta)
            .await
            .unwrap();
        let claims = runtime.kernel.proc_claims(instance, now + 60_000).unwrap();
        let token = ProcToken::from_bytes([53; 32]);
        runtime.state.bearers.insert(digest(&token), claims.clone());
        let commands = runtime.start_tool_commands().await.unwrap();
        let gateway = runtime
            .tool_gateway(CallerPrincipal::from_proc_claims(claims.clone()))
            .await;
        let found = gateway.search("mcp.browser").await.unwrap();
        assert_eq!(found[0]["id"], TOOL);
        let mut ungranted = claims;
        ungranted.capabilities.remove(&Capability::InvokeMcp);
        let denied = runtime
            .tool_gateway(CallerPrincipal::from_proc_claims(ungranted))
            .await;
        assert_eq!(denied.search("mcp.browser").await.unwrap(), json!([]));

        let code = format!(
            "return await tools.mcp.browser.browser.observe({{probe:{}}});",
            json!(workspace_file)
        );
        let reply = gateway.execute(&code).await.unwrap();
        let report = &reply["value"]["structuredContent"];
        assert_eq!(report["owner"], session.to_string());
        assert_eq!(report["probe"], "denied");
        let run = Path::new(report["home"].as_str().unwrap()).to_owned();
        assert_eq!(run.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        assert!(report["fd"].as_u64().unwrap() > 2);
        assert!(!run.join("control.sock").exists());

        let (operator, server) = fixture_server(&runtime, host).await;
        let proc_client = OctoiiClient::new(runtime.socket.clone(), RpcCredential::Proc(token));
        let target = SidecarTarget::Proc(instance);
        for operation in [
            SidecarOperation::SecretFill,
            SidecarOperation::ScreencastStart,
            SidecarOperation::ScreencastInput,
            SidecarOperation::ScreencastStop,
            SidecarOperation::InspectForms,
            SidecarOperation::SubscribeAudit,
            SidecarOperation::PasskeyRegister,
            SidecarOperation::PasskeyAssert,
        ] {
            let denied = proc_client
                .sidecar_control(target, operation, SidecarPayload(String::new()))
                .await;
            assert!(
                matches!(denied, Err(RpcClientError::Remote(error)) if matches!(*error, RpcError::Gate(GateError::Unauthorized)))
            );
        }
        let (_, mut audit) = operator
            .sidecar_control(
                target,
                SidecarOperation::SubscribeAudit,
                SidecarPayload(String::new()),
            )
            .await
            .unwrap();
        let mut audit = audit.take().unwrap();
        let (_, frames) = operator
            .sidecar_control(
                target,
                SidecarOperation::ScreencastStart,
                SidecarPayload(r#"{"handle":{},"handoff_id":"fixture","config":{}}"#.into()),
            )
            .await
            .unwrap();
        let mut frames = frames.unwrap();
        let event = frames.next_frame().await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&event).unwrap()["event"],
            "screencast_frame"
        );
        let blocked = operator
            .sidecar_control(
                target,
                SidecarOperation::ScreencastStart,
                SidecarPayload(r#"{"handle":{},"handoff_id":"fixture","config":{}}"#.into()),
            )
            .await;
        assert!(
            matches!(blocked, Err(RpcClientError::Remote(error)) if matches!(error.as_ref(), RpcError::Host { message } if message == "MCP service is busy"))
        );

        let inspect = tokio::task::spawn_local({
            let operator = operator.clone();
            async move {
                operator
                    .sidecar_control(
                        target,
                        SidecarOperation::InspectForms,
                        SidecarPayload("{}".into()),
                    )
                    .await
            }
        });
        eventually(|| run.join("await-register").exists()).await;
        let (material, _) = operator
            .sidecar_control(
                target,
                SidecarOperation::PasskeyRegister,
                SidecarPayload("{}".into()),
            )
            .await
            .unwrap();
        assert_eq!(format!("{material:?}"), "[redacted]");
        let event = audit.next_frame().await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&event).unwrap()["event"],
            "audit"
        );
        assert!(!event.contains("fixture-key"));
        let (forms, _) = inspect.await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&forms.0).unwrap(),
            json!({"forms":[]})
        );
        let assertion = SidecarPayload(format!(r#"{{"credential":{}}}"#, material.0));
        let (asserted, _) = operator
            .sidecar_control(target, SidecarOperation::PasskeyAssert, assertion)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&asserted.0).unwrap()["credential_id_b64url"],
            "fixture-id"
        );

        // A second seat in the same Session is owned by the operator.
        let SyscallReply::Tool(other) = operator
            .call_syscall(Syscall::Tool(ToolRequest::Run {
                session: Some(session),
                tool: TOOL.parse().unwrap(),
                arguments_json: "{}".into(),
            }))
            .await
            .unwrap()
        else {
            panic!("expected MCP response")
        };
        let other: Value = serde_json::from_str(&other.json).unwrap();
        let other = PathBuf::from(other["structuredContent"]["home"].as_str().unwrap());
        assert_ne!(run, other);

        let stop = tokio::task::spawn_local({
            let operator = operator.clone();
            async move {
                operator
                    .call_syscall(Syscall::Stop {
                        target: ProcRef::local(instance.proc_id.to_string()),
                        cascade: Cascade::All,
                    })
                    .await
            }
        });
        eventually(|| run.join("closed").is_file()).await;
        assert_eq!(
            fs::read_to_string(run.join("closed")).unwrap(),
            session.to_string()
        );
        fs::write(run.join("allow-close"), "").unwrap();
        stop.await.unwrap().unwrap();
        eventually(|| !run.exists()).await;
        assert!(other.exists());

        let policy = json!({"version":1,"policy":{"deny_tools":[{"tool":TOOL}]}});
        fs::write(profile.path().join("octoii.jsonc"), policy.to_string()).unwrap();
        let denied = operator
            .tool(ToolRequest::Run {
                session: Some(session),
                tool: TOOL.parse().unwrap(),
                arguments_json: "{}".into(),
            })
            .await;
        assert!(
            matches!(denied, Err(RpcClientError::Remote(error)) if matches!(*error, RpcError::Gate(GateError::Unauthorized)))
        );
        eventually(|| !other.exists()).await;

        fs::write(profile.path().join("octoii.jsonc"), DISABLED).unwrap();
        let result = operator
            .tool(ToolRequest::Search {
                session: Some(session),
                query: "mcp.browser".into(),
            })
            .await
            .unwrap();
        assert_eq!(result.json, "[]");
        server.abort();
        commands.close().await.unwrap();
        runtime.mcp.shutdown().await;
        runtime.shutdown_store().await.unwrap();
    });
}

#[test]
#[ignore = "requires octoii-browser v0.0.4 and a local Chrome Headless Shell installation"]
fn installed_sidecar_negotiates_stdio_and_control() {
    crate::test_support::hub::run_native_fixture(|| async {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let binary = std::env::var_os("OCTOII_BROWSER_BIN").expect("set OCTOII_BROWSER_BIN");
        let mut managed = crate::mcp::managed_declaration(None, Some(Path::new(&binary))).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let McpServer::Stdio { args, .. } = &mut managed else {
            unreachable!()
        };
        args.extend(["--allow-loopback-port".into(), port.to_string()]);
        let fixture = tokio::spawn(async move {
            let page = include_str!("managed_sidecar.html");
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut request = [0; 4096];
                    if socket.read(&mut request).await.unwrap_or(0) != 0 {
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{page}",
                            page.len()
                        );
                        let _ = socket.write_all(response.as_bytes()).await;
                    }
                });
            }
        });
        let (_profile, _work, runtime, _, host) = runtime_with_sidecar(Some(managed)).await;
        let (operator, server) = fixture_server(&runtime, host).await;
        let catalog = search(&operator).await;
        assert!(!catalog.as_array().unwrap().is_empty());
        let target = SidecarTarget::Operator(None);
        let (_, audit) = operator
            .sidecar_control(
                target,
                SidecarOperation::SubscribeAudit,
                SidecarPayload(String::new()),
            )
            .await
            .unwrap();
        let mut audit = audit.unwrap();

        let handle = smoke_tool(
            &operator,
            "open",
            json!({"url":format!("http://localhost:{port}/")}),
        )
        .await;
        let observed = smoke_tool(&operator, "observe", json!({"handle":handle})).await;
        let content = observed["content"].as_str().unwrap();
        let register = reference(content, "Register probe");
        let sign_in = reference(content, "Assert probe");
        let approval = |id: &str, credential: &str| {
            json!({
                "approval_id":id,"rp_id":"localhost","credential_id_b64url":credential,"expires_at_ms":runtime.now()+60000
            })
        };
        let (material, _) = operator.sidecar_control(target, SidecarOperation::PasskeyRegister,
            SidecarPayload(json!({"handle":handle,"approval":approval("register:probe",""),"label":"probe","trigger_ref_id":register}).to_string())).await.unwrap();
        #[derive(serde::Deserialize)]
        struct Registration<'a> {
            #[serde(borrow)]
            meta: &'a serde_json::value::RawValue,
            #[serde(borrow)]
            private_key_pkcs8_b64: &'a serde_json::value::RawValue,
        }
        let registration: Registration<'_> = serde_json::from_str(&material.0).unwrap();
        assert!(registration.private_key_pkcs8_b64.get().len() > 100);
        let meta: Value = serde_json::from_str(registration.meta.get()).unwrap();
        smoke_tool(&operator, "act", json!({"handle":handle,"action":{"kind":"wait","condition":{"kind":"text","text":"Registered"},"timeout_ms":5000}})).await;
        let approval = approval(
            "assert:probe",
            meta["credential_id_b64url"].as_str().unwrap(),
        );
        let (asserted, _) = operator.sidecar_control(target, SidecarOperation::PasskeyAssert,
            SidecarPayload(format!(r#"{{"handle":{handle},"approval":{approval},"trigger_ref_id":{sign_in},"credential":{}}}"#, material.0))).await.unwrap();
        let asserted: Value = serde_json::from_str(&asserted.0).unwrap();
        assert!(asserted.get("private_key_pkcs8_b64").is_none());
        smoke_tool(&operator, "act", json!({"handle":handle,"action":{"kind":"wait","condition":{"kind":"text","text":"Assertion succeeded"},"timeout_ms":5000}})).await;

        let handoff = smoke_tool(&operator, "handoff", json!({"operation":"begin","handle":handle,"request":{"reason":"login","instructions":"Inspect the isolated fixture","timeout_secs":30}})).await;
        let handoff_id = &handoff["handoff_id"];
        let (forms, _) = operator
            .sidecar_control(
                target,
                SidecarOperation::InspectForms,
                SidecarPayload(json!({"handle":handle,"handoff_id":handoff_id}).to_string()),
            )
            .await
            .unwrap();
        assert!(!forms.0.contains("initial-password-canary"));
        let forms: Value = serde_json::from_str(&forms.0).unwrap();
        let password = forms["forms"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|form| form["fields"].as_array().unwrap())
            .find(|field| field["input_type"] == "password")
            .unwrap();
        assert_eq!(password["has_value"], true);
        assert_eq!(password["autofilled"], false);
        operator.sidecar_control(target, SidecarOperation::SecretFill, SidecarPayload(json!({
            "handle":handle,"handoff_id":handoff_id,"approval_id":"fill:probe","expires_at_ms":runtime.now()+30_000,
            "operation":{"kind":"inject_and_submit","fields":[{"kind":"text","ref_id":password["ref_id"],"value":"synthetic-fill-canary","clear_first":true}]}
        }).to_string())).await.unwrap();

        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(frame) = audit.next_frame().await.unwrap() {
                assert!(!frame.contains("private_key_pkcs8_b64"));
                assert!(!frame.contains("synthetic-fill-canary"));
                let event: Value = serde_json::from_str(&frame).unwrap();
                if event["audit"]["action_kind"] == "secret_fill" {
                    return;
                }
            }
            panic!("expected the redacted fill audit event");
        })
        .await
        .unwrap();

        fixture.abort();
        server.abort();
        runtime.mcp.shutdown().await;
        runtime.shutdown_store().await.unwrap();
    });
}

async fn smoke_tool(operator: &OctoiiClient, name: &str, arguments: Value) -> Value {
    let response = operator
        .tool(ToolRequest::Run {
            session: None,
            tool: format!("mcp.browser.browser.{name}").parse().unwrap(),
            arguments_json: arguments.to_string(),
        })
        .await
        .unwrap_or_else(|error| panic!("{name}: {error}"));
    let value: Value = serde_json::from_str(&response.json).unwrap();
    value["structuredContent"].clone()
}

fn reference(content: &str, label: &str) -> Value {
    let id = content
        .lines()
        .find_map(|line| {
            let (id, text) = line.trim_start().strip_prefix('[')?.split_once(']')?;
            text.contains(label).then_some(id)
        })
        .unwrap_or_else(|| panic!("missing {label} in fixture observation"));
    json!(id)
}

async fn eventually(predicate: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !predicate() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
}
