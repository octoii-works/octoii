use std::{ffi::c_void, rc::Rc};

use super::NativeLibrary;

use crate::volume::{AdvanceOutcome, ArchivePolicy, Cursor, HlcTimestamp, LeaseGuard, StagedBlob};

use super::{
    Callback, CallbackRegistry, Completion, ENGINE_CLOSED, Engine, Error, LocalFuture,
    NativeVolumeView, NativeVolumeWriter, OK, VolumeCursorWire, VolumeReadAccess, complete,
    volume_watch::SliceWire,
    writer::{LeaseWire, NativePin, decode_cursor, decode_error, take},
};

const CAP_VOLUME_OPERATIONS: u64 = 2048;
const CAP_VOLUME_ARCHIVE: u64 = 8192;

type Stage = unsafe extern "C" fn(
    *const c_void,
    *const c_void,
    *const u8,
    usize,
    u64,
    Option<Callback>,
    *mut c_void,
) -> u32;
type LeaseTime = unsafe extern "C" fn(
    *const c_void,
    *const c_void,
    *const LeaseWire,
    u64,
    Option<Callback>,
    *mut c_void,
) -> u32;
type Advance = unsafe extern "C" fn(*const c_void, *const VolumeCursorWire, *mut u32) -> u32;
type Archive = unsafe extern "C" fn(
    *const c_void,
    *const c_void,
    *const LeaseWire,
    *const SliceWire,
    *const SliceWire,
    u64,
    Option<Callback>,
    *mut c_void,
) -> u32;

#[derive(Clone, Copy)]
pub(super) struct OperationsApi {
    stage: Stage,
    lease_time: LeaseTime,
    advance: Advance,
    pub(super) archive: Option<Archive>,
}

impl OperationsApi {
    pub(super) unsafe fn load(
        library: &NativeLibrary,
        capabilities: u64,
    ) -> Result<Option<Self>, Error> {
        if capabilities & CAP_VOLUME_OPERATIONS == 0 {
            return Ok(None);
        }
        // SAFETY: The caller verified the pinned v1 library and operations capability.
        unsafe {
            Ok(Some(Self {
                stage: native_symbol!(library, siphon_volume_stage_blob_async)?,
                lease_time: native_symbol!(library, siphon_volume_lease_time)?,
                advance: native_symbol!(library, siphon_read_view_advance)?,
                archive: if capabilities & CAP_VOLUME_ARCHIVE != 0 {
                    Some(native_symbol!(library, siphon_volume_archive_stream)?)
                } else {
                    None
                },
            }))
        }
    }
}

impl Engine {
    pub fn advance_volume(
        self: &Rc<Self>,
        access: VolumeReadAccess<'_>,
        archive: &[ArchivePolicy],
        from: &Cursor,
    ) -> Result<AdvanceOutcome<NativeVolumeView>, Error> {
        let current = self.open_volume_view_with_archive(access, archive)?;
        self.advance_view(from, current)
    }

    pub(super) fn advance_view(
        &self,
        from: &Cursor,
        current: NativeVolumeView,
    ) -> Result<AdvanceOutcome<NativeVolumeView>, Error> {
        let api = self.abi.operations.ok_or(Error::MissingCapabilities)?;
        let mut outcome = 0;
        // SAFETY: The view, cursor and output stay live during verification.
        let status = unsafe {
            (api.advance)(
                current.handle.as_ptr(),
                &VolumeCursorWire::from(from),
                &mut outcome,
            )
        };
        if status != OK {
            return Err(decode_error(status, None));
        }
        match outcome {
            0 => Ok(AdvanceOutcome::UpToDate),
            1 => Ok(AdvanceOutcome::Advanced(current)),
            2 => Ok(AdvanceOutcome::ResyncRequired { current }),
            _ => Err(Error::Disconnected),
        }
    }
}

