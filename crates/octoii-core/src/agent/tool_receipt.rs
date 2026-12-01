use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use siphon_durable::{DurableScope, EffectId};

use super::transition::{Transition, get};
use super::{AgentError, ThreadEvent, ToolEffectInput};
use crate::schema::{encode, named_key};

pub(crate) const KEY_FIELD: &str = "idempotency_key";

/// Identity and canonical arguments of an authorized Platform tool invocation.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ToolIdempotency {
    identity: [u8; 32],
    digest: [u8; 32],
}

impl ToolIdempotency {
    pub fn key(&self) -> Bytes {
        named_key("tool-receipt/", &hex::encode(self.identity))
    }

    pub fn digest(&self) -> [u8; 32] {
        self.digest
    }
}

#[derive(Deserialize, Serialize)]
struct ToolReceipt {
    digest: [u8; 32],
    effect_id: [u8; 16],
    status: ReceiptStatus,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum ReceiptStatus {
    Pending,
    Complete {
        output: Value,
        is_error: bool,
        view_id: Option<String>,
    },
    Unknown {
        output: Value,
    },
}

impl<S: DurableScope> Transition<'_, '_, S> {
    pub(super) fn tool_idempotency(
        &self,
        name: &str,
        key: &str,
        arguments: &Value,
    ) -> Result<ToolIdempotency, AgentError> {
        let identity = encode(&(self.scope_id.0, self.meta.thread_id.as_str(), name, key))?;
        let mut canonical = arguments.clone();
        canonical.sort_all_objects();
        Ok(ToolIdempotency {
            identity: blake3::derive_key("octoii/v4/platform-tool-receipt", &identity),
            digest: *blake3::hash(&encode(&canonical)?).as_bytes(),
        })
    }

    pub(super) async fn reserve_tool_receipt(
        &mut self,
        id: EffectId,
        input: &ToolEffectInput,
    ) -> Result<Option<ThreadEvent>, AgentError> {
        let Some(identity) = &input.idempotency else {
            return Ok(None);
        };
        let key = identity.key();
        if let Some(receipt) = get::<ToolReceipt>(self.cx, &key).await? {
            let (output, is_error, interrupted, view_id) = if receipt.digest != identity.digest {
                (
                    json!({
                        "error": "idempotency key is already bound to different input",
                        "code": "idempotency_conflict",
                    }),
                    true,
                    false,
                    None,
                )
            } else {
                match receipt.status {
                    ReceiptStatus::Pending => (
                        json!({
                            "status": "in_flight",
                            "effect_id": hex::encode(receipt.effect_id),
                        }),
                        false,
                        false,
                        None,
                    ),
                    ReceiptStatus::Complete {
                        output,
                        is_error,
                        view_id,
                    } => (output, is_error, false, view_id),
                    ReceiptStatus::Unknown { output } => (output, true, true, None),
                }
            };
            return Ok(Some(ThreadEvent::ToolResult {
                call_id: input.call.id.clone(),
                tool_name: input.call.name.clone(),
                output,
                is_error,
                interrupted,
                view_id,
                duration_ms: None,
                file_diff: None,
            }));
        }
        self.cx.put(
            key,
            encode(&ToolReceipt {
                digest: identity.digest,
                effect_id: id.0,
                status: ReceiptStatus::Pending,
            })?,
        )?;
        self.state
            .pending_tool_receipts
            .insert(input.call.id.clone(), identity.clone());
        Ok(None)
    }

    pub(super) async fn record_tool_receipt(
        &mut self,
        event: &mut ThreadEvent,
    ) -> Result<(), AgentError> {
        let ThreadEvent::ToolResult {
            call_id,
            output,
            is_error,
            interrupted,
            view_id,
            ..
        } = event
        else {
            return Ok(());
        };
        let Some((key, mut receipt)) = self.take_pending_tool_receipt(call_id).await? else {
            return Ok(());
        };
        receipt.status = if *interrupted {
            *output = unknown_output(
                receipt.effect_id,
                output.get("error").and_then(Value::as_str),
            );
            ReceiptStatus::Unknown {
                output: output.clone(),
            }
        } else {
            ReceiptStatus::Complete {
                output: output.clone(),
                is_error: *is_error,
                view_id: view_id.clone(),
            }
        };
        self.cx.put(key, encode(&receipt)?)?;
        Ok(())
    }

    pub(super) async fn abandon_tool_receipt(&mut self, call_id: &str) -> Result<(), AgentError> {
        let Some((key, mut receipt)) = self.take_pending_tool_receipt(call_id).await? else {
            return Ok(());
        };
        receipt.status = ReceiptStatus::Unknown {
            output: unknown_output(receipt.effect_id, Some("effect was cancelled")),
        };
        self.cx.put(key, encode(&receipt)?)?;
        Ok(())
    }

    async fn take_pending_tool_receipt(
        &mut self,
        call_id: &str,
    ) -> Result<Option<(Bytes, ToolReceipt)>, AgentError> {
        let Some(identity) = self.state.pending_tool_receipts.remove(call_id) else {
            return Ok(None);
        };
        let key = identity.key();
        let receipt = get::<ToolReceipt>(self.cx, &key)
            .await?
            .filter(|receipt| {
                receipt.digest == identity.digest
                    && matches!(receipt.status, ReceiptStatus::Pending)
            })
            .ok_or(AgentError::Invalid("missing pending tool receipt"))?;
        Ok(Some((key, receipt)))
    }
}

fn unknown_output(effect_id: [u8; 16], error: Option<&str>) -> Value {
    json!({
        "status": "unknown",
        "error": error.unwrap_or("effect outcome is unknown"),
        "effect_id": hex::encode(effect_id),
    })
}
