//! Safe ownership of native Siphon engines, observations and subscriptions.
//!
//! The currently implemented library capabilities are signed-head observation
//! and ref watches. Engine handles and their request futures are executor-local.

use std::{
    cell::Cell,
    collections::{BTreeMap, btree_map::Entry},
    ffi::{CString, c_char, c_void},
    future::Future,
    io::{self, Read},
    marker::PhantomData,
    os::unix::ffi::OsStrExt,
    path::Path,
    pin::Pin,
    ptr::{self, NonNull},
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use futures_channel::{mpsc, oneshot};
use futures_util::StreamExt;
use libloading::Library;
use sha2::{Digest, Sha256};

const ABI_VERSION: u32 = 1;
const SIGNED_HEAD: u64 = 1;
const REF_WATCH: u64 = 2;
const HEAD_VIEW: u64 = 4;
const READ_ONLY_HEAD: u64 = 8;
const REQUIRED_CAPABILITIES: u64 = SIGNED_HEAD | REF_WATCH | HEAD_VIEW;
const OK: u32 = 0;
const ENGINE_CLOSED: u32 = 2;
const WATCH_CLOSED: u32 = 4;
const RESYNC_REQUIRED: u32 = 5;

pub type LocalFuture<T> = Pin<Box<dyn Future<Output = T>>>;

type Callback = unsafe extern "C" fn(*mut c_void, u64, u32, *mut c_void);
type Open = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type Request =
    unsafe extern "C" fn(*const c_void, *const [u8; 16], u64, Option<Callback>, *mut c_void) -> u32;
type Close = unsafe extern "C" fn(*const c_void, Option<Callback>, *mut c_void) -> u32;
type WatchClose = unsafe extern "C" fn(*const c_void, u64) -> u32;
type Data = unsafe extern "C" fn(*const c_void, *mut usize) -> *const u8;
type Free = unsafe extern "C" fn(*mut c_void);
type OpenView = unsafe extern "C" fn(*const c_void, *const [u8; 16], *mut *mut c_void) -> u32;
type ReadView = unsafe extern "C" fn(*const c_void, *mut *mut c_void) -> u32;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("Siphon library SHA-256 does not match")]
    DigestMismatch,
    #[error("cannot load the Siphon library: {0}")]
    Load(#[from] libloading::Error),
    #[error("unsupported Siphon ABI version {0}")]
    AbiVersion(u32),
    #[error("the native library lacks the required capabilities")]
    MissingCapabilities,
    #[error("invalid native Siphon path")]
    Path,
    #[error("cannot open the Siphon engine")]
    Open,
    #[error("Siphon reported status {0}")]
    Status(u32),
    #[error("Siphon completion was lost")]
    Disconnected,
    #[error("the Siphon watch buffer was exceeded")]
    WatchLagged,
    #[error("the Siphon request ID is exhausted")]
    IdExhausted,
}

struct Abi {
    open: Open,
    open_read_only: Option<Open>,
    head: Request,
    watch: Request,
    watch_close: WatchClose,
    close: Close,
    engine_free: Free,
    bytes_data: Data,
    bytes_free: Free,
    view_open: OpenView,
    view_read: ReadView,
    view_free: Free,
    _library: Library,
    _directory: tempfile::TempDir,
}

pub struct NativeSiphon(Arc<Abi>);

impl NativeSiphon {
    /// Verify the exact binary specified by a trusted SHA-256 pin. Load a private
    /// copy of the verified bytes so changes to the source path cannot race loading.
    pub fn load_verified(path: &Path, sha256: [u8; 32]) -> Result<Self, Error> {
        let mut source = std::fs::File::open(path)?;
        let directory = tempfile::tempdir()?;
        let copy = directory.path().join(path.file_name().ok_or(Error::Path)?);
        let mut output = std::fs::File::create_new(&copy)?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0; 64 * 1024];
        loop {
            let count = source.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            let data = &buffer[..count];
            hasher.update(data);
            io::Write::write_all(&mut output, data)?;
        }
        drop(output);
        let actual: [u8; 32] = hasher.finalize().into();
        if actual != sha256 {
            return Err(Error::DigestMismatch);
        }

