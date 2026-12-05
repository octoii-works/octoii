use std::{num::NonZeroU64, rc::Rc, time::Duration};

use octoii_core::proc_kernel::DispatchId;
use octoii_core::{
    declarations::{ToolDeclaration, ToolExposure, ToolInvocation},
    driver::DriverBinding,
    extension::{LocalFuture, Registrar, Tool},
    handoff::Handoff,
    permissions::{Effect, Mode, ToolAccess},
    schema::{Audience, artifact_key},
    tool_contract::{
        ThreadChange, ThreadDispatch, ThreadDispatchAction, ThreadDispatchKind, ThreadOutput,
        ToolEffectInput, ToolEffectOutput, ToolWait, WatchDirective, WatchRecord, WatchTrigger,
    },
    view::ArtifactManifest,
};
use octoii_e2ee::ScopeId;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    Error, HandoffProfile, Result, args,
    delegate::{handoff_profile_schema, handoff_schema},
    effect_resource_id,
    storage::ToolStorage,
    tool_schema::{array, integer, native, object, tagged, text, variants},
    with_result,
};

const DEFAULT_WAIT_TIMEOUT_SECONDS: u64 = 120;
const MAX_WAIT_TIMEOUT_SECONDS: u64 = 600;

/// Access to other authorized thread scopes, supplied by the owning node.
#[async_trait::async_trait(?Send)]
pub trait ThreadHost {
    async fn list(&self) -> Result<Value>;
    async fn read(&self, target: ScopeId, limit: usize) -> Result<Value>;
    async fn search(&self, target: Option<ScopeId>, query: &str, limit: usize) -> Result<Value>;
    async fn authorize_wait(&self, target: ScopeId) -> Result<()>;
    async fn wait(
        &self,
        target: ScopeId,
        timeout: Duration,
        after_turn: Option<u64>,
    ) -> Result<ThreadWait>;
    async fn profiles(&self) -> Result<Value>;
    async fn output_for_merge(&self, source: ScopeId, target: ScopeId) -> Result<Value>;

    /// Reject unknown targets and incompatible authority before enqueueing a dispatch.
    /// Returns the target thread's latest completed turn cursor, if any, for race-free `wait`.
    async fn authorize_dispatch(&self, target: ScopeId, caller_mode: Mode) -> Result<Option<u64>>;

    /// Open a child Thread Scope whose metadata links to its parent.
    async fn create_child(
        &self,
        parent: ScopeId,
        effect: DispatchId,
        mode: Mode,
        request: ChildDispatch<'_>,
    ) -> Result<ScopeId>;

