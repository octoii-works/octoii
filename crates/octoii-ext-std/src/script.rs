//! Execute runs deterministic JavaScript and yields calls to AgentMachine for authorization.
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};

use bytes::Bytes;

use octoii_core::proc_kernel::DispatchId;
use octoii_core::{
    agent::{
        Invocation, MAX_CODE_MODE_SOURCE, MAX_SCRIPT_HISTORY_BATCHES, ScriptAction, ScriptCall,
        ScriptCheckpoint, ScriptEntry, ScriptHistory, ScriptLanguage, ScriptModule, ScriptProgram,
        ScriptProgressEvent, ScriptState, ScriptYield, SettledBatch, ThreadEvent, ToolEffectInput,
        ToolEffectOutput, script_call_id, script_key,
    },
    declarations::{
        SECRET_REF_FORMAT, ToolCaller, ToolDeclaration, ToolExposure, ToolInvocation,
        script_signature, search,
    },
    extension::{LocalFuture, Registrar, Tool},
    permissions::{Effect, ToolAccess},
    schema::Audience,
};
use octoii_script::{
    EntryPoint, Host, Limits, ModuleCatalog, Progress, RunOptions, Script, Search, Settlement,
    SettlementOutcome, SourceFormat, Thrown,
};
use serde::Deserialize;
use serde_json::{Value, json};
use siphon_db::BlobCap;

use crate::{
    Error, Result, args,
    storage::{BlobStager, StagedBlobs, Storage, StorageSnapshot},
    tool_error,
    tool_schema::{native, object, text},
};

const MAX_CATALOG_BYTES: usize = 8 * 1024 * 1024;
const MAX_PENDING_CALLS: usize = 32;
const MAX_EFFECT_BYTES: usize = 48 * 1024;
const MAX_MODULES: usize = 32;
const MAX_MODULE_BYTES: usize = 16 * 1024 * 1024;
const MAX_RESIDENT: usize = 16;

#[derive(Debug)]
struct Catalog(Vec<ToolDeclaration>);

