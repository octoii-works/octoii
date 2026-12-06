use std::{ffi::c_void, ptr, rc::Rc, sync::Arc};

use super::NativeLibrary;
use bytes::Bytes;

use crate::volume::{ArchivePolicy, BlobRef, ScanOrder, ScanPage};

use super::{
    Abi, Callback, CallbackRegistry, Completion, ENGINE_CLOSED, Engine, Error, Free, LocalFuture,
    NativeVolumeView, OK, VolumeReadAccess, VolumeReadAccessWire, complete, receive,
    writer::{PolicyWire, decode_error, take},
};

const CAP_VOLUME_SCAN: u64 = 64;
const CAP_VOLUME_ASYNC_OPEN: u64 = 4096;

#[repr(C)]
struct ScanWire {
    start: *const u8,
    start_len: usize,
    end: *const u8,
    end_len: usize,
    after: *const u8,
    after_len: usize,
    limit: u32,
    descending: u32,
}

type OpenArchived = unsafe extern "C" fn(
    *const c_void,
    *const VolumeReadAccessWire,
    *const PolicyWire,
    usize,
    *mut *mut c_void,
) -> u32;
type OpenAsync = unsafe extern "C" fn(
    *const c_void,
    *const VolumeReadAccessWire,
    *const PolicyWire,
    usize,
    u64,
    Option<Callback>,
    *mut c_void,
) -> u32;
type Scan = unsafe extern "C" fn(
    *const c_void,
    *const c_void,
    *const ScanWire,
    u64,
    Option<Callback>,
    *mut c_void,
) -> u32;

#[derive(Clone, Copy)]
pub(super) struct ScanApi {
    open: OpenArchived,
    prefix: Scan,
    range: Scan,
    pub(super) open_async: Option<OpenAsync>,
}

impl ScanApi {
    pub(super) unsafe fn load(
        library: &NativeLibrary,
        capabilities: u64,
    ) -> Result<Option<Self>, Error> {
        if capabilities & CAP_VOLUME_SCAN == 0 {
            return Ok(None);
        }
        // SAFETY: The caller verified the pinned v1 binary and queried its scan capability.
        unsafe {
            Ok(Some(Self {
                open: native_symbol!(library, siphon_read_view_open_archived)?,
                prefix: native_symbol!(library, siphon_read_view_scan_prefix)?,
                range: native_symbol!(library, siphon_read_view_scan_range)?,
                open_async: if capabilities & CAP_VOLUME_ASYNC_OPEN != 0 {
                    Some(native_symbol!(library, siphon_read_view_open_async)?)
                } else {
                    None
                },
            }))
        }
    }
}

impl Engine {
    pub fn open_volume_view_async(
        self: &Rc<Self>,
        access: VolumeReadAccess<'_>,
        archive: &[ArchivePolicy],
    ) -> Result<LocalFuture<Result<NativeVolumeView, Error>>, Error> {
        let api = self.abi.volume_read.ok_or(Error::MissingCapabilities)?;
        let open = self
            .abi
            .volume_scan
            .and_then(|scan| scan.open_async)
            .ok_or(Error::MissingCapabilities)?;
        let encoded = super::EncodedAccess::new(&access)?;
        let policies: Vec<_> = archive.iter().map(PolicyWire::from).collect();
        let id = self.next_id()?;
        let receiver = self.callbacks.register(id)?;
        // SAFETY: The engine and all access buffers remain live through submission.
        let status = unsafe {
            open(
                self.handle.as_ptr(),
                &encoded.wire,
                policies.as_ptr(),
                policies.len(),
                id,
                Some(view_complete),
                self.callbacks.context(),
            )
        };
        self.callbacks.finish_submission(id, status)?;
        let engine = self.clone();
        let volume = access.volume;
        Ok(Box::pin(async move {
            let Completion::View(status, view) = receiver.await.map_err(|_| Error::Disconnected)?
            else {
                return Err(Error::Disconnected);
            };
            if status != OK {
                return Err(decode_error(status, None));
            }
            engine.finish_volume_view(api, view.ok_or(Error::Disconnected)?.transfer(), volume)
        }))
    }

    pub fn open_volume_view_with_archive(
        self: &Rc<Self>,
        access: VolumeReadAccess<'_>,
        archive: &[ArchivePolicy],
    ) -> Result<NativeVolumeView, Error> {
        let api = self.abi.volume_read.ok_or(Error::MissingCapabilities)?;
        let scan = self.abi.volume_scan.ok_or(Error::MissingCapabilities)?;
        let volume = access.volume;
        let encoded = super::EncodedAccess::new(&access)?;
        let policies: Vec<_> = archive.iter().map(PolicyWire::from).collect();
        let mut handle = ptr::null_mut();
        // SAFETY: All credentials and policy buffers remain live during open.
        let status = unsafe {
            (scan.open)(
                self.handle.as_ptr(),
                &encoded.wire,
                policies.as_ptr(),
                policies.len(),
                &mut handle,
            )
        };
        if status != OK {
            return Err(decode_error(status, None));
        }
        self.finish_volume_view(api, handle, volume)
    }
}

