use std::{
    ffi::{CString, c_char, c_void},
    os::unix::ffi::OsStrExt,
    path::Path,
    ptr::{self, NonNull},
};

use super::NativeLibrary;

use crate::volume::{
    BackupManifest, BackupOptions, ColdSegmentPolicy, GcReport, RestoreOptions, StorageMetrics,
    VolumeId,
};

use super::{
    Callback, Engine, Error, LocalFuture, NativeVolumeWriter, OK, VolumeCursorWire, complete,
    scan::decode_blob,
    writer::{decode_cursor, take},
};

const CAP_VOLUME_LOCAL_ADMIN: u64 = 512;
const CURSOR_LEN: usize = 68;

type Gc = unsafe extern "C" fn(
    *const c_void,
    *const c_void,
    *const [u8; 16],
    u64,
    Option<Callback>,
    *mut c_void,
) -> u32;
type Metrics =
    unsafe extern "C" fn(*const c_void, *const c_void, u64, Option<Callback>, *mut c_void) -> u32;
type Export = unsafe extern "C" fn(
    *const c_void,
    *const c_void,
    *const c_char,
    *const [u8; 32],
    u32,
    u64,
    Option<Callback>,
    *mut c_void,
) -> u32;
type Restore = unsafe extern "C" fn(
    *const c_void,
    *const c_void,
    *const c_char,
    *const [u8; 32],
    *const VolumeCursorWire,
    usize,
    u64,
    Option<Callback>,
    *mut c_void,
) -> u32;
type OpenRestored = unsafe extern "C" fn(*const c_void, *mut *mut c_void) -> u32;

#[derive(Clone, Copy)]
pub(super) struct AdminApi {
    gc: Gc,
    metrics: Metrics,
    export: Export,
    restore: Restore,
    open_restored: OpenRestored,
}

impl AdminApi {
    pub(super) unsafe fn load(
        library: &NativeLibrary,
        capabilities: u64,
    ) -> Result<Option<Self>, Error> {
        if capabilities & CAP_VOLUME_LOCAL_ADMIN == 0 {
            return Ok(None);
        }
        // SAFETY: The caller verified the pinned v1 binary and negotiated this capability.
        unsafe {
            Ok(Some(Self {
                gc: native_symbol!(library, siphon_volume_gc)?,
                metrics: native_symbol!(library, siphon_volume_metrics)?,
                export: native_symbol!(library, siphon_volume_export_backup)?,
                restore: native_symbol!(library, siphon_volume_restore_backup)?,
                open_restored: native_symbol!(library, siphon_engine_open_restored)?,
            }))
        }
    }
}

impl Engine {
    /// Open an independent read-only engine for the last verified backup restore.
    pub fn open_restored(&self) -> Result<Self, Error> {
        let api = self.abi.admin.ok_or(Error::MissingCapabilities)?;
        let mut handle = ptr::null_mut();
        // SAFETY: The engine and writable output are valid through this call.
        let status = unsafe { (api.open_restored)(self.handle.as_ptr(), &mut handle) };
        if status != OK {
            return Err(super::writer::decode_error(status, None));
        }
        let handle = NonNull::new(handle).ok_or(Error::Disconnected)?;
        Ok(Self::from_open_handle(handle, self.abi.clone()))
    }
}

impl NativeVolumeWriter {
    pub fn run_gc(
        &self,
        volume: Option<VolumeId>,
    ) -> Result<LocalFuture<Result<GcReport, Error>>, Error> {
        let response = self.request(|engine, auth, id| {
            let api = engine.abi.admin.ok_or(Error::MissingCapabilities)?;
            let volume = volume
                .as_ref()
                .map_or(ptr::null(), |volume| ptr::from_ref(&volume.0));
            // SAFETY: Native borrows the optional volume ID only during submission.
            Ok(unsafe {
                (api.gc)(
                    engine.handle.as_ptr(),
                    auth,
                    volume,
                    id,
                    Some(complete),
                    engine.callbacks.context(),
                )
            })
        })?;
        Ok(Box::pin(async move {
            let bytes = response.await?.ok_or(Error::Disconnected)?;
            let mut wire = bytes.as_slice();
            let blobs_removed = get_u64(&mut wire)?;
            let bytes_removed = get_u64(&mut wire)?;
            if !wire.is_empty() {
                return Err(Error::Disconnected);
            }
            Ok(GcReport {
                blobs_removed,
                bytes_removed,
            })
        }))
    }

