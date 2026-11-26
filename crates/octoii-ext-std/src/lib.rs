//! Octoii's product tools over Siphon workspace, blob, and durable state APIs.

pub mod base;
pub use base::BaseExtension;
pub mod memory;
pub use memory::{MemoryExtension, MemoryHost, SkillsExtension};
pub mod image_input;
pub use image_input::prepare_image;
pub mod git;
pub mod web_search;
pub use git::GitExtension;
pub mod extensions;
pub use extensions::*;
mod artifact;
#[cfg(unix)]
mod capture;
#[cfg(not(unix))]
#[path = "capture_portable.rs"]
mod capture;
mod coding;
mod declarations;
pub mod mcp;
mod process;
mod script;
mod view;
mod watch;
mod web_fetch;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use bytes::Bytes;
use mcp::McpClient;
use octoii_core::agent::{
    CrossScopeSignal, THREAD_SIGNAL_TOPIC, ToolEffectInput, ToolEffectOutput, ToolWait,
    ViewMutation, WatchDirective, read_timeline,
};
use octoii_core::declarations::{Exposure, ToolDeclaration};
use octoii_core::schema::{Audience, decode};
use octoii_core::view::{DurableView, ViewPayload, ViewTarget};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use siphon_db::{BlobCap, BlobStore, Scope, ScopeSnapshot, WorkPool};
use siphon_durable::EffectId;
use siphon_sandbox::{Executor, PtySize};
use siphon_store::{
    AuthVerifier, ChunkPin, ChunkStore, Durability, RefStore, ScopeId, ScopeKeyResolver,
};

