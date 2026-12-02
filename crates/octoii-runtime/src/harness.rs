//! The adapter boundary used by the leased runtime. Provider protocols live in the host.

use std::{
    num::NonZeroU64,
    path::{Path, PathBuf},
    rc::Rc,
};

use async_trait::async_trait;
use octoii_core::{
    agent::{LlmTurnInput, MessagePart, ThreadEvent},
    catalog::{HarnessCapability, HarnessInstanceDescriptor},
    driver::{
        ContinuationIdentity, DriverBinding, ExternalBindingState, ProviderHandleChain,
        ProviderHandleLineage,
    },
    handoff::{Handoff, ThreadCursor},
    harness::{
        CHECKOUT, HarnessAction, HarnessActivity, HarnessDelivery, HarnessDispatch,
        HarnessInteraction, HarnessInteractionKind, HarnessOutcome, HarnessReceipt, HarnessStatus,
        receipt_key,
    },
    llm::{InputContent, LlmResponse},
    schema::{HANDOFF, META, PROVIDER_HANDLE_CHAIN, ThreadMeta, decode, encode},
    stream::{LiveEvent, LiveEventBus},
};
use serde_json::Value;
use siphon_durable::{Clock, EffectId, ReadScopeCx, TurnCx, commit_turn};
use tokio::sync::Mutex;

