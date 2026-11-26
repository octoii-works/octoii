use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::rc::Rc;
use std::time::Duration;

use async_trait::async_trait;
use octoii_core::{
    agent::{ToolEffectInput, ToolEffectOutput},
    declarations::{Exposure, ToolDeclaration, ToolSource},
    extension::{LocalFuture, Registrar, Tool},
    permissions::Effect,
};
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderValue};
use serde::Deserialize;
use serde_json::{Value, json};
use siphon_durable::EffectId;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use url::Url;

use crate::{Error, Result, tool_result};

const MAX_RESPONSE: usize = 2 * 1024 * 1024;
const MAX_CATALOG_PAGES: usize = 32;
const TIMEOUT: Duration = Duration::from_secs(20);
const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];

#[derive(Clone, Debug, Deserialize)]
pub struct McpTool {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(rename = "inputSchema")]
    pub input_schema: Value,
}

#[async_trait(?Send)]
pub trait McpClient {
    async fn list_tools(&self) -> Result<Vec<McpTool>>;
    async fn call(&self, name: &str, arguments: Value) -> Result<Value>;
}

pub struct StdioMcpClient {
    program: PathBuf,
    arguments: Vec<String>,
    environment: BTreeMap<String, String>,
}

impl StdioMcpClient {
    /// Launch settings come from server configuration, outside the tool arguments.
    pub fn new(
        program: PathBuf,
        arguments: Vec<String>,
        environment: BTreeMap<String, String>,
    ) -> Result<Self> {
        if !program.is_absolute() {
            return Err(Error::invalid("MCP stdio program must be an absolute path"));
        }
        Ok(Self {
            program,
            arguments,
            environment,
        })
    }

    fn session(&self) -> Result<StdioSession> {
        let mut child = Command::new(&self.program)
            .args(&self.arguments)
            .env_clear()
            .envs(&self.environment)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .map_err(Error::external)?;
        let input = child.stdin.take().expect("piped MCP stdin");
        let output = BufReader::new(child.stdout.take().expect("piped MCP stdout"));
        Ok(StdioSession {
            _child: child,
            input,
            output,
        })
    }
}

#[async_trait(?Send)]
impl McpClient for StdioMcpClient {
    async fn list_tools(&self) -> Result<Vec<McpTool>> {
        timed(list(self.session()?)).await
    }

    async fn call(&self, name: &str, arguments: Value) -> Result<Value> {
        timed(call(self.session()?, name, arguments)).await
    }
}

struct StdioSession {
    _child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Session for StdioSession {
    async fn exchange(&mut self, message: Value) -> Result<Option<Value>> {
        let mut line = serde_json::to_vec(&message)?;
        line.push(b'\n');
        self.input.write_all(&line).await.map_err(Error::external)?;
        self.input.flush().await.map_err(Error::external)?;
        if let Some(id) = message["id"].as_u64() {
            let mut received = 0;
            loop {
                line.clear();
                let read = (&mut self.output)
                    .take((MAX_RESPONSE - received + 1) as u64)
                    .read_until(b'\n', &mut line)
                    .await
                    .map_err(Error::external)?;
                if read == 0 {
                    return Err(Error::invalid("MCP server closed its output"));
                }
                received += read;
                if received > MAX_RESPONSE {
                    return Err(Error::invalid("MCP response exceeds the byte limit"));
                }
                let response = serde_json::from_slice(&line)?;
                if let Some(result) = matching_response(response, id)? {
                    return Ok(Some(result));
                }
            }
        }
        Ok(None)
    }
}

pub struct HttpMcpClient {
    endpoint: Url,
    client: reqwest::Client,
}

impl HttpMcpClient {
    /// The endpoint and authentication headers are operator-owned settings.
    pub fn new(endpoint: Url, headers: HeaderMap) -> Result<Self> {
        if !matches!(endpoint.scheme(), "http" | "https")
            || endpoint.host().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
        {
            return Err(Error::invalid(
                "MCP HTTP endpoint must be an HTTP(S) URL without user info",
            ));
        }
        let client = reqwest::Client::builder()
            .default_headers(headers)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(TIMEOUT)
            .build()
            .map_err(Error::external)?;
        Ok(Self { endpoint, client })
    }

    fn session(&self) -> HttpSession<'_> {
        HttpSession {
            connection: self,
            session_id: None,
            version: None,
        }
    }
}

#[async_trait(?Send)]
impl McpClient for HttpMcpClient {
    async fn list_tools(&self) -> Result<Vec<McpTool>> {
        timed(list(self.session())).await
    }

    async fn call(&self, name: &str, arguments: Value) -> Result<Value> {
        timed(call(self.session(), name, arguments)).await
    }
}

struct HttpSession<'a> {
    connection: &'a HttpMcpClient,
    session_id: Option<HeaderValue>,
    version: Option<String>,
}

