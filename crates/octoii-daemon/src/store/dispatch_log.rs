//! Executor-local durable reservations. A checkout change cannot forget an
//! unresolved launch or reuse a previously assigned dispatch identity.
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fs::{File, Metadata},
    io::{self, Write},
    num::NonZeroUsize,
    os::{
        fd::AsFd,
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::Path,
};

use bytes::Bytes;
use nix::unistd::geteuid;
use octoii_exec_proto::{
    frame::{LaunchMode, ManagedState, RemoteEffectKey, RemoteFrame, RemoteResponse},
    managed::{ManagedExecJournal, ManagedExecRecord},
};
use octoii_sandbox::{PtySize, Result, SandboxError, fs::read_regular_bounded_checked};
use octoii_storage::codec::{
    RecordFamily, VersionedRecord, decode_record, encode_record, families,
};
use rustix::{
    fs::{AtFlags, Dir, Mode, OFlags, mkdirat, open, openat, renameat, unlinkat},
    io::Errno,
};
use serde::{Deserialize, Serialize};

const MAX_RECORD_SIZE: usize = 1024;
const DIRECTORY_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const PRIVATE_FILE: Mode = Mode::RUSR.union(Mode::WUSR);

pub(crate) struct DispatchLog {
    scope: [u8; 16],
    workspace: [u8; 16],
    generation: u64,
    directory: File,
    capacity: NonZeroUsize,
    records: BTreeMap<[u8; 16], ManagedExecRecord>,
    _lock: WriterLock,
}

struct WriterLock(File);

impl Drop for WriterLock {
    fn drop(&mut self) {
        // A concurrently forked child can hold this file description until exec.
        // Release ownership immediately, including after a failed journal open.
        let _ = self.0.unlock();
    }
}

#[derive(Serialize, Deserialize)]
struct Receipt {
    scope: [u8; 16],
    workspace: [u8; 16],
    generation: u64,
    dispatch_id: [u8; 16],
    idempotency_key: [u8; 16],
    fencing_epoch: u64,
    digest: [u8; 32],
    terminal: Option<(u16, u16)>,
    status: Vec<u8>,
}

impl VersionedRecord for Receipt {
    const FAMILY: RecordFamily = families::DISPATCH_RECEIPT;
}

impl DispatchLog {
    pub fn open(
        root: &Path,
        scope: [u8; 16],
        workspace: [u8; 16],
        generation: u64,
        capacity: NonZeroUsize,
    ) -> Result<Self> {
        let root = File::from(open(root, DIRECTORY_FLAGS, Mode::empty()).map_err(io::Error::from)?);
        let name = hex::encode(scope);
        match mkdirat(&root, name.as_str(), PRIVATE_FILE | Mode::XUSR) {
            Ok(()) | Err(Errno::EXIST) => {}
            Err(error) => return Err(io::Error::from(error).into()),
        }
        let directory = scope_directory(&root, &name)?;
        let flags =
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let lock = File::from(
            openat(&directory, "writer.lock", flags, PRIVATE_FILE).map_err(io::Error::from)?,
        );
        check_private_record(&lock.metadata()?)?;
        lock.try_lock().map_err(io::Error::from)?;
        let lock = WriterLock(lock);
        root.sync_all()?;
        let mut records = BTreeMap::new();
        for entry in Dir::read_from(&directory).map_err(io::Error::from)? {
            let entry = entry.map_err(io::Error::from)?;
            let path = Path::new(OsStr::from_bytes(entry.file_name().to_bytes()));
            if path.extension().and_then(|ext| ext.to_str()) != Some("receipt") {
                continue;
            }
            if records.len() >= capacity.get() {
                return Err(SandboxError::Overflow);
            }
            let receipt = read_receipt(&directory, path)?;
            if receipt.scope != scope || receipt.workspace != workspace {
                return Err(SandboxError::Invalid(
                    "dispatch journal belongs to another scope or workspace",
                ));
            }
            if path.file_stem().and_then(|stem| stem.to_str())
                != Some(hex::encode(receipt.dispatch_id).as_str())
            {
                return Err(SandboxError::Invalid(
                    "dispatch receipt key does not match its filename",
                ));
            }
            let recorded_generation = receipt.generation;
            let record = receipt.into_record()?;
            if recorded_generation > generation
                || (recorded_generation != generation
                    && matches!(
                        record.status.state,
                        ManagedState::Interrupted
                            | ManagedState::Running(_)
                            | ManagedState::Orphaned(_)
                    ))
            {
                return Err(SandboxError::Invalid(
                    "checkout change is fenced by another generation's dispatch",
                ));
            }
            records.insert(record.key.effect_id, record);
        }
        Ok(Self {
            scope,
            workspace,
            generation,
            directory,
            capacity,
            records,
            _lock: lock,
        })
    }

