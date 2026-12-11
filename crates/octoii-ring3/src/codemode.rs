//! Ring 3 Deterministic QuickJS-ng (`octoii-script`) `CodeMode` durable sandbox
//! and 2-tool MCP compression facade (RFC-0004 §1.2).

use octoii_core::KernelError;
use octoii_script::{Host, Limits, Progress, Script, Settlement, SettlementOutcome};
use serde::{Deserialize, Serialize};

use crate::mcp::{McpError, McpGateway, McpToolSpec, ToolInvoker};

/// Global JS namespace holding all bound `server.tool` functions inside `CodeMode`.
pub const CODEMODE_NAMESPACE: &str = "tools";
/// Hard cap on inline tool output injected into QuickJS; larger outputs spill to an artifact.
pub const MAX_INLINE_TOOL_BYTES: usize = 32 * 1024;
const PREVIEW_BYTES: usize = 1024;

/// Recorded outcome for one settled host call inside a [`CodeModeJournal`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum JournalOutcome {
    Fulfilled(String),
    Rejected(String),
}

/// Deterministic replay log entry binding `(call_index, tool_id, blake3(args_json))`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct JournalEntry {
    pub call_index: usize,
    pub tool_id: String,
    pub args_digest: [u8; 32],
    pub outcome: JournalOutcome,
}

/// Durable journal enabling deterministic suspend/resume across human approvals.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CodeModeJournal {
    pub seed: u64,
    pub time_ms: i64,
    pub settled: Vec<JournalEntry>,
}

impl CodeModeJournal {
    pub fn new(seed: u64, time_ms: i64) -> Self {
        Self {
            seed,
            time_ms,
            settled: Vec::new(),
        }
    }
}

/// Approval request emitted when a script call hits `ToolPolicy::Ask` or `schema_changed`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PendingApproval {
    pub call_index: usize,
    pub tool_id: String,
    pub args_json: String,
    pub args_digest: [u8; 32],
    pub approval_digest_hex: String,
    pub reason: String,
}

/// Result of running or resuming a `CodeMode` JavaScript snippet.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CodeModeOutcome {
    Completed {
        value_json: Option<String>,
        logs: Vec<String>,
        journal: CodeModeJournal,
    },
    Suspended {
        pending: PendingApproval,
        logs: Vec<String>,
        journal: CodeModeJournal,
    },
    Failed {
        error: String,
        logs: Vec<String>,
        journal: CodeModeJournal,
    },
    /// Replay diverged from recorded `(call_index, tool_id, args_digest)` -> maps to `EREV_CONFLICT`.
    DriftConflict {
        call_index: usize,
        expected_tool: String,
        actual_tool: String,
    },
}

impl CodeModeOutcome {
    pub fn into_kernel_error_if_drift(&self) -> Option<KernelError> {
        match self {
            Self::DriftConflict {
                call_index,
                expected_tool,
                actual_tool,
            } => Some(KernelError::erev_conflict(format!(
                "codemode replay drift at call #{call_index}: expected `{expected_tool}`, got `{actual_tool}`"
            ))),
            _ => None,
        }
    }
}

/// Sink for spilling oversized tool responses (`> MAX_INLINE_TOOL_BYTES`) to a Session Artifact.
pub trait ArtifactSpill: Send + Sync {
    fn spill(&self, tool_id: &str, oversized_bytes: &[u8]) -> Result<String, String>;
}

/// Default in-memory/hash-only spill sink when no Session Artifact store is attached.
#[derive(Default)]
pub struct DigestOnlySpill;

impl ArtifactSpill for DigestOnlySpill {
    fn spill(&self, tool_id: &str, oversized_bytes: &[u8]) -> Result<String, String> {
        let hash = blake3::hash(oversized_bytes);
        Ok(format!("artifact://{tool_id}/{}", hash.to_hex()))
    }
}