impl Search for Catalog {
    fn search(&self, query: &str, limit: usize) -> String {
        json!(search(&self.0, query, Some(limit))).to_string()
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ExecuteArgs {
    code: String,
    language: Option<ScriptLanguage>,
    #[serde(default)]
    entry: ScriptEntry,
    #[serde(default)]
    modules: Vec<ScriptModule>,
    #[serde(default, deserialize_with = "parse_initial_state")]
    state: ScriptState,
}

fn parse_initial_state<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<ScriptState, D::Error> {
    Value::deserialize(deserializer).map(ScriptState::Json)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ScriptStepping {
    ColdReplay,
    #[default]
    Resident,
}

#[derive(Default)]
pub struct ScriptResidency {
    active: RefCell<BTreeMap<String, Resident>>,
    #[cfg(test)]
    pub(crate) hot_steps: std::cell::Cell<u32>,
}

impl ScriptResidency {
    pub fn has_resident(&self) -> bool {
        !self.active.borrow().is_empty()
    }

    /// Discard the prepared session's VMs after Stop or lease loss.
    pub fn stop(&self) {
        self.active.borrow_mut().clear();
    }
}

struct Resident {
    vm: Script<'static>,
    catalog: Rc<Catalog>,
    pending: BTreeMap<u32, String>,
    cancelled: Vec<u32>,
    generation: u32,
    began_ms: i64,
    history: ScriptHistory,
}

impl Drop for Resident {
    fn drop(&mut self) {
        self.vm.abort();
    }
}

pub(crate) struct ExecuteRegistration {
    storage: Rc<dyn Storage>,
    blobs: Rc<BlobStager>,
    clock: Rc<dyn Fn() -> u64>,
    residency: Rc<ScriptResidency>,
    stepping: ScriptStepping,
}

impl ExecuteRegistration {
    pub(crate) fn new(
        storage: Rc<dyn Storage>,
        blobs: Rc<BlobStager>,
        clock: Rc<dyn Fn() -> u64>,
        residency: Rc<ScriptResidency>,
        stepping: ScriptStepping,
    ) -> Self {
        Self {
            storage,
            blobs,
            clock,
            residency,
            stepping,
        }
    }
    pub(crate) fn register(self, registrar: &mut Registrar) -> std::result::Result<(), String> {
        let catalogs = [ToolCaller::OctoiiNative, ToolCaller::ExternalHarness].map(|caller| {
            [Audience::Root, Audience::Working, Audience::Explorer].map(|audience| {
                Rc::new(Catalog(
                    registrar
                        .tool_declarations(caller, audience)
                        .filter(|tool| tool.invocation.permits(Invocation::Script))
                        .cloned()
                        .collect(),
                ))
            })
        });
        registrar.system_tool(Rc::new(ExecuteTool {
            catalogs,
            storage: self.storage,
            blobs: self.blobs,
            clock: self.clock,
            residency: self.residency,
            stepping: self.stepping,
        }))
    }
}

struct ExecuteTool {
    catalogs: [[Rc<Catalog>; 3]; 2],
    storage: Rc<dyn Storage>,
    blobs: Rc<BlobStager>,
    clock: Rc<dyn Fn() -> u64>,
    residency: Rc<ScriptResidency>,
    stepping: ScriptStepping,
}

impl Tool for ExecuteTool {
    fn placement(&self) -> octoii_core::extension::ToolPlacement {
        octoii_core::extension::ToolPlacement::Local
    }

    fn declaration(&self) -> ToolDeclaration {
        native(
            "execute",
            ToolExposure::Platform,
            ToolInvocation::Direct,
            "Execute deterministic JavaScript or erasable TypeScript with tools.*, search(), progress(), continue_as_new(), text() and image().",
            object(
                json!({
                    "code": text(),
                    "language": {"enum":["javascript","typescript"]},
                    "entry": {"enum":["async_body","module"]},
                    "modules": {"type":"array", "maxItems": MAX_MODULES, "items": {"type":"object"}},
                    "state": {}
                }),
                &["code"],
            ),
        )
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::All
    }

    fn effect(&self, _: &Value) -> std::result::Result<Effect, String> {
        Ok(Effect::Reads)
    }

    fn exec<'a>(
        &'a self,
        _id: DispatchId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput> {
        Box::pin(async move {
            Ok(self
                .run(input)
                .await
                .unwrap_or_else(|error| ToolEffectOutput {
                    script: Some(ScriptYield {
                        checkpoint: None,
                        action: ScriptAction::Complete,
                        progress: Vec::new(),
                        cancelled: Vec::new(),
                    }),
                    ..tool_error(error)
                }))
        })
    }
}

impl ExecuteTool {
    async fn run(&self, input: ToolEffectInput) -> Result<ToolEffectOutput> {
        let storage = self.storage.snapshot().await?;
        let outer_id = input.call.id;
        let checkpoint = if input.call.arguments.is_null() {
            Some(
                storage
                    .record::<ScriptCheckpoint>(&script_key(&outer_id))
                    .await?
                    .ok_or_else(|| Error::invalid("script resume has no checkpoint"))?,
            )
        } else {
            None
        };
        let cached = self.residency.active.borrow_mut().remove(&outer_id);
        let limits = Limits::default();
        let (mut resident, progress, initial) = if let Some(checkpoint) = &checkpoint {
            let (resident, progress) = match cached {
                Some(mut resident) if resident.accepts(checkpoint) => {
                    #[cfg(test)]
                    self.residency
                        .hot_steps
                        .set(self.residency.hot_steps.get() + 1);
                    let batch = load_batch(
                        storage.as_ref(),
                        &outer_id,
                        checkpoint.generation,
                        checkpoint
                            .history
                            .latest
                            .expect("successor checkpoint has a batch"),
                    )
                    .await?;
                    if batch.previous != resident.history.latest {
                        return Err(Error::invalid(
                            "script settlement chain changed before its hot step",
                        ));
                    }
                    let progress = resident
                        .advance(storage.as_ref(), &outer_id, &batch.batch)
                        .await?;
                    resident.history = checkpoint.history;
                    (resident, progress)
                }
                _ => {
                    self.restore(storage.as_ref(), &outer_id, checkpoint, limits)
                        .await?
                }
            };
            (resident, progress, None)
        } else {
            let args = args::<ExecuteArgs>(input.call.arguments)?;
            if args.code.is_empty() || args.code.len() > MAX_CODE_MODE_SOURCE {
                return Err(Error::invalid(
                    "execute source must contain 1 to 32000 UTF-8 bytes",
                ));
            }
            let program = ScriptProgram {
                language: args.language.unwrap_or_else(|| {
                    if args
                        .code
                        .lines()
                        .next()
                        .is_some_and(|line| line.trim() == "// @typescript")
                    {
                        ScriptLanguage::TypeScript
                    } else {
                        ScriptLanguage::JavaScript
                    }
                }),
                entry: args.entry,
                modules: args.modules,
            };
            let mut seed = blake3::Hasher::new_derive_key("octoii/v4/script invocation seed");
            seed.update(&self.storage.scope_id().0);
            seed.update(outer_id.as_bytes());
            let seed = u64::from_le_bytes(
                *seed
                    .finalize()
                    .as_bytes()
                    .first_chunk()
                    .expect("seed is 32 bytes"),
            );
            let began_ms = i64::try_from((self.clock)()).unwrap_or(i64::MAX);
            let catalog = self.catalog(input.caller, input.audience);
            let modules = load_modules(storage.as_ref(), &program).await?;
            let (resident, progress) = start(
                catalog,
                modules,
                limits,
                Launch {
                    source: &args.code,
                    program: &program,
                    state: &args.state,
                    seed,
                    began_ms,
                    generation: 0,
                    call_base: 0,
                },
            );
            (
                resident,
                progress,
                Some(Initial {
                    source: args.code,
                    program,
                    seed,
                    state: args.state,
                }),
            )
        };

        let mut step = resident.take_step(progress)?;
        if step.is_error
            && let Some(checkpoint) = &checkpoint
        {
            let report = committed_calls(storage.as_ref(), &outer_id, checkpoint).await?;
            if let Some(result) = step.result.as_object_mut() {
                result.insert("completed_calls".into(), Value::Array(report.completed));
                result.insert("unresolved_calls".into(), Value::Array(report.unresolved));
            }
        }
        let wait = matches!(step.action, ScriptAction::Wait(_));
        let terminal = matches!(step.action, ScriptAction::Complete);
        let mut staged = StagedBlobs::default();
        let checkpoint = match initial {
            Some(initial) if !terminal => {
                let bytes = serde_json::to_vec(&resident.catalog.0)?;
                if bytes.len() > MAX_CATALOG_BYTES {
                    return Err(Error::invalid("tool catalog exceeds its snapshot budget"));
                }
                let (catalog, catalog_pin) = storage.save_blob(&bytes).await?;
                let (source, source_pin) = storage.save_blob(initial.source.as_bytes()).await?;
                staged.retain(catalog.clone(), catalog_pin);
                staged.retain(source.clone(), source_pin);
                Some(ScriptCheckpoint {
                    source,
                    catalog,
                    seed: initial.seed,
                    began_ms: resident.began_ms,
                    program: initial.program,
                    generation: 0,
                    state: initial.state,
                    call_base: 0,
                    history: ScriptHistory::default(),
                })
            }
            _ => None,
        };
        let output = ToolEffectOutput {
            script: Some(ScriptYield {
                checkpoint,
                action: step.action,
                progress: step.progress,
                cancelled: step.cancelled,
            }),
            result: step.result,
            is_error: step.is_error,
            ..Default::default()
        };
        if !terminal && serde_json::to_vec(&output)?.len() >= MAX_EFFECT_BYTES {
            return Err(Error::invalid(
                "execute call batch exceeds the durable payload budget",
            ));
        }
        self.blobs.retain(staged);
        if wait && self.stepping == ScriptStepping::Resident {
            let mut active = self.residency.active.borrow_mut();
            if active.len() < MAX_RESIDENT {
                active.insert(outer_id, resident);
            }
        }
        Ok(output)
    }

    async fn restore(
        &self,
        storage: &dyn StorageSnapshot,
        outer_id: &str,
        checkpoint: &ScriptCheckpoint,
        limits: Limits,
    ) -> Result<(Resident, Progress)> {
        let source = load_bounded(storage, &checkpoint.source, MAX_CODE_MODE_SOURCE).await?;
        let source = str::from_utf8(&source).map_err(Error::external)?;
        let catalog = load_bounded(storage, &checkpoint.catalog, MAX_CATALOG_BYTES).await?;
        let catalog = Rc::new(Catalog(serde_json::from_slice(&catalog)?));
        let modules = load_modules(storage, &checkpoint.program).await?;
        let (mut resident, mut progress) = start(
            catalog,
            modules,
            limits,
            Launch {
                source,
                program: &checkpoint.program,
                state: &checkpoint.state,
                seed: checkpoint.seed,
                began_ms: checkpoint.began_ms,
                generation: checkpoint.generation,
                call_base: checkpoint.call_base,
            },
        );

        for batch in load_history(storage, outer_id, checkpoint).await? {
            if !matches!(progress, Progress::Waiting(_)) {
                return Err(Error::invalid(
                    "script replay ended before its recorded settlement",
                ));
            }
            resident.vm.progress_events();
            resident.cancelled.clear();
            progress = resident.advance(storage, outer_id, &batch).await?;
        }
        resident.history = checkpoint.history;
        Ok((resident, progress))
    }

    fn catalog(&self, caller: ToolCaller, audience: Audience) -> Rc<Catalog> {
        let caller = match caller {
            ToolCaller::OctoiiNative => 0,
            ToolCaller::ExternalHarness => 1,
        };
        let index = match audience {
            Audience::Root => 0,
            Audience::Working => 1,
            Audience::Explorer => 2,
        };
        self.catalogs[caller][index].clone()
    }
}

struct Initial {
    source: String,
    program: ScriptProgram,
    seed: u64,
    state: ScriptState,
}

struct ScriptStep {
    action: ScriptAction,
    progress: Vec<ScriptProgressEvent>,
    cancelled: Vec<u32>,
    result: Value,
    is_error: bool,
}

enum Outcome {
    Value(String),
    Error(String),
    Details(String),
}

impl Outcome {
    fn settlement(&self) -> SettlementOutcome<'_> {
        match self {
            Self::Value(json) => SettlementOutcome::Fulfilled(json),
            Self::Error(message) => SettlementOutcome::Rejected(message),
            Self::Details(details) => SettlementOutcome::RejectedDetails(details),
        }
    }
}

impl Resident {
    fn accepts(&self, checkpoint: &ScriptCheckpoint) -> bool {
        self.generation == checkpoint.generation
            && self.began_ms == checkpoint.began_ms
            && self.history.batches.checked_add(1) == Some(checkpoint.history.batches)
            && checkpoint.history.latest.is_some()
    }

    fn track(&mut self, progress: &Progress) {
        for id in self.vm.cancelled_calls() {
            self.pending.remove(&id);
            self.cancelled.push(id);
        }
        if let Progress::Waiting(calls) = progress {
            self.pending
                .extend(calls.iter().map(|call| (call.id, call.function.clone())));
        }
    }

    async fn advance(
        &mut self,
        storage: &dyn StorageSnapshot,
        outer_id: &str,
        batch: &SettledBatch,
    ) -> Result<Progress> {
        let mut outcomes = Vec::with_capacity(batch.settlements.len());
        for settled in &batch.settlements {
            let event = storage.thread_event(settled.result_seq).await?;
            let Some(ThreadEvent::ScriptToolResult {
                outer_call_id,
                call_id,
                output,
                is_error,
            }) = event
            else {
                return Err(Error::invalid(
                    "script settlement is missing its canonical result",
                ));
            };
            if outer_call_id != outer_id || call_id != script_call_id(outer_id, settled.call_id) {
                return Err(Error::invalid(
                    "script settlement does not identify a pending call",
                ));
            }
            let function = self.pending.remove(&settled.call_id).ok_or_else(|| {
                Error::invalid("script settlement does not identify a pending call")
            })?;
            let code = output.get("code").and_then(Value::as_str);
            let status = output.get("status").and_then(Value::as_str);
            let outcome = if is_error && code == Some("invalid_arguments") {
                let signature = self
                    .catalog
                    .0
                    .iter()
                    .find(|tool| tool.name == function)
                    .map(script_signature);
                Outcome::Details(
                    structured_error(
                        "invalid tool arguments",
                        "invalid_arguments",
                        signature,
                        None,
                        self.vm.call_location(settled.call_id),
                    )
                    .to_string(),
                )
            } else if is_error
                && (code == Some("idempotency_conflict")
                    || matches!(status, Some("unknown" | "in_flight")))
            {
                let message = output
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("tool receipt unavailable");
                let mut error = structured_error(
                    message,
                    code.or(status).unwrap_or("tool_error"),
                    None,
                    None,
                    self.vm.call_location(settled.call_id),
                );
                if let Some(fields) = error.as_object_mut() {
                    for name in ["status", "effect_id"] {
                        if let Some(field) = output.get(name) {
                            fields.insert(name.into(), field.clone());
                        }
                    }
                }
                Outcome::Details(error.to_string())
            } else if is_error {
                Outcome::Error(
                    output
                        .get("error")
                        .or_else(|| output.get("message"))
                        .and_then(Value::as_str)
                        .map_or_else(|| output.to_string(), str::to_owned),
                )
            } else {
                Outcome::Value(output.to_string())
            };
            outcomes.push((settled.call_id, outcome));
        }
        let settlements = outcomes
            .iter()
            .map(|(id, outcome)| Settlement {
                id: *id,
                outcome: outcome.settlement(),
            })
            .collect::<Vec<_>>();
        let progress = self
            .vm
            .settle(&settlements, batch.time_ms)
            .map_err(Error::external)?;
        self.track(&progress);
        Ok(progress)
    }

    fn take_step(&mut self, progress: Progress) -> Result<ScriptStep> {
        let mut step = ScriptStep {
            action: ScriptAction::Complete,
            progress: self
                .vm
                .progress_events()
                .into_iter()
                .map(|e| {
                    let mut data = serde_json::from_str(&e.json)?;
                    redact_progress(&mut data);
                    Ok(ScriptProgressEvent { id: e.id, data })
                })
                .collect::<Result<_>>()?,
            cancelled: std::mem::take(&mut self.cancelled),
            result: Value::Null,
            is_error: false,
        };
        match progress {
            Progress::Waiting(calls) => {
                if self.pending.len() > MAX_PENDING_CALLS {
                    return Err(Error::invalid(
                        "execute supports at most 32 concurrent tool calls",
                    ));
                }
                if self.pending.is_empty() {
                    return Err(Error::invalid(
                        "execute is waiting without pending tool calls",
                    ));
                }
                let mut requested = Vec::with_capacity(calls.len());
                for call in calls {
                    let arguments = serde_json::from_str(&call.arguments)?;
                    let Some(tool) = self
                        .catalog
                        .0
                        .iter()
                        .find(|tool| tool.name == call.function)
                    else {
                        return Err(Error::invalid("script call has no frozen declaration"));
                    };
                    if let Err(message) = credential_arguments(&arguments, &tool.input_schema) {
                        step.is_error = true;
                        step.result = structured_error(
                            message,
                            "invalid_arguments",
                            Some(script_signature(tool)),
                            None,
                            self.vm.call_location(call.id),
                        );
                        return Ok(step);
                    }
                    requested.push(ScriptCall {
                        id: call.id,
                        function: call.function,
                        arguments,
                    });
                }
                step.action = ScriptAction::Wait(requested);
            }
            Progress::Continued(state) => {
                step.action = ScriptAction::Continue {
                    state: serde_json::from_str(&state)?,
                    call_cursor: self.vm.call_cursor(),
                };
            }
            Progress::Returned(returned) => {
                let returned = returned
                    .as_deref()
                    .map(serde_json::from_str::<Value>)
                    .transpose()?;
                let images = self
                    .vm
                    .images()
                    .into_iter()
                    .map(|value| serde_json::from_str::<Value>(&value))
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                step.result = json!({"return":returned, "text":self.vm.output(), "images":images});
            }
            Progress::Threw(thrown) => {
                step.is_error = true;
                step.result = self.error(thrown);
            }
            Progress::OutOfSteps | Progress::Aborted => {
                step.is_error = true;
                step.result = if progress == Progress::Aborted {
                    structured_error("execute was aborted", "aborted", None, None, None)
                } else {
                    structured_error(
                        "execute exhausted its step budget",
                        "step_limit",
                        None,
                        None,
                        None,
                    )
                };
            }
        }
        Ok(step)
    }

    fn error(&self, thrown: Thrown) -> Value {
        if let Some(details) = thrown.tool_error.as_deref()
            && let Ok(details) = serde_json::from_str(details)
        {
            return details;
        }
        let location = script_location(&thrown.stack);
        if thrown.name == "UnknownToolError" {
            let (_, hint) = nearest_tool(&self.catalog.0, &thrown.message);
            return structured_error(
                "tool path unavailable",
                "unknown_tool",
                hint.map(script_signature),
                hint.map(|tool| tool.name.as_str()),
                location,
            );
        }
        let code = if thrown.name == "SyntaxError" {
            "syntax_error"
        } else {
            "script_error"
        };
        structured_error(&thrown.message, code, None, None, location)
    }
}

struct BatchEntry {
    previous: Option<u64>,
    batch: SettledBatch,
}

async fn load_batch(
    storage: &dyn StorageSnapshot,
    outer_id: &str,
    generation: u32,
    seq: u64,
) -> Result<BatchEntry> {
    let event = storage.thread_event(seq).await?;
    let Some(ThreadEvent::ScriptSettlementBatch {
        outer_call_id,
        generation: saved_generation,
        previous,
        batch,
    }) = event
    else {
        return Err(Error::invalid(
            "script checkpoint is missing its settlement batch",
        ));
    };
    if outer_call_id != outer_id
        || saved_generation != generation
        || previous.is_some_and(|previous| previous >= seq)
    {
        return Err(Error::invalid(
            "script settlement chain has an invalid identity",
        ));
    }
    Ok(BatchEntry { previous, batch })
}

async fn load_history(
    storage: &dyn StorageSnapshot,
    outer_id: &str,
    checkpoint: &ScriptCheckpoint,
) -> Result<Vec<SettledBatch>> {
    if checkpoint.history.batches > MAX_SCRIPT_HISTORY_BATCHES {
        return Err(Error::invalid("script history exceeds its replay budget"));
    }
    let mut cursor = checkpoint.history.latest;
    let mut batches = Vec::new();
    for _ in 0..checkpoint.history.batches {
        let seq = cursor.ok_or_else(|| Error::invalid("script settlement chain is incomplete"))?;
        let entry = load_batch(storage, outer_id, checkpoint.generation, seq).await?;
        cursor = entry.previous;
        batches.push(entry.batch);
    }
    if cursor.is_some() {
        return Err(Error::invalid(
            "script settlement chain exceeds its recorded length",
        ));
    }
    batches.reverse();
    Ok(batches)
}

#[derive(Default)]
struct CallReport {
    completed: Vec<Value>,
    unresolved: Vec<Value>,
}

async fn committed_calls(
    storage: &dyn StorageSnapshot,
    outer_id: &str,
    checkpoint: &ScriptCheckpoint,
) -> Result<CallReport> {
    let mut report = CallReport::default();
    for batch in load_history(storage, outer_id, checkpoint).await? {
        for settled in batch.settlements {
            let Some(ThreadEvent::ScriptToolResult {
                outer_call_id,
                call_id,
                output,
                is_error,
            }) = storage.thread_event(settled.result_seq).await?
            else {
                return Err(Error::invalid(
                    "script report is missing its canonical result",
                ));
            };
            if outer_call_id != outer_id || call_id != script_call_id(outer_id, settled.call_id) {
                return Err(Error::invalid(
                    "script report result has an invalid identity",
                ));
            }
            let status = output.get("status").and_then(Value::as_str);
            let mut artifacts = std::collections::BTreeSet::new();
            collect_artifact_ids(&output, &mut artifacts);
            let item = json!({
                "call_id": call_id,
                "receipt": {"event_seq": settled.result_seq},
                "status": status.filter(|value| matches!(*value, "unknown" | "in_flight"))
                    .unwrap_or(if is_error { "error" } else { "completed" }),
                "artifact_ids": artifacts,
            });
            if matches!(status, Some("unknown" | "in_flight")) {
                report.unresolved.push(item);
            } else {
                report.completed.push(item);
            }
        }
    }
    Ok(report)
}

fn collect_artifact_ids<'a>(value: &'a Value, ids: &mut std::collections::BTreeSet<&'a str>) {
    match value {
        Value::Object(fields) => {
            if let Some(id) = fields.get("artifact_id").and_then(Value::as_str) {
                ids.insert(id);
            }
            for child in fields.values() {
                collect_artifact_ids(child, ids);
            }
        }
        Value::Array(children) => {
            for child in children {
                collect_artifact_ids(child, ids);
            }
        }
        Value::String(text) => {
            if let Some((id, _)) = text
                .strip_prefix("artifact:")
                .and_then(|path| path.split_once('/'))
            {
                ids.insert(id);
            }
        }
        _ => {}
    }
}

fn redact_progress(value: &mut Value) {
    match value {
        Value::String(text) if text.contains("secret:") => *text = "[SecretRef]".into(),
        Value::Array(items) => items.iter_mut().for_each(redact_progress),
        Value::Object(fields) => {
            fields.retain(|key, _| !key.contains("secret:"));
            fields.values_mut().for_each(redact_progress);
        }
        _ => {}
    }
}

struct Launch<'a> {
    source: &'a str,
    program: &'a ScriptProgram,
    state: &'a ScriptState,
    seed: u64,
    began_ms: i64,
    generation: u32,
    call_base: u32,
}

