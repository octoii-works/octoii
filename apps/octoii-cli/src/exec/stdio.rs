use octoii_client::client::OctoiiClient;
use octoii_protocol::syscall::{Syscall, SyscallReply};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io;
use tokio::io::{
    AsyncBufReadExt as _, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader,
};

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
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Execute {
    code: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Secret {
    label: String,
    purpose: String,
    consumer: String,
    #[serde(default)]
    mode: String,
}

pub(super) async fn serve(client: OctoiiClient) -> crate::Result<()> {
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
            "tools/call" if initialized => call(&client, id.clone(), request.params).await,
            _ => failure(id.clone(), -32601, "Method unavailable"),
        };
        write(&mut output, capped(id, response)).await?;
    }
}

async fn call(client: &OctoiiClient, id: Value, params: Value) -> Value {
    let Ok(call) = serde_json::from_value::<Call>(params) else {
        return failure(id, -32602, "Invalid tool call");
    };
    let result = match call.name.as_str() {
        "octoii_execute" => {
            let Ok(args) = serde_json::from_value::<Execute>(call.arguments) else {
                return failure(id, -32602, "Invalid tool arguments");
            };
            match client
                .call_syscall(Syscall::ExecuteProc { code: args.code })
                .await
            {
                Ok(SyscallReply::ToolValue { json }) => {
                    match serde_json::from_str::<Value>(&json) {
                        Ok(value) => Ok(value),
                        Err(_) => return failure(id, -32603, "Invalid Proc tool response"),
                    }
                }
                Err(error) => Err(error.to_string()),
                Ok(_) => return failure(id, -32603, "Invalid Proc tool response"),
            }
        }
        "octoii_request_secret" => {
            let Ok(Secret {
                label,
                purpose,
                consumer,
                mode,
            }) = serde_json::from_value::<Secret>(call.arguments)
            else {
                return failure(id, -32602, "Invalid secret request");
            };
            if label.is_empty()
                || purpose.is_empty()
                || consumer.is_empty()
                || !matches!(mode.as_str(), "" | "authorize_existing" | "collect_new")
            {
                return failure(id, -32602, "Invalid secret request");
            }
            Err("This Proc has no registered vault consumer".into())
        }
        _ => return failure(id, -32602, "Unknown tool"),
    };
    let is_error = result.is_err();
    let body = result.unwrap_or_else(|error| json!({"error":error}));
    success(
        id,
        json!({"content":[{"type":"text","text":body.to_string()}],"structuredContent":body,"isError":is_error}),
    )
}

fn schemas() -> Value {
    json!({"tools":[
        {"name":"octoii_execute","description":"Execute bounded CodeMode in the current Proc.","inputSchema":{"type":"object","properties":{"code":{"type":"string"}},"required":["code"],"additionalProperties":false}},
        {"name":"octoii_request_secret","description":"Request a one-use reference to a vault credential, or ask the user to enter a new credential securely. Use the exact consumer string from an eligible HTTPS tool description.","inputSchema":{"type":"object","properties":{"label":{"type":"string","description":"Vault key"},"purpose":{"type":"string","description":"Purpose approved for this use"},"consumer":{"type":"string","description":"Exact registered tool and HTTPS endpoint from its description"},"mode":{"type":"string","enum":["authorize_existing","collect_new"],"default":"authorize_existing"}},"required":["label","purpose","consumer"],"additionalProperties":false}}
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