    pub fn metrics_snapshot(&self) -> Result<LocalFuture<Result<StorageMetrics, Error>>, Error> {
        let response = self.request(|engine, auth, id| {
            let api = engine.abi.admin.ok_or(Error::MissingCapabilities)?;
            // SAFETY: Handles and callback state are registered for native submission.
            Ok(unsafe {
                (api.metrics)(
                    engine.handle.as_ptr(),
                    auth,
                    id,
                    Some(complete),
                    engine.callbacks.context(),
                )
            })
        })?;
        Ok(Box::pin(async move {
            let bytes = response.await?.ok_or(Error::Disconnected)?;
            let mut wire = bytes.as_slice();
            let metrics = StorageMetrics {
                volumes: get_u64(&mut wire)?,
                rows: get_u64(&mut wire)?,
                blobs: get_u64(&mut wire)?,
                pinned_blobs: get_u64(&mut wire)?,
                archive_segments: get_u64(&mut wire)?,
            };
            if !wire.is_empty() {
                return Err(Error::Disconnected);
            }
            Ok(metrics)
        }))
    }

    pub fn export_backup(
        &self,
        path: &Path,
        key: &[u8; 32],
        options: BackupOptions,
    ) -> Result<LocalFuture<Result<BackupManifest, Error>>, Error> {
        let path = CString::new(path.as_os_str().as_bytes()).map_err(|_| Error::Path)?;
        let incomplete = u32::from(options.cold_segments == ColdSegmentPolicy::AllowIncomplete);
        let response = self.request(|engine, auth, id| {
            let api = engine.abi.admin.ok_or(Error::MissingCapabilities)?;
            // SAFETY: Native copies the path and recovery key before returning.
            Ok(unsafe {
                (api.export)(
                    engine.handle.as_ptr(),
                    auth,
                    path.as_ptr(),
                    key,
                    incomplete,
                    id,
                    Some(complete),
                    engine.callbacks.context(),
                )
            })
        })?;
        Ok(Box::pin(async move {
            decode_manifest(response.await?.ok_or(Error::Disconnected)?.as_slice())
                .ok_or(Error::Disconnected)
        }))
    }

    pub fn restore_backup(
        &self,
        path: &Path,
        key: &[u8; 32],
        options: RestoreOptions,
    ) -> Result<LocalFuture<Result<BackupManifest, Error>>, Error> {
        let path = CString::new(path.as_os_str().as_bytes()).map_err(|_| Error::Path)?;
        let trusted: Vec<_> = options
            .trusted_heads
            .iter()
            .map(VolumeCursorWire::from)
            .collect();
        let response = self.request(|engine, auth, id| {
            let api = engine.abi.admin.ok_or(Error::MissingCapabilities)?;
            // SAFETY: Native copies the path, recovery key and cursor table before returning.
            Ok(unsafe {
                (api.restore)(
                    engine.handle.as_ptr(),
                    auth,
                    path.as_ptr(),
                    key,
                    trusted.as_ptr(),
                    trusted.len(),
                    id,
                    Some(complete),
                    engine.callbacks.context(),
                )
            })
        })?;
        Ok(Box::pin(async move {
            decode_manifest(response.await?.ok_or(Error::Disconnected)?.as_slice())
                .ok_or(Error::Disconnected)
        }))
    }
}

fn decode_manifest(mut wire: &[u8]) -> Option<BackupManifest> {
    let count = u32::from_le_bytes(take(&mut wire)?) as usize;
    if count > wire.len() / (CURSOR_LEN + 4) {
        return None;
    }
    let mut heads = Vec::with_capacity(count);
    let mut gaps = Vec::new();
    for _ in 0..count {
        let (cursor, rest) = wire.split_at_checked(CURSOR_LEN)?;
        heads.push(decode_cursor(cursor)?);
        wire = rest;
        let gap_count = u32::from_le_bytes(take(&mut wire)?) as usize;
        if gap_count > wire.len() / 76 {
            return None;
        }
        for _ in 0..gap_count {
            gaps.push(decode_blob(&mut wire)?);
        }
    }
    wire.is_empty().then_some(BackupManifest {
        heads,
        incomplete_cold_segments: gaps,
    })
}

fn get_u64(wire: &mut &[u8]) -> Result<u64, Error> {
    take(wire)
        .map(u64::from_le_bytes)
        .ok_or(Error::Disconnected)
}
