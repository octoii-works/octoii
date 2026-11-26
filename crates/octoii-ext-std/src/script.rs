//! JS is stepped without performing I/O. Inner calls return to AgentMachine's
//! durable permission/review/approval path before any tool can execute.
use crate::{Error, Result, Session, Storage, args};
use octoii_core::{
    agent::{AgentState, ScriptCall, ScriptState, ScriptYield},
    declarations::{Exposure, ToolDeclaration, search},
    schema::{Audience, STATE},
};
use octoii_script::{Host, Limits, Progress, Script, Search, Settlement};
use serde::Deserialize;
use serde_json::{Value, json};
use siphon_sandbox::Executor;

#[derive(Debug)]
struct Catalog(Vec<ToolDeclaration>);
impl Search for Catalog {
    fn search(&self, query: &str, limit: usize) -> String {
        json!(search(&self.0, query, Some(limit))).to_string()
    }
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Execute {
    code: String,
}

impl<E: Executor<Process: Send, PtyControl: Send>, S: Storage> Session<'_, E, S> {
    pub(super) async fn execute(&mut self, arguments: Value) -> Result<Value> {
        let agent: AgentState = self.storage.record(STATE).await?.unwrap_or_default();
        let state = match agent.active_script_state {
            Some(state) if state.outer.call.id == self.input.call.id => state,
            Some(_) => return Err(Error::invalid("another script is active in this thread")),
            None => {
                let input: Execute = args(arguments)?;
                if input.code.len() > 24 * 1024 {
                    return Err(Error::invalid(
                        "execute code exceeds its 24 KiB checkpoint budget",
                    ));
                }
                let mut catalog = crate::declarations();
                catalog.extend(self.runtime.mcp_declarations().iter().cloned());
                let bytes = serde_json::to_vec(&catalog)?;
                if bytes.len() > 8 * 1024 * 1024 {
                    return Err(Error::invalid("MCP catalogue exceeds its snapshot budget"));
                }
                let catalog = self.save_blob(&bytes).await?;
                let mut outer = self.input.clone();
                outer.call.arguments = Value::Null;
                ScriptState {
                    source: input.code,
                    seed: u64::from_le_bytes(self.effect_id.0[..8].try_into().unwrap()),
                    began_ms: self.now_ms as i64,
                    now_ms: self.now_ms as i64,
                    settled: vec![],
                    catalog,
                    outer,
                    pending: Default::default(),
                }
            }
        };
        let bytes = self
            .storage
            .load_blob(&state.catalog, 0, 8 * 1024 * 1024)
            .await?;
        let catalog = Catalog(serde_json::from_slice(&bytes)?);
        let functions = catalog
            .0
            .iter()
            .filter(|tool| tool.exposure != Exposure::Direct)
            .filter(|tool| {
                self.audience != Audience::Explorer
                    || matches!(
                        tool.name.as_str(),
                        "read"
                            | "glob"
                            | "grep"
                            | "web_fetch"
                            | "web_search"
                            | "skills"
                            | "memory"
                            | "view"
                            | "thread"
                    )
            })
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>();
        let host = Host {
            namespace: "tools",
            functions: &functions,
            limits: Limits::default(),
            seed: state.seed,
            search: Some(&catalog),
        };
        let (mut script, mut progress) = Script::start(&state.source, &host, state.began_ms);
        for settled in &state.settled {
            let json = settled.outcome.as_ref().map(Value::to_string);
            let outcome = json.as_ref().map(String::as_str).map_err(|e| e.as_str());
            progress = script
                .settle(
                    &[Settlement {
                        id: settled.call_id,
                        outcome,
                    }],
                    settled.time_ms,
                )
                .map_err(Error::external)?;
        }
        match progress {
            Progress::Waiting(calls) => {
                if calls.len() > 32 {
                    return Err(Error::invalid(
                        "execute supports at most 32 concurrent tool calls",
                    ));
                }
                if serde_json::to_vec(&state)?.len() > 24 * 1024 {
                    return Err(Error::invalid(
                        "execute exhausted its durable checkpoint budget",
                    ));
                }
                let calls = calls
                    .into_iter()
                    .map(|call| {
                        Ok(ScriptCall {
                            id: call.id,
                            function: call.function,
                            arguments: serde_json::from_str(&call.arguments)?,
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                drop(script);
                let yielded = ScriptYield { state, calls };
                if serde_json::to_vec(&yielded)?.len() > 48 * 1024 {
                    return Err(Error::invalid(
                        "execute call batch exceeds the durable payload budget",
                    ));
                }
                self.output.script = Some(yielded);
                Ok(Value::Null)
            }
            Progress::Returned(returned) => Ok(
                json!({"return":returned.map(|s| serde_json::from_str::<Value>(&s)).transpose()?,"text":script.output(),"images":script.images().into_iter().map(|s| serde_json::from_str::<Value>(&s)).collect::<std::result::Result<Vec<_>,_>>()?}),
            ),
            Progress::Threw(thrown) => Err(Error::external(format!(
                "{}: {}\n{}",
                thrown.name, thrown.message, thrown.stack
            ))),
            Progress::OutOfSteps => Err(Error::invalid("execute exhausted its step budget")),
        }
    }
}
