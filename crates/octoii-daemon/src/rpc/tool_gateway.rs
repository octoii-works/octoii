use std::{
    path::PathBuf,
    rc::{Rc, Weak},
};

use octoii_core::{
    declarations::{ToolDeclaration, ToolExposure, ToolInvocation, ToolSource},
    peer::{PeerChange, PeerReply},
    {
        CallerPrincipal, Cascade, GateError, Operation, ProcHost, ProcInstance, ProcRef,
        ProcTarget, SessionId, SpawnRequest, Syscall, SyscallReply, WaitMode,
    },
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
    "browser.open",
    "browser.observe",
    "browser.act",
    "browser.close",
    "browser.list",
    "proc.spawn",
    "proc.send",
    "proc.wait",
    "proc.read",
    "proc.stop",
    "peer.list",
    "peer.status",
    "peer.request",
    "memory.request",
    "schedule.request",
    "script.edit",
    "session.list",
    "session.read",
    "view.open",
];

pub(crate) fn declaration() -> ToolDeclaration {
    ToolDeclaration {
        name: "execute".into(),
        description: "Run bounded JavaScript using tools.proc.spawn, tools.proc.send, tools.proc.wait, tools.proc.read, tools.proc.stop, tools.browser.open, tools.browser.observe, tools.browser.act, tools.browser.close, tools.browser.list, tools.session.list, tools.session.read, tools.peer.list, tools.peer.status, tools.peer.request, tools.memory.request, tools.schedule.request, tools.script.edit and tools.view.open({title, content: {kind: 'scene', packet}}). Scene publication takes octara.scene/1 JSON text and requires the current Proc's artifact write grant.".into(),
        input_schema: json!({"type":"object","properties":{"code":{"type":"string"}},"required":["code"],"additionalProperties":false}),
        output_schema: json!({"type":"object","properties":{"value":{},"console":{"type":"array","items":{"type":"string"}}},"required":["value","console"]}),
        exposure: ToolExposure::Platform,
        invocation: ToolInvocation::Direct,
        source: ToolSource::Native,
    }
}

#[derive(Clone)]
pub(crate) struct ToolGateway {
    pub(super) state: Weak<Mutex<State>>,
    pub(super) principal: CallerPrincipal,
    pub(super) socket: PathBuf,
    pub(super) clock: HostClock,
}

