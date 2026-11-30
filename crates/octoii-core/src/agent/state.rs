use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use siphon_db::BlobCap;
use siphon_durable::EffectId;
use siphon_store::{DeviceId, ScopeId};

use super::{SignedApprovalResolution, WatchControl, WatchDirective, WatchRecord};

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
    pub next_approval_seq: u64,
    pub active_window_start: u64,
    pub live_watermark: u64,
    pub active_scripts: BTreeMap<String, ScriptSlot>,
    pub active_turn_id: Option<u64>,
    #[serde(default)]
    pub completed_turn: Option<u64>,
    #[serde(with = "effect_map")]
    pub pending_effects: BTreeMap<EffectId, PendingEffectMeta>,
    pub active_watches: BTreeMap<WatchId, WatchRecord>,
    pub pending_approval: Option<ApprovalRequest>,
    #[serde(default)]
    pub(super) thread_grants: crate::permissions::Grants,
    pub(super) active_alarms: BTreeMap<String, WatchId>,
    /// Inputs for the next model request within the current turn.
    pub(super) queued_inputs: VecDeque<UserMessage>,
    #[serde(default)]
    pub(super) queued_messages: VecDeque<QueuedMessage>,
    pub(super) queued_approvals: VecDeque<ApprovalRequest>,
    pub(super) pending_wake: Option<u64>,
    pub(super) dormancy_requested: bool,
}

impl AgentState {
    pub fn queued_messages(&self) -> &VecDeque<QueuedMessage> {
        &self.queued_messages
    }

