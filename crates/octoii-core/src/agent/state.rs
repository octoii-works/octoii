use std::collections::{BTreeMap, BTreeSet, VecDeque};

use octoii_e2ee::ChunkCap;
use octoii_e2ee::{DeviceId, ScopeId};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use siphon_durable::EffectId;

use super::{
    AutomationRunOutcome, SignedApprovalResolution, WatchControl, WatchDirective, WatchRecord,
};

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) harness_uncertain: Option<crate::harness::HarnessUncertainty>,
    pub active_scripts: BTreeMap<String, ScriptSlot>,
    pub active_turn_id: Option<u64>,
    #[serde(default)]
    pub completed_turn: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_turn_outcome: Option<AutomationRunOutcome>,
    #[serde(with = "effect_map")]
    pub pending_effects: BTreeMap<EffectId, PendingEffectMeta>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) pending_tool_receipts: BTreeMap<String, super::ToolIdempotency>,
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
    pub(super) standalone_code_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) thread_change: Option<ThreadChange>,
    // A peer-only dispatch cannot be matched to a particular request or turn.
    #[serde(
        default,
        rename = "child_dispatches",
        skip_serializing,
        deserialize_with = "reject_uncorrelated_dispatches"
    )]
    _settlement_cutover_guard: (),
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub(super) pending_dispatches: BTreeSet<(String, u64)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) settlement_subscribers: Vec<SettlementSubscription>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_excerpt: Option<String>,
    #[serde(default)]
    pub(super) next_subscription: u64,
}

fn reject_uncorrelated_dispatches<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<(), D::Error> {
    if Vec::<serde::de::IgnoredAny>::deserialize(deserializer)?.is_empty() {
        return Ok(());
    }
    Err(serde::de::Error::custom(
        "pending legacy child dispatches lack request IDs. Resolve outstanding work on the previous version and cut over to a fresh profile",
    ))
}

impl AgentState {
    pub fn harness_uncertainty(&self) -> Option<crate::harness::HarnessUncertainty> {
        self.harness_uncertain
    }

    pub fn has_pending_provider_interaction(&self) -> bool {
        self.pending_approval
            .iter()
            .chain(&self.queued_approvals)
            .any(|approval| matches!(approval.kind, ApprovalKind::Harness(_)))
    }

    pub fn queued_messages(&self) -> &VecDeque<QueuedMessage> {
        &self.queued_messages
    }

    pub fn queued_approvals(&self) -> &VecDeque<ApprovalRequest> {
        &self.queued_approvals
    }

    pub fn pending_messages(&self) -> impl Iterator<Item = &UserMessage> {
        self.queued_inputs
            .iter()
            .chain(self.queued_messages.iter().map(|entry| &entry.message))
    }

    pub fn settled_turn(&self) -> Option<u64> {
        self.completed_turn.filter(|_| {
            matches!(self.phase, AgentPhase::Idle | AgentPhase::Dormant)
                && !self.has_pending_wakeup()
        })
    }

    pub fn needs_settlement_rearm(&self) -> bool {
        self.active_watches
            .values()
            .any(WatchRecord::needs_settlement_rearm)
    }

