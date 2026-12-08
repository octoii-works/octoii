//! Real pinned Siphon Hub process for opt-in integration tests.

use std::{
    fs,
    io::{self, Read, Write},
    net::{SocketAddr, TcpStream},
    path::Path,
    process::{Child, Command},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use octoii_runtime::profile::CredentialKey;
use octoii_storage::{
    HostId as StoreHostId, Volume,
    native::{
        AuthenticatedHubTransport, Engine, NativeSiphon, NativeVolumeStore, VolumeReadAccess,
    },
};
use tokio::time::sleep;

pub(crate) fn profile_pair(profile: &crate::LocalProfile) -> [[u8; 32]; 2] {
    let key = profile
        .credential_store()
        .load(CredentialKey::authority(profile.directory()))
        .unwrap()
        .unwrap();
    key.with(|secret| {
        let ([first, second], []) = secret.as_chunks::<32>() else {
            panic!("invalid fixture profile key width");
        };
        [*first, *second]
    })
}

pub(crate) fn profile_recipient_seed(
    profile: &crate::LocalProfile,
) -> zeroize::Zeroizing<[u8; 32]> {
    let directory = tempfile::tempdir().unwrap();
    profile
        .proc_native_enrollment(directory.path())
        .unwrap()
        .credentials([17; 16])
        .unwrap()
        .recipient_seed
}

pub(crate) fn open_device(
    native: &NativeSiphon,
    directory: &Path,
    scope: Volume,
    access: VolumeReadAccess<'_>,
    seed: &[u8; 32],
    transport: Loopback,
) -> (Rc<Engine>, NativeVolumeStore) {
    let engine = Rc::new(native.open(directory).unwrap());
    let mut store = NativeVolumeStore::new(engine.clone()).unwrap();
    store
        .enroll_hub_writer(
            scope.spec(StoreHostId(access.authority)),
            access,
            seed,
            transport,
        )
        .unwrap();
    (engine, store)
}

pub(crate) struct LocalHub(Child);

impl Drop for LocalHub {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub(crate) async fn serve_hub(
    root: &Path,
    authority: StoreHostId,
    roster: &Path,
) -> (LocalHub, SocketAddr) {
    let binary = std::env::var_os("SIPHON_HUB_TEST_BINARY")
        .expect("set SIPHON_HUB_TEST_BINARY to the built siphon-hub-service");
    let log = root.join("hub.log");
    let mut hub = LocalHub(
        Command::new(binary)
            .arg("--pack")
            .arg(root)
            .arg("--roster")
            .arg(roster)
            .arg("--authority")
            .arg(hex::encode(authority.0))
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
            .stderr(fs::File::create(&log).unwrap())
            .spawn()
            .unwrap(),
    );
    let address = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let output = fs::read_to_string(&log).unwrap();
            if let Some(address) = output.split_inclusive('\n').find_map(|line| {
                line.strip_suffix('\n')?
                    .strip_prefix("Siphon sync hub listening on ")
            }) {
                let address: SocketAddr = address.parse().unwrap();
                assert!(address.ip().is_loopback());
                return address;
            }
            assert!(hub.0.try_wait().unwrap().is_none(), "{output}");
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the Hub did not open its loopback listener");
    (hub, address)
}

// This transport is scoped to the test-owned Hub process.
pub(crate) struct Loopback {
    stream: TcpStream,
    online: Option<Arc<AtomicBool>>,
}

impl Loopback {
    pub(crate) fn connect(
        address: SocketAddr,
        online: Option<Arc<AtomicBool>>,
    ) -> io::Result<Self> {
        let timeout = Duration::from_secs(2);
        let stream = TcpStream::connect_timeout(&address, timeout)?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        stream.set_nodelay(true)?;
        Ok(Self { stream, online })
    }
}

impl AuthenticatedHubTransport for Loopback {
    fn exchange(&mut self, request: &[u8]) -> io::Result<Vec<u8>> {
        if self
            .online
            .as_ref()
            .is_some_and(|online| !online.load(Ordering::SeqCst))
        {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "mobile is offline",
            ));
        }
        let size = u32::try_from(request.len()).map_err(io::Error::other)?;
        self.stream.write_all(&size.to_be_bytes())?;
        self.stream.write_all(request)?;
        let mut size = [0; 4];
        self.stream.read_exact(&mut size)?;
        let size = u32::from_be_bytes(size) as usize;
        if size > 34 * 1024 * 1024 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid Hub frame size",
            ));
        }
        let mut reply = vec![0; size];
        self.stream.read_exact(&mut reply)?;
        Ok(reply)
    }
}

/// Run fixtures that combine resident futures and the native engine outside the
/// default two-megabyte libtest worker stack. Production runtime stacks are unchanged.
pub(crate) fn run_native_fixture<F>(fixture: impl FnOnce() -> F + Send + 'static)
where
    F: std::future::Future<Output = ()> + 'static,
{
    std::thread::Builder::new()
        .stack_size(12 * 1024 * 1024)
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(tokio::task::LocalSet::new().run_until(Box::pin(fixture())));
        })
        .unwrap()
        .join()
        .unwrap();
}
