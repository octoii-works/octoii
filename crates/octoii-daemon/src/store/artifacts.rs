use octoii_storage::codec::VersionedRecord;
use std::{
    fs::{self, OpenOptions},
    io,
    os::unix::fs::OpenOptionsExt,
    path::Path,
    time::{Duration, SystemTime},
};

use octoii_core::{ArtifactLink, ArtifactPointer, BlockKind, BlockRef, GateError, ProcInstance};
use octoii_storage::VolumeReader as _;

use super::*;

const CACHE_BYTES: u64 = 64 * 1024 * 1024;
const CACHE_FILES: usize = 512;
pub(super) const INLINE_ENTRY_BYTES: usize = 32 * 1024;

#[derive(Clone, Copy, Serialize, Deserialize)]
pub(crate) struct StoredArtifact {
    pub(crate) owner: ProcInstance,
    pub(crate) pointer: ArtifactPointer,
}

impl VersionedRecord for StoredArtifact {
    const SCHEMA_TAG: u16 = 0x1006;
}

impl StateStore {
    pub(super) fn stage_artifact(
        &self,
        proc: &ProcRecord,
        bytes: &[u8],
        title: String,
        writes: &mut Vec<WriteOp>,
    ) -> Result<ArtifactLink> {
        if bytes.is_empty() || bytes.len() > ArtifactPointer::MAX_BYTES {
            return Err(
                GateError::InvalidRequest("artifact exceeds the transfer budget".into()).into(),
            );
        }
        let pointer = ArtifactPointer {
            origin: proc.host,
            digest: *blake3::hash(bytes).as_bytes(),
            size: bytes.len().try_into().map_err(host_error)?,
        };
        self.cache_artifact(pointer, bytes)?;
        let manifest = StoredArtifact {
            owner: proc.instance(),
            pointer,
        };
        writes.push(put(
            StoreKey::ArtifactManifest(pointer.digest).encode(),
            &manifest,
        )?);
        Ok(ArtifactLink {
            block: BlockRef::for_kind(
                proc.session_id,
                &BlockKind::Artifact(hex::encode(pointer.digest)),
            ),
            title,
            content: pointer,
        })
    }

    pub(crate) async fn save_tool_artifact(
        &self,
        proc: &ProcRecord,
        encoded: &str,
    ) -> Result<ArtifactLink> {
        let mut writes = Vec::new();
        let artifact = self.stage_artifact(
            proc,
            encoded.as_bytes(),
            artifact_title("Tool result", encoded),
            &mut writes,
        )?;
        self.commit(Volume::Session(proc.session_id.0), writes)
            .await?;
        Ok(artifact)
    }

    pub(crate) fn artifact_replica_sessions(&self) -> Vec<SessionId> {
        self.exec_replicas
            .as_ref()
            .map_or_else(Vec::new, |replicas| replicas.session_ids().collect())
    }

    pub(crate) async fn artifact_manifest(
        &self,
        session: SessionId,
        digest: [u8; 32],
        replica: bool,
    ) -> Result<Option<StoredArtifact>> {
        let key = StoreKey::ArtifactManifest(digest).encode();
        let wire = if replica {
            let Some(replicas) = &self.exec_replicas else {
                return Ok(None);
            };
            let Ok((id, store, _)) = replicas.approval_scope(session) else {
                return Ok(None);
            };
            store.open_view(id).await?.get(&key).await?
        } else {
            self.volumes
                .open_view(Volume::Session(session.0))
                .await?
                .get(&key)
                .await?
        };
        let Some(wire) = wire else {
            return Ok(None);
        };
        let manifest: StoredArtifact = decode(&wire)?;
        if manifest.pointer.digest != digest
            || manifest.pointer.size == 0
            || manifest.pointer.size as usize > ArtifactPointer::MAX_BYTES
        {
            return Err(invalid_store("invalid artifact manifest"));
        }
        Ok(Some(manifest))
    }

    pub(crate) fn artifact_bytes(&self, pointer: ArtifactPointer) -> Result<Option<Vec<u8>>> {
        read_cached(
            &self.private.join("artifacts"),
            pointer,
            self.clock.now_ms(),
        )
        .map_err(host_error)
    }