fn start(
    catalog: Rc<Catalog>,
    modules: Rc<ModuleCatalog>,
    limits: Limits,
    launch: Launch<'_>,
) -> (Resident, Progress) {
    let Launch {
        source,
        program,
        state,
        seed,
        began_ms,
        generation,
        call_base,
    } = launch;
    let functions = catalog
        .0
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<Vec<_>>();
    let host = Host {
        namespace: "tools",
        functions: &functions,
        limits,
        seed: seed ^ u64::from(generation),
        search: None,
    };
    let state = state.as_json().map(Value::to_string);
    let options = RunOptions {
        format: source_format(program.language),
        entry: match program.entry {
            ScriptEntry::AsyncBody => EntryPoint::AsyncBody,
            ScriptEntry::Module => EntryPoint::Module,
        },
        modules: Some(modules),
        state: state.as_deref(),
        call_base,
    };
    let (vm, progress) = Script::start_resident(source, &host, catalog.clone(), options, began_ms);
    let mut resident = Resident {
        vm,
        catalog,
        pending: BTreeMap::new(),
        generation,
        began_ms,
        history: ScriptHistory::default(),
        cancelled: Vec::new(),
    };
    resident.track(&progress);
    (resident, progress)
}

fn source_format(language: ScriptLanguage) -> SourceFormat {
    match language {
        ScriptLanguage::JavaScript => SourceFormat::JavaScript,
        ScriptLanguage::TypeScript => SourceFormat::TypeScript,
    }
}