pub use capture::ShellCapture;
pub use declarations::declarations;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid tool input: {0}")]
    Invalid(String),
    #[error("tool access denied: {0}")]
    Denied(String),
    #[error("missing {0}")]
    Missing(&'static str),
    #[error("{0}")]
    External(String),
    #[error(transparent)]
    Sandbox(#[from] siphon_sandbox::SandboxError),
    #[error(transparent)]
    Store(#[from] siphon_db::DbError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

impl Error {
    fn invalid(message: impl Into<String>) -> Self {
        Self::Invalid(message.into())
    }

    pub fn external(message: impl std::fmt::Display) -> Self {
        Self::External(message.to_string())
    }
}

fn args<T: DeserializeOwned>(input: Value) -> Result<T> {
    serde_json::from_value(input).map_err(|error| Error::invalid(error.to_string()))
}

/// Access to other authorized thread scopes, supplied by the owning node.
#[async_trait::async_trait(?Send)]
pub trait ThreadHost {
    async fn read(&self, target: ScopeId, limit: usize) -> Result<Value>;

    /// Open a child Thread Scope whose metadata links to its parent.
    async fn create_child(
        &self,
        parent: ScopeId,
        title: &str,
        audience: Audience,
    ) -> Result<ScopeId>;
}

pub struct ToolRuntime<E: Executor> {
    executor: E,
    unrestricted_executor: Option<E>,
    memory_host: Option<Rc<dyn MemoryHost>>,
    web_search: Option<Rc<dyn web_search::WebSearchProvider>>,
    workspace_root: Option<PathBuf>,
    processes: process::Processes<E::Process, E::PtyControl>,
    shell_capture: Option<ShellCapture>,
    live: octoii_core::stream::LiveEventBus,
    blobs: RefCell<StagedBlobs>,
    thread_host: Option<Rc<dyn ThreadHost>>,
    mcp: BTreeMap<String, Rc<dyn McpClient>>,
    mcp_catalog: Vec<ToolDeclaration>,
}

#[derive(Default)]
struct StagedBlobs {
    caps: Vec<BlobCap>,
    pins: ChunkPin,
}

impl StagedBlobs {
    fn retain(&mut self, cap: BlobCap, pin: ChunkPin) {
        self.caps.push(cap);
        self.pins.extend(pin);
    }
}

impl<E: Executor> ToolRuntime<E> {
    pub fn new(executor: E, workspace_root: Option<PathBuf>) -> Self {
        Self {
            executor,
            unrestricted_executor: None,
            memory_host: None,
            web_search: None,
            workspace_root,
            processes: process::Processes::default(),
            shell_capture: None,
            live: octoii_core::stream::LiveEventBus::new(std::num::NonZeroUsize::new(256).unwrap()),
            blobs: RefCell::default(),
            thread_host: None,
            mcp: BTreeMap::new(),
            mcp_catalog: Vec::new(),
        }
    }

    pub fn with_unrestricted_executor(mut self, executor: E) -> Self {
        self.unrestricted_executor = Some(executor);
        self
    }

    fn executor_for(&self, writes: octoii_core::permissions::Writes) -> Result<&E> {
        match writes {
            octoii_core::permissions::Writes::Workspace => Ok(&self.executor),
            octoii_core::permissions::Writes::Anywhere => {
                self.unrestricted_executor.as_ref().ok_or_else(|| {
                    Error::Denied("this embedder has no unrestricted execution capability".into())
                })
            }
        }
    }

    pub fn with_memory(mut self, host: Rc<dyn MemoryHost>) -> Self {
        self.memory_host = Some(host);
        self
    }
    pub fn with_web_search(mut self, provider: Rc<dyn web_search::WebSearchProvider>) -> Self {
        self.web_search = Some(provider);
        self
    }

    pub fn with_live(mut self, live: octoii_core::stream::LiveEventBus) -> Self {
        self.live = live;
        self
    }

    pub fn with_shell_capture(mut self, capture: ShellCapture) -> Result<Self> {
        let workspace = self.workspace()?.canonicalize().map_err(Error::external)?;
        if capture.root().starts_with(&workspace) || workspace.starts_with(capture.root()) {
            return Err(Error::invalid(
                "shell capture and workspace paths must be disjoint",
            ));
        }
        self.shell_capture = Some(capture);
        Ok(self)
    }

    pub fn with_thread_host(mut self, host: Rc<dyn ThreadHost>) -> Self {
        self.thread_host = Some(host);
        self
    }

    pub fn with_mcp(mut self, name: String, client: Rc<dyn McpClient>) -> Self {
        self.mcp.insert(name, client);
        self.mcp_catalog.clear();
        self
    }

    /// Bind the same MCP tool schemas for declarations, search, and admission.
    pub async fn bind_mcp_catalog(&mut self) -> Result<()> {
        let mut declarations = Vec::new();
        for (server, client) in &self.mcp {
            for tool in client.list_tools().await? {
                declarations.push(mcp::declaration(server, tool)?);
            }
        }
        declarations.sort_unstable_by(|left, right| left.name.cmp(&right.name));
        if declarations
            .windows(2)
            .any(|pair| pair[0].name == pair[1].name)
        {
            return Err(Error::invalid("MCP catalog contains duplicate names"));
        }
        self.mcp_catalog = declarations;
        Ok(())
    }

    pub fn mcp_declarations(&self) -> &[ToolDeclaration] {
        &self.mcp_catalog
    }

    /// Capabilities staged by the effect and still awaiting durable publication.
    pub fn staged_blobs(&self) -> Vec<BlobCap> {
        self.blobs.borrow().caps.clone()
    }

    /// Release retention only after a successful durable effect completion commit.
    ///
    /// Called after every effect in the current batch has reached a durable boundary.
    pub fn release_published_blobs(&self) {
        self.blobs.take();
    }

    pub async fn run<C, R, A, K, W>(
        &self,
        scope: &Scope<C, R, A, K, W>,
        effect_id: EffectId,
        input: ToolEffectInput,
        now_ms: u64,
    ) -> ToolEffectOutput
    where
        E::Process: Send,
        E::PtyControl: Send,
        C: ChunkStore,
        R: RefStore,
        A: AuthVerifier,
        K: ScopeKeyResolver,
        W: WorkPool,
    {
        let mut output = ToolEffectOutput::default();
        let result = async {
            let snapshot = scope.reader().snapshot().await?;
            let storage = ScopeStorage { scope, snapshot };
            let mut session = Session {
                runtime: self,
                storage: &storage,
                output: &mut output,
                audience: input.audience,
                effect_id,
                now_ms,
                input: input.clone(),
            };
            match input.invocation {
                octoii_core::agent::Invocation::Direct => {
                    session.direct(&input.call.name, input.call.arguments).await
                }
                octoii_core::agent::Invocation::Script => {
                    admit(
                        input.audience,
                        Exposure::Script,
                        &input.call.name,
                        &input.call.arguments,
                    )?;
                    session
                        .dispatch(&input.call.name, input.call.arguments, 0)
                        .await
                }
            }
        }
        .await;
        match result {
            Ok(result) => output.result = result,
            Err(error) => {
                output.is_error = true;
                output.result = json!({ "error": error.to_string() });
            }
        }
        if let Err(error) = self.bound_result(scope, effect_id, &mut output).await {
            output.is_error = true;
            output.script = None;
            output.result = json!({"error":error.to_string()});
        }
        if serde_json::to_vec(&output).is_ok_and(|bytes| bytes.len() > 48 * 1024) {
            return ToolEffectOutput {
                is_error: true,
                result: json!({"error":"tool metadata exceeds the durable payload budget; split this request"}),
                ..Default::default()
            };
        }
        output
    }

    async fn bound_result<C, R, A, K, W>(
        &self,
        scope: &Scope<C, R, A, K, W>,
        id: EffectId,
        output: &mut ToolEffectOutput,
    ) -> Result<()>
    where
        C: ChunkStore,
        R: RefStore,
        A: AuthVerifier,
        K: ScopeKeyResolver,
        W: WorkPool,
    {
        let bytes = serde_json::to_vec(&output.result)?;
        if bytes.len() <= 16 * 1024 {
            return Ok(());
        }
        let snapshot = scope.reader().snapshot().await?;
        let blobs = BlobStore::new(scope.reader().chunks(), snapshot.crypto());
        let (cap, pin) = blobs
            .write(bytes.as_slice(), Durability::FullSync)
            .await?
            .into_parts();
        self.blobs.borrow_mut().retain(cap.clone(), pin);
        let artifact_id = format!("output-{}", hex::encode(id.0));
        let view_id = format!("view-{artifact_id}");
        let file = octoii_core::llm::FileRef {
            reference: format!("artifact:{artifact_id}/output.json"),
            media_type: "application/json".into(),
            filename: Some("output.json".into()),
        };
        let resource = octoii_core::llm::InputContent::ResourceLink {
            file,
            size: bytes.len() as u64,
        };
        output
            .artifacts
            .push(octoii_core::agent::ArtifactMutation::Put(
                octoii_core::view::ArtifactManifest {
                    id: artifact_id.clone(),
                    title: "Tool output".into(),
                    files: [(
                        "output.json".into(),
                        octoii_core::view::ArtifactEntry {
                            media_type: "application/json".into(),
                            size: bytes.len() as u64,
                            blob: cap,
                        },
                    )]
                    .into(),
                },
            ));
        output.views.push(ViewMutation::Put(DurableView {
            id: view_id.clone(),
            title: "Tool output".into(),
            revision: 0,
            open: true,
            content: ViewPayload::Target(ViewTarget::Artifact {
                artifact_id,
                path: Some("output.json".into()),
            }),
        }));
        output.result = json!({"resource":resource,"view_id":view_id,"notice":"The complete result is in this artifact. Read it with a bounded offset and limit."});
        Ok(())
    }

    fn workspace(&self) -> Result<&Path> {
        self.workspace_root
            .as_deref()
            .ok_or(Error::Missing("workspace"))
    }
}

struct ScopeStorage<'a, C, R, A, K, W> {
    scope: &'a Scope<C, R, A, K, W>,
    snapshot: ScopeSnapshot,
}

trait Storage {
    fn scope_id(&self) -> ScopeId;
    async fn record<T: DeserializeOwned>(&self, key: &[u8]) -> Result<Option<T>>;
    async fn timeline(&self, limit: usize) -> Result<Value>;
    async fn save_blob(&self, bytes: &[u8]) -> Result<(BlobCap, ChunkPin)>;
    async fn load_blob(&self, blob: &BlobCap, offset: u64, limit: usize) -> Result<Bytes>;
}

impl<C, R, A, K, W> Storage for ScopeStorage<'_, C, R, A, K, W>
where
    C: ChunkStore,
    R: RefStore,
    A: AuthVerifier,
    K: ScopeKeyResolver,
    W: WorkPool,
{
    fn scope_id(&self) -> ScopeId {
        self.scope.id()
    }

    async fn record<T: DeserializeOwned>(&self, key: &[u8]) -> Result<Option<T>> {
        self.scope
            .reader()
            .get(&self.snapshot, key)
            .await?
            .map(|record| decode(record.as_ref()))
            .transpose()
            .map_err(Error::from)
    }

    async fn timeline(&self, limit: usize) -> Result<Value> {
        let events = read_timeline((self.scope).reader(), &self.snapshot)
            .await
            .map_err(Error::external)?;
        let start = events.len().saturating_sub(limit);
        let events: Vec<_> = events[start..]
            .iter()
            .map(|(seq, event)| json!({ "seq": seq, "event": event }))
            .collect();
        Ok(Value::Array(events))
    }

    async fn save_blob(&self, bytes: &[u8]) -> Result<(BlobCap, ChunkPin)> {
        let blobs = BlobStore::new(self.scope.reader().chunks(), self.snapshot.crypto());
        Ok(blobs.write(bytes, Durability::FullSync).await?.into_parts())
    }

    async fn load_blob(&self, blob: &BlobCap, offset: u64, limit: usize) -> Result<Bytes> {
        let blobs = BlobStore::new(self.scope.reader().chunks(), self.snapshot.crypto());
        Ok(blobs.read_range(blob, offset, limit).await?)
    }
}

struct Session<'a, E: Executor<Process: Send, PtyControl: Send>, S: Storage> {
    runtime: &'a ToolRuntime<E>,
    storage: &'a S,
    output: &'a mut ToolEffectOutput,
    audience: Audience,
    effect_id: EffectId,
    input: ToolEffectInput,
    now_ms: u64,
}

impl<E: Executor<Process: Send, PtyControl: Send>, S: Storage> Session<'_, E, S> {
    async fn direct(&mut self, name: &str, arguments: Value) -> Result<Value> {
        admit(self.audience, Exposure::Direct, name, &arguments)?;
        match name {
            "execute" => self.execute(arguments).await,
            "question" => self.question(arguments),
            "delegate" => self.delegate(arguments).await,
            _ => self.dispatch(name, arguments, 0).await,
        }
    }

    async fn dispatch(&mut self, name: &str, arguments: Value, slot: usize) -> Result<Value> {
        let writes = if self.audience == Audience::Explorer {
            octoii_core::permissions::Writes::Workspace
        } else {
            self.input.writes
        };
        match name {
            "read" => match coding::read(
                self.runtime.executor_for(writes)?,
                self.runtime.workspace()?,
                arguments,
            )
            .await?
            {
                coding::ReadResult::Content(output) => Ok(output),
                coding::ReadResult::Image { mut content, bytes } => {
                    let blob = self.save_blob(&bytes).await?;
                    content["blob"] = json!(hex::encode(blob.encode()));
                    Ok(content)
                }
            },
            "write" => {
                coding::write(
                    self.runtime.executor_for(writes)?,
                    self.runtime.workspace()?,
                    arguments,
                )
                .await
            }
            "edit" => {
                coding::edit(
                    self.runtime.executor_for(writes)?,
                    self.runtime.workspace()?,
                    arguments,
                )
                .await
            }
            "glob" => {
                coding::glob(
                    self.runtime.executor_for(writes)?,
                    self.runtime.workspace()?,
                    arguments,
                )
                .await
            }
            "grep" => {
                coding::grep(
                    self.runtime.executor_for(writes)?,
                    self.runtime.workspace()?,
                    arguments,
                )
                .await
            }
            "shell" => {
                let id = self.id("shell", slot);
                self.runtime
                    .processes
                    .shell(
                        self.runtime.executor_for(writes)?,
                        self.runtime.workspace()?,
                        self.runtime.shell_capture.as_ref(),
                        &id,
                        arguments,
                    )
                    .await
            }
            "artifact" => self.artifact(arguments, slot).await,
            "view" => self.view(arguments, slot).await,
            "memory" => memory::memory(self.runtime.memory_host.as_deref(), arguments).await,
            "skills" => memory::skills(self.runtime.memory_host.as_deref(), arguments).await,
            "web_search" => web_search::search(self.runtime.web_search.as_deref(), arguments).await,
            "web_fetch" => web_fetch::fetch(arguments).await,
            "watch" => self.watch(arguments, slot),
            "terminal" => self.terminal(arguments, slot).await,
            "thread" => self.thread(arguments).await,
            _ => self.mcp(name, arguments).await,
        }
    }

    fn id(&self, kind: &str, slot: usize) -> String {
        format!("{kind}-{}-{slot}", hex::encode(self.effect_id.0))
    }

    async fn save_blob(&self, bytes: &[u8]) -> Result<BlobCap> {
        let (cap, pin) = self.storage.save_blob(bytes).await?;
        self.runtime.blobs.borrow_mut().retain(cap.clone(), pin);
        Ok(cap)
    }

    fn put_view(&mut self, id: String, title: String, content: ViewPayload) -> DurableView {
        let view = DurableView {
            id,
            title,
            revision: 0,
            open: true,
            content,
        };
        self.output.views.push(ViewMutation::Put(view.clone()));
        view
    }

    fn watch(&mut self, arguments: Value, slot: usize) -> Result<Value> {
        let directive = watch::directive(self.id("watch", slot), self.now_ms, arguments)?;
        let result = match &directive {
            WatchDirective::Register(record) => {
                self.output.wait = Some(ToolWait::Dormant);
                json!({ "id": record.id, "trigger": record.trigger })
            }
            WatchDirective::Cancel(id) => json!({ "id": id, "status": "cancelled" }),
        };
        self.output.watches.push(directive);
        Ok(result)
    }

    fn question(&mut self, arguments: Value) -> Result<Value> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Question {
            prompt: String,
        }

        let input: Question = args(arguments)?;
        if input.prompt.trim().is_empty() || input.prompt.len() > 8_192 {
            return Err(Error::invalid(
                "question must be nonempty and at most 8 KiB",
            ));
        }
        self.output.wait = Some(ToolWait::Question {
            prompt: input.prompt,
        });
        Ok(Value::Null)
    }

    async fn delegate(&mut self, arguments: Value) -> Result<Value> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Delegate {
            title: String,
            prompt: String,
            audience: Option<Audience>,
        }

        let input: Delegate = args(arguments)?;
        if input.title.trim().is_empty() || input.prompt.trim().is_empty() {
            return Err(Error::invalid("delegation requires a title and prompt"));
        }
        let audience = input.audience.unwrap_or(Audience::Explorer);
        if audience == Audience::Root {
            return Err(Error::Denied(
                "child threads cannot have root audience".to_owned(),
            ));
        }
        let host = self
            .runtime
            .thread_host
            .as_deref()
            .ok_or(Error::Missing("thread host"))?;
        let target = host
            .create_child(self.storage.scope_id(), &input.title, audience)
            .await?;
        self.signal_thread(
            target,
            json!({ "sender": hex::encode(self.storage.scope_id().0), "text": input.prompt }),
        );
        Ok(json!({ "scope_id": hex::encode(target.0) }))
    }

    async fn thread(&mut self, arguments: Value) -> Result<Value> {
        #[derive(Deserialize)]
        #[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
        enum Thread {
            Read {
                #[serde(default, with = "octoii_core::schema::optional_scope_id")]
                scope_id: Option<ScopeId>,
                limit: Option<usize>,
            },
            Send {
                #[serde(with = "octoii_core::schema::scope_id")]
                scope_id: ScopeId,
                message: String,
            },
        }

        match args(arguments)? {
            Thread::Read { scope_id, limit } => {
                let limit = limit.unwrap_or(50).clamp(1, 200);
                if let Some(target) = scope_id.filter(|target| *target != self.storage.scope_id()) {
                    let host = self
                        .runtime
                        .thread_host
                        .as_deref()
                        .ok_or(Error::Missing("thread host"))?;
                    return host.read(target, limit).await;
                }
                self.storage.timeline(limit).await
            }
            Thread::Send { scope_id, message } => {
                if message.trim().is_empty() || message.len() > 64 * 1024 {
                    return Err(Error::invalid(
                        "thread message must be nonempty and at most 64 KiB",
                    ));
                }
                self.signal_thread(
                    scope_id,
                    json!({ "sender": hex::encode(self.storage.scope_id().0), "text": message }),
                );
                Ok(json!({ "scope_id": hex::encode(scope_id.0), "status": "queued" }))
            }
        }
    }

    fn signal_thread(&mut self, target: ScopeId, payload: Value) {
        self.output.signals.push(CrossScopeSignal {
            target,
            topic: String::from_utf8_lossy(THREAD_SIGNAL_TOPIC).into_owned(),
            payload,
        });
    }

    async fn terminal(&mut self, arguments: Value, slot: usize) -> Result<Value> {
        use process::TerminalArgs;

        let processes = &self.runtime.processes;
        match args(arguments)? {
            TerminalArgs::Open {
                command,
                cwd,
                rows,
                cols,
                title,
            } => {
                let terminal = self.id("terminal", slot);
                let size = PtySize {
                    rows: rows.unwrap_or(24),
                    cols: cols.unwrap_or(80),
                };
                let spec = process::command_spec(self.runtime.workspace()?, cwd, command);
                let mut result = processes
                    .open_terminal(
                        self.runtime.executor_for(self.input.writes)?,
                        spec,
                        &terminal,
                        size,
                        &self.runtime.live,
                    )
                    .await?;
                let view = self.put_view(
                    self.id("view", slot),
                    title.unwrap_or_else(|| "Terminal".into()),
                    ViewPayload::Target(ViewTarget::Terminal { terminal }),
                );
                result["view_id"] = json!(view.id);
                Ok(result)
            }
            TerminalArgs::Status { id } => processes.terminal_status(&id).await,
            TerminalArgs::Write { id, data } => processes.terminal_write(&id, data).await,
            TerminalArgs::Resize { id, rows, cols } => {
                processes.terminal_resize(&id, PtySize { rows, cols }).await
            }
            TerminalArgs::Close { id } => {
                let mut result = processes.terminal_close(&id).await?;
                let suffix = id
                    .strip_prefix("terminal-")
                    .expect("runtime-issued terminal ID");
                let view_id = format!("view-{suffix}");
                result["view_id"] = json!(view_id);
                self.output.views.push(ViewMutation::Close(view_id));
                Ok(result)
            }
        }
    }

    async fn mcp(&self, name: &str, arguments: Value) -> Result<Value> {
        let (server, tool) = name
            .strip_prefix("mcp.")
            .and_then(|name| name.split_once('.'))
            .ok_or_else(|| Error::invalid(format!("unknown tool {name}")))?;
        if self
            .runtime
            .mcp_catalog
            .binary_search_by(|tool| tool.name.as_str().cmp(name))
            .is_err()
        {
            return Err(Error::Denied(format!(
                "{name} is outside the bound MCP catalog"
            )));
        }
        let client = self
            .runtime
            .mcp
            .get(server)
            .ok_or(Error::Missing("MCP server"))?;
        if !arguments.is_object() {
            return Err(Error::invalid("MCP arguments must be an object"));
        }
        client.call(tool, arguments).await
    }
}

