//! Safe ownership of native Siphon engines, observations and subscriptions.
//!
//! Engine handles and their request futures are executor-local.

use octoii_e2ee::{DeviceId, DeviceRoster, KeyEnvelope, XWingSecretKey};
use std::{
    cell::Cell,
    collections::{BTreeMap, btree_map::Entry},
    ffi::{CString, OsString, c_char, c_void},
    future::Future,
    io::{self, Read},
    marker::PhantomData,
    os::unix::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    pin::Pin,
    ptr::{self, NonNull},
    rc::{Rc, Weak},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use futures_channel::{mpsc, oneshot};
use futures_util::StreamExt;
use libloading::Library;
use sha2::{Digest, Sha256};
use zeroize::Zeroize;

use crate::volume::{BlobRef, Cursor, VolumeId};

// Resolve each symbol through the same typed v1 table in all deployment modes.
// In packaged builds the direct address also keeps the archive member linked.
#[cfg(siphon_packaged_static)]
macro_rules! native_symbol {
    ($library:expr, $symbol:ident) => {{
        unsafe extern "C" {
            // Used only for the address. The lookup supplies the actual type.
            fn $symbol();
        }
        $library.get(
            stringify!($symbol).as_bytes(),
            $symbol as *const std::ffi::c_void,
        )
    }};
}

#[cfg(not(siphon_packaged_static))]
macro_rules! native_symbol {
    ($library:expr, $symbol:ident) => {
        $library.get(stringify!($symbol).as_bytes())
    };
}

#[path = "native_admin.rs"]
mod admin;
#[path = "native_sync.rs"]
mod sync;
pub use sync::SyncTransport;
#[path = "native_inbox.rs"]
mod inbox;
#[path = "native_ops.rs"]
mod ops;
#[path = "native_replica.rs"]
mod replica;
pub use replica::AuthenticatedHubTransport;
#[path = "native_store.rs"]
mod store;
pub use store::{NativeReadSnapshot, NativeVolumeStore};
#[path = "native_scan.rs"]
mod scan;
#[path = "native_watch.rs"]
mod volume_watch;
pub use volume_watch::NativeVolumeWatch;
#[path = "native_writer.rs"]
mod writer;
pub use writer::NativeVolumeWriter;

const ABI_VERSION: u32 = 1;
const SIGNED_HEAD: u64 = 1;
const REF_WATCH: u64 = 2;
const HEAD_VIEW: u64 = 4;
const READ_ONLY_HEAD: u64 = 8;
const VOLUME_POINT_READ: u64 = 16;
const VOLUME_MATERIAL_CHAIN: u64 = 32_768;
const REQUIRED_CAPABILITIES: u64 = SIGNED_HEAD | REF_WATCH | HEAD_VIEW | VOLUME_MATERIAL_CHAIN;
const OK: u32 = 0;
const INVALID_ARGUMENT: u32 = 1;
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

#[repr(C)]
struct VolumeReadAccessWire {
    scope: [u8; 16],
    authority: [u8; 32],
    trusted_roster: [u8; 32],
    device: [u8; DeviceId::ED25519_LEN],
    recipient_seed: [u8; XWingSecretKey::SEED_LEN],
    roster: *const u8,
    roster_len: usize,
    envelope: *const u8,
    envelope_len: usize,
    strict: u32,
}

impl Drop for VolumeReadAccessWire {
    fn drop(&mut self) {
        self.recipient_seed.zeroize();
    }
}

struct EncodedAccess {
    wire: VolumeReadAccessWire,
    _rosters: Vec<u8>,
    _envelopes: Vec<u8>,
}

impl EncodedAccess {
    fn new(access: &VolumeReadAccess<'_>) -> Result<Self, Error> {
        const MAX_MATERIAL: usize = 1024 * 1024;
        let invalid = || {
            Error::Store(crate::StoreError::InvalidOperation {
                reason: "invalid v2 X-Wing roster or envelope chain".into(),
            })
        };
        if !(1..=1024).contains(&access.rosters.len())
            || !(1..=1024).contains(&access.envelopes.len())
        {
            return Err(invalid());
        }
        let mut rosters = Vec::new();
        for roster in access.rosters {
            if !roster.starts_with(&[DeviceRoster::VERSION, DeviceRoster::SUITE as u8])
                || roster.len() > MAX_MATERIAL.saturating_sub(rosters.len() + 4)
            {
                return Err(invalid());
            }
            rosters.extend_from_slice(&(roster.len() as u32).to_le_bytes());
            rosters.extend_from_slice(roster);
        }
        let mut envelopes = Vec::with_capacity(access.envelopes.len() * KeyEnvelope::ENCODED_LEN);
        for envelope in access.envelopes {
            if envelope.len() != KeyEnvelope::ENCODED_LEN
                || !envelope.starts_with(&[KeyEnvelope::VERSION, KeyEnvelope::SUITE as u8])
            {
                return Err(invalid());
            }
            envelopes.extend_from_slice(envelope);
        }
        let wire = VolumeReadAccessWire {
            scope: access.volume.0,
            authority: access.authority,
            trusted_roster: access.trusted_roster,
            device: access.device,
            recipient_seed: *access.recipient_seed,
            roster: rosters.as_ptr(),
            roster_len: rosters.len(),
            envelope: envelopes.as_ptr(),
            envelope_len: envelopes.len(),
            strict: u32::from(access.strict),
        };
        Ok(Self {
            wire,
            _rosters: rosters,
            _envelopes: envelopes,
        })
    }
}

#[repr(C)]
#[derive(Default)]
struct VolumeCursorWire {
    volume: [u8; 16],
    epoch: u64,
    sequence: u64,
    key_epoch: u32,
    head_hash: [u8; 32],
}

type OpenVolumeView =
    unsafe extern "C" fn(*const c_void, *const VolumeReadAccessWire, *mut *mut c_void) -> u32;
type VolumeCursor = unsafe extern "C" fn(*const c_void, *mut VolumeCursorWire) -> u32;
type GetVolumeValue = unsafe extern "C" fn(
    *const c_void,
    *const c_void,
    *const u8,
    usize,
    u64,
    Option<Callback>,
    *mut c_void,
) -> u32;
type GetBlob = unsafe extern "C" fn(
    *const c_void,
    *const c_void,
    *const writer::BlobWire,
    u64,
    Option<Callback>,
    *mut c_void,
) -> u32;

#[derive(Clone, Copy)]
struct VolumeReadApi {
    open: OpenVolumeView,
    cursor: VolumeCursor,
    get: GetVolumeValue,
    row_blobs: GetVolumeValue,
    blob: GetBlob,
    free: Free,
}

/// Credentials for the current epoch and any granted history of one volume.
#[derive(Clone, Copy)]
pub struct VolumeReadAccess<'a> {
    pub volume: VolumeId,
    pub authority: [u8; 32],
    pub trusted_roster: [u8; 32],
    /// A roster member, or `DELEGATED_READER` for an authority-sealed observer.
    pub device: [u8; DeviceId::ED25519_LEN],
    pub recipient_seed: &'a [u8; XWingSecretKey::SEED_LEN],
    /// An authority-signed contiguous chain, oldest first, ending at `trusted_roster`.
    pub rosters: &'a [Vec<u8>],
    /// Sealed to `recipient_seed` in increasing epoch order, with the current epoch last.
    pub envelopes: &'a [Vec<u8>],
    pub strict: bool,
}

