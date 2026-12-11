//! Real MCP JSON-RPC 2.0 transports built strictly above `octoii/v1` (`OctoiiClient`)
//! and loopback `vault.proxy` (RFC-0004 §1.1):
//! - [`StdioPipeMcpClient`]: runs local stdio MCP servers as sandboxed `ProcIo::Pipe` children
//! - [`StreamableHttpMcpClient`]: calls remote Streamable HTTP (JSON / SSE) MCP servers through `vault.proxy`
//! - [`RoutedToolInvoker`]: multiplexes multiple MCP server backends behind one [`ToolInvoker`]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::Bytes;
use http::header::{ACCEPT, CONTENT_TYPE};
use http::{Method, Request, Uri};
use http_body_util::{BodyExt, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use octoii_client::OctoiiClient;
use octoii_core::{
    AccessMode, NetScope, ParentExitPolicy, ProcInstance, ProcIo, PtySize, SessionId, StopSignal,
};
use octoii_protocol::SpawnProcRequest;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::Mutex;

use crate::mcp::{BoxFuture, McpToolSpec, ToolInvoker};

const MCP_PROTOCOL_VERSION: &str = "2025-03-26";
const DEFAULT_PIPE_READ_TIMEOUT_MS: u64 = 15_000;
const MAX_LINE_BUFFER_BYTES: usize = 2 * 1024 * 1024;

/// Configuration for launching a sandboxed headless Stdio MCP server via `proc.spawn(io: Pipe)`.
#[derive(Clone, Debug)]
pub struct StdioMcpServerConfig {
    pub server_id: String,
    pub session_id: SessionId,
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: BTreeMap<String, String>,
    pub sandboxed: bool,
    pub net_scope: Option<NetScope>,
}

struct StdioState {
    read_buf: Vec<u8>,
}

/// Live JSON-RPC 2.0 Stdio MCP client backed by a kernel-managed `ProcIo::Pipe` subprocess.
#[derive(Clone)]
pub struct StdioPipeMcpClient {
    server_id: String,
    client: OctoiiClient,
    instance: ProcInstance,
    next_id: Arc<AtomicU64>,
    io: Arc<Mutex<StdioState>>,
}

impl StdioPipeMcpClient {
    /// Spawns the MCP server via `proc.spawn(io: Pipe)` and completes MCP `initialize` handshake.
    pub async fn spawn_and_initialize(
        client: OctoiiClient,
        config: StdioMcpServerConfig,
    ) -> Result<Self, String> {
        let view = client
            .proc_spawn(SpawnProcRequest {
                session_id: config.session_id,
                program: config.program,
                args: config.args,
                cwd: config.cwd,
                env: config.env,
                size: PtySize::default(),
                access_mode: AccessMode::ReadOnly,
                parent: None,
                parent_exit_policy: ParentExitPolicy::Detached,
                sandboxed: config.sandboxed,
                io: ProcIo::Pipe,
                idempotency_key: None,
                secret_refs: Vec::new(),
                net_scope: config.net_scope,
            })
            .await
            .map_err(|e| format!("failed to spawn stdio MCP server '{}': {e}", config.server_id))?;

        let mcp = Self {
            server_id: config.server_id,
            client,
            instance: view.instance,
            next_id: Arc::new(AtomicU64::new(1)),
            io: Arc::new(Mutex::new(StdioState {
                read_buf: Vec::new(),
            })),
        };

        let _init = mcp
            .rpc(
                "initialize",
                json!({
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": { "name": "octoii-services", "version": env!("CARGO_PKG_VERSION") }
                }),
            )
            .await?;
        mcp.notify("notifications/initialized", json!({})).await?;
        Ok(mcp)
    }

    pub fn server_id(&self) -> &str {
        &self.server_id
    }

    pub fn instance(&self) -> ProcInstance {
        self.instance
    }

    /// Queries `tools/list` from the live MCP server and normalizes them into [`McpToolSpec`]s.
    pub async fn list_tools(&self) -> Result<Vec<McpToolSpec>, String> {
        let result = self.rpc("tools/list", json!({})).await?;
        parse_tools_list(&self.server_id, &result)
    }

    /// Invokes `tools/call` on the live stdio MCP server.
    pub async fn call_tool(&self, tool_name: &str, args_json: &str) -> Result<String, String> {
        let arguments: Value = serde_json::from_str(args_json)
            .map_err(|e| format!("invalid tool arguments JSON: {e}"))?;
        let result = self
            .rpc(
                "tools/call",
                json!({ "name": tool_name, "arguments": arguments }),
            )
            .await?;
        extract_tool_call_result(&result)
    }

    /// Gracefully stops the underlying `ProcIo::Pipe` subprocess.
    pub async fn shutdown(&self) -> Result<(), String> {
        let _ = self
            .client
            .proc_stop(self.instance, StopSignal::Terminate, true)
            .await
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        let mut line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
        .map_err(|e| e.to_string())?;
        line.push('\n');
        let _guard = self.io.lock().await;
        self.client
            .proc_pipe_write(self.instance, line.into_bytes(), false)
            .await
            .map_err(|e| format!("stdio MCP notify write failed: {e}"))
    }

    async fn rpc(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut line = serde_json::to_string(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .map_err(|e| e.to_string())?;
        line.push('\n');

        let mut guard = self.io.lock().await;
        self.client
            .proc_pipe_write(self.instance, line.into_bytes(), false)
            .await
            .map_err(|e| format!("stdio MCP write failed: {e}"))?;

        loop {
            if let Some(msg_line) = take_next_json_line(&mut guard.read_buf) {
                let parsed: Value = serde_json::from_slice(&msg_line)
                    .map_err(|e| format!("invalid JSON-RPC frame from MCP server: {e}"))?;
                if parsed.get("id").and_then(Value::as_u64) == Some(id) {
                    return unwrap_jsonrpc_response(parsed);
                }
                // Ignore server-initiated notifications while awaiting matching response id.
                continue;
            }
            let chunk = self
                .client
                .proc_pipe_read(self.instance, 64 * 1024, Some(DEFAULT_PIPE_READ_TIMEOUT_MS))
                .await
                .map_err(|e| format!("stdio MCP read failed: {e}"))?;
            if !chunk.stdout.is_empty() {
                if guard.read_buf.len() + chunk.stdout.len() > MAX_LINE_BUFFER_BYTES {
                    return Err("stdio MCP response exceeded 2 MiB line limit".into());
                }
                guard.read_buf.extend_from_slice(&chunk.stdout);
                continue;
            }
            if chunk.eof {
                let stderr = String::from_utf8_lossy(&chunk.stderr);
                return Err(format!(
                    "stdio MCP server '{}' exited before replying (stderr: {})",
                    self.server_id,
                    stderr.trim()
                ));
            }
            return Err(format!(
                "stdio MCP server '{}' timed out waiting for '{method}'",
                self.server_id
            ));
        }
    }
}

impl ToolInvoker for StdioPipeMcpClient {
    fn invoke<'a>(
        &'a self,
        server_id: &'a str,
        tool_name: &'a str,
        args_json: &'a str,
    ) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move {
            if server_id != self.server_id {
                return Err(format!(
                    "stdio MCP client bound to '{}', cannot invoke '{server_id}'",
                    self.server_id
                ));
            }
            self.call_tool(tool_name, args_json).await
        })
    }
}

