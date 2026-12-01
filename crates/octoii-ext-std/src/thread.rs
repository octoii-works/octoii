use std::{num::NonZeroU64, rc::Rc};

use octoii_core::{
    agent::{
        ThreadChange, ThreadDispatch, ThreadDispatchAction, ThreadOutput, ToolEffectInput,
        ToolEffectOutput, ToolWait,
    },
    declarations::{ToolDeclaration, ToolExposure, ToolInvocation},
    driver::DriverBinding,
    extension::{LocalFuture, Registrar, Tool},
    handoff::Handoff,
    permissions::{Effect, Mode, ToolAccess},
    schema::{Audience, artifact_key},
    view::ArtifactManifest,
};
use serde::Deserialize;
use serde_json::{Value, json};
use siphon_durable::EffectId;
use siphon_store::ScopeId;

use crate::tool_schema::{array, integer, native, object, text};
use crate::{Error, HandoffProfile, Result, args, storage::Storage, with_result};

/// Access to other authorized thread scopes, supplied by the owning node.
#[async_trait::async_trait(?Send)]
pub trait ThreadHost {
    async fn list(&self) -> Result<Value>;
    async fn read(&self, target: ScopeId, limit: usize) -> Result<Value>;
    async fn search(&self, target: Option<ScopeId>, query: &str, limit: usize) -> Result<Value>;
    async fn wait(&self, target: ScopeId) -> Result<ThreadWait>;
    async fn profiles(&self) -> Result<Value>;
    async fn output_for_merge(&self, source: ScopeId, target: ScopeId) -> Result<Value>;

    /// Reject unknown targets and incompatible authority before enqueueing a dispatch.
    async fn authorize_dispatch(&self, target: ScopeId, caller_mode: Mode) -> Result<()>;

    /// Open a child Thread Scope whose metadata links to its parent.
    async fn create_child(
        &self,
        parent: ScopeId,
        effect: EffectId,
        mode: Mode,
        request: ChildDispatch<'_>,
    ) -> Result<ScopeId>;

    async fn fork(
        &self,
        effect: EffectId,
        mode: Mode,
        from_seq: Option<NonZeroU64>,
    ) -> Result<(ScopeId, Handoff)>;

    async fn authorize_move(&self, mode: Mode, thread: ScopeId, destination: &str) -> Result<()>;

    async fn prepare_handoff(
        &self,
        mode: Mode,
        target: HandoffProfile,
        handoff: &Handoff,
    ) -> Result<DriverBinding>;
}

pub enum ThreadWait {
    Settled { completed_turn: u64 },
    EndTurn,
}

pub enum ChildKind<'a> {
    Subagent {
        parent_turn: u64,
        batch_id: Option<&'a str>,
        role: Option<&'a str>,
    },
    Fork {
        source_seq: u64,
    },
}

