//! Executor-local durable reservations. A checkout change cannot forget an
//! unresolved launch or reuse a previously assigned dispatch identity.
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    num::NonZeroUsize,
    path::{Path, PathBuf},
};

use bytes::Bytes;
use serde::{Deserialize, Serialize};

use crate::{PtySize, Result, SandboxError};

use super::{
    LaunchMode, ManagedExecJournal, ManagedExecRecord, ManagedState, RemoteEffectKey, RemoteFrame,
    RemoteResponse,
};

const MAX_RECORD_SIZE: u64 = 1024;
const VERSION: u32 = 1;

pub struct DispatchLog {
    scope: [u8; 16],
    workspace: [u8; 16],
    generation: u64,
    directory: PathBuf,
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
    version: u32,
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

impl DispatchLog {
    pub fn open(
        root: &Path,
        scope: [u8; 16],
        workspace: [u8; 16],
        generation: u64,
        capacity: NonZeroUsize,
    ) -> Result<Self> {
        let directory = root.join(hex::encode(scope));
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&directory)?;
        if !directory.symlink_metadata()?.is_dir() {
            return Err(SandboxError::Invalid(
                "dispatch journal path is not a directory",
            ));
        }
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(directory.join("writer.lock"))?;
        lock.try_lock().map_err(io::Error::from)?;
        let lock = WriterLock(lock);
        File::open(root)?.sync_all()?;
        let mut records = BTreeMap::new();
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("receipt") {
                continue;
            }
            if records.len() >= capacity.get() {
                return Err(SandboxError::Overflow);
            }
            if !entry.file_type()?.is_file() {
                return Err(SandboxError::Invalid(
                    "dispatch receipt must be a real file",
                ));
            }
            let receipt = read_receipt(File::open(&path)?)?;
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
        let path = root
            .join(hex::encode(scope))
            .join(format!("{}.receipt", hex::encode(dispatch_id)));
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let receipt = read_receipt(file)?;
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
            version: VERSION,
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
        let data = postcard::to_stdvec(&receipt).map_err(io::Error::other)?;
        if data.len() as u64 > MAX_RECORD_SIZE {
            return Err(SandboxError::Overflow);
        }
        let mut pending = tempfile::NamedTempFile::new_in(&self.directory)?;
        pending.write_all(&data)?;
        pending.as_file().sync_all()?;
        pending
            .persist(self.directory.join(format!("{}.receipt", hex::encode(id))))
            .map_err(|error| error.error)?;
        // After rename, retain the reservation even if the directory fsync fails.
        self.records.insert(id, *record);
        File::open(&self.directory)?.sync_all()?;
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

fn read_receipt(file: File) -> Result<Receipt> {
    let mut bytes = Vec::new();
    file.take(MAX_RECORD_SIZE + 1).read_to_end(&mut bytes)?;
    decode(&bytes)
}

fn decode(bytes: &[u8]) -> Result<Receipt> {
    if bytes.len() as u64 > MAX_RECORD_SIZE {
        return Err(SandboxError::Overflow);
    }
    let (value, rest) = postcard::take_from_bytes::<Receipt>(bytes).map_err(io::Error::other)?;
    if value.version != VERSION || !rest.is_empty() {
        return Err(SandboxError::Invalid("invalid dispatch receipt format"));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::{ManagedStatus, OutputWatermarks};

    #[cfg(unix)]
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
}