    pub fn records(&self) -> impl Iterator<Item = ManagedExecRecord> + '_ {
        self.records.values().copied()
    }

    /// Read the atomically published receipt for an exact checkout and effect.
    /// The host may use this to resume delivery after restarting the executor.
    pub fn read_receipt(
        root: &Path,
        scope: [u8; 16],
        workspace: [u8; 16],
        generation: u64,
        dispatch_id: [u8; 16],
    ) -> Result<Option<ManagedExecRecord>> {
        let receipt = match (|| {
            let root =
                File::from(open(root, DIRECTORY_FLAGS, Mode::empty()).map_err(io::Error::from)?);
            let directory = scope_directory(&root, &hex::encode(scope))?;
            let name = receipt_name(dispatch_id);
            read_receipt(&directory, Path::new(&name))
        })() {
            Ok(receipt) => receipt,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if receipt.scope != scope
            || receipt.workspace != workspace
            || receipt.generation != generation
            || receipt.dispatch_id != dispatch_id
        {
            return Err(SandboxError::Invalid("dispatch receipt coordinates differ"));
        }
        receipt.into_record().map(Some)
    }
}

impl ManagedExecJournal for DispatchLog {
    fn persist(&mut self, record: &ManagedExecRecord) -> Result<()> {
        if record.key.scope_id != self.scope {
            return Err(SandboxError::Invalid(
                "dispatch is outside the journal scope",
            ));
        }
        let id = record.key.effect_id;
        if let Some(prior) = self.records.get(&id) {
            if prior.key != record.key
                || prior.action_digest != record.action_digest
                || prior.mode != record.mode
            {
                return Err(SandboxError::Invalid(
                    "dispatch ID is already bound to another action",
                ));
            }
        } else if self.records.len() >= self.capacity.get() {
            return Err(SandboxError::Overflow);
        }
        let status = RemoteFrame::Response {
            id: 0,
            response: RemoteResponse::Managed(record.status),
        }
        .encode()?;
        let receipt = Receipt {
            scope: self.scope,
            workspace: self.workspace,
            generation: self.generation,
            dispatch_id: id,
            idempotency_key: record.key.idempotency_key,
            fencing_epoch: record.key.fencing_epoch,
            digest: record.action_digest,
            terminal: match record.mode {
                LaunchMode::Pipes => None,
                LaunchMode::Pty(size) => Some((size.rows, size.cols)),
            },
            status: status.to_vec(),
        };
        let data = encode_record(&receipt).map_err(io::Error::other)?;
        if data.len() > MAX_RECORD_SIZE {
            return Err(SandboxError::Overflow);
        }
        publish_receipt(&self.directory, &receipt_name(id), &data)?;
        // After rename, retain the reservation even if the directory fsync fails.
        self.records.insert(id, *record);
        self.directory.sync_all()?;
        Ok(())
    }
}

impl Receipt {
    fn into_record(self) -> Result<ManagedExecRecord> {
        let RemoteFrame::Response {
            id: 0,
            response: RemoteResponse::Managed(status),
        } = RemoteFrame::decode(Bytes::from(self.status))?
        else {
            return Err(SandboxError::Invalid("invalid dispatch receipt status"));
        };
        let mode = match self.terminal {
            Some((rows, cols)) => LaunchMode::Pty(PtySize { rows, cols }),
            None => LaunchMode::Pipes,
        };
        Ok(ManagedExecRecord {
            key: RemoteEffectKey {
                scope_id: self.scope,
                effect_id: self.dispatch_id,
                idempotency_key: self.idempotency_key,
                fencing_epoch: self.fencing_epoch,
            },
            action_digest: self.digest,
            mode,
            status,
        })
    }
}

