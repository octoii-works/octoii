use std::{path::PathBuf, rc::Weak};

use octoii_core::{
    declarations::{ToolDeclaration, ToolExposure, ToolInvocation, ToolSource},
    proc_kernel::{CallerPrincipal, GateError, Operation, ProcRef, SessionId, Syscall},
};
use octoii_runtime::HostClock;
use octoii_script::{Host, Limits, Progress, Script, Settlement, SettlementOutcome};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;

use super::{Result, State, host_error};

const MAX_SOURCE: usize = 64 * 1024;
const MAX_RESULT: usize = 20_000;
const MAX_CALLS: usize = 32;
const FUNCTIONS: &[&str] = &[
    "proc.get",
    "proc.ls",
    "proc.transcript",
    "session.list",
    "session.read",
    "view.open",
];

pub(in crate::proc_os) fn declaration() -> ToolDeclaration {
    ToolDeclaration {
        name: "execute".into(),
        description: "Run bounded JavaScript using tools.proc.get, tools.proc.ls, tools.proc.transcript, tools.session.list, tools.session.read and tools.view.open({title, content: {kind: 'scene', packet}}). Scene publication takes octara.scene/1 JSON text and requires the current Proc's artifact write grant.".into(),
        input_schema: json!({"type":"object","properties":{"code":{"type":"string"}},"required":["code"],"additionalProperties":false}),
        output_schema: json!({"type":"object","properties":{"value":{},"console":{"type":"array","items":{"type":"string"}}},"required":["value","console"]}),
        exposure: ToolExposure::Platform,
        invocation: ToolInvocation::Direct,
        source: ToolSource::Native,
    }
}

#[derive(Clone)]
pub(in crate::proc_os) struct ToolGateway {
    pub(super) state: Weak<Mutex<State>>,
    pub(super) principal: CallerPrincipal,
    pub(super) socket: PathBuf,
    pub(super) clock: HostClock,
}

impl ToolGateway {
    pub(in crate::proc_os) async fn execute(&self, code: &str) -> Result<Value> {
        let owner = self
            .principal
            .proc_claims()
            .ok_or(GateError::Unauthorized)?
            .instance;
        let state = self.state.upgrade().ok_or(GateError::Stopping)?;
        state.lock().await.kernel.authorize(
            &self.principal,
            Operation::ReadProc(owner),
            self.clock.now_ms(),
        )?;
        if code.is_empty() || code.len() > MAX_SOURCE {
            return Err(GateError::InvalidRequest(
                "script is empty or exceeds its input budget".into(),
            )
            .into());
        }
        let now = || self.clock.now_ms().try_into().unwrap_or(i64::MAX);
        let (mut script, mut progress) = Script::start(
            code,
            &Host {
                namespace: "tools",
                functions: FUNCTIONS,
                limits: Limits {
                    memory_max: 16 << 20,
                    steps_max: 100_000,
                },
                seed: rand::random(),
                search: None,
            },
            now(),
        );
        let mut call_count = 0;
        loop {
            match progress {
                Progress::Waiting(calls) if !calls.is_empty() => {
                    call_count += calls.len();
                    if call_count > MAX_CALLS {
                        return Err(GateError::InvalidRequest(
                            "script exceeded its tool call budget".into(),
                        )
                        .into());
                    }
                    let mut results = Vec::with_capacity(calls.len());
                    for call in &calls {
                        let mut state = state.lock().await;
                        let now_ms = self.clock.now_ms();
                        state.kernel.authorize(
                            &self.principal,
                            Operation::ReadProc(owner),
                            now_ms,
                        )?;
                        let result = if call.function == "view.open" {
                            state
                                .publish_scene(&self.principal, &call.arguments, now_ms)
                                .await
                        } else {
                            match to_syscall(&call.function, &call.arguments) {
                                Ok(syscall) => Box::pin(state.call(
                                    &self.principal,
                                    syscall,
                                    &self.socket,
                                    now_ms,
                                ))
                                .await
                                .and_then(|reply| {
                                    serde_json::to_string(&reply).map_err(host_error)
                                }),
                                Err(error) => Err(error.into()),
                            }
                        };
                        results.push(match result {
                            Ok(json) if json.len() <= MAX_RESULT => Ok(json),
                            Ok(_) => Err("Tool result exceeded its byte budget".into()),
                            Err(error) => Err(error.to_string()),
                        });
                    }
                    let settlements: Vec<_> = calls
                        .iter()
                        .zip(&results)
                        .map(|(call, result)| Settlement {
                            id: call.id,
                            outcome: match result {
                                Ok(json) => SettlementOutcome::Fulfilled(json),
                                Err(message) => SettlementOutcome::Rejected(message),
                            },
                        })
                        .collect();
                    progress = script.settle(&settlements, now()).map_err(host_error)?;
                }
                Progress::Returned(result) => {
                    let result = result.as_deref().unwrap_or("null");
                    if result.len() > MAX_RESULT {
                        return Err(GateError::InvalidRequest(
                            "script result exceeded its byte budget".into(),
                        )
                        .into());
                    }
                    state.lock().await.kernel.authorize(
                        &self.principal,
                        Operation::ReadProc(owner),
                        self.clock.now_ms(),
                    )?;
                    let value = serde_json::from_str::<Value>(result).map_err(host_error)?;
                    let result = json!({"value": value, "console": script.output()});
                    if result.to_string().len() > MAX_RESULT {
                        return Err(GateError::InvalidRequest(
                            "script output exceeded its byte budget".into(),
                        )
                        .into());
                    }
                    return Ok(result);
                }
                Progress::Threw(error) => return Err(GateError::Driver(error.message).into()),
                _ => {
                    return Err(GateError::InvalidRequest(
                        "script did not finish within its budget".into(),
                    )
                    .into());
                }
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    target: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Transcript {
    target: String,
    after: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OptionalSession {
    session: Option<String>,
}

fn to_syscall(function: &str, args: &str) -> std::result::Result<Syscall, GateError> {
    let invalid = |_| GateError::InvalidRequest("invalid tool arguments".into());
    match function {
        "proc.get" => {
            let args: Target = serde_json::from_str(args).map_err(invalid)?;
            Ok(Syscall::Get {
                target: args.target.parse::<ProcRef>()?,
            })
        }
        "proc.ls" => {
            let args: OptionalSession = serde_json::from_str(args).map_err(invalid)?;
            let session = args
                .session
                .map(|id| id.parse::<SessionId>())
                .transpose()
                .map_err(|_| GateError::UnknownSession)?;
            Ok(Syscall::List { session })
        }
        "proc.transcript" => {
            let args: Transcript = serde_json::from_str(args).map_err(invalid)?;
            Ok(Syscall::Transcript {
                target: args.target.parse::<ProcRef>()?,
                after: args.after,
            })
        }
        "session.list" => match serde_json::from_str::<Value>(args).map_err(invalid)? {
            Value::Null => Ok(Syscall::SessionList),
            Value::Object(fields) if fields.is_empty() => Ok(Syscall::SessionList),
            _ => Err(GateError::InvalidRequest(
                "session.list takes no arguments".into(),
            )),
        },
        "session.read" => {
            let args: OptionalSession = serde_json::from_str(args).map_err(invalid)?;
            let session = args
                .session
                .ok_or(GateError::UnknownSession)?
                .parse()
                .map_err(|_| GateError::UnknownSession)?;
            Ok(Syscall::SessionRead { session })
        }
        _ => Err(GateError::Unauthorized),
    }
}
