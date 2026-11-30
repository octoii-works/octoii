//! Product-side data for external turns and native provider interactions.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use siphon_store::DeviceId;

use crate::{
    agent::ApprovalDecision, driver::HarnessInstanceRef, llm::LlmResponse, schema::WorkspaceId,
};

pub const EFFECT_KIND: &[u8] = b"harness.dispatch";
pub const CHECKOUT: &[u8] = b"harness/checkout";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct HarnessDispatch {
    pub turn_id: u64,
    pub through_seq: u64,
    pub epoch: u64,
    pub instance: HarnessInstanceRef,
    pub workspace_id: Option<WorkspaceId>,
    pub action: HarnessAction,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessAction {
    Start {
        replace_uncertain: bool,
    },
    Resolve {
        interaction: HarnessInteraction,
        #[serde(with = "crate::schema::device_id")]
        resolved_by: DeviceId,
        decision: ApprovalDecision,
        answer: Option<String>,
    },
    Interrupt,
    Steer,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct HarnessInteraction {
    pub provider_handle: String,
    pub request_id: String,
    pub kind: HarnessInteractionKind,
    pub payload: Value,
}

impl HarnessInteraction {
    pub fn description(&self) -> String {
        if self.kind == HarnessInteractionKind::Approval && self.payload.is_object() {
            return serde_json::to_string_pretty(&self.payload)
                .unwrap_or_else(|_| self.payload.to_string());
        }
        self.payload
            .as_str()
            .or_else(|| {
                ["prompt", "message", "title", "reason"]
                    .into_iter()
                    .find_map(|key| self.payload.get(key).and_then(Value::as_str))
            })
            .map_or_else(|| self.payload.to_string(), str::to_owned)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessInteractionKind {
    Approval,
    Question,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HarnessOutcome {
    pub response: Option<LlmResponse>,
    pub activities: Vec<HarnessActivity>,
    pub status: HarnessStatus,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessStatus {
    Completed,
    Cancelled,
    Steered,
    Waiting(HarnessInteraction),
    ResolutionRejected {
        interaction: HarnessInteraction,
        message: String,
    },
    Failed(String),
    Unknown(String),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HarnessActivity {
    ToolCall {
        request_id: String,
        name: String,
        input: Value,
    },
    ToolUpdate {
        request_id: String,
        status: String,
        output: Option<Value>,
    },
    StepList {
        request_id: String,
        payload: Value,
    },
    Exploration {
        request_id: String,
        payload: Value,
    },
    ProjectionLimit,
    ControlNotice {
        message: String,
    },
}

impl HarnessActivity {
    pub fn summary(&self) -> String {
        match self {
            Self::ToolCall { name, .. } => format!("Provider called {name}"),
            Self::ToolUpdate { status, .. } => status.clone(),
            Self::StepList { payload, .. } | Self::Exploration { payload, .. } => payload
                .as_str()
                .map_or_else(|| payload.to_string(), str::to_owned),
            Self::ProjectionLimit => {
                "Some provider output exceeded the thread's projection limit.".into()
            }
            Self::ControlNotice { message } => message.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessDelivery {
    Intended,
    Accepted,
    Confirmed,
    Failed,
    Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessUncertainty {
    Turn,
    Interaction,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct HarnessReceipt {
    pub dispatch: HarnessDispatch,
    pub delivery: HarnessDelivery,
}

pub fn receipt_key(id: siphon_durable::EffectId) -> bytes::Bytes {
    crate::schema::named_key("harness/dispatch/", &hex::encode(id.0))
}