impl NativeVolumeWriter {
    /// Seal one eligible segment of a registered stream under the live lease.
    pub fn archive_stream(
        &self,
        lease: &LeaseGuard,
        prefix: &[u8],
        stream: &[u8],
    ) -> Result<LocalFuture<Result<Option<Cursor>, Error>>, Error> {
        let lease = LeaseWire::from(lease);
        let prefix = SliceWire {
            bytes: prefix.as_ptr(),
            len: prefix.len(),
        };
        let stream = SliceWire {
            bytes: stream.as_ptr(),
            len: stream.len(),
        };
        let response = self.request(|engine, writer, id| {
            let archive = engine
                .abi
                .operations
                .and_then(|api| api.archive)
                .ok_or(Error::MissingCapabilities)?;
            // SAFETY: Native copies the lease and slices before returning.
            Ok(unsafe {
                archive(
                    engine.handle.as_ptr(),
                    writer,
                    &lease,
                    &prefix,
                    &stream,
                    id,
                    Some(complete),
                    engine.callbacks.context(),
                )
            })
        })?;
        Ok(Box::pin(async move {
            response
                .await?
                .map(|bytes| decode_cursor(bytes.as_slice()).ok_or(Error::Disconnected))
                .transpose()
        }))
    }

    pub fn lease_time(
        &self,
        lease: &LeaseGuard,
    ) -> Result<LocalFuture<Result<HlcTimestamp, Error>>, Error> {
        let wire = LeaseWire::from(lease);
        let response = self.request(|engine, writer, id| {
            let api = engine.abi.operations.ok_or(Error::MissingCapabilities)?;
            // SAFETY: Native owns the copied lease after submission.
            Ok(unsafe {
                (api.lease_time)(
                    engine.handle.as_ptr(),
                    writer,
                    &wire,
                    id,
                    Some(complete),
                    engine.callbacks.context(),
                )
            })
        })?;
        Ok(Box::pin(async move {
            let bytes = response.await?.ok_or(Error::Disconnected)?;
            let mut wire = bytes.as_slice();
            let timestamp = HlcTimestamp {
                physical_ms: u64::from_le_bytes(take(&mut wire).ok_or(Error::Disconnected)?),
                logical: u32::from_le_bytes(take(&mut wire).ok_or(Error::Disconnected)?),
                node_id: u32::from_le_bytes(take(&mut wire).ok_or(Error::Disconnected)?),
            };
            if !wire.is_empty() {
                return Err(Error::Disconnected);
            }
            Ok(timestamp)
        }))
    }

    pub fn stage_blob_async<'a>(
        &'a self,
        data: &[u8],
    ) -> Result<crate::volume::LocalFuture<'a, Result<StagedBlob, Error>>, Error> {
        let engine = self.origin.upgrade().ok_or(Error::Status(ENGINE_CLOSED))?;
        let api = engine.abi.operations.ok_or(Error::MissingCapabilities)?;
        let id = engine.next_id()?;
        let receiver = engine.callbacks.register(id)?;
        // SAFETY: Data is borrowed only for submission. The native worker
        // owns a copied buffer and a writer reference until completion.
        let status = unsafe {
            (api.stage)(
                engine.handle.as_ptr(),
                self.handle.as_ptr(),
                data.as_ptr(),
                data.len(),
                id,
                Some(stage_complete),
                engine.callbacks.context(),
            )
        };
        engine.callbacks.finish_submission(id, status)?;
        Ok(Box::pin(async move {
            let Completion::Stage(status, blob) =
                receiver.await.map_err(|_| Error::Disconnected)?
            else {
                return Err(Error::Disconnected);
            };
            if status != OK {
                return Err(decode_error(status, None));
            }
            self.staged_reference(blob.ok_or(Error::Disconnected)?)
        }))
    }
}

unsafe extern "C" fn stage_complete(context: *mut c_void, id: u64, status: u32, blob: *mut c_void) {
    // SAFETY: The registry stays live until engine_free has joined this callback.
    let registry = unsafe { &*context.cast::<CallbackRegistry>() };
    let blob = NativePin::take(blob, registry.abi.clone());
    registry.finish(id, Completion::Stage(status, blob));
}