use crate::{
    Error, Result,
    runner::ThreadRunner,
    spi::{ReasonFuture, StepDriver},
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HarnessTurn {
    pub provider_handle: String,
    pub logical_turn_id: String,
}

#[derive(Debug)]
pub enum HarnessEvent {
    Text(String),
    Reasoning(String),
    Activity(HarnessActivity),
    Interaction(HarnessInteraction),
    Completed,
    Cancelled,
    Failed(String),
    Unknown(String),
}

#[derive(Debug)]
pub struct CorrelatedHarnessEvent {
    pub turn: HarnessTurn,
    pub event: HarnessEvent,
}

#[derive(Debug, thiserror::Error)]
pub enum HarnessDispatchError {
    #[error("{0}")]
    Rejected(String),
    #[error("{0}")]
    Unknown(String),
}

#[async_trait(?Send)]
pub trait HarnessConnection {
    async fn open(&self, cwd: &Path, resume: Option<&str>) -> Result<String>;
    async fn start(
        &self,
        turn: &HarnessTurn,
        prompt: String,
    ) -> std::result::Result<(), HarnessDispatchError>;
    async fn event(
        &self,
    ) -> std::result::Result<Option<CorrelatedHarnessEvent>, HarnessDispatchError>;
    async fn resolve(
        &self,
        turn: &HarnessTurn,
        interaction: &HarnessInteraction,
        response: Value,
    ) -> std::result::Result<(), HarnessDispatchError>;
    async fn interrupt(&self, turn: &HarnessTurn) -> std::result::Result<(), HarnessDispatchError>;
    async fn steer(
        &self,
        _turn: &HarnessTurn,
        _prompt: String,
    ) -> std::result::Result<(), HarnessDispatchError> {
        Err(HarnessDispatchError::Rejected(
            "provider does not support in-session steering".into(),
        ))
    }
}

#[async_trait(?Send)]
pub trait HarnessHost {
    async fn connect(&self, cwd: &Path) -> Result<Rc<dyn HarnessConnection>>;
}

pub(crate) struct ExternalDriver {
    host: Rc<dyn HarnessHost>,
    continuation: Continuation,
    connection: Mutex<Option<Connected>>,
}

enum Continuation {
    Resume,
    CreateWithHandoff,
}

struct Connected {
    adapter: Rc<dyn HarnessConnection>,
    cwd: PathBuf,
    handle: String,
    active: Option<Active>,
}

struct Active {
    turn: HarnessTurn,
    epoch: u64,
    pending_request: Option<String>,
}

struct Observation {
    adapter: Rc<dyn HarnessConnection>,
    turn: HarnessTurn,
}

impl ExternalDriver {
    pub(crate) fn new(host: Rc<dyn HarnessHost>, descriptor: &HarnessInstanceDescriptor) -> Self {
        let continuation = if descriptor.capabilities.contains(&HarnessCapability::Resume) {
            Continuation::Resume
        } else {
            Continuation::CreateWithHandoff
        };
        Self {
            host,
            continuation,
            connection: Mutex::default(),
        }
    }

    async fn run(
        &self,
        runner: &ThreadRunner,
        id: EffectId,
        dispatch: HarnessDispatch,
    ) -> HarnessOutcome {
        let live = runner.live.for_generation(dispatch.through_seq);
        let before = live.watermark();
        let mut projected = Projection::default();
        let delivered = {
            let mut state = self.connection.lock().await;
            match Box::pin(self.dispatch(runner, &dispatch, &mut state)).await {
                Ok(Some(observation)) => Box::pin(runner.record_harness_acceptance(id, &dispatch))
                    .await
                    .map(|()| Some(observation))
                    .map_err(uncertain),
                outcome => outcome,
            }
        };
        let status = match delivered {
            Ok(Some(observation)) => read_events(&mut projected, &observation, &live).await,
            Ok(None) => HarnessStatus::Steered,
            Err(HarnessDispatchError::Rejected(message)) => match &dispatch.action {
                HarnessAction::Resolve { interaction, .. } => HarnessStatus::ResolutionRejected {
                    interaction: interaction.clone(),
                    message,
                },
                _ => HarnessStatus::Failed(message),
            },
            Err(HarnessDispatchError::Unknown(message)) => HarnessStatus::Unknown(message),
        };
        if matches!(dispatch.action, HarnessAction::Steer) {
            return HarnessOutcome {
                response: None,
                activities: Vec::new(),
                status,
            };
        }
        let mut state = self.connection.lock().await;
        match (&status, &mut *state) {
            (
                HarnessStatus::Waiting(interaction)
                | HarnessStatus::ResolutionRejected { interaction, .. },
                Some(connected),
            ) => {
                if let Some(active) = &mut connected.active {
                    active.pending_request = Some(interaction.request_id.clone());
                }
            }
            (HarnessStatus::Unknown(_), _) => drop(state.take()),
            (_, Some(connected)) => connected.active = None,
            _ => {}
        }
        projected.finish(status, &live, before)
    }

    async fn dispatch(
        &self,
        runner: &ThreadRunner,
        dispatch: &HarnessDispatch,
        connected: &mut Option<Connected>,
    ) -> std::result::Result<Option<Observation>, HarnessDispatchError> {
        runner
            .check_harness_fence(dispatch)
            .await
            .map_err(|error| match dispatch.action {
                HarnessAction::Start { .. } | HarnessAction::Steer => rejected(error),
                _ => uncertain(error),
            })?;
        let correlation = format!("{}:{}", runner.metadata.thread_id, dispatch.turn_id);
        match &dispatch.action {
            HarnessAction::Start { replace_uncertain } => {
                let Placement {
                    cwd,
                    chain,
                    previous_cwd,
                    mut handoff,
                    binding,
                } = runner.harness_state(dispatch).await.map_err(rejected)?;
                let head = chain.head();
                let prior_handle = head
                    .as_ref()
                    .map(|head| head.identity.provider_handle.as_str());
                let reuse = connected.as_ref().is_some_and(|current| {
                    Some(current.handle.as_str()) == prior_handle && current.cwd == cwd
                });
                let needs_new_session = prior_handle.is_some()
                    && !reuse
                    && matches!(self.continuation, Continuation::CreateWithHandoff);
                let needs_handoff = *replace_uncertain
                    || needs_new_session
                    || binding != ExternalBindingState::Ready
                    || head
                        .as_ref()
                        .is_some_and(|head| head.identity.instance != dispatch.instance)
                    || previous_cwd
                        .as_ref()
                        .is_some_and(|previous| *previous != cwd);
                let resume = if needs_handoff { None } else { prior_handle };
                if needs_handoff
                    && (handoff.is_none()
                        || (needs_new_session && binding == ExternalBindingState::Ready))
                {
                    handoff = Some(Handoff {
                        narrative: "Continue this thread from the previous provider session and address the latest request.".into(),
                        source_thread: NonZeroU64::new(dispatch.turn_id.saturating_sub(1)).map(|seq| ThreadCursor { scope_id: runner.scope.id(), seq }),
                        anchors: Vec::new(),
                        output_schema: None,
                    });
                }
                let prompt = runner
                    .harness_prompt(dispatch, handoff.as_ref().filter(|_| resume.is_none()))
                    .await
                    .map_err(rejected)?;
                if needs_handoff || !reuse {
                    drop(connected.take());
                    runner
                        .check_harness_fence(dispatch)
                        .await
                        .map_err(rejected)?;
                    let adapter = self.host.connect(&cwd).await.map_err(rejected)?;
                    runner
                        .check_harness_fence(dispatch)
                        .await
                        .map_err(rejected)?;
                    let handle = adapter.open(&cwd, resume).await.map_err(rejected)?;
                    if handle.trim().is_empty() || resume.is_some_and(|resume| resume != handle) {
                        return Err(HarnessDispatchError::Rejected(
                            "provider returned an invalid continuation identity".into(),
                        ));
                    }
                    if resume.is_none() {
                        Box::pin(runner.record_harness_handle(
                            dispatch,
                            &cwd,
                            chain,
                            handle.clone(),
                            handoff.as_ref(),
                        ))
                        .await
                        .map_err(rejected)?;
                    }
                    *connected = Some(Connected {
                        adapter,
                        cwd,
                        handle,
                        active: None,
                    });
                }
                let connection = connected.as_mut().expect("opened connection");
                let turn = HarnessTurn {
                    provider_handle: connection.handle.clone(),
                    logical_turn_id: correlation,
                };
                runner
                    .check_harness_fence(dispatch)
                    .await
                    .map_err(rejected)?;
                connection.active = Some(Active {
                    turn: turn.clone(),
                    epoch: dispatch.epoch,
                    pending_request: None,
                });
                connection.adapter.start(&turn, prompt).await?;
            }
            HarnessAction::Resolve {
                interaction,
                decision,
                answer,
                ..
            } => {
                let connection = matching_connection(connected, dispatch, &correlation)?;
                let active = connection
                    .active
                    .as_mut()
                    .expect("matched active provider turn");
                if active.turn.provider_handle != interaction.provider_handle
                    || active.pending_request.as_deref() != Some(interaction.request_id.as_str())
                {
                    return Err(HarnessDispatchError::Unknown(
                        "the originating provider interaction is unavailable".into(),
                    ));
                }
                let response = match interaction.kind {
                    HarnessInteractionKind::Approval => {
                        serde_json::json!({"approved": decision.approves()})
                    }
                    HarnessInteractionKind::Question => {
                        serde_json::json!({"approved": decision.approves(), "answer": answer})
                    }
                };
                runner
                    .check_harness_fence(dispatch)
                    .await
                    .map_err(uncertain)?;
                connection
                    .adapter
                    .resolve(&active.turn, interaction, response)
                    .await?;
                active.pending_request = None;
            }
            HarnessAction::Interrupt => {
                let connection = matching_connection(connected, dispatch, &correlation)?;
                let active = connection
                    .active
                    .as_ref()
                    .expect("matched active provider turn");
                runner
                    .check_harness_fence(dispatch)
                    .await
                    .map_err(uncertain)?;
                connection
                    .adapter
                    .interrupt(&active.turn)
                    .await
                    .map_err(uncertain)?;
            }
            HarnessAction::Steer => {
                let connection = matching_connection(connected, dispatch, &correlation)
                    .map_err(|error| HarnessDispatchError::Rejected(error.to_string()))?;
                let active = connection
                    .active
                    .as_ref()
                    .expect("matched active provider turn");
                if active.pending_request.is_some() {
                    return Err(HarnessDispatchError::Rejected(
                        "resolve the pending provider interaction before steering".into(),
                    ));
                }
                let prompt = runner
                    .harness_prompt(dispatch, None)
                    .await
                    .map_err(rejected)?;
                runner
                    .check_harness_fence(dispatch)
                    .await
                    .map_err(rejected)?;
                connection.adapter.steer(&active.turn, prompt).await?;
                return Ok(None);
            }
        }
        let connected = connected
            .as_ref()
            .expect("dispatch has a connected provider");
        let active = connected
            .active
            .as_ref()
            .expect("dispatch has a turn correlation");
        Ok(Some(Observation {
            adapter: connected.adapter.clone(),
            turn: active.turn.clone(),
        }))
    }
}

struct Placement {
    cwd: PathBuf,
    previous_cwd: Option<PathBuf>,
    chain: ProviderHandleChain,
    handoff: Option<Handoff>,
    binding: ExternalBindingState,
}

impl ThreadRunner {
    async fn record_harness_acceptance(
        &self,
        id: EffectId,
        dispatch: &HarnessDispatch,
    ) -> Result<()> {
        let key = receipt_key(id);
        loop {
            let base = self.scope.begin().await?;
            let read = ReadScopeCx::new(&*self.scope, &base);
            let mut receipt: HarnessReceipt = read_value(&read, &key)
                .await?
                .filter(|receipt: &HarnessReceipt| {
                    receipt.delivery == HarnessDelivery::Intended && &receipt.dispatch == dispatch
                })
                .ok_or(Error::InvalidService(
                    "external dispatch was retired before provider acknowledgement",
                ))?;
            receipt.delivery = HarnessDelivery::Accepted;
            let mut turn = TurnCx::new(&*self.scope, &base);
            turn.put(key.clone(), encode(&receipt)?)?;
            let commit = turn.into_commit();
            match commit_turn(
                &*self.scope,
                base,
                dispatch.epoch,
                self.profile.clock().now_ms(),
                commit,
            )
            .await
            {
                Err(siphon_durable::DurableError::Db(siphon_db::DbError::Conflict(_))) => continue,
                result => return Ok(result.map(|_| ())?),
            }
        }
    }

    async fn check_harness_fence(&self, dispatch: &HarnessDispatch) -> Result<()> {
        self.check_workspace_binding().await?;
        let reader = self.scope.reader();
        let snapshot = reader.snapshot().await?;
        let read = ReadScopeCx::at(reader, &snapshot);
        let metadata = read_metadata(&read).await?;
        let lease = snapshot.head().and_then(|head| head.lease);
        if !lease.is_some_and(|lease| {
            lease.owner == self.scope.writer()
                && lease.epoch == dispatch.epoch
                && self.profile.clock().now_ms() < lease.expires_at.physical_ms
        }) {
            return Err(siphon_durable::DurableError::EpochFenced(
                snapshot
                    .head()
                    .map(siphon_store::FenceInfo::from_head)
                    .map(Box::new),
            )
            .into());
        }
        if !matches!(metadata.driver_binding, DriverBinding::External { instance, .. } if instance == dispatch.instance)
            || metadata.workspace_id != dispatch.workspace_id
            || metadata.mode != self.metadata.mode
            || metadata.model != self.metadata.model
            || dispatch.instance.host != lease.expect("owned lease").owner
            || self.workspace_host != dispatch.instance.host
        {
            return Err(Error::InvalidService("external provider authority changed"));
        }
        Ok(())
    }

    async fn harness_state(&self, dispatch: &HarnessDispatch) -> Result<Placement> {
        let workspace = dispatch
            .workspace_id
            .as_deref()
            .ok_or(Error::InvalidService(
                "external execution requires a registered workspace",
            ))?;
        let root = self.profile.workspace_root(workspace).await?;
        let cwd = self
            .effective_root
            .as_ref()
            .ok_or(Error::InvalidService("external workspace is unavailable"))?
            .canonicalize()?;
        if cwd != root && !cwd.starts_with(&root) {
            return Err(Error::InvalidWorkspace);
        }
        let reader = self.scope.reader();
        let snapshot = reader.snapshot().await?;
        let read = ReadScopeCx::at(reader, &snapshot);
        let metadata = read_metadata(&read).await?;
        let DriverBinding::External { state: binding, .. } = metadata.driver_binding else {
            return Err(Error::InvalidService("external provider binding changed"));
        };
        let chain = read_value(&read, PROVIDER_HANDLE_CHAIN)
            .await?
            .unwrap_or_else(|| ProviderHandleChain::new(self.scope.id()));
        if chain.thread_scope() != self.scope.id() {
            return Err(Error::InvalidService(
                "provider continuation belongs to a different thread",
            ));
        }
        Ok(Placement {
            cwd,
            previous_cwd: read_value(&read, CHECKOUT).await?,
            chain,
            handoff: read_value(&read, HANDOFF).await?,
            binding,
        })
    }

    async fn record_harness_handle(
        &self,
        dispatch: &HarnessDispatch,
        cwd: &Path,
        previous: ProviderHandleChain,
        provider_handle: String,
        handoff: Option<&Handoff>,
    ) -> Result<()> {
        let mut chain = previous.clone();
        let lineage = if chain.head().is_none() {
            ProviderHandleLineage::Started
        } else {
            ProviderHandleLineage::Replaced
        };
        chain
            .append(
                chain.generation(),
                ContinuationIdentity {
                    instance: dispatch.instance.clone(),
                    provider_handle,
                },
                lineage,
            )
            .map_err(|error| Error::Extension(error.to_string()))?;
        #[cfg(debug_assertions)]
        octoii_core::verify::StateVerifier::provider_chain(&previous, &chain)
            .map_err(|error| Error::Extension(error.to_string()))?;
        loop {
            let base = self.scope.begin().await?;
            let read = ReadScopeCx::new(&*self.scope, &base);
            let mut metadata = read_metadata(&read).await?;
            let DriverBinding::External { instance, state } = &mut metadata.driver_binding else {
                return Err(Error::InvalidService("external provider binding changed"));
            };
            let stored: Option<ProviderHandleChain> =
                read_value(&read, PROVIDER_HANDLE_CHAIN).await?;
            if instance != &dispatch.instance
                || metadata.workspace_id != dispatch.workspace_id
                || stored.as_ref().is_some_and(|stored| stored != &previous)
                || (stored.is_none() && previous.generation() != 0)
            {
                return Err(Error::InvalidService(
                    "provider continuation changed before dispatch",
                ));
            }
            *state = ExternalBindingState::Ready;
            let mut turn = TurnCx::new(&*self.scope, &base);
            turn.put(META, encode(&metadata)?)?;
            turn.put(PROVIDER_HANDLE_CHAIN, encode(&chain)?)?;
            turn.put(CHECKOUT, encode(&cwd)?)?;
            if let Some(handoff) = handoff {
                turn.put(HANDOFF, encode(handoff)?)?;
            }
            let commit = turn.into_commit();
            match commit_turn(
                &*self.scope,
                base,
                dispatch.epoch,
                self.profile.clock().now_ms(),
                commit,
            )
            .await
            {
                Err(siphon_durable::DurableError::Db(siphon_db::DbError::Conflict(_))) => continue,
                result => return Ok(result.map(|_| ())?),
            }
        }
    }

    async fn harness_prompt(
        &self,
        dispatch: &HarnessDispatch,
        handoff: Option<&Handoff>,
    ) -> Result<String> {
        let reader = self.scope.reader();
        let snapshot = reader.snapshot().await?;
        let read = ReadScopeCx::at(reader, &snapshot);
        let mut prompt = String::new();
        if let Some(handoff) = handoff {
            prompt.push_str("# Handoff\n\n");
            prompt.push_str(&handoff.narrative);
            prompt.push_str("\n\n");
            if !handoff.anchors.is_empty() {
                prompt.push_str("Context references\n");
                prompt.push_str(&serde_json::to_string(&handoff.anchors)?);
                prompt.push_str("\n\n");
            }
            if let Some(schema) = &handoff.output_schema {
                prompt.push_str("Requested output schema\n");
                prompt.push_str(&schema.to_string());
                prompt.push_str("\n\n");
            }
            if let Some(cursor) = &handoff.source_thread
                && cursor.scope_id == self.scope.id()
                && cursor.seq.get() < dispatch.turn_id
            {
                let through = cursor.seq.get();
                for (_, bytes) in read
                    .read_events_range(through.saturating_sub(12).max(1)..=through)
                    .await?
                {
                    if let ThreadEvent::AssistantTurn(reply) = decode::<ThreadEvent>(&bytes)? {
                        prompt.push_str(&bounded(reply.text, 2_000));
                        prompt.push_str("\n\n");
                    }
                }
            }
        }
        let initial_len = prompt.len();
        let first_input = match dispatch.action {
            HarnessAction::Steer => dispatch.through_seq,
            _ => dispatch.turn_id,
        };
        for (_, bytes) in read
            .read_events_range(first_input..=dispatch.through_seq)
            .await?
        {
            match decode::<ThreadEvent>(&bytes)? {
                ThreadEvent::UserMessage { parts, .. } => {
                    for part in parts {
                        match part {
                            MessagePart::Content(InputContent::InputText { text }) => {
                                if !text.is_empty() {
                                    prompt.push_str(&text);
                                    prompt.push('\n');
                                }
                            }
                            _ => {
                                return Err(Error::InvalidService(
                                    "the external provider requires text input",
                                ));
                            }
                        }
                    }
                }
                event @ ThreadEvent::PeerExchange { .. } => {
                    if let Some(text) = event.peer_input() {
                        prompt.push_str(&text);
                        prompt.push('\n');
                    }
                }
                ThreadEvent::ChildSettled {
                    child_id,
                    completed_turn,
                } => {
                    prompt.push_str(&format!(
                        "Thread {child_id} settled at cursor {completed_turn}\n"
                    ));
                }
                ThreadEvent::ThreadSignal(message) => {
                    prompt.push_str(&format!("Message from another thread:\n{message}\n"));
                }
                ThreadEvent::WatchTriggered {
                    reason, payload, ..
                } => {
                    prompt.push_str(&reason);
                    if let Some(payload) = payload {
                        prompt.push_str(&format!("\nWatch event data: {payload}"));
                    }
                    prompt.push('\n');
                }
                _ => {}
            }
        }
        if prompt.len() == initial_len {
            return Err(Error::InvalidService("external turn has no text input"));
        }
        Ok(prompt)
    }
}

async fn read_value<T: serde::de::DeserializeOwned>(
    read: &ReadScopeCx<'_, impl siphon_durable::DurableReader>,
    key: &[u8],
) -> Result<Option<T>> {
    Ok(read
        .get(key)
        .await?
        .map(|value| decode(value.as_ref()))
        .transpose()?)
}

async fn read_metadata(
    read: &ReadScopeCx<'_, impl siphon_durable::DurableReader>,
) -> Result<ThreadMeta> {
    read_value(read, META)
        .await?
        .ok_or(Error::InvalidService("thread metadata is missing"))
}

fn matching_connection<'a>(
    connected: &'a mut Option<Connected>,
    dispatch: &HarnessDispatch,
    correlation: &str,
) -> std::result::Result<&'a mut Connected, HarnessDispatchError> {
    connected
        .as_mut()
        .filter(|connection| {
            connection.active.as_ref().is_some_and(|active| {
                active.epoch == dispatch.epoch && active.turn.logical_turn_id == correlation
            })
        })
        .ok_or_else(|| {
            HarnessDispatchError::Unknown(
                "the originating provider turn is unavailable under this lease".into(),
            )
        })
}