impl Session for HttpSession<'_> {
    async fn exchange(&mut self, message: Value) -> Result<Option<Value>> {
        let request = self
            .connection
            .client
            .post(self.connection.endpoint.clone())
            .header(ACCEPT, "application/json, text/event-stream")
            .json(&message);
        let request = self.headers(request);
        let response = request
            .send()
            .await
            .map_err(Error::external)?
            .error_for_status()
            .map_err(Error::external)?;
        if self.version.is_none() {
            self.session_id = response.headers().get("mcp-session-id").cloned();
        }
        let Some(id) = message["id"].as_u64() else {
            return Ok(None);
        };
        let is_sse = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|header| header.to_str().ok())
            .is_some_and(|kind| kind.starts_with("text/event-stream"));
        if is_sse {
            return sse_response(response, id).await.map(Some);
        }
        let bytes = bounded_body(response).await?;
        matching_response(serde_json::from_slice(&bytes)?, id)?
            .map(Some)
            .ok_or_else(|| Error::invalid("MCP response does not match the request"))
    }

    fn negotiated(&mut self, version: String) {
        self.version = Some(version);
    }

    async fn close(&self) {
        if self.session_id.is_some() {
            let request = self
                .connection
                .client
                .delete(self.connection.endpoint.clone());
            let _ = self
                .headers(request)
                .timeout(Duration::from_secs(2))
                .send()
                .await;
        }
    }
}

impl HttpSession<'_> {
    fn headers(&self, mut request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if let Some(session_id) = &self.session_id {
            request = request.header("mcp-session-id", session_id);
        }
        if let Some(version) = &self.version {
            request = request.header("mcp-protocol-version", version);
        }
        request
    }
}

trait Session {
    async fn exchange(&mut self, message: Value) -> Result<Option<Value>>;
    fn negotiated(&mut self, _version: String) {}
    async fn close(&self) {}
}

async fn list(mut session: impl Session) -> Result<Vec<McpTool>> {
    let result = list_initialized(&mut session).await;
    session.close().await;
    result
}

async fn list_initialized(session: &mut impl Session) -> Result<Vec<McpTool>> {
    initialize(session).await?;
    let mut tools = Vec::new();
    let mut cursor = None;
    for page in 0..MAX_CATALOG_PAGES {
        let params = cursor
            .as_ref()
            .map_or_else(|| json!({}), |cursor| json!({ "cursor": cursor }));
        let result = request(session, 2 + page as u64, "tools/list", params).await?;
        let response: ToolPage = serde_json::from_value(result)?;
        tools.extend(response.tools);
        cursor = response.next_cursor;
        if cursor.is_none() {
            return Ok(tools);
        }
    }
    Err(Error::invalid("MCP catalog has too many pages"))
}

#[derive(Deserialize)]
struct ToolPage {
    tools: Vec<McpTool>,
    #[serde(rename = "nextCursor")]
    next_cursor: Option<String>,
}

async fn call(mut session: impl Session, name: &str, arguments: Value) -> Result<Value> {
    initialize(&mut session).await?;
    let result = request(
        &mut session,
        2,
        "tools/call",
        json!({ "name": name, "arguments": arguments }),
    )
    .await;
    session.close().await;
    result
}

