//! Browser screenshots are signed Session metadata and out-of-line Artifact bytes.

use octoii_core::{
    ArtifactLink, ArtifactPointer, EntryBody, EntryId, EntryKey, GateError, ProcEntry, RunId,
    browser::BrowserTarget, entry::BrowserEvidence,
};
use octoii_storage::codec::{VersionedRecord, encode_record};

use super::{artifacts::StoredArtifact, put_typed, records, *};

pub(crate) const MAX_CAPTURE_PROVENANCE: usize = 512;

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) struct CaptureProvenance {
    pub(crate) session: SessionId,
    pub(crate) workspace: octoii_core::WorkspaceId,
    pub(crate) generation: u64,
    pub(crate) peer: HostId,
    pub(crate) pointer: ArtifactPointer,
}

impl VersionedRecord for CaptureProvenance {
    const SCHEMA_TAG: u16 = 0x100e;
}

impl CaptureProvenance {
    fn key(session: SessionId, peer: HostId, digest: [u8; 32]) -> String {
        let mut hash = blake3::Hasher::new_derive_key("octoii/v1/browser-artifact-provenance");
        hash.update(&session.0);
        hash.update(&peer.0);
        hash.update(&digest);
        hash.finalize().to_hex().to_string()
    }
}

impl StateStore {
    pub(crate) async fn browser_evidence(
        &self,
        block: BlockRef,
    ) -> Result<Option<BrowserEvidence>> {
        let view = self
            .volumes
            .open_view(Volume::Session(block.session_id.0))
            .await?;
        let key = StoreKey::BrowserEvidence(block.id.0).encode();
        let Some(data) = view.get(&key).await? else {
            return Ok(None);
        };
        let evidence = records::BROWSER_EVIDENCE.decode(&data)?;
        let kind = BlockKind::Artifact(hex::encode(evidence.artifact.content.digest));
        if evidence.artifact.block != block || BlockRef::for_kind(block.session_id, &kind) != block
        {
            return Err(invalid_store(
                "browser evidence belongs to a different Artifact",
            ));
        }
        let manifest = self
            .artifact_manifest(block.session_id, evidence.artifact.content.digest, false)
            .await?;
        if manifest.is_none_or(|manifest| manifest.pointer != evidence.artifact.content) {
            return Err(invalid_store(
                "browser evidence differs from its Artifact manifest",
            ));
        }
        evidence.target.validate().map_err(GateError::Browser)?;
        Ok(Some(evidence))
    }

    pub(crate) async fn write_browser_evidence(
        &self,
        session: SessionId,
        proc: Option<&ProcRecord>,
        target: BrowserTarget,
        pointer: ArtifactPointer,
    ) -> Result<BrowserEvidence> {
        if pointer.size == 0 || pointer.size as usize > ArtifactPointer::MAX_BYTES {
            return Err(invalid_store("invalid browser Artifact size"));
        }
        let block = BlockRef::for_kind(session, &BlockKind::Artifact(hex::encode(pointer.digest)));
        let evidence = BrowserEvidence {
            artifact: ArtifactLink {
                block,
                title: "Browser screenshot".into(),
                content: pointer,
            },
            target,
        };
        let volume = Volume::Session(session.0);
        let lease = self.volumes.acquire_lease(volume, LEASE_MS).await?;
        let view = self.volumes.open_view(volume).await?;
        let key = StoreKey::BrowserEvidence(block.id.0).encode();
        let mut writes = Vec::new();
        if let Some(previous) = view.get(&key).await? {
            let previous = records::BROWSER_EVIDENCE.decode(&previous)?;
            if previous != evidence {
                return Err(invalid_store(
                    "this Artifact has different browser provenance",
                ));
            }
            if proc.is_none() {
                return Ok(previous);
            }
        } else {
            writes.push(WriteOp::ExpectAbsent { key: key.clone() });
            writes.push(put_typed(key, records::BROWSER_EVIDENCE, &evidence)?);
        }
        let manifest_key = StoreKey::ArtifactManifest(pointer.digest).encode();
        if let Some(data) = view.get(&manifest_key).await? {
            let manifest: StoredArtifact = decode(&data)?;
            if manifest.pointer != pointer {
                return Err(invalid_store("this Artifact has a different origin"));
            }
        } else {
            let owner = proc.map_or(
                // Human captures can belong to the Session with no Proc attached.
                ProcInstance {
                    proc_id: ProcId(block.id.0),
                    instance_gen: 0,
                },
                ProcRecord::instance,
            );
            let manifest = StoredArtifact { owner, pointer };
            writes.push(WriteOp::ExpectAbsent {
                key: manifest_key.clone(),
            });
            writes.push(put(manifest_key, &manifest)?);
        }
        if let Some(proc) = proc {
            if proc.session_id != session {
                return Err(invalid_store(
                    "browser capture belongs to a different Proc Session",
                ));
            }
            let entry = ProcEntry {
                key: EntryKey {
                    run_id: RunId(hex::encode(rand::random::<[u8; 16]>())),
                    entry_id: EntryId("browser-evidence".into()),
                },
                dispatch_id: None,
                revision: 1,
                body: EntryBody::BrowserEvidence(Box::new(evidence.clone())),
            };
            self.append_entries(proc, None, &[entry], &view, &mut writes)
                .await?;
        }
        self.volumes
            .commit(volume, &lease, Some(view.cursor()), writes)
            .await?;
        Ok(evidence)
    }

    pub(crate) fn record_capture_provenance(&self, record: CaptureProvenance) -> Result<()> {
        let directory = self.private.join("browser-captures");
        files::private_directory(&directory).map_err(host_error)?;
        let key = CaptureProvenance::key(record.session, record.peer, record.pointer.digest);
        let path = directory.join(key);
        if !path.try_exists().map_err(host_error)? {
            let mut entries = std::fs::read_dir(&directory)
                .map_err(host_error)?
                .filter_map(|entry| {
                    let entry = entry.ok()?;
                    let metadata = entry.metadata().ok()?;
                    if !metadata.is_file() {
                        return None;
                    }
                    Some((metadata.modified().ok()?, entry.path()))
                })
                .collect::<Vec<_>>();
            if entries.len() >= MAX_CAPTURE_PROVENANCE {
                entries.sort_unstable();
                for (_, old) in entries
                    .iter()
                    .take(entries.len() - MAX_CAPTURE_PROVENANCE + 1)
                {
                    std::fs::remove_file(old).map_err(host_error)?;
                }
            }
        }
        files::publish(&path, &encode_record(&record)?).map_err(host_error)
    }

    pub(crate) fn capture_provenance(
        &self,
        session: SessionId,
        peer: HostId,
        digest: [u8; 32],
    ) -> Result<Option<CaptureProvenance>> {
        let key = CaptureProvenance::key(session, peer, digest);
        let file = self.private.join("browser-captures").join(key);
        let Some(bytes) = files::read(&file, 256).map_err(host_error)? else {
            return Ok(None);
        };
        let record: CaptureProvenance = decode(&bytes)?;
        if record.session != session || record.peer != peer || record.pointer.digest != digest {
            return Err(invalid_store("invalid browser capture provenance"));
        }
        Ok(Some(record))
    }
}