    pub fn pending_messages(&self) -> impl Iterator<Item = &UserMessage> {
        self.queued_inputs
            .iter()
            .chain(self.queued_messages.iter().map(|entry| &entry.message))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingEffectMeta {
    Llm,
    Compact,
    ManualCompact,
    Grant { calls: Vec<ToolEffectInput> },
    Review { calls: Vec<ToolEffectInput> },
    // The durable effect payload owns the arguments. This is its routing metadata.
    Tool { input: ToolEffectInput },
    ManagedReconciliation { input: ToolEffectInput },
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MessagePart {
    Content(crate::llm::InputContent),
    ViewRef(ViewRef),
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct UserMessage {
    pub parts: Vec<MessagePart>,
    pub active_view: Option<ActiveViewContext>,
    #[serde(with = "crate::schema::device_id")]
    pub sender_device: DeviceId,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct QueuedMessageId(pub [u8; 16]);

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct QueuedMessage {
    pub id: QueuedMessageId,
    pub message: UserMessage,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QueuedMessageAction {
    Add(QueuedMessage),
    Edit { id: QueuedMessageId, text: String },
    Promote(QueuedMessageId),
    Cancel(QueuedMessageId),
}

impl QueuedMessageAction {
    /// Updates the waiting queue and returns any message moved to the next model request.
    pub fn apply(self, queue: &mut VecDeque<QueuedMessage>) -> Option<UserMessage> {
        match self {
            Self::Add(entry) => {
                if !queue.iter().any(|queued| queued.id == entry.id) {
                    queue.push_back(entry);
                }
            }
            Self::Edit { id, text } => {
                if let Some(entry) = queue.iter_mut().find(|entry| entry.id == id) {
                    entry.message.replace_text(text);
                }
            }
            Self::Promote(id) => {
                let index = queue.iter().position(|entry| entry.id == id)?;
                return queue.remove(index).map(|entry| entry.message);
            }
            Self::Cancel(id) => queue.retain(|entry| entry.id != id),
        }
        None
    }
}

impl UserMessage {
    fn replace_text(&mut self, mut text: String) {
        use crate::llm::InputContent::InputText;

        let mut has_text = false;
        let text_is_empty = text.trim().is_empty();
        if text_is_empty
            && self
                .parts
                .iter()
                .all(|part| matches!(part, MessagePart::Content(InputText { .. })))
        {
            return;
        }
        self.parts.retain_mut(|part| {
            let MessagePart::Content(InputText { text: current }) = part else {
                return true;
            };
            if has_text || text_is_empty {
                return false;
            }
            *current = std::mem::take(&mut text);
            has_text = true;
            true
        });
        if !has_text && !text_is_empty {
            self.parts
                .insert(0, MessagePart::Content(InputText { text }));
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxItem {
    SubmitMessage(UserMessage),
    Steer(UserMessage),
    QueuedMessage(QueuedMessageAction),
    Cancel,
    DiscardThread,
    CompactContext,
    ResolveApproval(SignedApprovalResolution),
    Signal(InboxSignal),
    SetViewVisibility {
        id: ViewId,
        visibility: ViewVisibility,
    },
    Watch(WatchControl),
    KeepAdvisory {
        id: String,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ViewVisibility {
    Open,
    Closed,
}

/// Product relay envelope; receipt IDs and deduplication remain Siphon's.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct InboxSignal {
    pub id: [u8; 16],
    pub topic: String,
    pub payload: Value,
}
impl InboxSignal {
    pub fn from_routed(signal: &siphon_durable::RoutedSignal) -> Result<Self, super::AgentError> {
        Ok(Self {
            id: signal.id.0,
            topic: std::str::from_utf8(&signal.topic)
                .map_err(|_| super::AgentError::Invalid("signal topic is not UTF-8"))?
                .into(),
            payload: serde_json::from_slice(&signal.payload)?,
        })
    }
    pub fn routed(
        &self,
        target: ScopeId,
    ) -> Result<siphon_durable::RoutedSignal, super::AgentError> {
        Ok(siphon_durable::RoutedSignal {
            id: siphon_durable::SignalId(self.id),
            target,
            topic: bytes::Bytes::copy_from_slice(self.topic.as_bytes()),
            payload: crate::schema::encode(&self.payload)?,
        })
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ApprovalRequest {
    pub id: String,
    pub kind: ApprovalKind,
    #[serde(default)]
    pub review_reason: Option<String>,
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
    Always,
    Deny,
    ForThread,
}

impl ApprovalDecision {
    pub fn approves(self) -> bool {
        matches!(self, Self::Approve | Self::Always | Self::ForThread)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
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
    ScriptToolCall {
        outer_call_id: String,
        call: ToolCall,
    },
    ScriptToolResult {
        outer_call_id: String,
        call_id: String,
        output: Value,
        is_error: bool,
    },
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
    CompactionRecap {
        cut: crate::compaction::Cut,
        summary: String,
    },
    CheckpointReverted {
        turn_id: u64,
        through: u64,
    },
}

impl ThreadEvent {
    /// The live generation and sequence covered by a durable result.
    pub fn live_commit(&self, seq: u64) -> Option<(Option<u64>, u64)> {
        match self {
            Self::AssistantTurn(reply) => {
                Some((reply.generation, reply.live_watermark.unwrap_or(0)))
            }
            Self::TurnCancelled | Self::TurnFailed { .. } => Some((Some(seq), 0)),
            _ => None,
        }
    }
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

pub type EffectResolver = std::rc::Rc<dyn Fn(&Value) -> Result<crate::permissions::Effect, String>>;

#[derive(Clone)]
pub struct AgentToolPolicy {
    pub selector: DeviceSelector,
    pub effect: EffectResolver,
    pub access: crate::permissions::ToolAccess,
    pub exposure: crate::declarations::ToolExposure,
    pub invocation: crate::declarations::ToolInvocation,
}

impl AgentToolPolicy {
    pub(super) fn permits(
        &self,
        caller: crate::declarations::ToolCaller,
        invocation: Invocation,
        audience: Audience,
    ) -> bool {
        self.exposure.admits(caller)
            && self.invocation.permits(invocation)
            && self.access.admits(audience)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ScriptCheckpoint {
    #[serde(with = "crate::view::blob_cap")]
    pub source: BlobCap,
    #[serde(with = "crate::view::blob_cap")]
    pub catalog: BlobCap,
    pub seed: u64,
    pub began_ms: i64,
    pub batches: Vec<SettledBatch>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ScriptSlot {
    /// The original route with arguments cleared. Replay loads its source from the checkpoint.
    pub outer: ToolEffectInput,
    pub pending: BTreeMap<String, u32>,
    pub pending_batch: Vec<SettledCall>,
    pub now_ms: i64,
    pub(super) last_call_id: Option<u32>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ScriptYield {
    /// The extension supplies a checkpoint only on its first yield.
    pub checkpoint: Option<ScriptCheckpoint>,
    pub calls: Vec<ScriptCall>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ScriptCall {
    pub id: u32,
    pub function: String,
    pub arguments: Value,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SettledBatch {
    pub time_ms: i64,
    pub settlements: Vec<SettledCall>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SettledCall {
    pub call_id: u32,
    /// Sequence of the corresponding `ThreadEvent::ScriptToolResult`.
    pub result_seq: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ReviewInput {
    pub calls: Vec<ToolEffectInput>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ReviewDecision {
    pub approved: bool,
    pub reason: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct LlmTurnInput {
    pub turn_id: u64,
    pub through_seq: u64,
    pub active_window_start: u64,
    pub model: String,
    pub workspace_id: Option<WorkspaceId>,
    pub audience: Audience,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub enum Invocation {
    Direct,
    Script,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ToolEffectInput {
    pub call: ToolCall,
    pub selector: DeviceSelector,
    pub caller: crate::declarations::ToolCaller,
    pub invocation: Invocation,
    pub writes: crate::permissions::Writes,
    pub mode: crate::permissions::Mode,
    pub managed_approval: Option<ManagedToolApproval>,
    pub audience: Audience,
    pub workspace_id: Option<WorkspaceId>,
}

/// A host-specific proof for the exact managed request that the user approved.
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
pub struct ManagedToolApproval {
    #[serde(with = "crate::schema::device_id")]
    pub target: DeviceId,
    pub frame: Vec<u8>,
}

impl std::fmt::Debug for ManagedToolApproval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ManagedToolApproval")
            .field("target", &self.target)
            .field("frame_len", &self.frame.len())
            .finish()
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct ToolEffectOutput {
    pub result: Value,
    pub script: Option<ScriptYield>,
    pub completed_ms: Option<i64>,
    pub is_error: bool,
    pub views: Vec<ViewMutation>,
    pub artifacts: Vec<ArtifactMutation>,
    pub watches: Vec<WatchDirective>,
    pub dispatch: Option<ThreadDispatch>,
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
pub struct ThreadDispatch {
    #[serde(with = "crate::schema::scope_id")]
    pub target: ScopeId,
    pub text: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ThreadSignal {
    #[serde(with = "crate::schema::scope_id")]
    pub sender: ScopeId,
    pub caller_mode: crate::permissions::Mode,
    pub text: String,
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