fn rejected(error: Error) -> HarnessDispatchError {
    HarnessDispatchError::Rejected(error.to_string())
}

fn uncertain(error: impl std::fmt::Display) -> HarnessDispatchError {
    HarnessDispatchError::Unknown(error.to_string())
}

impl StepDriver for ExternalDriver {
    fn reason<'a>(&'a self, _: &'a ThreadRunner, _: LlmTurnInput) -> ReasonFuture<'a> {
        Box::pin(async { Err(Error::UnsupportedTarget) })
    }

    fn harness<'a>(
        &'a self,
        runner: &'a ThreadRunner,
        id: EffectId,
        dispatch: HarnessDispatch,
    ) -> ReasonFuture<'a> {
        Box::pin(async move { Ok(encode(&self.run(runner, id, dispatch).await)?) })
    }
}

#[derive(Default)]
struct Projection {
    text: ProjectedText,
    reasoning: ProjectedText,
    activities: Vec<HarnessActivity>,
    activity_bytes: usize,
    activity_omitted: bool,
}

impl Projection {
    fn finish(mut self, status: HarnessStatus, live: &LiveEventBus, before: u64) -> HarnessOutcome {
        if self.text.truncated || self.reasoning.truncated || self.activity_omitted {
            self.activities.push(HarnessActivity::ProjectionLimit);
        }
        let response = (live.watermark() > before).then(|| LlmResponse {
            text: self.text.value,
            reasoning: (!self.reasoning.value.is_empty()).then_some(self.reasoning.value),
            tool_calls: Vec::new(),
            usage: Default::default(),
            context_tokens: None,
            live_watermark: Some(live.watermark()),
            generation: live.generation(),
            model_id: None,
            duration_ms: None,
            thinking_ms: None,
            turn_id: None,
        });
        HarnessOutcome {
            response,
            activities: self.activities,
            status,
        }
    }
}