pub struct ChildDispatch<'a> {
    pub title: &'a str,
    pub audience: Audience,
    pub kind: ChildKind<'a>,
    pub handoff: &'a Handoff,
    pub notify_on_settle: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Read {
    #[serde(default, with = "octoii_core::schema::optional_scope_id")]
    scope_id: Option<ScopeId>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Search {
    #[serde(default, with = "octoii_core::schema::optional_scope_id")]
    scope_id: Option<ScopeId>,
    query: String,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Send {
    #[serde(with = "octoii_core::schema::scope_id")]
    scope_id: ScopeId,
    message: String,
    #[serde(default)]
    artifact_ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    #[serde(with = "octoii_core::schema::scope_id")]
    id: ScopeId,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Move {
    #[serde(with = "octoii_core::schema::scope_id")]
    id: ScopeId,
    target_workspace_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fork {
    from_seq: Option<NonZeroU64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Merge {
    #[serde(with = "octoii_core::schema::scope_id")]
    source_id: ScopeId,
    #[serde(with = "octoii_core::schema::scope_id")]
    target_id: ScopeId,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StructuredOutput {
    output: Value,
}

#[derive(Clone, Copy)]
enum Operation {
    List,
    Read,
    Send,
    Search,
    Move,
    Fork,
    MergeBack,
    Wait,
    Cancel,
    Profiles,
    SubmitOutput,
}

struct ThreadTool {
    operation: Operation,
    storage: Rc<dyn Storage>,
    host: Option<Rc<dyn ThreadHost>>,
}

impl Tool for ThreadTool {
    fn declaration(&self) -> ToolDeclaration {
        let scope_id = json!({"type":"string","pattern":"^[a-fA-F0-9]{32}$"});
        let (name, description, schema) = match self.operation {
            Operation::List => (
                "thread.list",
                "List threads you are authorized to read.",
                object(json!({}), &[]),
            ),
            Operation::Read => (
                "thread.read",
                "Read recent messages from an authorized thread.",
                object(json!({"scope_id":scope_id,"limit":integer()}), &[]),
            ),
            Operation::Search => (
                "thread.search",
                "Search the transcripts of authorized threads.",
                object(
                    json!({"scope_id":scope_id,"query":text(),"limit":integer()}),
                    &["query"],
                ),
            ),
            Operation::Send => (
                "thread.send",
                "Send a durable message with optional artifact attachments.",
                object(
                    json!({"scope_id":scope_id,"message":text(),"artifact_ids":array(text())}),
                    &["scope_id", "message"],
                ),
            ),
            Operation::Move => (
                "thread.move",
                "Move the current thread to an authorized local project after its turn settles.",
                object(
                    json!({"id":scope_id,"target_workspace_id":text()}),
                    &["id", "target_workspace_id"],
                ),
            ),
            Operation::Fork => (
                "thread.fork",
                "Start a separate Explorer thread at a committed cursor.",
                object(json!({"from_seq":{"type":"integer","minimum":1}}), &[]),
            ),
            Operation::MergeBack => (
                "thread.merge_back",
                "Send a fork's latest structured output to its original thread.",
                object(
                    json!({"source_id":scope_id,"target_id":scope_id}),
                    &["source_id", "target_id"],
                ),
            ),
            Operation::Wait => (
                "thread.wait",
                "Wait up to 45 seconds for an authorized child thread to settle.",
                object(json!({"id":scope_id}), &["id"]),
            ),
            Operation::Cancel => (
                "thread.cancel",
                "Request cancellation of an authorized child thread.",
                object(json!({"id":scope_id}), &["id"]),
            ),
            Operation::Profiles => (
                "thread.profiles",
                "List available authorized harness profiles.",
                object(json!({}), &[]),
            ),
            Operation::SubmitOutput => (
                "thread.submit_output",
                "Commit a machine-readable result in this thread.",
                object(json!({"output":{}}), &["output"]),
            ),
        };
        native(
            name,
            ToolExposure::Platform,
            ToolInvocation::Script,
            description,
            schema,
        )
    }

    fn access(&self) -> ToolAccess {
        match self.operation {
            Operation::List
            | Operation::Read
            | Operation::Search
            | Operation::Wait
            | Operation::Profiles
            | Operation::SubmitOutput => ToolAccess::All,
            _ => ToolAccess::Working,
        }
    }

    fn effect(&self, arguments: &Value) -> std::result::Result<Effect, String> {
        let arguments = arguments.clone();
        match self.operation {
            Operation::List | Operation::Profiles => {
                args::<Empty>(arguments).map(|_| Effect::Reads)
            }
            Operation::Read => args::<Read>(arguments).map(|_| Effect::Reads),
            Operation::Search => args::<Search>(arguments).map(|_| Effect::Reads),
            Operation::Send => args::<Send>(arguments).map(|_| Effect::External),
            Operation::Move => args::<Move>(arguments).map(|_| Effect::External),
            Operation::Fork => args::<Fork>(arguments).map(|_| Effect::Delegates),
            Operation::MergeBack => args::<Merge>(arguments).map(|_| Effect::External),
            Operation::Wait => args::<Target>(arguments).map(|_| Effect::Reads),
            Operation::Cancel => args::<Target>(arguments).map(|_| Effect::External),
            Operation::SubmitOutput => {
                args::<StructuredOutput>(arguments).map(|_| Effect::PublishesOutput)
            }
        }
        .map_err(|error| error.to_string())
    }

    fn exec<'a>(
        &'a self,
        effect: EffectId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput> {
        Box::pin(async move {
            let mut output = ToolEffectOutput::default();
            let result = self.run(effect, input, &mut output).await;
            Ok(with_result(output, result))
        })
    }
}

impl ThreadTool {
    fn host(&self) -> Result<&dyn ThreadHost> {
        self.host.as_deref().ok_or(Error::Missing("thread host"))
    }

    async fn run(
        &self,
        effect: EffectId,
        input: ToolEffectInput,
        output: &mut ToolEffectOutput,
    ) -> Result<Value> {
        let arguments = input.call.arguments;
        let scope = self.storage.scope_id();
        match self.operation {
            Operation::List => {
                args::<Empty>(arguments)?;
                self.host()?.list().await
            }
            Operation::Read => {
                let Read { scope_id, limit } = args(arguments)?;
                let limit = limit.unwrap_or(50).clamp(1, 200);
                if let Some(target) = scope_id.filter(|target| *target != scope) {
                    return self.host()?.read(target, limit).await;
                }
                self.storage.snapshot().await?.timeline(limit).await
            }
            Operation::Search => {
                let Search {
                    scope_id,
                    limit,
                    query,
                } = args(arguments)?;
                if query.trim().is_empty() || query.len() > 512 {
                    return Err(Error::invalid(
                        "search query must be nonempty and at most 512 bytes",
                    ));
                }
                self.host()?
                    .search(scope_id, &query, limit.unwrap_or(30).clamp(1, 100))
                    .await
            }
            Operation::Send => self.send(input.mode, arguments, output).await,
            Operation::Move => {
                let Move {
                    id,
                    target_workspace_id,
                } = args(arguments)?;
                self.host()?
                    .authorize_move(input.mode, id, &target_workspace_id)
                    .await?;
                let result =
                    json!({"workspace_id":target_workspace_id,"status":"queued_after_turn"});
                output.thread_change = Some(ThreadChange::Workspace {
                    workspace_id: target_workspace_id,
                });
                Ok(result)
            }
            Operation::Fork => {
                let Fork { from_seq } = args(arguments)?;
                let (target, handoff) = self.host()?.fork(effect, input.mode, from_seq).await?;
                signal_thread(output, target, String::new());
                if let Some(dispatch) = output.dispatch.as_mut() {
                    dispatch.kind = octoii_core::agent::ThreadDispatchKind::Fork;
                    dispatch.handoff = Some(handoff);
                    dispatch.notify_on_settle = true;
                }
                Ok(json!({"scope_id":hex::encode(target.0),"status":"queued"}))
            }
            Operation::MergeBack => {
                let Merge {
                    source_id,
                    target_id,
                } = args(arguments)?;
                let host = self.host()?;
                host.authorize_dispatch(target_id, input.mode).await?;
                let merged = host.output_for_merge(source_id, target_id).await?;
                signal_thread(output, target_id, merged.to_string());
                if let Some(dispatch) = output.dispatch.as_mut() {
                    dispatch.kind = octoii_core::agent::ThreadDispatchKind::MergeBack;
                }
                Ok(
                    json!({"scope_id":hex::encode(target_id.0),"source_id":hex::encode(source_id.0),"status":"queued"}),
                )
            }
            Operation::Wait => {
                let Target { id } = args(arguments)?;
                match self.host()?.wait(id).await? {
                    ThreadWait::Settled { completed_turn } => Ok(json!({
                        "turn_done":true,
                        "settled":true,
                        "completed_turn":completed_turn,
                    })),
                    ThreadWait::EndTurn => {
                        output.wait = Some(ToolWait::Dormant);
                        Ok(json!({"next":"end_turn"}))
                    }
                }
            }
            Operation::Cancel => {
                let Target { id } = args(arguments)?;
                if id == scope {
                    return Err(Error::Denied(
                        "use the thread's Stop control to cancel its current turn".into(),
                    ));
                }
                self.host()?.authorize_dispatch(id, input.mode).await?;
                output.dispatch = Some(ThreadDispatch {
                    target: id,
                    text: String::new(),
                    handoff: None,
                    artifacts: Vec::new(),
                    action: ThreadDispatchAction::Cancel,
                    kind: octoii_core::agent::ThreadDispatchKind::Message,
                    notify_on_settle: false,
                });
                Ok(json!({"scope_id":hex::encode(id.0),"status":"queued"}))
            }
            Operation::Profiles => {
                args::<Empty>(arguments)?;
                self.host()?.profiles().await
            }
            Operation::SubmitOutput => {
                let StructuredOutput { output: result } = args(arguments)?;
                if serde_json::to_vec(&result)?.len() > 24 * 1024 {
                    return Err(Error::invalid("structured output exceeds 24 KiB"));
                }
                output.thread_output = Some(ThreadOutput { value: result });
                Ok(json!({"status":"submitted"}))
            }
        }
    }

    async fn send(
        &self,
        mode: Mode,
        arguments: Value,
        output: &mut ToolEffectOutput,
    ) -> Result<Value> {
        let Send {
            scope_id,
            message,
            artifact_ids,
        } = args(arguments)?;
        if message.trim().is_empty() || message.len() > 16 * 1024 || artifact_ids.len() > 32 {
            return Err(Error::invalid(
                "thread message requires text up to 16 KiB and at most 32 artifacts",
            ));
        }
        self.host()?.authorize_dispatch(scope_id, mode).await?;
        let snapshot = self.storage.snapshot().await?;
        for artifact_id in &artifact_ids {
            let manifest: ArtifactManifest = snapshot
                .record(&artifact_key(artifact_id))
                .await?
                .filter(|manifest: &ArtifactManifest| manifest.id == *artifact_id)
                .ok_or(Error::Missing("artifact"))?;
            if manifest.files.is_empty() {
                return Err(Error::Missing("artifact files"));
            }
        }
        signal_thread(output, scope_id, message);
        if let Some(dispatch) = output.dispatch.as_mut() {
            dispatch.artifacts = artifact_ids;
        }
        Ok(json!({ "scope_id": hex::encode(scope_id.0), "status": "queued" }))
    }
}

pub(crate) fn signal_thread(output: &mut ToolEffectOutput, target: ScopeId, text: String) {
    output.dispatch = Some(ThreadDispatch {
        target,
        text,
        handoff: None,
        artifacts: Vec::new(),
        action: ThreadDispatchAction::Message,
        kind: octoii_core::agent::ThreadDispatchKind::Message,
        notify_on_settle: false,
    });
}

pub(crate) fn register(
    registrar: &mut Registrar,
    storage: Rc<dyn Storage>,
    host: Option<Rc<dyn ThreadHost>>,
) -> std::result::Result<(), String> {
    let mut operations = vec![Operation::Read, Operation::SubmitOutput];
    if host.is_some() {
        operations.extend([
            Operation::List,
            Operation::Send,
            Operation::Search,
            Operation::Move,
            Operation::Fork,
            Operation::MergeBack,
            Operation::Wait,
            Operation::Cancel,
            Operation::Profiles,
        ]);
    }
    for operation in operations {
        registrar.system_tool(Rc::new(ThreadTool {
            operation,
            storage: storage.clone(),
            host: host.clone(),
        }))?;
    }
    Ok(())
}
