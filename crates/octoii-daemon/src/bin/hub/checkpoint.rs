use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use bytes::Bytes;
use ed25519_dalek::VerifyingKey;
use siphon_hub::HubRosterCheckpoint;
use siphon_store::{
    ChunkId, ChunkStore, DeviceRoster, Durability, PersonalVerifier, ScopeId, StoreError,
};

use super::super::Result;

#[derive(Clone, Copy)]
struct Tip {
    anchor: ChunkId,
    current: ChunkId,
}

pub(super) struct RosterCheckpoint {
    directory: PathBuf,
    path: PathBuf,
    scope: ScopeId,
}

impl RosterCheckpoint {
    pub(super) fn new(directory: &Path, scope: ScopeId) -> Self {
        Self {
            directory: directory.into(),
            path: directory.join(format!("{}.tip", hex::encode(scope.0))),
            scope,
        }
    }

    pub(super) fn scopes(directory: &Path) -> io::Result<BTreeSet<ScopeId>> {
        let mut scopes = BTreeSet::new();
        for entry in fs::read_dir(directory)? {
            let path = entry?.path();
            if path.extension().is_none_or(|part| part != "tip") {
                continue;
            }
            let mut scope = [0; 16];
            let stem = path
                .file_stem()
                .and_then(|part| part.to_str())
                .unwrap_or("");
            hex::decode_to_slice(stem, &mut scope).map_err(io::Error::other)?;
            if stem != hex::encode(scope) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "invalid roster tip filename",
                ));
            }
            scopes.insert(ScopeId(scope));
        }
        Ok(scopes)
    }

    pub(super) async fn open(
        &self,
        store: &impl ChunkStore,
        authority: VerifyingKey,
        bootstrap: Option<DeviceRoster>,
    ) -> Result<(PersonalVerifier, u64)> {
        let mut verifier = PersonalVerifier::new(authority);
        if let Some(tip) = self.read()? {
            let chain = self.restore_chain(store, tip).await?;
            let restored = chain.last().ok_or(StoreError::IntegrityMismatch)?;
            if let Some(roster) = bootstrap
                && roster.revision >= restored.revision
                && roster.id()? != tip.current
            {
                return Err(StoreError::RollbackAttack.into());
            }
            let mut chain = chain.into_iter();
            let anchor = chain.next().ok_or(StoreError::IntegrityMismatch)?;
            let anchor_revision = anchor.revision;
            verifier.install_checkpoint(anchor, tip.anchor)?;
            for roster in chain {
                verifier.install_roster(roster)?;
            }
            return Ok((verifier, anchor_revision));
        }
        let roster = bootstrap.ok_or(StoreError::Unauthorized)?;
        if roster.scope_id != self.scope {
            return Err(StoreError::Unauthorized.into());
        }
        let id = roster.id()?;
        let anchor_revision = roster.revision;
        let wire = Bytes::from(roster.encode()?);
        verifier.install_checkpoint(roster, id)?;
        store.put_batch(&[(id, wire)], Durability::FullSync).await?;
        self.write(Tip {
            anchor: id,
            current: id,
        })?;
        Ok((verifier, anchor_revision))
    }

    async fn restore_chain(
        &self,
        store: &impl ChunkStore,
        tip: Tip,
    ) -> siphon_store::Result<Vec<DeviceRoster>> {
        let mut current = tip.current;
        let mut chain = Vec::<DeviceRoster>::new();
        loop {
            let [wire]: [Option<Bytes>; 1] = store
                .get_batch(&[current])
                .await?
                .try_into()
                .map_err(|_| StoreError::IntegrityMismatch)?;
            let wire = wire.ok_or(StoreError::MissingChunk(current))?;
            if ChunkId::of(&wire) != current {
                return Err(StoreError::IntegrityMismatch);
            }
            let roster = DeviceRoster::decode(&wire)?;
            if roster.scope_id != self.scope
                || chain.last().is_some_and(|successor| {
                    roster.revision.checked_add(1) != Some(successor.revision)
                })
            {
                return Err(StoreError::RollbackAttack);
            }
            if current == tip.anchor {
                chain.push(roster);
                chain.reverse();
                return Ok(chain);
            }
            current = roster.prev_roster_id.ok_or(StoreError::RollbackAttack)?;
            chain.push(roster);
        }
    }

    fn read(&self) -> io::Result<Option<Tip>> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let (words, remainder) = bytes.as_chunks::<32>();
        let ([anchor, current], []) = (words, remainder) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid roster tip",
            ));
        };
        Ok(Some(Tip {
            anchor: ChunkId(*anchor),
            current: ChunkId(*current),
        }))
    }

    fn write(&self, tip: Tip) -> io::Result<()> {
        write_checkpoint(
            &self.directory,
            &self.path,
            &[&tip.anchor.0, &tip.current.0],
        )
    }
}