async fn read_events(
    projected: &mut Projection,
    observation: &Observation,
    live: &LiveEventBus,
) -> HarnessStatus {
    loop {
        let CorrelatedHarnessEvent { turn, event } = match observation.adapter.event().await {
            Ok(Some(event)) => event,
            Ok(None) => {
                return HarnessStatus::Unknown(
                    "provider disconnected before confirming the turn".into(),
                );
            }
            Err(error) => return HarnessStatus::Unknown(error.to_string()),
        };
        if turn != observation.turn {
            return HarnessStatus::Unknown(
                "provider reported an event for a different turn".into(),
            );
        }
        match event {
            HarnessEvent::Text(text) => {
                project_delta(&mut projected.text, text, live, LiveEvent::TokenDelta)
            }
            HarnessEvent::Reasoning(text) => project_delta(
                &mut projected.reasoning,
                text,
                live,
                LiveEvent::ReasoningDelta,
            ),
            HarnessEvent::Activity(activity) => {
                if let HarnessActivity::ToolUpdate {
                    request_id, status, ..
                } = &activity
                {
                    live.publish(LiveEvent::ToolProgress {
                        call_id: request_id.clone(),
                        message: status.clone(),
                    });
                }
                if let Ok(wire) = encode(&activity)
                    && projected.activities.len() < 24
                    && projected.activity_bytes + wire.len() < 16_000
                {
                    projected.activity_bytes += wire.len();
                    projected.activities.push(activity);
                } else {
                    projected.activity_omitted = true;
                }
            }
            HarnessEvent::Interaction(interaction) => {
                if interaction.provider_handle != turn.provider_handle
                    || interaction.request_id.is_empty()
                    || !encode(&interaction).is_ok_and(|wire| wire.len() <= 4096)
                {
                    return HarnessStatus::Unknown(
                        "provider interaction had an invalid identity or payload".into(),
                    );
                }
                return HarnessStatus::Waiting(interaction);
            }
            HarnessEvent::Completed => return HarnessStatus::Completed,
            HarnessEvent::Cancelled => return HarnessStatus::Cancelled,
            HarnessEvent::Failed(message) => return HarnessStatus::Failed(bounded(message, 2048)),
            HarnessEvent::Unknown(message) => {
                return HarnessStatus::Unknown(bounded(message, 2048));
            }
        }
    }
}

