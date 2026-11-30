use std::{cell::RefCell, rc::Rc};

use async_trait::async_trait;
use bytes::Bytes;
use octoii_core::{
    agent::{ThreadEvent, ToolEffectOutput, ViewMutation},
    extension::LocalFuture,
    schema::decode,
    view::{DurableView, ViewPayload, ViewTarget},
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use siphon_db::{BlobCap, BlobStore, Scope, ScopeSnapshot, WorkPool};
use siphon_durable::{EffectId, ReadScopeCx};
use siphon_store::{
    AuthVerifier, ChunkPin, ChunkStore, Durability, RefStore, ScopeId, ScopeKeyResolver,
};

use crate::{Error, Result, tool_error};

pub type BlobLoader = dyn Fn(BlobCap, u64, usize) -> LocalFuture<'static, Bytes>;

#[async_trait(?Send)]
pub(crate) trait Storage {
    fn scope_id(&self) -> ScopeId;
    async fn snapshot(&self) -> Result<Box<dyn StorageSnapshot + '_>>;
}

#[async_trait(?Send)]
pub(crate) trait StorageSnapshot {
    async fn get(&self, key: &[u8]) -> Result<Option<siphon_db::Value>>;
    async fn thread_event(&self, seq: u64) -> Result<Option<ThreadEvent>>;
    async fn timeline(&self, limit: usize) -> Result<Value>;
    async fn save_blob(&self, bytes: &[u8]) -> Result<(BlobCap, ChunkPin)>;
    async fn load_blob(&self, blob: &BlobCap, offset: u64, limit: usize) -> Result<Bytes>;
}

impl dyn StorageSnapshot + '_ {
    pub(crate) async fn record<T: DeserializeOwned>(&self, key: &[u8]) -> Result<Option<T>> {
        self.get(key)
            .await?
            .map(|record| decode(record.as_ref()))
            .transpose()
            .map_err(Error::from)
    }
}

pub(crate) struct ScopeStorage<C, R, A, K, W> {
    pub scope: Rc<Scope<C, R, A, K, W>>,
    pub load: Option<Rc<BlobLoader>>,
}

#[async_trait(?Send)]
impl<C, R, A, K, W> Storage for ScopeStorage<C, R, A, K, W>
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

    async fn snapshot(&self) -> Result<Box<dyn StorageSnapshot + '_>> {
        let snapshot = self.scope.reader().snapshot().await?;
        Ok(Box::new(ScopeRead {
            storage: self,
            snapshot,
        }))
    }
}

struct ScopeRead<'a, C, R, A, K, W> {
    storage: &'a ScopeStorage<C, R, A, K, W>,
    snapshot: ScopeSnapshot,
}

#[async_trait(?Send)]
impl<C, R, A, K, W> StorageSnapshot for ScopeRead<'_, C, R, A, K, W>
where
    C: ChunkStore,
    R: RefStore,
    A: AuthVerifier,
    K: ScopeKeyResolver,
    W: WorkPool,
{
    async fn get(&self, key: &[u8]) -> Result<Option<siphon_db::Value>> {
        Ok(self.storage.scope.reader().get(&self.snapshot, key).await?)
    }

    async fn thread_event(&self, seq: u64) -> Result<Option<ThreadEvent>> {
        let key = octoii_core::schema::event_key(seq);
        if let Some(event) = self.get(&key).await? {
            return Ok(Some(decode(event.as_ref())?));
        }
        let events = ReadScopeCx::at(self.storage.scope.reader(), &self.snapshot)
            .read_events_range(seq..=seq)
            .await
            .map_err(Error::external)?;
        events
            .into_iter()
            .next()
            .map(|(_, raw)| decode(&raw))
            .transpose()
            .map_err(Error::from)
    }

    async fn timeline(&self, limit: usize) -> Result<Value> {
        let events = ReadScopeCx::at(self.storage.scope.reader(), &self.snapshot)
            .read_latest_events(limit)
            .await
            .map_err(Error::external)?;
        let events = events
            .into_iter()
            .map(|(seq, raw)| Ok(json!({ "seq": seq, "event": decode::<ThreadEvent>(&raw)? })))
            .collect::<Result<Vec<_>>>()?;
        Ok(Value::Array(events))
    }

    async fn save_blob(&self, bytes: &[u8]) -> Result<(BlobCap, ChunkPin)> {
        let blobs = BlobStore::new(self.storage.scope.reader().chunks(), self.snapshot.crypto());
        Ok(blobs.write(bytes, Durability::FullSync).await?.into_parts())
    }

    async fn load_blob(&self, blob: &BlobCap, offset: u64, limit: usize) -> Result<Bytes> {
        if let Some(load) = &self.storage.load {
            return load(blob.clone(), offset, limit)
                .await
                .map_err(Error::external);
        }
        let blobs = BlobStore::new(self.storage.scope.reader().chunks(), self.snapshot.crypto());
        Ok(blobs.read_range(blob, offset, limit).await?)
    }
}

