//! Exact, bounded MCP exchanges. Registry admission and tool authorization live upstream.

mod control;
mod http;
mod managed;
mod secrets;
mod sessions;
mod stdio;

use std::{collections::BTreeSet, io, sync::Arc, time::Duration};

use octoii_core::{
    CallerPrincipal, ProcInstance, WorkspaceId, WorkspaceRegistration, secrets::Redacted,
};
use octoii_protocol::{
    config::{McpServer, SecretRef, WorkspaceAccess},
    rpc::{SidecarOperation, SidecarPayload, SidecarTarget},
    tools::McpServerId,
};
use octoii_runtime::{HostClock, LocalProfile, https::HttpsClient};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    time::{Instant, timeout_at},
};
use zeroize::{Zeroize, Zeroizing};

use self::secrets::{CredentialVault, LoadedSecrets};

pub(crate) use control::ControlEvents;
pub(crate) use managed::{Scope as ManagedScope, declaration as managed_declaration};

const TIMEOUT: Duration = Duration::from_secs(30);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_REQUEST_BYTES: usize = 64 * 1024;
const MAX_FRAME_BYTES: usize = 128 * 1024;
const MAX_RESPONSE_BYTES: usize = 512 * 1024;
const MAX_TOOLS: usize = 128;
const MAX_LIST_PAGES: usize = 8;
const MAX_NOTIFICATIONS: usize = 32;
const MAX_IN_FLIGHT: usize = sessions::MAX_SESSIONS + 4;
const PROTOCOL: &str = "2025-11-25";
const SUPPORTED_PROTOCOLS: &[&str] = &[PROTOCOL, "2025-06-18", "2025-03-26"];
type Result<T> = std::result::Result<T, McpError>;
type Admission = Arc<OwnedSemaphorePermit>;

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub(crate) enum McpError {
    #[error("MCP service is busy")]
    Busy,
    #[error("MCP session configuration or credentials changed")]
    Invalidated,
    #[error("MCP server is disabled")]
    Disabled,
    #[error("invalid MCP server configuration")]
    InvalidServer,
    #[error("MCP workspace is unavailable")]
    Workspace,
    #[error("MCP credential reference is not declared by this server")]
    UndeclaredSecret,
    #[error("MCP credential is unavailable")]
    Secret,
    #[error("MCP credential slot contains a different value")]
    SecretConflict,
    #[error("MCP credential or injection field is invalid")]
    InvalidSecret,
    #[error("MCP server exposed credential material")]
    ReflectedSecret,
    #[error("MCP server could not be started in its sandbox")]
    Sandbox,
    #[error("MCP transport failed")]
    Transport,
    #[error("MCP operation timed out")]
    Timeout,
    #[error("MCP message or catalog exceeds its limit")]
    Limit,
    #[error("MCP server sent an invalid protocol response")]
    Protocol,
    #[error("MCP server does not support a mutually supported tool protocol")]
    Unsupported,
    #[error("MCP server rejected the request")]
    Rejected,
    #[error("invalid MCP tool name or arguments")]
    InvalidTool,
    #[error("managed MCP control requires a human caller")]
    UnauthorizedControl,
}

#[derive(Clone, Copy)]
pub(crate) struct McpTarget<'a> {
    pub id: &'a McpServerId,
    pub spec: &'a McpServer,
    pub origin: Option<WorkspaceId>,
    pub workspace: Option<&'a WorkspaceRegistration>,
    pub managed: Option<ManagedScope>,
}

/// Effective configuration and exact caller capability scope of a connection.
#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct McpContext {
    pub configuration: [u8; 32],
    pub caller: [u8; 32],
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct McpTool {
    pub name: String,
    pub title: Option<String>,
    pub description: Option<String>,
    pub input_schema: Value,
    pub output_schema: Option<Value>,
}

#[derive(Clone)]
pub(crate) struct McpTransport {
    clock: HostClock,
    vault: CredentialVault,
    capacity: Arc<Semaphore>,
    sessions: sessions::Registry,
    #[cfg(test)]
    https: Option<HttpsClient>,
}