    pub fn has_pending_wakeup(&self) -> bool {
        self.pending_wake.is_some()
            || !self.pending_dispatches.is_empty()
            || self.pending_messages().next().is_some()
            || self.active_watches.values().any(|watch| {
                watch.needs_settlement_rearm()
                    || (watch.notify_on_settle
                        && watch.is_armed()
                        && (watch.automation.is_none()
                            || matches!(watch.trigger, super::WatchTrigger::Timer { .. })))
            })
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PendingEffectMeta {
    Llm,
    Harness,
    Compact,
    ManualCompact,
    Grant { calls: Vec<ToolEffectInput> },
    Review { calls: Vec<ToolEffectInput> },
    // The durable effect payload owns the arguments. This is its routing metadata.
    Tool { input: ToolEffectInput },
    ManagedReconciliation { input: ToolEffectInput },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StepDiffLineKind {
    Context,
    Added,
    Removed,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct StepDiffLine {
    pub kind: StepDiffLineKind,
    pub line_no: u32,
    pub text: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct StepFileDiff {
    pub path: String,
    pub added: u64,
    pub removed: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lines: Vec<StepDiffLine>,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub truncated_lines: u64,
}

fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MessagePart {
    Content(crate::llm::InputContent),
    ViewRef(ViewRef),
    Quote {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_thread: Option<crate::schema::ThreadId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_seq: Option<u64>,
        label: String,
        excerpt: String,
    },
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
    CodeMode(super::CodeModeIntent),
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

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ChoiceOption {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretRequestMode {
    #[default]
    AuthorizeExisting,
    CollectNew,
}

impl SecretRequestMode {
    pub(super) fn is_existing(&self) -> bool {
        *self == Self::AuthorizeExisting
    }
}

/// Public request metadata. Raw credential input belongs only to the vault command.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SecretRequestArgs {
    pub label: String,
    pub purpose: String,
    pub consumer: String,
    #[serde(default)]
    pub mode: SecretRequestMode,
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
    Harness(crate::harness::HarnessInteraction),
    Question {
        call_id: String,
        tool_name: String,
        prompt: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        options: Vec<ChoiceOption>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        multi_select: bool,
        #[serde(default = "default_true")]
        allow_custom: bool,
    },
    SecretRequest {
        call: Box<ToolEffectInput>,
        label: String,
        purpose: String,
        consumer: String,
        #[serde(default)]
        mode: SecretRequestMode,
    },
}

impl ApprovalKind {
    pub fn requires_presence(&self) -> bool {
        match self {
            Self::ToolCalls(_) | Self::SecretRequest { .. } => true,
            Self::Harness(interaction) => {
                interaction.kind == crate::harness::HarnessInteractionKind::Approval
            }
            Self::Question { .. } => false,
        }
    }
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
    pub outcome: ApprovalOutcome,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalOutcome {
    Response {
        decision: ApprovalDecision,
        answer: Option<String>,
    },
    ToolCalls {
        decisions: BTreeMap<String, ApprovalDecision>,
        requested_instead: Option<String>,
    },
}

impl ApprovalResolution {
    pub fn uniform(
        request: &ApprovalRequest,
        decision: ApprovalDecision,
        answer: Option<String>,
    ) -> Self {
        let outcome = match &request.kind {
            ApprovalKind::ToolCalls(calls) => ApprovalOutcome::ToolCalls {
                decisions: calls
                    .iter()
                    .map(|call| (call.call.id.clone(), decision))
                    .collect(),
                requested_instead: answer,
            },
            ApprovalKind::SecretRequest { call, .. } => ApprovalOutcome::ToolCalls {
                decisions: BTreeMap::from([(call.call.id.clone(), decision)]),
                requested_instead: answer,
            },
            _ => ApprovalOutcome::Response { decision, answer },
        };
        Self {
            id: request.id.clone(),
            outcome,
        }
    }

    pub fn answer(&self) -> Option<&str> {
        match &self.outcome {
            ApprovalOutcome::Response { answer, .. } => answer.as_deref(),
            ApprovalOutcome::ToolCalls {
                requested_instead, ..
            } => requested_instead.as_deref(),
        }
    }
}

pub const PEER_EXCHANGE_EXCERPT_MAX_CHARS: usize = 2_000;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerExchangeDirection {
    Sent,
    Received,
    Forked,
    MergedBack,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PeerMessage {
    #[serde(with = "crate::schema::scope_id")]
    pub sender: ScopeId,
    #[serde(
        default,
        with = "crate::schema::optional_scope_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub merge_source: Option<ScopeId>,
    pub text: String,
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
    HarnessActivity(crate::harness::HarnessActivity),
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
    ScriptSettlementBatch {
        outer_call_id: String,
        generation: u32,
        previous: Option<u64>,
        batch: SettledBatch,
    },
    ScriptGenerationSealed {
        outer_call_id: String,
        generation: u32,
        last_batch: Option<u64>,
        call_cursor: u32,
    },
    ScriptReplayRestarted {
        outer_call_id: String,
        started_epoch: u64,
    },
    ScriptProgress {
        outer_call_id: String,
        generation: u32,
        event: ScriptProgressEvent,
    },
    ToolResult {
        call_id: String,
        tool_name: String,
        output: Value,
        is_error: bool,
        interrupted: bool,
        view_id: Option<ViewId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        file_diff: Option<StepFileDiff>,
    },
    ViewUpdated {
        view_id: ViewId,
        kind: ViewKind,
        revision: u64,
        title: String,
    },
    ArtifactUpdated {
        artifact_id: crate::schema::ArtifactId,
        title: String,
        revision: u64,
    },
    PeerExchange {
        direction: PeerExchangeDirection,
        peer_thread: crate::schema::ThreadId,
        excerpt: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<PeerMessage>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        artifact_ids: Vec<crate::schema::ArtifactId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diff_stat: Option<(u64, u64)>,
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
    DriverHandoffCommitted {
        from: crate::driver::DriverBinding,
        to: crate::driver::DriverBinding,
    },
    WorkspaceMoved {
        from: Option<WorkspaceId>,
        to: WorkspaceId,
    },
    StructuredOutput {
        output: Value,
    },
    ChildSettled {
        child_id: String,
        completed_turn: u64,
    },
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
    pub fn peer_input(&self) -> Option<String> {
        let Self::PeerExchange {
            direction,
            peer_thread,
            message,
            excerpt,
            artifact_ids,
            ..
        } = self
        else {
            return None;
        };
        let label = match direction {
            PeerExchangeDirection::Received => "Message from peer thread",
            PeerExchangeDirection::MergedBack => "Merged output from fork",
            _ => return None,
        };
        let mut prompt = format!("{label} ({peer_thread})");
        if let Some(message) = message {
            let sender = hex::encode(message.sender.0);
            if sender != *peer_thread {
                prompt.push_str(&format!(" via {sender}"));
            }
        }
        prompt.push_str(":\n");
        match message {
            Some(message) => prompt.push_str(&message.text),
            None => {
                prompt.push_str("Only the recorded excerpt is available:\n");
                prompt.push_str(excerpt);
            }
        }
        if !artifact_ids.is_empty() {
            prompt.push_str(&format!(
                "\nAttached artifact IDs: {}",
                serde_json::json!(artifact_ids)
            ));
        }
        Some(prompt)
    }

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
    pub source: ChunkCap,
    #[serde(with = "crate::view::blob_cap")]
    pub catalog: ChunkCap,
    pub seed: u64,
    pub began_ms: i64,
    pub program: ScriptProgram,
    pub generation: u32,
    pub state: ScriptState,
    pub call_base: u32,
    pub history: ScriptHistory,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ScriptHistory {
    pub batches: u32,
    pub latest: Option<u64>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScriptState {
    #[default]
    Undefined,
    Json(Value),
}

impl ScriptState {
    pub fn as_json(&self) -> Option<&Value> {
        match self {
            Self::Undefined => None,
            Self::Json(value) => Some(value),
        }
    }
}

pub const MAX_SCRIPT_HISTORY_BATCHES: u32 = 16_384;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ScriptLanguage {
    #[default]
    JavaScript,
    TypeScript,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScriptEntry {
    #[default]
    AsyncBody,
    Module,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptModule {
    pub specifier: String,
    #[serde(with = "crate::view::blob_cap")]
    pub source: ChunkCap,
    pub language: ScriptLanguage,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ScriptProgram {
    pub language: ScriptLanguage,
    pub entry: ScriptEntry,
    pub modules: Vec<ScriptModule>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ScriptSlot {
    /// The original route with arguments cleared. Replay loads its source from the checkpoint.
    pub outer: ToolEffectInput,
    pub pending: BTreeMap<String, u32>,
    pub pending_batch: Vec<SettledCall>,
    pub now_ms: i64,
    pub(super) last_call_id: Option<u32>,
    pub(super) last_progress_id: u32,
    pub(super) generation: u32,
    pub(super) running: bool,
}

impl ScriptSlot {
    pub(super) fn ready(&self) -> bool {
        !self.running && !self.pending_batch.is_empty()
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ScriptYield {
    /// The extension supplies a checkpoint on the first nonterminal step.
    pub checkpoint: Option<ScriptCheckpoint>,
    pub action: ScriptAction,
    pub progress: Vec<ScriptProgressEvent>,
    pub cancelled: Vec<u32>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScriptAction {
    Wait(Vec<ScriptCall>),
    Continue { state: Value, call_cursor: u32 },
    Complete,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ScriptProgressEvent {
    pub id: u32,
    pub data: Value,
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
    Host,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ToolEffectInput {
    pub call: ToolCall,
    pub selector: DeviceSelector,
    pub caller: crate::declarations::ToolCaller,
    pub invocation: Invocation,
    pub writes: crate::permissions::Writes,
    pub mode: crate::permissions::Mode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval_requirement: Option<super::ToolApprovalRequirement>,
    pub managed_approval: Option<ManagedToolApproval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approval: Option<super::ToolApproval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency: Option<super::ToolIdempotency>,
    pub audience: Audience,
    pub workspace_id: Option<WorkspaceId>,
}

impl ToolEffectInput {
    pub fn grant(&self) -> ToolGrant {
        self.approval_requirement
            .as_ref()
            .map_or(ToolGrant::Unavailable, |requirement| requirement.grant)
    }

    pub(super) fn approved_writes(&self) -> crate::permissions::Writes {
        if self.audience == Audience::Explorer || self.mode == crate::permissions::Mode::Plan {
            crate::permissions::Writes::Workspace
        } else {
            crate::permissions::Writes::Anywhere
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolGrant {
    Unavailable,
    Thread,
    Project,
}

impl ToolGrant {
    pub fn permits(self, decision: ApprovalDecision) -> bool {
        match decision {
            ApprovalDecision::Always => matches!(self, Self::Project),
            ApprovalDecision::ForThread => matches!(self, Self::Thread | Self::Project),
            ApprovalDecision::Approve | ApprovalDecision::Deny => true,
        }
    }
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_diff: Option<StepFileDiff>,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "ToolEffectStatus::is_confirmed")]
    pub status: ToolEffectStatus,
    pub views: Vec<ViewMutation>,
    pub artifacts: Vec<ArtifactMutation>,
    pub watches: Vec<WatchDirective>,
    pub dispatch: Option<ThreadDispatch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_change: Option<ThreadChange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_output: Option<ThreadOutput>,
    pub wait: Option<ToolWait>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolEffectStatus {
    #[default]
    Confirmed,
    Unknown,
}

impl ToolEffectStatus {
    fn is_confirmed(&self) -> bool {
        *self == Self::Confirmed
    }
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
    Update {
        manifest: ArtifactManifest,
        expected_rev: u64,
    },
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadDispatchKind {
    #[default]
    Message,
    Delegate,
    Fork,
    MergeBack,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ThreadDispatch {
    #[serde(with = "crate::schema::scope_id")]
    pub target: ScopeId,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff: Option<crate::handoff::Handoff>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<crate::schema::ArtifactId>,
    #[serde(default)]
    pub action: ThreadDispatchAction,
    #[serde(default)]
    pub kind: ThreadDispatchKind,
    #[serde(
        default,
        with = "crate::schema::optional_scope_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub merge_source: Option<ScopeId>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub notify_on_settle: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ThreadSignal {
    #[serde(with = "crate::schema::scope_id")]
    pub sender: ScopeId,
    pub caller_mode: crate::permissions::Mode,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff: Option<crate::handoff::Handoff>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<crate::schema::ArtifactId>,
    #[serde(default)]
    pub action: ThreadDispatchAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settlement_request: Option<u64>,
    #[serde(default)]
    pub kind: ThreadDispatchKind,
    #[serde(
        default,
        with = "crate::schema::optional_scope_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub merge_source: Option<ScopeId>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadDispatchAction {
    #[default]
    Message,
    Cancel,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreadChange {
    Driver {
        binding: crate::driver::DriverBinding,
        handoff: crate::handoff::Handoff,
    },
    Workspace {
        workspace_id: WorkspaceId,
    },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ThreadOutput {
    pub value: Value,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct SettlementSubscription {
    #[serde(with = "crate::schema::scope_id")]
    pub subscriber: ScopeId,
    pub interest: SettlementInterest,
    pub after_turn: Option<u64>,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum SettlementInterest {
    Dispatch(u64),
    Watch { id: WatchId, generation: u64 },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SettlementUpdate {
    Subscribe(SettlementSubscription),
    Unsubscribe {
        #[serde(with = "crate::schema::scope_id")]
        subscriber: ScopeId,
        interest: SettlementInterest,
    },
}

impl SettlementUpdate {
    pub fn subscriber(&self) -> ScopeId {
        match self {
            Self::Subscribe(sub) => sub.subscriber,
            Self::Unsubscribe { subscriber, .. } => *subscriber,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ChildSettlement {
    #[serde(with = "crate::schema::scope_id")]
    pub child: ScopeId,
    pub interest: SettlementInterest,
    pub completed_turn: u64,
}

impl ChildSettlement {
    pub fn decode(payload: &[u8]) -> Result<Self, super::AgentError> {
        crate::schema::decode(payload).map_err(super::AgentError::SettlementReply)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolWait {
    Dormant,
    Question {
        prompt: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        options: Vec<ChoiceOption>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        multi_select: bool,
        #[serde(default = "default_true")]
        allow_custom: bool,
    },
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