fn bounded(mut text: String, limit: usize) -> String {
    text.truncate(text.floor_char_boundary(text.len().min(limit)));
    text
}

#[derive(Default)]
struct ProjectedText {
    value: String,
    escaped_bytes: usize,
    truncated: bool,
}

fn project_delta(
    buffer: &mut ProjectedText,
    delta: String,
    live: &LiveEventBus,
    event: fn(String) -> LiveEvent,
) {
    let delta = buffer.append(delta);
    if !delta.is_empty() {
        live.publish(event(delta));
    }
}

impl ProjectedText {
    fn append(&mut self, mut delta: String) -> String {
        const MAX_ESCAPED_BYTES: usize = 8_000;
        if self.truncated {
            delta.clear();
            return delta;
        }
        // Budget the JSON result including quotes, escapes and control characters.
        for (index, character) in delta.char_indices() {
            let width = match character {
                '"' | '\\' => 2,
                '\u{0}'..='\u{1f}' => 6,
                _ => character.len_utf8(),
            };
            if self.escaped_bytes + width > MAX_ESCAPED_BYTES {
                delta.truncate(index);
                self.truncated = true;
                break;
            }
            self.escaped_bytes += width;
        }
        self.value.push_str(&delta);
        delta
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use std::{cell::RefCell, collections::VecDeque};

    use octoii_client::TurnOutcome;
    use octoii_core::{
        agent::{ApprovalDecision, ApprovalIntent},
        catalog::{HarnessInstanceDescriptor, harness_instance_key},
        driver::{HarnessDriverKind, HarnessInstanceRef},
        extension::LocalFuture,
        permissions::{Mode, Sandbox},
    };
    use siphon_db::KeyRange;

    use super::*;
    use crate::{
        ExecutionHost, LocalProfile, LocalScope, Node, NodeConfig, WorkspaceTools,
        node::tests::{TestHost, message, user_message},
    };

    #[derive(Default)]
    struct MockState {
        starts: Vec<HarnessTurn>,
        prompts: Vec<String>,
        opens: usize,
        next: VecDeque<HarnessEvent>,
        approvals: Vec<String>,
        steers: Vec<(HarnessTurn, String)>,
        on_event: Option<Rc<tokio::sync::Notify>>,
    }

    struct Host(Rc<RefCell<MockState>>);

    impl ExecutionHost for Host {
        fn workspace<'a>(
            &'a self,
            profile: &'a LocalProfile,
            metadata: &'a ThreadMeta,
            prepared: Option<&'a Path>,
        ) -> LocalFuture<'a, WorkspaceTools> {
            static TEST_HOST: TestHost = TestHost {
                sandbox: Sandbox::Confined,
            };
            TEST_HOST.workspace(profile, metadata, prepared)
        }

