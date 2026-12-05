mod approval;
mod checkpoint;
mod codemode;
mod harness;
mod interceptor;
mod io;
mod script;
mod state;
mod tool_receipt;
mod tools;
mod transition;
mod watch;

use std::collections::BTreeMap;

use octoii_e2ee::{DeviceId, ScopeId};
use siphon_db::DbError;
use siphon_durable::{
    Clock, DurableError, DurableEvent, DurableHandler, DurableScope, HandlerError, TurnCx,
};
use siphon_store::StoreError;
use thiserror::Error;

pub use approval::{
    ApprovalError, ApprovalIntent, SignedApprovalResolution, ToolApproval, ToolApprovalRequirement,
};
pub use checkpoint::{retained_turn_id, revert_thread_checkpoint, turn_checkpoint};
pub use codemode::{
    CodeModeIntent, CodeModeOperation, CodeModeReceipt, CodeModeStatus, MAX_CODE_MODE_SOURCE,
};
pub use interceptor::{ActDecision, TurnInterceptor};
pub use io::{
    ContextReadMode, drain_inbox, forward_inbox, inbox_signal, propose_inbox, read_timeline,
    read_timeline_entry, read_timeline_tail, read_window_events, submit_inbox,
};
pub use script::{script_call_id, script_key};
pub use state::*;
pub(crate) use tool_receipt::KEY_FIELD as TOOL_IDEMPOTENCY_KEY;
pub use tool_receipt::ToolIdempotency;
pub use watch::*;

use transition::Transition;

use crate::permissions::{Bounds, Grants};

pub const INBOX_TOPIC: &[u8] = b"octoii.inbox";
const LOCAL_INBOX_TOPIC: &[u8] = b"octoii.local-inbox";
const START_PENDING_TURN_TOPIC: &[u8] = b"octoii.queue.start";
pub const USER_MESSAGE_TOPIC: &[u8] = b"octoii.user.message";
pub const USER_STEER_TOPIC: &[u8] = b"octoii.user.steer";
pub const USER_CANCEL_TOPIC: &[u8] = b"octoii.user.cancel";
pub const WATCH_TOPIC: &[u8] = b"octoii.watch.trigger";
pub const THREAD_SIGNAL_TOPIC: &[u8] = b"octoii.thread.signal";
pub const SETTLEMENT_SUBSCRIPTION_TOPIC: &[u8] = b"octoii.thread.subscribe";
pub const THREAD_SETTLED_TOPIC: &[u8] = b"octoii.thread.settled";
pub const REVIEW_EFFECT_KIND: &[u8] = b"llm.review";
pub const GRANT_EFFECT_KIND: &[u8] = b"catalog.grant";
pub const LLM_EFFECT_KIND: &[u8] = b"llm.turn";
pub const TOOL_EFFECT_PREFIX: &str = "tool.";
pub const MANAGED_RECONCILE_EFFECT_KIND: &[u8] = b"tool.reconcile_managed";

#[derive(Debug, Error)]
pub enum AgentError {
    #[error(transparent)]
    Db(#[from] DbError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    Durable(#[from] DurableError),
    #[error(transparent)]
    Codec(#[from] serde_json::Error),
    #[error("invalid agent transition: {0}")]
    Invalid(&'static str),
    #[error(
        "settlement watch {0} lacks a saved target turn cursor. Resolve it on the previous version before cutting over to a fresh profile"
    )]
    UnanchoredSettlementWatch(crate::schema::WatchId),
    #[error(
        "invalid settlement reply: {0}. Drain legacy replies on the previous version before cutting over to a fresh profile"
    )]
    SettlementReply(#[source] serde_json::Error),
    #[error("finish the current turn and any pending wake before restoring a checkpoint")]
    RevertRequiresIdle,
    #[error("turn {0} has no retained checkpoint")]
    UnknownCheckpoint(u64),
}

/// Pure thread transitions. External work is expressed as Siphon directives.
pub struct AgentMachine {
    scope_id: ScopeId,
    now_ms: Box<dyn Fn() -> u64>,
    approval_epoch: Option<u64>,
    authorize_approval: Box<dyn Fn(DeviceId) -> bool>,
    policies: BTreeMap<String, AgentToolPolicy>,
    bounds: Bounds,
    grants: Grants,
    interceptor: Option<Box<dyn TurnInterceptor>>,
}

impl AgentMachine {
    pub fn new(
        scope_id: ScopeId,
        clock: impl Clock + 'static,
        policies: BTreeMap<String, AgentToolPolicy>,
    ) -> Self {
        Self {
            scope_id,
            now_ms: Box::new(move || clock.now_ms()),
            approval_epoch: None,
            authorize_approval: Box::new(|_| false),
            policies,
            bounds: Bounds::default(),
            grants: Grants::default(),
            interceptor: None,
        }
    }

    pub fn with_permissions(mut self, bounds: Bounds, grants: Grants) -> Self {
        self.bounds = bounds;
        self.grants = grants;
        self
    }

    pub fn replace_grants(&mut self, grants: Grants) {
        self.grants = grants;
    }

    pub fn with_turn_interceptor(mut self, policy: Option<Box<dyn TurnInterceptor>>) -> Self {
        self.interceptor = policy;
        self
    }

    pub fn with_approval_authorizer(
        mut self,
        authorize: impl Fn(DeviceId) -> bool + 'static,
    ) -> Self {
        self.authorize_approval = Box::new(authorize);
        self
    }

    /// Restore the current locally owned engine epoch when replacing the handler.
    pub fn set_approval_epoch(&mut self, epoch: Option<u64>) {
        self.approval_epoch = epoch;
    }

    async fn transition<S: DurableScope>(
        &mut self,
        cx: &mut TurnCx<'_, S>,
        event: DurableEvent,
    ) -> Result<(), AgentError> {
        match event {
            DurableEvent::LeaseAcquired { epoch } => {
                self.approval_epoch = Some(epoch);
            }
            DurableEvent::LeaseLost => {
                self.approval_epoch = None;
                return Ok(());
            }
            _ => {}
        }
        let mut transition = Transition::new(
            cx,
            self.scope_id,
            self.now_ms.as_ref(),
            self.approval_epoch,
            self.authorize_approval.as_ref(),
            self.interceptor.as_deref(),
        )
        .await?;
        match event {
            DurableEvent::Signal { topic, payload, .. } => {
                transition
                    .signal(&topic, payload, &self.policies, &self.bounds, &self.grants)
                    .await?;
            }
            DurableEvent::Alarm { id, scheduled_at } => transition.alarm(id, scheduled_at).await?,
            DurableEvent::EffectFinished { id, outcome } => {
                transition
                    .finish_effect(id, outcome, &self.policies, &self.bounds, &mut self.grants)
                    .await?;
            }
            DurableEvent::LeaseAcquired { .. } => return transition.rearm_settlement_watches(),
            DurableEvent::LeaseLost => unreachable!(),
        }
        transition.commit()
    }
}

impl DurableHandler for AgentMachine {
    async fn handle<S: DurableScope>(
        &mut self,
        cx: &mut TurnCx<'_, S>,
        event: DurableEvent,
    ) -> siphon_durable::Result<()> {
        self.transition(cx, event)
            .await
            .map_err(|error| match error {
                AgentError::Durable(error) => error,
                error => HandlerError::new(error.to_string()).into(),
            })
    }
}
