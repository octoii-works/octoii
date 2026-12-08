use octoii_storage::codec::{
    RecordFamily, VersionedRecord, decode_record, encode_record, families,
};
use std::{
    collections::BTreeMap,
    fs, io,
    ops::Bound,
    path::{Path, PathBuf},
};

use ed25519_dalek::SigningKey;
use octoii_core::WorkspaceId;
use octoii_exec_proto::frame::ManagedState;

use crate::store::dispatch_log::DispatchLog;
use serde::{Deserialize, Serialize};

use crate::{
    peer_mesh::protocol::{ExecAuthority, ExecExit, ExecTarget, OriginFence},
    store::{ExecReplicasHandle, files},
};

const LIMIT: usize = super::drivers::remote_receiver::MAX_SCOPES
    * super::drivers::remote_receiver::MAX_RECORDS.get();
const MAX_RECORD: usize = 1024;
const PER_TICK: usize = 16;

pub(super) struct ExecExits {
    root: PathBuf,
    journals: PathBuf,
    signer: SigningKey,
    pending: BTreeMap<[u8; 16], PendingExit>,
    after: Option<[u8; 16]>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
struct PendingExit {
    target: ExecTarget,
    authority: ExecAuthority,
    exit: Option<ExecExit>,
    published: bool,
}

impl VersionedRecord for PendingExit {
    const FAMILY: RecordFamily = families::PENDING_EXIT;
}

impl ExecExits {
    pub(super) fn workspace_has_unresolved(&self, workspace: WorkspaceId) -> io::Result<bool> {
        for (id, record) in &self.pending {
            let target = record.target;
            if target.workspace != workspace || record.exit.is_some() {
                continue;
            }
            let receipt = DispatchLog::read_receipt(
                &self.journals,
                target.volume,
                target.workspace.0,
                target.checkout_generation,
                *id,
            )
            .map_err(io::Error::other)?;
            if receipt.is_some_and(|receipt| {
                matches!(
                    receipt.status.state,
                    ManagedState::Interrupted
                        | ManagedState::Running(_)
                        | ManagedState::Orphaned(_)
                )
            }) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) fn open(profile: &Path, signer: SigningKey) -> io::Result<Self> {
        let mut queue = Self {
            root: profile.join("exec-exits"),
            journals: profile.join("exec-dispatches"),
            signer,
            pending: BTreeMap::new(),
            after: None,
        };
        if !queue.root.try_exists()? {
            return Ok(queue);
        }
        files::private_directory(&queue.root)?;
        for entry in fs::read_dir(&queue.root)? {
            let path = entry?.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("exit") {
                continue;
            }
            let record = read_record(&path)?.ok_or_else(invalid_record)?;
            let id = record
                .target
                .effect_key(record.authority.lease_epoch)
                .effect_id;
            if queue.path(id) != path || !queue.valid(record) || queue.pending.len() == LIMIT {
                return Err(invalid_record());
            }
            if !record.published {
                queue.pending.insert(id, record);
            }
        }
        Ok(queue)
    }

    pub(super) fn register(&mut self, fence: OriginFence) -> io::Result<()> {
        let key = fence.target.effect_key(fence.authority.lease_epoch);
        files::private_directory(&self.root)?;
        let path = self.path(key.effect_id);
        if let Some(previous) = read_record(&path)? {
            if previous.target == fence.target
                && previous.authority == fence.authority
                && self.valid(previous)
            {
                return Ok(());
            }
            return Err(invalid_record());
        }
        if self.pending.len() == LIMIT {
            return Err(io::Error::other("pending exec exits are at capacity"));
        }
        let record = PendingExit {
            target: fence.target,
            authority: fence.authority,
            exit: None,
            published: false,
        };
        write_record(&path, record)?;
        self.pending.insert(key.effect_id, record);
        Ok(())
    }

    pub(super) async fn reconcile(&mut self, store: &ExecReplicasHandle, now_ms: u64) {
        let start = self.after.map_or(Bound::Unbounded, Bound::Excluded);
        let ids: Vec<_> = self
            .pending
            .range((start, Bound::Unbounded))
            .take(PER_TICK)
            .map(|(id, _)| *id)
            .collect();
        self.after = ids.last().copied();
        for id in ids {
            if let Err(error) = self.publish(store, id, now_ms).await {
                tracing::debug!(%error, "could not publish durable remote Proc exit");
            }
        }
    }

    async fn publish(
        &mut self,
        store: &ExecReplicasHandle,
        id: [u8; 16],
        now_ms: u64,
    ) -> io::Result<()> {
        let mut record = self.pending[&id];
        let path = self.path(id);
        let exit = if let Some(exit) = record.exit {
            exit
        } else {
            let target = record.target;
            let Some(receipt) = DispatchLog::read_receipt(
                &self.journals,
                target.volume,
                target.workspace.0,
                target.checkout_generation,
                id,
            )
            .map_err(io::Error::other)?
            else {
                return Ok(());
            };
            if receipt.key != target.effect_key(record.authority.lease_epoch) {
                return Err(invalid_record());
            }
            let ManagedState::Exited { exit, .. } = receipt.status.state else {
                return Ok(());
            };
            let exit = ExecExit {
                target,
                authority: record.authority,
                action_digest: receipt.action_digest,
                observed_ms: now_ms,
                code: exit.code,
                signal: exit.signal,
            };
            // Freeze the exact detached intention and its original timestamp
            // before any submission so retries remain byte-identical.
            record.exit = Some(exit);
            write_record(&path, record)?;
            self.pending.insert(id, record);
            exit
        };
        let payload = exit.sign(&self.signer).map_err(io::Error::other)?;
        store
            .publish_exec_exit(exit, payload)
            .await
            .map_err(io::Error::other)?;
        record.published = true;
        write_record(&path, record)?;
        self.pending.remove(&id);
        Ok(())
    }

    fn path(&self, id: [u8; 16]) -> PathBuf {
        self.root.join(format!("{}.exit", hex::encode(id)))
    }

    fn valid(&self, record: PendingExit) -> bool {
        record
            .target
            .executor
            .matches_verifying_key(&self.signer.verifying_key())
            && (!record.published || record.exit.is_some())
            && record.exit.is_none_or(|exit| {
                exit.target == record.target && exit.authority == record.authority
            })
    }
}

fn read_record(path: &Path) -> io::Result<Option<PendingExit>> {
    let Some(bytes) = files::read(path, MAX_RECORD)? else {
        return Ok(None);
    };
    decode_record(&bytes).map(Some).map_err(io::Error::other)
}

fn write_record(path: &Path, record: PendingExit) -> io::Result<()> {
    files::publish(path, &encode_record(&record).map_err(io::Error::other)?)
}

fn invalid_record() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid remote Proc exit record",
    )
}