async fn load_modules(
    storage: &dyn StorageSnapshot,
    program: &ScriptProgram,
) -> Result<Rc<ModuleCatalog>> {
    if program.modules.len() > MAX_MODULES {
        return Err(Error::invalid(
            "script module catalog exceeds its module limit",
        ));
    }
    let mut modules = ModuleCatalog::default();
    let mut budget = MAX_MODULE_BYTES;
    for entry in &program.modules {
        let source = load_bounded(storage, &entry.source, budget).await?;
        budget -= source.len();
        let source = str::from_utf8(&source).map_err(Error::external)?;
        let specifier = modules
            .insert(source, source_format(entry.language))
            .map_err(|e| Error::invalid(e.message))?;
        if specifier != entry.specifier {
            return Err(Error::invalid(
                "script module bytes do not match their pinned identity",
            ));
        }
    }
    Ok(Rc::new(modules))
}

async fn load_bounded(
    storage: &dyn StorageSnapshot,
    blob: &BlobCap,
    limit: usize,
) -> Result<Bytes> {
    let bytes = storage.load_blob(blob, 0, limit + 1).await?;
    if bytes.len() > limit {
        return Err(Error::invalid(
            "script checkpoint blob exceeds its size limit",
        ));
    }
    Ok(bytes)
}

