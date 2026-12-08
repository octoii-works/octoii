//! Builtin tool metadata and its conversion to the canonical Syscall.

use octoii_core::{Capability, GateError, ProcHost, SessionId};
use octoii_protocol::{
    orchestration::{ProcReadRequest, ProcSendRequest, ProcSpawnRequest, ProcStopRequest},
    peer::PeerRequest,
    syscall::{SessionSearch, Syscall},
    tools::{CallerMask, ToolDescriptor, ToolSource},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::exec::session_search::SEARCH_TOOL;

pub(super) fn descriptors() -> Vec<ToolDescriptor> {
    use Capability::*;
    let text = || json!({"type":"string"});
    let id = || json!({"type":"string","description":"Session identifier"});
    let (target, artifact) = orchestration_schema();
    let artifacts =
        json!({"type":"array","items":artifact,"maxItems":octoii_core::MAX_MAILBOX_ARTIFACTS});
    let entries = [
        (
            "proc.spawn",
            "Start an Agent Proc from a task brief in the selected Session",
            Some(Spawn),
            json!({
                "brief":object(json!({"text":text(),"artifacts":artifacts}), &["text"]),
                "profile":text(),"model":text(),"driver":driver_schema(),
                "isolation":{"oneOf":[{"const":"Shared"},object(json!({
                    "Worktree":object(json!({"base_ref":text()}), &[])
                }), &["Worktree"])]},
                "context":context_schema(),
                "budget":object(json!({
                    "max_concurrent_children":{"type":"integer","minimum":0},
                    "max_depth":{"type":"integer","minimum":0,"maximum":3},
                    "max_total_spawns":{"type":"integer","minimum":0},
                    "max_turns":{"type":"integer","minimum":0},
                    "max_cost_micros":{"type":"integer","minimum":0},
                    "idle_ttl_secs":{"type":"integer","minimum":0}
                }), &[]),
                "access_mode":{"enum":["ReadOnly","Ask","Auto","Full"]},"name":text(),
            }),
            &["brief"][..],
        ),
        (
            "proc.send",
            "Send an attributed message to a structured Proc Mailbox",
            Some(SendInput),
            json!({"target":target,"body":text(),"artifacts":artifacts,"steer":{"type":"boolean"}}),
            &["target", "body"][..],
        ),
        (
            "proc.read",
            "Read Proc state, output, artifacts and optional Mailbox",
            Some(ReadProcess),
            json!({"target":target,"include_mailbox":{"type":"boolean"},"tail_lines":{"type":"integer","minimum":0,"maximum":200}}),
            &["target"][..],
        ),
        (
            "proc.stop",
            "Stop an authorized Proc or cascade through its authorized subtree",
            Some(KillProcess),
            json!({"target":target,"cascade":{"type":"boolean"},"reason":text()}),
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
        (
            SEARCH_TOOL,
            "Search committed user and assistant messages in authorized Sessions",
            Some(ReadSession),
            json!({"query":text(),"session_id":id(),"workspace_id":text(),"limit":{"type":"integer","minimum":1,"maximum":30,"default":10}}),
            &["query"][..],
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
        output_schema: if name == SEARCH_TOOL {
            object(json!({"matches":{"type":"array","items":object(json!({
                "session_id":id(), "proc_id":text(), "seq":{"type":"integer"},
                "role":{"enum":["user","assistant"]}, "timestamp_ms":{"type":["integer","null"]}, "snippet":text(),
            }), &["session_id","proc_id","seq","role","timestamp_ms","snippet"])}}), &["matches"])
        } else { json!({}) },
    }).collect()
}

fn object(properties: Value, required: &[&str]) -> Value {
    json!({"type":"object","properties":properties,"required":required,"additionalProperties":false})
}

fn proc_ref_schema() -> Value {
    object(
        json!({
            "host":{"oneOf":[{"type":"null"},object(json!({"Id":{"type":"string"}}), &["Id"]),object(json!({"Name":{"type":"string"}}), &["Name"])]},
            "handle":{"type":"string"}
        }),
        &["handle"],
    )
}

fn orchestration_schema() -> (Value, Value) {
    let target = json!({"oneOf":[
        object(json!({"Exact":object(json!({
            "proc_id":{"type":"string"},"instance_gen":{"type":"integer","minimum":1}
        }), &["proc_id","instance_gen"])}), &["Exact"]),
        object(json!({"Ref":proc_ref_schema()}), &["Ref"])
    ]});
    let artifact = object(
        json!({
            "title":{"type":"string"},
            "session_id":{"type":"string"},
            "content":object(json!({
                "origin":{"type":"string"},
                "digest":{"type":"array","items":{"type":"integer","minimum":0,"maximum":255},"minItems":32,"maxItems":32},
                "size":{"type":"integer","minimum":1}
            }), &["origin","digest","size"])
        }),
        &["title", "session_id", "content"],
    );
    (target, artifact)
}

fn driver_schema() -> Value {
    json!({"oneOf":[
        {"const":"Builtin"},
        object(json!({"Acp":object(json!({"extension_id":{"type":"string"}}), &["extension_id"])}), &["Acp"]),
        object(json!({"Direct":object(json!({"provider":{"enum":["Codex","Claude"]}}), &["provider"])}), &["Direct"]),
        object(json!({"Pty":object(json!({"agent":{"type":"string"}}), &[])}), &["Pty"])
    ]})
}

fn context_schema() -> Value {
    let from = proc_ref_schema();
    json!({"oneOf":[
        {"const":"Fresh"},
        object(json!({"Resume":object(json!({"from":from}), &["from"])}), &["Resume"]),
        object(json!({"Fork":object(json!({"from":from,"at_seq":{"type":"integer","minimum":0}}), &["from"])}), &["Fork"]),
        object(json!({"Handoff":object(json!({"from":from,"include_artifacts":{"type":"boolean"}}), &["from","include_artifacts"])}), &["Handoff"])
    ]})
}

pub(super) fn to_syscall(
    function: &str,
    args: &str,
    session: Option<SessionId>,
) -> std::result::Result<Syscall, GateError> {
    let invalid = |_| GateError::InvalidRequest("invalid tool arguments".into());
    match function {
        "proc.spawn" => {
            let request: ProcSpawnRequest = serde_json::from_str(args).map_err(invalid)?;
            let session = session.ok_or(GateError::Unauthorized)?;
            request
                .validate_for_session(session)
                .map_err(invalid_shape)?;
            Ok(Syscall::OrchestrationSpawn {
                session,
                request: Box::new(request),
            })
        }
        "proc.send" => {
            let request: ProcSendRequest = serde_json::from_str(args).map_err(invalid)?;
            request.validate().map_err(invalid_shape)?;
            Ok(Syscall::MailboxSend(request))
        }
        "proc.read" => {
            let request: ProcReadRequest = serde_json::from_str(args).map_err(invalid)?;
            request.validate().map_err(invalid_shape)?;
            Ok(Syscall::MailboxRead(request))
        }
        "proc.stop" => {
            let request: ProcStopRequest = serde_json::from_str(args).map_err(invalid)?;
            request.validate().map_err(invalid_shape)?;
            Ok(Syscall::OrchestrationStop(request))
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
        SEARCH_TOOL => {
            let mut request: SessionSearch = serde_json::from_str(args).map_err(invalid)?;
            request.session_id = request.session_id.or(session);
            Ok(Syscall::SessionSearch(request))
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

fn invalid_shape(error: octoii_protocol::orchestration::OrchestrationError) -> GateError {
    GateError::InvalidRequest(error.to_string())
}
