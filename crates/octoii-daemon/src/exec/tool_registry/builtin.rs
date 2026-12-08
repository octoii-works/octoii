//! Builtin tool metadata and its conversion to the canonical Syscall.

use octoii_core::{
    Capability, Cascade, GateError, ProcHost, ProcRef, ProcTarget, SessionId, SpawnRequest,
    WaitMode,
};
use octoii_protocol::{
    peer::PeerRequest,
    syscall::Syscall,
    tools::{CallerMask, ToolDescriptor, ToolSource},
};
use serde::Deserialize;
use serde_json::{Value, json};

pub(super) fn descriptors() -> Vec<ToolDescriptor> {
    use Capability::*;
    let text = || json!({"type":"string"});
    let id = || json!({"type":"string","description":"Session identifier"});
    let entries = [
        (
            "proc.spawn",
            "Start a process in the selected Session",
            Some(Spawn),
            json!({"spec":{"type":"object"}}),
            &["spec"][..],
        ),
        (
            "proc.send",
            "Send input to an authorized process",
            Some(SendInput),
            json!({"target":text(),"text":text(),"fresh":{"type":"boolean"},"wait":{"type":"boolean"},"artifacts":{"type":"array","items":text()}}),
            &["target", "text"][..],
        ),
        (
            "proc.wait",
            "Wait for processes to become idle or finish",
            Some(ReadProcess),
            json!({"targets":{"type":"array","items":text()},"any":{"type":"boolean"},"timeout_ms":{"type":"integer"}}),
            &["targets"][..],
        ),
        (
            "proc.read",
            "Read output or log entries from a process",
            Some(ReadProcess),
            json!({"target":text(),"since":{"type":"integer"}}),
            &["target"][..],
        ),
        (
            "proc.stop",
            "Stop an authorized process",
            Some(KillProcess),
            json!({"target":text(),"cascade":{"type":"boolean"}}),
            &["target"][..],
        ),
        (
            "peer.list",
            "List enrolled execution peers",
            Some(ReadSession),
            json!({}),
            &[][..],
        ),
        (
            "peer.status",
            "Read execution peer status",
            Some(ReadSession),
            json!({"host":text()}),
            &[][..],
        ),
        (
            "peer.request",
            "Request an authenticated peer change",
            Some(RequestPeerChange),
            json!({}),
            &[][..],
        ),
        (
            "schedule.request",
            "Read or manage a durable Session schedule",
            None,
            json!({}),
            &[][..],
        ),
        (
            "session.list",
            "List visible Sessions",
            Some(ReadSession),
            json!({}),
            &[][..],
        ),
        (
            "session.read",
            "Read an authorized Session",
            Some(ReadSession),
            json!({"session":id()}),
            &["session"][..],
        ),
    ];
    entries.into_iter().map(|(name, description, capability, properties, required)| ToolDescriptor {
        id: name.parse().expect("builtin ID"),
        title: name.into(),
        description: description.into(),
        source: ToolSource::Builtin,
        callers: CallerMask::HUMAN | CallerMask::AGENT,
        required_caps: capability.into_iter().collect(),
        input_schema: json!({"type":"object","properties":properties,"required":required,"additionalProperties": matches!(name, "peer.request" | "schedule.request")}),
        output_schema: json!({}),
    }).collect()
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

pub(super) fn to_syscall(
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

        "peer.list" => Ok(Syscall::Peer {
            request: PeerRequest::List,
        }),
        "peer.status" => {
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct PeerTarget {
                host: Option<String>,
            }
            let target: PeerTarget = serde_json::from_str(args).map_err(invalid)?;
            let host = target
                .host
                .as_deref()
                .map(str::parse::<ProcHost>)
                .transpose()?;
            Ok(Syscall::Peer {
                request: PeerRequest::Status { host },
            })
        }
        "peer.request" => Ok(Syscall::Peer {
            request: PeerRequest::Change(serde_json::from_str(args).map_err(invalid)?),
        }),
        "schedule.request" => Ok(Syscall::Schedule {
            request: serde_json::from_str(args).map_err(invalid)?,
        }),
        _ => Err(GateError::Unauthorized),
    }
}
