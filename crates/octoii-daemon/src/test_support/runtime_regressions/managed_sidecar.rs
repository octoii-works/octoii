use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use octoii_client::client::RpcClientError;
use octoii_protocol::{
    config::McpServer,
    rpc::{RpcError, SidecarOperation, SidecarParameters, SidecarTarget},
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
        let socket = run.join("control.sock");
        assert_eq!(
            socket.symlink_metadata().unwrap().permissions().mode() & 0o777,
            0o600
        );

        let (operator, server) = fixture_server(&runtime, host).await;
        let proc_client = OctoiiClient::new(runtime.socket.clone(), RpcCredential::Proc(token));
        let target = SidecarTarget::Proc(instance);
        for operation in [
            SidecarOperation::SecretFill,
            SidecarOperation::ScreencastStart,
            SidecarOperation::ScreencastInput,
            SidecarOperation::ScreencastStop,
            SidecarOperation::PasskeyList,
            SidecarOperation::PasskeyRevoke,
        ] {
            let denied = proc_client
                .sidecar_control(target, operation, SidecarParameters(String::new()))
                .await;
            assert!(
                matches!(denied, Err(RpcClientError::Remote(error)) if matches!(*error, RpcError::Gate(GateError::Unauthorized)))
            );
        }
        let (list, _) = operator
            .sidecar_control(
                target,
                SidecarOperation::PasskeyList,
                SidecarParameters(String::new()),
            )
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&list).unwrap(),
            json!({"credentials":[]})
        );
        let (_, mut frames) = operator
            .sidecar_control(
                target,
                SidecarOperation::ScreencastStart,
                SidecarParameters("{}".into()),
            )
            .await
            .unwrap();
        let event = frames
            .as_mut()
            .unwrap()
            .next_frame()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&event).unwrap()["event"],
            "screencast_frame"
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
        assert!(other.join("control.sock").exists());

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
#[ignore = "requires a local octoii-browser v0.0.3 installation and a system Chromium app"]
fn installed_sidecar_negotiates_stdio_and_control() {
    crate::test_support::hub::run_native_fixture(|| async {
        let binary = std::env::var_os("OCTOII_BROWSER_BIN")
            .expect("set OCTOII_BROWSER_BIN for the native smoke test");
        let managed = crate::mcp::managed_declaration(None, Some(Path::new(&binary))).unwrap();
        let (_profile, _work, runtime, _, host) = runtime_with_sidecar(Some(managed)).await;
        let (operator, server) = fixture_server(&runtime, host).await;
        let found = operator
            .tool(ToolRequest::Search {
                session: None,
                query: "mcp.browser.browser.open".into(),
            })
            .await
            .unwrap();
        let found: Value = serde_json::from_str(&found.json).unwrap();
        assert_eq!(found[0]["id"], "mcp.browser.browser.open");
        let list = operator
            .tool(ToolRequest::Run {
                session: None,
                tool: "mcp.browser.browser.list".parse().unwrap(),
                arguments_json: "{}".into(),
            })
            .await
            .unwrap();
        let list: Value = serde_json::from_str(&list.json).unwrap();
        assert_eq!(list["structuredContent"]["handles"], json!([]));
        let params = json!({"handle":{"id":"missing","location":"host","target_id":"missing",
            "created_at_ms":0,"owner_session":"operator"},"handoff_id":"missing"});
        let rejected = operator
            .sidecar_control(
                SidecarTarget::Operator(None),
                SidecarOperation::ScreencastStop,
                SidecarParameters(params.to_string()),
            )
            .await;
        assert!(
            matches!(rejected, Err(RpcClientError::Remote(error)) if matches!(error.as_ref(), RpcError::Host { message } if message == "MCP server rejected the request"))
        );
        server.abort();
        runtime.mcp.shutdown().await;
        runtime.shutdown_store().await.unwrap();
    });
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