impl VolumeReadAccess<'_> {
    pub const DELEGATED_READER: [u8; DeviceId::ED25519_LEN] = [0; DeviceId::ED25519_LEN];
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("Siphon library SHA-256 does not match")]
    DigestMismatch,
    #[error("invalid siphon-sdk.lock (expected ABI v1 and a SHA-256 digest)")]
    ArtifactLock,
    #[error("cannot load the Siphon library: {0}")]
    Load(#[from] libloading::Error),
    #[cfg(any(target_vendor = "apple", siphon_packaged_static))]
    #[error("the linked executable does not export {0}")]
    LinkedSymbol(String),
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
    #[error(transparent)]
    Store(#[from] crate::StoreError),
    #[error("Siphon completion was lost")]
    Disconnected,
    #[error("the Siphon watch buffer was exceeded")]
    WatchLagged,
    #[error("the Siphon request ID is exhausted")]
    IdExhausted,
}

impl Error {
    fn for_hub(self, hub: bool) -> Self {
        // ABI v1 uses the same status for disabled sync and for an unavailable
        // transport. A configured Hub writer or pull can retry the latter.
        if hub
            && matches!(
                self,
                Self::Store(crate::StoreError::Unsupported {
                    operation: crate::UnsupportedOperation::Sync
                })
            )
        {
            return crate::StoreError::Transient {
                detail: "Siphon Hub synchronization unavailable".into(),
            }
            .into();
        }
        self
    }
}

impl From<Error> for crate::StoreError {
    fn from(error: Error) -> Self {
        use io::ErrorKind;

        fn persistence(detail: impl ToString) -> crate::StoreError {
            crate::StoreError::Persistence {
                operation: "access native Siphon volume".into(),
                detail: detail.to_string(),
            }
        }

        match error {
            Error::Store(error) => error,
            Error::Io(error) => match error.kind() {
                ErrorKind::PermissionDenied => Self::Unauthorized,
                ErrorKind::NotFound => Self::NotFound,
                ErrorKind::InvalidData => Self::Corrupt {
                    detail: error.to_string(),
                },
                ErrorKind::WouldBlock
                | ErrorKind::Interrupted
                | ErrorKind::TimedOut
                | ErrorKind::ResourceBusy
                | ErrorKind::ConnectionAborted
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionRefused
                | ErrorKind::NetworkDown
                | ErrorKind::NetworkUnreachable
                | ErrorKind::HostUnreachable => Self::Transient {
                    detail: error.to_string(),
                },
                _ => persistence(error),
            },
            Error::Status(ENGINE_CLOSED) => Self::EngineClosed,
            Error::DigestMismatch | Error::ArtifactLock => Self::Corrupt {
                detail: error.to_string(),
            },
            Error::WatchLagged => Self::Transient {
                detail: error.to_string(),
            },
            Error::Status(INVALID_ARGUMENT)
            | Error::Path
            | Error::AbiVersion(_)
            | Error::MissingCapabilities
            | Error::IdExhausted => Self::InvalidOperation {
                reason: error.to_string(),
            },
            #[cfg(any(target_vendor = "apple", siphon_packaged_static))]
            Error::LinkedSymbol(_) => persistence(error),
            Error::Status(status) => {
                writer::structured_error(status, None).unwrap_or_else(|| persistence(error))
            }
            Error::Load(_) | Error::Open | Error::Disconnected => persistence(error),
        }
    }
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
    volume_read: Option<VolumeReadApi>,
    volume_write: Option<writer::WriteApi>,
    volume_scan: Option<scan::ScanApi>,
    volume_watch: Option<volume_watch::WatchApi>,
    inbox: Option<inbox::InboxApi>,
    admin: Option<admin::AdminApi>,
    sync: Option<sync::SyncApi>,
    replica_pull: Option<replica::ReplicaPull>,
    operations: Option<ops::OperationsApi>,
    _library: NativeLibrary,
}

enum NativeLibrary {
    Verified {
        library: Library,
        _directory: LibraryDirectory,
    },
    #[cfg(all(target_vendor = "apple", not(siphon_packaged_static)))]
    MainImage,
    #[cfg(siphon_packaged_static)]
    Linked,
}

/// Owning lease for the verified library copy. Unix creates the randomized
/// directory atomically with owner-only permissions.
struct LibraryDirectory(PathBuf);

impl LibraryDirectory {
    fn new() -> io::Result<Self> {
        let template = std::env::temp_dir().join("siphon-verified.XXXXXX");
        let mut path = CString::new(template.as_os_str().as_bytes())?.into_bytes_with_nul();
        // SAFETY: mkdtemp mutates this writable NUL-terminated buffer in place.
        if unsafe { libc::mkdtemp(path.as_mut_ptr().cast()) }.is_null() {
            return Err(io::Error::last_os_error());
        }
        path.pop();
        Ok(Self(PathBuf::from(OsString::from_vec(path))))
    }
}

impl Drop for LibraryDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

impl NativeLibrary {
    /// The caller must use the exact C ABI function-pointer type for the symbol.
    unsafe fn get<T: Copy>(
        &self,
        name: &[u8],
        #[cfg(siphon_packaged_static)] linked: *const c_void,
    ) -> Result<T, Error> {
        match self {
            Self::Verified { library, .. } => Ok(*unsafe { library.get(name)? }),
            #[cfg(all(target_vendor = "apple", not(siphon_packaged_static)))]
            Self::MainImage => {
                let symbol = CString::new(name).map_err(|_| Error::Path)?;
                // SAFETY: Look up SDK constants in the linked executable only. The
                // calling table supplies the correct C ABI pointer type for each name.
                let pointer = unsafe { libc::dlsym(libc::RTLD_MAIN_ONLY, symbol.as_ptr()) };
                unsafe { linked_symbol(name, pointer) }
            }
            #[cfg(siphon_packaged_static)]
            Self::Linked => unsafe { linked_symbol(name, linked) },
        }
    }
}

#[cfg(any(target_vendor = "apple", siphon_packaged_static))]
unsafe fn linked_symbol<T: Copy>(name: &[u8], pointer: *const c_void) -> Result<T, Error> {
    if pointer.is_null() || std::mem::size_of::<T>() != std::mem::size_of_val(&pointer) {
        return Err(Error::LinkedSymbol(
            String::from_utf8_lossy(name).into_owned(),
        ));
    }
    // SAFETY: This address has pointer size and T is the exact C function type.
    Ok(unsafe { std::mem::transmute_copy(&pointer) })
}

pub struct NativeSiphon(Arc<Abi>);

impl NativeSiphon {
    /// Load the library selected by the host's build and deployment.
    /// Packaged Linux and macOS builds use `OCTOII_STATIC_SIPHON_ARCHIVE` and
    /// `OCTOII_STATIC_SIPHON_SHA256` at build time. They require no sidecar.
    pub fn load_packaged(executable: &Path) -> Result<Self, Error> {
        #[cfg(any(target_os = "ios", siphon_packaged_static))]
        {
            let _ = executable;
            Self::load_linked()
        }
        #[cfg(not(any(target_os = "ios", siphon_packaged_static)))]
        {
            let lock = std::env::var_os("OCTOII_SIPHON_LOCK").map_or_else(
                || executable.with_file_name("siphon-sdk.lock"),
                std::path::PathBuf::from,
            );
            Self::load_locked(&lock)
        }
    }

    /// Load the native artifact beside a trusted deployment lock file.
    pub fn load_locked(lock: &Path) -> Result<Self, Error> {
        let mut contents = String::new();
        std::fs::File::open(lock)?
            .take(128)
            .read_to_string(&mut contents)?;
        let pin = artifact_digest(&contents)?;
        let library = format!(
            "{}siphon{}",
            std::env::consts::DLL_PREFIX,
            std::env::consts::DLL_SUFFIX
        );
        Self::load_verified(&lock.with_file_name(library), pin)
    }

    /// Verify the exact binary specified by a trusted SHA-256 pin. Load a private
    /// copy of the verified bytes so changes to the source path cannot race loading.
    pub fn load_verified(path: &Path, sha256: [u8; 32]) -> Result<Self, Error> {
        let mut source = std::fs::File::open(path)?;
        let directory = LibraryDirectory::new()?;
        let copy = directory.0.join(path.file_name().ok_or(Error::Path)?);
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
        let library = unsafe { Library::new(&copy)? };
        Self::from_library(NativeLibrary::Verified {
            library,
            _directory: directory,
        })
    }

    /// Use Siphon v1 linked into the executable from a verified static archive.
    /// For Apple hosts without packaged linkage, the host verifies the archive pin.
    #[cfg(any(target_vendor = "apple", siphon_packaged_static))]
    pub fn load_linked() -> Result<Self, Error> {
        #[cfg(siphon_packaged_static)]
        let library = NativeLibrary::Linked;
        #[cfg(not(siphon_packaged_static))]
        let library = NativeLibrary::MainImage;
        Self::from_library(library)
    }

    fn from_library(library: NativeLibrary) -> Result<Self, Error> {
        // SAFETY: Both entry points load only the host's trusted ABI. The
        // table's C declarations match the frozen v1 header.
        unsafe {
            let version: unsafe extern "C" fn() -> u32 =
                native_symbol!(library, siphon_abi_version)?;
            let version = version();
            if version != ABI_VERSION {
                return Err(Error::AbiVersion(version));
            }
            let capabilities: unsafe extern "C" fn() -> u64 =
                native_symbol!(library, siphon_capabilities)?;
            let capabilities = capabilities();
            if capabilities & REQUIRED_CAPABILITIES != REQUIRED_CAPABILITIES {
                return Err(Error::MissingCapabilities);
            }
            let open_read_only = if capabilities & READ_ONLY_HEAD == READ_ONLY_HEAD {
                Some(native_symbol!(library, siphon_engine_open_read_only)?)
            } else {
                None
            };
            let volume_read = if capabilities & VOLUME_POINT_READ == VOLUME_POINT_READ {
                Some(VolumeReadApi {
                    open: native_symbol!(library, siphon_read_view_open)?,
                    cursor: native_symbol!(library, siphon_read_view_cursor)?,
                    get: native_symbol!(library, siphon_read_view_get)?,
                    row_blobs: native_symbol!(library, siphon_read_view_row_blobs)?,
                    blob: native_symbol!(library, siphon_read_view_blob)?,
                    free: native_symbol!(library, siphon_read_view_free)?,
                })
            } else {
                None
            };
            let volume_write = writer::WriteApi::load(&library, capabilities)?;
            let volume_scan = scan::ScanApi::load(&library, capabilities)?;
            let volume_watch = volume_watch::WatchApi::load(&library, capabilities)?;
            let inbox = inbox::InboxApi::load(&library, capabilities)?;
            let admin = admin::AdminApi::load(&library, capabilities)?;
            let sync = sync::SyncApi::load(&library, capabilities)?;
            let replica_pull = replica::load(&library, capabilities)?;
            let operations = ops::OperationsApi::load(&library, capabilities)?;
            Ok(Self(Arc::new(Abi {
                open: native_symbol!(library, siphon_engine_open)?,
                open_read_only,
                head: native_symbol!(library, siphon_engine_head)?,
                watch: native_symbol!(library, siphon_watch_open)?,
                watch_close: native_symbol!(library, siphon_watch_close)?,
                close: native_symbol!(library, siphon_engine_close)?,
                engine_free: native_symbol!(library, siphon_engine_free)?,
                bytes_data: native_symbol!(library, siphon_bytes_data)?,
                bytes_free: native_symbol!(library, siphon_bytes_free)?,
                view_open: native_symbol!(library, siphon_head_view_open)?,
                view_read: native_symbol!(library, siphon_head_view_read)?,
                view_free: native_symbol!(library, siphon_head_view_free)?,
                volume_read,
                volume_write,
                volume_scan,
                volume_watch,
                inbox,
                admin,
                sync,
                replica_pull,
                operations,
                _library: library,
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
        Ok(Engine::from_open_handle(handle, self.0.clone()))
    }
}

fn artifact_digest(contents: &str) -> Result<[u8; 32], Error> {
    let digest = contents
        .strip_prefix("siphon_abi_v1\nsha256 ")
        .and_then(|value| value.strip_suffix('\n'))
        .ok_or(Error::ArtifactLock)?;
    let mut pin = [0; 32];
    hex::decode_to_slice(digest, &mut pin).map_err(|_| Error::ArtifactLock)?;
    Ok(pin)
}

pub struct Engine {
    handle: NonNull<c_void>,
    abi: Arc<Abi>,
    callbacks: Box<CallbackRegistry>,
    id: Cell<u64>,
    _local: PhantomData<Rc<()>>,
}

impl Engine {
    fn from_open_handle(handle: NonNull<c_void>, abi: Arc<Abi>) -> Self {
        Self {
            handle,
            callbacks: Box::new(CallbackRegistry {
                abi: abi.clone(),
                requests: Mutex::default(),
            }),
            abi,
            id: Cell::new(0),
            _local: PhantomData,
        }
    }

    pub fn open_volume_view(
        self: &Rc<Self>,
        access: VolumeReadAccess<'_>,
    ) -> Result<NativeVolumeView, Error> {
        let api = self.abi.volume_read.ok_or(Error::MissingCapabilities)?;
        let encoded = EncodedAccess::new(&access)?;
        let mut handle = ptr::null_mut();
        // SAFETY: Engine, credentials and the output pointer stay live for open.
        let status = unsafe { (api.open)(self.handle.as_ptr(), &encoded.wire, &mut handle) };
        if status != OK {
            return Err(writer::decode_error(status, None));
        }
        self.finish_volume_view(api, handle, access.volume)
    }

    fn finish_volume_view(
        self: &Rc<Self>,
        api: VolumeReadApi,
        handle: *mut c_void,
        expected: VolumeId,
    ) -> Result<NativeVolumeView, Error> {
        let handle = NonNull::new(handle).ok_or(Error::Disconnected)?;
        let view = NativeVolumeView {
            handle,
            api,
            origin: Rc::downgrade(self),
            _abi: self.abi.clone(),
        };
        let cursor = view.cursor()?;
        if cursor.volume() != expected {
            return Err(Error::Disconnected);
        }
        Ok(view)
    }

    pub fn head_view(&self, scope: [u8; 16]) -> Result<HeadView, Error> {
        let mut handle = ptr::null_mut();
        // SAFETY: The engine, scope and writable pointer live for the call.
        let status = unsafe { (self.abi.view_open)(self.handle.as_ptr(), &scope, &mut handle) };
        if status != OK {
            return Err(writer::decode_error(status, None));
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
        let data = self.register_watch(|id, context| {
            // SAFETY: An accepted watch owns this Arc reference until WATCH_CLOSED.
            unsafe {
                (self.abi.watch)(
                    self.handle.as_ptr(),
                    &scope,
                    id,
                    Some(watch_update),
                    context,
                )
            }
        })?;
        Ok(Watch { engine: self, data })
    }

    fn register_watch(
        &self,
        open: impl FnOnce(u64, *mut c_void) -> u32,
    ) -> Result<WatchData, Error> {
        let id = self.next_id()?;
        let (sender, receiver) = mpsc::channel(64);
        let slot = Arc::new(WatchSlot {
            abi: self.abi.clone(),
            sender: Mutex::new(sender),
            lagged: AtomicBool::new(false),
        });
        let context = Arc::into_raw(slot.clone()).cast_mut().cast();
        let status = open(id, context);
        if status != OK {
            // SAFETY: A rejected submission does not invoke callbacks.
            unsafe { drop(Arc::from_raw(context.cast::<WatchSlot>())) };
            return Err(writer::decode_error(status, None));
        }
        Ok(WatchData {
            id,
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

/// A pinned snapshot of an authenticated volume. Drop may run after quiescence.
pub struct NativeVolumeView {
    handle: NonNull<c_void>,
    api: VolumeReadApi,
    origin: Weak<Engine>,
    _abi: Arc<Abi>,
}

impl NativeVolumeView {
    pub fn cursor(&self) -> Result<Cursor, Error> {
        let mut wire = VolumeCursorWire::default();
        // SAFETY: View and writable output survive the call.
        let status = unsafe { (self.api.cursor)(self.handle.as_ptr(), &mut wire) };
        if status != OK {
            return Err(writer::decode_error(status, None));
        }
        Ok(Cursor::new(
            VolumeId(wire.volume),
            wire.epoch,
            wire.sequence,
            wire.key_epoch,
            wire.head_hash,
        ))
    }

    /// A submitted read owns a native reference to its snapshot and a copied key.
    pub fn get(&self, key: &[u8]) -> Result<LocalFuture<Result<Option<OwnedBytes>, Error>>, Error> {
        self.key_request(self.api.get, key)
    }

    pub fn row_blobs(&self, key: &[u8]) -> Result<LocalFuture<Result<Vec<BlobRef>, Error>>, Error> {
        let request = self.key_request(self.api.row_blobs, key)?;
        Ok(Box::pin(async move {
            let bytes = request.await?.ok_or(Error::Disconnected)?;
            let mut wire = bytes.as_slice();
            let mut blobs = Vec::new();
            while !wire.is_empty() {
                blobs.push(scan::decode_blob(&mut wire).ok_or(Error::Disconnected)?);
            }
            Ok(blobs)
        }))
    }

    pub fn get_blob(
        &self,
        reference: &BlobRef,
    ) -> Result<LocalFuture<Result<OwnedBytes, Error>>, Error> {
        let engine = self.origin.upgrade().ok_or(Error::Status(ENGINE_CLOSED))?;
        let id = engine.next_id()?;
        let receiver = engine.callbacks.register(id)?;
        let reference = writer::BlobWire::from(reference);
        // SAFETY: The engine and view are live, and native copies the capability before return.
        let status = unsafe {
            (self.api.blob)(
                engine.handle.as_ptr(),
                self.handle.as_ptr(),
                &reference,
                id,
                Some(complete),
                engine.callbacks.context(),
            )
        };
        engine.callbacks.finish_submission(id, status)?;
        Ok(Box::pin(async move {
            receive(receiver).await?.ok_or(Error::Disconnected)
        }))
    }

    fn key_request(
        &self,
        submit: GetVolumeValue,
        key: &[u8],
    ) -> Result<LocalFuture<Result<Option<OwnedBytes>, Error>>, Error> {
        let engine = self.origin.upgrade().ok_or(Error::Status(ENGINE_CLOSED))?;
        let id = engine.next_id()?;
        let receiver = engine.callbacks.register(id)?;
        // SAFETY: The engine and view are live; the key is borrowed only for submission.
        let status = unsafe {
            submit(
                engine.handle.as_ptr(),
                self.handle.as_ptr(),
                key.as_ptr(),
                key.len(),
                id,
                Some(complete),
                engine.callbacks.context(),
            )
        };
        engine.callbacks.finish_submission(id, status)?;
        Ok(Box::pin(receive(receiver)))
    }
}

impl Drop for NativeVolumeView {
    fn drop(&mut self) {
        // SAFETY: The SDK owns this native view and retains the library for its release.
        unsafe { (self.api.free)(self.handle.as_ptr()) };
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
            return Err(writer::decode_error(status, None));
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

enum Completion {
    Bytes(u32, Option<NativeBytes>),
    Stage(u32, Option<writer::NativePin>),
    View(u32, Option<scan::OwnedView>),
}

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
        Err(writer::decode_error(status, None))
    }

    fn finish(&self, id: u64, completion: Completion) {
        let Some(slot) = self.remove(id) else {
            return;
        };
        if let Ok(mut guard) = slot.sender.lock()
            && let Some(sender) = guard.take()
        {
            let _ = sender.send(completion);
        }
    }
}

async fn receive(receiver: oneshot::Receiver<Completion>) -> Result<Option<OwnedBytes>, Error> {
    let Completion::Bytes(status, bytes) = receiver.await.map_err(|_| Error::Disconnected)? else {
        return Err(Error::Disconnected);
    };
    let bytes = bytes.map(OwnedBytes);
    if status == OK {
        return Ok(bytes);
    }
    Err(writer::decode_error(
        status,
        bytes.as_ref().map(OwnedBytes::as_slice),
    ))
}

unsafe extern "C" fn complete(context: *mut c_void, id: u64, status: u32, bytes: *mut c_void) {
    // SAFETY: The registry stays live until after engine_free joins this callback.
    let registry = unsafe { &*context.cast::<CallbackRegistry>() };
    let result = NativeBytes::take(bytes, registry.abi.clone());
    registry.finish(id, Completion::Bytes(status, result));
}

pub struct OwnedBytes(NativeBytes);

impl AsRef<[u8]> for OwnedBytes {
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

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
    engine: &'a Engine,
    data: WatchData,
}

struct WatchData {
    id: u64,
    receiver: mpsc::Receiver<Result<NativeWatchEvent, Error>>,
    slot: Arc<WatchSlot>,
    ended: bool,
}

impl WatchData {
    async fn next(&mut self, engine: &Engine) -> Option<Result<WatchEvent, Error>> {
        if self.ended {
            return None;
        }
        if self.slot.lagged.load(Ordering::Acquire) {
            self.close(engine);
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

    fn close(&mut self, engine: &Engine) {
        if !std::mem::replace(&mut self.ended, true) {
            self.receiver.close();
            // SAFETY: The borrowed engine remains live. Its native watch owns
            // the callback context until the final WATCH_CLOSED callback.
            unsafe { (engine.abi.watch_close)(engine.handle.as_ptr(), self.id) };
        }
    }
}

impl Watch<'_> {
    pub async fn next(&mut self) -> Option<Result<WatchEvent, Error>> {
        self.data.next(self.engine).await
    }
    pub fn close(&mut self) {
        self.data.close(self.engine);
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
        status => {
            let bytes = bytes.map(OwnedBytes);
            Err(writer::decode_error(
                status,
                bytes.as_ref().map(OwnedBytes::as_slice),
            ))
        }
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

    #[test]
    fn native_storage_errors_preserve_authority_integrity_and_retry_semantics() {
        use crate::{FenceState, StoreError};

        for (native, storage) in [
            (writer::decode_error(7, None), StoreError::Unauthorized),
            (Error::Status(7), StoreError::Unauthorized),
            (
                writer::decode_error(9, Some(&[0])),
                StoreError::EpochFenced(FenceState::Unobserved),
            ),
            (Error::Status(ENGINE_CLOSED), StoreError::EngineClosed),
            (
                Error::Io(io::ErrorKind::NotFound.into()),
                StoreError::NotFound,
            ),
        ] {
            assert_eq!(StoreError::from(native), storage);
        }
        for native in [Error::DigestMismatch, writer::decode_error(9, Some(&[2]))] {
            assert!(matches!(
                StoreError::from(native),
                StoreError::Corrupt { .. }
            ));
        }
        assert!(matches!(
            StoreError::from(writer::decode_error(17, None).for_hub(false)),
            StoreError::Unsupported {
                operation: crate::UnsupportedOperation::Sync
            }
        ));
        assert!(matches!(
            StoreError::from(writer::decode_error(17, None).for_hub(true)),
            StoreError::Transient { .. }
        ));
        for kind in [io::ErrorKind::TimedOut, io::ErrorKind::ResourceBusy] {
            assert!(matches!(
                StoreError::from(Error::Io(kind.into())),
                StoreError::Transient { .. }
            ));
        }
    }

    #[test]
    fn volume_access_frames_only_v2_rosters_and_complete_xwing_envelopes() {
        let roster = vec![DeviceRoster::VERSION, DeviceRoster::SUITE as u8];
        let mut envelope = vec![0; KeyEnvelope::ENCODED_LEN];
        envelope[..2].copy_from_slice(&[KeyEnvelope::VERSION, KeyEnvelope::SUITE as u8]);
        let access = VolumeReadAccess {
            volume: VolumeId([1; 16]),
            authority: [2; 32],
            trusted_roster: [3; 32],
            device: [4; DeviceId::ED25519_LEN],
            recipient_seed: &[5; XWingSecretKey::SEED_LEN],
            rosters: core::slice::from_ref(&roster),
            envelopes: core::slice::from_ref(&envelope),
            strict: true,
        };
        let encoded = EncodedAccess::new(&access).unwrap();
        assert_eq!(
            encoded._rosters,
            [2, 0, 0, 0, DeviceRoster::VERSION, DeviceRoster::SUITE as u8]
        );
        assert_eq!(encoded._envelopes, envelope);
        let old_roster = vec![1, 1];
        assert!(
            EncodedAccess::new(&VolumeReadAccess {
                rosters: &[old_roster],
                ..access
            })
            .is_err()
        );
        let truncated = envelope[..envelope.len() - 1].to_vec();
        assert!(
            EncodedAccess::new(&VolumeReadAccess {
                envelopes: &[truncated],
                ..access
            })
            .is_err()
        );
        let mut old_envelope = envelope.clone();
        old_envelope[0] = 1;
        assert!(
            EncodedAccess::new(&VolumeReadAccess {
                envelopes: &[old_envelope],
                ..access
            })
            .is_err()
        );
    }

    #[test]
    fn verified_copy_directory_is_private_and_scoped() {
        use std::os::unix::fs::PermissionsExt;

        let directory = LibraryDirectory::new().unwrap();
        let path = directory.0.clone();
        let permissions = std::fs::metadata(&path).unwrap().permissions();
        assert_eq!(permissions.mode() & 0o077, 0);
        drop(directory);
        assert!(!path.exists());
    }

    #[test]
    fn artifact_lock_accepts_only_one_v1_sha256_pin() {
        let valid = format!("siphon_abi_v1\nsha256 {}\n", "ab".repeat(32));
        assert_eq!(artifact_digest(&valid).unwrap(), [0xab; 32]);
        for invalid in [
            valid.replace("abi_v1", "abi_v2"),
            valid.replace("ab", "xx"),
            format!("{valid}extra\n"),
            "siphon_abi_v1\nsha256 ab\n".into(),
        ] {
            assert!(matches!(
                artifact_digest(&invalid),
                Err(Error::ArtifactLock)
            ));
        }
    }

    #[cfg(siphon_packaged_static)]
    #[tokio::test]
    async fn packaged_archive_opens_without_a_sidecar() {
        let directory = tempfile::tempdir().unwrap();
        let native = NativeSiphon::load_packaged(&directory.path().join("octoii")).unwrap();
        let engine = native.open(directory.path()).unwrap();
        assert!(engine.head([46; 16]).unwrap().await.unwrap().is_none());
        engine.close().unwrap().await.unwrap();
    }

    #[tokio::test]
    #[ignore = "requires a built siphon-ffi shared library"]
    async fn verified_library_drains_dropped_requests_and_terminates_the_watch() {
        let file = std::path::PathBuf::from(std::env::var_os("SIPHON_FFI_TEST_LIBRARY").unwrap());
        let digest = Sha256::digest(std::fs::read(&file).unwrap());
        let artifacts = tempfile::tempdir().unwrap();
        let lock = artifacts.path().join("siphon-sdk.lock");
        let library = artifacts.path().join(format!(
            "{}siphon{}",
            std::env::consts::DLL_PREFIX,
            std::env::consts::DLL_SUFFIX
        ));
        std::fs::copy(&file, &library).unwrap();
        std::fs::write(&lock, format!("siphon_abi_v1\nsha256 {digest:x}\n")).unwrap();
        let native = NativeSiphon::load_locked(&lock).unwrap();
        std::fs::write(library, b"substituted after verification").unwrap();
        assert!(matches!(
            NativeSiphon::load_locked(&lock),
            Err(Error::DigestMismatch)
        ));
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
