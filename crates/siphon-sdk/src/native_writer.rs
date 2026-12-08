use std::{
    ffi::c_void,
    ptr::{self, NonNull},
    rc::{Rc, Weak},
    sync::Arc,
};

use super::NativeLibrary;
use bytes::Bytes;
use zeroize::Zeroize;

use crate::{
    FenceState, IntegrityKind, PreconditionKind, StoreError,
    volume::{
        ArchivePolicy, BlobAttach, BlobRef, Cursor, HlcTimestamp, HostId, LeaseGuard, StagedBlob,
        VolumeId, WriteOp,
    },
};

use super::{
    Abi, Callback, ENGINE_CLOSED, Engine, Error, Free, LocalFuture, OK, VolumeCursorWire,
    VolumeReadAccess, VolumeReadAccessWire, complete, receive,
};

const CAP_FENCED_WRITE: u64 = 32;

#[repr(C)]
pub(super) struct PolicyWire {
    prefix: *const u8,
    prefix_len: usize,
    stream_prefix_len: usize,
    hot_tail_keys: u32,
    segment_keys: u32,
    segment_max_bytes: u32,
}

impl From<&ArchivePolicy> for PolicyWire {
    fn from(policy: &ArchivePolicy) -> Self {
        Self {
            prefix: policy.prefix.as_ptr(),
            prefix_len: policy.prefix.len(),
            stream_prefix_len: policy.stream_prefix_len,
            hot_tail_keys: policy.hot_tail_keys,
            segment_keys: policy.segment_keys,
            segment_max_bytes: policy.segment_max_bytes,
        }
    }
}

#[repr(C)]
pub(super) struct LeaseWire {
    volume: [u8; 16],
    holder: [u8; 32],
    epoch: u64,
    expires_ms: u64,
    expires_logical: u32,
    expires_node_id: u32,
}

#[repr(C)]
#[derive(Default)]
pub(super) struct BlobWire {
    id: [u8; 32],
    key: [u8; 32],
    key_epoch: u32,
    size: u64,
}

impl From<&BlobRef> for BlobWire {
    fn from(blob: &BlobRef) -> Self {
        let (id, key) = blob.capability();
        Self {
            id: *id,
            key: *key,
            key_epoch: blob.key_epoch(),
            size: blob.size(),
        }
    }
}

impl Drop for BlobWire {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

#[repr(C)]
pub(super) struct OpWire {
    tag: u32,
    key: *const u8,
    key_len: usize,
    value: *const u8,
    value_len: usize,
    expected_hash: [u8; 32],
    staged: *const *const c_void,
    staged_count: usize,
    existing: *const BlobWire,
    existing_count: usize,
}

type Open = unsafe extern "C" fn(
    *const c_void,
    *const VolumeReadAccessWire,
    *const [u8; 32],
    *const PolicyWire,
    usize,
    *mut *mut c_void,
) -> u32;
type Lease = unsafe extern "C" fn(
    *const c_void,
    *const c_void,
    *const LeaseWire,
    u64,
    u64,
    Option<Callback>,
    *mut c_void,
) -> u32;
type Commit = unsafe extern "C" fn(
    *const c_void,
    *const c_void,
    *const LeaseWire,
    *const VolumeCursorWire,
    *const OpWire,
    usize,
    u64,
    Option<Callback>,
    *mut c_void,
) -> u32;
type Tombstone =
    unsafe extern "C" fn(*const c_void, *const c_void, u64, Option<Callback>, *mut c_void) -> u32;
type Stage = unsafe extern "C" fn(*const c_void, *const u8, usize, *mut *mut c_void) -> u32;
type Reference = unsafe extern "C" fn(*const c_void, *mut BlobWire) -> u32;

const CAP_HUB_WRITE: u64 = 65_536;
type OpenHub = unsafe extern "C" fn(
    *const c_void,
    *const VolumeReadAccessWire,
    *const [u8; 32],
    *const PolicyWire,
    usize,
    *const super::replica::TransportWire,
    *mut *mut c_void,
) -> u32;
type PublishRoster = unsafe extern "C" fn(
    *const c_void,
    *const c_void,
    *const u8,
    usize,
    u64,
    Option<Callback>,
    *mut c_void,
) -> u32;

#[derive(Clone, Copy)]
struct HubWriteApi {
    open: OpenHub,
    publish_roster: PublishRoster,
    prepare_gc: Tombstone,
    refresh: Tombstone,
}

#[derive(Clone, Copy)]
pub(super) struct WriteApi {
    open: Open,
    hub: Option<HubWriteApi>,
    free: Free,
    lease: Lease,
    commit: Commit,
    tombstone: Tombstone,
    stage: Stage,
    reference: Reference,
    pub(super) free_blob: Free,
}

impl WriteApi {
    pub(super) unsafe fn load(
        library: &NativeLibrary,
        capabilities: u64,
    ) -> Result<Option<Self>, Error> {
        if capabilities & CAP_FENCED_WRITE == 0 {
            return Ok(None);
        }
        // SAFETY: The caller verified the pinned v1 library and queried its writer capability.
        unsafe {
            Ok(Some(Self {
                open: native_symbol!(library, siphon_volume_writer_open)?,
                hub: if capabilities & CAP_HUB_WRITE != 0 {
                    Some(HubWriteApi {
                        open: native_symbol!(library, siphon_volume_hub_writer_open)?,
                        publish_roster: native_symbol!(library, siphon_volume_hub_publish_roster)?,
                        prepare_gc: native_symbol!(library, siphon_volume_hub_prepare_gc)?,
                        refresh: native_symbol!(library, siphon_volume_hub_refresh)?,
                    })
                } else {
                    None
                },
                free: native_symbol!(library, siphon_volume_writer_free)?,
                lease: native_symbol!(library, siphon_volume_lease)?,
                commit: native_symbol!(library, siphon_volume_commit)?,
                tombstone: native_symbol!(library, siphon_volume_tombstone)?,
                stage: native_symbol!(library, siphon_volume_stage_blob)?,
                reference: native_symbol!(library, siphon_staged_blob_ref)?,
                free_blob: native_symbol!(library, siphon_staged_blob_free)?,
            }))
        }
    }
}

pub struct NativeVolumeWriter {
    pub(super) handle: NonNull<c_void>,
    abi: Arc<Abi>,
    api: WriteApi,
    pub(super) hub: bool,
    pub(super) volume: VolumeId,
    pub(super) origin: Weak<Engine>,
}

impl Engine {
    pub fn open_volume_writer(
        self: &Rc<Self>,
        access: VolumeReadAccess<'_>,
        signer: &[u8; 32],
        archive: &[ArchivePolicy],
    ) -> Result<NativeVolumeWriter, Error> {
        let api = self.abi.volume_write.ok_or(Error::MissingCapabilities)?;
        let encoded = super::EncodedAccess::new(&access)?;
        let policies: Vec<_> = archive.iter().map(PolicyWire::from).collect();
        let mut handle = ptr::null_mut();
        // SAFETY: All input buffers live through the synchronous open call.
        let status = unsafe {
            (api.open)(
                self.handle.as_ptr(),
                &encoded.wire,
                signer,
                policies.as_ptr(),
                policies.len(),
                &mut handle,
            )
        };
        if status != OK {
            return Err(decode_error(status, None));
        }
        self.finish_writer(api, handle, access.volume, false)
    }

