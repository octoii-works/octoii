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

#[cfg(test)]
mod tests {
    mod golden {
        include!("native_replica_golden.rs");
    }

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
    use octoii_e2ee::XWingSecretKey;
    use octoii_e2ee::{
        DeviceId, DeviceRoster, KeyEnvelope, Permission, RosterDevice, ScopeId, ScopeKey,
        ScopeKeyMode,
    };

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

    fn serve(root: &Path, key: &SigningKey, roster_file: &Path) -> (LocalHub, SocketAddr) {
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
                .args([
                    "--listen",
                    "127.0.0.1:0",
                    "--transport",
                    "tcp",
                    "--max-clock-skew-ms",
                    "1500",
                    "--gc-grace-ms",
                    "2000",
                ])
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
                return (process, address);
            }
            assert!(process.0.try_wait().unwrap().is_none(), "{output}");
            assert!(Instant::now() < deadline, "{output}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    // The fixture owns the subprocess and its loopback listener. Real host
    // transports authenticate the Hub independently of the network address.
    struct Loopback(TcpStream);

    impl Loopback {
        fn connect(address: SocketAddr) -> Self {
            let stream = TcpStream::connect_timeout(&address, Duration::from_secs(2)).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            stream.set_nodelay(true).unwrap();
            Self(stream)
        }
    }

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
        let source_public = XWingSecretKey::from_seed(&source_secret)
            .unwrap()
            .public_key();
        let replica_public = XWingSecretKey::from_seed(&replica_secret)
            .unwrap()
            .public_key();
        let mut roster = DeviceRoster::new(scope, 0, 0, ScopeKeyMode::Enveloped);
        roster.devices.insert(
            DeviceId::from_ed25519_bytes(source_device),
            RosterDevice {
                agreement_key: source_public.clone(),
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
            DeviceId::from_ed25519_bytes(replica_device),
            RosterDevice {
                agreement_key: replica_public.clone(),
                permissions: [Permission::Read].into(),
            },
        );
        roster.sign(&authority).unwrap();
        let genesis_id = roster.id().unwrap();
        let genesis = roster.encode().unwrap();
        roster.revision = 1;
        roster.prev_roster_id = Some(genesis_id);
        roster.key_epoch = 1;
        roster.sign(&authority).unwrap();
        let successor_id = roster.id().unwrap();
        let successor = roster.encode().unwrap();
        let seal = |epoch, public| {
            KeyEnvelope::seal(
                scope,
                epoch,
                &ScopeKey([7 + epoch as u8; 32]),
                public,
                &authority,
                &mut rand::rngs::OsRng,
            )
            .unwrap()
            .encode()
            .to_vec()
        };
        let genesis_rosters = [genesis.clone()];
        let rosters = [genesis.clone(), successor.clone()];
        let source_envelopes = [seal(0, &source_public), seal(1, &source_public)];
        let replica_envelopes = [seal(0, &replica_public), seal(1, &replica_public)];
        let source_access = || VolumeReadAccess {
            volume: VolumeId(scope.0),
            authority: authority.verifying_key().to_bytes(),
            trusted_roster: genesis_id.0,
            device: source_device,
            recipient_seed: &source_secret,
            rosters: &genesis_rosters,
            envelopes: &source_envelopes[..1],
            strict: false,
        };
        let rotated_access = || VolumeReadAccess {
            trusted_roster: successor_id.0,
            rosters: &rosters,
            envelopes: &source_envelopes,
            ..source_access()
        };
        let replica_access = || VolumeReadAccess {
            device: replica_device,
            recipient_seed: &replica_secret,
            envelopes: &replica_envelopes,
            ..rotated_access()
        };
        let hub_root = tempfile::tempdir().unwrap();
        let roster_file = hub_root.path().join("roster");
        fs::write(&roster_file, genesis).unwrap();
        let (_hub, endpoint) = serve(hub_root.path(), &authority, &roster_file);
        let source_root = tempfile::tempdir().unwrap();
        let source = Rc::new(native.open(source_root.path()).unwrap());
        let policies = [ArchivePolicy {
            prefix: Bytes::from_static(b"log/"),
            stream_prefix_len: 1,
            hot_tail_keys: 1,
            segment_keys: 1,
            segment_max_bytes: 4096,
        }];
        let writer = source
            .open_hub_volume_writer(
                source_access(),
                &source_seed,
                &policies,
                Loopback::connect(endpoint),
            )
            .unwrap();
        let lease = writer.lease(None, 3_000).unwrap().await.unwrap();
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
        let before_rotation = writer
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
            .publish_hub_roster(&successor)
            .unwrap()
            .await
            .unwrap();

        let rotated = source
            .open_hub_volume_writer(
                rotated_access(),
                &source_seed,
                &policies,
                Loopback::connect(endpoint),
            )
            .unwrap();
        assert!(matches!(
            rotated.lease(None, 20_000).unwrap().await,
            Err(Error::Store(crate::StoreError::EpochFenced(
                crate::FenceState::Held { .. }
            )))
        ));
        let authority = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                match rotated.lease(None, 20_000).unwrap().await {
                    Ok(guard) => break guard,
                    Err(Error::Store(crate::StoreError::EpochFenced(
                        crate::FenceState::Held { .. },
                    ))) => tokio::time::sleep(Duration::from_millis(50)).await,
                    Err(error) => panic!("rotation failed: {error}"),
                }
            }
        })
        .await
        .unwrap();
        assert!(authority.epoch > lease.epoch);
        let current = source
            .open_volume_view(rotated_access())
            .unwrap()
            .cursor()
            .unwrap();
        assert!(current.key_epoch() > before_rotation.key_epoch());
        assert!(writer.lease(Some(&lease), 20_000).unwrap().await.is_err());
        rotated.prepare_hub_gc().unwrap().await.unwrap();
        let fence = hub_root
            .path()
            .join("rosters")
            .join(format!("{}.gc", hex::encode(scope.0)));
        tokio::time::timeout(Duration::from_secs(10), async {
            while !fence.is_file() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        drop(rotated);
        drop(writer);
        drop(source);

        let independent = tempfile::tempdir().unwrap();
        let local = Rc::new(native.open(independent.path()).unwrap());
        assert!(local.head(scope.0).unwrap().await.unwrap().is_none());
        let only_latest = VolumeReadAccess {
            envelopes: &replica_envelopes[1..],
            ..replica_access()
        };
        assert!(
            local
                .pull_replica(only_latest, &replica_seed, Loopback::connect(endpoint))
                .unwrap()
                .await
                .is_err()
        );
        assert!(local.head(scope.0).unwrap().await.unwrap().is_none());
        local
            .pull_replica(replica_access(), &replica_seed, Loopback::connect(endpoint))
            .unwrap()
            .await
            .unwrap();
        assert!(local.head(scope.0).unwrap().await.unwrap().is_some());
        drop(local);

        let reader = Rc::new(native.open_read_only(independent.path()).unwrap());
        let view = reader
            .open_volume_view_with_archive(replica_access(), &policies)
            .unwrap();
        assert_eq!(view.cursor().unwrap(), current);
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