impl McpTransport {
    pub(crate) fn new(profile: &LocalProfile) -> Self {
        let clock = profile.clock();
        Self {
            clock: clock.clone(),
            vault: CredentialVault::new(
                profile.directory().to_owned(),
                profile.credential_store(),
                clock.clone(),
            ),
            capacity: Arc::new(Semaphore::new(MAX_IN_FLIGHT)),
            sessions: sessions::Registry::new(clock),
            #[cfg(test)]
            https: None,
        }
    }

    fn admit(&self) -> Result<Admission> {
        self.capacity
            .clone()
            .try_acquire_owned()
            .map(Arc::new)
            .map_err(|_| McpError::Busy)
    }

    pub(crate) async fn put_secret(
        &self,
        target: McpTarget<'_>,
        reference: &SecretRef,
        value: Redacted<Vec<u8>>,
    ) -> Result<()> {
        self.vault
            .put(target, reference, value, self.admit()?)
            .await
    }

    pub(crate) async fn remove_secret(
        &self,
        target: McpTarget<'_>,
        reference: &SecretRef,
    ) -> Result<()> {
        let server = sessions::declaration(target)?;
        let sessions = self.sessions.clone();
        self.vault
            .remove(target, reference, self.admit()?, move || {
                sessions.invalidate(|key| key.server == server);
            })
            .await
    }

    pub(crate) fn invalidate(&self, workspace: Option<WorkspaceId>) {
        self.sessions
            .invalidate(|key| workspace.is_none() || key.workspace() == workspace);
    }

    pub(crate) async fn shutdown(&self) {
        self.invalidate(None);
        // Child owners keep admission until the process is reaped and scratch is removed.
        let _drained = self.capacity.acquire_many(MAX_IN_FLIGHT as u32).await;
    }

    pub(crate) fn invalidate_stale(&self, workspace: Option<WorkspaceId>, current: [u8; 32]) {
        self.sessions
            .invalidate(|key| key.workspace() == workspace && key.configuration() != current);
    }

    pub(crate) async fn control(
        &self,
        caller: &CallerPrincipal,
        target: SidecarTarget,
        configuration: [u8; 32],
        operation: SidecarOperation,
        params: &str,
    ) -> Result<(SidecarPayload, Option<ControlEvents>)> {
        if !caller.is_human() {
            return Err(McpError::UnauthorizedControl);
        }
        let seat = self.sessions.managed(target, configuration)?;
        let control = seat.control().ok_or(McpError::Transport)?;
        control
            .human_request(seat.cancel.subscribe(), operation, params)
            .await
    }

    pub(crate) async fn close_proc_tabs(&self, instance: ProcInstance) {
        for (scope, seat) in self.sessions.take_managed(SidecarTarget::Proc(instance)) {
            if let Some(control) = seat.control()
                && let Err(error) = control.close_session_tabs(&scope.owner()).await
            {
                tracing::debug!(%error, "managed MCP tab cleanup fell back to process shutdown");
            }
            seat.cancel.send_replace(true);
        }
    }

    pub(crate) async fn list(
        &self,
        target: McpTarget<'_>,
        context: McpContext,
    ) -> Result<Vec<McpTool>> {
        self.run(target, context, async |session| session.list().await)
            .await
    }

    pub(crate) async fn call(
        &self,
        target: McpTarget<'_>,
        context: McpContext,
        tool: &str,
        arguments: Value,
    ) -> Result<Value> {
        if !valid_tool_name(tool) || !arguments.is_object() {
            return Err(McpError::InvalidTool);
        }
        // Reject oversized arguments before initializing an external endpoint.
        bounded_json(&arguments)?;
        self.run(target, context, async move |session| {
            session.call(tool, arguments).await
        })
        .await
    }

    async fn run<T>(
        &self,
        target: McpTarget<'_>,
        context: McpContext,
        operation: impl AsyncFnOnce(&mut Session) -> Result<T>,
    ) -> Result<T> {
        let deadline = self.clock.monotonic_now() + TIMEOUT;
        let reserved = self
            .sessions
            .reserve(sessions::Key::new(target, context)?)?;
        let seat = &reserved.seat;
        let mut cancel = seat.cancel.subscribe();
        let exchange = async {
            let mut stored = seat.session.lock().await;
            let mut session = match stored.take() {
                Some(mut session) => {
                    session.begin(deadline);
                    session
                }
                None => self.open(target, deadline).await?,
            };
            if let Io::Stdio(stdio) = &session.io {
                seat.set_control(stdio.control());
            }
            // A dropped or timed-out exchange owns the session and terminates it.
            // Only a fully matched result is handed back to the waiting connection.
            let result = operation(&mut session).await;
            if matches!(result, Ok(_) | Err(McpError::Rejected)) {
                *stored = Some(session);
            }
            result
        };
        tokio::select! {
            biased;
            _ = cancel.wait_for(|value| *value) => Err(McpError::Invalidated),
            result = timeout_at(deadline, exchange) => result.map_err(|_| McpError::Timeout)?,
        }
    }