        // SAFETY: The native artifact matches the caller's trusted binary pin.
        // All symbol signatures below are the documented C declarations for v1.
        unsafe {
            let library = Library::new(&copy)?;
            let version: unsafe extern "C" fn() -> u32 = *library.get(b"siphon_abi_version")?;
            let version = version();
            if version != ABI_VERSION {
                return Err(Error::AbiVersion(version));
            }
            let capabilities: unsafe extern "C" fn() -> u64 =
                *library.get(b"siphon_capabilities")?;
            let capabilities = capabilities();
            if capabilities & REQUIRED_CAPABILITIES != REQUIRED_CAPABILITIES {
                return Err(Error::MissingCapabilities);
            }
            let open_read_only = if capabilities & READ_ONLY_HEAD == READ_ONLY_HEAD {
                Some(*library.get(b"siphon_engine_open_read_only")?)
            } else {
                None
            };
            Ok(Self(Arc::new(Abi {
                open: *library.get(b"siphon_engine_open")?,
                open_read_only,
                head: *library.get(b"siphon_engine_head")?,
                watch: *library.get(b"siphon_watch_open")?,
                watch_close: *library.get(b"siphon_watch_close")?,
                close: *library.get(b"siphon_engine_close")?,
                engine_free: *library.get(b"siphon_engine_free")?,
                bytes_data: *library.get(b"siphon_bytes_data")?,
                bytes_free: *library.get(b"siphon_bytes_free")?,
                view_open: *library.get(b"siphon_head_view_open")?,
                view_read: *library.get(b"siphon_head_view_read")?,
                view_free: *library.get(b"siphon_head_view_free")?,
                _library: library,
                _directory: directory,
            })))
        }
    }

    pub fn open(&self, directory: &Path) -> Result<Engine, Error> {
        self.open_with(directory, self.0.open)
    }

    /// Observe signed heads alongside an independent native pack writer.
    pub fn open_read_only(&self, directory: &Path) -> Result<Engine, Error> {
        self.open_with(
            directory,
            self.0.open_read_only.ok_or(Error::MissingCapabilities)?,
        )
    }

    fn open_with(&self, directory: &Path, open: Open) -> Result<Engine, Error> {
        let path = CString::new(directory.as_os_str().as_bytes()).map_err(|_| Error::Path)?;
        // SAFETY: The C string remains valid through the synchronous call.
        let handle = NonNull::new(unsafe { open(path.as_ptr()) }).ok_or(Error::Open)?;
        Ok(Engine {
            handle,
            abi: self.0.clone(),
            callbacks: Box::new(CallbackRegistry {
                abi: self.0.clone(),
                requests: Mutex::default(),
            }),
            id: Cell::new(0),
            _local: PhantomData,
        })
    }
}

pub struct Engine {
    handle: NonNull<c_void>,
    abi: Arc<Abi>,
    callbacks: Box<CallbackRegistry>,
    id: Cell<u64>,
    _local: PhantomData<Rc<()>>,
}

impl Engine {
    pub fn head_view(&self, scope: [u8; 16]) -> Result<HeadView, Error> {
        let mut handle = ptr::null_mut();
        // SAFETY: The engine, scope and writable pointer live for the call.
        let status = unsafe { (self.abi.view_open)(self.handle.as_ptr(), &scope, &mut handle) };
        if status != OK {
            return Err(Error::Status(status));
        }
        Ok(HeadView {
            handle: NonNull::new(handle).ok_or(Error::Disconnected)?,
            abi: self.abi.clone(),
        })
    }

    /// The request is submitted synchronously. Dropping the returned future
    /// drops its receiver; a late callback releases any native result.
    pub fn head(
        &self,
        scope: [u8; 16],
    ) -> Result<LocalFuture<Result<Option<OwnedBytes>, Error>>, Error> {
        let id = self.next_id()?;
        let receiver = self.callbacks.register(id)?;
        // SAFETY: The scope lives through submission. Engine destruction joins
        // callbacks before the heap allocation holding the registry is released.
        let status = unsafe {
            (self.abi.head)(
                self.handle.as_ptr(),
                &scope,
                id,
                Some(complete),
                self.callbacks.context(),
            )
        };
        self.callbacks.finish_submission(id, status)?;
        Ok(Box::pin(receive(receiver)))
    }

    pub fn watch(&self, scope: [u8; 16]) -> Result<Watch<'_>, Error> {
        let id = self.next_id()?;
        let (sender, receiver) = mpsc::channel(64);
        let slot = Arc::new(WatchSlot {
            abi: self.abi.clone(),
            sender: Mutex::new(sender),
            lagged: AtomicBool::new(false),
        });
        let context = Arc::into_raw(slot.clone()).cast_mut().cast();
        // SAFETY: An accepted watch owns this Arc reference until WATCH_CLOSED.
        let status = unsafe {
            (self.abi.watch)(
                self.handle.as_ptr(),
                &scope,
                id,
                Some(watch_update),
                context,
            )
        };
        if status != OK {
            // SAFETY: A rejected submission does not invoke callbacks.
            unsafe { drop(Arc::from_raw(context.cast::<WatchSlot>())) };
            return Err(Error::Status(status));
        }
        Ok(Watch {
            id,
            engine: self,
            receiver,
            slot,
            ended: false,
        })
    }

    pub fn close(&self) -> Result<LocalFuture<Result<(), Error>>, Error> {
        let receiver = self.callbacks.register(0)?;
        // SAFETY: Engine destruction waits for the terminal callback before
        // releasing the registry that this pointer references.
        let status = unsafe {
            (self.abi.close)(
                self.handle.as_ptr(),
                Some(complete),
                self.callbacks.context(),
            )
        };
        self.callbacks.finish_submission(0, status)?;
        Ok(Box::pin(async move { receive(receiver).await.map(drop) }))
    }

    fn next_id(&self) -> Result<u64, Error> {
        let id = self.id.get().checked_add(1).ok_or(Error::IdExhausted)?;
        self.id.set(id);
        Ok(id)
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        // SAFETY: Engine exclusively owns the handle. Native work and results
        // retain their own resources and library references.
        unsafe { (self.abi.engine_free)(self.handle.as_ptr()) };
    }
}