/// Runs or deterministically replays a JavaScript snippet against `McpGateway`.
///
/// - Frozen `journal.seed` + `journal.time_ms` keep `Date.now()` and `Math.random()` deterministic.
/// - Previously settled calls in `journal.settled` are verified by `(call_index, tool_id, args_digest)`
///   and served directly from cache without re-executing side effects.
/// - Any new call hitting `ToolPolicy::Ask` or `schema_changed` cleanly suspends the VM and returns
///   [`CodeModeOutcome::Suspended`] with the exact [`CodeModeJournal`] needed to resume after approval.
#[allow(clippy::too_many_arguments)]
pub async fn run_codemode(
    source: &str,
    gateway: &McpGateway,
    invoker: &dyn ToolInvoker,
    artifact_spill: &dyn ArtifactSpill,
    limits: Limits,
    mut journal: CodeModeJournal,
    approved_call_index: Option<usize>,
    now_ms: u64,
) -> CodeModeOutcome {
    let registry_snapshot = gateway.snapshot_registry();
    let owned_tool_ids = registry_snapshot.all_tool_ids();
    let fn_refs: Vec<&str> = owned_tool_ids.iter().map(String::as_str).collect();

    let host = Host {
        namespace: CODEMODE_NAMESPACE,
        functions: &fn_refs,
        limits,
        seed: journal.seed,
        search: Some(&registry_snapshot),
    };

    let (mut script, mut progress) = Script::start(source, &host, journal.time_ms);
    let mut call_cursor: usize = 0;

    loop {
        match progress {
            Progress::Returned(value_json) => {
                let logs = script.output();
                return CodeModeOutcome::Completed {
                    value_json,
                    logs,
                    journal,
                };
            }
            Progress::Threw(thrown) => {
                let logs = script.output();
                return CodeModeOutcome::Failed {
                    error: format!("{}: {}", thrown.name, thrown.message),
                    logs,
                    journal,
                };
            }
            Progress::OutOfSteps => {
                let logs = script.output();
                return CodeModeOutcome::Failed {
                    error: "codemode script exceeded step budget".to_string(),
                    logs,
                    journal,
                };
            }
            Progress::Aborted => {
                let logs = script.output();
                return CodeModeOutcome::Failed {
                    error: "codemode script aborted".to_string(),
                    logs,
                    journal,
                };
            }
            Progress::Waiting(calls) => {
                let mut resolved_outcomes: Vec<(u32, JournalOutcome)> =
                    Vec::with_capacity(calls.len());

                for call in calls {
                    let call_index = call_cursor;
                    call_cursor += 1;
                    let args_digest = *blake3::hash(call.arguments.as_bytes()).as_bytes();

                    // Replay path: strictly verify `(call_index, tool_id, args_digest)`.
                    if let Some(recorded) = journal.settled.get(call_index) {
                        if recorded.call_index != call_index
                            || recorded.tool_id != call.function
                            || recorded.args_digest != args_digest
                        {
                            script.abort();
                            return CodeModeOutcome::DriftConflict {
                                call_index,
                                expected_tool: recorded.tool_id.clone(),
                                actual_tool: call.function,
                            };
                        }
                        resolved_outcomes.push((call.id, recorded.outcome.clone()));
                        continue;
                    }

                    // Live path: execute via McpGateway (enforcing policy, rug-pull, circuit, timeout).
                    let bypass_ask = approved_call_index == Some(call_index);
                    match gateway
                        .call_tool(invoker, &call.function, &call.arguments, bypass_ask, now_ms)
                        .await
                    {
                        Ok(raw_json) => {
                            let bounded =
                                bound_tool_output(&call.function, raw_json, artifact_spill);
                            let outcome = JournalOutcome::Fulfilled(bounded);
                            journal.settled.push(JournalEntry {
                                call_index,
                                tool_id: call.function,
                                args_digest,
                                outcome: outcome.clone(),
                            });
                            resolved_outcomes.push((call.id, outcome));
                        }
                        Err(McpError::NeedsApproval {
                            tool_id,
                            reason,
                            digest_hex,
                        }) => {
                            script.abort();
                            let logs = script.output();
                            return CodeModeOutcome::Suspended {
                                pending: PendingApproval {
                                    call_index,
                                    tool_id,
                                    args_json: call.arguments,
                                    args_digest,
                                    approval_digest_hex: digest_hex,
                                    reason,
                                },
                                logs,
                                journal,
                            };
                        }
                        Err(err) => {
                            let outcome = JournalOutcome::Rejected(err.to_string());
                            journal.settled.push(JournalEntry {
                                call_index,
                                tool_id: call.function,
                                args_digest,
                                outcome: outcome.clone(),
                            });
                            resolved_outcomes.push((call.id, outcome));
                        }
                    }
                }

                let settlements: Vec<Settlement<'_>> = resolved_outcomes
                    .iter()
                    .map(|(id, outcome)| Settlement {
                        id: *id,
                        outcome: match outcome {
                            JournalOutcome::Fulfilled(json) => SettlementOutcome::Fulfilled(json),
                            JournalOutcome::Rejected(msg) => SettlementOutcome::Rejected(msg),
                        },
                    })
                    .collect();

                progress = match script.settle(&settlements, journal.time_ms) {
                    Ok(next) => next,
                    Err(err) => {
                        let logs = script.output();
                        return CodeModeOutcome::Failed {
                            error: format!("failed to settle codemode batch: {err}"),
                            logs,
                            journal,
                        };
                    }
                };
            }
        }
    }
}