    /// Enroll an authoritative writer. Every canonical publication uses the selected Hub.
    pub fn open_hub_volume_writer(
        self: &Rc<Self>,
        access: VolumeReadAccess<'_>,
        signer: &[u8; 32],
        archive: &[ArchivePolicy],
        transport: impl super::AuthenticatedHubTransport,
    ) -> Result<NativeVolumeWriter, Error> {
        let api = self.abi.volume_write.ok_or(Error::MissingCapabilities)?;
        let open = api.hub.ok_or(Error::MissingCapabilities)?.open;
        let encoded = super::EncodedAccess::new(&access)?;
        let policies: Vec<_> = archive.iter().map(PolicyWire::from).collect();
        let mut handle = ptr::null_mut();
        let status = super::replica::TransportWire::submit(transport, |descriptor| {
            // SAFETY: The native function borrows all buffers during enrollment and
            // adopts the transport only on success.
            unsafe {
                open(
                    self.handle.as_ptr(),
                    &encoded.wire,
                    signer,
                    policies.as_ptr(),
                    policies.len(),
                    descriptor,
                    &mut handle,
                )
            }
        });
        if status != OK {
            return Err(decode_error(status, None).for_hub(true));
        }
        self.finish_writer(api, handle, access.volume, true)
    }

    fn finish_writer(
        self: &Rc<Self>,
        api: WriteApi,
        handle: *mut c_void,
        volume: VolumeId,
        hub: bool,
    ) -> Result<NativeVolumeWriter, Error> {
        Ok(NativeVolumeWriter {
            handle: NonNull::new(handle).ok_or(Error::Disconnected)?,
            abi: self.abi.clone(),
            api,
            hub,
            volume,
            origin: Rc::downgrade(self),
        })
    }
}

impl NativeVolumeWriter {
    /// Publish a signed successor roster. The host re-enrolls using the new trusted tip.
    pub fn publish_hub_roster(
        &self,
        roster: &[u8],
    ) -> Result<LocalFuture<Result<(), Error>>, Error> {
        let publish = self
            .api
            .hub
            .ok_or(Error::MissingCapabilities)?
            .publish_roster;
        let response = self.request(|engine, writer, id| {
            // SAFETY: The roster and engine are borrowed through submission.
            Ok(unsafe {
                publish(
                    engine.handle.as_ptr(),
                    writer,
                    roster.as_ptr(),
                    roster.len(),
                    id,
                    Some(complete),
                    engine.callbacks.context(),
                )
            })
        })?;
        Ok(Box::pin(async move { response.await.map(drop) }))
    }

    /// Submit a reachability mark to the Hub. The Hub owns its grace and sweep.
    pub fn prepare_hub_gc(&self) -> Result<LocalFuture<Result<(), Error>>, Error> {
        let prepare = self.api.hub.ok_or(Error::MissingCapabilities)?.prepare_gc;
        self.hub_command(prepare)
    }

    pub fn refresh_hub(&self) -> Result<LocalFuture<Result<(), Error>>, Error> {
        let refresh = self.api.hub.ok_or(Error::MissingCapabilities)?.refresh;
        self.hub_command(refresh)
    }