    pub(crate) fn cache_artifact(&self, pointer: ArtifactPointer, bytes: &[u8]) -> Result<()> {
        if !valid_content(pointer, bytes) {
            return Err(invalid_store(
                "artifact size or BLAKE3 digest does not match its manifest",
            ));
        }
        let root = self.private.join("artifacts");
        files::private_directory(&root).map_err(host_error)?;
        if read_cached(&root, pointer, self.clock.now_ms())
            .map_err(host_error)?
            .is_none()
        {
            insert(&root, pointer, bytes, CACHE_BYTES, CACHE_FILES).map_err(host_error)?;
        }
        Ok(())
    }
}

pub(crate) fn artifact_title(source: &str, encoded: &str) -> String {
    let preview: String = encoded
        .chars()
        .take(180)
        .filter(|character| !character.is_control())
        .collect();
    format!("{source} · {} bytes · {preview}…", encoded.len())
}

fn valid_content(pointer: ArtifactPointer, bytes: &[u8]) -> bool {
    !bytes.is_empty()
        && bytes.len() <= ArtifactPointer::MAX_BYTES
        && bytes.len() == pointer.size as usize
        && blake3::hash(bytes).as_bytes() == &pointer.digest
}

fn read_cached(root: &Path, pointer: ArtifactPointer, now_ms: u64) -> io::Result<Option<Vec<u8>>> {
    let path = root.join(hex::encode(pointer.digest));
    let Some(bytes) = files::read(&path, ArtifactPointer::MAX_BYTES)? else {
        return Ok(None);
    };
    if !valid_content(pointer, &bytes) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "cached artifact digest mismatch",
        ));
    }
    OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)?
        .set_modified(SystemTime::UNIX_EPOCH + Duration::from_millis(now_ms))?;
    Ok(Some(bytes))
}

fn insert(
    root: &Path,
    pointer: ArtifactPointer,
    bytes: &[u8],
    budget: u64,
    max_files: usize,
) -> io::Result<()> {
    let mut entries = Vec::new();
    let mut used = 0u64;
    for item in fs::read_dir(root)? {
        let item = item?;
        let name = item.file_name();
        if name.as_encoded_bytes().len() != 64
            || !name.as_encoded_bytes().iter().all(u8::is_ascii_hexdigit)
            || !item.file_type()?.is_file()
        {
            continue;
        }
        let meta = item.metadata()?;
        used = used.saturating_add(meta.len());
        entries.push((meta.modified()?, item.path(), meta.len()));
    }
    entries.sort_unstable();
    let mut count = entries.len();
    for (_, oldest, size) in entries {
        if used.saturating_add(bytes.len() as u64) <= budget && count < max_files {
            break;
        }
        fs::remove_file(oldest)?;
        used -= size;
        count -= 1;
    }
    if used.saturating_add(bytes.len() as u64) > budget || count >= max_files {
        return Err(io::Error::other("artifact exceeds cache capacity"));
    }
    files::publish(&root.join(hex::encode(pointer.digest)), bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;

    fn pointer(bytes: &[u8]) -> ArtifactPointer {
        ArtifactPointer {
            origin: HostId([5; 32]),
            digest: *blake3::hash(bytes).as_bytes(),
            size: bytes.len() as u32,
        }
    }

    #[test]
    fn cache_evicts_the_least_recently_read_and_checks_integrity() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let oldest = pointer(b"old");
        let retained = pointer(b"hit");
        let added = pointer(b"new");
        insert(root, oldest, b"old", 6, 2).unwrap();
        insert(root, retained, b"hit", 6, 2).unwrap();
        let path = root.join(hex::encode(oldest.digest));
        File::open(&path)
            .unwrap()
            .set_modified(SystemTime::UNIX_EPOCH)
            .unwrap();
        assert_eq!(
            read_cached(root, retained, 1).unwrap().as_deref(),
            Some(&b"hit"[..])
        );
        insert(root, added, b"new", 6, 2).unwrap();
        assert!(!path.exists());
        assert_eq!(
            read_cached(root, added, 2).unwrap().as_deref(),
            Some(&b"new"[..])
        );
        files::publish(&root.join(hex::encode(added.digest)), b"bad").unwrap();
        assert_eq!(
            read_cached(root, added, 2).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
