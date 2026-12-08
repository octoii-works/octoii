//! Portable mailbox messages and worktree delivery metadata.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::{ArtifactLink, BlockReason, ProcId, ProcInstance, SessionId};

pub const MAX_MAILBOX_BODY_BYTES: usize = 8 * 1024;
/// Maximum number of explicit attachments, excluding a worktree delivery patch.
pub const MAX_MAILBOX_ARTIFACTS: usize = 16;
pub const MAX_MAILBOX_CORRELATION_BYTES: usize = 128;
pub const MAX_MAILBOX_EVENT_BYTES: usize = 1024;
pub const MAX_WORKTREE_PATH_BYTES: usize = 4096;
pub const MAX_WORKTREE_STAT_BYTES: usize = 8 * 1024;
const MAX_ARTIFACT_TITLE_BYTES: usize = 256;
const WORKTREE_BRANCH_PREFIX: &str = "octoii/wt/";

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MailboxEnvelope {
    /// Strictly increasing within the recipient's mailbox, starting at one.
    pub seq: u64,
    pub to: ProcId,
    pub from: EnvelopeSender,
    pub kind: EnvelopeKind,
    pub correlation: Option<String>,
    pub body: String,
    pub artifacts: Vec<ArtifactLink>,
    pub created_ms: u64,
    pub consumed_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvelopeSender {
    Proc(ProcInstance),
    Human,
    System,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum EnvelopeKind {
    Message,
    System { event: SystemEvent },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum SystemEvent {
    ChildExited {
        child: ProcInstance,
        code: Option<i32>,
        delivery: Option<Box<WorktreeDelivery>>,
    },
    ChildFailed {
        child: ProcInstance,
        reason: String,
    },
    ChildBlocked {
        child: ProcInstance,
        reason: BlockReason,
    },
    ChildInterrupted {
        child: ProcInstance,
    },
    Wakeup {
        source: String,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorktreeDelivery {
    pub branch: String,
    pub worktree_path: PathBuf,
    pub base_commit: String,
    pub head_commit: String,
    pub diff_stat: String,
    pub patch_artifact: Option<ArtifactLink>,
}

/// The only driver capabilities consulted by orchestration.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrchestrationDriverCaps {
    pub can_steer: bool,
    pub can_interrupt: bool,
    pub structured_events: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum MailboxError {
    #[error("mailbox sequence must be positive")]
    Sequence,
    #[error("mailbox sender cannot produce this envelope kind")]
    Sender,
    #[error("mailbox process generation must be positive")]
    Generation,
    #[error("mailbox consumption precedes its creation")]
    Timestamp,
    #[error("invalid or oversized mailbox body")]
    Body,
    #[error("invalid or oversized mailbox correlation")]
    Correlation,
    #[error("invalid or oversized mailbox artifact list")]
    Artifacts,
    #[error("mailbox artifact belongs to a different session")]
    ArtifactScope,
    #[error("invalid or oversized mailbox event details")]
    Event,
    #[error("invalid worktree delivery branch")]
    WorktreeBranch,
    #[error("invalid worktree delivery path")]
    WorktreePath,
    #[error("invalid worktree delivery commit identity")]
    WorktreeCommit,
    #[error("invalid or oversized worktree delivery diff stat")]
    WorktreeStat,
}

/// Cap newly composed text before enqueueing. Validation of an existing envelope
/// leaves its bytes intact so invalid durable data can be rejected.
pub fn truncate_mailbox_body(body: &mut String) {
    body.truncate(body.floor_char_boundary(MAX_MAILBOX_BODY_BYTES));
}

impl MailboxEnvelope {
    /// Check the envelope shape. Sender authorization and sequence allocation
    /// depend on the authenticated caller and target mailbox.
    pub fn validate(&self) -> Result<(), MailboxError> {
        if self.seq == 0 {
            return Err(MailboxError::Sequence);
        }
        match (&self.kind, self.from) {
            (EnvelopeKind::Message, EnvelopeSender::Human) => {}
            (EnvelopeKind::Message, EnvelopeSender::Proc(sender)) => check_generation(sender)?,
            (EnvelopeKind::System { event }, EnvelopeSender::System) => event.validate()?,
            _ => return Err(MailboxError::Sender),
        }
        if self
            .consumed_ms
            .is_some_and(|consumed| consumed < self.created_ms)
        {
            return Err(MailboxError::Timestamp);
        }
        if !bounded_text(&self.body, MAX_MAILBOX_BODY_BYTES) {
            return Err(MailboxError::Body);
        }
        if self
            .correlation
            .as_ref()
            .is_some_and(|key| !valid_label(key, MAX_MAILBOX_CORRELATION_BYTES))
        {
            return Err(MailboxError::Correlation);
        }
        if self.artifacts.len() > MAX_MAILBOX_ARTIFACTS
            || self
                .artifacts
                .iter()
                .any(|artifact| !valid_artifact(artifact))
        {
            return Err(MailboxError::Artifacts);
        }
        Ok(())
    }

    /// Also bind each referenced artifact to the destination Proc's session.
    pub fn validate_for_session(&self, session: SessionId) -> Result<(), MailboxError> {
        self.validate()?;
        for artifact in self.artifacts.iter().chain(self.patch_artifact()) {
            if !artifact.is_valid_for(session) {
                return Err(MailboxError::ArtifactScope);
            }
        }
        Ok(())
    }

    fn patch_artifact(&self) -> Option<&ArtifactLink> {
        match &self.kind {
            EnvelopeKind::System {
                event:
                    SystemEvent::ChildExited {
                        delivery: Some(delivery),
                        ..
                    },
            } => delivery.patch_artifact.as_ref(),
            _ => None,
        }
    }
}

impl SystemEvent {
    pub fn child(&self) -> Option<ProcInstance> {
        match self {
            Self::ChildExited { child, .. }
            | Self::ChildFailed { child, .. }
            | Self::ChildBlocked { child, .. }
            | Self::ChildInterrupted { child } => Some(*child),
            Self::Wakeup { .. } => None,
        }
    }

    pub fn validate(&self) -> Result<(), MailboxError> {
        if let Some(child) = self.child() {
            check_generation(child)?;
        }
        let valid = match self {
            Self::ChildExited { delivery, .. } => {
                if let Some(delivery) = delivery {
                    delivery.validate()?;
                }
                true
            }
            Self::ChildFailed { reason, .. } => {
                !reason.trim().is_empty() && bounded_text(reason, MAX_MAILBOX_EVENT_BYTES)
            }
            Self::ChildBlocked { reason, .. } => {
                let detail = match reason {
                    BlockReason::Approval { approval_id } => approval_id,
                    BlockReason::Question { request_id } | BlockReason::Secret { request_id } => {
                        request_id
                    }
                    BlockReason::Quota { window, .. } => window,
                    BlockReason::Budget { rule } => rule,
                    BlockReason::NeedsHandoff { reason } => reason,
                    BlockReason::Terminal => return Ok(()),
                };
                valid_label(detail, MAX_MAILBOX_EVENT_BYTES)
            }
            Self::ChildInterrupted { .. } => true,
            Self::Wakeup { source } => valid_label(source, MAX_MAILBOX_EVENT_BYTES),
        };
        if !valid {
            return Err(MailboxError::Event);
        }
        Ok(())
    }
}

impl WorktreeDelivery {
    /// Check the description. Filesystem ownership and Git object existence
    /// are established by the worktree owner before publication.
    pub fn validate(&self) -> Result<(), MailboxError> {
        if !valid_worktree_branch(&self.branch) {
            return Err(MailboxError::WorktreeBranch);
        }
        if self
            .worktree_path
            .to_str()
            .is_none_or(|path| !valid_worktree_path(path))
        {
            return Err(MailboxError::WorktreePath);
        }
        if self.base_commit.len() != self.head_commit.len()
            || !valid_commit(&self.base_commit)
            || !valid_commit(&self.head_commit)
        {
            return Err(MailboxError::WorktreeCommit);
        }
        if !bounded_text(&self.diff_stat, MAX_WORKTREE_STAT_BYTES) {
            return Err(MailboxError::WorktreeStat);
        }
        if self
            .patch_artifact
            .as_ref()
            .is_some_and(|artifact| !valid_artifact(artifact))
        {
            return Err(MailboxError::Artifacts);
        }
        Ok(())
    }
}

fn check_generation(instance: ProcInstance) -> Result<(), MailboxError> {
    if instance.instance_gen == 0 {
        return Err(MailboxError::Generation);
    }
    Ok(())
}

fn bounded_text(text: &str, limit: usize) -> bool {
    text.len() <= limit && !text.contains('\0')
}

fn valid_label(text: &str, limit: usize) -> bool {
    text.len() <= limit && !text.trim().is_empty() && !text.chars().any(char::is_control)
}

fn valid_artifact(artifact: &ArtifactLink) -> bool {
    artifact.content.is_valid() && bounded_text(&artifact.title, MAX_ARTIFACT_TITLE_BYTES)
}

fn valid_worktree_branch(branch: &str) -> bool {
    branch
        .strip_prefix(WORKTREE_BRANCH_PREFIX)
        .is_some_and(|suffix| {
            matches!(suffix.as_bytes().first(), Some(b'a'..=b'z' | b'0'..=b'9'))
                && suffix.len() <= 64
                && suffix
                    .bytes()
                    .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'))
        })
}

fn valid_worktree_path(path: &str) -> bool {
    path.len() <= MAX_WORKTREE_PATH_BYTES
        && !path.chars().any(char::is_control)
        && path.strip_prefix('/').is_some_and(|relative| {
            relative
                .split('/')
                .all(|part| !matches!(part, "" | "." | ".."))
        })
}

fn valid_commit(commit: &str) -> bool {
    matches!(commit.len(), 40 | 64)
        && commit
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        && commit.bytes().any(|byte| byte != b'0')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ArtifactPointer, HostId};

    const CHILD: ProcInstance = ProcInstance {
        proc_id: ProcId([2; 16]),
        instance_gen: 7,
    };
    const SESSION: SessionId = SessionId([3; 16]);
    const OTHER_SESSION: SessionId = SessionId([4; 16]);

    fn message() -> MailboxEnvelope {
        MailboxEnvelope {
            seq: 1,
            to: ProcId([1; 16]),
            from: EnvelopeSender::Proc(CHILD),
            kind: EnvelopeKind::Message,
            correlation: None,
            body: "Review the proposed change.".into(),
            artifacts: vec![],
            created_ms: 100,
            consumed_ms: None,
        }
    }

    fn notice(event: SystemEvent) -> MailboxEnvelope {
        MailboxEnvelope {
            from: EnvelopeSender::System,
            kind: EnvelopeKind::System { event },
            body: String::new(),
            ..message()
        }
    }

    fn artifact(session_id: SessionId) -> ArtifactLink {
        ArtifactLink {
            session_id,
            title: "Worktree patch".into(),
            content: ArtifactPointer {
                origin: HostId([5; 32]),
                digest: *blake3::hash(b"patch").as_bytes(),
                size: 5,
            },
        }
    }

    fn delivery() -> WorktreeDelivery {
        WorktreeDelivery {
            branch: "octoii/wt/02adc9-7".into(),
            worktree_path: PathBuf::from("/profile/worktrees/change 零"),
            base_commit: "a".repeat(40),
            head_commit: "b".repeat(40),
            diff_stat: " README.md | 2 +-\n 1 file changed\n".into(),
            patch_artifact: Some(artifact(SESSION)),
        }
    }

    #[test]
    fn validation_separates_message_senders_from_system_events() {
        let mut envelope = message();
        assert_eq!(envelope.validate(), Ok(()));
        envelope.from = EnvelopeSender::Human;
        assert_eq!(envelope.validate(), Ok(()));
        envelope.from = EnvelopeSender::System;
        assert_eq!(envelope.validate(), Err(MailboxError::Sender));

        let event = SystemEvent::ChildBlocked {
            child: CHILD,
            reason: BlockReason::Approval {
                approval_id: "approval-1".into(),
            },
        };
        assert_eq!(event.child(), Some(CHILD));
        envelope.kind = EnvelopeKind::System { event };
        assert_eq!(envelope.validate(), Ok(()));
        for sender in [EnvelopeSender::Human, EnvelopeSender::Proc(CHILD)] {
            envelope.from = sender;
            assert_eq!(envelope.validate(), Err(MailboxError::Sender));
        }
    }

    #[test]
    fn validation_checks_seq_generation_correlation_and_consumed_time() {
        let mut envelope = message();
        envelope.seq = 0;
        assert_eq!(envelope.validate(), Err(MailboxError::Sequence));
        envelope.seq = u64::MAX;
        envelope.from = EnvelopeSender::Proc(ProcInstance {
            instance_gen: 0,
            ..CHILD
        });
        assert_eq!(envelope.validate(), Err(MailboxError::Generation));
        envelope.from = EnvelopeSender::Proc(CHILD);
        envelope.consumed_ms = Some(envelope.created_ms - 1);
        assert_eq!(envelope.validate(), Err(MailboxError::Timestamp));
        envelope.consumed_ms = Some(envelope.created_ms);
        envelope.correlation = Some("a".repeat(MAX_MAILBOX_CORRELATION_BYTES + 1));
        assert_eq!(envelope.validate(), Err(MailboxError::Correlation));
        envelope.correlation = Some(CHILD.proc_id.to_string());
        assert_eq!(envelope.validate(), Ok(()));
        let event = SystemEvent::ChildInterrupted {
            child: ProcInstance {
                instance_gen: 0,
                ..CHILD
            },
        };
        assert_eq!(notice(event).validate(), Err(MailboxError::Generation));
    }

    #[test]
    fn truncation_is_explicit_and_stays_on_a_utf8_boundary() {
        let mut envelope = message();
        envelope.body = format!("{}🧪surplus", "a".repeat(MAX_MAILBOX_BODY_BYTES - 2));
        assert_eq!(envelope.validate(), Err(MailboxError::Body));
        truncate_mailbox_body(&mut envelope.body);
        assert_eq!(envelope.body, "a".repeat(MAX_MAILBOX_BODY_BYTES - 2));
        assert_eq!(envelope.validate(), Ok(()));
        envelope.body = format!("{}🧪surplus", "a".repeat(MAX_MAILBOX_BODY_BYTES - 4));
        truncate_mailbox_body(&mut envelope.body);
        assert_eq!(envelope.body.len(), MAX_MAILBOX_BODY_BYTES);
        assert!(envelope.body.ends_with('🧪'));
        assert_eq!(envelope.validate(), Ok(()));
    }

    #[test]
    fn artifact_references_check_payload_bounds_and_the_destination_session() {
        let mut envelope = message();
        envelope.artifacts = vec![artifact(SESSION); MAX_MAILBOX_ARTIFACTS + 1];
        assert_eq!(envelope.validate(), Err(MailboxError::Artifacts));
        envelope.artifacts.pop();
        assert_eq!(envelope.validate_for_session(SESSION), Ok(()));
        assert_eq!(
            envelope.validate_for_session(OTHER_SESSION),
            Err(MailboxError::ArtifactScope)
        );
        envelope.artifacts[0].content.size = 0;
        assert_eq!(envelope.validate(), Err(MailboxError::Artifacts));

        let mut patched = delivery();
        patched.patch_artifact = Some(artifact(OTHER_SESSION));
        let event = SystemEvent::ChildExited {
            child: CHILD,
            code: None,
            delivery: Some(Box::new(patched)),
        };
        assert_eq!(event.child(), Some(CHILD));
        let envelope = notice(event);
        assert_eq!(envelope.validate(), Ok(()));
        assert_eq!(
            envelope.validate_for_session(SESSION),
            Err(MailboxError::ArtifactScope)
        );
        assert_eq!(envelope.validate_for_session(OTHER_SESSION), Ok(()));
    }

    #[test]
    fn worktree_delivery_checks_branch_path_and_exact_git_object_names() {
        let valid = delivery();
        assert_eq!(valid.validate(), Ok(()));
        for branch in [
            "main",
            "octoii/wt/",
            "octoii/wt/a/elsewhere",
            "octoii/wt/..",
        ] {
            let changed = WorktreeDelivery {
                branch: branch.into(),
                ..valid.clone()
            };
            assert_eq!(changed.validate(), Err(MailboxError::WorktreeBranch));
        }
        for path in [
            "/",
            "relative/tree",
            "/profile/../tree",
            "/profile//tree",
            "/profile/tree\0",
        ] {
            let changed = WorktreeDelivery {
                worktree_path: PathBuf::from(path),
                ..valid.clone()
            };
            assert_eq!(changed.validate(), Err(MailboxError::WorktreePath));
        }
        for commit in [
            "HEAD".into(),
            "f".repeat(64),
            "F".repeat(40),
            "0".repeat(40),
        ] {
            let changed = WorktreeDelivery {
                head_commit: commit,
                ..valid.clone()
            };
            assert_eq!(changed.validate(), Err(MailboxError::WorktreeCommit));
        }
        let sha256 = WorktreeDelivery {
            base_commit: "c".repeat(64),
            head_commit: "d".repeat(64),
            ..valid
        };
        assert_eq!(sha256.validate(), Ok(()));
    }

    #[test]
    fn lifecycle_details_are_bounded_and_the_initial_wire_shape_round_trips() {
        let wakeup = SystemEvent::Wakeup {
            source: "schedule:daily".into(),
        };
        assert_eq!(wakeup.child(), None);
        assert_eq!(notice(wakeup).validate(), Ok(()));
        let event = SystemEvent::ChildFailed {
            child: CHILD,
            reason: "x".repeat(MAX_MAILBOX_EVENT_BYTES + 1),
        };
        assert_eq!(notice(event).validate(), Err(MailboxError::Event));
        let event = SystemEvent::ChildBlocked {
            child: CHILD,
            reason: BlockReason::Secret {
                request_id: "bad\nkey".into(),
            },
        };
        assert_eq!(notice(event).validate(), Err(MailboxError::Event));

        let envelope = notice(SystemEvent::ChildExited {
            child: CHILD,
            code: Some(0),
            delivery: Some(Box::new(delivery())),
        });
        let encoded = postcard::to_stdvec(&envelope).unwrap();
        assert_eq!(
            postcard::from_bytes::<MailboxEnvelope>(&encoded).unwrap(),
            envelope
        );
        assert_eq!(postcard::to_stdvec(&EnvelopeSender::System).unwrap(), [2]);
        assert_eq!(postcard::to_stdvec(&EnvelopeKind::Message).unwrap(), [0]);
        let caps = OrchestrationDriverCaps {
            structured_events: true,
            ..Default::default()
        };
        assert_eq!(postcard::to_stdvec(&caps).unwrap(), [0, 0, 1]);
    }
}
