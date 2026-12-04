use std::{
    ffi::c_void,
    ptr::{self, NonNull},
    rc::{Rc, Weak},
    sync::Arc,
};

use bytes::Bytes;
use libloading::Library;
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
struct PolicyWire {
    prefix: *const u8,
    prefix_len: usize,
    stream_prefix_len: usize,
    hot_tail_keys: u32,
    segment_keys: u32,
    segment_max_bytes: u32,
}

#[repr(C)]
struct LeaseWire {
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
struct OpWire {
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

#[derive(Clone, Copy)]
pub(super) struct WriteApi {
    open: Open,
    free: Free,
    lease: Lease,
    commit: Commit,
    tombstone: Tombstone,
    stage: Stage,
    reference: Reference,
    free_blob: Free,
}

impl WriteApi {
    pub(super) unsafe fn load(library: &Library, capabilities: u64) -> Result<Option<Self>, Error> {
        if capabilities & CAP_FENCED_WRITE == 0 {
            return Ok(None);
        }
        // SAFETY: The caller verified the pinned v1 library and queried its writer capability.
        unsafe {
            Ok(Some(Self {
                open: *library.get(b"siphon_volume_writer_open")?,
                free: *library.get(b"siphon_volume_writer_free")?,
                lease: *library.get(b"siphon_volume_lease")?,
                commit: *library.get(b"siphon_volume_commit")?,
                tombstone: *library.get(b"siphon_volume_tombstone")?,
                stage: *library.get(b"siphon_volume_stage_blob")?,
                reference: *library.get(b"siphon_staged_blob_ref")?,
                free_blob: *library.get(b"siphon_staged_blob_free")?,
            }))
        }
    }
}

pub struct NativeVolumeWriter {
    handle: NonNull<c_void>,
    abi: Arc<Abi>,
    api: WriteApi,
    volume: VolumeId,
    origin: Weak<Engine>,
}

impl Engine {
    pub fn open_volume_writer(
        self: &Rc<Self>,
        access: VolumeReadAccess<'_>,
        signer: &[u8; 32],
        archive: &[ArchivePolicy],
    ) -> Result<NativeVolumeWriter, Error> {
        let api = self.abi.volume_write.ok_or(Error::MissingCapabilities)?;
        let wire = VolumeReadAccessWire::from(&access);
        let policies: Vec<_> = archive
            .iter()
            .map(|policy| PolicyWire {
                prefix: policy.prefix.as_ptr(),
                prefix_len: policy.prefix.len(),
                stream_prefix_len: policy.stream_prefix_len,
                hot_tail_keys: policy.hot_tail_keys,
                segment_keys: policy.segment_keys,
                segment_max_bytes: policy.segment_max_bytes,
            })
            .collect();
        let mut handle = ptr::null_mut();
        // SAFETY: All input buffers live through the synchronous open call.
        let status = unsafe {
            (api.open)(
                self.handle.as_ptr(),
                &wire,
                signer,
                policies.as_ptr(),
                policies.len(),
                &mut handle,
            )
        };
        if status != OK {
            return Err(decode_error(status, None));
        }
        Ok(NativeVolumeWriter {
            handle: NonNull::new(handle).ok_or(Error::Disconnected)?,
            abi: self.abi.clone(),
            api,
            volume: access.volume,
            origin: Rc::downgrade(self),
        })
    }
}

impl NativeVolumeWriter {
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
        engine.callbacks.finish_submission(id, status)?;
        Ok(Box::pin(async move {
            let wire = receive(receiver).await?.ok_or(Error::Disconnected)?;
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
        let engine = self.origin.upgrade().ok_or(Error::Status(ENGINE_CLOSED))?;
        let attachments: Vec<_> = ops
            .iter()
            .map(Attachments::for_op)
            .collect::<Result<_, _>>()?;
        let wire: Vec<_> = ops
            .iter()
            .zip(&attachments)
            .map(|(op, blobs)| encode_op(op, blobs))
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
                &VolumeCursorWire::from(expected),
                wire.as_ptr(),
                wire.len(),
                id,
                Some(complete),
                engine.callbacks.context(),
            )
        };
        engine.callbacks.finish_submission(id, status)?;
        Ok(Box::pin(async move {
            let wire = receive(receiver).await?.ok_or(Error::Disconnected)?;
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
        engine.callbacks.finish_submission(id, status)?;
        Ok(Box::pin(async move { receive(receiver).await.map(drop) }))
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
        let raw = NonNull::new(handle).ok_or(Error::Disconnected)?;
        let pin = NativePin {
            address: raw.as_ptr().expose_provenance(),
            free: self.api.free_blob,
            _abi: self.abi.clone(),
        };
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

struct NativePin {
    address: usize,
    free: Free,
    _abi: Arc<Abi>,
}

impl NativePin {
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
struct Attachments {
    staged: Vec<*const c_void>,
    existing: Vec<BlobWire>,
}

impl Attachments {
    fn for_op(op: &WriteOp) -> Result<Self, Error> {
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

fn encode_op(op: &WriteOp, attachments: &Attachments) -> Result<OpWire, Error> {
    let (tag, key, value, expected_hash) = match op {
        WriteOp::Put { key, value, .. } => (0, key.as_ref(), value.as_ref(), [0; 32]),
        WriteOp::Delete { key } => (1, key.as_ref(), &[][..], [0; 32]),
        WriteOp::ExpectAbsent { key } => (2, key.as_ref(), &[][..], [0; 32]),
        WriteOp::ExpectHash { key, blake3 } => (3, key.as_ref(), &[][..], *blake3),
        WriteOp::AckInboxHead { .. } => {
            return Err(StoreError::InvalidOperation {
                reason: "native writer does not support Inbox acknowledgement".into(),
            }
            .into());
        }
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

fn decode_cursor(mut wire: &[u8]) -> Option<Cursor> {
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
    let wire = payload.unwrap_or_default();
    let error = match status {
        6 => StoreError::VolumeTombstoned,
        7 => StoreError::Unauthorized,
        8 => StoreError::IntegrityViolation(IntegrityKind::ForkDetected),
        9 => StoreError::EpochFenced(match wire {
            [0] => FenceState::Unobserved,
            [1, epoch @ ..] => {
                let Ok(epoch) = epoch.try_into() else {
                    return Error::Disconnected;
                };
                FenceState::NoLease {
                    observed_epoch: Some(u64::from_le_bytes(epoch)),
                }
            }
            [2, lease @ ..] => {
                let Some(lease) = decode_lease(lease) else {
                    return Error::Disconnected;
                };
                FenceState::Held {
                    holder: lease.holder,
                    epoch: lease.epoch,
                    expires_hlc: lease.expires_hlc,
                }
            }
            _ => return Error::Disconnected,
        }),
        10 => {
            let current = payload.and_then(decode_cursor);
            StoreError::HeadConflict {
                current_hash: current.as_ref().map(Cursor::head_hash),
                current_epoch: current.as_ref().map(Cursor::epoch),
                current_seq: current.as_ref().map(Cursor::seq),
            }
        }
        11 => {
            let Some((kind, key)) = wire.split_first() else {
                return Error::Disconnected;
            };
            let kind = match kind {
                0 => PreconditionKind::AlreadyExists,
                1 => PreconditionKind::HashMismatch,
                3 => PreconditionKind::ArchiveSequenceMismatch,
                _ => return Error::Disconnected,
            };
            StoreError::PreconditionFailed {
                kind,
                key: Bytes::copy_from_slice(key),
            }
        }
        12 => StoreError::ArchivedKeyImmutable,
        _ => return Error::Status(status),
    };
    error.into()
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::SigningKey;
    use octoii_e2ee::{
        DeviceId, DeviceRoster, KeyEnvelope, Permission, RosterDevice, ScopeId, ScopeKey,
        ScopeKeyMode,
    };
    use sha2::{Digest, Sha256};
    use x25519_dalek::{PublicKey, StaticSecret};

    use super::*;
    use crate::NativeSiphon;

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
        let device = DeviceId(signer.verifying_key().to_bytes());
        let scope = ScopeId([91; 16]);
        let recipient_secret = [32; 32];
        let recipient = PublicKey::from(&StaticSecret::from(recipient_secret));
        let mut roster = DeviceRoster::new(scope, 0, 0, ScopeKeyMode::Enveloped);
        roster.devices.insert(
            device,
            RosterDevice {
                agreement_key: recipient.to_bytes(),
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
        let trusted_roster = roster.id().unwrap().0;
        let roster = roster.encode().unwrap();
        let access = || VolumeReadAccess {
            volume: VolumeId(scope.0),
            authority: authority.verifying_key().to_bytes(),
            trusted_roster,
            device: device.0,
            recipient_secret: &recipient_secret,
            roster: &roster,
            envelope: &envelope,
            strict: true,
        };
        let writer = engine
            .open_volume_writer(access(), &signer_seed, &[])
            .unwrap();
        let lease = writer.lease(None, 30_000).unwrap().await.unwrap();
        let initial = engine.open_volume_view(access()).unwrap();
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
        assert!(initial.get(&key).unwrap().await.unwrap().is_none());
        let latest = engine.open_volume_view(access()).unwrap();
        assert_eq!(
            latest.get(&key).unwrap().await.unwrap().unwrap().as_slice(),
            b"persisted"
        );
        let refs = latest.row_blobs(&key).unwrap().await.unwrap();
        assert_eq!(refs, vec![staged_ref.clone()]);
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
                    key,
                    value: Bytes::from_static(b"updated"),
                    blobs: vec![BlobAttach::Existing(staged_ref)],
                }],
            )
            .unwrap()
            .await
            .unwrap();
        engine.close().unwrap().await.unwrap();
        drop(engine);
        assert!(matches!(latest.cursor(), Err(Error::Status(ENGINE_CLOSED))));
        drop(writer);
        drop(initial);
        drop(latest);
        drop(retained);
        // Every allocation, including the staging pin, has released the pack.
        assert!(native.open(dir.path()).is_ok());
    }
}
