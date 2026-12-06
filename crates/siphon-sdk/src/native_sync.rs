use std::{
    ffi::c_void,
    panic::{AssertUnwindSafe, catch_unwind},
    slice,
};

use super::NativeLibrary;

use crate::{
    StoreError,
    volume::{HostId, SyncConfig, SyncStatus},
};

use super::{
    Callback, Engine, Error, LocalFuture, NativeVolumeWriter, OK, complete,
    writer::{decode_error, take},
};

const CAP_VOLUME_SYNC: u64 = 1024;
const MAX_PEERS: usize = 4096;

type Configure = unsafe extern "C" fn(*mut c_void, *const [u8; 32], usize) -> u32;
type Status = unsafe extern "C" fn(*mut c_void, *mut [u8; 32], usize, *mut usize) -> u32;
type Release = unsafe extern "C" fn(*mut c_void);

#[repr(C)]
struct ControllerWire {
    context: *mut c_void,
    configure: Option<Configure>,
    status: Option<Status>,
    release: Option<Release>,
}

type Bind = unsafe extern "C" fn(*const c_void, *const ControllerWire) -> u32;
type ConfigureSync = unsafe extern "C" fn(
    *const c_void,
    *const c_void,
    *const [u8; 32],
    usize,
    u64,
    Option<Callback>,
    *mut c_void,
) -> u32;
type SyncState =
    unsafe extern "C" fn(*const c_void, *const c_void, u64, Option<Callback>, *mut c_void) -> u32;

#[derive(Clone, Copy)]
pub(super) struct SyncApi {
    bind: Bind,
    configure: ConfigureSync,
    status: SyncState,
}

impl SyncApi {
    pub(super) unsafe fn load(
        library: &NativeLibrary,
        capabilities: u64,
    ) -> Result<Option<Self>, Error> {
        if capabilities & CAP_VOLUME_SYNC == 0 {
            return Ok(None);
        }
        // SAFETY: The caller verified the pinned v1 library and sync capability.
        unsafe {
            Ok(Some(Self {
                bind: native_symbol!(library, siphon_engine_bind_sync)?,
                configure: native_symbol!(library, siphon_volume_configure_sync)?,
                status: native_symbol!(library, siphon_volume_sync_status)?,
            }))
        }
    }
}

/// Host-owned authenticated transport. It enforces independent scope-level
/// admission, reports actual connections, and must not wait on this engine.
pub trait SyncTransport: Send + Sync + 'static {
    fn configure(&self, config: SyncConfig) -> Result<(), StoreError>;
    fn status(&self) -> Result<SyncStatus, StoreError>;
}

struct Transport(Box<dyn SyncTransport>);

impl Engine {
    /// Bind the transport once. Native releases the binding before quiescence.
    pub fn bind_sync_transport(&self, transport: impl SyncTransport) -> Result<(), Error> {
        let api = self.abi.sync.ok_or(Error::MissingCapabilities)?;
        let context = Box::into_raw(Box::new(Transport(Box::new(transport))));
        let wire = ControllerWire {
            context: context.cast(),
            configure: Some(configure),
            status: Some(status),
            release: Some(release),
        };
        // SAFETY: Native borrows the descriptor and adopts context on success only.
        let status = unsafe { (api.bind)(self.handle.as_ptr(), &wire) };
        if status == OK {
            return Ok(());
        }
        // SAFETY: A rejected binding does not consume the context.
        drop(unsafe { Box::from_raw(context) });
        Err(decode_error(status, None))
    }
}

impl NativeVolumeWriter {
    pub fn configure_sync(
        &self,
        config: SyncConfig,
    ) -> Result<LocalFuture<Result<(), Error>>, Error> {
        let peers: Vec<_> = config.peers.into_iter().map(|peer| peer.0).collect();
        let response = self.request(|engine, auth, id| {
            let api = engine.abi.sync.ok_or(Error::MissingCapabilities)?;
            // SAFETY: The peer array is borrowed only until submission returns.
            Ok(unsafe {
                (api.configure)(
                    engine.handle.as_ptr(),
                    auth,
                    peers.as_ptr(),
                    peers.len(),
                    id,
                    Some(complete),
                    engine.callbacks.context(),
                )
            })
        })?;
        Ok(Box::pin(async move { response.await.map(drop) }))
    }

    pub fn sync_status(&self) -> Result<LocalFuture<Result<SyncStatus, Error>>, Error> {
        let response = self.request(|engine, auth, id| {
            let api = engine.abi.sync.ok_or(Error::MissingCapabilities)?;
            // SAFETY: The engine handle and callback registration outlive submission.
            Ok(unsafe {
                (api.status)(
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
            let count = u32::from_le_bytes(take(&mut wire).ok_or(Error::Disconnected)?) as usize;
            if count > MAX_PEERS || wire.len() != count * 32 {
                return Err(Error::Disconnected);
            }
            let mut connected = Vec::with_capacity(count);
            for _ in 0..count {
                connected.push(HostId(take(&mut wire).ok_or(Error::Disconnected)?));
            }
            Ok(SyncStatus { connected })
        }))
    }
}

unsafe extern "C" fn configure(context: *mut c_void, peers: *const [u8; 32], count: usize) -> u32 {
    // SAFETY: Native retains the context and lends the peer buffer until return.
    let transport = unsafe { &*context.cast::<Transport>() };
    let peers = unsafe { slice::from_raw_parts(peers, count) };
    into_status(catch_unwind(AssertUnwindSafe(|| {
        transport.0.configure(SyncConfig {
            peers: peers.iter().copied().map(HostId).collect(),
        })
    })))
}

unsafe extern "C" fn status(
    context: *mut c_void,
    out: *mut [u8; 32],
    capacity: usize,
    count: *mut usize,
) -> u32 {
    // SAFETY: Native retains the context and lends writable output buffers until return.
    let transport = unsafe { &*context.cast::<Transport>() };
    into_status(catch_unwind(AssertUnwindSafe(|| {
        let state = transport.0.status()?;
        if state.connected.len() > capacity {
            return Err(StoreError::InvalidOperation {
                reason: "connected peer table exceeds capacity".into(),
            });
        }
        for (index, peer) in state.connected.iter().enumerate() {
            // SAFETY: Native lends capacity entries and we checked the output size.
            unsafe { out.add(index).write(peer.0) };
        }
        // SAFETY: Native provided a writable length.
        unsafe { count.write(state.connected.len()) };
        Ok(())
    })))
}

unsafe extern "C" fn release(context: *mut c_void) {
    // SAFETY: Native releases the adopted context exactly once after its final call.
    let _ = catch_unwind(AssertUnwindSafe(|| {
        drop(unsafe { Box::from_raw(context.cast::<Transport>()) })
    }));
}

fn into_status(result: std::thread::Result<Result<(), StoreError>>) -> u32 {
    match result {
        Ok(Ok(())) => OK,
        Ok(Err(StoreError::Unauthorized)) => 7,
        Ok(Err(StoreError::Unsupported { .. })) => 17,
        _ => 3,
    }
}
