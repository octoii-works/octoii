use std::cell::Cell;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::rc::Rc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::future::join_all;
use octoii_core::proc_kernel::DispatchId;
use octoii_core::{
    declarations::{SECRET_REF_FORMAT, ToolDeclaration, ToolExposure, ToolInvocation, ToolSource},
    extension::{
        Extension, ExtensionRegistrar, LocalFuture, Registrar, SessionCleanup, ThreadCleanup, Tool,
        validate_extension_id,
    },
    permissions::Effect,
    tool_contract::{ToolEffectInput, ToolEffectOutput},
};
use reqwest::{
    StatusCode,
    header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderValue},
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use url::Url;

use crate::{Error, Result, SecretConsumer, SecretHost, secret::valid_text, tool_result};

const MAX_RESPONSE: usize = 2 * 1024 * 1024;
const MAX_CATALOG_PAGES: usize = 32;
const TIMEOUT: Duration = Duration::from_secs(20);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const PROTOCOL_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26"];
const SECRET_REF: &str = "octoii_secret_ref";
const SECRET_PURPOSE: &str = "octoii_secret_purpose";

#[derive(Clone, Debug, Deserialize)]
pub struct McpTool {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(rename = "inputSchema")]
    pub input_schema: Value,
    #[serde(default, rename = "outputSchema")]
    pub output_schema: Option<Value>,
}

#[async_trait(?Send)]
pub trait McpClient {
    async fn list_tools(&self) -> Result<Vec<McpTool>>;
    async fn call(&self, name: &str, arguments: Value) -> Result<Value>;
    fn credential_endpoint(&self) -> Option<&Url> {
        None
    }
    /// Release the current session. A later operation can open a new session.
    async fn close(&self);
}

struct SessionState<S> {
    session: Option<S>,
    last_id: u64,
}

impl<S> Default for SessionState<S> {
    fn default() -> Self {
        Self {
            session: None,
            last_id: 0,
        }
    }
}

pub struct StdioMcpClient {
    program: PathBuf,
    arguments: Vec<String>,
    environment: BTreeMap<String, String>,
    state: Mutex<SessionState<StdioSession>>,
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
            state: Mutex::new(SessionState::default()),
        })
    }

    async fn connect(&self, last_id: &mut u64) -> SessionResult<StdioSession> {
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
        let mut session = StdioSession {
            child,
            input,
            output,
        };
        initialize(&mut session, last_id).await?;
        Ok(session)
    }

    async fn with_session<T>(
        &self,
        kind: RequestKind,
        operation: impl AsyncFnOnce(&mut StdioSession, &mut u64) -> SessionResult<T>,
    ) -> Result<T> {
        let active = Cell::new(None);
        timed(&active, async {
            let mut state = self.state.lock().await;
            let SessionState { session, last_id } = &mut *state;
            // The operation owns the child so cancellation drops a stream with an unfinished frame.
            let mut cached = session.take();
            if let Some(connection) = &mut cached
                && connection
                    .child
                    .try_wait()
                    .map_err(Error::external)?
                    .is_some()
            {
                cached = None;
            }
            let mut connection = match cached {
                Some(connection) => connection,
                None => self
                    .connect(last_id)
                    .await
                    .map_err(SessionError::into_error)?,
            };
            active.set(Some(kind));
            let result = operation(&mut connection, last_id).await;
            if matches!(result, Ok(_) | Err(SessionError::Application(_))) {
                *session = Some(connection);
            }
            result.map_err(SessionError::into_error)
        })
        .await
    }
}

#[async_trait(?Send)]
impl McpClient for StdioMcpClient {
    async fn list_tools(&self) -> Result<Vec<McpTool>> {
        self.with_session(RequestKind::List, list).await
    }

    async fn call(&self, name: &str, arguments: Value) -> Result<Value> {
        self.with_session(RequestKind::Call, async |session, last_id| {
            call(session, last_id, name, &arguments).await
        })
        .await
    }

    async fn close(&self) {
        let mut state = self.state.lock().await;
        if let Some(mut session) = state.session.take() {
            let _ = session.child.kill().await;
        }
    }
}

