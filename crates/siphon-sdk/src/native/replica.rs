use std::{
    ffi::c_void,
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    slice,
};

use super::NativeLibrary;

use super::{
    Callback, Engine, Error, LocalFuture, OK, VolumeReadAccess, VolumeReadAccessWire, complete,
    receive, writer::decode_error,
};

const CAP_VOLUME_REPLICA_PULL: u64 = 16_384;
type Respond = unsafe extern "C" fn(*mut c_void, *const u8, usize) -> u32;
type Exchange = unsafe extern "C" fn(*mut c_void, *const u8, usize, Respond, *mut c_void) -> u32;

#[repr(C)]
pub(super) struct TransportWire {
    context: *mut c_void,
    exchange: Option<Exchange>,
    release: Option<unsafe extern "C" fn(*mut c_void)>,
}

impl TransportWire {
    /// Native adopts the context only on success.
    pub(super) fn submit<T: AuthenticatedHubTransport>(
        transport: T,
        submit: impl FnOnce(&Self) -> u32,
    ) -> u32 {
        let host = Box::into_raw(Box::new(transport));
        let descriptor = Self {
            context: host.cast(),
            exchange: Some(exchange::<T>),
            release: Some(release::<T>),
        };
        let status = submit(&descriptor);
        if status != OK {
            // SAFETY: A rejected submission did not adopt the host allocation.
            drop(unsafe { Box::from_raw(host) });
        }
        status
    }
}

pub(super) type ReplicaPull = unsafe extern "C" fn(
    *const c_void,
    *const VolumeReadAccessWire,
    *const [u8; 32],
    *const TransportWire,
    u64,
    Option<Callback>,
    *mut c_void,
) -> u32;

pub(super) unsafe fn load(
    library: &NativeLibrary,
    capabilities: u64,
) -> Result<Option<ReplicaPull>, Error> {
    if capabilities & CAP_VOLUME_REPLICA_PULL == 0 {
        return Ok(None);
    }
    // SAFETY: The caller verified the binary and advertised replica capability.
    Ok(Some(unsafe {
        native_symbol!(library, siphon_volume_replica_pull)
    }?))
}

/// A bounded round trip to an authenticated Blind Hub. Implementations verify
/// the endpoint identity and apply their own deadline. The callback runs on
/// the native engine worker and cannot wait on this engine.
pub trait AuthenticatedHubTransport: Send + 'static {
    fn exchange(&mut self, request: &[u8]) -> io::Result<Vec<u8>>;
}

impl Engine {
    /// Copy a verified canonical head into the local replica pack. The Hub
    /// request is signed using the read-only member in access. Dropping the
    /// returned future leaves the submitted pull running through completion.
    pub fn pull_replica<T: AuthenticatedHubTransport>(
        &self,
        access: VolumeReadAccess<'_>,
        signer: &[u8; 32],
        transport: T,
    ) -> Result<LocalFuture<Result<(), Error>>, Error> {
        let pull = self.abi.replica_pull.ok_or(Error::MissingCapabilities)?;
        let encoded = super::EncodedAccess::new(&access)?;
        let id = self.next_id()?;
        let response = self.callbacks.register(id)?;
        // SAFETY: Native copies credentials and descriptor before returning.
        // Only an accepted request adopts host through the release callback.
        let status = TransportWire::submit(transport, |descriptor| unsafe {
            pull(
                self.handle.as_ptr(),
                &encoded.wire,
                signer,
                descriptor,
                id,
                Some(complete),
                self.callbacks.context(),
            )
        });
        if status != OK {
            self.callbacks.remove(id);
            return Err(decode_error(status, None).for_hub(true));
        }
        Ok(Box::pin(async move {
            receive(response)
                .await
                .map(drop)
                .map_err(|error| error.for_hub(true))
        }))
    }
}

unsafe extern "C" fn exchange<T: AuthenticatedHubTransport>(
    context: *mut c_void,
    request: *const u8,
    len: usize,
    respond: Respond,
    sink: *mut c_void,
) -> u32 {
    // SAFETY: Native retained the exact host type and lends the request and
    // writable reply sink during this worker call.
    let host = unsafe { &mut *context.cast::<T>() };
    let request = unsafe { slice::from_raw_parts(request, len) };
    match catch_unwind(AssertUnwindSafe(|| host.exchange(request))) {
        Ok(Ok(reply)) => unsafe { respond(sink, reply.as_ptr(), reply.len()) },
        Ok(Err(error)) if error.kind() == io::ErrorKind::PermissionDenied => 7,
        _ => 17,
    }
}

unsafe extern "C" fn release<T: AuthenticatedHubTransport>(context: *mut c_void) {
    // SAFETY: Native releases the accepted allocation exactly once.
    let _ = catch_unwind(AssertUnwindSafe(|| {
        drop(unsafe { Box::from_raw(context.cast::<T>()) })
    }));
}
