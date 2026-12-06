//! Octoii's volume identities, session key space, and authorized storage views.

use std::collections::BTreeSet;

use bytes::Bytes;

use crate::error::StoreError;
use crate::volume::{
    AdvanceOutcome, ArchivePolicy, BlobAttach, BlobStaging, Cursor, HlcTimestamp, HostId,
    InboxEntry, InboxHeadBatch, InboxStore, LeaseGuard, LocalFuture, MergeRule, StagedBlob,
    VolumeAdmin, VolumeId, VolumePrivacy, VolumeReader, VolumeSpec, VolumeWriter, WatchStream,
    WriteOp,
};

mod delivery;
mod driver_state;
pub use delivery::{Alarm, OutboxMessage};

const PROC_ID_LEN: usize = 16;
const LOG_PREFIX: &[u8] = b"log/";
const DRIVER_PREFIX: &[u8] = b"driver/";
const APPROVAL_REQUEST_PREFIX: &[u8] = b"approvals/req/";
const APPROVAL_DECISION_PREFIX: &[u8] = b"approvals/dec/";
const APPROVAL_RECEIPT_PREFIX: &[u8] = b"approvals/receipt/";
const APPROVAL_RECENT_PREFIX: &[u8] = b"approvals/recent/";
const OPERATOR_APPROVAL_PREFIX: &[u8] = b"approvals/peer/";
const SEGMENT_MAX_BYTES: u32 = 64 * 1024 * 1024;

pub const CATALOG_SESSION_INDEX: &[u8] = b"agent-os/v1/sessions";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Volume {
    Catalog,
    Secrets,
    Memory,
    Session([u8; 16]),
}

impl Volume {
    pub fn id(self, authority: HostId) -> VolumeId {
        let (domain, coordinate): (&[u8], &[u8]) = match &self {
            Self::Catalog => (b"octoii/v1/volume/catalog", &authority.0),
            Self::Secrets => (b"octoii/v1/volume/secrets", &authority.0),
            Self::Memory => (b"octoii/v1/volume/memory", &authority.0),
            Self::Session(id) => (b"octoii/v1/volume/session", id),
        };
        let hash = blake3::Hasher::new()
            .update(domain)
            .update(coordinate)
            .finalize();
        VolumeId(hash.as_bytes()[..16].try_into().expect("fixed hash prefix"))
    }

    pub fn spec(self, authority: HostId) -> VolumeSpec {
        let (privacy, merge_rule) = match self {
            Self::Catalog | Self::Memory => (VolumePrivacy::Standard, MergeRule::LastWriteWins),
            Self::Secrets => (VolumePrivacy::Strict, MergeRule::Fenced),
            Self::Session(_) => (VolumePrivacy::Standard, MergeRule::Fenced),
        };
        let archive_policies = match self {
            Self::Session(_) => vec![StoreKey::log_archive_policy()],
            _ => Vec::new(),
        };
        VolumeSpec {
            id: self.id(authority),
            privacy,
            merge_rule,
            archive_policies,
        }
    }
}