/// Streamable HTTP MCP client routing all outbound requests through the daemon's loopback
/// `vault.proxy` so remote API keys never leave the vault (RFC-0004 §1.1).
#[derive(Clone, Debug)]
pub struct StreamableHttpMcpClient {
    server_id: String,
    vault_proxy_url: String,
    target_url: String,
    secret_ref: String,
    caller_token: String,
    next_id: Arc<AtomicU64>,
}

impl StreamableHttpMcpClient {
    pub fn new(
        server_id: impl Into<String>,
        vault_proxy_url: impl Into<String>,
        target_url: impl Into<String>,
        secret_ref: impl Into<String>,
        caller_token: impl Into<String>,
    ) -> Self {
        Self {
            server_id: server_id.into(),
            vault_proxy_url: vault_proxy_url.into(),
            target_url: target_url.into(),
            secret_ref: secret_ref.into(),
            caller_token: caller_token.into(),
            next_id: Arc::new(AtomicU64::new(1)),
        }
    }

    pub fn server_id(&self) -> &str {
        &self.server_id
    }

    pub async fn list_tools(&self) -> Result<Vec<McpToolSpec>, String> {
        let result = self.rpc("tools/list", json!({})).await?;
        parse_tools_list(&self.server_id, &result)
    }

    pub async fn call_tool(&self, tool_name: &str, args_json: &str) -> Result<String, String> {
        let arguments: Value = serde_json::from_str(args_json)
            .map_err(|e| format!("invalid tool arguments JSON: {e}"))?;
        let result = self
            .rpc(
                "tools/call",
                json!({ "name": tool_name, "arguments": arguments }),
            )
            .await?;
        extract_tool_call_result(&result)
    }

    async fn rpc(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let body_bytes = serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .map_err(|e| e.to_string())?;

        let proxy_uri: Uri = self
            .vault_proxy_url
            .parse()
            .map_err(|e| format!("invalid vault proxy URL '{}': {e}", self.vault_proxy_url))?;
        let host = proxy_uri
            .host()
            .ok_or_else(|| "vault proxy URL missing host".to_string())?;
        let port = proxy_uri.port_u16().unwrap_or(80);
        let stream = TcpStream::connect((host, port))
            .await
            .map_err(|e| format!("failed to connect to vault.proxy at {host}:{port}: {e}"))?;

        let (mut sender, conn) = http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|e| format!("vault.proxy HTTP handshake failed: {e}"))?;
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let req = Request::builder()
            .method(Method::POST)
            .uri("/v1/proxy")
            .header("host", format!("{host}:{port}"))
            .header("x-octoii-proxy-token", &self.caller_token)
            .header("x-octoii-secret-ref", &self.secret_ref)
            .header("x-octoii-target-url", &self.target_url)
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream")
            .body(Full::new(Bytes::from(body_bytes)))
            .map_err(|e| e.to_string())?;