/// Owned read snapshot. It can be dropped after engine quiescence.
pub struct HeadView {
    handle: NonNull<c_void>,
    abi: Arc<Abi>,
}

impl HeadView {
    pub fn head(&self) -> Result<Option<OwnedBytes>, Error> {
        let mut bytes = ptr::null_mut();
        // SAFETY: This object owns the native view until the call returns.
        let status = unsafe { (self.abi.view_read)(self.handle.as_ptr(), &mut bytes) };
        if status != OK {
            return Err(Error::Status(status));
        }
        Ok(NativeBytes::take(bytes, self.abi.clone()).map(OwnedBytes))
    }
}

impl Drop for HeadView {
    fn drop(&mut self) {
        // SAFETY: This object uniquely owns the native view.
        unsafe { (self.abi.view_free)(self.handle.as_ptr()) };
    }
}

type Completion = Result<Option<NativeBytes>, Error>;

struct CallbackRegistry {
    abi: Arc<Abi>,
    requests: Mutex<BTreeMap<u64, Arc<CompletionSlot>>>,
}

struct CompletionSlot {
    sender: Mutex<Option<oneshot::Sender<Completion>>>,
}

impl CallbackRegistry {
    fn context(&self) -> *mut c_void {
        ptr::from_ref(self).cast_mut().cast()
    }

    fn register(&self, id: u64) -> Result<oneshot::Receiver<Completion>, Error> {
        let mut requests = self.requests.lock().map_err(|_| Error::Disconnected)?;
        let Entry::Vacant(entry) = requests.entry(id) else {
            return Err(Error::Status(ENGINE_CLOSED));
        };
        let (sender, receiver) = oneshot::channel();
        entry.insert(Arc::new(CompletionSlot {
            sender: Mutex::new(Some(sender)),
        }));
        Ok(receiver)
    }

    fn remove(&self, id: u64) -> Option<Arc<CompletionSlot>> {
        self.requests.lock().ok()?.remove(&id)
    }

    fn finish_submission(&self, id: u64, status: u32) -> Result<(), Error> {
        if status == OK {
            return Ok(());
        }
        self.remove(id);
        Err(Error::Status(status))
    }
}

async fn receive(receiver: oneshot::Receiver<Completion>) -> Result<Option<OwnedBytes>, Error> {
    Ok(receiver
        .await
        .map_err(|_| Error::Disconnected)??
        .map(OwnedBytes))
}

unsafe extern "C" fn complete(context: *mut c_void, id: u64, status: u32, bytes: *mut c_void) {
    // SAFETY: The registry stays live until after engine_free joins this callback.
    let registry = unsafe { &*context.cast::<CallbackRegistry>() };
    let result = NativeBytes::take(bytes, registry.abi.clone());
    let Some(slot) = registry.remove(id) else {
        return;
    };
    if let Ok(mut guard) = slot.sender.lock()
        && let Some(sender) = guard.take()
    {
        let _ = sender.send(if status == OK {
            Ok(result)
        } else {
            Err(Error::Status(status))
        });
    }
}

pub struct OwnedBytes(NativeBytes);

impl OwnedBytes {
    pub fn as_slice(&self) -> &[u8] {
        let mut length = 0;
        // SAFETY: The allocation is live and remains owned for the slice lifetime.
        let data = unsafe { (self.0.abi.bytes_data)(self.0.handle(), &mut length) };
        if length == 0 {
            return &[];
        }
        // SAFETY: The native library supplies a contiguous immutable byte slice.
        unsafe { std::slice::from_raw_parts(data, length) }
    }
}

struct NativeBytes {
    address: usize,
    abi: Arc<Abi>,
}

impl NativeBytes {
    fn take(ptr: *mut c_void, abi: Arc<Abi>) -> Option<Self> {
        (!ptr.is_null()).then(|| Self {
            address: ptr.expose_provenance(),
            abi,
        })
    }

    fn handle(&self) -> *mut c_void {
        ptr::with_exposed_provenance_mut(self.address)
    }
}