    fn hub_command(&self, command: Tombstone) -> Result<LocalFuture<Result<(), Error>>, Error> {
        let response = self.request(|engine, writer, id| {
            // SAFETY: Native copies the operation before returning.
            Ok(unsafe {
                command(
                    engine.handle.as_ptr(),
                    writer,
                    id,
                    Some(complete),
                    engine.callbacks.context(),
                )
            })
        })?;
        Ok(Box::pin(async move { response.await.map(drop) }))
    }

    pub fn lease(
        &self,
        previous: Option<&LeaseGuard>,
        ttl_ms: u64,
    ) -> Result<LocalFuture<Result<LeaseGuard, Error>>, Error> {
        let engine = self.origin.upgrade().ok_or(Error::Status(ENGINE_CLOSED))?;
        let id = engine.next_id()?;
        let previous = previous.map(LeaseWire::from);
        let previous = previous.as_ref().map_or(ptr::null(), ptr::from_ref);
        let receiver = engine.callbacks.register(id)?;
        // SAFETY: The native engine owns a copy of the previous guard after submission.
        let status = unsafe {
            (self.api.lease)(
                engine.handle.as_ptr(),
                self.handle.as_ptr(),
                previous,
                ttl_ms,
                id,
                Some(complete),
                engine.callbacks.context(),
            )
        };
        let hub = self.hub;
        engine
            .callbacks
            .finish_submission(id, status)
            .map_err(|error| error.for_hub(hub))?;
        Ok(Box::pin(async move {
            let wire = receive(receiver)
                .await
                .map_err(|error| error.for_hub(hub))?
                .ok_or(Error::Disconnected)?;
            decode_lease(wire.as_slice()).ok_or(Error::Disconnected)
        }))
    }

    /// The returned future can be dropped before completion. An accepted
    /// transaction still owns its copied inputs and retained blob pins.
    pub fn commit(
        &self,
        lease: &LeaseGuard,
        expected: &Cursor,
        ops: Vec<WriteOp>,
    ) -> Result<LocalFuture<Result<Cursor, Error>>, Error> {
        self.commit_optional(lease, Some(expected), ops)
    }

    pub(super) fn commit_optional(
        &self,
        lease: &LeaseGuard,
        expected: Option<&Cursor>,
        ops: Vec<WriteOp>,
    ) -> Result<LocalFuture<Result<Cursor, Error>>, Error> {
        let engine = self.origin.upgrade().ok_or(Error::Status(ENGINE_CLOSED))?;
        if expected.is_none() && engine.abi.operations.is_none() {
            return Err(Error::MissingCapabilities);
        }
        let expected = expected.map(VolumeCursorWire::from);
        let attachments: Vec<_> = ops
            .iter()
            .map(Attachments::for_op)
            .collect::<Result<_, _>>()?;
        let ack_values: Vec<_> = ops
            .iter()
            .map(|op| match op {
                WriteOp::AckInboxHead {
                    head_hash,
                    batch_digest,
                    ..
                } => [head_hash.as_slice(), batch_digest.as_slice()].concat(),
                _ => Vec::new(),
            })
            .collect();
        let wire: Vec<_> = ops
            .iter()
            .zip(&attachments)
            .zip(&ack_values)
            .map(|((op, blobs), ack)| encode_op(op, blobs, ack))
            .collect::<Result<_, _>>()?;
        let id = engine.next_id()?;
        let receiver = engine.callbacks.register(id)?;
        // SAFETY: The SDK retains every pointed-to allocation until native
        // submission has copied the input and retained the staged pins.
        let status = unsafe {
            (self.api.commit)(
                engine.handle.as_ptr(),
                self.handle.as_ptr(),
                &LeaseWire::from(lease),
                expected.as_ref().map_or(ptr::null(), ptr::from_ref),
                wire.as_ptr(),
                wire.len(),
                id,
                Some(complete),
                engine.callbacks.context(),
            )
        };
        let hub = self.hub;
        engine
            .callbacks
            .finish_submission(id, status)
            .map_err(|error| error.for_hub(hub))?;
        Ok(Box::pin(async move {
            let wire = receive(receiver)
                .await
                .map_err(|error| error.for_hub(hub))?
                .ok_or(Error::Disconnected)?;
            decode_cursor(wire.as_slice()).ok_or(Error::Disconnected)
        }))
    }

    pub fn tombstone(&self) -> Result<LocalFuture<Result<(), Error>>, Error> {
        let engine = self.origin.upgrade().ok_or(Error::Status(ENGINE_CLOSED))?;
        let id = engine.next_id()?;
        let receiver = engine.callbacks.register(id)?;
        // SAFETY: The engine and writer remain live through submission.
        let status = unsafe {
            (self.api.tombstone)(
                engine.handle.as_ptr(),
                self.handle.as_ptr(),
                id,
                Some(complete),
                engine.callbacks.context(),
            )
        };
        let hub = self.hub;
        engine
            .callbacks
            .finish_submission(id, status)
            .map_err(|error| error.for_hub(hub))?;
        Ok(Box::pin(async move {
            receive(receiver)
                .await
                .map(drop)
                .map_err(|error| error.for_hub(hub))
        }))
    }

