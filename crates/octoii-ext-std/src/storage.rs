use std::{cell::RefCell, rc::Rc};

use async_trait::async_trait;
use bytes::Bytes;
use octoii_core::proc_kernel::DispatchId;
use octoii_core::{
    schema::decode,
    tool_contract::{ThreadEvent, ToolEffectOutput, ViewMutation},
    view::{DurableView, ViewPayload, ViewTarget},
};
use octoii_e2ee::{ChunkCap, ChunkId, ChunkKey, ScopeId};
use octoii_storage::StagedBlob;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::{Error, Result, tool_error};

#[async_trait(?Send)]
pub trait ToolStorage {
    fn scope_id(&self) -> ScopeId;
    async fn snapshot(&self) -> Result<Box<dyn ToolReadView + '_>>;
}

#[async_trait(?Send)]
pub trait ToolReadView {
    async fn get(&self, key: &[u8]) -> Result<Option<Bytes>>;
    async fn thread_event(&self, seq: u64) -> Result<Option<ThreadEvent>>;
    async fn timeline(&self, limit: usize) -> Result<Value>;
    async fn stage_blob(&self, bytes: &[u8]) -> Result<StagedBlob>;
    async fn load_blob(&self, blob: &ChunkCap, offset: u64, limit: usize) -> Result<Bytes>;
}

impl dyn ToolReadView + '_ {
    pub(crate) async fn record<T: DeserializeOwned>(&self, key: &[u8]) -> Result<Option<T>> {
        self.get(key)
            .await?
            .map(|record| decode(record.as_ref()))
            .transpose()
            .map_err(Error::from)
    }
}

/// Keeps blob pins alive until the durable engine has published the outputs.
pub struct BlobStager {
    storage: Rc<dyn ToolStorage>,
    pending: RefCell<StagedBlobs>,
}

#[derive(Default)]
pub(crate) struct StagedBlobs(Vec<StagedBlob>);

fn capability(blob: &StagedBlob) -> ChunkCap {
    let (id, key) = blob.blob_ref().capability();
    ChunkCap {
        id: ChunkId(*id),
        key: ChunkKey(*key),
    }
}

impl StagedBlobs {
    pub(crate) fn retain(&mut self, blob: StagedBlob) -> ChunkCap {
        let cap = capability(&blob);
        self.0.push(blob);
        cap
    }
}

impl BlobStager {
    pub(crate) fn new(storage: Rc<dyn ToolStorage>) -> Self {
        Self {
            storage,
            pending: RefCell::default(),
        }
    }

    pub(crate) fn retain(&self, staged: StagedBlobs) {
        self.pending.borrow_mut().0.extend(staged.0);
    }

    pub(crate) async fn save_blob(&self, bytes: &[u8]) -> Result<ChunkCap> {
        let blob = self.storage.snapshot().await?.stage_blob(bytes).await?;
        Ok(self.pending.borrow_mut().retain(blob))
    }

    pub fn staged_blobs(&self) -> Vec<ChunkCap> {
        self.pending.borrow().0.iter().map(capability).collect()
    }

    /// Call after every effect in the batch reaches a durable publication boundary.
    pub fn release_published_blobs(&self) {
        self.pending.take();
    }

    pub async fn bound_output(&self, id: DispatchId, output: &mut ToolEffectOutput) -> Result<()> {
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

    async fn spill_result(&self, id: DispatchId, output: &mut ToolEffectOutput) -> Result<()> {
        let bytes = serde_json::to_vec(&output.result)?;
        if bytes.len() <= 16 * 1024 {
            return Ok(());
        }
        let cap = self.save_blob(&bytes).await?;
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
            .push(octoii_core::tool_contract::ArtifactMutation::Put(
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