pub(super) struct OwnedView {
    address: Option<usize>,
    free: Free,
    _abi: Arc<Abi>,
}

impl OwnedView {
    fn transfer(mut self) -> *mut c_void {
        ptr::with_exposed_provenance_mut(self.address.take().expect("view is owned"))
    }
}

impl Drop for OwnedView {
    fn drop(&mut self) {
        if let Some(address) = self.address.take() {
            // SAFETY: This allocation was transferred by the native callback.
            unsafe { (self.free)(ptr::with_exposed_provenance_mut(address)) };
        }
    }
}

unsafe extern "C" fn view_complete(context: *mut c_void, id: u64, status: u32, view: *mut c_void) {
    // SAFETY: The registry outlives every accepted callback.
    let registry = unsafe { &*context.cast::<CallbackRegistry>() };
    let view = (!view.is_null()).then(|| OwnedView {
        address: Some(view.expose_provenance()),
        free: registry
            .abi
            .volume_read
            .expect("async open uses volume reads")
            .free,
        _abi: registry.abi.clone(),
    });
    registry.finish(id, Completion::View(status, view));
}

impl NativeVolumeView {
    pub fn scan_prefix(
        &self,
        prefix: &[u8],
        order: ScanOrder,
        after: Option<&[u8]>,
        limit: usize,
    ) -> Result<LocalFuture<Result<ScanPage, Error>>, Error> {
        self.scan(prefix, None, order, after, limit)
    }

    pub fn scan_range(
        &self,
        start: &[u8],
        end: &[u8],
        order: ScanOrder,
        after: Option<&[u8]>,
        limit: usize,
    ) -> Result<LocalFuture<Result<ScanPage, Error>>, Error> {
        self.scan(start, Some(end), order, after, limit)
    }

    fn scan(
        &self,
        start: &[u8],
        end: Option<&[u8]>,
        order: ScanOrder,
        after: Option<&[u8]>,
        limit: usize,
    ) -> Result<LocalFuture<Result<ScanPage, Error>>, Error> {
        let engine = self.origin.upgrade().ok_or(Error::Status(ENGINE_CLOSED))?;
        let api = engine.abi.volume_scan.ok_or(Error::MissingCapabilities)?;
        let function = if end.is_some() { api.range } else { api.prefix };
        let wire = ScanWire {
            start: start.as_ptr(),
            start_len: start.len(),
            end: end.map_or(ptr::null(), <[u8]>::as_ptr),
            end_len: end.map_or(0, <[u8]>::len),
            after: after.map_or(ptr::null(), <[u8]>::as_ptr),
            after_len: after.map_or(0, <[u8]>::len),
            limit: u32::try_from(limit).map_err(|_| Error::Status(1))?,
            descending: u32::from(order == ScanOrder::Desc),
        };
        let id = engine.next_id()?;
        let receiver = engine.callbacks.register(id)?;
        // SAFETY: All range strings are borrowed only for native submission.
        let status = unsafe {
            function(
                engine.handle.as_ptr(),
                self.handle.as_ptr(),
                &wire,
                id,
                Some(complete),
                engine.callbacks.context(),
            )
        };
        engine.callbacks.finish_submission(id, status)?;
        Ok(Box::pin(async move {
            let bytes = receive(receiver).await?.ok_or(Error::Disconnected)?;
            decode_page(bytes.as_slice(), limit).ok_or(Error::Disconnected)
        }))
    }
}

fn decode_page(mut wire: &[u8], limit: usize) -> Option<ScanPage> {
    let count = u32::from_le_bytes(take(&mut wire)?) as usize;
    if count > limit {
        return None;
    }
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        entries.push((piece(&mut wire)?, piece(&mut wire)?));
    }
    let next_cursor = match take(&mut wire)? {
        [0] => None,
        [1] => Some(piece(&mut wire)?),
        _ => return None,
    };
    let cold_gap = match take(&mut wire)? {
        [0] => None,
        [1] => Some(decode_blob(&mut wire)?),
        _ => return None,
    };
    wire.is_empty().then_some(ScanPage {
        entries,
        next_cursor,
        cold_gap,
    })
}

fn piece(wire: &mut &[u8]) -> Option<Bytes> {
    let len = u32::from_le_bytes(take(wire)?) as usize;
    let (bytes, rest) = wire.split_at_checked(len)?;
    *wire = rest;
    Some(Bytes::copy_from_slice(bytes))
}

pub(super) fn decode_blob(wire: &mut &[u8]) -> Option<BlobRef> {
    Some(BlobRef::new(
        take(wire)?,
        take(wire)?,
        u32::from_le_bytes(take(wire)?),
        u64::from_le_bytes(take(wire)?),
    ))
}