    pub(super) fn request(
        &self,
        submit: impl FnOnce(&Engine, *const c_void, u64) -> Result<u32, Error>,
    ) -> Result<LocalFuture<Result<Option<super::OwnedBytes>, Error>>, Error> {
        let engine = self.origin.upgrade().ok_or(Error::Status(ENGINE_CLOSED))?;
        let id = engine.next_id()?;
        let receiver = engine.callbacks.register(id)?;
        let status = match submit(&engine, self.handle.as_ptr(), id) {
            Ok(status) => status,
            Err(error) => {
                engine.callbacks.remove(id);
                return Err(error);
            }
        };
        let hub = self.hub;
        engine
            .callbacks
            .finish_submission(id, status)
            .map_err(|error| error.for_hub(hub))?;
        Ok(Box::pin(async move {
            receive(receiver).await.map_err(|error| error.for_hub(hub))
        }))
    }

    pub fn stage_blob(&self, data: &[u8]) -> Result<StagedBlob, Error> {
        let mut handle = ptr::null_mut();
        // SAFETY: The writer, borrowed input and output remain live through staging.
        let status = unsafe {
            (self.api.stage)(self.handle.as_ptr(), data.as_ptr(), data.len(), &mut handle)
        };
        if status != OK {
            return Err(decode_error(status, None));
        }
        let pin = NativePin::take(handle, self.abi.clone()).ok_or(Error::Disconnected)?;
        self.staged_reference(pin)
    }

    pub(super) fn staged_reference(&self, pin: NativePin) -> Result<StagedBlob, Error> {
        let mut wire = BlobWire::default();
        // SAFETY: The SDK holds the native pin and writable output for this call.
        let status = unsafe { (self.api.reference)(pin.as_ptr(), &mut wire) };
        if status != OK {
            return Err(decode_error(status, None));
        }
        let reference = BlobRef::new(wire.id, wire.key, wire.key_epoch, wire.size);
        Ok(StagedBlob::from_pin(self.volume, reference, pin))
    }
}

impl Drop for NativeVolumeWriter {
    fn drop(&mut self) {
        // SAFETY: This object owns the native writer and keeps its library alive.
        unsafe { (self.api.free)(self.handle.as_ptr()) };
    }
}

pub(super) struct NativePin {
    address: usize,
    free: Free,
    _abi: Arc<Abi>,
}

impl NativePin {
    pub(super) fn take(raw: *mut c_void, abi: Arc<Abi>) -> Option<Self> {
        NonNull::new(raw).map(|handle| Self {
            address: handle.as_ptr().expose_provenance(),
            free: abi
                .volume_write
                .expect("staging uses volume write API")
                .free_blob,
            _abi: abi,
        })
    }