        fn harness<'a>(
            &'a self,
            profile: &'a LocalProfile,
            metadata: &'a ThreadMeta,
            _: &'a HarnessInstanceDescriptor,
        ) -> LocalFuture<'a, Rc<dyn HarnessHost>> {
            Box::pin(async move {
                let summary = profile
                    .thread(&metadata.thread_id)
                    .await
                    .map_err(|error| error.to_string())?;
                let scope = profile
                    .scope(summary.scope_id)
                    .map_err(|error| error.to_string())?;
                Ok(Rc::new(MockAdapter {
                    state: self.0.clone(),
                    scope: Rc::new(scope),
                    correlation: RefCell::default(),
                }) as Rc<dyn HarnessHost>)
            })
        }
    }

    struct MockAdapter {
        state: Rc<RefCell<MockState>>,
        scope: Rc<LocalScope>,
        correlation: RefCell<Option<HarnessTurn>>,
    }

    #[async_trait(?Send)]
    impl HarnessHost for MockAdapter {
        async fn connect(&self, _: &Path) -> Result<Rc<dyn HarnessConnection>> {
            Ok(Rc::new(Self {
                state: self.state.clone(),
                scope: self.scope.clone(),
                correlation: RefCell::default(),
            }))
        }
    }

    #[async_trait(?Send)]
    impl HarnessConnection for MockAdapter {
        async fn open(&self, _: &Path, resume: Option<&str>) -> Result<String> {
            let mut state = self.state.borrow_mut();
            state.opens += 1;
            Ok(resume.map_or_else(|| format!("handle-{}", state.opens), str::to_owned))
        }

        async fn start(
            &self,
            turn: &HarnessTurn,
            prompt: String,
        ) -> std::result::Result<(), HarnessDispatchError> {
            let written = receipts(&self.scope).await;
            let receipt = written
                .iter()
                .find(|receipt| receipt.delivery == HarnessDelivery::Intended)
                .expect("write-ahead dispatch must already be durable at provider start");
            assert!(
                turn.logical_turn_id
                    .ends_with(&format!(":{}", receipt.dispatch.turn_id))
            );
            self.state.borrow_mut().prompts.push(prompt);
            self.state.borrow_mut().starts.push(turn.clone());
            self.correlation.replace(Some(turn.clone()));
            Ok(())
        }

        async fn event(
            &self,
        ) -> std::result::Result<Option<CorrelatedHarnessEvent>, HarnessDispatchError> {
            loop {
                if let Some(event) = self.state.borrow_mut().next.pop_front() {
                    return Ok(Some(CorrelatedHarnessEvent {
                        turn: self.correlation.borrow().as_ref().unwrap().clone(),
                        event,
                    }));
                }
                let Some(wait) = self.state.borrow().on_event.clone() else {
                    return Ok(None);
                };
                wait.notified().await;
            }
        }

        async fn resolve(
            &self,
            _: &HarnessTurn,
            interaction: &HarnessInteraction,
            _: Value,
        ) -> std::result::Result<(), HarnessDispatchError> {
            self.state
                .borrow_mut()
                .approvals
                .push(interaction.request_id.clone());
            Ok(())
        }

        async fn interrupt(
            &self,
            _: &HarnessTurn,
        ) -> std::result::Result<(), HarnessDispatchError> {
            Ok(())
        }

        async fn steer(
            &self,
            turn: &HarnessTurn,
            prompt: String,
        ) -> std::result::Result<(), HarnessDispatchError> {
            let written = receipts(&self.scope).await;
            assert!(
                written
                    .iter()
                    .any(|receipt| receipt.delivery == HarnessDelivery::Intended
                        && matches!(receipt.dispatch.action, HarnessAction::Steer))
            );
            let mut state = self.state.borrow_mut();
            state.steers.push((turn.clone(), prompt));
            state.next.push_back(HarnessEvent::Completed);
            state.on_event.as_ref().unwrap().notify_one();
            Ok(())
        }
    }

    async fn receipts(scope: &LocalScope) -> Vec<HarnessReceipt> {
        let reader = scope.reader();
        let snapshot = reader.snapshot().await.unwrap();
        reader
            .range(&snapshot, KeyRange::prefix(b"harness/dispatch/"))
            .await
            .unwrap()
            .into_values()
            .map(|value| decode(value.as_ref()).unwrap())
            .collect()
    }

    async fn fixture(
        state: Rc<RefCell<MockState>>,
    ) -> (
        tempfile::TempDir,
        Rc<Node>,
        octoii_core::catalog::ThreadSummary,
    ) {
        let directory = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(&directory.path().join("profile"))
            .await
            .unwrap();
        let workspace = directory.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let workspace = profile.register_workspace(workspace).await.unwrap();
        let identity = HarnessInstanceRef {
            driver: HarnessDriverKind::Codex,
            host: profile.device_id(),
            instance_id: "fixture".into(),
        };
        profile
            .set_catalog(
                harness_instance_key(&identity),
                &HarnessInstanceDescriptor {
                    identity: identity.clone(),
                    name: "Fixture".into(),
                    notes: "Fixture".into(),
                    capabilities: Default::default(),
                },
            )
            .await
            .unwrap();
        let thread = profile
            .create_harness_thread(
                "Test".into(),
                "test-model".into(),
                &workspace.id,
                Mode::Default,
                identity,
                None,
            )
            .await
            .unwrap();
        (
            directory,
            Rc::new(Node::new(
                profile,
                NodeConfig::default(),
                Rc::new(Host(state)),
            )),
            thread,
        )
    }

    #[tokio::test]
    async fn peer_merge_preserves_complete_input_for_native_and_harness_turns() {
        use octoii_core::agent::{
            InboxItem, InboxSignal, THREAD_SIGNAL_TOPIC, ThreadDispatchKind, ThreadSignal,
        };
        use siphon_store::ScopeId;

        let state = Rc::new(RefCell::new(MockState::default()));
        state.borrow_mut().next.push_back(HarnessEvent::Completed);
        let (_directory, node, thread) = Box::pin(fixture(state.clone())).await;
        let open = node.open_thread(&thread.id).await.unwrap();
        let mut session = node.thread_session(&open).await.unwrap();
        let body = format!("{}\ncomplete fork output", "é".repeat(6000));
        let source = ScopeId([23; 16]);
        let sender = ScopeId([30; 16]);
        let signal = ThreadSignal {
            sender,
            text: body.clone(),
            caller_mode: Mode::Default,
            kind: ThreadDispatchKind::MergeBack,
            merge_source: Some(source),
            artifacts: vec!["report-data".into()],
            handoff: None,
            action: Default::default(),
            settlement_request: None,
        };
        session
            .submit(
                &node,
                InboxItem::Signal(InboxSignal {
                    id: [10; 16],
                    topic: std::str::from_utf8(THREAD_SIGNAL_TOPIC).unwrap().to_owned(),
                    payload: serde_json::json!(signal),
                }),
            )
            .await
            .unwrap();
        let events = node.profile().history(&thread.id).await.unwrap();
        let prompts = &state.borrow().prompts;
        assert_eq!(prompts.len(), 1);
        let input = crate::history::history(events.iter().map(|(_, event)| event));
        let native_text = match &input[0] {
            octoii_core::llm::LlmMessage::Content(parts) => match &parts[..] {
                [InputContent::InputText { text }] => text,
                _ => panic!("expected peer text input"),
            },
            _ => panic!("expected inbound merge"),
        };
        assert!(prompts[0].contains(native_text));
        for expected in [
            &body,
            &hex::encode(source.0),
            &hex::encode(sender.0),
            "report-data",
        ] {
            assert!(native_text.contains(expected));
        }
        assert!(
            matches!(&events[0].1, ThreadEvent::PeerExchange {peer_thread, excerpt, ..}
            if peer_thread == &hex::encode(source.0) && excerpt.len() < body.len())
        );
    }

    #[tokio::test]
    async fn uncertain_delivery_is_held_and_explicit_input_has_a_new_identity() {
        let state = Rc::new(RefCell::new(MockState::default()));
        let (_directory, node, thread) = Box::pin(fixture(state.clone())).await;
        let open = node.open_thread(&thread.id).await.unwrap();
        let scope = node.profile().scope(thread.scope_id).unwrap();
        let mut session = node.thread_session(&open).await.unwrap();
        let device = node.profile().device_id();
        let turn = session
            .submit(&node, message(device, "first"))
            .await
            .unwrap();
        assert!(
            matches!(turn, TurnOutcome::Complete(events) if events.iter().any(|(_, event)| matches!(event, ThreadEvent::InterruptNotice { .. })))
        );
        assert_eq!(receipts(&scope).await[0].delivery, HarnessDelivery::Unknown);
        let before: ProviderHandleChain = read_value(
            &ReadScopeCx::at(scope.reader(), &scope.reader().snapshot().await.unwrap()),
            PROVIDER_HANDLE_CHAIN,
        )
        .await
        .unwrap()
        .unwrap();
        session.drive(&node).await.unwrap();
        assert_eq!(state.borrow().starts.len(), 1);

        state.borrow_mut().next.push_back(HarnessEvent::Completed);
        session
            .submit(&node, message(device, "explicit next turn"))
            .await
            .unwrap();
        let after: ProviderHandleChain = read_value(
            &ReadScopeCx::at(scope.reader(), &scope.reader().snapshot().await.unwrap()),
            PROVIDER_HANDLE_CHAIN,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(after.generation(), 2);
        octoii_core::verify::StateVerifier::provider_chain(&before, &after).unwrap();
        let state = state.borrow();
        let started = &state.starts;
        assert_ne!(started[0].logical_turn_id, started[1].logical_turn_id);
        assert_ne!(started[0].provider_handle, started[1].provider_handle);
    }

    #[tokio::test]
    async fn create_only_provider_reuses_warm_session_and_records_cold_handoff() {
        let provider = Rc::new(RefCell::new(MockState::default()));
        let (_directory, node, thread) = Box::pin(fixture(provider.clone())).await;
        let open = node.open_thread(&thread.id).await.unwrap();
        let scope = node.profile().scope(thread.scope_id).unwrap();
        let mut session = node.thread_session(&open).await.unwrap();
        let device = node.profile().device_id();

        for prompt in ["first", "warm follow-up"] {
            provider
                .borrow_mut()
                .next
                .push_back(HarnessEvent::Completed);
            session
                .submit(&node, message(device, prompt))
                .await
                .unwrap();
        }
        assert_eq!(provider.borrow().opens, 1);

        session.close().await;
        session.prepare(&node, None).await.unwrap();
        provider
            .borrow_mut()
            .next
            .push_back(HarnessEvent::Completed);
        session
            .submit(&node, message(device, "cold follow-up"))
            .await
            .unwrap();

        let snapshot = scope.reader().snapshot().await.unwrap();
        let read = ReadScopeCx::at(scope.reader(), &snapshot);
        let chain: ProviderHandleChain = read_value(&read, PROVIDER_HANDLE_CHAIN)
            .await
            .unwrap()
            .unwrap();
        let handoff: Handoff = read_value(&read, HANDOFF).await.unwrap().unwrap();
        assert_eq!(chain.generation(), 2);
        assert_eq!(handoff.source_thread.unwrap().scope_id, scope.id());
        let provider = provider.borrow();
        assert_eq!(provider.opens, 2);
        assert_eq!(
            provider.starts[0].provider_handle,
            provider.starts[1].provider_handle
        );
        assert_ne!(
            provider.starts[1].provider_handle,
            provider.starts[2].provider_handle
        );
    }

    #[tokio::test]
    async fn steer_dispatches_under_the_original_turn_while_observation_is_active() {
        use octoii_core::agent::InboxItem;

        let state = Rc::new(RefCell::new(MockState {
            on_event: Some(Rc::default()),
            ..MockState::default()
        }));
        let (_directory, node, thread) = Box::pin(fixture(state.clone())).await;
        let scope = node.profile().scope(thread.scope_id).unwrap();
        let device = node.profile().device_id();
        tokio::task::LocalSet::new()
            .run_until(Box::pin(async {
                let steer = async {
                    let mut changes = scope
                        .reader()
                        .watch_range(KeyRange::prefix(b"harness/dispatch/"))
                        .await
                        .unwrap();
                    while !receipts(&scope)
                        .await
                        .iter()
                        .any(|receipt| receipt.delivery == HarnessDelivery::Accepted)
                    {
                        changes.recv().await.unwrap().unwrap();
                    }
                    Box::pin(node.submit(
                        &thread.id,
                        InboxItem::Steer(user_message(device, "continue with the new direction")),
                    ))
                    .await
                    .unwrap()
                };
                tokio::time::timeout(std::time::Duration::from_secs(5), async {
                    let (started, steered) = tokio::join!(
                        Box::pin(node.submit(&thread.id, message(device, "first"))),
                        Box::pin(steer),
                    );
                    assert!(matches!(started.unwrap(), TurnOutcome::Complete(_)));
                    assert!(matches!(steered, TurnOutcome::Queued));
                })
                .await
                .expect("steer must not wait for the observed turn to finish");
            }))
            .await;
        {
            let state = state.borrow();
            let [start] = state.starts.as_slice() else {
                panic!("steer started a different turn");
            };
            let [(turn, prompt)] = state.steers.as_slice() else {
                panic!("steer was not dispatched exactly once");
            };
            assert_eq!(turn, start);
            assert_eq!(prompt.trim(), "continue with the new direction");
        }
        assert!(receipts(&scope).await.iter().any(|receipt| {
            receipt.delivery == HarnessDelivery::Confirmed
                && matches!(receipt.dispatch.action, HarnessAction::Steer)
        }));
    }

    #[tokio::test]
    async fn only_the_fenced_winning_resolution_is_forwarded() {
        let state = Rc::new(RefCell::new(MockState::default()));
        state
            .borrow_mut()
            .next
            .push_back(HarnessEvent::Interaction(HarnessInteraction {
                provider_handle: "handle-1".into(),
                request_id: "provider-request".into(),
                kind: HarnessInteractionKind::Approval,
                payload: serde_json::json!({"command":"pwd"}),
            }));
        let (_directory, node, thread) = Box::pin(fixture(state.clone())).await;
        let open = node.open_thread(&thread.id).await.unwrap();
        let mut session = node.thread_session(&open).await.unwrap();
        let device = node.profile().device_id();
        let TurnOutcome::Complete(events) = session
            .submit(&node, message(device, "first"))
            .await
            .unwrap()
        else {
            panic!("turn was not started");
        };
        let request = events
            .into_iter()
            .find_map(|(_, event)| match event {
                ThreadEvent::ApprovalRequested(request) => Some(request),
                _ => None,
            })
            .unwrap();
        let intent = ApprovalIntent::respond(&request, ApprovalDecision::Approve, None).unwrap();
        let cursor = session
            .stage_approval(&node, intent.clone().into())
            .await
            .unwrap()
            .unwrap();
        session.stage_approval(&node, intent.into()).await.unwrap();
        state.borrow_mut().next.push_back(HarnessEvent::Completed);
        session.finish_turn(&node, cursor).await.unwrap();
        assert_eq!(state.borrow().approvals, ["provider-request"]);
        let scope = node.profile().scope(thread.scope_id).unwrap();
        assert!(receipts(&scope).await.iter().any(|receipt| {
            receipt.delivery == HarnessDelivery::Confirmed && matches!(&receipt.dispatch.action, HarnessAction::Resolve { resolved_by, interaction, .. }
                if *resolved_by == device && interaction.request_id == "provider-request")
        }));
    }
}