        let resp = sender
            .send_request(req)
            .await
            .map_err(|e| format!("vault.proxy request failed: {e}"))?;
        let status = resp.status();
        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let bytes = resp
            .into_body()
            .collect()
            .await
            .map_err(|e| format!("failed to read vault.proxy response body: {e}"))?
            .to_bytes();

        if !status.is_success() {
            return Err(format!(
                "HTTP MCP server '{}' returned status {}: {}",
                self.server_id,
                status,
                String::from_utf8_lossy(&bytes).trim()
            ));
        }

        let parsed = if content_type.contains("text/event-stream") {
            parse_sse_jsonrpc(&bytes, id)?
        } else {
            serde_json::from_slice(&bytes)
                .map_err(|e| format!("invalid JSON-RPC body from HTTP MCP: {e}"))?
        };
        unwrap_jsonrpc_response(parsed)
    }
}

impl ToolInvoker for StreamableHttpMcpClient {
    fn invoke<'a>(
        &'a self,
        server_id: &'a str,
        tool_name: &'a str,
        args_json: &'a str,
    ) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move {
            if server_id != self.server_id {
                return Err(format!(
                    "HTTP MCP client bound to '{}', cannot invoke '{server_id}'",
                    self.server_id
                ));
            }
            self.call_tool(tool_name, args_json).await
        })
    }
}

/// Routes tool invocations across heterogeneous MCP transports (Stdio Pipe + Streamable HTTP)
/// keyed by `server_id`.
#[derive(Default)]
pub struct RoutedToolInvoker {
    backends: BTreeMap<String, Arc<dyn ToolInvoker>>,
}

impl RoutedToolInvoker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(
        &mut self,
        server_id: impl Into<String>,
        invoker: Arc<dyn ToolInvoker>,
    ) -> &mut Self {
        self.backends.insert(server_id.into(), invoker);
        self
    }
}

impl ToolInvoker for RoutedToolInvoker {
    fn invoke<'a>(
        &'a self,
        server_id: &'a str,
        tool_name: &'a str,
        args_json: &'a str,
    ) -> BoxFuture<'a, Result<String, String>> {
        let backend = self.backends.get(server_id).cloned();
        Box::pin(async move {
            let Some(invoker) = backend else {
                return Err(format!("no MCP transport registered for server '{server_id}'"));
            };
            invoker.invoke(server_id, tool_name, args_json).await
        })
    }
}

fn take_next_json_line(buf: &mut Vec<u8>) -> Option<Vec<u8>> {
    while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
        let mut line: Vec<u8> = buf.drain(..=pos).collect();
        if line.ends_with(b"\n") {
            line.pop();
        }
        if line.ends_with(b"\r") {
            line.pop();
        }
        if !line.is_empty() {
            return Some(line);
        }
    }
    None
}

fn parse_sse_jsonrpc(bytes: &[u8], expected_id: u64) -> Result<Value, String> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| "SSE response from HTTP MCP is not valid UTF-8".to_string())?;
    let mut last_value: Option<Value> = None;
    for line in text.lines() {
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let trimmed = data.trim();
        if trimmed.is_empty() || trimmed == "[DONE]" {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            if val.get("id").and_then(Value::as_u64) == Some(expected_id) {
                return Ok(val);
            }
            last_value = Some(val);
        }
    }
    last_value.ok_or_else(|| "SSE stream contained no JSON-RPC data event".to_string())
}

fn unwrap_jsonrpc_response(resp: Value) -> Result<Value, String> {
    if let Some(err) = resp.get("error") {
        return Err(format!("MCP JSON-RPC error: {err}"));
    }
    resp.get("result")
        .cloned()
        .ok_or_else(|| "MCP JSON-RPC response missing 'result'".to_string())
}

fn parse_tools_list(server_id: &str, result: &Value) -> Result<Vec<McpToolSpec>, String> {
    let Some(items) = result.get("tools").and_then(Value::as_array) else {
        return Err("MCP tools/list result missing 'tools' array".into());
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            continue;
        };
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let input_schema = item
            .get("inputSchema")
            .or_else(|| item.get("input_schema"))
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object" }));
        out.push(McpToolSpec {
            server_id: server_id.to_string(),
            name: name.to_string(),
            description,
            input_schema,
        });
    }
    Ok(out)
}

fn extract_tool_call_result(result: &Value) -> Result<String, String> {
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        return Err(serde_json::to_string(result).unwrap_or_else(|_| "MCP tool error".into()));
    }
    if let Some(structured) = result.get("structuredContent") {
        return serde_json::to_string(structured).map_err(|e| e.to_string());
    }
    if let Some(content) = result.get("content").and_then(Value::as_array)
        && content.len() == 1
        && content[0].get("type").and_then(Value::as_str) == Some("text")
        && let Some(text) = content[0].get("text").and_then(Value::as_str)
    {
        return serde_json::to_string(text).map_err(|e| e.to_string());
    }
    serde_json::to_string(result).map_err(|e| e.to_string())
}
