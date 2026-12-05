use std::{
    ffi::c_void,
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    slice,
};

use libloading::Library;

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
    library: &Library,
    capabilities: u64,
) -> Result<Option<ReplicaPull>, Error> {
    if capabilities & CAP_VOLUME_REPLICA_PULL == 0 {
        return Ok(None);
    }
    // SAFETY: The caller verified the binary and advertised replica capability.
    Ok(Some(*unsafe {
        library.get(b"siphon_volume_replica_pull")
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
        let id = self.next_id()?;
        let response = self.callbacks.register(id)?;
        let host = Box::into_raw(Box::new(transport));
        let descriptor = TransportWire {
            context: host.cast(),
            exchange: Some(exchange::<T>),
            release: Some(release::<T>),
        };
        let access = VolumeReadAccessWire::from(&access);
        // SAFETY: Native copies credentials and descriptor before returning.
        // Only an accepted request adopts host through the release callback.
        let status = unsafe {
            pull(
                self.handle.as_ptr(),
                &access,
                signer,
                &descriptor,
                id,
                Some(complete),
                self.callbacks.context(),
            )
        };
        if status != OK {
            self.callbacks.remove(id);
            // SAFETY: A rejected submission leaves the original box here.
            drop(unsafe { Box::from_raw(host) });
            return Err(decode_error(status, None));
        }
        Ok(Box::pin(async move { receive(response).await.map(drop) }))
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

#[cfg(test)]
mod tests {
    use std::{
        fs::{self, File},
        io::{Read as _, Write as _},
        net::{SocketAddr, TcpStream},
        path::Path,
        process::{Child, Command},
        rc::Rc,
        time::{Duration, Instant},
    };

    use bytes::Bytes;
    use ed25519_dalek::SigningKey;
    use octoii_e2ee::{
        DeviceId, DeviceRoster, KeyEnvelope, Permission, RosterDevice, ScopeId, ScopeKey,
        ScopeKeyMode,
    };
    use x25519_dalek::{PublicKey, StaticSecret};

    use super::*;
    use crate::{
        NativeSiphon,
        volume::{ArchivePolicy, BlobAttach, VolumeId, WriteOp},
    };

    struct LocalHub(Child);

    impl Drop for LocalHub {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn serve(root: &Path, key: &SigningKey, roster_file: &Path) -> (LocalHub, Loopback) {
        let binary = std::env::var_os("SIPHON_HUB_TEST_BINARY").unwrap();
        let log = root.join("hub.log");
        let mut process = LocalHub(
            Command::new(binary)
                .arg("--pack")
                .arg(root)
                .arg("--authority")
                .arg(hex::encode(key.verifying_key().to_bytes()))
                .arg("--roster")
                .arg(roster_file)
                .args(["--listen", "127.0.0.1:0", "--transport", "tcp"])
                .stderr(File::create(&log).unwrap())
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let output = fs::read_to_string(&log).unwrap();
            if let Some(address) = output
                .lines()
                .find_map(|line| line.strip_prefix("Siphon sync hub listening on "))
            {
                let address: SocketAddr = address.parse().unwrap();
                assert!(address.ip().is_loopback());
                let stream = TcpStream::connect_timeout(&address, Duration::from_secs(2)).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                stream
                    .set_write_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                return (process, Loopback(stream));
            }
            assert!(process.0.try_wait().unwrap().is_none(), "{output}");
            assert!(Instant::now() < deadline, "{output}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    // The fixture owns the subprocess and its loopback listener. Real host
    // transports authenticate the Hub independently of the network address.
    struct Loopback(TcpStream);

    impl AuthenticatedHubTransport for Loopback {
        fn exchange(&mut self, request: &[u8]) -> io::Result<Vec<u8>> {
            self.0.write_all(&(request.len() as u32).to_be_bytes())?;
            self.0.write_all(request)?;
            let mut size = [0; 4];
            self.0.read_exact(&mut size)?;
            let size = u32::from_be_bytes(size) as usize;
            if size > 34 * 1024 * 1024 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid Hub frame size",
                ));
            }
            let mut reply = vec![0; size];
            self.0.read_exact(&mut reply)?;
            Ok(reply)
        }
    }

    #[tokio::test]
    #[ignore = "requires the locally built Siphon library and Blind Hub service"]
    async fn pulls_an_archived_attachment_from_a_real_hub_into_an_independent_pack() {
        let library = std::env::var_os("SIPHON_FFI_TEST_LIBRARY").unwrap();
        let library = Path::new(&library);
        use sha2::{Digest, Sha256};
        let native =
            NativeSiphon::load_verified(library, Sha256::digest(fs::read(library).unwrap()).into())
                .unwrap();
        let scope = ScopeId([51; 16]);
        let authority = SigningKey::from_bytes(&[1; 32]);
        let source_seed = [2; 32];
        let replica_seed = [3; 32];
        let source_device = SigningKey::from_bytes(&source_seed)
            .verifying_key()
            .to_bytes();
        let replica_device = SigningKey::from_bytes(&replica_seed)
            .verifying_key()
            .to_bytes();
        let source_secret = [4; 32];
        let replica_secret = [5; 32];
        let source_public = PublicKey::from(&StaticSecret::from(source_secret));
        let replica_public = PublicKey::from(&StaticSecret::from(replica_secret));
        let mut roster = DeviceRoster::new(scope, 0, 0, ScopeKeyMode::Enveloped);
        roster.devices.insert(
            DeviceId(source_device),
            RosterDevice {
                agreement_key: source_public.to_bytes(),
                permissions: [
                    Permission::Read,
                    Permission::Write,
                    Permission::AcquireLease,
                    Permission::Admin,
                ]
                .into(),
            },
        );
        roster.devices.insert(
            DeviceId(replica_device),
            RosterDevice {
                agreement_key: replica_public.to_bytes(),
                permissions: [Permission::Read].into(),
            },
        );
        roster.sign(&authority).unwrap();
        let trusted_roster = roster.id().unwrap().0;
        let roster = roster.encode().unwrap();
        let seal = |public| {
            KeyEnvelope::seal(
                scope,
                0,
                &ScopeKey([7; 32]),
                public,
                &authority,
                &mut rand::rngs::OsRng,
            )
            .unwrap()
            .encode()
        };
        let source_envelope = seal(&source_public);
        let replica_envelope = seal(&replica_public);
        let source_access = || VolumeReadAccess {
            volume: VolumeId(scope.0),
            authority: authority.verifying_key().to_bytes(),
            trusted_roster,
            device: source_device,
            recipient_secret: &source_secret,
            roster: &roster,
            envelope: &source_envelope,
            strict: false,
        };
        let replica_access = || VolumeReadAccess {
            device: replica_device,
            recipient_secret: &replica_secret,
            envelope: &replica_envelope,
            ..source_access()
        };
        let hub_root = tempfile::tempdir().unwrap();
        let roster_file = hub_root.path().join("roster");
        fs::write(&roster_file, &roster).unwrap();
        let source_path = hub_root.path().join("scopes").join(hex::encode(scope.0));
        fs::create_dir_all(&source_path).unwrap();
        // Seed the Hub from a closed, signed source pack. This fixture exercises
        // inbound replica transfer, including cold attachments and head validation.
        let source = Rc::new(native.open(&source_path).unwrap());
        let policies = [ArchivePolicy {
            prefix: Bytes::from_static(b"log/"),
            stream_prefix_len: 1,
            hot_tail_keys: 1,
            segment_keys: 1,
            segment_max_bytes: 4096,
        }];
        let writer = source
            .open_volume_writer(source_access(), &source_seed, &policies)
            .unwrap();
        let lease = writer.lease(None, 60_000).unwrap().await.unwrap();
        let baseline = source
            .open_volume_view(source_access())
            .unwrap()
            .cursor()
            .unwrap();
        let staged = writer.stage_blob(b"retained by the cold event").unwrap();
        let blob = staged.blob_ref().clone();
        let hot_alias = Bytes::from_static(b"last hot attachment reference");
        let key = |seq: u64| Bytes::from([b"log/t/".as_slice(), &seq.to_be_bytes()].concat());
        let cold = key(1);
        let live = writer
            .commit(
                &lease,
                &baseline,
                vec![
                    WriteOp::Put {
                        key: cold.clone(),
                        value: Bytes::from_static(b"archived"),
                        blobs: vec![BlobAttach::Staged(staged)],
                    },
                    WriteOp::Put {
                        key: key(2),
                        value: Bytes::from_static(b"hot"),
                        blobs: vec![],
                    },
                    WriteOp::Put {
                        key: hot_alias.clone(),
                        value: Bytes::from_static(b"hot alias"),
                        blobs: vec![BlobAttach::Existing(blob.clone())],
                    },
                ],
            )
            .unwrap()
            .await
            .unwrap();
        let sealed = writer
            .archive_stream(&lease, b"log/", b"t")
            .unwrap()
            .await
            .unwrap()
            .unwrap();
        assert_ne!(live, sealed);
        let compacted = writer
            .commit(
                &lease,
                &sealed,
                vec![WriteOp::Delete {
                    key: hot_alias.clone(),
                }],
            )
            .unwrap()
            .await
            .unwrap();
        writer
            .run_gc(Some(VolumeId(scope.0)))
            .unwrap()
            .await
            .unwrap();
        drop(writer);
        drop(source);

        let (_hub, transport) = serve(hub_root.path(), &authority, &roster_file);
        let independent = tempfile::tempdir().unwrap();
        let local = Rc::new(native.open(independent.path()).unwrap());
        assert!(local.head(scope.0).unwrap().await.unwrap().is_none());
        local
            .pull_replica(replica_access(), &replica_seed, transport)
            .unwrap()
            .await
            .unwrap();
        assert!(local.head(scope.0).unwrap().await.unwrap().is_some());
        drop(local);

        let reader = Rc::new(native.open_read_only(independent.path()).unwrap());
        let view = reader
            .open_volume_view_with_archive(replica_access(), &policies)
            .unwrap();
        assert_eq!(view.cursor().unwrap(), compacted);
        assert!(view.get(&hot_alias).unwrap().await.unwrap().is_none());
        assert_eq!(
            view.get(&cold).unwrap().await.unwrap().unwrap().as_slice(),
            b"archived"
        );
        assert_eq!(
            view.row_blobs(&cold).unwrap().await.unwrap(),
            std::slice::from_ref(&blob)
        );
        assert_eq!(
            view.get_blob(&blob).unwrap().await.unwrap().as_slice(),
            b"retained by the cold event"
        );
    }
}
