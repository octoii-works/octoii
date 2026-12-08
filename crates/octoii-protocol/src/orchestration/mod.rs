//! Portable request, receipt, and read-only view types for Proc orchestration.
//!
//! The resident derives the caller, destination Session, and mailbox envelope
//! metadata. Validation here checks shape and bounds without resolving targets
//! or authorizing an operation.

use std::collections::{BTreeMap, BTreeSet};

use octoii_core::{
    AccessMode, ArtifactLink, ContextMode, DriverKind, HostId, MAX_MAILBOX_ARTIFACTS,
    MAX_MAILBOX_BODY_BYTES, MailboxEnvelope, MailboxError, ProcBudget, ProcHost, ProcId,
    ProcInstance, ProcIsolation, ProcKind, ProcRecord, ProcRef, ProcState, ProcTarget, SessionId,
    SystemEvent, WorktreeDelivery,
};
use serde::{Deserialize, Serialize};

pub const MAX_BRIEF_BYTES: usize = 16 * 1024;
/// Largest unsealed body. The resident externalizes any body above
/// `MAX_MAILBOX_BODY_BYTES` when composing the actual mailbox envelope.
pub const MAX_SEND_BODY_BYTES: usize = 64 * 1024;
pub const MAX_PROC_REASON_BYTES: usize = 1024;
pub const MAX_PROC_SUMMARY_BYTES: usize = 8 * 1024;
pub const MAX_PROC_TAIL_LINES: u16 = 200;
pub const MAX_PROC_TAIL_BYTES: usize = 64 * 1024;
pub const MAX_PROC_TREE_NODES: usize = 256;
/// A Waiting Proc can park with its full concurrent-child budget.
pub const MAX_WAITING_CHILDREN: usize = u16::MAX as usize;
pub const MAX_MAILBOX_VIEW_ENTRIES: usize = 64;
pub const MAX_STOP_RECEIPT_PROCS: usize = 1024;