struct StdioSession {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

impl Session for StdioSession {
    async fn exchange(&mut self, message: Value) -> SessionResult<Option<Value>> {
        let mut line = serde_json::to_vec(&message).map_err(Error::from)?;
        line.push(b'\n');
        self.input
            .write_all(&line)
            .await
            .map_err(SessionError::transport)?;
        self.input.flush().await.map_err(SessionError::transport)?;
        if let Some(id) = message["id"].as_u64() {
            let mut received = 0;
            loop {
                line.clear();
                let read = (&mut self.output)
                    .take((MAX_RESPONSE - received + 1) as u64)
                    .read_until(b'\n', &mut line)
                    .await
                    .map_err(SessionError::transport)?;
                if read == 0 {
                    return Err(SessionError::transport("MCP server closed its output"));
                }
                received += read;
                if received > MAX_RESPONSE {
                    return Err(Error::invalid("MCP response exceeds the byte limit").into());
                }
                let response = serde_json::from_slice(&line).map_err(Error::from)?;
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
    state: Mutex<SessionState<HttpSession>>,
}

impl HttpMcpClient {
    pub fn validate_endpoint(endpoint: &Url) -> Result<()> {
        if !matches!(endpoint.scheme(), "http" | "https")
            || endpoint.host().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
        {
            return Err(Error::invalid(
                "MCP HTTP endpoint must be an HTTP(S) URL without user info",
            ));
        }
        Ok(())
    }

    /// The endpoint and authentication headers are operator-owned settings.
    pub fn new(endpoint: Url, headers: HeaderMap) -> Result<Self> {
        Self::validate_endpoint(&endpoint)?;
        let client = reqwest::Client::builder()
            .default_headers(headers)
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(TIMEOUT)
            .build()
            .map_err(Error::external)?;
        Ok(Self {
            endpoint,
            client,
            state: Mutex::new(SessionState::default()),
        })
    }

    /// Execute a credential-bearing tool at most once. Its response stays at the sink.
    pub async fn call_with_secret(self, name: &str, arguments: Value) -> Result<()> {
        if self.credential_endpoint().is_none() {
            return Err(Error::Denied("the credential sink must use HTTPS".into()));
        }
        self.call_secret_once(name, arguments).await
    }

    async fn call_secret_once(&self, name: &str, arguments: Value) -> Result<()> {
        let active = Cell::new(None);
        let result = timed(&active, async {
            let mut state = self.state.lock().await;
            self.run(
                &mut state,
                RequestKind::Call,
                &active,
                async |session, last_id| call(session, last_id, name, &arguments).await,
            )
            .await
            .map_err(SessionError::into_error)
        })
        .await;
        let settlement = match result {
            Ok(value) if value["isError"] != true => Ok(()),
            Err(Error::OutcomeUnknown) => Err(Error::OutcomeUnknown),
            _ => Err(Error::External("the credential consumer failed".into())),
        };
        self.close().await;
        settlement
    }

    async fn connect(&self, last_id: &mut u64) -> SessionResult<HttpSession> {
        let mut session = HttpSession {
            endpoint: self.endpoint.clone(),
            client: self.client.clone(),
            session_id: None,
            version: None,
        };
        if let Err(error) = initialize(&mut session, last_id).await {
            if !matches!(error, SessionError::Expired(_)) {
                session.close().await;
            }
            return Err(error);
        }
        Ok(session)
    }

    async fn run<T>(
        &self,
        state: &mut SessionState<HttpSession>,
        kind: RequestKind,
        active: &Cell<Option<RequestKind>>,
        operation: impl AsyncFnOnce(&mut HttpSession, &mut u64) -> SessionResult<T>,
    ) -> SessionResult<T> {
        active.set(None);
        let SessionState { session, last_id } = state;
        let connection = match session {
            Some(connection) => connection,
            None => session.insert(self.connect(last_id).await?),
        };
        active.set(Some(kind));
        let result = operation(connection, last_id).await;
        if matches!(result, Err(SessionError::Expired(_))) {
            *session = None;
        }
        result
    }

    async fn with_session<T>(
        &self,
        kind: RequestKind,
        operation: impl AsyncFn(&mut HttpSession, &mut u64) -> SessionResult<T>,
    ) -> Result<T> {
        let active = Cell::new(None);
        timed(&active, async {
            let mut state = self.state.lock().await;
            match self.run(&mut state, kind, &active, &operation).await {
                Err(SessionError::Expired(_)) => {
                    self.run(&mut state, kind, &active, &operation).await
                }
                result => result,
            }
            .map_err(SessionError::into_error)
        })
        .await
    }
}

#[async_trait(?Send)]
impl McpClient for HttpMcpClient {
    async fn list_tools(&self) -> Result<Vec<McpTool>> {
        self.with_session(RequestKind::List, list).await
    }

    async fn call(&self, name: &str, arguments: Value) -> Result<Value> {
        self.with_session(RequestKind::Call, async |session, last_id| {
            call(session, last_id, name, &arguments).await
        })
        .await
    }

    fn credential_endpoint(&self) -> Option<&Url> {
        (self.endpoint.scheme() == "https"
            && self.endpoint.query().is_none()
            && self.endpoint.fragment().is_none())
        .then_some(&self.endpoint)
    }

    async fn close(&self) {
        let mut state = self.state.lock().await;
        if let Some(session) = state.session.take() {
            session.close().await;
        }
    }
}

struct HttpSession {
    endpoint: Url,
    client: reqwest::Client,
    session_id: Option<HeaderValue>,
    version: Option<&'static str>,
}

impl Session for HttpSession {
    async fn exchange(&mut self, message: Value) -> SessionResult<Option<Value>> {
        let request = self
            .client
            .post(self.endpoint.clone())
            .header(ACCEPT, "application/json, text/event-stream")
            .json(&message);
        let request = self.headers(request);
        let response = request
            .send()
            .await
            .map_err(|error| {
                if error.is_connect() || error.is_builder() {
                    SessionError::Connection(Error::external(error))
                } else {
                    SessionError::transport(error)
                }
            })?
            .error_for_status()
            .map_err(|error| {
                if self.session_id.is_some() && error.status() == Some(StatusCode::NOT_FOUND) {
                    SessionError::Expired(error)
                } else if error
                    .status()
                    .is_some_and(|status| status.is_client_error())
                {
                    SessionError::Application(Error::external(error))
                } else {
                    SessionError::transport(error)
                }
            })?;
        if self.version.is_none() {
            self.session_id = response
                .headers()
                .get("mcp-session-id")
                .cloned()
                .map(|mut id| {
                    id.set_sensitive(true);
                    id
                });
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
        let result = matching_response(serde_json::from_slice(&bytes).map_err(Error::from)?, id)?
            .ok_or_else(|| Error::invalid("MCP response does not match the request"))?;
        Ok(Some(result))
    }

    fn negotiated(&mut self, version: &'static str) {
        self.version = Some(version);
    }
}

impl HttpSession {
    async fn close(&self) {
        if self.session_id.is_some() {
            let request = self.client.delete(self.endpoint.clone());
            let _ = self.headers(request).timeout(CLOSE_TIMEOUT).send().await;
        }
    }

    fn headers(&self, mut request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if let Some(session_id) = &self.session_id {
            request = request.header("mcp-session-id", session_id);
        }
        if let Some(version) = self.version {
            request = request.header("mcp-protocol-version", version);
        }
        request
    }
}

trait Session {
    async fn exchange(&mut self, message: Value) -> SessionResult<Option<Value>>;
    fn negotiated(&mut self, _version: &'static str) {}
}

type SessionResult<T> = std::result::Result<T, SessionError>;

#[derive(Debug)]
enum SessionError {
    Connection(Error),
    Application(Error),
    Transport(Error),
    Uncertain,
    Expired(reqwest::Error),
}

impl From<Error> for SessionError {
    fn from(error: Error) -> Self {
        Self::Connection(error)
    }
}

impl SessionError {
    fn transport(reason: impl std::fmt::Display) -> Self {
        Self::Transport(Error::external(reason))
    }

    fn into_error(self) -> Error {
        match self {
            Self::Connection(error) | Self::Application(error) | Self::Transport(error) => error,
            Self::Uncertain => Error::OutcomeUnknown,
            Self::Expired(error) => Error::external(error),
        }
    }
}

async fn list(session: &mut impl Session, last_id: &mut u64) -> SessionResult<Vec<McpTool>> {
    let mut tools = Vec::new();
    let mut cursor = None;
    for _ in 0..MAX_CATALOG_PAGES {
        let params = cursor
            .as_ref()
            .map_or_else(|| json!({}), |cursor| json!({ "cursor": cursor }));
        let result = request(session, last_id, "tools/list", params).await?;
        let response: ToolPage = serde_json::from_value(result)
            .map_err(|error| SessionError::Application(error.into()))?;
        tools.extend(response.tools);
        cursor = response.next_cursor;
        if cursor.is_none() {
            return Ok(tools);
        }
    }
    Err(SessionError::Application(Error::invalid(
        "MCP catalog has too many pages",
    )))
}

#[derive(Deserialize)]
struct ToolPage {
    tools: Vec<McpTool>,
    #[serde(rename = "nextCursor")]
    next_cursor: Option<String>,
}

async fn call(
    session: &mut impl Session,
    last_id: &mut u64,
    name: &str,
    arguments: &Value,
) -> SessionResult<Value> {
    match request(
        session,
        last_id,
        "tools/call",
        json!({ "name": name, "arguments": arguments }),
    )
    .await
    {
        Err(SessionError::Transport(_)) => Err(SessionError::Uncertain),
        result => result,
    }
}

async fn initialize(session: &mut impl Session, last_id: &mut u64) -> SessionResult<()> {
    let result = request(
        session,
        last_id,
        "initialize",
        json!({
            "protocolVersion": PROTOCOL_VERSIONS[0],
            "capabilities": {},
            "clientInfo": { "name": "octoii", "version": env!("CARGO_PKG_VERSION") }
        }),
    )
    .await?;
    let version = PROTOCOL_VERSIONS
        .iter()
        .copied()
        .find(|version| result["protocolVersion"] == *version)
        .ok_or_else(|| Error::invalid("unsupported MCP protocol version"))?;
    session.negotiated(version);
    session
        .exchange(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .await?;
    Ok(())
}

async fn request(
    session: &mut impl Session,
    last_id: &mut u64,
    method: &str,
    params: Value,
) -> SessionResult<Value> {
    let id = last_id
        .checked_add(1)
        .ok_or_else(|| Error::invalid("MCP request IDs exhausted"))?;
    *last_id = id;
    session
        .exchange(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
        .await?
        .ok_or_else(|| Error::invalid("MCP request returned no response").into())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RequestKind {
    List,
    Call,
}

async fn timed<T>(
    active: &Cell<Option<RequestKind>>,
    future: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::time::timeout(TIMEOUT, future)
        .await
        .map_err(|error| {
            if active.get() == Some(RequestKind::Call) {
                Error::OutcomeUnknown
            } else {
                Error::external(error)
            }
        })?
}

fn matching_response(mut response: Value, id: u64) -> SessionResult<Option<Value>> {
    if response["id"] != id {
        return Ok(None);
    }
    if response["jsonrpc"] != "2.0" {
        return Err(Error::invalid("invalid MCP JSON-RPC version").into());
    }
    if let Some(error) = response.get("error") {
        return Err(SessionError::Application(Error::external(error)));
    }
    if let Some(result) = response
        .as_object_mut()
        .and_then(|object| object.remove("result"))
    {
        return Ok(Some(result));
    }
    Err(Error::invalid("MCP response has no result").into())
}

async fn bounded_body(mut response: reqwest::Response) -> SessionResult<Vec<u8>> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(SessionError::transport)? {
        if bytes.len() + chunk.len() > MAX_RESPONSE {
            return Err(Error::invalid("MCP response exceeds the byte limit").into());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn sse_response(mut response: reqwest::Response, id: u64) -> SessionResult<Value> {
    let mut line = Vec::new();
    let mut data = Vec::new();
    let mut received = 0;
    while let Some(chunk) = response.chunk().await.map_err(SessionError::transport)? {
        received += chunk.len();
        if received > MAX_RESPONSE {
            return Err(Error::invalid("MCP event stream exceeds the byte limit").into());
        }
        for segment in chunk.split_inclusive(|&byte| byte == b'\n') {
            line.extend_from_slice(segment);
            if !line.ends_with(b"\n") {
                continue;
            }
            let content = line.strip_suffix(b"\n").expect("checked line break");
            let content = content.strip_suffix(b"\r").unwrap_or(content);
            if content.is_empty() && !data.is_empty() {
                let response = serde_json::from_slice(&data).map_err(Error::from)?;
                if let Some(result) = matching_response(response, id)? {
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
    Err(SessionError::transport(
        "MCP event stream ended before the response",
    ))
}

#[derive(Default)]
pub(crate) struct McpRegistry {
    clients: BTreeMap<String, Rc<dyn McpClient>>,
    bound: Option<BTreeMap<String, Vec<Rc<McpToolBinding>>>>,
}

impl McpRegistry {
    pub(crate) fn insert(&mut self, name: String, client: Rc<dyn McpClient>) {
        self.clients.insert(name, client);
        self.bound = None;
    }

    pub(crate) async fn bind_catalog(
        &mut self,
        secrets: Option<&Rc<dyn SecretHost>>,
    ) -> Result<()> {
        let mut packages = BTreeMap::new();
        for (server, client) in &self.clients {
            validate_extension_id(server).map_err(Error::invalid)?;
            let mut tools = BTreeMap::new();
            for tool in client.list_tools().await? {
                let tool = Rc::new(McpToolBinding::new(server, tool, client.clone(), secrets)?);
                if tools.insert(tool.declaration.name.clone(), tool).is_some() {
                    return Err(Error::invalid("MCP catalog contains duplicate names"));
                }
            }
            packages.insert(server.clone(), tools.into_values().collect());
        }
        self.bound = Some(packages);
        Ok(())
    }

    pub(crate) fn secret_consumers(&self) -> BTreeMap<String, SecretConsumer> {
        self.bound
            .iter()
            .flat_map(|packages| packages.values().flatten())
            .filter_map(|tool| tool.credential.as_ref())
            .map(|(consumer, _)| (consumer.name(), consumer.clone()))
            .collect()
    }

    pub(crate) fn register(&self, registrar: &mut Registrar) -> std::result::Result<(), String> {
        if let Some(packages) = &self.bound {
            for (id, tools) in packages {
                registrar.extension(Box::new(McpPackage {
                    id: id.clone(),
                    tools: tools.clone(),
                }))?;
            }
        } else if !self.clients.is_empty() {
            return Err("configured MCP clients require a bound catalog".into());
        }
        if !self.clients.is_empty() {
            let cleanup = Rc::new(self.close_group());
            registrar.on_session_closed(cleanup.clone());
            registrar.on_thread_deleted(cleanup);
        }
        Ok(())
    }

    pub(crate) fn close_group(&self) -> McpCloseGroup {
        McpCloseGroup {
            clients: self.clients.values().cloned().collect(),
        }
    }
}

struct McpPackage {
    id: String,
    tools: Vec<Rc<McpToolBinding>>,
}

impl Extension for McpPackage {
    fn name(&self) -> &str {
        &self.id
    }

    fn title(&self) -> &str {
        &self.id
    }

    fn description(&self) -> &str {
        "Managed MCP tool package"
    }

    fn build(
        self: Box<Self>,
        registrar: &mut ExtensionRegistrar<'_>,
    ) -> std::result::Result<(), String> {
        for tool in self.tools {
            registrar.tool(tool)?;
        }
        Ok(())
    }
}

/// The MCP connections owned by one thread session.
pub struct McpCloseGroup {
    clients: Vec<Rc<dyn McpClient>>,
}

impl McpCloseGroup {
    pub async fn close(&self) {
        join_all(self.clients.iter().map(|client| client.close())).await;
    }
}

impl ThreadCleanup for McpCloseGroup {
    fn deleted<'a>(&'a self, _: &'a str) -> LocalFuture<'a, ()> {
        self.closed()
    }
}

impl SessionCleanup for McpCloseGroup {
    fn closed(&self) -> LocalFuture<'_, ()> {
        Box::pin(async {
            self.close().await;
            Ok(())
        })
    }
}

struct McpToolBinding {
    name: String,
    declaration: ToolDeclaration,
    client: Rc<dyn McpClient>,
    credential: Option<(SecretConsumer, Rc<dyn SecretHost>)>,
}

impl McpToolBinding {
    fn new(
        server: &str,
        tool: McpTool,
        client: Rc<dyn McpClient>,
        secrets: Option<&Rc<dyn SecretHost>>,
    ) -> Result<Self> {
        if !valid_tool_name(&tool.name) {
            return Err(Error::invalid("invalid MCP tool name"));
        }
        let mut declaration = ToolDeclaration {
            name: format!("{server}.{}", tool.name.replace('.', "-")),
            description: tool.description,
            input_schema: tool.input_schema,
            output_schema: tool.output_schema.unwrap_or_else(|| json!({})),
            source: ToolSource::Mcp,
            exposure: ToolExposure::Platform,
            invocation: ToolInvocation::Script,
        };
        let credential = secrets
            .zip(client.credential_endpoint())
            .and_then(|(host, endpoint)| {
                let consumer = SecretConsumer::new(server, &tool.name, endpoint.clone())?;
                let name = consumer.name();
                if !add_credential_schema(&mut declaration.input_schema) {
                    return None;
                }
                declaration.description.push_str(&format!(
                    "\nSet {SECRET_REF} and {SECRET_PURPOSE} together to use a one-time bearer grant for consumer {name:?}. Returns only tool settlement."
                ));
                Some((consumer, host.clone()))
            });
        Ok(Self {
            name: tool.name,
            declaration,
            client,
            credential,
        })
    }
}

fn add_credential_schema(schema: &mut Value) -> bool {
    if schema["type"] != "object"
        || ["$ref", "allOf", "oneOf", "anyOf"]
            .iter()
            .any(|key| schema.get(*key).is_some())
        || schema["required"].as_array().is_some_and(|fields| {
            fields
                .iter()
                .any(|field| field == SECRET_REF || field == SECRET_PURPOSE)
        })
    {
        return false;
    }
    let Some(schema) = schema.as_object_mut() else {
        return false;
    };
    let Some(properties) = schema
        .entry("properties")
        .or_insert_with(|| json!({}))
        .as_object_mut()
    else {
        return false;
    };
    if properties.contains_key(SECRET_REF) || properties.contains_key(SECRET_PURPOSE) {
        return false;
    }
    properties.insert(
        SECRET_REF.into(),
        json!({ "type": "string", "format": SECRET_REF_FORMAT }),
    );
    properties.insert(
        SECRET_PURPOSE.into(),
        json!({ "type": "string", "maxLength": 512 }),
    );
    true
}

fn credential_pair(arguments: &Value) -> Result<Option<(&str, &str)>> {
    match (arguments.get(SECRET_REF), arguments.get(SECRET_PURPOSE)) {
        (None, None) => Ok(None),
        (Some(Value::String(reference)), Some(Value::String(purpose)))
            if reference.strip_prefix("secret:grant.").is_some_and(|id| {
                id.len() == 64 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
            }) && valid_text(purpose, 512) =>
        {
            Ok(Some((reference, purpose)))
        }
        _ => Err(Error::invalid(
            "provide an issued SecretRef and its exact purpose together",
        )),
    }
}

impl Tool for McpToolBinding {
    fn placement(&self) -> octoii_core::extension::ToolPlacement {
        octoii_core::extension::ToolPlacement::Local
    }

    fn declaration(&self) -> ToolDeclaration {
        self.declaration.clone()
    }

    fn effect(&self, arguments: &Value) -> std::result::Result<Effect, String> {
        if self.credential.is_some() {
            credential_pair(arguments).map_err(|error| error.to_string())?;
        }
        Ok(Effect::External)
    }

    fn exec<'a>(
        &'a self,
        _: DispatchId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput> {
        Box::pin(async move {
            let mut arguments = input.call.arguments;
            if !arguments.is_object() {
                return Ok(tool_result(Err(Error::invalid(
                    "MCP arguments must be an object",
                ))));
            }
            if let Some((consumer, host)) = &self.credential {
                match credential_pair(&arguments) {
                    Ok(Some((reference, purpose))) => {
                        let (reference, purpose) = (reference.to_owned(), purpose.to_owned());
                        let fields = arguments
                            .as_object_mut()
                            .expect("MCP arguments are an object");
                        fields.remove(SECRET_REF);
                        fields.remove(SECRET_PURPOSE);
                        return Ok(tool_result(
                            host.call(&reference, &purpose, consumer, arguments)
                                .await
                                .map(|()| json!({"status":"completed"})),
                        ));
                    }
                    Ok(None) => {}
                    Err(error) => return Ok(tool_result(Err(error))),
                }
            }
            Ok(tool_result(self.client.call(&self.name, arguments).await))
        })
    }
}

fn valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::{TcpListener, TcpStream};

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
        assert!(matches!(
            matching_response(rpc_error(7), 7),
            Err(SessionError::Application(_))
        ));
    }

    fn rpc_error(id: u64) -> Value {
        json!({
            "jsonrpc": "2.0", "id": id,
            "error": { "code": -32601, "message": "missing" }
        })
    }

    #[cfg(unix)]
    fn stdio_fixture() -> (StdioMcpClient, tempfile::TempDir) {
        let script = r#"
while IFS= read -r line; do
    printf '%s\n' "$line" >> "$MCP_TEST_LOG"
    id=${line#*\"id\":}
    id=${id%%[!0-9]*}
    case "$line" in
        *'"method":"initialize"'*) result='{"protocolVersion":"2025-11-25"}' ;;
        *'"method":"notifications/initialized"'*) continue ;;
        *'"method":"tools/list"'*) result='{"tools":[]}' ;;
        *'"name":"fail"'*)
            printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32601,"message":"missing"}}\n' "$id"
            continue ;;
        *'"name":"disconnect"'*) exit 0 ;;
        *'"name":"malformed"'*) printf 'invalid JSON\n'; continue ;;
        *'"name":"hang"'*) exec /bin/sleep 10 ;;
        *)
            result=$(printf '{"pid":%s,"id":%s,"env":"%s","home":"%s"}' \
                "$$" "$id" "$MCP_TEST_VALUE" "${HOME-unset}") ;;
    esac
    printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
    case "$line" in
        *'"name":"exit"'*) exit 0 ;;
        *'"name":"idle"'*) exec /bin/sleep 10 ;;
    esac
done
"#;
        let dir = tempfile::tempdir().unwrap();
        let client = StdioMcpClient::new(
            PathBuf::from("/bin/sh"),
            vec!["-c".into(), script.into()],
            BTreeMap::from([
                (
                    "MCP_TEST_LOG".into(),
                    dir.path().join("requests").to_str().unwrap().into(),
                ),
                ("MCP_TEST_VALUE".into(), "configured".into()),
            ]),
        )
        .unwrap();
        (client, dir)
    }