    fn as_ptr(&self) -> *mut c_void {
        ptr::with_exposed_provenance_mut(self.address)
    }
}

impl Drop for NativePin {
    fn drop(&mut self) {
        // SAFETY: The handle came from staging and this is its unique owner.
        unsafe { (self.free)(self.as_ptr()) };
    }
}

#[derive(Default)]
pub(super) struct Attachments {
    staged: Vec<*const c_void>,
    existing: Vec<BlobWire>,
}

impl Attachments {
    pub(super) fn for_op(op: &WriteOp) -> Result<Self, Error> {
        let mut handles = Self::default();
        if let WriteOp::Put { blobs, .. } = op {
            for blob in blobs {
                match blob {
                    BlobAttach::Staged(blob) => {
                        let pin = blob.pin::<NativePin>().ok_or(StoreError::Unauthorized)?;
                        handles.staged.push(pin.as_ptr().cast_const());
                    }
                    BlobAttach::Existing(blob) => {
                        let (id, key) = blob.capability();
                        handles.existing.push(BlobWire {
                            id: *id,
                            key: *key,
                            key_epoch: blob.key_epoch(),
                            size: blob.size(),
                        });
                    }
                }
            }
        }
        Ok(handles)
    }
}

pub(super) fn encode_op(
    op: &WriteOp,
    attachments: &Attachments,
    ack: &[u8],
) -> Result<OpWire, Error> {
    let (tag, key, value, expected_hash) = match op {
        WriteOp::Put { key, value, .. } => (0, key.as_ref(), value.as_ref(), [0; 32]),
        WriteOp::Delete { key } => (1, key.as_ref(), &[][..], [0; 32]),
        WriteOp::ExpectAbsent { key } => (2, key.as_ref(), &[][..], [0; 32]),
        WriteOp::ExpectHash { key, blake3 } => (3, key.as_ref(), &[][..], *blake3),
        WriteOp::AckInboxHead { writer, .. } => (4, writer.0.as_slice(), ack, [0; 32]),
    };
    Ok(OpWire {
        tag,
        key: key.as_ptr(),
        key_len: key.len(),
        value: value.as_ptr(),
        value_len: value.len(),
        expected_hash,
        staged: attachments.staged.as_ptr(),
        staged_count: attachments.staged.len(),
        existing: attachments.existing.as_ptr(),
        existing_count: attachments.existing.len(),
    })
}

impl From<&LeaseGuard> for LeaseWire {
    fn from(lease: &LeaseGuard) -> Self {
        Self {
            volume: lease.volume.0,
            holder: lease.holder.0,
            epoch: lease.epoch,
            expires_ms: lease.expires_hlc.physical_ms,
            expires_logical: lease.expires_hlc.logical,
            expires_node_id: lease.expires_hlc.node_id,
        }
    }
}

impl From<&Cursor> for VolumeCursorWire {
    fn from(cursor: &Cursor) -> Self {
        Self {
            volume: cursor.volume().0,
            epoch: cursor.epoch(),
            sequence: cursor.seq(),
            key_epoch: cursor.key_epoch(),
            head_hash: cursor.head_hash(),
        }
    }
}

fn decode_lease(mut wire: &[u8]) -> Option<LeaseGuard> {
    let volume = VolumeId(take(&mut wire)?);
    let holder = HostId(take(&mut wire)?);
    let epoch = u64::from_le_bytes(take(&mut wire)?);
    let expires_hlc = HlcTimestamp {
        physical_ms: u64::from_le_bytes(take(&mut wire)?),
        logical: u32::from_le_bytes(take(&mut wire)?),
        node_id: u32::from_le_bytes(take(&mut wire)?),
    };
    wire.is_empty().then_some(LeaseGuard {
        volume,
        epoch,
        holder,
        expires_hlc,
    })
}

pub(super) fn decode_cursor(mut wire: &[u8]) -> Option<Cursor> {
    let cursor = Cursor::new(
        VolumeId(take(&mut wire)?),
        u64::from_le_bytes(take(&mut wire)?),
        u64::from_le_bytes(take(&mut wire)?),
        u32::from_le_bytes(take(&mut wire)?),
        take(&mut wire)?,
    );
    wire.is_empty().then_some(cursor)
}

pub(super) fn take<const N: usize>(wire: &mut &[u8]) -> Option<[u8; N]> {
    let (field, rest) = wire.split_first_chunk()?;
    *wire = rest;
    Some(*field)
}

pub(super) fn decode_error(status: u32, payload: Option<&[u8]>) -> Error {
    structured_error(status, payload).map_or(Error::Status(status), Error::Store)
}

pub(super) fn structured_error(status: u32, payload: Option<&[u8]>) -> Option<StoreError> {
    let malformed = || {
        Some(StoreError::Corrupt {
            detail: format!("invalid native error payload for status {status}"),
        })
    };
    let wire = payload.unwrap_or_default();
    let error = match status {
        6 => StoreError::VolumeTombstoned,
        7 => StoreError::Unauthorized,
        8 => StoreError::IntegrityViolation(IntegrityKind::ForkDetected),
        9 => StoreError::EpochFenced(match wire {
            [0] => FenceState::Unobserved,
            [1, epoch @ ..] => {
                let Ok(epoch) = epoch.try_into() else {
                    return malformed();
                };
                FenceState::NoLease {
                    observed_epoch: Some(u64::from_le_bytes(epoch)),
                }
            }
            [2, lease @ ..] => {
                let Some(lease) = decode_lease(lease) else {
                    return malformed();
                };
                FenceState::Held {
                    holder: lease.holder,
                    epoch: lease.epoch,
                    expires_hlc: lease.expires_hlc,
                }
            }
            _ => return malformed(),
        }),
        10 => {
            let (current_hash, current_epoch, current_seq) = match wire {
                [] => (None, None, None),
                _ => {
                    let mut wire = wire;
                    let (Some(hash), Some(epoch), Some(sequence)) =
                        (take(&mut wire), take(&mut wire), take(&mut wire))
                    else {
                        return malformed();
                    };
                    if !wire.is_empty() {
                        return malformed();
                    }
                    (
                        Some(hash),
                        Some(u64::from_le_bytes(epoch)),
                        Some(u64::from_le_bytes(sequence)),
                    )
                }
            };
            StoreError::HeadConflict {
                current_hash,
                current_epoch,
                current_seq,
            }
        }
        11 => {
            let Some((kind, key)) = wire.split_first() else {
                return malformed();
            };
            let kind = match kind {
                0 => PreconditionKind::AlreadyExists,
                1 => PreconditionKind::HashMismatch,
                2 => PreconditionKind::InboxHeadChanged,
                3 => PreconditionKind::ArchiveSequenceMismatch,
                _ => return malformed(),
            };
            StoreError::PreconditionFailed {
                kind,
                key: Bytes::copy_from_slice(key),
            }
        }
        12 => StoreError::ArchivedKeyImmutable,
        13 => {
            let mut wire = wire;
            let Some(blob) = super::scan::decode_blob(&mut wire).filter(|_| wire.is_empty()) else {
                return malformed();
            };
            StoreError::ColdSegmentUnavailable { blob }
        }
        14 => StoreError::Expired,
        15 => {
            let Ok(bytes) = wire.try_into() else {
                return malformed();
            };
            StoreError::GcPublicationFenced {
                cutoff_ms: u64::from_le_bytes(bytes),
            }
        }
        16 => StoreError::InvalidOperation {
            reason: "GC roots changed while marking".into(),
        },
        17 => StoreError::Unsupported {
            operation: crate::UnsupportedOperation::Sync,
        },
        _ => return None,
    };
    Some(error)
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::SigningKey;
    use octoii_e2ee::XWingSecretKey;
    use octoii_e2ee::{
        DeviceId, DeviceRoster, KeyEnvelope, Permission, RosterDevice, ScopeId, ScopeKey,
        ScopeKeyMode,
    };
    use sha2::{Digest, Sha256};

    use super::*;
    use crate::{
        NativeSiphon, NativeVolumeStore, SyncTransport,
        volume::{
            AdvanceOutcome, BackupOptions, ColdSegmentPolicy, InboxEntry, MergeRule, ReadView,
            RestoreOptions, ScanOrder, SyncConfig, SyncStatus, VolumeAdmin, VolumePrivacy,
            VolumeReader, VolumeSpec, VolumeWriter,
        },
    };

    #[derive(Default)]
    struct FixtureTransport(std::sync::Mutex<Vec<HostId>>);
    impl SyncTransport for FixtureTransport {
        fn configure(&self, config: SyncConfig) -> Result<(), StoreError> {
            *self.0.lock().unwrap() = config.peers;
            Ok(())
        }
        fn status(&self) -> Result<SyncStatus, StoreError> {
            Ok(SyncStatus {
                connected: self.0.lock().unwrap().clone(),
            })
        }
    }

    #[tokio::test]
    #[ignore = "requires a built siphon-ffi shared library"]
    async fn native_commit_survives_future_drop_and_releases_pins_after_close() {
        let file = std::path::PathBuf::from(std::env::var_os("SIPHON_FFI_TEST_LIBRARY").unwrap());
        let digest = Sha256::digest(std::fs::read(&file).unwrap()).into();
        let native = NativeSiphon::load_verified(&file, digest).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let engine = Rc::new(native.open(dir.path()).unwrap());
        let authority = SigningKey::from_bytes(&[17; 32]);
        let signer_seed = [18; 32];
        let signer = SigningKey::from_bytes(&signer_seed);
        let device = DeviceId::from_ed25519_key(&signer.verifying_key());
        let peer_seed = [19; 32];
        let peer_device =
            DeviceId::from_ed25519_key(&SigningKey::from_bytes(&peer_seed).verifying_key());
        let peer_recipient_seed = [33; 32];
        let peer_recipient = XWingSecretKey::from_seed(&peer_recipient_seed)
            .unwrap()
            .public_key();
        let scope = ScopeId([91; 16]);
        let recipient_seed = [32; 32];
        let recipient = XWingSecretKey::from_seed(&recipient_seed)
            .unwrap()
            .public_key();
        let mut roster = DeviceRoster::new(scope, 0, 0, ScopeKeyMode::Enveloped);
        roster.devices.insert(
            device,
            RosterDevice {
                agreement_key: recipient.clone(),
                permissions: [
                    Permission::Read,
                    Permission::Write,
                    Permission::AcquireLease,
                    Permission::Admin,
                ]
                .into(),
            },
        );
        roster.sign(&authority).unwrap();
        roster.devices.insert(
            peer_device,
            RosterDevice {
                agreement_key: peer_recipient.clone(),
                permissions: [Permission::Read, Permission::Write].into(),
            },
        );
        roster.sign(&authority).unwrap();
        let envelope = KeyEnvelope::seal(
            scope,
            0,
            &ScopeKey([27; 32]),
            &recipient,
            &authority,
            &mut rand::rngs::OsRng,
        )
        .unwrap()
        .encode();
        let peer_envelope = KeyEnvelope::seal(
            scope,
            0,
            &ScopeKey([27; 32]),
            &peer_recipient,
            &authority,
            &mut rand::rngs::OsRng,
        )
        .unwrap()
        .encode();
        let trusted_roster = roster.id().unwrap().0;
        let rosters = [roster.encode().unwrap()];
        let envelopes = [envelope.to_vec()];
        let peer_envelopes = [peer_envelope.to_vec()];
        let access = || VolumeReadAccess {
            volume: VolumeId(scope.0),
            authority: authority.verifying_key().to_bytes(),
            trusted_roster,
            device: device.to_ed25519_bytes(),
            recipient_seed: &recipient_seed,
            rosters: &rosters,
            envelopes: &envelopes,
            strict: true,
        };
        let writer = engine
            .open_volume_writer(access(), &signer_seed, &[])
            .unwrap();
        let lease = writer.lease(None, 30_000).unwrap().await.unwrap();
        drop(engine.open_volume_view_async(access(), &[]).unwrap());
        drop(
            writer
                .stage_blob_async(b"pin whose future was dropped")
                .unwrap(),
        );
        let (initial, mut watch) = engine
            .watch_volume(access(), &[], None, &[Bytes::from_static(b"stored")])
            .unwrap();
        let key = Bytes::from_static(b"stored\0key");
        let attachment = writer.stage_blob(b"attachment from C ABI").unwrap();
        let retained = writer.stage_blob(b"held through engine close").unwrap();
        let staged_ref = attachment.blob_ref().clone();
        let initial_cursor = initial.cursor().unwrap();
        drop(
            writer
                .commit(
                    &lease,
                    &initial_cursor,
                    vec![WriteOp::Put {
                        key: key.clone(),
                        value: Bytes::from_static(b"persisted"),
                        blobs: vec![BlobAttach::Staged(attachment)],
                    }],
                )
                .unwrap(),
        );
        // A head request queued behind the dropped completion is a worker barrier.
        assert!(engine.head(scope.0).unwrap().await.unwrap().is_some());
        let change = tokio::time::timeout(std::time::Duration::from_secs(3), watch.next())
            .await
            .unwrap();
        assert!(
            matches!(change, Some(Ok(crate::volume::WatchEvent::Changed { keys, .. })) if keys == vec![key.clone()])
        );
        assert!(initial.get(&key).unwrap().await.unwrap().is_none());
        let latest = engine.open_volume_view(access()).unwrap();
        assert_eq!(
            latest.get(&key).unwrap().await.unwrap().unwrap().as_slice(),
            b"persisted"
        );
        let refs = latest.row_blobs(&key).unwrap().await.unwrap();
        assert_eq!(refs, vec![staged_ref.clone()]);
        let page = latest
            .scan_prefix(b"sto", crate::volume::ScanOrder::Asc, None, 1)
            .unwrap()
            .await
            .unwrap();
        assert_eq!(
            page.entries,
            [(key.clone(), Bytes::from_static(b"persisted"))]
        );
        assert!(page.cold_gap.is_none());
        assert_eq!(
            latest.get_blob(&refs[0]).unwrap().await.unwrap().as_slice(),
            b"attachment from C ABI"
        );
        let stale = writer
            .commit(&lease, &initial_cursor, Vec::new())
            .unwrap()
            .await
            .unwrap_err();
        assert!(matches!(
            stale,
            Error::Store(StoreError::HeadConflict {
                current_seq: Some(_),
                ..
            })
        ));
        let expected = latest.cursor().unwrap();
        let failure = writer
            .commit(
                &lease,
                &expected,
                vec![WriteOp::ExpectAbsent { key: key.clone() }],
            )
            .unwrap()
            .await
            .unwrap_err();
        assert!(
            matches!(failure, Error::Store(StoreError::PreconditionFailed { key: observed, kind: PreconditionKind::AlreadyExists }) if observed == key)
        );
        let mut stale_guard = lease.clone();
        stale_guard.expires_hlc.logical = 17;
        let fenced = writer
            .lease(Some(&stale_guard), 30_000)
            .unwrap()
            .await
            .unwrap_err();
        assert!(
            matches!(fenced, Error::Store(StoreError::EpochFenced(FenceState::Held { expires_hlc, .. })) if expires_hlc == lease.expires_hlc)
        );
        writer
            .commit(
                &lease,
                &expected,
                vec![WriteOp::Put {
                    key: key.clone(),
                    value: Bytes::from_static(b"updated"),
                    blobs: vec![BlobAttach::Existing(staged_ref.clone())],
                }],
            )
            .unwrap()
            .await
            .unwrap();
        let payload = InboxEntry {
            id: [42; 16],
            sender: HostId(peer_device.to_ed25519_bytes()),
            hlc_ms: 1,
            base_cursor: Some(expected),
            expires_ms: None,
            payload: Bytes::from_static(b"detached through ABI"),
            blobs: vec![],
        };
        let peer = engine
            .open_volume_writer(
                VolumeReadAccess {
                    device: peer_device.to_ed25519_bytes(),
                    recipient_seed: &peer_recipient_seed,
                    envelopes: &peer_envelopes,
                    ..access()
                },
                &peer_seed,
                &[],
            )
            .unwrap();
        peer.enqueue_inbox(payload.clone(), Vec::new())
            .unwrap()
            .await
            .unwrap();
        drop(peer);
        let batches = writer.peek_inbox_heads(&lease, 1).unwrap().await.unwrap();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].entries, [payload]);
        let pending = engine.open_volume_view(access()).unwrap();
        assert_eq!(
            pending.read_inbox_pending(1).unwrap().await.unwrap(),
            batches
        );
        let desktop_key = XWingSecretKey::from_seed(&[34; 32]).unwrap();
        let desktop_envelope = KeyEnvelope::seal(
            scope,
            0,
            &ScopeKey([27; 32]),
            &desktop_key.public_key(),
            &authority,
            &mut rand::rngs::OsRng,
        )
        .unwrap()
        .encode();
        let desktop_secret = desktop_key.as_seed().try_into().unwrap();
        let desktop = Rc::new(native.open_read_only(dir.path()).unwrap());
        let desktop_view = desktop
            .open_volume_view(VolumeReadAccess {
                device: VolumeReadAccess::DELEGATED_READER,
                recipient_seed: &desktop_secret,
                envelopes: &[desktop_envelope.to_vec()],
                ..access()
            })
            .unwrap();
        assert_eq!(
            desktop_view.read_inbox_pending(1).unwrap().await.unwrap(),
            batches
        );
        drop(desktop_view);
        drop(desktop);
        let ack = &batches[0];
        let ack_cursor = writer
            .commit(
                &lease,
                &pending.cursor().unwrap(),
                vec![WriteOp::AckInboxHead {
                    writer: ack.writer,
                    head_hash: ack.head_hash,
                    batch_digest: ack.batch_digest,
                }],
            )
            .unwrap()
            .await
            .unwrap();
        drop(pending);
        let head = engine.open_volume_view(access()).unwrap();
        assert!(
            head.read_inbox_pending(1)
                .unwrap()
                .await
                .unwrap()
                .is_empty()
        );
        drop(head);