impl ToolGateway {
    pub(crate) async fn execute(&self, code: &str) -> Result<Value> {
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
                    let results = futures_util::future::join_all(calls.iter().map(|call| async {
                        match Box::pin(self.invoke(&state, owner, &call.function, &call.arguments))
                            .await
                        {
                            Ok(json) => self
                                .bound_result(&state, owner, json)
                                .await
                                .map_err(|error| error.to_string()),
                            Err(octoii_client::rpc::RpcError::Gate(error)) => {
                                Err(serde_json::to_string(&error)
                                    .unwrap_or_else(|_| error.to_string()))
                            }
                            Err(error) => Err(error.to_string()),
                        }
                    }))
                    .await;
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
                    state.lock().await.kernel.authorize(
                        &self.principal,
                        Operation::ReadProc(owner),
                        self.clock.now_ms(),
                    )?;
                    let value = serde_json::from_str::<Value>(result).map_err(host_error)?;
                    let output = json!({"value": value, "console": script.output()});
                    let encoded = output.to_string();
                    if encoded.len() <= MAX_RESULT {
                        return Ok(output);
                    }
                    let pointer = self.bound_result(&state, owner, encoded).await?;
                    let pointer = serde_json::from_str::<Value>(&pointer).map_err(host_error)?;
                    return Ok(json!({"value": pointer, "console": []}));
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

    async fn bound_result(
        &self,
        state: &Rc<Mutex<State>>,
        owner: ProcInstance,
        encoded: String,
    ) -> Result<String> {
        if encoded.len() <= MAX_RESULT {
            return Ok(encoded);
        }
        let state = state.lock().await;
        state.kernel.authorize(
            &self.principal,
            Operation::ReadProc(owner),
            self.clock.now_ms(),
        )?;
        let record = state.kernel.proc(owner)?;
        let artifact = state.store.save_tool_artifact(record, &encoded).await?;
        Ok(json!({"artifact": artifact}).to_string())
    }

    async fn invoke(
        &self,
        state: &Rc<Mutex<State>>,
        owner: ProcInstance,
        function: &str,
        args: &str,
    ) -> Result<String> {
        let now_ms = self.clock.now_ms();
        state
            .lock()
            .await
            .kernel
            .authorize(&self.principal, Operation::ReadProc(owner), now_ms)?;
        if let Some(method) = function.strip_prefix("browser.") {
            let args: Value = serde_json::from_str(args).map_err(host_error)?;
            let request = serde_json::from_value(Value::Object(serde_json::Map::from_iter([(
                method.to_string(),
                args,
            )])))
            .map_err(host_error)?;
            let manager = state
                .lock()
                .await
                .manager
                .upgrade()
                .ok_or_else(super::browser_unavailable)?;
            let result = Box::pin(manager.browser_request(&self.principal, request)).await?;
            return serde_json::to_string(&result).map_err(host_error);
        }
        if function == "view.open" {
            return state
                .lock()
                .await
                .publish_scene(&self.principal, args, now_ms)
                .await;
        }
        if matches!(function, "peer.list" | "peer.status" | "peer.request") {
            let state = state.lock().await;
            let reply = match function {
                "peer.request" => {
                    let change: PeerChange = serde_json::from_str(args).map_err(host_error)?;
                    state.agent_peer(&self.principal, change, now_ms).await?
                }
                _ => {
                    state
                        .kernel
                        .authorize(&self.principal, Operation::ReadPeers, now_ms)?;
                    let mut profiles = state.host_profiles().await?;
                    if function == "peer.status" {
                        #[derive(Deserialize)]
                        #[serde(deny_unknown_fields)]
                        struct Target {
                            host: Option<String>,
                        }
                        let selected: Target = serde_json::from_str(args).map_err(host_error)?;
                        let id = match selected
                            .host
                            .as_deref()
                            .map(str::parse::<ProcHost>)
                            .transpose()?
                        {
                            Some(ProcHost::Id(host)) => host,
                            Some(ProcHost::Name(name)) => state
                                .host_directory
                                .resolve(&name)
                                .map_err(|_| GateError::UnknownHost)?,
                            None => state.kernel.host(),
                        };
                        profiles.retain(|item| item.host_id == id);
                        if profiles.is_empty() {
                            return Err(GateError::UnknownHost.into());
                        }
                    }
                    SyscallReply::Peer(PeerReply::Hosts(profiles))
                }
            };
            return serde_json::to_string(&reply).map_err(host_error);
        }
        if matches!(
            function,
            "memory.request" | "schedule.request" | "script.edit"
        ) {
            let mut state = state.lock().await;
            let reply = match function {
                "memory.request" => {
                    let request: octoii_core::memory::MemoryRequest =
                        serde_json::from_str(args).map_err(host_error)?;
                    SyscallReply::Memory(state.memory(&self.principal, request, now_ms).await?)
                }
                "schedule.request" => {
                    let request: octoii_core::schedule::ScheduleRequest =
                        serde_json::from_str(args).map_err(host_error)?;
                    state
                        .schedule_command(&self.principal, request, now_ms)
                        .await?
                }
                _ => {
                    #[derive(Deserialize)]
                    #[serde(deny_unknown_fields)]
                    struct Edit {
                        path: String,
                        contents: Option<String>,
                    }
                    let edit: Edit = serde_json::from_str(args).map_err(host_error)?;
                    state
                        .request_script_edit(&self.principal, edit.path, edit.contents, now_ms)
                        .await?
                }
            };
            return serde_json::to_string(&reply).map_err(host_error);
        }
        let syscall = to_syscall(
            function,
            args,
            self.principal.proc_claims().map(|claims| claims.session),
        )?;
        let reply = match syscall {
            Syscall::Send {
                target,
                text,
                artifacts,
                fresh,
                wait,
            } => {
                super::operations::send(
                    state,
                    &self.principal,
                    target,
                    &text,
                    &artifacts,
                    (fresh, wait),
                    self.clock.clone(),
                )
                .await?
            }
            Syscall::Wait {
                targets,
                mode,
                timeout_ms,
            } => {
                super::operations::wait(
                    state,
                    &self.principal,
                    &targets,
                    mode,
                    timeout_ms,
                    self.clock.clone(),
                )
                .await?
            }
            Syscall::Read {
                target,
                since,
                history_lines,
            } => {
                let mut state = state.lock().await;
                let instance =
                    state.resolve(&self.principal, &target, Operation::ReadProc, now_ms)?;
                state
                    .read(&self.principal, instance, since, history_lines, now_ms)
                    .await?
            }
            syscall => {
                Box::pin(
                    state
                        .lock()
                        .await
                        .call(&self.principal, syscall, &self.socket, now_ms),
                )
                .await?
            }
        };
        serde_json::to_string(&reply).map_err(host_error)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Target {
    target: String,
    #[serde(default)]
    cascade: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Read {
    target: String,
    since: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Spawn {
    spec: SpawnRequest,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Send {
    target: String,
    text: String,
    #[serde(default)]
    artifacts: Vec<String>,
    #[serde(default)]
    fresh: bool,
    #[serde(default)]
    wait: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Wait {
    targets: Vec<String>,
    #[serde(default)]
    any: bool,
    timeout_ms: Option<u64>,
}

fn to_syscall(
    function: &str,
    args: &str,
    session: Option<SessionId>,
) -> std::result::Result<Syscall, GateError> {
    let invalid = |_| GateError::InvalidRequest("invalid tool arguments".into());
    match function {
        "proc.spawn" => {
            let args: Spawn = serde_json::from_str(args).map_err(invalid)?;
            Ok(Syscall::Spawn {
                session: session.ok_or(GateError::Unauthorized)?,
                spec: args.spec,
            })
        }
        "proc.send" => {
            let args: Send = serde_json::from_str(args).map_err(invalid)?;
            Ok(Syscall::Send {
                target: ProcTarget::Ref(args.target.parse()?),
                text: args.text,
                artifacts: args.artifacts,
                fresh: args.fresh,
                wait: args.wait,
            })
        }
        "proc.wait" => {
            let args: Wait = serde_json::from_str(args).map_err(invalid)?;
            Ok(Syscall::Wait {
                targets: args
                    .targets
                    .iter()
                    .map(|target| target.parse::<ProcRef>())
                    .collect::<std::result::Result<_, _>>()?,
                mode: if args.any {
                    WaitMode::Any
                } else {
                    WaitMode::All
                },
                timeout_ms: args.timeout_ms,
            })
        }
        "proc.read" => {
            let args: Read = serde_json::from_str(args).map_err(invalid)?;
            Ok(Syscall::Read {
                target: args.target.parse()?,
                since: args.since,
                history_lines: 0,
            })
        }
        "proc.stop" => {
            let args: Target = serde_json::from_str(args).map_err(invalid)?;
            Ok(Syscall::Stop {
                target: args.target.parse()?,
                cascade: if args.cascade {
                    Cascade::All
                } else {
                    Cascade::No
                },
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
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct SessionAddress {
                session: String,
            }
            let args: SessionAddress = serde_json::from_str(args).map_err(invalid)?;
            let session = args
                .session
                .parse()
                .map_err(|_| GateError::UnknownSession)?;
            Ok(Syscall::SessionRead { session })
        }
        _ => Err(GateError::Unauthorized),
    }
}