/// The synchronized keys permitted in a Session. Detached Inbox keys belong to `InboxStore`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StoreKey<'a> {
    Authority,
    Meta,
    Proc([u8; PROC_ID_LEN]),
    Log {
        proc: [u8; PROC_ID_LEN],
        seq: u64,
    },
    ApprovalRequest(&'a [u8]),
    ApprovalDecision(&'a [u8]),
    OperatorApproval([u8; 16]),
    ApprovalReceipt {
        sender: [u8; 32],
        id: [u8; 16],
    },
    ApprovalReceiptIndex {
        time_ms: u64,
        sender: [u8; 32],
        id: [u8; 16],
    },
    InboxQuarantine {
        sender: [u8; 32],
        id: [u8; 16],
    },
    Dispatch([u8; 16]),
    Outbox([u8; 16]),
    OutboxAck([u8; 16]),
    Delivery([u8; 16]),
    ReadyDelivery([u8; 16]),
    Alarm([u8; 16]),
    Schedule([u8; 16]),
    ScheduleDelivery([u8; 16]),
    Artifact(&'a [u8]),
    ArtifactManifest([u8; 32]),
    BrowserEvidence([u8; 16]),
    View(&'a [u8]),
    Scratch(&'a [u8]),
    Driver {
        proc: [u8; PROC_ID_LEN],
        key: &'a [u8],
    },
}

impl<'a> StoreKey<'a> {
    pub fn encode(self) -> Bytes {
        match self {
            Self::Authority => Bytes::from_static(b"authority"),
            Self::Meta => Bytes::from_static(b"meta"),
            Self::Proc(proc) => prefixed(b"procs/", &proc),
            Self::Log { proc, seq } => proc_key(LOG_PREFIX, proc, &seq.to_be_bytes()),
            Self::ApprovalRequest(id) => prefixed(APPROVAL_REQUEST_PREFIX, id),
            Self::ApprovalDecision(id) => prefixed(APPROVAL_DECISION_PREFIX, id),
            Self::OperatorApproval(id) => prefixed(OPERATOR_APPROVAL_PREFIX, &id),
            Self::ApprovalReceipt { sender, id } => {
                coordinate_key(APPROVAL_RECEIPT_PREFIX, &sender, &id)
            }
            Self::ApprovalReceiptIndex {
                time_ms,
                sender,
                id,
            } => {
                let mut prefix = Vec::with_capacity(APPROVAL_RECENT_PREFIX.len() + 8);
                prefix.extend_from_slice(APPROVAL_RECENT_PREFIX);
                prefix.extend_from_slice(&time_ms.to_be_bytes());
                coordinate_key(&prefix, &sender, &id)
            }
            Self::InboxQuarantine { sender, id } => {
                coordinate_key(b"inbox-quarantine/", &sender, &id)
            }
            Self::Dispatch(id) => prefixed(b"dispatches/", &id),
            Self::Outbox(id) => prefixed(b"outbox/", &id),
            Self::OutboxAck(id) => prefixed(b"outbox-acks/", &id),
            Self::Delivery(id) => prefixed(b"deliveries/", &id),
            Self::ReadyDelivery(id) => prefixed(b"ready-deliveries/", &id),
            Self::Alarm(id) => prefixed(b"alarms/", &id),
            Self::Schedule(id) => prefixed(b"schedules/", &id),
            Self::ScheduleDelivery(id) => prefixed(b"schedule-deliveries/", &id),
            Self::Artifact(id) => prefixed(b"artifacts/", id),
            Self::ArtifactManifest(digest) => prefixed(b"artifact-manifests/", &digest),
            Self::BrowserEvidence(id) => prefixed(b"browser-evidence/", &id),
            Self::View(id) => prefixed(b"views/", id),
            Self::Scratch(key) => prefixed(b"scratch/", key),
            Self::Driver { proc, key } => proc_key(DRIVER_PREFIX, proc, key),
        }
    }

    pub fn decode(encoded: &'a [u8]) -> Option<Self> {
        if encoded == b"authority" {
            return Some(Self::Authority);
        }
        if encoded == b"meta" {
            return Some(Self::Meta);
        }
        let (family, suffix) = split_family(encoded)?;
        if suffix.is_empty() {
            return None;
        }
        match family {
            b"procs" => Some(Self::Proc(suffix.try_into().ok()?)),
            b"log" => {
                let (proc, sequence) = split_proc(suffix)?;
                let seq = u64::from_be_bytes(sequence.try_into().ok()?);
                Some(Self::Log { proc, seq })
            }
            b"approvals" => {
                let (kind, id) = split_family(suffix)?;
                match (kind, id) {
                    (_, []) => None,
                    (b"req", id) => Some(Self::ApprovalRequest(id)),
                    (b"dec", id) => Some(Self::ApprovalDecision(id)),
                    (b"peer", id) => Some(Self::OperatorApproval(id.try_into().ok()?)),
                    (b"receipt", coordinate) => {
                        let (sender, id) = split_coordinate(coordinate)?;
                        Some(Self::ApprovalReceipt { sender, id })
                    }
                    (b"recent", coordinate) => {
                        let (time, rest) = coordinate.split_first_chunk::<8>()?;
                        let (sender, id) = split_coordinate(rest)?;
                        Some(Self::ApprovalReceiptIndex {
                            time_ms: u64::from_be_bytes(*time),
                            sender,
                            id,
                        })
                    }
                    _ => None,
                }
            }
            b"inbox-quarantine" => {
                let (sender, id) = split_coordinate(suffix)?;
                Some(Self::InboxQuarantine { sender, id })
            }
            b"dispatches" => Some(Self::Dispatch(suffix.try_into().ok()?)),
            b"outbox" => Some(Self::Outbox(suffix.try_into().ok()?)),
            b"outbox-acks" => Some(Self::OutboxAck(suffix.try_into().ok()?)),
            b"deliveries" => Some(Self::Delivery(suffix.try_into().ok()?)),
            b"ready-deliveries" => Some(Self::ReadyDelivery(suffix.try_into().ok()?)),
            b"alarms" => Some(Self::Alarm(suffix.try_into().ok()?)),
            b"schedules" => Some(Self::Schedule(suffix.try_into().ok()?)),
            b"schedule-deliveries" => Some(Self::ScheduleDelivery(suffix.try_into().ok()?)),
            b"artifacts" => Some(Self::Artifact(suffix)),
            b"artifact-manifests" => Some(Self::ArtifactManifest(suffix.try_into().ok()?)),
            b"browser-evidence" => Some(Self::BrowserEvidence(suffix.try_into().ok()?)),
            b"views" => Some(Self::View(suffix)),
            b"scratch" => Some(Self::Scratch(suffix)),
            b"driver" => {
                let (proc, key) = split_proc(suffix)?;
                (!key.is_empty()).then_some(Self::Driver { proc, key })
            }
            _ => None,
        }
    }

    pub fn log_prefix(proc: [u8; PROC_ID_LEN]) -> Bytes {
        proc_key(LOG_PREFIX, proc, b"")
    }

    pub fn driver_prefix(proc: [u8; PROC_ID_LEN]) -> Bytes {
        proc_key(DRIVER_PREFIX, proc, b"")
    }

    pub fn log_archive_policy() -> ArchivePolicy {
        ArchivePolicy {
            prefix: Bytes::from_static(LOG_PREFIX),
            stream_prefix_len: PROC_ID_LEN,
            hot_tail_keys: 512,
            segment_keys: 1024,
            segment_max_bytes: SEGMENT_MAX_BYTES,
        }
    }

    pub fn merge_rule(self) -> MergeRule {
        match self {
            Self::Meta => MergeRule::LastWriteWins,
            _ => MergeRule::Fenced,
        }
    }
}

fn prefixed(prefix: &[u8], suffix: &[u8]) -> Bytes {
    let mut key = Vec::with_capacity(prefix.len() + suffix.len());
    key.extend_from_slice(prefix);
    key.extend_from_slice(suffix);
    key.into()
}

fn coordinate_key(prefix: &[u8], sender: &[u8; 32], id: &[u8; 16]) -> Bytes {
    let mut key = Vec::with_capacity(prefix.len() + 48);
    key.extend_from_slice(prefix);
    key.extend_from_slice(sender);
    key.extend_from_slice(id);
    key.into()
}

fn split_coordinate(coordinate: &[u8]) -> Option<([u8; 32], [u8; 16])> {
    let (sender, id) = coordinate.split_first_chunk::<32>()?;
    Some((*sender, id.try_into().ok()?))
}

fn proc_key(prefix: &[u8], proc: [u8; PROC_ID_LEN], suffix: &[u8]) -> Bytes {
    let mut key = Vec::with_capacity(prefix.len() + PROC_ID_LEN + 1 + suffix.len());
    key.extend_from_slice(prefix);
    key.extend_from_slice(&proc);
    key.push(b'/');
    key.extend_from_slice(suffix);
    key.into()
}

fn split_family(encoded: &[u8]) -> Option<(&[u8], &[u8])> {
    let separator = encoded.iter().position(|&byte| byte == b'/')?;
    Some((&encoded[..separator], &encoded[separator + 1..]))
}

fn split_proc(suffix: &[u8]) -> Option<([u8; PROC_ID_LEN], &[u8])> {
    let (proc, tail) = suffix.split_first_chunk::<PROC_ID_LEN>()?;
    let tail = tail.strip_prefix(b"/")?;
    Some((*proc, tail))
}

/// A host-issued list of authorized read views. The Secrets volume has no read-only envelope.
#[derive(Clone, Debug)]
pub struct ReadOnlyEnvelope {
    authority: HostId,
    allowed: BTreeSet<VolumeId>,
}

/// Marks the store held by the trusted resident writer.
pub struct DaemonWriter;

pub struct OctoiiStore<S, Access = DaemonWriter> {
    substrate: S,
    authority: HostId,
    access: Access,
}

impl<S, Access> OctoiiStore<S, Access> {
    pub fn volume_id(&self, volume: Volume) -> VolumeId {
        volume.id(self.authority)
    }
}

impl<S> OctoiiStore<S, DaemonWriter> {
    pub fn daemon_writer(substrate: S, authority: HostId) -> Self {
        Self {
            substrate,
            authority,
            access: DaemonWriter,
        }
    }

    pub fn substrate_mut(&mut self) -> &mut S {
        &mut self.substrate
    }

    /// The host chooses the authorized volumes before giving the envelope to a reader.
    pub fn read_only_envelope(
        &self,
        allowed: impl IntoIterator<Item = Volume>,
    ) -> Result<ReadOnlyEnvelope, StoreError> {
        let allowed = allowed
            .into_iter()
            .map(|volume| match volume {
                Volume::Secrets => Err(StoreError::Unauthorized),
                _ => Ok(self.volume_id(volume)),
            })
            .collect::<Result<_, _>>()?;
        Ok(ReadOnlyEnvelope {
            authority: self.authority,
            allowed,
        })
    }
}

impl<R> OctoiiStore<R, ReadOnlyEnvelope> {
    pub fn read_only(substrate: R, envelope: ReadOnlyEnvelope) -> Self {
        Self {
            substrate,
            authority: envelope.authority,
            access: envelope,
        }
    }
}

#[cfg(unix)]
impl OctoiiStore<crate::native::NativeVolumeStore, ReadOnlyEnvelope> {
    /// Open a pack observer using the per-volume grants issued to this reader.
    pub fn open_read_only(
        library: &crate::native::NativeSiphon,
        pack: &std::path::Path,
        authority: HostId,
        grants: Vec<(Volume, crate::native::VolumeReadAccess<'_>)>,
    ) -> Result<Self, StoreError> {
        let envelope = Self::check_grants(authority, &grants)?;
        let engine = library
            .open_read_only(pack)
            .map_err(native_observer_error)?;
        Self::enroll_grants(std::rc::Rc::new(engine), envelope, grants)
    }

    /// Install authority-issued X-Wing grants on an existing read-only engine.
    /// The SDK and native engine validate the v2 material before enrollment succeeds.
    pub fn enroll_observer(
        engine: std::rc::Rc<crate::native::Engine>,
        authority: HostId,
        grants: Vec<(Volume, crate::native::VolumeReadAccess<'_>)>,
    ) -> Result<Self, StoreError> {
        let envelope = Self::check_grants(authority, &grants)?;
        if grants
            .iter()
            .any(|(_, grant)| grant.device != crate::native::VolumeReadAccess::DELEGATED_READER)
        {
            return Err(StoreError::Unauthorized);
        }
        Self::enroll_grants(engine, envelope, grants)
    }

    fn check_grants(
        authority: HostId,
        grants: &[(Volume, crate::native::VolumeReadAccess<'_>)],
    ) -> Result<ReadOnlyEnvelope, StoreError> {
        for (volume, grant) in grants {
            if *volume == Volume::Secrets || grant.authority != authority.0 {
                return Err(StoreError::Unauthorized);
            }
            if grant.volume != volume.id(authority) {
                return Err(StoreError::IntegrityViolation(
                    crate::IntegrityKind::CursorVolumeMismatch,
                ));
            }
        }
        OctoiiStore::daemon_writer((), authority)
            .read_only_envelope(grants.iter().map(|(volume, _)| *volume))
    }

    fn enroll_grants(
        engine: std::rc::Rc<crate::native::Engine>,
        envelope: ReadOnlyEnvelope,
        grants: Vec<(Volume, crate::native::VolumeReadAccess<'_>)>,
    ) -> Result<Self, StoreError> {
        let mut store =
            crate::native::NativeVolumeStore::new(engine).map_err(native_observer_error)?;
        for (volume, grant) in grants {
            store.enroll(volume.spec(envelope.authority), grant, None)?;
        }
        Ok(Self::read_only(store, envelope))
    }
}

#[cfg(unix)]
fn native_observer_error(error: siphon_sdk::Error) -> StoreError {
    StoreError::InvalidOperation {
        reason: error.to_string(),
    }
}

impl<R: VolumeReader> VolumeReader for OctoiiStore<R, ReadOnlyEnvelope> {
    type View = R::View;

    fn open_view(&self, volume: VolumeId) -> LocalFuture<'_, Result<Self::View, StoreError>> {
        if self.access.allowed.contains(&volume) {
            self.substrate.open_view(volume)
        } else {
            unauthorized()
        }
    }

    fn advance<'a>(
        &'a self,
        volume: VolumeId,
        from: &'a Cursor,
    ) -> LocalFuture<'a, Result<AdvanceOutcome<Self::View>, StoreError>> {
        if self.access.allowed.contains(&volume) {
            self.substrate.advance(volume, from)
        } else {
            unauthorized()
        }
    }

    fn watch_prefixes(
        &self,
        volume: VolumeId,
        from: Option<Cursor>,
        prefixes: Vec<Bytes>,
    ) -> LocalFuture<'_, Result<(Self::View, WatchStream), StoreError>> {
        if self.access.allowed.contains(&volume) {
            self.substrate.watch_prefixes(volume, from, prefixes)
        } else {
            unauthorized()
        }
    }
}

fn unauthorized<T>() -> LocalFuture<'static, Result<T, StoreError>> {
    Box::pin(async { Err(StoreError::Unauthorized) })
}

impl<S: VolumeAdmin> OctoiiStore<S, DaemonWriter> {
    pub async fn open_volume(&self, volume: Volume) -> Result<(), StoreError> {
        self.substrate
            .open_volume(volume.spec(self.authority))
            .await
    }
}

#[cfg(unix)]
impl OctoiiStore<crate::native::NativeVolumeStore, DaemonWriter> {
    pub async fn seal_entries(
        &self,
        session: [u8; 16],
        proc: [u8; 16],
        lease: &LeaseGuard,
    ) -> Result<Option<Cursor>, StoreError> {
        if lease.volume != self.volume_id(Volume::Session(session)) {
            return Err(StoreError::Unauthorized);
        }
        self.substrate
            .archive_stream(lease, LOG_PREFIX, &proc)
            .await
    }
}

impl<S: VolumeReader> OctoiiStore<S, DaemonWriter> {
    pub async fn open_view(&self, volume: Volume) -> Result<S::View, StoreError> {
        self.substrate.open_view(self.volume_id(volume)).await
    }
    pub async fn advance(
        &self,
        volume: Volume,
        from: &Cursor,
    ) -> Result<AdvanceOutcome<S::View>, StoreError> {
        self.substrate.advance(self.volume_id(volume), from).await
    }
}

impl<S: VolumeWriter> OctoiiStore<S, DaemonWriter> {
    pub async fn lease_time(&self, lease: &LeaseGuard) -> Result<HlcTimestamp, StoreError> {
        self.substrate.lease_time(lease).await
    }

    pub async fn acquire_lease(
        &self,
        volume: Volume,
        ttl_ms: u64,
    ) -> Result<LeaseGuard, StoreError> {
        self.substrate
            .acquire_lease(self.volume_id(volume), ttl_ms)
            .await
    }

    pub async fn renew_lease(
        &self,
        lease: &LeaseGuard,
        ttl_ms: u64,
    ) -> Result<LeaseGuard, StoreError> {
        self.substrate.renew_lease(lease, ttl_ms).await
    }

    pub async fn commit(
        &self,
        volume: Volume,
        lease: &LeaseGuard,
        expected: Option<&Cursor>,
        ops: Vec<WriteOp>,
    ) -> Result<Cursor, StoreError> {
        if lease.volume != self.volume_id(volume) {
            return Err(StoreError::Unauthorized);
        }
        let ops = match volume {
            Volume::Session(_) => session_ops(ops, expected)?,
            _ => ops,
        };
        self.substrate.commit(lease, expected, ops).await
    }
}

impl<S: BlobStaging> OctoiiStore<S, DaemonWriter> {
    pub async fn stage_blob(&self, volume: Volume, data: Bytes) -> Result<StagedBlob, StoreError> {
        self.substrate
            .stage_blob(self.volume_id(volume), data)
            .await
    }
}

impl<S: InboxStore> OctoiiStore<S, DaemonWriter> {
    pub async fn enqueue(
        &self,
        volume: Volume,
        entry: InboxEntry,
        blobs: Vec<BlobAttach>,
    ) -> Result<(), StoreError> {
        self.substrate
            .enqueue(self.volume_id(volume), entry, blobs)
            .await
    }

    pub async fn peek_heads(
        &self,
        lease: &LeaseGuard,
        max_heads: usize,
    ) -> Result<Vec<InboxHeadBatch>, StoreError> {
        self.substrate.peek_heads(lease, max_heads).await
    }
}

fn session_ops(ops: Vec<WriteOp>, expected: Option<&Cursor>) -> Result<Vec<WriteOp>, StoreError> {
    let mut decisions = BTreeSet::new();
    let mut checked = Vec::with_capacity(ops.len());
    for op in ops {
        let key = match &op {
            WriteOp::Put { key, .. }
            | WriteOp::Delete { key }
            | WriteOp::ExpectAbsent { key }
            | WriteOp::ExpectHash { key, .. } => Some(key),
            WriteOp::AckInboxHead { .. } => None,
        };
        if let Some(key) = key {
            match (StoreKey::decode(key), &op) {
                (None, _) => return Err(invalid_operation("invalid Session key")),
                (Some(StoreKey::Authority), WriteOp::Put { .. } | WriteOp::Delete { .. })
                    if expected.is_none() =>
                {
                    return Err(invalid_operation(
                        "writing Session authority requires a head cursor",
                    ));
                }
                (Some(StoreKey::ApprovalDecision(_)), WriteOp::Delete { .. }) => {
                    return Err(invalid_operation("approval decisions cannot be deleted"));
                }
                (Some(StoreKey::ApprovalDecision(_)), WriteOp::Put { .. }) => {
                    if !decisions.insert(key.clone()) {
                        return Err(invalid_operation(
                            "duplicate approval decision in one commit",
                        ));
                    }
                    checked.push(WriteOp::ExpectAbsent { key: key.clone() });
                }
                _ => {}
            }
        }
        checked.push(op);
    }
    Ok(checked)
}

fn invalid_operation(reason: &'static str) -> StoreError {
    StoreError::InvalidOperation {
        reason: reason.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_coordinates_match_the_frozen_domains() {
        let authority = HostId([0x63; 32]);
        let session = [0x47; 16];
        for (volume, domain, coordinate) in [
            (
                Volume::Catalog,
                b"octoii/v1/volume/catalog".as_slice(),
                authority.0.as_slice(),
            ),
            (
                Volume::Secrets,
                b"octoii/v1/volume/secrets".as_slice(),
                authority.0.as_slice(),
            ),
            (
                Volume::Memory,
                b"octoii/v1/volume/memory".as_slice(),
                authority.0.as_slice(),
            ),
            (
                Volume::Session(session),
                b"octoii/v1/volume/session".as_slice(),
                session.as_slice(),
            ),
        ] {
            let hash = blake3::hash(&[domain, coordinate].concat());
            assert_eq!(volume.id(authority).0, hash.as_bytes()[..16]);
        }
        assert_eq!(
            Volume::Session(session).id(authority),
            Volume::Session(session).id(HostId([0; 32]))
        );
        assert_ne!(
            Volume::Catalog.id(authority),
            Volume::Catalog.id(HostId([0; 32]))
        );
        assert_eq!(
            Volume::Secrets.spec(authority).privacy,
            VolumePrivacy::Strict
        );
        assert_eq!(
            Volume::Session(session).spec(authority).archive_policies,
            vec![StoreKey::log_archive_policy()]
        );
    }

    #[test]
    fn encodes_exact_session_keys() {
        let proc = *b"id/with/slashes\0";
        let log = StoreKey::Log {
            proc,
            seq: 0x202f62,
        };
        let driver = StoreKey::Driver {
            proc,
            key: b"ckpt/turn",
        };
        let keys = [
            (StoreKey::Authority, Bytes::from_static(b"authority")),
            (StoreKey::Meta, Bytes::from_static(b"meta")),
            (
                StoreKey::Proc(proc),
                [b"procs/".as_slice(), proc.as_slice()].concat().into(),
            ),
            (
                log,
                [b"log/".as_slice(), proc.as_slice(), b"/\0\0\0\0\0 /b"]
                    .concat()
                    .into(),
            ),
            (
                StoreKey::ApprovalRequest(b"req"),
                Bytes::from_static(b"approvals/req/req"),
            ),
            (
                StoreKey::ApprovalDecision(b"req"),
                Bytes::from_static(b"approvals/dec/req"),
            ),
            (
                StoreKey::Dispatch([0x2f; 16]),
                Bytes::from_static(b"dispatches/////////////////"),
            ),
            (
                StoreKey::Outbox(proc),
                [b"outbox/".as_slice(), proc.as_slice()].concat().into(),
            ),
            (
                StoreKey::Alarm(proc),
                [b"alarms/".as_slice(), proc.as_slice()].concat().into(),
            ),
            (
                StoreKey::Artifact(b"one"),
                Bytes::from_static(b"artifacts/one"),
            ),
            (StoreKey::View(b"first"), Bytes::from_static(b"views/first")),
            (
                StoreKey::Scratch(b"draft"),
                Bytes::from_static(b"scratch/draft"),
            ),
            (
                driver,
                [b"driver/".as_slice(), proc.as_slice(), b"/ckpt/turn"]
                    .concat()
                    .into(),
            ),
        ];
        for (key, encoded) in keys {
            assert_eq!(key.encode(), encoded);
            assert_eq!(StoreKey::decode(&encoded), Some(key));
        }
        assert_eq!(StoreKey::decode(b"timeline/1"), None);
        assert_eq!(StoreKey::decode(b"_inbox/my_entry"), None);
        assert_eq!(StoreKey::Authority.merge_rule(), MergeRule::Fenced);
        assert_eq!(StoreKey::Meta.merge_rule(), MergeRule::LastWriteWins);
    }

    #[test]
    fn archive_stream_identity_uses_the_full_fixed_width_proc_id() {
        let first = *b"proc/alpha/beta!";
        let second = *b"proc/alpha/beta?";
        let policy = StoreKey::log_archive_policy();
        let left = StoreKey::Log {
            proc: first,
            seq: 0x2f,
        }
        .encode();
        let right = StoreKey::Log {
            proc: second,
            seq: 0x2f,
        }
        .encode();
        let stream_end = policy.prefix.len() + policy.stream_prefix_len;
        assert_eq!(
            &left[..stream_end],
            [policy.prefix.as_ref(), first.as_slice()].concat()
        );
        assert_eq!(
            &right[..stream_end],
            [policy.prefix.as_ref(), second.as_slice()].concat()
        );
        assert_ne!(&left[..stream_end], &right[..stream_end]);
        assert!(left.starts_with(&StoreKey::log_prefix(first)));
        assert!(!right.starts_with(&StoreKey::log_prefix(first)));
        assert!(
            StoreKey::Log {
                proc: first,
                seq: 255
            }
            .encode()
                < StoreKey::Log {
                    proc: first,
                    seq: 256
                }
                .encode()
        );
    }

    #[test]
    fn read_only_envelopes_are_scoped_and_never_include_secrets() {
        let store = OctoiiStore::daemon_writer((), HostId([7; 32]));
        assert!(matches!(
            store.read_only_envelope([Volume::Catalog, Volume::Secrets]),
            Err(StoreError::Unauthorized)
        ));
        let envelope = store
            .read_only_envelope([Volume::Catalog, Volume::Session([1; 16])])
            .unwrap();
        assert_eq!(
            envelope.allowed,
            BTreeSet::from([
                store.volume_id(Volume::Catalog),
                store.volume_id(Volume::Session([1; 16]))
            ])
        );
    }

    #[test]
    fn session_decisions_are_conditionally_inserted_under_their_own_key() {
        let req = StoreKey::ApprovalRequest(b"same").encode();
        let dec = StoreKey::ApprovalDecision(b"same").encode();
        let put = |key| WriteOp::Put {
            key,
            value: Bytes::new(),
            blobs: Vec::new(),
        };
        let ops = session_ops(vec![put(req.clone()), put(dec.clone())], None).unwrap();
        let [
            WriteOp::Put { key: request, .. },
            WriteOp::ExpectAbsent { key: expect },
            WriteOp::Put { key: decision, .. },
        ] = ops.as_slice()
        else {
            panic!("incorrect approval batch");
        };
        assert_eq!(request, &req);
        assert_eq!(expect, &dec);
        assert_eq!(decision, &dec);
        assert_ne!(request, decision);
        assert!(session_ops(vec![put(dec.clone()), put(dec)], None).is_err());
    }

    #[test]
    fn concurrent_approval_decisions_have_one_winner() {
        use std::sync::Barrier;

        use crate::mem::MemVolumeStore;
        use crate::volume::{HlcTimestamp, ReadView};

        let host = HostId([7; 32]);
        let backend = MemVolumeStore::new(host, || HlcTimestamp {
            physical_ms: 100,
            logical: 1,
            node_id: 8,
        });
        let store = OctoiiStore::daemon_writer(backend, host);
        let volume = Volume::Session([8; 16]);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let request = StoreKey::ApprovalRequest(b"request").encode();
        let decision = StoreKey::ApprovalDecision(b"request").encode();
        let put = |key, value: &'static [u8]| WriteOp::Put {
            key,
            value: Bytes::from_static(value),
            blobs: Vec::new(),
        };
        let lease = runtime.block_on(async {
            store.open_volume(volume).await.unwrap();
            let lease = store.acquire_lease(volume, 1000).await.unwrap();
            store
                .commit(volume, &lease, None, vec![put(request.clone(), b"pending")])
                .await
                .unwrap();
            lease
        });

        let barrier = Barrier::new(2);
        let compete = |value: &'static [u8]| {
            barrier.wait();
            runtime.handle().block_on(store.commit(
                volume,
                &lease,
                None,
                vec![put(decision.clone(), value)],
            ))
        };
        let (approve, deny) = std::thread::scope(|scope| {
            let approve = scope.spawn(|| compete(b"approve"));
            let deny = scope.spawn(|| compete(b"deny"));
            (approve.join().unwrap(), deny.join().unwrap())
        });
        let (winner, loser) = match (approve, deny) {
            (Ok(_), Err(loser)) => (b"approve".as_slice(), loser),
            (Err(loser), Ok(_)) => (b"deny".as_slice(), loser),
            _ => panic!("exactly one approval decision must be accepted"),
        };
        assert!(matches!(loser, StoreError::PreconditionFailed { key, .. } if key == decision));
        runtime.block_on(async {
            let view = store.open_view(volume).await.unwrap();
            assert_eq!(
                view.get(&request).await.unwrap().as_deref(),
                Some(b"pending".as_slice())
            );
            assert_eq!(view.get(&decision).await.unwrap().as_deref(), Some(winner));
        });
    }

    #[tokio::test]
    async fn read_only_denial_gates_snapshots_advancement_and_watch() {
        use crate::mem::MemVolumeStore;
        use crate::volume::{HlcTimestamp, ReadView};

        let host = HostId([2; 32]);
        let backend = MemVolumeStore::new(host, || HlcTimestamp {
            physical_ms: 100,
            logical: 1,
            node_id: 3,
        });
        let store = OctoiiStore::daemon_writer(backend.clone(), host);
        store.open_volume(Volume::Catalog).await.unwrap();
        store.open_volume(Volume::Secrets).await.unwrap();
        let envelope = store.read_only_envelope([Volume::Catalog]).unwrap();
        let reader = OctoiiStore::read_only(backend, envelope);
        let catalog = reader
            .open_view(reader.volume_id(Volume::Catalog))
            .await
            .unwrap();
        let secrets = reader.volume_id(Volume::Secrets);
        assert!(matches!(
            reader.open_view(secrets).await,
            Err(StoreError::Unauthorized)
        ));
        assert!(matches!(
            reader.advance(secrets, catalog.cursor()).await,
            Err(StoreError::Unauthorized)
        ));
        assert!(matches!(
            reader.watch_prefixes(secrets, None, Vec::new()).await,
            Err(StoreError::Unauthorized)
        ));
    }

    #[tokio::test]
    async fn archive_and_scan_keep_binary_proc_streams_separate() {
        use crate::mem::MemVolumeStore;
        use crate::volume::{HlcTimestamp, ReadView, ScanOrder};

        let host = HostId([6; 32]);
        let backend = MemVolumeStore::new(host, || HlcTimestamp {
            physical_ms: 50,
            logical: 0,
            node_id: 6,
        });
        let volume = Volume::Session([7; 16]);
        let mut spec = volume.spec(host);
        spec.archive_policies[0].hot_tail_keys = 1;
        backend.open_volume(spec).await.unwrap();
        let store = OctoiiStore::daemon_writer(backend, host);
        let lease = store.acquire_lease(volume, 300).await.unwrap();
        let streams = [*b"proc/alpha/beta!", *b"proc/alpha/beta?"];
        let keys = |proc| (0x2f..=0x30).map(move |seq| StoreKey::Log { proc, seq }.encode());
        let ops = streams
            .into_iter()
            .flat_map(|proc| {
                keys(proc).map(move |key| WriteOp::Put {
                    key,
                    value: Bytes::copy_from_slice(&proc),
                    blobs: Vec::new(),
                })
            })
            .collect();
        store.commit(volume, &lease, None, ops).await.unwrap();
        let view = store.open_view(volume).await.unwrap();
        for proc in streams {
            let result = view
                .scan_prefix(&StoreKey::log_prefix(proc), ScanOrder::Asc, None, 4)
                .await
                .unwrap();
            let expected: Vec<_> = keys(proc)
                .map(|key| (key, Bytes::copy_from_slice(&proc)))
                .collect();
            assert_eq!(result.entries, expected);
            assert_eq!(result.cold_gap, None);
            let sealed = keys(proc).next().unwrap();
            assert!(matches!(
                store
                    .commit(volume, &lease, None, vec![WriteOp::Delete { key: sealed }])
                    .await,
                Err(StoreError::ArchivedKeyImmutable)
            ));
        }
    }
}