fn structured_error(
    error: &str,
    code: &str,
    expected_signature: Option<String>,
    did_you_mean: Option<&str>,
    location: Option<(u32, u32)>,
) -> Value {
    json!({
        "error": error,
        "code": code,
        "expected_signature": expected_signature,
        "did_you_mean": did_you_mean,
        "line": location.map(|location| location.0),
        "col": location.map(|location| location.1),
    })
}

fn script_location(stack: &str) -> Option<(u32, u32)> {
    stack.lines().find_map(|line| {
        let (_, coordinates) = line.split_once("script.js:")?;
        let (line, col) = coordinates.split_once(':')?;
        Some((line.parse().ok()?, col.trim_end_matches(')').parse().ok()?))
    })
}

fn nearest_tool<'a>(
    catalog: &'a [ToolDeclaration],
    path: &str,
) -> (usize, Option<&'a ToolDeclaration>) {
    let mut fewest = 3;
    let mut closest = None;
    if path.len() <= 256 {
        for tool in catalog {
            let changes = edit_distance(&tool.name, path);
            if changes < fewest {
                fewest = changes;
                closest = Some(tool);
            }
        }
    }
    (fewest, closest)
}

fn edit_distance(left: &str, right: &str) -> usize {
    let mut row = (0..=right.len()).collect::<Vec<_>>();
    for (i, left) in left.bytes().enumerate() {
        let mut previous = row[0];
        row[0] = i + 1;
        for (j, right) in right.bytes().enumerate() {
            let diagonal = previous;
            previous = row[j + 1];
            row[j + 1] = (row[j] + 1)
                .min(previous + 1)
                .min(diagonal + usize::from(left != right));
        }
    }
    row[right.len()]
}