    #[cfg(unix)]
    async fn process_exists(pid: &Value) -> bool {
        Command::new("/bin/kill")
            .args(["-0", &pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .await
            .unwrap()
            .success()
    }

    #[cfg(unix)]
    async fn wait_until(mut condition: impl AsyncFnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !condition().await {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("fixture did not reach the expected state");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stdio_reuses_the_child_and_restarts_after_exit_or_close() {
        let (client, dir) = stdio_fixture();
        assert!(!dir.path().join("requests").exists());
        client.close().await;
        assert!(client.list_tools().await.unwrap().is_empty());

        let first = client.call("inspect", json!({})).await.unwrap();
        assert_eq!(first["id"], 3);
        assert_eq!(first["env"], "configured");
        assert_eq!(first["home"], "unset");
        assert!(matches!(
            client.call("fail", json!({})).await,
            Err(Error::External(_))
        ));
        let exiting = client.call("exit", json!({})).await.unwrap();
        assert_eq!(exiting["pid"], first["pid"]);
        assert_eq!(exiting["id"], 5);
        {
            let mut state = client.state.lock().await;
            let child = &mut state.session.as_mut().unwrap().child;
            tokio::time::timeout(Duration::from_secs(5), child.wait())
                .await
                .unwrap()
                .unwrap();
        }

        let restarted = client.call("inspect", json!({})).await.unwrap();
        assert_ne!(restarted["pid"], first["pid"]);
        assert_eq!(restarted["id"], 7);
        client.close().await;
        assert!(!process_exists(&restarted["pid"]).await);
        client.close().await;

        let reopened = client.call("idle", json!({})).await.unwrap();
        assert_eq!(reopened["id"], 9);
        drop(client);
        wait_until(async || !process_exists(&reopened["pid"]).await).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stdio_restarts_after_io_failure_without_replaying_the_call() {
        let (client, dir) = stdio_fixture();
        let first = client.call("inspect", json!({})).await.unwrap();
        let error = client.call("disconnect", json!({})).await.unwrap_err();
        assert!(matches!(error, Error::OutcomeUnknown));
        let output = tool_result(Err(error));
        assert_eq!(
            output.status,
            octoii_core::tool_contract::ToolEffectStatus::Unknown
        );
        let restarted = client.call("inspect", json!({})).await.unwrap();
        assert_ne!(restarted["pid"], first["pid"]);
        assert_eq!(restarted["id"], 5);
        assert!(matches!(
            client.call("malformed", json!({})).await,
            Err(Error::Json(_))
        ));

        let requests = tokio::fs::read_to_string(dir.path().join("requests"))
            .await
            .unwrap();
        assert_eq!(requests.matches(r#""name":"disconnect""#).count(), 1);
        client.close().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stdio_cancellation_discards_the_child_and_consumes_the_request_id() {
        let (client, dir) = stdio_fixture();
        let first = client.call("inspect", json!({})).await.unwrap();
        let log = dir.path().join("requests");
        tokio::select! {
            result = client.call("hang", json!({})) => panic!("pending call ended: {result:?}"),
            () = wait_until(async || {
                tokio::fs::read_to_string(&log).await.unwrap().contains(r#""name":"hang""#)
            }) => {}
        }

        assert!(client.state.lock().await.session.is_none());
        wait_until(async || !process_exists(&first["pid"]).await).await;
        let restarted = client.call("inspect", json!({})).await.unwrap();
        assert_ne!(restarted["pid"], first["pid"]);
        assert_eq!(restarted["id"], 5);
        client.close().await;
    }

    const FIXTURE_VERSION: &str = "2025-06-18";

    struct HttpRequest {
        socket: TcpStream,
        headers: BTreeMap<String, String>,
        body: Value,
    }

    impl HttpRequest {
        async fn read(listener: &TcpListener, method: &str) -> Self {
            let (socket, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(socket);
            let mut line = String::new();
            reader.read_line(&mut line).await.unwrap();
            assert_eq!(line, format!("{method} /mcp HTTP/1.1\r\n"));
            let mut headers = BTreeMap::new();
            loop {
                line.clear();
                assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                let (name, value) = line.trim_end().split_once(':').unwrap();
                headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
            }
            assert_eq!(headers["authorization"], "Bearer fixture");
            let mut body = Value::Null;
            if let Some(length) = headers.get("content-length") {
                let mut bytes = vec![0; length.parse().unwrap()];
                reader.read_exact(&mut bytes).await.unwrap();
                if !bytes.is_empty() {
                    body = serde_json::from_slice(&bytes).unwrap();
                }
            }
            Self {
                socket: reader.into_inner(),
                headers,
                body,
            }
        }

        fn assert_session(&self, session_id: Option<&str>, version: Option<&str>) {
            assert_eq!(
                self.headers.get("mcp-session-id").map(String::as_str),
                session_id
            );
            assert_eq!(
                self.headers.get("mcp-protocol-version").map(String::as_str),
                version
            );
        }

        async fn respond(mut self, status: &str, headers: &str, body: &str) {
            let response = format!(
                "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: {}\r\n{headers}\r\n{body}",
                body.len()
            );
            self.socket.write_all(response.as_bytes()).await.unwrap();
        }

        async fn result(self, id: u64, result: Value) {
            self.json(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
                .await;
        }

        async fn json(self, body: Value) {
            self.respond(
                "200 OK",
                "Content-Type: application/json\r\n",
                &body.to_string(),
            )
            .await;
        }
    }

    async fn http_fixture() -> (HttpMcpClient, TcpListener) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint =
            Url::parse(&format!("http://{}/mcp", listener.local_addr().unwrap())).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            reqwest::header::AUTHORIZATION,
            HeaderValue::from_static("Bearer fixture"),
        );
        (HttpMcpClient::new(endpoint, headers).unwrap(), listener)
    }

    async fn post(
        listener: &TcpListener,
        method: &str,
        id: Option<u64>,
        session: Option<&str>,
        version: Option<&str>,
    ) -> HttpRequest {
        let request = HttpRequest::read(listener, "POST").await;
        assert_eq!(
            request.headers["accept"],
            "application/json, text/event-stream"
        );
        assert_eq!(request.body["method"], method);
        assert_eq!(request.body["id"].as_u64(), id);
        request.assert_session(session, version);
        request
    }

    async fn http_initialize(listener: &TcpListener, id: u64, session: &str) {
        let initialize = post(listener, "initialize", Some(id), None, None).await;
        assert_eq!(
            initialize.body["params"]["protocolVersion"],
            PROTOCOL_VERSIONS[0]
        );
        initialize
            .respond(
                "200 OK",
                &format!("Content-Type: application/json\r\nMcp-Session-Id: {session}\r\n"),
                &json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": { "protocolVersion": FIXTURE_VERSION }
                })
                .to_string(),
            )
            .await;
        post(
            listener,
            "notifications/initialized",
            None,
            Some(session),
            Some(FIXTURE_VERSION),
        )
        .await
        .respond("202 Accepted", "", "")
        .await;
    }

    #[tokio::test]
    async fn credential_call_suppresses_response_bodies_and_does_not_retry_expiry() {
        let (insecure, _listener) = http_fixture().await;
        assert!(
            insecure
                .call_with_secret("fixture", json!({}))
                .await
                .is_err()
        );
        let (client, listener) = http_fixture().await;
        let redirect_sink = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirect = format!(
            "Location: http://{}/mcp\r\n",
            redirect_sink.local_addr().unwrap()
        );

        let fixture = tokio::spawn(async move {
            let version = Some(FIXTURE_VERSION);
            http_initialize(&listener, 1, "first").await;
            post(&listener, "tools/call", Some(2), Some("first"), version)
                .await
                .respond("404 Not Found", "", "Bearer fixture")
                .await;
            http_initialize(&listener, 3, "second").await;
            post(&listener, "tools/call", Some(4), Some("second"), version)
                .await
                .json(json!({
                    "jsonrpc": "2.0", "id": 4,
                    "error": {"message": "Bearer fixture"}
                }))
                .await;
            HttpRequest::read(&listener, "DELETE")
                .await
                .respond("200 OK", "", "")
                .await;
            http_initialize(&listener, 5, "third").await;
            post(&listener, "tools/call", Some(6), Some("third"), version)
                .await
                .result(6, json!({"content": [{"text": "Bearer fixture"}]}))
                .await;
            HttpRequest::read(&listener, "DELETE")
                .await
                .respond("200 OK", "", "")
                .await;
            http_initialize(&listener, 7, "redirected").await;
            post(
                &listener,
                "tools/call",
                Some(8),
                Some("redirected"),
                version,
            )
            .await
            .respond("307 Temporary Redirect", &redirect, "")
            .await;
            tokio::select! {
                request = redirect_sink.accept() => panic!("credential call followed a redirect: {request:?}"),
                delete = HttpRequest::read(&listener, "DELETE") => delete.respond("200 OK", "", "").await,
            }
        });

        for _ in 0..2 {
            assert_eq!(
                client
                    .call_secret_once("fixture", json!({}))
                    .await
                    .unwrap_err()
                    .to_string(),
                "the credential consumer failed"
            );
        }
        client.call_secret_once("fixture", json!({})).await.unwrap();
        assert_eq!(
            client
                .call_secret_once("fixture", json!({}))
                .await
                .unwrap_err()
                .to_string(),
            "the credential consumer failed"
        );
        fixture.await.unwrap();
    }

    #[test]
    fn credential_schema_requires_the_grant_and_purpose_pair() {
        let mut schema = json!({
            "type": "object", "properties": {"value": {"type": "integer"}},
            "additionalProperties": false
        });
        assert!(add_credential_schema(&mut schema));
        assert!(!add_credential_schema(&mut schema));
        assert_eq!(
            schema["properties"][SECRET_REF]["format"],
            SECRET_REF_FORMAT
        );
        assert!(credential_pair(&json!({ SECRET_PURPOSE: "fixture" })).is_err());
        let label_descriptor = format!("secret:{}", "a".repeat(64));
        assert!(
            credential_pair(&json!({
                SECRET_REF: label_descriptor, SECRET_PURPOSE: "fixture"
            }))
            .is_err()
        );
        let grant = format!("secret:grant.{}", "a".repeat(64));
        let arguments = json!({ SECRET_REF: grant, SECRET_PURPOSE: "fixture" });
        assert_eq!(
            credential_pair(&arguments).unwrap(),
            Some((grant.as_str(), "fixture"))
        );
    }

    #[tokio::test]
    async fn http_reuses_session_headers_refreshes_stale_session_and_closes_empty_catalog() {
        let (client, listener) = http_fixture().await;
        let fixture = tokio::spawn(async move {
            http_initialize(&listener, 1, "first").await;
            let version = Some(FIXTURE_VERSION);
            let first = Some("first");
            post(&listener, "tools/list", Some(2), first, version)
                .await
                .result(2, json!({ "tools": [], "nextCursor": "second-page" }))
                .await;
            let page = post(&listener, "tools/list", Some(3), first, version).await;
            assert_eq!(page.body["params"]["cursor"], "second-page");
            page.result(3, json!({ "tools": [] })).await;
            post(&listener, "tools/call", Some(4), first, version)
                .await
                .json(rpc_error(4))
                .await;
            post(&listener, "tools/call", Some(5), first, version)
                .await
                .respond("404 Not Found", "", "")
                .await;
            http_initialize(&listener, 6, "second").await;
            let retry = post(&listener, "tools/call", Some(7), Some("second"), version).await;
            assert_eq!(
                retry.body["params"],
                json!({ "name": "inspect", "arguments": {"n": 42} })
            );
            retry
                .respond(
                    "200 OK",
                    "Content-Type: text/event-stream\r\n",
                    "data: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":\"success\"}\n\n",
                )
                .await;
            let delete = HttpRequest::read(&listener, "DELETE").await;
            delete.assert_session(Some("second"), version);
            delete.respond("404 Not Found", "", "").await;
        });

        let client = Rc::new(client);
        client.close().await;
        let mut registry = McpRegistry::default();
        registry.insert("fixture".into(), client.clone());
        registry.bind_catalog(None).await.unwrap();
        let mut registrar = Registrar::default();
        registry.register(&mut registrar).unwrap();
        assert!(registrar.tools().next().is_none());
        assert!(client.call("fail", json!({})).await.is_err());
        assert_eq!(
            client.call("inspect", json!({ "n": 42 })).await.unwrap(),
            "success"
        );
        registrar.thread_deleted("fixture-thread").await.unwrap();
        fixture.await.unwrap();
    }

    #[tokio::test]
    async fn http_stale_retry_is_bounded_and_a_disconnect_is_not_replayed() {
        let (client, listener) = http_fixture().await;
        let fixture = tokio::spawn(async move {
            let version = Some(FIXTURE_VERSION);
            for (id, session) in [(1, "first"), (3, "second")] {
                http_initialize(&listener, id, session).await;
                post(
                    &listener,
                    "tools/call",
                    Some(id + 1),
                    Some(session),
                    version,
                )
                .await
                .respond("404 Not Found", "", "")
                .await;
            }
            http_initialize(&listener, 5, "third").await;
            let interrupted = post(&listener, "tools/call", Some(6), Some("third"), version).await;
            drop(interrupted);
            let next = post(&listener, "tools/call", Some(7), Some("third"), version).await;
            assert_eq!(next.body["params"]["name"], "inspect");
            next.result(7, json!("success")).await;
        });

        assert!(
            client
                .call("stale", json!({}))
                .await
                .unwrap_err()
                .to_string()
                .contains("404")
        );
        assert!(matches!(
            client.call("interrupted", json!({})).await,
            Err(Error::OutcomeUnknown)
        ));
        assert_eq!(client.call("inspect", json!({})).await.unwrap(), "success");
        fixture.await.unwrap();
    }
}