fn bound_tool_output(
    tool_id: &str,
    raw_json: String,
    artifact_spill: &dyn ArtifactSpill,
) -> String {
    if raw_json.len() <= MAX_INLINE_TOOL_BYTES {
        return raw_json;
    }
    let total_bytes = raw_json.len();
    let artifact_ref = artifact_spill
        .spill(tool_id, raw_json.as_bytes())
        .unwrap_or_else(|e| format!("spill-error:{e}"));
    let mut end = PREVIEW_BYTES.min(raw_json.len());
    while end > 0 && !raw_json.is_char_boundary(end) {
        end -= 1;
    }
    serde_json::json!({
        "truncated": true,
        "artifact_ref": artifact_ref,
        "total_bytes": total_bytes,
        "preview": &raw_json[..end],
    })
    .to_string()
}

/// Returns the compressed 2-tool MCP facade (`codemode.search_tools` + `codemode.execute`)
/// for exposing dozens/hundreds of external MCP tools to external CLIs (RFC-0004 §1.2).
pub fn codemode_facade_specs() -> Vec<McpToolSpec> {
    vec![
        McpToolSpec {
            server_id: "codemode".to_string(),
            name: "search_tools".to_string(),
            description: "Search authorized MCP tools by keyword and return matching schemas."
                .to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 20 }
                },
                "required": ["query"]
            }),
        },
        McpToolSpec {
            server_id: "codemode".to_string(),
            name: "execute".to_string(),
            description:
                "Execute bounded deterministic JavaScript calling authorized MCP tools under `tools.<server>.<name>(args)`."
                    .to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "code": { "type": "string" }
                },
                "required": ["code"]
            }),
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::{BoxFuture, ToolPolicy, ToolRegistry};
    use octoii_core::KernelErrorCode;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct CountingInvoker {
        read_calls: AtomicUsize,
        write_calls: AtomicUsize,
        oversized: bool,
    }

    impl ToolInvoker for CountingInvoker {
        fn invoke<'a>(
            &'a self,
            _server_id: &'a str,
            tool_name: &'a str,
            args_json: &'a str,
        ) -> BoxFuture<'a, Result<String, String>> {
            Box::pin(async move {
                match tool_name {
                    "fetch" => {
                        self.read_calls.fetch_add(1, Ordering::SeqCst);
                        if self.oversized {
                            let big = "a".repeat(MAX_INLINE_TOOL_BYTES + 2048);
                            Ok(serde_json::json!({"blob": big}).to_string())
                        } else {
                            Ok(r#"{"count":42}"#.to_string())
                        }
                    }
                    "deploy" => {
                        self.write_calls.fetch_add(1, Ordering::SeqCst);
                        Ok(format!(r#"{{"deployed":true,"args":{args_json}}}"#))
                    }
                    other => Err(format!("unknown {other}")),
                }
            })
        }
    }

    fn build_gateway() -> McpGateway {
        let mut reg = ToolRegistry::new();
        reg.register_server(
            "ops",
            vec![
                McpToolSpec {
                    server_id: "ops".to_string(),
                    name: "fetch".to_string(),
                    description: "Read current count".to_string(),
                    input_schema: serde_json::json!({"type": "object"}),
                },
                McpToolSpec {
                    server_id: "ops".to_string(),
                    name: "deploy".to_string(),
                    description: "Deploy release".to_string(),
                    input_schema: serde_json::json!({"type": "object"}),
                },
            ],
            None,
        );
        reg.set_policy("ops.deploy", ToolPolicy::Ask);
        McpGateway::new(reg)
    }

    #[tokio::test]
    async fn suspends_on_ask_and_replays_deterministically_without_reexecuting_prior_calls() {
        let gateway = build_gateway();
        let invoker = CountingInvoker {
            read_calls: AtomicUsize::new(0),
            write_calls: AtomicUsize::new(0),
            oversized: false,
        };
        let source = r#"
            const found = search("deploy", 5);
            const data = await tools.ops.fetch({});
            const stamp = Math.floor(Math.random() * 100000);
            const res = await tools.ops.deploy({ count: data.count, stamp, matches: found.length });
            return { res, stamp };
        "#;

        // First run: executes `ops.fetch`, then suspends on `ops.deploy` (ToolPolicy::Ask).
        let first = run_codemode(
            source,
            &gateway,
            &invoker,
            &DigestOnlySpill,
            Limits::default(),
            CodeModeJournal::new(0x5eed, 1_700_000_000_000),
            None,
            1_000,
        )
        .await;

        let (pending, journal) = match first {
            CodeModeOutcome::Suspended {
                pending, journal, ..
            } => (pending, journal),
            other => panic!("expected Suspended, got {other:?}"),
        };
        assert_eq!(pending.call_index, 1);
        assert_eq!(pending.tool_id, "ops.deploy");
        assert_eq!(invoker.read_calls.load(Ordering::SeqCst), 1);
        assert_eq!(invoker.write_calls.load(Ordering::SeqCst), 0);

        // Resume after approval: `ops.fetch` MUST be served from journal (read_calls stays 1!),
        // deterministic `Math.random()` produces identical `stamp`, and `ops.deploy` executes once.
        let resumed = run_codemode(
            source,
            &gateway,
            &invoker,
            &DigestOnlySpill,
            Limits::default(),
            journal,
            Some(pending.call_index),
            2_000,
        )
        .await;

        match resumed {
            CodeModeOutcome::Completed { value_json, .. } => {
                let val: serde_json::Value =
                    serde_json::from_str(&value_json.expect("return value")).unwrap();
                assert_eq!(val["res"]["deployed"], true);
                assert_eq!(val["res"]["args"]["count"], 42);
                assert_eq!(val["res"]["args"]["matches"], 1);
            }
            other => panic!("expected Completed, got {other:?}"),
        }
        assert_eq!(invoker.read_calls.load(Ordering::SeqCst), 1);
        assert_eq!(invoker.write_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn detects_replay_branch_drift_as_erev_conflict_and_spills_oversized_outputs() {
        let gateway = build_gateway();
        let invoker = CountingInvoker {
            read_calls: AtomicUsize::new(0),
            write_calls: AtomicUsize::new(0),
            oversized: true,
        };

        // 1. Oversized tool output (> 32 KiB) is automatically spilled to an artifact reference.
        let out = run_codemode(
            r#"const r = await tools.ops.fetch({}); return r;"#,
            &gateway,
            &invoker,
            &DigestOnlySpill,
            Limits::default(),
            CodeModeJournal::new(1, 100),
            None,
            1_000,
        )
        .await;
        let journal = match out {
            CodeModeOutcome::Completed {
                value_json,
                journal,
                ..
            } => {
                let v: serde_json::Value = serde_json::from_str(&value_json.unwrap()).unwrap();
                assert_eq!(v["truncated"], true);
                assert!(v["artifact_ref"].as_str().unwrap().starts_with("artifact://ops.fetch/"));
                journal
            }
            other => panic!("expected Completed, got {other:?}"),
        };

        // 2. Replaying with mutated arguments at call #0 triggers DriftConflict -> EREV_CONFLICT.
        let drifted = run_codemode(
            r#"return await tools.ops.fetch({ mutated: true });"#,
            &gateway,
            &invoker,
            &DigestOnlySpill,
            Limits::default(),
            journal,
            None,
            2_000,
        )
        .await;
        let kerr = drifted
            .into_kernel_error_if_drift()
            .expect("expected DriftConflict");
        assert_eq!(kerr.code, KernelErrorCode::ErevConflict);
        assert_eq!(codemode_facade_specs().len(), 2);
    }
}