/// Keeps blob pins alive until the durable engine has published the outputs.
pub struct BlobStager {
    storage: Rc<dyn Storage>,
    pending: RefCell<StagedBlobs>,
}

#[derive(Default)]
pub(crate) struct StagedBlobs {
    caps: Vec<BlobCap>,
    pins: ChunkPin,
}

impl StagedBlobs {
    pub(crate) fn retain(&mut self, cap: BlobCap, pin: ChunkPin) {
        self.caps.push(cap);
        self.pins.extend(pin);
    }
}

impl BlobStager {
    pub(crate) fn new(storage: Rc<dyn Storage>) -> Self {
        Self {
            storage,
            pending: RefCell::default(),
        }
    }

    pub(crate) fn retain(&self, staged: StagedBlobs) {
        let mut pending = self.pending.borrow_mut();
        pending.caps.extend(staged.caps);
        pending.pins.extend(staged.pins);
    }

    pub(crate) async fn save_blob(&self, bytes: &[u8]) -> Result<BlobCap> {
        let (cap, pin) = self.storage.snapshot().await?.save_blob(bytes).await?;
        self.pending.borrow_mut().retain(cap.clone(), pin);
        Ok(cap)
    }

    pub fn staged_blobs(&self) -> Vec<BlobCap> {
        self.pending.borrow().caps.clone()
    }

    /// Call after every effect in the batch reaches a durable publication boundary.
    pub fn release_published_blobs(&self) {
        self.pending.take();
    }

    pub async fn bound_output(&self, id: EffectId, output: &mut ToolEffectOutput) -> Result<()> {
        if let Err(error) = self.spill_result(id, output).await {
            output.script = None;
            output.is_error = true;
            output.result = json!({"error":error.to_string()});
        }
        if serde_json::to_vec(output)?.len() >= 48 * 1024 {
            let completed_ms = output.completed_ms;
            *output = tool_error(Error::invalid(
                "tool metadata exceeds the durable payload budget; split this request",
            ));
            output.completed_ms = completed_ms;
        }
        Ok(())
    }

    async fn spill_result(&self, id: EffectId, output: &mut ToolEffectOutput) -> Result<()> {
        let bytes = serde_json::to_vec(&output.result)?;
        if bytes.len() <= 16 * 1024 {
            return Ok(());
        }
        let (cap, pin) = self.storage.snapshot().await?.save_blob(&bytes).await?;
        self.pending.borrow_mut().retain(cap.clone(), pin);
        let artifact_id = format!("output-{}", hex::encode(id.0));
        let view_id = format!("view-{artifact_id}");
        let file = octoii_core::llm::FileRef {
            reference: format!("artifact:{artifact_id}/output.json"),
            media_type: "application/json".into(),
            filename: Some("output.json".into()),
        };
        let resource = octoii_core::llm::InputContent::ResourceLink {
            file,
            size: bytes.len() as u64,
        };
        output
            .artifacts
            .push(octoii_core::agent::ArtifactMutation::Put(
                octoii_core::view::ArtifactManifest {
                    id: artifact_id.clone(),
                    title: "Tool output".into(),
                    revision: 1,
                    files: [(
                        "output.json".into(),
                        octoii_core::view::ArtifactEntry {
                            media_type: "application/json".into(),
                            size: bytes.len() as u64,
                            blob: cap,
                        },
                    )]
                    .into(),
                },
            ));
        output.views.push(ViewMutation::Put(DurableView {
            id: view_id.clone(),
            title: "Tool output".into(),
            revision: 0,
            open: true,
            content: ViewPayload::Target(ViewTarget::Artifact {
                artifact_id: artifact_id.clone(),
                path: Some("output.json".into()),
            }),
        }));
        let serialized = std::str::from_utf8(&bytes).expect("serde JSON produces UTF-8");
        let preview = &serialized[..serialized.floor_char_boundary(512)];
        output.result = json!({
            "truncated": true,
            "artifact_id": artifact_id,
            "resource": resource,
            "view_id": view_id,
            "preview": preview,
            "notice": "Read the complete result from its artifact with a bounded offset and limit."
        });
        Ok(())
    }
}
