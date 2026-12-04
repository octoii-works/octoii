use std::{io, path::Path, time::Duration};

use octoii_client::ipc::{CodeModeProgress, CodeModeRequest, execute_code_mode_with_progress};
use octoii_core::agent::CodeModeOperation;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader},
    time::{Instant, interval_at},
};

use super::{invocation_id, receipt_body};

const MAX_INPUT: usize = 96 * 1024;
const MAX_RESPONSE: usize = 24_000;
const PROTOCOL: &str = "2025-11-25";

#[derive(Deserialize)]
struct Request {
    jsonrpc: String,
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Call {
    name: String,
    arguments: Value,
    #[serde(rename = "_meta")]
    metadata: Option<Value>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Execute {
    code: String,
    idempotency_key: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Secret {
    label: String,
    purpose: String,
    consumer: String,
    #[serde(default)]
    mode: octoii_core::agent::SecretRequestMode,
    idempotency_key: Option<String>,
}

pub(super) enum Backend<'a> {
    Legacy {
        directory: &'a Path,
        token: &'a str,
    },
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    Proc(octoii_client::proc_os::ProcClient),
}

pub(super) async fn serve(backend: Backend<'_>) -> crate::Result<()> {
    let mut input = BufReader::new(tokio::io::stdin());
    let mut output = tokio::io::stdout();
    let mut frame = Vec::new();
    let mut initialized = false;
    loop {
        frame.clear();
        let received = (&mut input)
            .take((MAX_INPUT + 1) as u64)
            .read_until(b'\n', &mut frame)
            .await?;
        if received == 0 {
            return Ok(());
        }
        if received > MAX_INPUT {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "MCP frame exceeds the byte limit",
            )
            .into());
        }
        let Ok(request) = serde_json::from_slice::<Request>(&frame) else {
            write(
                &mut output,
                failure(Value::Null, -32700, "Invalid JSON-RPC frame"),
            )
            .await?;
            continue;
        };
        let Some(id) = request.id else { continue };
        if request.jsonrpc != "2.0" || !rpc_id(&id) {
            write(
                &mut output,
                failure(Value::Null, -32600, "Invalid JSON-RPC request"),
            )
            .await?;
            continue;
        }
        let response = match request.method.as_str() {
            "initialize" if !initialized => {
                initialized = true;
                success(
                    id.clone(),
                    json!({"protocolVersion":PROTOCOL,"capabilities":{"tools":{}},"serverInfo":{"name":"octoii","version":env!("CARGO_PKG_VERSION")}}),
                )
            }
            "ping" => success(id.clone(), json!({})),
            "tools/list" if initialized => success(id.clone(), schemas()),
            "tools/call" if initialized => {
                call(&backend, id.clone(), request.params, &mut output).await?
            }
            _ => failure(id.clone(), -32601, "Method unavailable"),
        };
        write(&mut output, capped(id, response)).await?;
    }
}

