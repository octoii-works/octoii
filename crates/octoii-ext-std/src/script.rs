//! Execute runs deterministic JavaScript and yields calls to AgentMachine for authorization.
use std::{collections::BTreeMap, rc::Rc};

use bytes::Bytes;

use octoii_core::{
    agent::{
        Invocation, ScriptCall, ScriptCheckpoint, ScriptYield, SettledBatch, ThreadEvent,
        ToolEffectInput, ToolEffectOutput, script_key,
    },
    declarations::{ToolCaller, ToolDeclaration, ToolExposure, ToolInvocation, search},
    extension::{LocalFuture, Registrar, Tool},
    permissions::{Effect, ToolAccess},
    schema::{Audience, event_key},
};
use octoii_script::{Call, Host, Limits, Progress, Script, Search, Settlement};
use serde::Deserialize;
use serde_json::{Value, json};
use siphon_db::BlobCap;
use siphon_durable::EffectId;

use crate::{
    Error, Result, args,
    storage::{BlobStager, StagedBlobs, Storage, StorageSnapshot},
    tool_error,
    tool_schema::{native, object, text},
};

const MAX_CATALOG_BYTES: usize = 8 * 1024 * 1024;
const MAX_PENDING_CALLS: usize = 32;
const MAX_EFFECT_BYTES: usize = 48 * 1024;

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
}

pub(crate) struct ExecuteRegistration {
    storage: Rc<dyn Storage>,
    blobs: Rc<BlobStager>,
    clock: Rc<dyn Fn() -> u64>,
}

impl ExecuteRegistration {
    pub(crate) fn new(
        storage: Rc<dyn Storage>,
        blobs: Rc<BlobStager>,
        clock: Rc<dyn Fn() -> u64>,
    ) -> Self {
        Self {
            storage,
            blobs,
            clock,
        }
    }
    pub(crate) fn register(self, registrar: &mut Registrar) -> std::result::Result<(), String> {
        let catalogs = [ToolCaller::OctoiiNative, ToolCaller::ExternalHarness].map(|caller| {
            [Audience::Root, Audience::Working, Audience::Explorer].map(|audience| {
                Catalog(
                    registrar
                        .tool_declarations(caller, audience)
                        .filter(|tool| tool.invocation.permits(Invocation::Script))
                        .cloned()
                        .collect(),
                )
            })
        });
        registrar.system_tool(Rc::new(ExecuteTool {
            catalogs,
            storage: self.storage,
            blobs: self.blobs,
            clock: self.clock,
        }))
    }
}

struct ExecuteTool {
    catalogs: [[Catalog; 3]; 2],
    storage: Rc<dyn Storage>,
    blobs: Rc<BlobStager>,
    clock: Rc<dyn Fn() -> u64>,
}

impl Tool for ExecuteTool {
    fn declaration(&self) -> ToolDeclaration {
        native(
            "execute",
            ToolExposure::Platform,
            ToolInvocation::Direct,
            "Execute deterministic async JavaScript with tools.*, search(query, limit?), text(), image() and console.log(). Inner calls obey the thread's permissions.",
            object(json!({"code":text()}), &["code"]),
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
        id: EffectId,
        input: ToolEffectInput,
    ) -> LocalFuture<'a, ToolEffectOutput> {
        Box::pin(async move { Ok(self.run(id, input).await.unwrap_or_else(tool_error)) })
    }
}