async fn initialize(session: &mut impl Session) -> Result<()> {
    let result = request(
        session,
        1,
        "initialize",
        json!({
            "protocolVersion": PROTOCOL_VERSIONS[0],
            "capabilities": {},
            "clientInfo": { "name": "octoii", "version": env!("CARGO_PKG_VERSION") }
        }),
    )
    .await?;
    let version = result["protocolVersion"]
        .as_str()
        .filter(|version| PROTOCOL_VERSIONS.contains(version))
        .ok_or_else(|| Error::invalid("unsupported MCP protocol version"))?;
    session.negotiated(version.to_owned());
    session
        .exchange(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .await?;
    Ok(())
}

async fn request(
    session: &mut impl Session,
    id: u64,
    method: &str,
    params: Value,
) -> Result<Value> {
    session
        .exchange(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
        .await?
        .ok_or_else(|| Error::invalid("MCP request returned no response"))
}

async fn timed<T>(future: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(TIMEOUT, future)
        .await
        .map_err(Error::external)?
}

fn matching_response(mut response: Value, id: u64) -> Result<Option<Value>> {
    if response["id"] != id {
        return Ok(None);
    }
    if response["jsonrpc"] != "2.0" {
        return Err(Error::invalid("invalid MCP JSON-RPC version"));
    }
    if let Some(error) = response.get("error") {
        return Err(Error::external(error.to_string()));
    }
    if let Some(result) = response
        .as_object_mut()
        .and_then(|object| object.remove("result"))
    {
        return Ok(Some(result));
    }
    Err(Error::invalid("MCP response has no result"))
}

async fn bounded_body(mut response: reqwest::Response) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(Error::external)? {
        if bytes.len() + chunk.len() > MAX_RESPONSE {
            return Err(Error::invalid("MCP response exceeds the byte limit"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn sse_response(mut response: reqwest::Response, id: u64) -> Result<Value> {
    let mut line = Vec::new();
    let mut data = Vec::new();
    let mut received = 0;
    while let Some(chunk) = response.chunk().await.map_err(Error::external)? {
        received += chunk.len();
        if received > MAX_RESPONSE {
            return Err(Error::invalid("MCP event stream exceeds the byte limit"));
        }
        for segment in chunk.split_inclusive(|&byte| byte == b'\n') {
            line.extend_from_slice(segment);
            if !line.ends_with(b"\n") {
                continue;
            }
            let content = line.strip_suffix(b"\n").expect("checked line break");
            let content = content.strip_suffix(b"\r").unwrap_or(content);
            if content.is_empty() && !data.is_empty() {
                if let Some(result) = matching_response(serde_json::from_slice(&data)?, id)? {
                    return Ok(result);
                }
                data.clear();
            } else if let Some(payload) = content.strip_prefix(b"data:") {
                data.extend_from_slice(payload.strip_prefix(b" ").unwrap_or(payload));
                data.push(b'\n');
            }
            line.clear();
        }
    }
    Err(Error::invalid("MCP event stream ended before the response"))
}

#[derive(Default)]
pub(crate) struct McpRegistry {
    clients: BTreeMap<String, Rc<dyn McpClient>>,
    bound: Option<Vec<Rc<McpToolBinding>>>,
}

impl McpRegistry {
    pub(crate) fn insert(&mut self, name: String, client: Rc<dyn McpClient>) {
        self.clients.insert(name, client);
        self.bound = None;
    }

    pub(crate) async fn bind_catalog(&mut self) -> Result<()> {
        let mut tools = BTreeMap::new();
        for (server, client) in &self.clients {
            for tool in client.list_tools().await? {
                let tool = Rc::new(McpToolBinding::new(server, tool, client.clone())?);
                if tools.insert(tool.declaration.name.clone(), tool).is_some() {
                    return Err(Error::invalid("MCP catalog contains duplicate names"));
                }
            }
        }
        self.bound = Some(tools.into_values().collect());
        Ok(())
    }

    pub(crate) fn register(&self, registrar: &mut Registrar) -> std::result::Result<(), String> {
        if let Some(tools) = &self.bound {
            for tool in tools {
                registrar.tool(tool.clone())?;
            }
        } else if !self.clients.is_empty() {
            return Err("configured MCP clients require a bound catalog".into());
        }
        Ok(())
    }
}

struct McpToolBinding {
    name: String,
    declaration: ToolDeclaration,
    client: Rc<dyn McpClient>,
}

impl McpToolBinding {
    fn new(server: &str, tool: McpTool, client: Rc<dyn McpClient>) -> Result<Self> {
        if !valid_name(server) || server.contains('.') || !valid_name(&tool.name) {
            return Err(Error::invalid("invalid MCP server or tool name"));
        }
        let declaration = ToolDeclaration {
            name: format!("mcp.{server}.{}", tool.name),
            description: tool.description,
            input_schema: tool.input_schema,
            source: ToolSource::Mcp,
            exposure: Exposure::Script,
        };
        Ok(Self {
            name: tool.name,
            declaration,
            client,
        })
    }
}

impl Tool for McpToolBinding {
    fn declaration(&self) -> ToolDeclaration {
        self.declaration.clone()
    }

    fn exposure(&self) -> Exposure {
        self.declaration.exposure
    }

    fn effect(&self, _: &Value) -> std::result::Result<Effect, String> {
        Ok(Effect::External)
    }

    fn exec<'a>(
        &'a self,
        _: EffectId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput> {
        Box::pin(async move {
            let arguments = input.call.arguments;
            if !arguments.is_object() {
                return Ok(tool_result(Err(Error::invalid(
                    "MCP arguments must be an object",
                ))));
            }
            Ok(tool_result(self.client.call(&self.name, arguments).await))
        })
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responses_are_matched_by_request_id() {
        assert_eq!(
            matching_response(json!({ "jsonrpc": "2.0", "id": 7, "result": null }), 7).unwrap(),
            Some(Value::Null)
        );
        assert_eq!(
            matching_response(json!({ "jsonrpc": "2.0", "id": 8, "result": {} }), 7).unwrap(),
            None
        );
        assert!(matching_response(json!({ "jsonrpc": "2.0", "id": 7, "error": {"code": -32601, "message": "missing"} }), 7).is_err());
    }
}
