//! Octoii Ring 0 pure microkernel domain primitives (RFC-0002 & RFC-0005).
//!
//! All modules in `src/core/` are pure, deterministic, and zero ambient I/O.

const std = @import("std");

pub const ids = @import("ids.zig");
pub const kernel_error = @import("error.zig");
pub const access = @import("access.zig");
pub const fs_scope = @import("fs_scope.zig");
pub const secrets = @import("secrets.zig");
pub const terminal = @import("terminal.zig");
pub const session = @import("session.zig");
pub const proc = @import("proc.zig");
pub const queue = @import("queue.zig");
pub const ask = @import("ask.zig");
pub const artifact = @import("artifact.zig");
pub const event = @import("event.zig");
pub const grant = @import("grant.zig");
pub const invite = @import("invite.zig");

// Top-level domain primitive exports
pub const Id = ids.Id;
pub const TaggedId = ids.TaggedId;
pub const IdKind = ids.IdKind;
pub const NodeId = ids.NodeId;
pub const ActorId = ids.ActorId;
pub const SessionId = ids.SessionId;
pub const ProcId = ids.ProcId;
pub const GrantId = ids.GrantId;
pub const AskId = ids.AskId;
pub const QueueItemId = ids.QueueItemId;
pub const TerminalAttachmentId = ids.TerminalAttachmentId;
pub const EventSubId = ids.EventSubId;
pub const ProcInstance = ids.ProcInstance;

pub const KernelErrorCode = kernel_error.KernelErrorCode;
pub const KernelError = kernel_error.KernelError;
pub const Error = kernel_error.Error;

pub const AccessMode = access.AccessMode;
pub const MountMode = fs_scope.MountMode;
pub const VerifiedMount = fs_scope.VerifiedMount;
pub const FsScope = fs_scope.FsScope;
pub const normalizeAbsolute = fs_scope.normalizeAbsolute;

pub const Redacted = secrets.Redacted;
pub const RedactedBytes = secrets.RedactedBytes;
pub const SecretRef = secrets.SecretRef;

pub const PtySize = terminal.PtySize;
pub const TerminalRole = terminal.TerminalRole;
pub const TerminalKey = terminal.TerminalKey;

pub const SessionStatus = session.SessionStatus;
pub const Session = session.Session;

pub const StopSignal = proc.StopSignal;
pub const GrepSpan = proc.GrepSpan;
pub const GrepQuery = proc.GrepQuery;
pub const GrepMatch = proc.GrepMatch;
pub const ProcReadSnapshot = proc.ProcReadSnapshot;
pub const ProcIo = proc.ProcIo;
pub const ParentExitPolicy = proc.ParentExitPolicy;
pub const ExitReason = proc.ExitReason;
pub const BlockedKind = proc.BlockedKind;
pub const ProcActivity = proc.ProcActivity;
pub const SizeClaimMode = proc.SizeClaimMode;
pub const SizeOwnerSnapshot = proc.SizeOwnerSnapshot;
pub const SizeClaimResult = proc.SizeClaimResult;
pub const SizeOwnerQueue = proc.SizeOwnerQueue;
pub const WaitGraph = proc.WaitGraph;
pub const PressureLevel = proc.PressureLevel;
pub const PressureResource = proc.PressureResource;
pub const PressureAction = proc.PressureAction;
pub const ProcResourceUsage = proc.ProcResourceUsage;
pub const decidePressureAction = proc.decidePressureAction;

pub const MAX_QUEUE_TEXT_BYTES = queue.MAX_QUEUE_TEXT_BYTES;
pub const MAX_SESSION_QUEUE_ITEMS = queue.MAX_SESSION_QUEUE_ITEMS;
pub const DeliveryMode = queue.DeliveryMode;
pub const QueueItemStatus = queue.QueueItemStatus;
pub const QueueItem = queue.QueueItem;
pub const sanitizeUntrustedText = queue.sanitizeUntrustedText;
pub const formatAttributedText = queue.formatAttributedText;
pub const formatPtyInjection = queue.formatPtyInjection;

pub const AskKind = ask.AskKind;
pub const AskStatus = ask.AskStatus;
pub const AskRequest = ask.AskRequest;
pub const AskResolution = ask.AskResolution;
pub const AskRecord = ask.AskRecord;

pub const MAX_ARTIFACT_BYTES = artifact.MAX_ARTIFACT_BYTES;
pub const MAX_SESSION_ARTIFACT_BYTES = artifact.MAX_SESSION_ARTIFACT_BYTES;
pub const ArtifactMeta = artifact.ArtifactMeta;
pub const ArtifactBlob = artifact.ArtifactBlob;
pub const validateArtifactHash = artifact.validateArtifactHash;
pub const computeBlake3Hex = artifact.computeBlake3Hex;

pub const KernelEventKind = event.KernelEventKind;
pub const KernelEvent = event.KernelEvent;

pub const GRANT_SIGNATURE_DOMAIN = grant.GRANT_SIGNATURE_DOMAIN;
pub const Caps = grant.Caps;
pub const NetScope = grant.NetScope;
pub const GrantScope = grant.GrantScope;
pub const GrantBudget = grant.GrantBudget;
pub const GrantClaims = grant.GrantClaims;
pub const SignedGrant = grant.SignedGrant;
pub const RevocationTable = grant.RevocationTable;
pub const verifyGrantChain = grant.verifyGrantChain;

pub const PAIR_URI_PREFIX = invite.PAIR_URI_PREFIX;
pub const JOIN_URI_PREFIX = invite.JOIN_URI_PREFIX;
pub const INVITE_SCHEMA_VERSION = invite.INVITE_SCHEMA_VERSION;
pub const MAX_INVITE_URI_BYTES = invite.MAX_INVITE_URI_BYTES;
pub const formatNodeFingerprint = invite.formatNodeFingerprint;
pub const PairInvite = invite.PairInvite;
pub const JoinInvite = invite.JoinInvite;
pub const InviteSummary = invite.InviteSummary;

test {
    std.testing.refAllDecls(@This());
}