impl ExecuteTool {
    async fn run(&self, id: EffectId, input: ToolEffectInput) -> Result<ToolEffectOutput> {
        let storage = self.storage.snapshot().await?;
        let outer_id = input.call.id;
        let checkpoint: Option<ScriptCheckpoint> = storage.record(&script_key(&outer_id)).await?;
        let limits = Limits::default();
        let (source, frozen_catalog, seed, began_ms) = match &checkpoint {
            Some(checkpoint) => {
                let source =
                    load_bounded(storage.as_ref(), &checkpoint.source, limits.memory_max).await?;
                let catalog =
                    load_bounded(storage.as_ref(), &checkpoint.catalog, MAX_CATALOG_BYTES).await?;
                (
                    source,
                    Some(Catalog(serde_json::from_slice(&catalog)?)),
                    checkpoint.seed,
                    checkpoint.began_ms,
                )
            }
            None => {
                let source = args::<ExecuteArgs>(input.call.arguments)?.code;
                if source.len() > limits.memory_max {
                    return Err(Error::invalid(
                        "execute source exceeds the script memory budget",
                    ));
                }
                let seed =
                    u64::from_le_bytes(id.0[..8].try_into().expect("effect ID has 16 bytes"));
                (Bytes::from(source), None, seed, (self.clock)() as i64)
            }
        };
        let catalog = frozen_catalog
            .as_ref()
            .unwrap_or_else(|| self.catalog(input.caller, input.audience));
        let functions = catalog
            .0
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>();
        let host = Host {
            namespace: "tools",
            functions: &functions,
            limits,
            seed,
            search: Some(catalog),
        };
        let source = str::from_utf8(&source).map_err(Error::external)?;
        let (mut script, progress) = Script::start(source, &host, began_ms);
        let batches = checkpoint
            .as_ref()
            .map_or(&[][..], |c| c.batches.as_slice());
        let (progress, pending) =
            replay(storage.as_ref(), &outer_id, &mut script, progress, batches).await?;

        match progress {
            Progress::Waiting(_) => {
                if pending.is_empty() {
                    return Err(Error::invalid(
                        "execute is waiting without pending tool calls",
                    ));
                }
                if pending.len() > MAX_PENDING_CALLS {
                    return Err(Error::invalid(
                        "execute supports at most 32 concurrent tool calls",
                    ));
                }
                let calls = pending
                    .into_values()
                    .map(|call| {
                        Ok(ScriptCall {
                            id: call.id,
                            function: call.function,
                            arguments: serde_json::from_str(&call.arguments)?,
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                drop(script);
                let mut staged = StagedBlobs::default();
                let checkpoint = if checkpoint.is_none() {
                    let bytes = serde_json::to_vec(&catalog.0)?;
                    if bytes.len() > MAX_CATALOG_BYTES {
                        return Err(Error::invalid("tool catalog exceeds its snapshot budget"));
                    }
                    let (catalog, catalog_pin) = storage.save_blob(&bytes).await?;
                    let (source, source_pin) = storage.save_blob(source.as_bytes()).await?;
                    staged.retain(catalog.clone(), catalog_pin);
                    staged.retain(source.clone(), source_pin);
                    Some(ScriptCheckpoint {
                        source,
                        catalog,
                        seed,
                        began_ms,
                        batches: Vec::new(),
                    })
                } else {
                    None
                };
                let output = ToolEffectOutput {
                    script: Some(ScriptYield { checkpoint, calls }),
                    ..Default::default()
                };
                if serde_json::to_vec(&output)?.len() >= MAX_EFFECT_BYTES {
                    return Err(Error::invalid(
                        "execute call batch exceeds the durable payload budget",
                    ));
                }
                self.blobs.retain(staged);
                Ok(output)
            }
            Progress::Returned(returned) => {
                let returned = returned
                    .map(|json| serde_json::from_str::<Value>(&json))
                    .transpose()?;
                let images = script
                    .images()
                    .into_iter()
                    .map(|json| serde_json::from_str::<Value>(&json))
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(ToolEffectOutput {
                    result: json!({"return":returned,"text":script.output(),"images":images}),
                    ..Default::default()
                })
            }
            Progress::Threw(thrown) => Err(Error::external(format!(
                "{}: {}\n{}",
                thrown.name, thrown.message, thrown.stack
            ))),
            Progress::OutOfSteps => Err(Error::invalid("execute exhausted its step budget")),
        }
    }

    fn catalog(&self, caller: ToolCaller, audience: Audience) -> &Catalog {
        let caller = match caller {
            ToolCaller::OctoiiNative => 0,
            ToolCaller::ExternalHarness => 1,
        };
        let index = match audience {
            Audience::Root => 0,
            Audience::Working => 1,
            Audience::Explorer => 2,
        };
        &self.catalogs[caller][index]
    }
}

async fn replay(
    storage: &dyn StorageSnapshot,
    outer_id: &str,
    script: &mut Script<'_>,
    mut progress: Progress,
    batches: &[SettledBatch],
) -> Result<(Progress, BTreeMap<u32, Call>)> {
    let mut pending = BTreeMap::new();
    track_calls(&mut pending, &mut progress);
    for batch in batches {
        let mut outcomes = Vec::with_capacity(batch.settlements.len());
        for settled in &batch.settlements {
            let event = storage.record(&event_key(settled.result_seq)).await?;
            let Some(ThreadEvent::ScriptToolResult {
                outer_call_id,
                output,
                is_error,
                ..
            }) = event
            else {
                return Err(Error::invalid(
                    "script settlement is missing its canonical result",
                ));
            };
            if outer_call_id != outer_id || pending.remove(&settled.call_id).is_none() {
                return Err(Error::invalid(
                    "script settlement does not identify a pending call",
                ));
            }
            let outcome = if is_error {
                Err(output
                    .get("error")
                    .or_else(|| output.get("message"))
                    .and_then(Value::as_str)
                    .map_or_else(|| output.to_string(), str::to_owned))
            } else {
                Ok(output.to_string())
            };
            outcomes.push((settled.call_id, outcome));
        }
        let settlements = outcomes
            .iter()
            .map(|(id, outcome)| Settlement {
                id: *id,
                outcome: outcome.as_ref().map(String::as_str).map_err(String::as_str),
            })
            .collect::<Vec<_>>();
        progress = script
            .settle(&settlements, batch.time_ms)
            .map_err(Error::external)?;
        track_calls(&mut pending, &mut progress);
    }
    Ok((progress, pending))
}

fn track_calls(pending: &mut BTreeMap<u32, Call>, progress: &mut Progress) {
    // QuickJS reports only the calls emitted in this step.
    if let Progress::Waiting(calls) = progress {
        pending.extend(calls.drain(..).map(|call| (call.id, call)));
    }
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