    async fn fork(
        &self,
        effect: DispatchId,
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
    GroupMember {
        group_id: &'a str,
        role: &'a str,
    },
}

pub struct ChildDispatch<'a> {
    pub title: &'a str,
    pub audience: Audience,
    pub kind: ChildKind<'a>,
    pub handoff: &'a Handoff,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Empty {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Read {
    #[serde(default, with = "octoii_core::schema::optional_scope_id")]
    id: Option<ScopeId>,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Search {
    #[serde(default, with = "octoii_core::schema::optional_scope_id")]
    id: Option<ScopeId>,
    query: String,
    limit: Option<usize>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Spawn {
    Subagent {
        title: String,
        handoff: Handoff,
        audience: Option<Audience>,
        notify_on_settle: Option<bool>,
        batch_id: Option<String>,
        role: Option<String>,
    },
    Fork {
        from_seq: Option<NonZeroU64>,
        notify_on_settle: Option<bool>,
    },
    GroupMember {
        title: String,
        group_id: String,
        role: String,
        handoff: Handoff,
        audience: Option<Audience>,
        notify_on_settle: Option<bool>,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Send {
    #[serde(with = "octoii_core::schema::scope_id")]
    id: ScopeId,
    message: Option<String>,
    #[serde(default)]
    artifact_ids: Vec<String>,
    notify_on_settle: Option<bool>,
    #[serde(default, with = "octoii_core::schema::optional_scope_id")]
    include_output_from: Option<ScopeId>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wait {
    #[serde(with = "octoii_core::schema::scope_id")]
    id: ScopeId,
    timeout_seconds: Option<u64>,
    after_turn: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    #[serde(with = "octoii_core::schema::scope_id")]
    id: ScopeId,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum RebindTarget {
    Profile {
        profile: HandoffProfile,
    },
    Workspace {
        workspace_id: String,
    },
    Worktree {
        workspace_id: String,
        #[allow(dead_code)]
        branch: Option<String>,
    },
    Host {
        #[allow(dead_code)]
        host: String,
        #[allow(dead_code)]
        workspace_id: Option<String>,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rebind {
    #[serde(default, with = "octoii_core::schema::optional_scope_id")]
    id: Option<ScopeId>,
    target: RebindTarget,
    handoff: Option<Handoff>,
    #[allow(dead_code)]
    carry_dirty: Option<bool>,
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
    Search,
    Spawn,
    Send,
    Wait,
    Cancel,
    Rebind,
    Profiles,
    SubmitOutput,
}

struct ThreadTool {
    operation: Operation,
    storage: Rc<dyn ToolStorage>,
    host: Option<Rc<dyn ThreadHost>>,
}

impl Tool for ThreadTool {
    fn placement(&self) -> octoii_core::extension::ToolPlacement {
        octoii_core::extension::ToolPlacement::Local
    }

    fn declaration(&self) -> ToolDeclaration {
        let thread_id = json!({"type":"string","pattern":"^[a-fA-F0-9]{32}$"});
        let (name, description, schema) = match self.operation {
            Operation::List => (
                "thread.list",
                "List threads you are authorized to read.",
                object(json!({}), &[]),
            ),
            Operation::Read => (
                "thread.read",
                "Read recent messages from an authorized thread.",
                object(json!({"id":thread_id,"limit":integer()}), &[]),
            ),
            Operation::Search => (
                "thread.search",
                "Search the transcripts of authorized threads.",
                object(
                    json!({"id":thread_id,"query":text(),"limit":integer()}),
                    &["query"],
                ),
            ),
            Operation::Spawn => (
                "thread.spawn",
                "Start a subagent, fork, or group member thread.",
                variants(vec![
                    tagged(
                        "kind",
                        "subagent",
                        json!({
                            "title": text(),
                            "handoff": handoff_schema(),
                            "audience": { "enum": ["explorer", "working"] },
                            "notify_on_settle": { "type": "boolean", "default": true },
                            "batch_id": text(),
                            "role": text(),
                        }),
                        &["title", "handoff"],
                    ),
                    tagged(
                        "kind",
                        "fork",
                        json!({
                            "from_seq": { "type": "integer", "minimum": 1 },
                            "notify_on_settle": { "type": "boolean", "default": true },
                        }),
                        &[],
                    ),
                    tagged(
                        "kind",
                        "group_member",
                        json!({
                            "title": text(),
                            "group_id": text(),
                            "role": text(),
                            "handoff": handoff_schema(),
                            "audience": { "enum": ["explorer", "working"] },
                            "notify_on_settle": { "type": "boolean", "default": true },
                        }),
                        &["title", "group_id", "role", "handoff"],
                    ),
                ]),
            ),
            Operation::Send => (
                "thread.send",
                "Send a durable message, optional artifacts, or merged structured output to an authorized thread.",
                object(
                    json!({
                        "id": thread_id,
                        "message": text(),
                        "artifact_ids": array(text()),
                        "notify_on_settle": { "type": "boolean", "default": false },
                        "include_output_from": thread_id,
                    }),
                    &["id"],
                ),
            ),
            Operation::Wait => (
                "thread.wait",
                "Wait up to 600s (default 120s) for an authorized thread to settle; arms a durable watch on timeout.",
                object(
                    json!({
                        "id": thread_id,
                        "timeout_seconds": { "type": "integer", "minimum": 0, "maximum": 600, "default": 120 },
                        "after_turn": integer(),
                    }),
                    &["id"],
                ),
            ),
            Operation::Cancel => (
                "thread.cancel",
                "Request cancellation of an authorized thread.",
                object(json!({"id":thread_id}), &["id"]),
            ),
            Operation::Rebind => (
                "thread.rebind",
                "Rebind this thread to another driver profile, workspace, worktree, or host after the current turn settles.",
                object(
                    json!({
                        "id": thread_id,
                        "target": variants(vec![
                            tagged("kind", "profile", json!({"profile": handoff_profile_schema()}), &["profile"]),
                            tagged("kind", "workspace", json!({"workspace_id": text()}), &["workspace_id"]),
                            tagged("kind", "worktree", json!({"workspace_id": text(), "branch": text()}), &["workspace_id"]),
                            tagged("kind", "host", json!({"host": text(), "workspace_id": text()}), &["host"]),
                        ]),
                        "handoff": handoff_schema(),
                        "carry_dirty": { "type": "boolean", "default": false },
                    }),
                    &["target"],
                ),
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
            Operation::Spawn => args::<Spawn>(arguments).map(|_| Effect::Delegates),
            Operation::Send => args::<Send>(arguments).map(|_| Effect::External),
            Operation::Wait => args::<Wait>(arguments).map(|_| Effect::Reads),
            Operation::Cancel => args::<Target>(arguments).map(|_| Effect::External),
            Operation::Rebind => {
                let rebind: Rebind = args(arguments).map_err(|error| error.to_string())?;
                if let Some(handoff) = &rebind.handoff {
                    handoff.validate().map_err(str::to_owned)?;
                }
                Ok(Effect::External)
            }
            Operation::SubmitOutput => {
                args::<StructuredOutput>(arguments).map(|_| Effect::PublishesOutput)
            }
        }
        .map_err(|error| error.to_string())
    }

    fn exec<'a>(
        &'a self,
        effect: DispatchId,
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
        effect: DispatchId,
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
                let Read { id, limit } = args(arguments)?;
                let limit = limit.unwrap_or(50).clamp(1, 200);
                if let Some(target) = id.filter(|target| *target != scope) {
                    return self.host()?.read(target, limit).await;
                }
                self.storage.snapshot().await?.timeline(limit).await
            }
            Operation::Search => {
                let Search { id, limit, query } = args(arguments)?;
                if query.trim().is_empty() || query.len() > 512 {
                    return Err(Error::invalid(
                        "search query must be nonempty and at most 512 bytes",
                    ));
                }
                self.host()?
                    .search(id, &query, limit.unwrap_or(30).clamp(1, 100))
                    .await
            }
            Operation::Spawn => {
                self.spawn(effect, scope, input.mode, arguments, output)
                    .await
            }
            Operation::Send => self.send(input.mode, arguments, output).await,
            Operation::Wait => self.wait(effect, arguments, output).await,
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
                    kind: ThreadDispatchKind::Message,
                    merge_source: None,
                    notify_on_settle: false,
                });
                Ok(json!({"id":hex::encode(id.0),"status":"queued"}))
            }
            Operation::Rebind => self.rebind(scope, input.mode, arguments, output).await,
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

    async fn spawn(
        &self,
        effect: DispatchId,
        scope: ScopeId,
        mode: Mode,
        arguments: Value,
        output: &mut ToolEffectOutput,
    ) -> Result<Value> {
        let host = self.host()?;
        match args::<Spawn>(arguments)? {
            Spawn::Subagent {
                title,
                handoff,
                audience,
                notify_on_settle,
                batch_id,
                role,
            } => {
                let notify_on_settle = notify_on_settle.unwrap_or(true);
                handoff.validate().map_err(Error::invalid)?;
                validate_title(&title)?;
                let audience = child_audience(audience)?;
                let target = host
                    .create_child(
                        scope,
                        effect,
                        mode,
                        ChildDispatch {
                            title: &title,
                            audience,
                            kind: ChildKind::Subagent {
                                parent_turn: 0,
                                batch_id: batch_id.as_deref(),
                                role: role.as_deref(),
                            },
                            handoff: &handoff,
                        },
                    )
                    .await?;
                signal_thread(output, target, String::new());
                if let Some(dispatch) = output.dispatch.as_mut() {
                    dispatch.kind = ThreadDispatchKind::Delegate;
                    dispatch.handoff = Some(handoff);
                    dispatch.notify_on_settle = notify_on_settle;
                }
                Ok(json!({"id":hex::encode(target.0),"status":"queued"}))
            }
            Spawn::Fork {
                from_seq,
                notify_on_settle,
            } => {
                let notify_on_settle = notify_on_settle.unwrap_or(true);
                let (target, handoff) = host.fork(effect, mode, from_seq).await?;
                signal_thread(output, target, String::new());
                if let Some(dispatch) = output.dispatch.as_mut() {
                    dispatch.kind = ThreadDispatchKind::Fork;
                    dispatch.handoff = Some(handoff);
                    dispatch.notify_on_settle = notify_on_settle;
                }
                Ok(json!({"id":hex::encode(target.0),"status":"queued"}))
            }
            Spawn::GroupMember {
                title,
                group_id,
                role,
                handoff,
                audience,
                notify_on_settle,
            } => {
                let notify_on_settle = notify_on_settle.unwrap_or(true);
                handoff.validate().map_err(Error::invalid)?;
                validate_title(&title)?;
                if group_id.trim().is_empty() || role.trim().is_empty() {
                    return Err(Error::invalid(
                        "group_member spawn requires nonempty group_id and role",
                    ));
                }
                let audience = child_audience(audience)?;
                let target = host
                    .create_child(
                        scope,
                        effect,
                        mode,
                        ChildDispatch {
                            title: &title,
                            audience,
                            kind: ChildKind::GroupMember {
                                group_id: &group_id,
                                role: &role,
                            },
                            handoff: &handoff,
                        },
                    )
                    .await?;
                signal_thread(output, target, String::new());
                if let Some(dispatch) = output.dispatch.as_mut() {
                    dispatch.kind = ThreadDispatchKind::Delegate;
                    dispatch.handoff = Some(handoff);
                    dispatch.notify_on_settle = notify_on_settle;
                }
                Ok(json!({"id":hex::encode(target.0),"status":"queued"}))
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
            id,
            message,
            artifact_ids,
            notify_on_settle,
            include_output_from,
        } = args(arguments)?;
        let host = self.host()?;
        let after_turn = host.authorize_dispatch(id, mode).await?;
        let (text, kind) = if let Some(source_id) = include_output_from {
            let merged = host.output_for_merge(source_id, id).await?;
            let text = match message.filter(|text| !text.trim().is_empty()) {
                Some(prefix) => format!("{prefix}\n\n{merged}"),
                None => merged.to_string(),
            };
            (text, ThreadDispatchKind::MergeBack)
        } else {
            let message = message.unwrap_or_default();
            if message.trim().is_empty() || message.len() > 16 * 1024 {
                return Err(Error::invalid(
                    "thread.send requires a nonempty message up to 16 KiB or include_output_from",
                ));
            }
            (message, ThreadDispatchKind::Message)
        };
        if artifact_ids.len() > 32 {
            return Err(Error::invalid("thread.send supports at most 32 artifacts"));
        }
        if !artifact_ids.is_empty() {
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
        }
        signal_thread(output, id, text);
        if let Some(dispatch) = output.dispatch.as_mut() {
            dispatch.kind = kind;
            dispatch.merge_source = include_output_from;
            dispatch.artifacts = artifact_ids;
            dispatch.notify_on_settle = notify_on_settle.unwrap_or(false);
        }
        Ok(json!({
            "id": hex::encode(id.0),
            "status": "queued",
            "after_turn": after_turn,
        }))
    }

    async fn wait(
        &self,
        effect: DispatchId,
        arguments: Value,
        output: &mut ToolEffectOutput,
    ) -> Result<Value> {
        let Wait {
            id,
            timeout_seconds,
            after_turn,
        } = args(arguments)?;
        let timeout_seconds = timeout_seconds.unwrap_or(DEFAULT_WAIT_TIMEOUT_SECONDS);
        if timeout_seconds > MAX_WAIT_TIMEOUT_SECONDS {
            return Err(Error::invalid("timeout_seconds must be between 0 and 600"));
        }
        match self
            .host()?
            .wait(id, Duration::from_secs(timeout_seconds), after_turn)
            .await?
        {
            ThreadWait::Settled { completed_turn } => Ok(json!({
                "turn_done": true,
                "settled": true,
                "completed_turn": completed_turn,
            })),
            ThreadWait::EndTurn => {
                let watch_id = effect_resource_id("wait", effect);
                let record = WatchRecord::new(
                    watch_id.clone(),
                    WatchTrigger::ThreadSettled {
                        target: id,
                        after_turn,
                    },
                    format!("Wait for thread {}", hex::encode(id.0)),
                );
                output.watches.push(WatchDirective::Register(record));
                output.wait = Some(ToolWait::Dormant);
                Ok(json!({
                    "next": "end_turn",
                    "watching": true,
                    "watch_id": watch_id,
                }))
            }
        }
    }

    async fn rebind(
        &self,
        scope: ScopeId,
        mode: Mode,
        arguments: Value,
        output: &mut ToolEffectOutput,
    ) -> Result<Value> {
        let Rebind {
            id,
            target,
            handoff,
            ..
        } = args(arguments)?;
        let thread = id.unwrap_or(scope);
        let host = self.host()?;
        match target {
            RebindTarget::Profile { profile } => {
                if thread != scope {
                    return Err(Error::Denied(
                        "a thread can rebind only its own driver profile".into(),
                    ));
                }
                let handoff = handoff.ok_or_else(|| {
                    Error::invalid("rebind to profile requires a handoff payload")
                })?;
                handoff.validate().map_err(Error::invalid)?;
                let binding: DriverBinding = host.prepare_handoff(mode, profile, &handoff).await?;
                let result = json!({"binding":binding,"status":"queued_after_turn"});
                output.thread_change = Some(ThreadChange::Driver { binding, handoff });
                Ok(result)
            }
            RebindTarget::Workspace { workspace_id }
            | RebindTarget::Worktree { workspace_id, .. } => {
                host.authorize_move(mode, thread, &workspace_id).await?;
                let result = json!({"workspace_id":workspace_id,"status":"queued_after_turn"});
                output.thread_change = Some(ThreadChange::Workspace { workspace_id });
                Ok(result)
            }
            RebindTarget::Host { .. } => Err(Error::Denied(
                "cross-host thread rebind requires an active remote execution peer".into(),
            )),
        }
    }
}

fn validate_title(title: &str) -> Result<()> {
    if title.trim().is_empty() || title.len() > 512 {
        return Err(Error::invalid(
            "thread spawn requires a title at most 512 bytes",
        ));
    }
    Ok(())
}

fn child_audience(audience: Option<Audience>) -> Result<Audience> {
    let audience = audience.unwrap_or(Audience::Explorer);
    if audience == Audience::Root {
        return Err(Error::Denied(
            "child threads cannot have root audience".to_owned(),
        ));
    }
    Ok(audience)
}

pub(crate) fn signal_thread(output: &mut ToolEffectOutput, target: ScopeId, text: String) {
    output.dispatch = Some(ThreadDispatch {
        target,
        text,
        handoff: None,
        artifacts: Vec::new(),
        action: ThreadDispatchAction::Message,
        kind: ThreadDispatchKind::Message,
        merge_source: None,
        notify_on_settle: false,
    });
}

pub(crate) fn register(
    registrar: &mut Registrar,
    storage: Rc<dyn ToolStorage>,
    host: Option<Rc<dyn ThreadHost>>,
) -> std::result::Result<(), String> {
    let mut operations = vec![Operation::Read, Operation::SubmitOutput];
    if host.is_some() {
        operations.extend([
            Operation::List,
            Operation::Search,
            Operation::Spawn,
            Operation::Send,
            Operation::Wait,
            Operation::Cancel,
            Operation::Rebind,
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