impl Drop for NativeBytes {
    fn drop(&mut self) {
        // SAFETY: This type uniquely owns the native allocation.
        unsafe { (self.abi.bytes_free)(self.handle()) };
    }
}

pub enum WatchEvent {
    Head(OwnedBytes),
    ResyncRequired,
}

struct WatchSlot {
    abi: Arc<Abi>,
    sender: Mutex<mpsc::Sender<Result<NativeWatchEvent, Error>>>,
    lagged: AtomicBool,
}

enum NativeWatchEvent {
    Head(NativeBytes),
    ResyncRequired,
}

pub struct Watch<'a> {
    id: u64,
    engine: &'a Engine,
    receiver: mpsc::Receiver<Result<NativeWatchEvent, Error>>,
    slot: Arc<WatchSlot>,
    ended: bool,
}

impl Watch<'_> {
    pub async fn next(&mut self) -> Option<Result<WatchEvent, Error>> {
        if self.ended {
            return None;
        }
        if self.slot.lagged.load(Ordering::Acquire) {
            self.close();
            return Some(Err(Error::WatchLagged));
        }
        match self.receiver.next().await {
            Some(event) => Some(event.map(|event| match event {
                NativeWatchEvent::Head(bytes) => WatchEvent::Head(OwnedBytes(bytes)),
                NativeWatchEvent::ResyncRequired => WatchEvent::ResyncRequired,
            })),
            None => {
                self.ended = true;
                None
            }
        }
    }

    pub fn close(&mut self) {
        if !std::mem::replace(&mut self.ended, true) {
            self.receiver.close();
            // SAFETY: The borrowed engine remains live. Its native watch owns
            // the callback context until the final WATCH_CLOSED callback.
            unsafe { (self.engine.abi.watch_close)(self.engine.handle.as_ptr(), self.id) };
        }
    }
}

impl Drop for Watch<'_> {
    fn drop(&mut self) {
        self.close();
    }
}

unsafe extern "C" fn watch_update(context: *mut c_void, _id: u64, status: u32, bytes: *mut c_void) {
    let context = context.cast::<WatchSlot>();
    if status == WATCH_CLOSED {
        // SAFETY: Terminal callback consumes the native subscription's Arc.
        let slot = unsafe { Arc::from_raw(context) };
        if let Ok(mut sender) = slot.sender.lock() {
            sender.close_channel();
        }
        return;
    }
    // SAFETY: A subscription owns this Arc through its terminal callback.
    let slot = unsafe { &*context };
    let bytes = NativeBytes::take(bytes, slot.abi.clone());
    let event = match status {
        OK => bytes.map(NativeWatchEvent::Head).ok_or(Error::Disconnected),
        RESYNC_REQUIRED => Ok(NativeWatchEvent::ResyncRequired),
        status => Err(Error::Status(status)),
    };
    if let Ok(mut sender) = slot.sender.lock()
        && let Err(error) = sender.try_send(event)
        && error.is_full()
    {
        slot.lagged.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires a built siphon-ffi shared library"]
    async fn verified_library_drains_dropped_requests_and_terminates_the_watch() {
        let file = std::path::PathBuf::from(std::env::var_os("SIPHON_FFI_TEST_LIBRARY").unwrap());
        let digest = Sha256::digest(std::fs::read(&file).unwrap()).into();
        let native = NativeSiphon::load_verified(&file, digest).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let engine = native.open(directory.path()).unwrap();
        let reader = native.open_read_only(directory.path()).unwrap();
        drop(native);
        let scope = [46; 16];
        let mut read_watch = reader.watch(scope).unwrap();
        let read_view = reader.head_view(scope).unwrap();
        assert!(reader.head(scope).unwrap().await.unwrap().is_none());
        reader.close().unwrap().await.unwrap();
        assert!(read_watch.next().await.is_none());
        drop(read_watch);
        drop(reader);
        assert!(matches!(
            read_view.head(),
            Err(Error::Status(ENGINE_CLOSED))
        ));
        let mut watch = engine.watch(scope).unwrap();
        let view = engine.head_view(scope).unwrap();
        drop(engine.head(scope).unwrap());
        assert!(engine.head(scope).unwrap().await.unwrap().is_none());
        let quiesced = engine.close().unwrap();
        assert!(matches!(engine.close(), Err(Error::Status(ENGINE_CLOSED))));
        quiesced.await.unwrap();
        assert!(watch.next().await.is_none());
        assert!(matches!(
            engine.head(scope),
            Err(Error::Status(ENGINE_CLOSED))
        ));
        assert!(engine.callbacks.requests.lock().unwrap().is_empty());
        drop(watch);
        drop(engine);
        assert!(matches!(view.head(), Err(Error::Status(ENGINE_CLOSED))));
    }
}
