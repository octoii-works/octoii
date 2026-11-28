mod io;
mod script;
mod state;
mod tools;
mod transition;
mod watch;

use std::collections::{BTreeMap, BTreeSet};

use bytes::Bytes;
use siphon_db::{DbError, ScopeTx};
use siphon_durable::{
    Directive, DurableError, DurableEvent, DurableHandler, EffectOutcome, HandlerError,
};
use siphon_store::StoreError;
use thiserror::Error;

pub use io::{
    drain_inbox, forward_inbox, inbox_signal, propose_inbox, read_timeline, submit_inbox,
};
pub use script::script_key;
pub use state::*;
pub use watch::*;

use script::SCRIPT_RESUME_TOPIC;
use transition::Transition;

use crate::permissions::{Bounds, Grants};
use crate::schema::{ARTIFACT_INDEX, INBOX, META, STATE, VIEW_INDEX, decode, view_key};

pub const INBOX_TOPIC: &[u8] = b"octoii.inbox";
const VIEW_INBOX_TOPIC: &[u8] = b"octoii.inbox.view";
const START_QUEUED_TURN_TOPIC: &[u8] = b"octoii.queue.start";
pub const USER_MESSAGE_TOPIC: &[u8] = b"octoii.user.message";
pub const USER_STEER_TOPIC: &[u8] = b"octoii.user.steer";
pub const USER_CANCEL_TOPIC: &[u8] = b"octoii.user.cancel";
pub const APPROVAL_TOPIC: &[u8] = b"octoii.approval.resolve";
pub const WATCH_TOPIC: &[u8] = b"octoii.watch.trigger";
pub const THREAD_SIGNAL_TOPIC: &[u8] = b"octoii.thread.signal";
pub const REVIEW_EFFECT_KIND: &[u8] = b"llm.review";
pub const GRANT_EFFECT_KIND: &[u8] = b"catalog.grant";
pub const LLM_EFFECT_KIND: &[u8] = b"llm.turn";
pub const TOOL_EFFECT_PREFIX: &str = "tool.";

const CONTROL_KEYS: [&[u8]; 4] = [META, STATE, VIEW_INDEX, ARTIFACT_INDEX];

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
}

/// Pure thread transitions. External work is expressed as Siphon directives.
#[derive(Default)]
pub struct AgentMachine {
    policies: BTreeMap<String, AgentToolPolicy>,
    bounds: Bounds,
    grants: Grants,
}

impl AgentMachine {
    pub fn new(policies: BTreeMap<String, AgentToolPolicy>) -> Self {
        Self {
            policies,
            bounds: Bounds::default(),
            grants: Grants::default(),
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

    fn transition(
        &mut self,
        tx: &mut ScopeTx,
        event: DurableEvent,
    ) -> Result<Vec<Directive>, AgentError> {
        // Siphon retains pending jobs and delivers interruptions during takeover.
        if matches!(
            event,
            DurableEvent::LeaseAcquired { .. } | DurableEvent::LeaseLost
        ) {
            return Ok(Vec::new());
        }
        let mut transition = Transition::new(tx)?;
        match event {
            DurableEvent::Signal { topic, payload, .. } => {
                transition.signal(&topic, payload, &self.policies)?;
            }
            DurableEvent::Alarm { id, scheduled_at } => transition.alarm(id, scheduled_at)?,
            DurableEvent::EffectFinished { id, outcome } => {
                transition.finish_effect(
                    id,
                    outcome,
                    &self.policies,
                    &self.bounds,
                    &mut self.grants,
                )?;
            }
            DurableEvent::LeaseAcquired { .. } | DurableEvent::LeaseLost => unreachable!(),
        }
        transition.commit()
    }
}

impl DurableHandler for AgentMachine {
    fn read_keys(&self, event: &DurableEvent) -> Vec<Bytes> {
        let mut keys: Vec<_> = CONTROL_KEYS.into_iter().map(Bytes::from_static).collect();
        match event {
            DurableEvent::Signal { topic, payload, .. }
                if topic.as_ref() == INBOX_TOPIC && payload.starts_with(INBOX) =>
            {
                keys.push(payload.clone());
            }
            DurableEvent::Signal { topic, payload, .. } if topic.as_ref() == VIEW_INBOX_TOPIC => {
                if let Ok(notice) = decode::<ViewInboxNotice>(payload)
                    && notice.key.starts_with(INBOX)
                {
                    keys.extend([Bytes::from(notice.key), view_key(&notice.id)]);
                }
            }
            DurableEvent::Signal { topic, payload, .. }
                if topic.as_ref() == SCRIPT_RESUME_TOPIC =>
            {
                if let Ok(outer_id) = std::str::from_utf8(payload) {
                    keys.push(script_key(outer_id));
                }
            }
            DurableEvent::EffectFinished {
                outcome: EffectOutcome::Completed(bytes),
                ..
            } => {
                if let Ok(result) = decode::<ToolEffectOutput>(bytes) {
                    let targets = result
                        .views
                        .iter()
                        .map(|mutation| view_key(mutation.id()))
                        .collect::<BTreeSet<_>>();
                    keys.extend(targets);
                }
            }
            _ => {}
        }
        keys
    }

    fn handle(
        &mut self,
        tx: &mut ScopeTx,
        event: DurableEvent,
    ) -> Result<Vec<Directive>, HandlerError> {
        self.transition(tx, event)
            .map_err(|error| HandlerError::new(error.to_string()))
    }
}
