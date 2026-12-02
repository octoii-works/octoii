use std::collections::BTreeMap;

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use siphon_durable::DurableScope;
use siphon_store::ScopeId;

use super::AgentError;
use super::state::{AgentPhase, AgentToolPolicy, Invocation, ThreadEvent};
use super::transition::{Transition, get};
use crate::declarations::ToolCaller;
use crate::driver::{DriverBinding, ExternalBindingState, HarnessInstanceRef};
use crate::llm::ToolCall;
use crate::permissions::{Bounds, Grants};
use crate::schema::{encode, named_key, scope_id};

pub(super) const OUTER_PREFIX: &str = "codemode-";
pub const MAX_CODE_MODE_SOURCE: usize = 32_000;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CodeModeIntent {
    #[serde(with = "scope_id")]
    pub scope: ScopeId,
    pub instance: HarnessInstanceRef,
    pub expires_ms: u64,
    pub idempotency_key: String,
    pub operation: CodeModeOperation,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum CodeModeOperation {
    Execute {
        code: String,
    },
    RequestSecret {
        label: String,
        purpose: String,
        consumer: String,
        #[serde(default, skip_serializing_if = "super::SecretRequestMode::is_existing")]
        mode: super::SecretRequestMode,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CodeModeReceipt {
    pub input_hash: [u8; 32],
    pub status: CodeModeStatus,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "status", rename_all = "snake_case", deny_unknown_fields)]
pub enum CodeModeStatus {
    Pending,
    Complete { output: Value, is_error: bool },
    Unknown { reason: String },
}

impl CodeModeIntent {
    pub fn validate(&self) -> Result<(), AgentError> {
        if !(1..=128).contains(&self.idempotency_key.len())
            || self.idempotency_key.chars().any(char::is_control)
        {
            return Err(AgentError::Invalid("invalid CodeMode idempotency key"));
        }
        match &self.operation {
            CodeModeOperation::Execute { code }
                if !code.is_empty() && code.len() <= MAX_CODE_MODE_SOURCE =>
            {
                Ok(())
            }
            CodeModeOperation::RequestSecret {
                label,
                purpose,
                consumer,
                ..
            } if (1..=128).contains(&label.len())
                && (1..=512).contains(&purpose.len())
                && (1..=256).contains(&consumer.len()) =>
            {
                Ok(())
            }
            _ => Err(AgentError::Invalid("invalid CodeMode operation arguments")),
        }
    }

    pub fn call_id(&self) -> Result<String, AgentError> {
        let identity = encode(&(&self.instance, &self.idempotency_key))?;
        let mut hash = blake3::Hasher::new_derive_key("octoii/v4/codemode invocation");
        hash.update(&self.scope.0);
        hash.update(&identity);
        Ok(format!("{OUTER_PREFIX}{}", hash.finalize().to_hex()))
    }

    pub fn receipt_key(&self) -> Result<Bytes, AgentError> {
        Ok(receipt_key(&self.call_id()?))
    }

    pub fn input_hash(&self) -> Result<[u8; 32], AgentError> {
        Ok(*blake3::hash(&encode(&self.operation)?).as_bytes())
    }
}

fn receipt_key(call_id: &str) -> Bytes {
    named_key("codemode/", call_id)
}

impl<S: DurableScope> Transition<'_, '_, S> {
    pub(super) async fn begin_code_mode(
        &mut self,
        intent: CodeModeIntent,
        policies: &BTreeMap<String, AgentToolPolicy>,
        bounds: &Bounds,
        grants: &Grants,
    ) -> Result<(), AgentError> {
        if intent.validate().is_err() || self.scope_id != intent.scope {
            return Ok(());
        }
        let id = intent.call_id()?;
        let key = receipt_key(&id);
        if get::<CodeModeReceipt>(self.cx, &key).await?.is_some() {
            return Ok(());
        }
        let input_hash = intent.input_hash()?;
        if (self.now_ms)() >= intent.expires_ms
            || self.state.harness_uncertainty().is_some()
            || self.meta.driver_binding
                != (DriverBinding::External {
                    instance: intent.instance,
                    state: ExternalBindingState::Ready,
                })
        {
            self.cx.put(
                key,
                encode(&CodeModeReceipt {
                    input_hash,
                    status: CodeModeStatus::Complete {
                        output: json!({"error":"CodeMode authorization is stale"}),
                        is_error: true,
                    },
                })?,
            )?;
            return Ok(());
        }
        self.cx.put(
            key,
            encode(&CodeModeReceipt {
                input_hash,
                status: CodeModeStatus::Pending,
            })?,
        )?;
        if matches!(self.state.phase, AgentPhase::Idle | AgentPhase::Dormant) {
            self.state.standalone_code_mode = Some(id.clone());
        }
        let (name, arguments, invocation) = match intent.operation {
            CodeModeOperation::Execute { code } => {
                ("execute", json!({"code":code}), Invocation::Direct)
            }
            CodeModeOperation::RequestSecret {
                label,
                purpose,
                consumer,
                mode,
            } => (
                "secret.request",
                json!({"label":label,"purpose":purpose,"consumer":consumer,"mode":mode}),
                Invocation::Host,
            ),
        };
        let call = ToolCall {
            id,
            name: name.into(),
            arguments,
        };
        self.append(ThreadEvent::ToolCall(call.clone())).await?;
        self.route_calls(
            vec![call],
            ToolCaller::ExternalHarness,
            invocation,
            policies,
            bounds,
            grants,
        )
        .await
    }

    pub(super) async fn record_codemode_result(
        &mut self,
        event: &ThreadEvent,
    ) -> Result<(), AgentError> {
        let ThreadEvent::ToolResult {
            call_id,
            output,
            is_error,
            interrupted,
            ..
        } = event
        else {
            return Ok(());
        };
        if !call_id.starts_with(OUTER_PREFIX) {
            return Ok(());
        }
        let key = receipt_key(call_id);
        let Some(mut receipt) = get::<CodeModeReceipt>(self.cx, &key).await? else {
            return Ok(());
        };
        if !matches!(receipt.status, CodeModeStatus::Pending) {
            return Ok(());
        }
        receipt.status = if *interrupted {
            CodeModeStatus::Unknown {
                reason: "effect was interrupted; reconcile before reissuing".into(),
            }
        } else {
            CodeModeStatus::Complete {
                output: output.clone(),
                is_error: *is_error,
            }
        };
        self.cx.put(key, encode(&receipt)?)?;
        Ok(())
    }
}
