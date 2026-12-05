use std::collections::{BTreeMap, BTreeSet};

use crate::{
    compaction::{Cut, Window},
    driver::ProviderHandleChain,
    permissions::Mode,
    tool_contract::ThreadEvent,
};

pub struct StateVerifier;

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum VerificationError {
    #[error("the provider continuation chain lost or changed an existing record")]
    ProviderLineage,
    #[error("the target mode exceeds the caller's authority")]
    ToolAuthority,
    #[error("serialized data contains redacted plaintext")]
    SensitiveOutput,
    #[error("context compaction would discard the active turn's initial input")]
    InitialInput,
    #[error("context compaction would separate a tool call from its result")]
    ToolPair,
    #[error("a script has duplicate, zero or out-of-order child identities")]
    ScriptPending,
}

impl StateVerifier {
    pub fn proc_kernel(
        kernel: &crate::proc_kernel::Kernel,
    ) -> Result<(), crate::proc_kernel::GateError> {
        kernel.verify()
    }

    pub fn script_pending(
        pending: impl IntoIterator<Item = u32>,
        settled: impl IntoIterator<Item = u32>,
        last_call_id: Option<u32>,
    ) -> Result<(), VerificationError> {
        let mut seen = BTreeSet::new();
        for id in pending.into_iter().chain(settled) {
            if id == 0 || last_call_id.is_none_or(|last| id > last) || !seen.insert(id) {
                return Err(VerificationError::ScriptPending);
            }
        }
        Ok(())
    }

    pub fn provider_chain(
        previous: &ProviderHandleChain,
        next: &ProviderHandleChain,
    ) -> Result<(), VerificationError> {
        if previous.thread_scope() != next.thread_scope()
            || !next.records().starts_with(previous.records())
        {
            return Err(VerificationError::ProviderLineage);
        }
        Ok(())
    }

    pub fn tool_authority(caller: Mode, target: Mode) -> Result<(), VerificationError> {
        if !caller.permits_target(target) {
            return Err(VerificationError::ToolAuthority);
        }
        Ok(())
    }

    pub fn redacted_output(serialized: &[u8], sentinel: &[u8]) -> Result<(), VerificationError> {
        if !sentinel.is_empty()
            && serialized
                .windows(sentinel.len())
                .any(|part| part == sentinel)
        {
            return Err(VerificationError::SensitiveOutput);
        }
        Ok(())
    }

    pub fn compaction(window: &Window<'_>, cut: Cut) -> Result<(), VerificationError> {
        let discarded: BTreeSet<u64> = window.compacted_entries(cut).map(|(seq, _)| *seq).collect();
        if window
            .initiating_user()
            .is_some_and(|seq| discarded.contains(&seq))
        {
            return Err(VerificationError::InitialInput);
        }

        let mut calls = BTreeMap::<(Option<&str>, &str), bool>::new();
        for (seq, event) in window.entries() {
            let removed = discarded.contains(seq);
            match event {
                ThreadEvent::AssistantTurn(reply) => {
                    for call in &reply.tool_calls {
                        calls.insert((None, &call.id), removed);
                    }
                }
                ThreadEvent::ToolCall(call) => {
                    if calls
                        .insert((None, &call.id), removed)
                        .is_some_and(|first| first != removed)
                    {
                        return Err(VerificationError::ToolPair);
                    }
                }
                ThreadEvent::ToolResult { call_id, .. }
                    if calls
                        .remove(&(None, call_id.as_str()))
                        .is_some_and(|call| call != removed) =>
                {
                    return Err(VerificationError::ToolPair);
                }
                ThreadEvent::ScriptToolCall {
                    outer_call_id,
                    call,
                } => {
                    calls.insert((Some(outer_call_id), &call.id), removed);
                }
                ThreadEvent::ScriptToolResult {
                    outer_call_id,
                    call_id,
                    ..
                } if calls
                    .remove(&(Some(outer_call_id), call_id))
                    .is_some_and(|call| call != removed) =>
                {
                    return Err(VerificationError::ToolPair);
                }
                _ => {}
            }
        }
        if calls.into_values().any(|discarded| discarded) {
            return Err(VerificationError::ToolPair);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::{llm::ToolCall, schema::encode, secrets::Redacted};

    use super::*;

    #[test]
    fn verifies_authority_and_redacted_output() {
        let secret = "octoii-redaction-fixture";
        let redacted = Redacted::new(secret);
        assert_eq!(
            StateVerifier::redacted_output(&encode(&redacted).unwrap(), secret.as_bytes()),
            Ok(())
        );
        assert_eq!(
            StateVerifier::redacted_output(secret.as_bytes(), secret.as_bytes()),
            Err(VerificationError::SensitiveOutput)
        );
        assert_eq!(
            StateVerifier::tool_authority(Mode::FullAccess, Mode::Plan),
            Ok(())
        );
        assert_eq!(
            StateVerifier::tool_authority(Mode::Plan, Mode::FullAccess),
            Err(VerificationError::ToolAuthority)
        );
    }

    #[test]
    fn rejects_a_cut_between_call_and_result() {
        let events = [
            (
                2,
                ThreadEvent::ToolCall(ToolCall {
                    id: "one".into(),
                    name: "call".into(),
                    arguments: serde_json::Value::Null,
                }),
            ),
            (
                3,
                ThreadEvent::ToolResult {
                    call_id: "one".into(),
                    tool_name: "call".into(),
                    output: serde_json::Value::Null,
                    is_error: false,
                    interrupted: false,
                    view_id: None,
                    duration_ms: None,
                    file_diff: None,
                },
            ),
        ];
        let window = Window::new(&events, 0);
        let cut = Cut {
            kept_user: None,
            from: 3,
            through: 2,
        };
        assert_eq!(
            StateVerifier::compaction(&window, cut),
            Err(VerificationError::ToolPair)
        );
    }
}