fn scope_directory(root: &File, name: &str) -> io::Result<File> {
    let directory = File::from(openat(root, name, DIRECTORY_FLAGS, Mode::empty())?);
    let metadata = directory.metadata()?;
    if metadata.uid() != geteuid().as_raw() || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "dispatch scope directory must be private to the daemon user",
        ));
    }
    Ok(directory)
}

fn check_private_record(metadata: &Metadata) -> io::Result<()> {
    if !metadata.is_file()
        || metadata.uid() != geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
        || metadata.nlink() != 1
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "dispatch journal record must be a private regular file without hard links",
        ));
    }
    Ok(())
}

fn receipt_name(dispatch_id: [u8; 16]) -> String {
    format!("{}.receipt", hex::encode(dispatch_id))
}

fn read_receipt(directory: &File, path: &Path) -> io::Result<Receipt> {
    let bytes = read_regular_bounded_checked(
        directory.as_fd(),
        path,
        MAX_RECORD_SIZE,
        check_private_record,
    )?;
    decode_record(&bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn publish_receipt(directory: &File, name: &str, bytes: &[u8]) -> io::Result<()> {
    let pending = format!(".receipt-{}", hex::encode(rand::random::<[u8; 16]>()));
    let flags = OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC;
    let mut file = File::from(openat(directory, pending.as_str(), flags, PRIVATE_FILE)?);
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        renameat(directory, pending.as_str(), directory, name)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = unlinkat(directory, pending.as_str(), AtFlags::empty());
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_exec_proto::{
        frame::{
            ManagedLaunch, ManagedStatus, OutputWatermarks, RemoteError, RemoteRequest,
            managed_action_digest,
        },
        local::LocalManagedExecutor,
        managed::{
            AuthenticatedExecSession, ManagedExecConfig, ManagedExecServer, RemoteExecConnection,
            StartAuthorization,
        },
    };
    use octoii_sandbox::{CommandSpec, PathPolicy, PlatformSandbox};

    const SCOPE: [u8; 16] = [4; 16];
    const KEY: RemoteEffectKey = RemoteEffectKey {
        scope_id: SCOPE,
        effect_id: [8; 16],
        idempotency_key: [11; 16],
        fencing_epoch: 3,
    };

    fn config() -> ManagedExecConfig {
        ManagedExecConfig {
            scope_id: SCOPE,
            fencing_epoch: KEY.fencing_epoch,
            max_records: NonZeroUsize::new(8).unwrap(),
            output_capacity: NonZeroUsize::new(64).unwrap(),
        }
    }

    fn command() -> CommandSpec {
        CommandSpec {
            program: "/bin/sleep".into(),
            args: vec!["30".into()],
            env: BTreeMap::new(),
            cwd: None,
        }
    }

    fn launch() -> ManagedLaunch {
        ManagedLaunch::pipes(command())
    }

    struct ExplicitAuthorization;

    impl StartAuthorization for ExplicitAuthorization {
        fn authorize(
            &mut self,
            _key: &RemoteEffectKey,
            _action_digest: [u8; 32],
            encoded_approval: &[u8],
            _trusted_now_ms: u64,
        ) -> std::result::Result<(), RemoteError> {
            if encoded_approval == b"test-only approval" {
                Ok(())
            } else {
                Err(RemoteError::Unauthorized)
            }
        }
    }

    type Server = ManagedExecServer<LocalManagedExecutor, ExplicitAuthorization, DispatchLog>;

    struct Loopback<'a> {
        server: &'a mut Server,
        connection: RemoteExecConnection,
    }

    impl Loopback<'_> {
        async fn exchange(
            &mut self,
            request: RemoteRequest,
        ) -> std::result::Result<RemoteResponse, RemoteError> {
            let frame = RemoteFrame::Request { id: 1, request }.encode().unwrap();
            let reply = self
                .server
                .receive(&mut self.connection, frame, 1)
                .await
                .unwrap();
            let RemoteFrame::Response { id: 1, response } = RemoteFrame::decode(reply).unwrap()
            else {
                panic!("expected matching reply");
            };
            match response {
                RemoteResponse::Error(error) => Err(error),
                response => Ok(response),
            }
        }

        async fn start(
            &mut self,
            key: RemoteEffectKey,
            launch: ManagedLaunch,
            approval: Bytes,
        ) -> ManagedStatus {
            self.status(RemoteRequest::StartManaged {
                key,
                launch,
                approval,
            })
            .await
        }

        async fn status(&mut self, request: RemoteRequest) -> ManagedStatus {
            let RemoteResponse::Managed(status) = self.exchange(request).await.unwrap() else {
                panic!("expected managed status");
            };
            status
        }
    }

    fn client(server: &mut Server, fencing_epoch: u64) -> Loopback<'_> {
        Loopback {
            server,
            connection: RemoteExecConnection::new(AuthenticatedExecSession {
                scope_id: SCOPE,
                fencing_epoch,
            }),
        }
    }

    #[tokio::test]
    async fn current_epoch_stop_preserves_the_exact_exit_and_leaves_other_processes_running() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let workspace = [1; 16];
        let executor = LocalManagedExecutor::new(
            PathPolicy::new([root.clone()]).unwrap(),
            PlatformSandbox::None,
        );
        let log = DispatchLog::open(&root, SCOPE, workspace, 1, config().max_records).unwrap();
        let mut server = ManagedExecServer::new(config(), executor, ExplicitAuthorization, log);
        let terminal_key = RemoteEffectKey {
            effect_id: [19; 16],
            idempotency_key: [20; 16],
            ..KEY
        };
        let terminal = ManagedLaunch::pty(command(), PtySize { rows: 24, cols: 80 });
        let pipe_digest = managed_action_digest(&KEY, &launch()).unwrap();
        let terminal_digest = managed_action_digest(&terminal_key, &terminal).unwrap();
        let mut before = client(&mut server, KEY.fencing_epoch);
        let approval = Bytes::from_static(b"test-only approval");
        let pipe_before = before.start(KEY, launch(), approval.clone()).await;
        let terminal_before = before.start(terminal_key, terminal, approval).await;
        let ManagedState::Running(pipe_identity) = pipe_before.state else {
            panic!("expected running pipe process");
        };
        let ManagedState::Running(terminal_identity) = terminal_before.state else {
            panic!("expected running terminal process");
        };

        let next_epoch = KEY.fencing_epoch + 1;
        server.fence_epoch(next_epoch).unwrap();
        let mut stale = client(&mut server, KEY.fencing_epoch);
        assert_eq!(
            stale
                .exchange(RemoteRequest::Stop {
                    key: KEY,
                    action_digest: pipe_digest,
                })
                .await,
            Err(RemoteError::Fenced {
                current_epoch: next_epoch,
            }),
        );
        let mut current = client(&mut server, next_epoch);
        let pipe_stop = RemoteRequest::Stop {
            key: KEY,
            action_digest: pipe_digest,
        };
        assert_eq!(
            current
                .exchange(RemoteRequest::Stop {
                    key: KEY,
                    action_digest: terminal_digest,
                })
                .await,
            Err(RemoteError::IdentityConflict),
        );
        let first = current.exchange(pipe_stop.clone()).await.unwrap();
        let RemoteResponse::Managed(pipe_exit) = first else {
            panic!("expected exact exit receipt")
        };
        assert!(
            matches!(pipe_exit.state, ManagedState::Exited { process, exit } if process == pipe_identity && exit.signal.is_some())
        );
        assert_eq!(current.exchange(pipe_stop).await.unwrap(), first);
        assert_eq!(
            current
                .status(RemoteRequest::Poll { key: terminal_key })
                .await,
            terminal_before
        );
        let RemoteResponse::Managed(terminal_exit) = current
            .exchange(RemoteRequest::Stop {
                key: terminal_key,
                action_digest: terminal_digest,
            })
            .await
            .unwrap()
        else {
            panic!("expected terminal exit receipt")
        };
        assert!(
            matches!(terminal_exit.state, ManagedState::Exited { process, exit } if process == terminal_identity && exit.signal.is_some())
        );
        for (key, status) in [(KEY, pipe_exit), (terminal_key, terminal_exit)] {
            let receipt = DispatchLog::read_receipt(&root, SCOPE, workspace, 1, key.effect_id)
                .unwrap()
                .unwrap();
            assert_eq!(receipt.key, key);
            assert_eq!(receipt.status, status);
        }
    }

    #[test]
    fn writer_unlocks_even_with_another_descriptor_for_the_same_file() {
        let directory = tempfile::tempdir().unwrap();
        let scope = [1; 16];
        let workspace = [2; 16];
        let capacity = NonZeroUsize::MIN;
        let journal = DispatchLog::open(directory.path(), scope, workspace, 1, capacity).unwrap();
        let inherited = journal._lock.0.try_clone().unwrap();

        assert!(matches!(
            DispatchLog::open(directory.path(), scope, workspace, 1, capacity),
            Err(SandboxError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock
        ));
        drop(journal);
        let reopened = DispatchLog::open(directory.path(), scope, workspace, 1, capacity).unwrap();
        drop(inherited);
        assert!(matches!(
            DispatchLog::open(directory.path(), scope, workspace, 1, capacity),
            Err(SandboxError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock
        ));
        drop(reopened);
    }

    #[test]
    fn durable_reservation_survives_restart_and_fences_new_checkout() {
        let directory = tempfile::tempdir().unwrap();
        let scope = [1; 16];
        let workspace = [2; 16];
        let mut record = ManagedExecRecord {
            key: RemoteEffectKey {
                scope_id: scope,
                effect_id: [3; 16],
                idempotency_key: [4; 16],
                fencing_epoch: 1,
            },
            action_digest: [5; 32],
            mode: LaunchMode::Pipes,
            status: ManagedStatus {
                state: ManagedState::Interrupted,
                output: OutputWatermarks::default(),
            },
        };
        let capacity = NonZeroUsize::new(4).unwrap();
        let mut log = DispatchLog::open(directory.path(), scope, workspace, 1, capacity).unwrap();
        log.persist(&record).unwrap();
        assert!(DispatchLog::open(directory.path(), scope, workspace, 1, capacity).is_err());
        drop(log);
        assert!(matches!(
            DispatchLog::open(directory.path(), scope, workspace, 2, capacity),
            Err(SandboxError::Invalid(
                "checkout change is fenced by another generation's dispatch"
            ))
        ));
        let mut log = DispatchLog::open(directory.path(), scope, workspace, 1, capacity).unwrap();
        assert_eq!(log.records().collect::<Vec<_>>(), [record]);
        let mut conflict = record;
        conflict.action_digest = [6; 32];
        assert!(log.persist(&conflict).is_err());
        record.status.state = ManagedState::Abandoned;
        log.persist(&record).unwrap();
        drop(log);
        assert_eq!(
            DispatchLog::open(directory.path(), scope, workspace, 2, capacity)
                .unwrap()
                .records()
                .collect::<Vec<_>>(),
            [record]
        );
    }

    #[test]
    fn receipt_read_requires_a_confined_current_record() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = [2; 16];
        let record = ManagedExecRecord {
            key: KEY,
            action_digest: [5; 32],
            mode: LaunchMode::Pipes,
            status: ManagedStatus {
                state: ManagedState::Interrupted,
                output: OutputWatermarks::default(),
            },
        };
        let mut log =
            DispatchLog::open(dir.path(), SCOPE, workspace, 1, NonZeroUsize::MIN).unwrap();
        log.persist(&record).unwrap();
        drop(log);

        let path = dir
            .path()
            .join(hex::encode(SCOPE))
            .join(receipt_name(KEY.effect_id));
        let mut encoded = std::fs::read(&path).unwrap();
        assert_eq!(&encoded[..6], b"O1\x00\x1e\x00\x01");
        let read = || DispatchLog::read_receipt(dir.path(), SCOPE, workspace, 1, KEY.effect_id);
        assert_eq!(read().unwrap(), Some(record));
        std::fs::write(&path, &encoded[..5]).unwrap();
        assert!(
            matches!(read(), Err(SandboxError::Io(error)) if error.kind() == io::ErrorKind::InvalidData)
        );
        encoded.push(0);
        std::fs::write(&path, &encoded).unwrap();
        assert!(
            matches!(read(), Err(SandboxError::Io(error)) if error.kind() == io::ErrorKind::InvalidData)
        );

        let outside = dir.path().join("outside");
        std::fs::rename(&path, &outside).unwrap();
        std::os::unix::fs::symlink(&outside, &path).unwrap();
        assert!(
            matches!(read(), Err(SandboxError::Io(error)) if error.kind() == io::ErrorKind::PermissionDenied)
        );
    }
}