        engine
            .bind_sync_transport(FixtureTransport::default())
            .unwrap();
        let mut store = NativeVolumeStore::new(engine.clone()).unwrap();
        let spec = VolumeSpec {
            id: VolumeId(scope.0),
            privacy: VolumePrivacy::Strict,
            merge_rule: MergeRule::Fenced,
            archive_policies: vec![ArchivePolicy {
                prefix: Bytes::from_static(b"log/"),
                stream_prefix_len: 2,
                hot_tail_keys: 1,
                segment_keys: 2,
                segment_max_bytes: 1024,
            }],
        };
        store
            .enroll(spec.clone(), access(), Some(&signer_seed))
            .unwrap();
        assert!(matches!(
            store.session_volume(spec.id),
            Err(StoreError::Unauthorized)
        ));
        store.configure_admin(spec.id, Some(&[7; 32])).unwrap();
        store.open_volume(spec.clone()).await.unwrap();
        store
            .configure_sync(SyncConfig {
                peers: vec![HostId(device.to_ed25519_bytes())],
            })
            .await
            .unwrap();
        assert_eq!(
            store.sync_status().await.unwrap().connected,
            [HostId(device.to_ed25519_bytes())]
        );
        assert_eq!(store.metrics_snapshot().await.unwrap().rows, 1);
        let backup = dir.path().join("recovery.siphon");
        let exported = store
            .export_backup(
                backup.clone(),
                BackupOptions {
                    cold_segments: ColdSegmentPolicy::RequireComplete,
                },
            )
            .await
            .unwrap();
        assert_eq!(exported.heads, std::slice::from_ref(&ack_cursor));
        let imported = store
            .restore_backup(
                backup,
                RestoreOptions {
                    trusted_heads: vec![ack_cursor.clone()],
                },
            )
            .await
            .unwrap();
        assert_eq!(imported, exported);
        let isolated = Rc::new(engine.open_restored().unwrap());
        assert!(
            isolated
                .open_volume_writer(access(), &signer_seed, &[])
                .is_err()
        );
        let recovered_view = isolated.open_volume_view(access()).unwrap();
        assert_eq!(recovered_view.cursor().unwrap(), ack_cursor);
        store.run_gc(Some(spec.id)).await.unwrap();
        let fresh = store.open_view(spec.id).await.unwrap();
        assert_eq!(fresh.cursor(), &ack_cursor);
        assert_eq!(
            fresh.get(b"stored\0key").await.unwrap().unwrap(),
            b"updated".as_slice()
        );
        drop(fresh);
        let log_key = |seq: u64| Bytes::from([b"log//a/".as_slice(), &seq.to_be_bytes()].concat());
        let cold = log_key(1);
        let before_seal = store
            .commit(
                &lease,
                Some(&ack_cursor),
                vec![
                    WriteOp::Put {
                        key: cold.clone(),
                        value: Bytes::from_static(b"cold record"),
                        blobs: vec![BlobAttach::Existing(staged_ref.clone())],
                    },
                    WriteOp::Put {
                        key: log_key(2),
                        value: Bytes::from_static(b"hot record"),
                        blobs: Vec::new(),
                    },
                    WriteOp::Put {
                        key: log_key(3),
                        value: Bytes::from_static(b"eligible record"),
                        blobs: Vec::new(),
                    },
                    WriteOp::Put {
                        key: log_key(4),
                        value: Bytes::from_static(b"tail"),
                        blobs: Vec::new(),
                    },
                    WriteOp::Delete { key: key.clone() },
                ],
            )
            .await
            .unwrap();
        let (_, mut archive_watch) = store
            .watch_prefixes(
                spec.id,
                Some(before_seal.clone()),
                vec![Bytes::from_static(b"log/")],
            )
            .await
            .unwrap();
        store
            .archive_stream(&lease, b"log/", b"/a")
            .await
            .unwrap()
            .unwrap();
        use futures_util::StreamExt as _;
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), archive_watch.next())
                .await
                .is_err()
        );
        let sealed = store
            .archive_stream(&lease, b"log/", b"/a")
            .await
            .unwrap()
            .unwrap();
        assert!(
            store
                .archive_stream(&lease, b"log/", b"/a")
                .await
                .unwrap()
                .is_none()
        );
        assert!(matches!(
            store.advance(spec.id, &before_seal).await.unwrap(),
            AdvanceOutcome::ResyncRequired { .. }
        ));
        let view = store.open_view(spec.id).await.unwrap();
        assert_eq!(view.cursor(), &sealed);
        assert!(view.get(&key).await.unwrap().is_none());
        let page = view
            .scan_prefix(b"log/", ScanOrder::Asc, None, 2)
            .await
            .unwrap();
        assert_eq!(
            page.entries[0],
            (cold.clone(), Bytes::from_static(b"cold record"))
        );
        assert_eq!(
            view.row_blobs(&cold).await.unwrap(),
            std::slice::from_ref(&staged_ref)
        );
        assert_eq!(
            view.get_blob(&staged_ref).await.unwrap(),
            b"attachment from C ABI".as_slice()
        );
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), archive_watch.next())
                .await
                .is_err()
        );
        store.tombstone_volume(spec.id).await.unwrap();
        let event = tokio::time::timeout(std::time::Duration::from_secs(3), archive_watch.next())
            .await
            .unwrap();
        assert!(
            matches!(event, Some(Ok(crate::volume::WatchEvent::Tombstoned { volume })) if volume == spec.id)
        );
        assert!(matches!(
            view.get(&cold).await,
            Err(StoreError::VolumeTombstoned)
        ));
        drop(view);
        drop(archive_watch);
        drop(store);
        watch.close();
        drop(watch);
        engine.close().unwrap().await.unwrap();
        drop(engine);
        assert_eq!(
            recovered_view
                .get(b"stored\0key")
                .unwrap()
                .await
                .unwrap()
                .unwrap()
                .as_slice(),
            b"updated"
        );
        drop(recovered_view);
        isolated.close().unwrap().await.unwrap();
        assert!(matches!(latest.cursor(), Err(Error::Status(ENGINE_CLOSED))));
        drop(writer);
        drop(initial);
        drop(latest);
        drop(retained);
        // Every allocation, including the staging pin, has released the pack.
        assert!(native.open(dir.path()).is_ok());
    }
}