/// Admission is mandatory at both the direct and scripted call boundaries.
fn admit(audience: Audience, exposure: Exposure, name: &str, arguments: &Value) -> Result<()> {
    let action = arguments.get("action").and_then(Value::as_str);
    let allowed_audience = match audience {
        Audience::Root => true,
        Audience::Working => name != "watch",
        Audience::Explorer => {
            matches!(
                name,
                "read" | "glob" | "grep" | "web_fetch" | "web_search" | "skills" | "execute"
            ) || matches!(
                (name, action),
                ("artifact", Some("read" | "list"))
                    | ("thread", Some("read"))
                    | ("view", Some("show" | "list"))
                    | ("memory", Some("read" | "search"))
            )
        }
    };
    if !allowed_audience {
        return Err(Error::Denied(format!("{audience:?} cannot invoke {name}")));
    }
    let declared = match name {
        "execute" | "question" | "delegate" => Exposure::Direct,
        "thread" | "terminal" | "browser" => Exposure::Script,
        _ if name.starts_with("mcp.") => Exposure::Script,
        _ => Exposure::Both,
    };
    if declared != Exposure::Both && declared != exposure {
        return Err(Error::Denied(format!(
            "{name} is exposed only through {declared:?}"
        )));
    }
    Ok(())
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use std::sync::Arc;

    use ed25519_dalek::SigningKey;
    use octoii_core::agent::ArtifactMutation;
    use octoii_core::llm::ToolCall;
    use octoii_core::routing::DeviceSelector;
    use octoii_core::schema::{artifact_key, encode};
    use siphon_db::{InlineWorkPool, ScopeConfig};
    use siphon_sandbox::{LocalExecutor, PathPolicy, PlatformSandbox};
    use siphon_store::{
        CipherSuite, Codec, DeviceId, EncryptedChunkAccess, HlcTimestamp, MemStore, Padding,
        Permission, ScopeKey, StaticMembership,
    };

    type TestScope =
        Scope<Arc<MemStore>, Arc<MemStore>, Arc<StaticMembership>, Arc<StaticMembership>>;

    fn test_scope() -> TestScope {
        let scope_id = ScopeId([18; 16]);
        let signer = SigningKey::from_bytes(&[12; 32]);
        let writer = DeviceId(signer.verifying_key().to_bytes());
        let mut member = StaticMembership::new();
        member.set_permissions(scope_id, writer, [Permission::Read, Permission::Write]);
        member.insert_scope_key(scope_id, 0, ScopeKey([42; 32]));
        let member = Arc::new(member);
        let store = Arc::new(MemStore::new());
        Scope::new(
            siphon_db::ScopeReader::new(
                EncryptedChunkAccess::new(
                    Arc::clone(&store),
                    Arc::clone(&member),
                    CipherSuite::XChaCha20Poly1305,
                    Codec::None,
                    Padding::None,
                ),
                store,
                member,
                ScopeConfig::new(scope_id),
                std::sync::Arc::new(siphon_db::NodeCache::default()),
            ),
            signer,
            InlineWorkPool,
        )
    }

    fn test_runtime(temp: &tempfile::TempDir) -> ToolRuntime<LocalExecutor> {
        let root = temp.path().canonicalize().unwrap();
        let paths = PathPolicy::new([root.clone()]).unwrap();
        ToolRuntime::new(LocalExecutor::new(paths, PlatformSandbox::None), Some(root))
    }

    fn test_input(audience: Audience, name: &str, arguments: Value) -> ToolEffectInput {
        ToolEffectInput {
            call: ToolCall {
                id: "call".into(),
                name: name.into(),
                arguments,
            },
            selector: DeviceSelector::Local,
            invocation: octoii_core::agent::Invocation::Direct,
            writes: octoii_core::permissions::Writes::Workspace,
            audience,
            workspace_id: None,
        }
    }

    #[test]
    fn shell_capture_cannot_overlap_the_workspace_policy() {
        let capture = ShellCapture::new().unwrap();
        let root = capture.root().to_owned();
        let paths = PathPolicy::new([root.clone()]).unwrap();
        let runtime =
            ToolRuntime::new(LocalExecutor::new(paths, PlatformSandbox::None), Some(root));
        assert!(matches!(
            runtime.with_shell_capture(capture),
            Err(Error::Invalid(_))
        ));
    }

    #[tokio::test]
    async fn artifact_bytes_survive_source_removal_and_scope_publication() {
        use base64::{Engine, engine::general_purpose::STANDARD};

        let scope = test_scope();
        let temp = tempfile::tempdir().unwrap();
        let runtime = test_runtime(&temp);
        let binary = [0x50, 0x4b, 0, 0x80, 0xff];
        let source = temp.path().join("source.zip");
        std::fs::write(&source, binary).unwrap();
        let input = test_input(
            Audience::Root,
            "artifact",
            json!({
                "action": "create",
                "title": "Example artifact",
                "files": { "README.md": "# Example" },
                "local_files": { "archive.zip": "source.zip" },
            }),
        );
        let output = runtime.run(&scope, EffectId([1; 16]), input, 1_000).await;
        assert!(!output.is_error, "{}", output.result);
        assert_eq!(output.views.len(), 1);
        let [ArtifactMutation::Put(manifest)] = output.artifacts.as_slice() else {
            panic!("expected one artifact mutation");
        };
        assert_eq!(manifest.files["archive.zip"].media_type, "application/zip");
        let staged = runtime.staged_blobs();
        assert_eq!(staged.len(), 2);
        assert!(
            manifest
                .files
                .values()
                .all(|file| staged.contains(&file.blob))
        );
        let mut tx = scope.begin().await.unwrap();
        tx.put(artifact_key(&manifest.id), encode(manifest).unwrap());
        scope
            .commit(
                tx,
                HlcTimestamp {
                    physical_ms: 1_000,
                    logical: 0,
                    node_id: 0,
                },
                Durability::FullSync,
            )
            .await
            .unwrap();
        runtime.release_published_blobs();
        assert!(runtime.staged_blobs().is_empty());
        std::fs::remove_file(&source).unwrap();

        let input = test_input(
            Audience::Explorer,
            "artifact",
            json!({
                "action": "read", "id": manifest.id, "path": "archive.zip",
            }),
        );
        let output = runtime.run(&scope, EffectId([2; 16]), input, 2_000).await;
        assert!(!output.is_error, "{}", output.result);
        assert_eq!(
            STANDARD
                .decode(output.result["base64"].as_str().unwrap())
                .unwrap(),
            binary
        );
    }

    #[tokio::test]
    async fn script_yields_before_io_and_enforces_audience() {
        let scope = test_scope();
        let temp = tempfile::tempdir().unwrap();
        let runtime = test_runtime(&temp);
        let code =
            json!({"code":"await tools.write({path:'created.txt',content:'example'}); return 7;"});
        let denied = runtime
            .run(
                &scope,
                EffectId([1; 16]),
                test_input(Audience::Explorer, "execute", code.clone()),
                1000,
            )
            .await;
        assert!(denied.is_error);
        assert!(!temp.path().join("created.txt").exists());
        let yielded = runtime
            .run(
                &scope,
                EffectId([2; 16]),
                test_input(Audience::Working, "execute", code),
                1000,
            )
            .await;
        assert!(!yielded.is_error, "{}", yielded.result);
        let script = yielded.script.unwrap();
        assert_eq!(script.calls.len(), 1);
        assert_eq!(script.calls[0].function, "write");
        assert_eq!(script.state.began_ms, 1000);
        assert!(!temp.path().join("created.txt").exists());
    }

    #[tokio::test]
    async fn script_search_and_calls_share_the_bound_mcp_catalog() {
        struct Server;

        #[async_trait::async_trait(?Send)]
        impl McpClient for Server {
            async fn list_tools(&self) -> Result<Vec<mcp::McpTool>> {
                Ok(vec![mcp::McpTool {
                    name: "display.name".to_owned(),
                    description: "Format a display name".to_owned(),
                    input_schema: json!({"type": "object"}),
                }])
            }

            async fn call(&self, name: &str, arguments: Value) -> Result<Value> {
                assert_eq!(name, "display.name");
                Ok(arguments)
            }
        }

        let scope = test_scope();
        let temp = tempfile::tempdir().unwrap();
        let mut tools = test_runtime(&temp).with_mcp("format".into(), Rc::new(Server));
        tools.bind_mcp_catalog().await.unwrap();
        let input = test_input(
            Audience::Working,
            "execute",
            json!({"code":"text(search('display name')); return await tools.mcp.format.display.name({name:'Example'});"}),
        );
        let output = tools.run(&scope, EffectId([1; 16]), input, 1_000).await;
        assert!(!output.is_error, "{}", output.result);
        let yielded = output.script.unwrap();
        assert_eq!(yielded.calls[0].function, "mcp.format.display.name");
        assert_eq!(yielded.calls[0].arguments["name"], "Example");
        let snapshot = scope.reader().snapshot().await.unwrap();
        let bytes = BlobStore::new(scope.reader().chunks(), snapshot.crypto())
            .read_range(&yielded.state.catalog, 0, 8 * 1024 * 1024)
            .await
            .unwrap();
        let catalog: Vec<ToolDeclaration> = serde_json::from_slice(&bytes).unwrap();
        assert!(
            !catalog
                .iter()
                .any(|tool| tool.name == "mcp.format.unlisted")
        );
    }

    #[test]
    fn explorer_cannot_use_mutations_or_alternate_invocation_paths() {
        let explorer = Audience::Explorer;
        for exposure in [Exposure::Direct, Exposure::Script] {
            for name in [
                "write",
                "edit",
                "shell",
                "terminal",
                "browser",
                "watch",
                "delegate",
                "mcp.server.call",
            ] {
                assert!(
                    admit(explorer, exposure, name, &json!({})).is_err(),
                    "{name}"
                );
            }
            for action in ["create", "update", "CREATE", "read ", "default"] {
                assert!(
                    admit(explorer, exposure, "artifact", &json!({ "action": action })).is_err()
                );
            }
        }
        assert!(
            admit(
                explorer,
                Exposure::Script,
                "thread",
                &json!({ "action": "send" })
            )
            .is_err()
        );
        assert!(
            admit(
                explorer,
                Exposure::Direct,
                "artifact",
                &json!({ "action": "read" })
            )
            .is_ok()
        );
        assert!(
            admit(
                explorer,
                Exposure::Script,
                "read",
                &json!({ "path": "src.rs" })
            )
            .is_ok()
        );
        assert!(
            admit(
                Audience::Root,
                Exposure::Direct,
                "mcp.server.call",
                &json!({})
            )
            .is_err()
        );
        assert!(admit(Audience::Root, Exposure::Script, "execute", &json!({})).is_err());
    }
    #[tokio::test]
    async fn large_tool_results_are_durable_resources_instead_of_oversized_inline_values() {
        let scope = test_scope();
        let temp = tempfile::tempdir().unwrap();
        let runtime = test_runtime(&temp);
        std::fs::write(temp.path().join("large.txt"), "x".repeat(100_000)).unwrap();
        let output = runtime
            .run(
                &scope,
                EffectId([31; 16]),
                test_input(Audience::Working, "read", json!({"path":"large.txt"})),
                1000,
            )
            .await;
        assert!(!output.is_error, "{}", output.result);
        assert!(serde_json::to_vec(&output).unwrap().len() < 48 * 1024);
        assert_eq!(output.result["resource"]["type"], "resource_link");
        let ArtifactMutation::Put(manifest) = &output.artifacts[0];
        let file = &manifest.files["output.json"];
        let snapshot = scope.reader().snapshot().await.unwrap();
        let bytes = BlobStore::new(scope.reader().chunks(), snapshot.crypto())
            .read_range(&file.blob, 0, file.size as usize)
            .await
            .unwrap();
        let result: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(result["text"].as_str().unwrap().len(), 100_000);
        assert_eq!(runtime.staged_blobs().len(), 1);
    }

    #[tokio::test]
    async fn large_mcp_catalogues_use_a_frozen_blob_snapshot_for_script_replay() {
        struct CatalogServer;
        #[async_trait::async_trait(?Send)]
        impl McpClient for CatalogServer {
            async fn list_tools(&self) -> Result<Vec<mcp::McpTool>> {
                Ok((0..100)
                    .map(|i| mcp::McpTool {
                        name: format!("tool{i}"),
                        description: "catalogue description ".repeat(100),
                        input_schema: json!({"type":"object"}),
                    })
                    .collect())
            }
            async fn call(&self, _: &str, _: Value) -> Result<Value> {
                panic!("execute must yield before I/O")
            }
        }
        let scope = test_scope();
        let temp = tempfile::tempdir().unwrap();
        let mut runtime = test_runtime(&temp).with_mcp("catalog".into(), Rc::new(CatalogServer));
        runtime.bind_mcp_catalog().await.unwrap();
        let output=runtime.run(&scope,EffectId([32;16]),test_input(Audience::Working,"execute",json!({"code":"text(search('tool9')); return await tools.mcp.catalog.tool9({});"})),1000).await;
        assert!(!output.is_error, "{}", output.result);
        let yielded = output.script.unwrap();
        assert!(serde_json::to_vec(&yielded.state).unwrap().len() < 4 * 1024);
        assert_eq!(yielded.calls[0].function, "mcp.catalog.tool9");
        let snapshot = scope.reader().snapshot().await.unwrap();
        let bytes = BlobStore::new(scope.reader().chunks(), snapshot.crypto())
            .read_range(&yielded.state.catalog, 0, 8 * 1024 * 1024)
            .await
            .unwrap();
        assert!(bytes.len() > 100 * 1024);
    }
}