fn credential_arguments(value: &Value, schema: &Value) -> std::result::Result<(), &'static str> {
    fn check(
        value: &Value,
        schema: &Value,
        root: &Value,
        depth: usize,
    ) -> std::result::Result<(), &'static str> {
        if depth > 64 {
            return Err("argument exceeds the credential validation depth");
        }
        if let Some(reference) = schema
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(|reference| reference.strip_prefix('#'))
            && let Some(resolved) = root.pointer(reference)
        {
            return check(value, resolved, root, depth + 1);
        }
        let opaque = value.as_str().is_some_and(|text| {
            text.strip_prefix("secret:").is_some_and(|id| {
                !id.is_empty()
                    && id.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
                    })
            })
        });
        let credential = schema.get("format").and_then(Value::as_str) == Some(SECRET_REF_FORMAT);
        if opaque != credential {
            return Err(if credential {
                "credential input requires an opaque SecretRef"
            } else {
                "SecretRef requires a declared credential input"
            });
        }
        match value {
            Value::Object(fields) => {
                for (name, value) in fields {
                    let member = schema
                        .get("properties")
                        .and_then(|props| props.get(name))
                        .or_else(|| schema.get("additionalProperties"))
                        .unwrap_or(&Value::Null);
                    check(value, member, root, depth + 1)?;
                }
            }
            Value::Array(items) => {
                for value in items {
                    check(
                        value,
                        schema.get("items").unwrap_or(&Value::Null),
                        root,
                        depth + 1,
                    )?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    check(value, schema, schema, 0)
}
