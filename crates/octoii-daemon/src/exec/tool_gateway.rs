use octoii_runtime::HostClock;
use octoii_script::{Host, Limits, Progress, Script};
use serde::Deserialize;
use serde_json::{Value, json};
use {
    octoii_core::declarations::{ToolDeclaration, ToolExposure, ToolInvocation, ToolSource},
    octoii_core::{
        CallerPrincipal, Cascade, GateError, ProcHost, ProcRef, ProcTarget, SessionId,
        SpawnRequest, WaitMode,
    },
    octoii_protocol::peer::PeerRequest,
    octoii_protocol::syscall::{Syscall, SyscallReply},
};

use super::{
    Result,
    command_dispatch::{CommandSender, ExecRouter},
    host_error,
};
use crate::automation::worker_pool::{ScriptSettlement, WorkerPool};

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
    router: ExecRouter,
    clock: HostClock,
    workers: WorkerPool,
}

impl ToolGateway {
    pub(super) fn new(
        sender: Option<CommandSender>,
        caller: CallerPrincipal,
        clock: HostClock,
        workers: WorkerPool,
    ) -> Self {
        Self {
            router: ExecRouter::new(sender, caller),
            clock,
            workers,
        }
    }

    pub(crate) async fn execute(&self, code: &str) -> Result<Value> {
        self.router.check_owner().await?;
        if code.is_empty() || code.len() > MAX_SOURCE {
            return Err(GateError::InvalidRequest(
                "script is empty or exceeds its input budget".into(),
            )
            .into());
        }
        let now = || self.clock.now_ms().try_into().unwrap_or(i64::MAX);
        let source = code.to_owned();
        let start_time = now();
        let (mut script, mut update) = self
            .workers
            .start_script(move || {
                Script::start(
                    &source,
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
                    start_time,
                )
            })
            .await
            .map_err(host_error)?;
        let mut call_count = 0;
        loop {
            match update.progress {
                Progress::Waiting(calls) if !calls.is_empty() => {
                    call_count += calls.len();
                    if call_count > MAX_CALLS {
                        return Err(GateError::InvalidRequest(
                            "script exceeded its tool call budget".into(),
                        )
                        .into());
                    }
                    let results = futures_util::future::join_all(calls.iter().map(|call| async {
                        match Box::pin(self.invoke(&call.function, &call.arguments)).await {
                            Ok(json) => self
                                .bound_result(json)
                                .await
                                .map_err(|error| error.to_string()),
                            Err(crate::error::DaemonError::Gate(error)) => {
                                Err(serde_json::to_string(&error)
                                    .unwrap_or_else(|_| error.to_string()))
                            }
                            Err(error) => Err(error.to_string()),
                        }
                    }))
                    .await;
                    let settlements = calls
                        .into_iter()
                        .zip(results)
                        .map(|(call, result)| ScriptSettlement {
                            id: call.id,
                            result,
                        })
                        .collect();
                    (script, update) = script
                        .settle(settlements, now())
                        .await
                        .map_err(host_error)?;
                }
                Progress::Returned(result) => {
                    drop(script);
                    let result = result.as_deref().unwrap_or("null");
                    self.router.check_owner().await?;
                    let value = serde_json::from_str::<Value>(result).map_err(host_error)?;
                    let output = json!({"value": value, "console": update.console});
                    let encoded = output.to_string();
                    if encoded.len() <= MAX_RESULT {
                        return Ok(output);
                    }
                    let pointer = self.bound_result(encoded).await?;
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

    async fn bound_result(&self, encoded: String) -> Result<String> {
        if encoded.len() <= MAX_RESULT {
            return Ok(encoded);
        }
        let artifact = self.router.save_output(encoded).await?;
        Ok(json!({ "artifact": artifact }).to_string())
    }

    async fn invoke(&self, function: &str, args: &str) -> Result<String> {
        self.router.check_owner().await?;
        if let Some(method) = function.strip_prefix("browser.") {
            let args: Value = serde_json::from_str(args).map_err(host_error)?;
            let request = serde_json::from_value(Value::Object(serde_json::Map::from_iter([(
                method.to_string(),
                args,
            )])))
            .map_err(host_error)?;
            let SyscallReply::Browser(reply) =
                self.router.call(Syscall::Browser { request }).await?
            else {
                return Err(GateError::InvalidTransition.into());
            };
            return serde_json::to_string(&reply).map_err(host_error);
        }
        if function == "view.open" {
            return self.router.view_open(args.into()).await;
        }
        let syscall = match function {
            "peer.list" => Syscall::Peer {
                request: PeerRequest::List,
            },
            "peer.status" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Target {
                    host: Option<String>,
                }
                let selected: Target = serde_json::from_str(args).map_err(host_error)?;
                let host = selected
                    .host
                    .as_deref()
                    .map(str::parse::<ProcHost>)
                    .transpose()?;
                Syscall::Peer {
                    request: PeerRequest::Status { host },
                }
            }
            "peer.request" => Syscall::Peer {
                request: PeerRequest::Change(serde_json::from_str(args).map_err(host_error)?),
            },
            "memory.request" => Syscall::Memory {
                request: serde_json::from_str(args).map_err(host_error)?,
            },
            "schedule.request" => Syscall::Schedule {
                request: serde_json::from_str(args).map_err(host_error)?,
            },
            "script.edit" => {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Edit {
                    path: String,
                    contents: Option<String>,
                }
                let edit: Edit = serde_json::from_str(args).map_err(host_error)?;
                Syscall::ScriptEdit {
                    path: edit.path,
                    contents: edit.contents,
                }
            }
            _ => {
                return serde_json::to_string(&self.dispatch_proc_tool(function, args).await?)
                    .map_err(host_error);
            }
        };
        let reply = self.router.call(syscall).await?;
        serde_json::to_string(&reply).map_err(host_error)
    }

    pub(super) async fn dispatch_proc_tool(
        &self,
        function: &str,
        args: &str,
    ) -> Result<SyscallReply> {
        let syscall = to_syscall(
            function,
            args,
            self.router
                .caller()
                .proc_claims()
                .map(|claims| claims.session),
        )?;
        self.router.call(syscall).await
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
