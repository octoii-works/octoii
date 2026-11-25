use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use siphon_durable::EffectId;
use siphon_store::{DeviceId, ScopeId};

use crate::llm::{LlmResponse, ToolCall};
use crate::routing::DeviceSelector;
use crate::schema::{Audience, ViewId, WatchId, WorkspaceId};
use crate::view::{ActiveViewContext, ArtifactManifest, DurableView, ViewKind, ViewRef};

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentPhase {
    #[default]
    Idle,
    RunningLlm,
    RunningTools,
    WaitingApproval,
    Dormant,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct AgentState {
    pub phase: AgentPhase,
    pub next_seq: u64,
    pub active_turn_id: Option<u64>,
    #[serde(with = "effect_map")]
    pub pending_effects: BTreeMap<EffectId, PendingEffectMeta>,
    pub active_watches: BTreeMap<WatchId, WatchRecord>,
    pub pending_approval: Option<ApprovalRequest>,
    pub(super) active_alarms: BTreeMap<String, WatchId>,
    pub(super) queued_inputs: VecDeque<UserMessage>,
    pub(super) queued_questions: VecDeque<ApprovalRequest>,
    pub(super) wake_pending: bool,
    pub(super) dormancy_requested: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingEffectMeta {
    Llm,
    Tool { call_id: String, tool_name: String },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MessagePart {
    Text(String),
    ViewRef(ViewRef),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct UserMessage {
    pub parts: Vec<MessagePart>,
    pub active_view: Option<ActiveViewContext>,
    #[serde(with = "crate::schema::device_id")]
    pub sender_device: DeviceId,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxItem {
    SubmitMessage(UserMessage),
    Steer(UserMessage),
    Cancel,
    ResolveApproval(ApprovalResolution),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ApprovalRequest {
    pub id: String,
    pub kind: ApprovalKind,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalKind {
    ToolCalls(Vec<ToolEffectInput>),
    Question {
        call_id: String,
        tool_name: String,
        prompt: String,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    Approve,
    Deny,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ApprovalResolution {
    pub id: String,
    pub decision: ApprovalDecision,
    pub answer: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadEvent {
    UserMessage {
        parts: Vec<MessagePart>,
        active_view: Option<ActiveViewContext>,
        #[serde(with = "crate::schema::device_id")]
        sender_device: DeviceId,
    },
    AssistantTurn(LlmResponse),
    ToolCall(ToolCall),
    ToolResult {
        call_id: String,
        tool_name: String,
        output: Value,
        is_error: bool,
        interrupted: bool,
        view_id: Option<ViewId>,
    },
    ViewUpdated {
        view_id: ViewId,
        kind: ViewKind,
        revision: u64,
        title: String,
    },
    ApprovalRequested(ApprovalRequest),
    ApprovalResolved(ApprovalResolution),
    WatchRegistered(WatchRecord),
    WatchTriggered {
        id: WatchId,
        reason: String,
        payload: Option<Value>,
    },
    WatchCancelled {
        id: WatchId,
    },
    ThreadSignal(Value),
    TurnCancelled,
    TurnFailed {
        summary: String,
    },
    InterruptNotice {
        effect_id: [u8; 16],
        started_epoch: u64,
        summary: String,
    },
    CompactionCheckpoint {
        through_seq: u64,
        summary: String,
    },
}

impl From<UserMessage> for ThreadEvent {
    fn from(message: UserMessage) -> Self {
        Self::UserMessage {
            parts: message.parts,
            active_view: message.active_view,
            sender_device: message.sender_device,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ApprovalPolicy {
    Automatic,
    Required,
}

#[derive(Clone, Debug)]
pub struct AgentToolPolicy {
    pub selector: DeviceSelector,
    pub approval: ApprovalPolicy,
    pub allowed_in_explorer: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct LlmTurnInput {
    pub turn_id: u64,
    pub through_seq: u64,
    pub model: String,
    pub workspace_id: Option<WorkspaceId>,
    pub audience: Audience,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ToolEffectInput {
    pub call: ToolCall,
    pub selector: DeviceSelector,
    pub audience: Audience,
    pub workspace_id: Option<WorkspaceId>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct ToolEffectOutput {
    pub result: Value,
    pub is_error: bool,
    pub views: Vec<ViewMutation>,
    pub artifacts: Vec<ArtifactMutation>,
    pub watches: Vec<WatchDirective>,
    pub signals: Vec<CrossScopeSignal>,
    pub wait: Option<ToolWait>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewMutation {
    Put(DurableView),
    Close(ViewId),
}

impl ViewMutation {
    pub(super) fn id(&self) -> &str {
        match self {
            Self::Put(view) => &view.id,
            Self::Close(id) => id,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactMutation {
    Put(ArtifactManifest),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchDirective {
    Register(WatchRecord),
    Cancel(WatchId),
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WatchRecord {
    pub id: WatchId,
    pub trigger: WatchTrigger,
    pub reason: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchTrigger {
    Timer { at: u64 },
    External { filter: Value },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WatchWake {
    pub id: WatchId,
    pub payload: Value,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CrossScopeSignal {
    #[serde(with = "crate::schema::scope_id")]
    pub target: ScopeId,
    pub topic: String,
    pub payload: Value,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolWait {
    Dormant,
    Question { prompt: String },
}

mod effect_map {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::{BTreeMap, EffectId, PendingEffectMeta};

    pub(super) fn serialize<S: Serializer>(
        map: &BTreeMap<EffectId, PendingEffectMeta>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let records: Vec<_> = map.iter().map(|(id, record)| (id.0, record)).collect();
        records.serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        data: D,
    ) -> Result<BTreeMap<EffectId, PendingEffectMeta>, D::Error> {
        let records = Vec::<([u8; 16], PendingEffectMeta)>::deserialize(data)?;
        Ok(records
            .into_iter()
            .map(|(id, record)| (EffectId(id), record))
            .collect())
    }
}