    async fn open(&self, target: McpTarget<'_>, deadline: Instant) -> Result<Session> {
        let admission = self.admit()?;
        target
            .spec
            .validate()
            .map_err(|_| McpError::InvalidServer)?;
        if !target.spec.enabled() {
            return Err(McpError::Disabled);
        }
        if let McpServer::Stdio { sandbox, .. } = target.spec
            && sandbox.workspace_access != WorkspaceAccess::None
            && target
                .workspace
                .is_some_and(|workspace| self.vault.overlaps_profile(&workspace.root))
        {
            return Err(McpError::Workspace);
        }
        let endpoint = http::Endpoint::for_target(target.spec)?;
        let secrets = self.vault.load(target, admission.clone(), deadline).await?;
        let io = match target.spec {
            McpServer::Stdio { .. } => Io::Stdio(
                stdio::Stdio::open(target, &secrets, admission, self.clock.clone(), deadline)
                    .await?,
            ),
            McpServer::StreamableHttp { .. } => {
                let endpoint = endpoint.ok_or(McpError::InvalidServer)?;
                let https = if endpoint.tls() {
                    Some(self.https_client()?)
                } else {
                    None
                };
                Io::Http(http::Http::new(
                    endpoint,
                    https,
                    &secrets,
                    admission,
                    self.clock.clone(),
                )?)
            }
        };
        let mut session = Session {
            io,
            secrets,
            deadline,
            next_id: 1,
        };
        timeout_at(deadline, session.initialize())
            .await
            .map_err(|_| McpError::Timeout)??;
        Ok(session)
    }

    fn https_client(&self) -> Result<HttpsClient> {
        #[cfg(test)]
        if let Some(client) = &self.https {
            return Ok(client.clone());
        }
        HttpsClient::mozilla().map_err(|_| McpError::Transport)
    }
}

enum Io {
    Stdio(stdio::Stdio),
    Http(http::Http),
}

struct Session {
    io: Io,
    secrets: LoadedSecrets,
    deadline: Instant,
    next_id: u64,
}

impl Session {
    fn begin(&mut self, deadline: Instant) {
        self.deadline = deadline;
        match &mut self.io {
            Io::Stdio(stdio) => stdio.reset_budget(),
            Io::Http(http) => http.reset_budget(),
        }
    }

    async fn initialize(&mut self) -> Result<()> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Initialized {
            protocol_version: String,
            capabilities: Value,
        }