pub(super) fn write_checkpoint(directory: &Path, path: &Path, parts: &[&[u8]]) -> io::Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    for part in parts {
        file.write_all(part)?;
    }
    file.as_file().sync_all()?;
    file.persist(path).map_err(|error| error.error)?;
    fs::File::open(directory)?.sync_all()
}

impl HubRosterCheckpoint for RosterCheckpoint {
    async fn advance_roster(
        &self,
        scope: ScopeId,
        expected: ChunkId,
        next: ChunkId,
    ) -> siphon_hub::Result<()> {
        if self.scope != scope {
            return Err(StoreError::Unauthorized.into());
        }
        let mut tip = self
            .read()
            .map_err(StoreError::from)?
            .filter(|tip| tip.current == expected)
            .ok_or(StoreError::RollbackAttack)?;
        tip.current = next;
        self.write(tip).map_err(StoreError::from)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use ed25519_dalek::SigningKey;
    use siphon_hub::{HubOperation, PublicRelayCx, SyncHubHandler};
    use siphon_store::{
        AuthVerifier, DeviceId, MemStore, Permission, RosterDevice, ScopeKeyMode, SignedRequest,
    };

    use super::*;

    #[tokio::test]
    async fn restores_a_reviewed_anchor_and_its_published_successor() {
        let directory = tempfile::tempdir().unwrap();
        let authority = SigningKey::from_bytes(&[1; 32]);
        let signer = SigningKey::from_bytes(&[2; 32]);
        let scope = ScopeId([3; 16]);
        let audience = [4; 32];
        let writer = DeviceId(signer.verifying_key().to_bytes());
        let checkpoint = RosterCheckpoint::new(directory.path(), scope);
        let store = std::sync::Arc::new(MemStore::new());

        let mut anchor = DeviceRoster::new(scope, 7, 0, ScopeKeyMode::Derived);
        anchor.prev_roster_id = Some(ChunkId([5; 32]));
        anchor.devices.insert(
            writer,
            RosterDevice {
                agreement_key: [6; 32],
                permissions: [Permission::Read, Permission::Admin].into(),
            },
        );
        anchor.sign(&authority).unwrap();
        let anchor_id = anchor.id().unwrap();
        let (verifier, anchor_revision) = checkpoint
            .open(&store, authority.verifying_key(), Some(anchor.clone()))
            .await
            .unwrap();
        assert_eq!(anchor_revision, 7);
        let mut handler = SyncHubHandler::new(
            PublicRelayCx::new(scope, audience, 100, 64),
            store.clone(),
            verifier,
        );

        let mut next = anchor.clone();
        next.revision += 1;
        next.prev_roster_id = Some(anchor_id);
        next.sign(&authority).unwrap();
        let operation = HubOperation::PublishRoster { roster: &next };
        let context = operation.request_context(scope, &audience).unwrap();
        let mut signed = SignedRequest {
            version: SignedRequest::VERSION,
            scope_id: scope,
            key_epoch: 0,
            auth_ref: Some(anchor_id),
            action: context.action,
            timestamp_ms: 10,
            nonce: [9; 16],
            payload_digest: context.payload_digest,
            writer,
            signature: [0; 64],
        };
        signed.sign(&signer).unwrap();
        let next_id = handler
            .publish_roster(&signed, next, 10, &checkpoint)
            .await
            .unwrap();

        assert_eq!(
            RosterCheckpoint::scopes(directory.path()).unwrap(),
            [scope].into()
        );
        let (verifier, anchor_revision) = checkpoint
            .open(&store, authority.verifying_key(), Some(anchor))
            .await
            .unwrap();
        assert_eq!(anchor_revision, 7);
        let context = HubOperation::Head
            .request_context(scope, &audience)
            .unwrap();
        signed.auth_ref = Some(next_id);
        signed.action = context.action;
        signed.payload_digest = context.payload_digest;
        signed.sign(&signer).unwrap();
        assert_eq!(
            verifier
                .verify_request(scope, &signed, Permission::Read, 10, 100)
                .unwrap()
                .device_id,
            writer
        );
        assert!(
            checkpoint
                .open(&store, signer.verifying_key(), None)
                .await
                .is_err()
        );
    }
}
