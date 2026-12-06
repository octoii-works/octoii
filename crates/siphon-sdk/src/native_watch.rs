use std::{ffi::c_void, ptr, rc::Rc};

use super::NativeLibrary;
use bytes::Bytes;

use crate::volume::{ArchivePolicy, Cursor, HostId, VolumeId, WatchEvent};

use super::{
    Callback, Engine, Error, NativeVolumeView, VolumeCursorWire, VolumeReadAccess,
    VolumeReadAccessWire, WatchData, WatchEvent as RawWatchEvent, watch_update,
    writer::{PolicyWire, decode_cursor, take},
};

const CAP_VOLUME_WATCH: u64 = 128;
const CURSOR_BYTES: usize = 68;

#[repr(C)]
pub(super) struct SliceWire {
    pub(super) bytes: *const u8,
    pub(super) len: usize,
}

type OpenWatch = unsafe extern "C" fn(
    *const c_void,
    *const VolumeReadAccessWire,
    *const PolicyWire,
    usize,
    *const SliceWire,
    usize,
    *const VolumeCursorWire,
    u64,
    Option<Callback>,
    *mut c_void,
    *mut *mut c_void,
) -> u32;

#[derive(Clone, Copy)]
pub(super) struct WatchApi(OpenWatch);

impl WatchApi {
    pub(super) unsafe fn load(
        library: &NativeLibrary,
        capabilities: u64,
    ) -> Result<Option<Self>, Error> {
        if capabilities & CAP_VOLUME_WATCH == 0 {
            return Ok(None);
        }
        // SAFETY: The caller verified the pinned binary and negotiated the volume watch capability.
        Ok(Some(Self(unsafe {
            native_symbol!(library, siphon_volume_watch_open)?
        })))
    }
}

pub struct NativeVolumeWatch {
    data: WatchData,
    engine: Rc<Engine>,
}

impl Engine {
    /// Atomically subscribe and open an authorized snapshot of the same volume.
    pub fn watch_volume(
        self: &Rc<Self>,
        access: VolumeReadAccess<'_>,
        archive: &[ArchivePolicy],
        from: Option<&Cursor>,
        prefixes: &[Bytes],
    ) -> Result<(NativeVolumeView, NativeVolumeWatch), Error> {
        let api = self.abi.volume_watch.ok_or(Error::MissingCapabilities)?;
        let read = self.abi.volume_read.ok_or(Error::MissingCapabilities)?;
        let encoded = super::EncodedAccess::new(&access)?;
        let policies: Vec<_> = archive.iter().map(PolicyWire::from).collect();
        let prefixes: Vec<_> = prefixes
            .iter()
            .map(|prefix| SliceWire {
                bytes: prefix.as_ptr(),
                len: prefix.len(),
            })
            .collect();
        let from = from.map(VolumeCursorWire::from);
        let mut handle = ptr::null_mut();
        let data = self.register_watch(|id, context| {
            // SAFETY: The engine and input buffers are live through open. The subscription
            // borrows the callback context until WATCH_CLOSED.
            unsafe {
                (api.0)(
                    self.handle.as_ptr(),
                    &encoded.wire,
                    policies.as_ptr(),
                    policies.len(),
                    prefixes.as_ptr(),
                    prefixes.len(),
                    from.as_ref().map_or(ptr::null(), ptr::from_ref),
                    id,
                    Some(watch_update),
                    context,
                    &mut handle,
                )
            }
        })?;
        let watch = NativeVolumeWatch {
            data,
            engine: self.clone(),
        };
        let view = self.finish_volume_view(read, handle, access.volume)?;
        Ok((view, watch))
    }
}

impl NativeVolumeWatch {
    pub async fn next(&mut self) -> Option<Result<WatchEvent, Error>> {
        let result = self.data.next(&self.engine).await?;
        Some(match result {
            Ok(RawWatchEvent::Head(bytes)) => {
                decode_event(bytes.as_slice()).ok_or(Error::Disconnected)
            }
            Ok(RawWatchEvent::ResyncRequired) => Err(Error::WatchLagged),
            Err(error) => Err(error),
        })
    }

    pub fn close(&mut self) {
        self.data.close(&self.engine);
    }
}

impl Drop for NativeVolumeWatch {
    fn drop(&mut self) {
        self.close();
    }
}

fn decode_event(wire: &[u8]) -> Option<WatchEvent> {
    let (tag, mut wire) = wire.split_first()?;
    match tag {
        0 => {
            let (cursor, rest) = wire.split_at_checked(CURSOR_BYTES)?;
            let cursor = decode_cursor(cursor)?;
            wire = rest;
            let count = u32::from_le_bytes(take(&mut wire)?) as usize;
            if count > wire.len() / 4 {
                return None;
            }
            let mut keys = Vec::with_capacity(count);
            for _ in 0..count {
                let len = u32::from_le_bytes(take(&mut wire)?) as usize;
                let (key, rest) = wire.split_at_checked(len)?;
                keys.push(Bytes::copy_from_slice(key));
                wire = rest;
            }
            wire.is_empty()
                .then_some(WatchEvent::Changed { cursor, keys })
        }
        1 => Some(WatchEvent::ResyncRequired {
            current: decode_cursor(wire)?,
        }),
        2 => {
            let event = WatchEvent::InboxChanged {
                volume: VolumeId(take(&mut wire)?),
                writer: HostId(take(&mut wire)?),
            };
            wire.is_empty().then_some(event)
        }
        3 => Some(WatchEvent::Tombstoned {
            volume: VolumeId(wire.try_into().ok()?),
        }),
        _ => None,
    }
}