async fn call(
    backend: &Backend<'_>,
    id: Value,
    params: Value,
    output: &mut (impl AsyncWrite + Unpin),
) -> io::Result<Value> {
    let Ok(call) = serde_json::from_value::<Call>(params) else {
        return Ok(failure(id, -32602, "Invalid tool call"));
    };
    let Ok((operation, invocation)) = operation(&call.name, call.arguments) else {
        return Ok(failure(id, -32602, "Unknown tool or invalid arguments"));
    };
    let invocation = invocation.unwrap_or_else(invocation_id);
    let (directory, token) = match backend {
        Backend::Legacy { directory, token } => (*directory, *token),
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        Backend::Proc(client) => return Ok(proc_call(client, id, operation).await),
    };
    let progress = call
        .metadata
        .as_ref()
        .and_then(|meta| meta.get("progressToken"))
        .filter(|token| rpc_id(token));
    let mut heartbeat = interval_at(
        Instant::now() + Duration::from_secs(1),
        Duration::from_secs(1),
    );
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut seq = 0u64;
    let (send, mut events) = tokio::sync::mpsc::channel(32);
    let result = execute_code_mode_with_progress(
        directory,
        CodeModeRequest {
            token: token.into(),
            idempotency_key: invocation.clone(),
            operation,
        },
        move |event| {
            let _ = send.try_send(event);
        },
    );
    tokio::pin!(result);
    let result = loop {
        tokio::select! {
            biased;
            Some(update) = events.recv() => {
                if let Some(progress) = progress {
                    seq += 1;
                    write_script_progress(output, progress, seq, update).await?;
                }
            }
            result = &mut result => break result,
            _ = heartbeat.tick(), if progress.is_some() => {
                seq += 1;
                write(output, progress_notification(progress.expect("tick requires a progress token"), seq, None)).await?;
            }
        }
    };
    if let Some(progress) = progress {
        while let Ok(update) = events.try_recv() {
            seq += 1;
            write_script_progress(output, progress, seq, update).await?;
        }
    }
    let body = match result {
        Ok(receipt) => receipt_body(&invocation, receipt),
        Err(error) => {
            json!({"error":error.to_string(),"code":"CODEMODE_REJECTED","expected_signature":null,"did_you_mean":null,"line":null,"col":null,"is_error":true})
        }
    };
    let is_error = !matches!(
        body.get("status").and_then(Value::as_str),
        Some("complete" | "pending")
    ) || body["is_error"] == true;
    Ok(success(
        id,
        json!({"content":[{"type":"text","text":"CodeMode result in structuredContent."}],"structuredContent":body,"isError":is_error}),
    ))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
async fn proc_call(
    client: &octoii_client::proc_os::ProcClient,
    id: Value,
    operation: CodeModeOperation,
) -> Value {
    use octoii_core::proc_kernel::{Syscall, SyscallReply};
    let CodeModeOperation::Execute { code } = operation else {
        return tool_result(
            id,
            json!({"error":"This Proc has no registered vault consumer"}),
            true,
        );
    };
    match client.call(Syscall::ExecuteProc { code }).await {
        Ok(SyscallReply::ToolValue { json }) => match serde_json::from_str::<Value>(&json) {
            Ok(body) => tool_result(id, body, false),
            Err(_) => failure(id, -32603, "Invalid Proc tool response"),
        },
        Err(error) => tool_result(id, json!({"error": error.to_string()}), true),
        Ok(_) => failure(id, -32603, "Invalid Proc tool response"),
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn tool_result(id: Value, body: Value, is_error: bool) -> Value {
    success(
        id,
        json!({
            "content": [{"type": "text", "text": body.to_string()}],
            "structuredContent": body,
            "isError": is_error
        }),
    )
}

async fn write_script_progress(
    output: &mut (impl AsyncWrite + Unpin),
    token: &Value,
    sequence: u64,
    update: CodeModeProgress,
) -> io::Result<()> {
    let message = json!({"generation":update.generation,"event":update.event}).to_string();
    let message = &message[..message.floor_char_boundary(512)];
    write(
        output,
        progress_notification(token, sequence, Some(message)),
    )
    .await
}

fn progress_notification(token: &Value, sequence: u64, message: Option<&str>) -> Value {
    let mut params = json!({"progressToken":token,"progress":sequence});
    if let Some(message) = message {
        params["message"] = Value::String(message.into());
    }
    json!({"jsonrpc":"2.0","method":"notifications/progress","params":params})
}

fn operation(name: &str, arguments: Value) -> Result<(CodeModeOperation, Option<String>), ()> {
    match name {
        "octoii_execute" => {
            let args: Execute = serde_json::from_value(arguments).map_err(|_| ())?;
            Ok((
                CodeModeOperation::Execute { code: args.code },
                args.idempotency_key,
            ))
        }
        "octoii_request_secret" => {
            let args: Secret = serde_json::from_value(arguments).map_err(|_| ())?;
            Ok((
                CodeModeOperation::RequestSecret {
                    label: args.label,
                    purpose: args.purpose,
                    consumer: args.consumer,
                    mode: args.mode,
                },
                args.idempotency_key,
            ))
        }
        _ => Err(()),
    }
}

fn schemas() -> Value {
    json!({"tools":[
        {"name":"octoii_execute","description":"Execute bounded CodeMode in the current conversation.","inputSchema":{"type":"object","properties":{"code":{"type":"string"},"idempotency_key":{"type":"string"}},"required":["code"],"additionalProperties":false}},
        {"name":"octoii_request_secret","description":"Request a one-use reference to a vault credential, or ask the user to enter a new credential securely. Use the exact consumer string from an eligible HTTPS tool description.","inputSchema":{"type":"object","properties":{"label":{"type":"string","description":"Vault key"},"purpose":{"type":"string","description":"Purpose approved for this use"},"consumer":{"type":"string","description":"Exact registered tool and HTTPS endpoint from its description"},"mode":{"type":"string","enum":["authorize_existing","collect_new"],"default":"authorize_existing"},"idempotency_key":{"type":"string"}},"required":["label","purpose","consumer"],"additionalProperties":false}}
    ]})
}

fn rpc_id(value: &Value) -> bool {
    value.is_i64() || value.is_u64() || value.as_str().is_some_and(|s| (1..=128).contains(&s.len()))
}

fn success(id: Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}

fn failure(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

fn capped(id: Value, response: Value) -> Value {
    // Tool results spill to a durable artifact before arriving here. This is a
    // final wire-size invariant that also applies to errors and RPC envelopes.
    if serde_json::to_vec(&response).is_ok_and(|bytes| bytes.len() < MAX_RESPONSE) {
        response
    } else {
        failure(id, -32000, "MCP response exceeded 24,000 UTF-8 bytes")
    }
}

async fn write(output: &mut (impl AsyncWrite + Unpin), value: Value) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(&value).map_err(io::Error::other)?;
    bytes.push(b'\n');
    output.write_all(&bytes).await?;
    output.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_two_tools_and_no_nested_authority_arguments() {
        let schemas = schemas();
        assert_eq!(schemas["tools"].as_array().unwrap().len(), 2);
        assert!(
            operation(
                "octoii_execute",
                json!({"code":"return 1","thread":"other"})
            )
            .is_err()
        );
        assert!(operation("undeclared_tool", Value::Null).is_err());
    }

    #[test]
    fn collect_new_is_a_typed_external_intent() {
        use octoii_core::agent::SecretRequestMode;
        let arguments = |mode| {
            json!({
                "label": "new", "purpose": "Publish", "consumer": "fixture.publish @ https://example.test",
                "mode": mode, "idempotency_key": "same-request",
            })
        };
        let (request, key) = operation("octoii_request_secret", arguments("collect_new")).unwrap();
        assert_eq!(key.as_deref(), Some("same-request"));
        assert!(matches!(
            request,
            CodeModeOperation::RequestSecret {
                mode: SecretRequestMode::CollectNew,
                ..
            }
        ));
        let encoded = serde_json::to_value(&request).unwrap();
        assert_eq!(encoded["mode"], "collect_new");
        assert!(operation("octoii_request_secret", arguments("send_plaintext")).is_err());
        let mut with_value = arguments("collect_new");
        with_value["value"] = json!("fixture-sentinel");
        assert!(operation("octoii_request_secret", with_value).is_err());
    }

    #[test]
    fn wire_budget_counts_cjk_and_json_escape_overhead() {
        let id = json!("call");
        let normal = success(id.clone(), json!({"value":"汉".repeat(5000)}));
        assert_eq!(capped(id.clone(), normal.clone()), normal);
        let overflow = success(id.clone(), json!({"value":"汉\\".repeat(8000)}));
        let result = capped(id, overflow);
        assert!(result.get("error").is_some());
        assert!(serde_json::to_vec(&result).unwrap().len() < MAX_RESPONSE);
    }
}