const MAX_PROFILE_BYTES: usize = 128;
const MAX_MODEL_BYTES: usize = 160;
const MAX_GIT_REF_BYTES: usize = 256;
const MAX_PROC_HANDLE_BYTES: usize = 64;
const MAX_DISPLAY_REF_BYTES: usize = 128;
const MAX_ARTIFACT_TITLE_BYTES: usize = 256;

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum OrchestrationError {
    #[error("invalid process target")]
    Target,
    #[error("invalid or oversized task brief")]
    Brief,
    #[error("invalid agent profile")]
    Profile,
    #[error("invalid model reference")]
    Model,
    #[error("invalid execution driver")]
    Driver,
    #[error("invalid worktree base reference")]
    Isolation,
    #[error("process budget exceeds the delegation depth limit")]
    Budget,
    #[error("invalid process name")]
    Name,
    #[error("invalid or oversized mailbox input")]
    Body,
    #[error("invalid or oversized artifact list")]
    Artifacts,
    #[error("artifact belongs to a different Session")]
    ArtifactScope,
    #[error("invalid or oversized process tail")]
    Tail,
    #[error("invalid or oversized stop reason")]
    Reason,
    #[error("invalid process receipt")]
    Receipt,
    #[error("invalid or oversized process-tree snapshot")]
    Tree,
    #[error("invalid or oversized process status summary")]
    Summary,
    #[error("mailbox snapshot has an invalid owner, order, or size")]
    Mailbox,
    #[error(transparent)]
    MailboxEnvelope(MailboxError),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Brief {
    pub text: String,
    #[serde(default)]
    pub artifacts: Vec<ArtifactLink>,
}

impl Brief {
    pub fn validate(&self) -> Result<(), OrchestrationError> {
        if !bounded_text(&self.text, MAX_BRIEF_BYTES) || self.text.trim().is_empty() {
            return Err(OrchestrationError::Brief);
        }
        let overflow = usize::from(self.text.len() > MAX_MAILBOX_BODY_BYTES);
        validate_artifacts(&self.artifacts, MAX_MAILBOX_ARTIFACTS - overflow)
    }

    pub fn validate_for_session(&self, session: SessionId) -> Result<(), OrchestrationError> {
        self.validate()?;
        validate_artifact_scope(&self.artifacts, session)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcSpawnRequest {
    pub brief: Brief,
    pub profile: Option<String>,
    pub model: Option<String>,
    pub driver: Option<DriverKind>,
    #[serde(default)]
    pub isolation: ProcIsolation,
    #[serde(default)]
    pub context: ContextMode,
    pub budget: Option<ProcBudget>,
    pub access_mode: Option<AccessMode>,
    pub name: Option<String>,
}

impl ProcSpawnRequest {
    pub fn validate(&self) -> Result<(), OrchestrationError> {
        self.brief.validate()?;
        if self
            .profile
            .as_deref()
            .is_some_and(|profile| !valid_profile(profile))
        {
            return Err(OrchestrationError::Profile);
        }
        if self
            .model
            .as_deref()
            .is_some_and(|model| !valid_model(model))
        {
            return Err(OrchestrationError::Model);
        }
        if let Some(driver) = &self.driver {
            validate_driver(driver)?;
        }
        if let ProcIsolation::Worktree {
            base_ref: Some(base),
        } = &self.isolation
            && (!valid_label(base, MAX_GIT_REF_BYTES)
                || base.starts_with('-')
                || base.chars().any(char::is_whitespace))
        {
            return Err(OrchestrationError::Isolation);
        }
        match &self.context {
            ContextMode::Fresh => {}
            ContextMode::Resume { from }
            | ContextMode::Fork { from, .. }
            | ContextMode::Handoff { from, .. } => {
                validate_ref(from)?;
            }
        }
        if self
            .budget
            .as_ref()
            .is_some_and(|budget| budget.max_depth > ProcBudget::DEPTH_LIMIT)
        {
            return Err(OrchestrationError::Budget);
        }
        if self.name.as_deref().is_some_and(|name| !valid_name(name)) {
            return Err(OrchestrationError::Name);
        }
        Ok(())
    }

    pub fn validate_for_session(&self, session: SessionId) -> Result<(), OrchestrationError> {
        self.validate()?;
        validate_artifact_scope(&self.brief.artifacts, session)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcSpawnReply {
    pub instance: ProcInstance,
    pub display_ref: String,
    pub worktree_branch: Option<String>,
}

impl ProcSpawnReply {
    pub fn validate(&self) -> Result<(), OrchestrationError> {
        if !valid_instance(self.instance)
            || !valid_label(&self.display_ref, MAX_DISPLAY_REF_BYTES)
            || self
                .worktree_branch
                .as_deref()
                .is_some_and(|branch| !valid_branch(branch))
        {
            return Err(OrchestrationError::Receipt);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcSendRequest {
    pub target: ProcTarget,
    /// The original UTF-8 input, retained for artifact externalization.
    pub body: String,
    #[serde(default)]
    pub artifacts: Vec<ArtifactLink>,
    #[serde(default)]
    pub steer: bool,
}

impl ProcSendRequest {
    pub fn validate(&self) -> Result<(), OrchestrationError> {
        validate_target(&self.target)?;
        if !bounded_text(&self.body, MAX_SEND_BODY_BYTES)
            || (self.body.trim().is_empty() && self.artifacts.is_empty())
        {
            return Err(OrchestrationError::Body);
        }
        // Overflow needs one additional attachment for the original body.
        let room = MAX_MAILBOX_ARTIFACTS - usize::from(self.body.len() > MAX_MAILBOX_BODY_BYTES);
        validate_artifacts(&self.artifacts, room)
    }

    pub fn validate_for_session(&self, session: SessionId) -> Result<(), OrchestrationError> {
        self.validate()?;
        validate_artifact_scope(&self.artifacts, session)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcSendReply {
    pub target: ProcInstance,
    /// The resident-assigned sequence of the committed envelope.
    pub seq: u64,
    /// True after the active driver accepted the message as a steer.
    pub steered: bool,
}

impl ProcSendReply {
    pub fn validate(&self) -> Result<(), OrchestrationError> {
        if !valid_instance(self.target) || self.seq == 0 {
            return Err(OrchestrationError::Receipt);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcReadRequest {
    pub target: ProcTarget,
    #[serde(default)]
    pub include_mailbox: bool,
    pub tail_lines: Option<u16>,
}

impl ProcReadRequest {
    pub fn validate(&self) -> Result<(), OrchestrationError> {
        validate_target(&self.target)?;
        if self
            .tail_lines
            .is_some_and(|lines| lines > MAX_PROC_TAIL_LINES)
        {
            return Err(OrchestrationError::Tail);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcReadReply {
    pub session: SessionId,
    pub process: ProcTreeNode,
    pub summary: Option<String>,
    pub tail: Vec<String>,
    pub artifacts: Vec<ArtifactLink>,
    pub mailbox: Option<MailboxSnapshot>,
    pub worktree: Option<WorktreeDelivery>,
}

impl ProcReadReply {
    pub fn validate(&self) -> Result<(), OrchestrationError> {
        self.process.validate()?;
        if self
            .summary
            .as_deref()
            .is_some_and(|text| !bounded_text(text, MAX_PROC_SUMMARY_BYTES))
        {
            return Err(OrchestrationError::Summary);
        }
        if self.tail.len() > usize::from(MAX_PROC_TAIL_LINES)
            || self
                .tail
                .iter()
                .any(|line| line.contains(['\0', '\n', '\r']))
            || self
                .tail
                .iter()
                .map(String::len)
                .fold(0usize, usize::saturating_add)
                > MAX_PROC_TAIL_BYTES
        {
            return Err(OrchestrationError::Tail);
        }
        validate_artifacts(&self.artifacts, MAX_MAILBOX_ARTIFACTS)?;
        validate_artifact_scope(&self.artifacts, self.session)?;
        if let Some(mailbox) = &self.mailbox {
            if mailbox.owner != self.process.instance {
                return Err(OrchestrationError::Mailbox);
            }
            mailbox.validate_for_session(self.session)?;
        }
        if let Some(worktree) = &self.worktree {
            if !self.process.state.is_terminal() {
                return Err(OrchestrationError::Receipt);
            }
            worktree
                .validate()
                .map_err(OrchestrationError::MailboxEnvelope)?;
            if let Some(patch) = &worktree.patch_artifact {
                validate_artifact_scope(std::slice::from_ref(patch), self.session)?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcStopRequest {
    pub target: ProcTarget,
    #[serde(default)]
    pub cascade: bool,
    pub reason: Option<String>,
}

impl ProcStopRequest {
    pub fn validate(&self) -> Result<(), OrchestrationError> {
        validate_target(&self.target)?;
        if self.reason.as_deref().is_some_and(|reason| {
            !bounded_text(reason, MAX_PROC_REASON_BYTES) || reason.trim().is_empty()
        }) {
            return Err(OrchestrationError::Reason);
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcStopReply {
    /// The first stopped instances, in the order reported by the resident.
    pub stopped: Vec<ProcInstance>,
    /// Exact total, including any instances beyond the bounded sample.
    pub total_stopped: u64,
}

impl ProcStopReply {
    pub fn validate(&self) -> Result<(), OrchestrationError> {
        let mut ids = BTreeSet::new();
        if self.stopped.len() as u64 != self.total_stopped.min(MAX_STOP_RECEIPT_PROCS as u64)
            || self
                .stopped
                .iter()
                .any(|&instance| !valid_instance(instance) || !ids.insert(instance.proc_id))
        {
            return Err(OrchestrationError::Receipt);
        }
        Ok(())
    }
}

/// An authorized, possibly partial view of a Session's Proc tree.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcTreeSnapshot {
    pub session: SessionId,
    pub nodes: Vec<ProcTreeNode>,
    pub has_more: bool,
}

impl ProcTreeSnapshot {
    pub fn validate(&self) -> Result<(), OrchestrationError> {
        if self.nodes.len() > MAX_PROC_TREE_NODES {
            return Err(OrchestrationError::Tree);
        }
        let mut parents = BTreeMap::new();
        for node in &self.nodes {
            node.validate()?;
            if parents
                .insert(node.instance.proc_id, node.spawned_by)
                .is_some()
            {
                return Err(OrchestrationError::Tree);
            }
        }
        for &parent in parents.values() {
            let mut parent = parent;
            // A filtered view may omit ancestors, but any visible chain
            // must still fit the kernel depth limit.
            for _ in 0..ProcBudget::DEPTH_LIMIT {
                parent = parent.and_then(|id| parents.get(&id).copied().flatten());
            }
            if parent.is_some() {
                return Err(OrchestrationError::Tree);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcTreeNode {
    pub instance: ProcInstance,
    pub spawned_by: Option<ProcId>,
    pub host: HostId,
    pub display_ref: String,
    pub name: Option<String>,
    pub kind: ProcKind,
    pub state: ProcState,
}

impl From<&ProcRecord> for ProcTreeNode {
    fn from(record: &ProcRecord) -> Self {
        Self {
            instance: record.instance(),
            spawned_by: record.spawned_by,
            host: record.host,
            display_ref: record.display_ref.clone(),
            name: record.name.clone(),
            kind: record.kind,
            state: record.state.clone(),
        }
    }
}

impl ProcTreeNode {
    pub fn validate(&self) -> Result<(), OrchestrationError> {
        if !valid_instance(self.instance)
            || self.spawned_by == Some(self.instance.proc_id)
            || !valid_label(&self.display_ref, MAX_DISPLAY_REF_BYTES)
            || self.name.as_deref().is_some_and(|name| !valid_name(name))
        {
            return Err(OrchestrationError::Tree);
        }
        match &self.state {
            ProcState::Waiting { pending_children } => {
                if self.kind != ProcKind::Agent
                    || pending_children.len() > MAX_WAITING_CHILDREN
                    || pending_children.contains(&self.instance.proc_id)
                {
                    return Err(OrchestrationError::Tree);
                }
            }
            ProcState::Blocked { reason, summary } => {
                if !bounded_text(summary, MAX_PROC_SUMMARY_BYTES) {
                    return Err(OrchestrationError::Summary);
                }
                SystemEvent::ChildBlocked {
                    child: self.instance,
                    reason: reason.clone(),
                }
                .validate()
                .map_err(OrchestrationError::MailboxEnvelope)?;
            }
            ProcState::Failed { reason } | ProcState::NeedsHandoff { reason } => {
                if !bounded_text(reason, MAX_PROC_SUMMARY_BYTES) {
                    return Err(OrchestrationError::Summary);
                }
            }
            ProcState::Starting
            | ProcState::Running
            | ProcState::Idle
            | ProcState::Exited { .. }
            | ProcState::Lost
            | ProcState::Unknown => {}
        }
        Ok(())
    }
}

/// A bounded view of one exact Proc's mailbox. Sequence gaps are permitted
/// because a projection may omit an already consumed or unauthorized entry.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MailboxSnapshot {
    pub owner: ProcInstance,
    pub envelopes: Vec<MailboxEnvelope>,
    pub has_more: bool,
}

impl MailboxSnapshot {
    pub fn validate_for_session(&self, session: SessionId) -> Result<(), OrchestrationError> {
        if !valid_instance(self.owner) || self.envelopes.len() > MAX_MAILBOX_VIEW_ENTRIES {
            return Err(OrchestrationError::Mailbox);
        }
        let mut previous = 0;
        for envelope in &self.envelopes {
            if envelope.to != self.owner.proc_id || envelope.seq <= previous {
                return Err(OrchestrationError::Mailbox);
            }
            envelope
                .validate_for_session(session)
                .map_err(OrchestrationError::MailboxEnvelope)?;
            previous = envelope.seq;
        }
        Ok(())
    }
}

fn validate_target(target: &ProcTarget) -> Result<(), OrchestrationError> {
    match target {
        ProcTarget::Ref(reference) => validate_ref(reference),
        ProcTarget::Exact(instance) if valid_instance(*instance) => Ok(()),
        ProcTarget::Exact(_) => Err(OrchestrationError::Target),
    }
}

fn validate_ref(reference: &ProcRef) -> Result<(), OrchestrationError> {
    if !valid_label(&reference.handle, MAX_PROC_HANDLE_BYTES)
        || reference.handle.contains(['/', '\\'])
        || reference.handle.chars().any(char::is_whitespace)
        || matches!(&reference.host, Some(ProcHost::Name(host)) if !(1..=63).contains(&host.len())
            || !host.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')))
    {
        return Err(OrchestrationError::Target);
    }
    Ok(())
}

fn valid_instance(instance: ProcInstance) -> bool {
    instance.instance_gen != 0
}

fn validate_driver(driver: &DriverKind) -> Result<(), OrchestrationError> {
    let valid = match driver {
        DriverKind::Pty { agent: Some(agent) } => valid_profile(agent),
        DriverKind::Acp { extension_id } => {
            valid_label(extension_id, MAX_PROFILE_BYTES)
                && !extension_id.chars().any(char::is_whitespace)
        }
        DriverKind::Pty { agent: None }
        | DriverKind::Direct { .. }
        | DriverKind::Builtin
        | DriverKind::RemoteCommand
        | DriverKind::RemoteTerminal => true,
    };
    if !valid {
        return Err(OrchestrationError::Driver);
    }
    Ok(())
}

fn bounded_text(value: &str, max: usize) -> bool {
    value.len() <= max && !value.contains('\0')
}

fn valid_label(value: &str, max: usize) -> bool {
    value.len() <= max && !value.trim().is_empty() && !value.chars().any(char::is_control)
}

fn valid_profile(profile: &str) -> bool {
    (1..=MAX_PROFILE_BYTES).contains(&profile.len())
        && profile
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn valid_model(model: &str) -> bool {
    valid_label(model, MAX_MODEL_BYTES)
        && !model.chars().any(char::is_whitespace)
        && model
            .split_once('/')
            .is_some_and(|(provider, name)| !provider.is_empty() && !name.is_empty())
}

fn valid_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name.as_bytes()[0].is_ascii_lowercase()
        && name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
        })
        && name
            .strip_prefix('p')
            .is_none_or(|suffix| suffix.starts_with('0') || suffix.parse::<u64>().is_err())
        && name.parse::<ProcId>().is_err()
}

fn valid_branch(branch: &str) -> bool {
    branch.strip_prefix("octoii/wt/").is_some_and(|suffix| {
        matches!(suffix.as_bytes().first(), Some(b'a'..=b'z' | b'0'..=b'9'))
            && suffix.len() <= 64
            && suffix
                .bytes()
                .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'))
    })
}

fn validate_artifacts(artifacts: &[ArtifactLink], limit: usize) -> Result<(), OrchestrationError> {
    if artifacts.len() > limit
        || artifacts.iter().any(|artifact| {
            !artifact.content.is_valid() || !bounded_text(&artifact.title, MAX_ARTIFACT_TITLE_BYTES)
        })
    {
        return Err(OrchestrationError::Artifacts);
    }
    Ok(())
}

fn validate_artifact_scope(
    artifacts: &[ArtifactLink],
    session: SessionId,
) -> Result<(), OrchestrationError> {
    if artifacts
        .iter()
        .any(|artifact| !artifact.is_valid_for(session))
    {
        return Err(OrchestrationError::ArtifactScope);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
