use std::rc::Rc;

use async_trait::async_trait;
use bytes::Bytes;
use octoii_core::agent::{ThreadEvent, read_timeline_entry, read_timeline_tail};
use octoii_core::extension::LocalFuture;
use octoii_ext_std::{Error, Result, ToolReadView, ToolStorage};
use octoii_storage::{BlobRef, StagedBlob, VolumeId};
use serde_json::{Value, json};
use siphon_db::{BlobCap, BlobStore, Scope, ScopeSnapshot, WorkPool};
use siphon_store::{
    AuthVerifier, ChunkCap, ChunkStore, Durability, RefStore, ScopeId, ScopeKeyResolver,
};

pub(crate) type BlobLoader = dyn Fn(BlobCap, u64, usize) -> LocalFuture<'static, Bytes>;

pub(crate) struct ToolScope<C, R, A, K, W> {
    pub(crate) scope: Rc<Scope<C, R, A, K, W>>,
    pub(crate) load: Option<Rc<BlobLoader>>,
}

#[async_trait(?Send)]
impl<C, R, A, K, W> ToolStorage for ToolScope<C, R, A, K, W>
where
    C: ChunkStore,
    R: RefStore,
    A: AuthVerifier,
    K: ScopeKeyResolver,
    W: WorkPool,
{
    fn scope_id(&self) -> ScopeId {
        self.scope.id()
    }

    async fn snapshot(&self) -> Result<Box<dyn ToolReadView + '_>> {
        let snapshot = self
            .scope
            .reader()
            .snapshot()
            .await
            .map_err(Error::external)?;
        Ok(Box::new(ToolSnapshot {
            storage: self,
            snapshot,
        }))
    }
}

struct ToolSnapshot<'a, C, R, A, K, W> {
    storage: &'a ToolScope<C, R, A, K, W>,
    snapshot: ScopeSnapshot,
}

#[async_trait(?Send)]
impl<C, R, A, K, W> ToolReadView for ToolSnapshot<'_, C, R, A, K, W>
where
    C: ChunkStore,
    R: RefStore,
    A: AuthVerifier,
    K: ScopeKeyResolver,
    W: WorkPool,
{
    async fn get(&self, key: &[u8]) -> Result<Option<Bytes>> {
        let value = self
            .storage
            .scope
            .reader()
            .get(&self.snapshot, key)
            .await
            .map_err(Error::external)?;
        Ok(value.map(Bytes::from_owner))
    }

    async fn thread_event(&self, seq: u64) -> Result<Option<ThreadEvent>> {
        let key = octoii_core::schema::event_key(seq);
        if let Some(row) = self.get(&key).await? {
            return Ok(Some(octoii_core::schema::decode(&row)?));
        }
        read_timeline_entry(self.storage.scope.reader(), &self.snapshot, seq)
            .await
            .map_err(Error::external)
    }

    async fn timeline(&self, limit: usize) -> Result<Value> {
        let events = read_timeline_tail(self.storage.scope.reader(), &self.snapshot, limit)
            .await
            .map_err(Error::external)?;
        Ok(Value::Array(
            events
                .into_iter()
                .map(|(seq, event)| json!({ "seq": seq, "event": event }))
                .collect(),
        ))
    }

    async fn stage_blob(&self, bytes: &[u8]) -> Result<StagedBlob> {
        let blobs = BlobStore::new(self.storage.scope.reader().chunks(), self.snapshot.crypto());
        let (cap, pin) = blobs
            .write(bytes, Durability::FullSync)
            .await
            .map_err(Error::external)?
            .into_parts();
        let epoch = self.snapshot.head().map_or(0, |head| head.key_epoch);
        Ok(StagedBlob::from_pin(
            VolumeId(self.storage.scope.id().0),
            BlobRef::new(cap.0.id.0, cap.0.key.0, epoch, bytes.len() as u64),
            pin,
        ))
    }

    async fn load_blob(&self, blob: &ChunkCap, offset: u64, limit: usize) -> Result<Bytes> {
        let blob = BlobCap(blob.clone());
        if let Some(load) = &self.storage.load {
            return load(blob, offset, limit).await.map_err(Error::external);
        }
        let blobs = BlobStore::new(self.storage.scope.reader().chunks(), self.snapshot.crypto());
        blobs
            .read_range(&blob, offset, limit)
            .await
            .map_err(Error::external)
    }
}