        let result = self
            .request(
                "initialize",
                json!({
                    "protocolVersion": PROTOCOL,
                    "capabilities": {},
                    "clientInfo": {"name": "octoii", "version": env!("CARGO_PKG_VERSION")},
                }),
            )
            .await?;
        let initialized: Initialized =
            serde_json::from_value(result).map_err(|_| McpError::Protocol)?;
        let version = SUPPORTED_PROTOCOLS
            .iter()
            .copied()
            .find(|&version| version == initialized.protocol_version)
            .ok_or(McpError::Unsupported)?;
        if !initialized
            .capabilities
            .get("tools")
            .is_some_and(Value::is_object)
        {
            return Err(McpError::Unsupported);
        }
        if let Io::Http(http) = &mut self.io {
            http.set_version(version);
        }
        let message =
            bounded_json(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))?;
        match &mut self.io {
            Io::Stdio(stdio) => stdio.write(&message).await,
            Io::Http(http) => http
                .post(message, None, self.deadline, &self.secrets)
                .await
                .map(drop),
        }
    }

    async fn list(&mut self) -> Result<Vec<McpTool>> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Page {
            tools: Vec<McpTool>,
            next_cursor: Option<String>,
        }

        let mut all = Vec::new();
        let mut names = BTreeSet::new();
        let mut seen = BTreeSet::new();
        let mut params = json!({});
        for _ in 0..MAX_LIST_PAGES {
            let result = self.request("tools/list", params).await?;
            let page: Page = serde_json::from_value(result).map_err(|_| McpError::Protocol)?;
            if page.tools.len() > MAX_TOOLS - all.len() {
                return Err(McpError::Limit);
            }
            for tool in page.tools {
                if !valid_tool_name(&tool.name)
                    || !tool.input_schema.is_object()
                    || tool
                        .output_schema
                        .as_ref()
                        .is_some_and(|schema| !schema.is_object())
                    || !names.insert(tool.name.clone())
                {
                    return Err(McpError::Protocol);
                }
                all.push(tool);
            }
            let Some(cursor) = page.next_cursor else {
                return Ok(all);
            };
            if cursor.is_empty() || cursor.len() > 1024 || !seen.insert(cursor.clone()) {
                return Err(McpError::Protocol);
            }
            params = json!({"cursor": cursor});
        }
        Err(McpError::Limit)
    }

    async fn call(&mut self, tool: &str, arguments: Value) -> Result<Value> {
        let result = self
            .request("tools/call", json!({"name": tool, "arguments": arguments}))
            .await?;
        let object = result.as_object().ok_or(McpError::Protocol)?;
        match object.get("isError") {
            Some(Value::Bool(true)) => return Err(McpError::Rejected),
            None | Some(Value::Bool(false)) => {}
            _ => return Err(McpError::Protocol),
        }
        if object.get("content").is_some_and(Value::is_array)
            || object
                .get("structuredContent")
                .is_some_and(Value::is_object)
        {
            Ok(result)
        } else {
            Err(McpError::Protocol)
        }
    }

    async fn request(&mut self, method: &'static str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let message =
            bounded_json(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        match &mut self.io {
            Io::Stdio(stdio) => {
                stdio.write(&message).await?;
                for _ in 0..=MAX_NOTIFICATIONS {
                    let line = stdio.read().await?;
                    if let Some(result) = decode(&line, id, &self.secrets)? {
                        return Ok(result);
                    }
                }
                Err(McpError::Limit)
            }
            Io::Http(http) => http
                .post(message, Some(id), self.deadline, &self.secrets)
                .await?
                .ok_or(McpError::Protocol),
        }
    }
}

fn decode(input: &[u8], id: u64, secrets: &LoadedSecrets) -> Result<Option<Value>> {
    #[derive(Deserialize)]
    struct Envelope {
        jsonrpc: String,
        id: Option<u64>,
        method: Option<String>,
        result: Option<Value>,
        error: Option<serde::de::IgnoredAny>,
    }

    let envelope: Envelope = serde_json::from_slice(input).map_err(|_| McpError::Protocol)?;
    if envelope.jsonrpc != "2.0" {
        return Err(McpError::Protocol);
    }
    match (
        envelope.id,
        envelope.method,
        envelope.result,
        envelope.error,
    ) {
        (Some(actual), None, Some(mut value), None) if actual == id => {
            if secrets.contains_in(&value) {
                wipe_value(&mut value);
                return Err(McpError::ReflectedSecret);
            }
            Ok(Some(value))
        }
        (Some(actual), None, None, Some(_)) if actual == id => Err(McpError::Rejected),
        (None, Some(method), None, None) if method.starts_with("notifications/") => Ok(None),
        _ => Err(McpError::Protocol),
    }
}

fn wipe_value(value: &mut Value) {
    match value {
        Value::String(text) => text.zeroize(),
        Value::Array(values) => values.iter_mut().for_each(wipe_value),
        Value::Object(values) => {
            for (mut key, mut value) in std::mem::take(values) {
                key.zeroize();
                wipe_value(&mut value);
            }
        }
        _ => {}
    }
}

fn valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn bounded_json(value: &Value) -> Result<Vec<u8>> {
    struct Bounded(Zeroizing<Vec<u8>>);
    impl io::Write for Bounded {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes.len() > MAX_REQUEST_BYTES - self.0.len() {
                return Err(io::Error::other("MCP request exceeds limit"));
            }
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut bytes = Bounded(Zeroizing::new(Vec::new()));
    serde_json::to_writer(&mut bytes, value).map_err(|_| McpError::Limit)?;
    Ok(std::mem::take(&mut *bytes.0))
}

#[cfg(test)]
mod tests;
