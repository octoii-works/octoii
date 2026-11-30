use std::{
    fs, io,
    num::NonZeroU64,
    path::{Path, PathBuf},
};

use siphon_hub::{HubGcCheckpoint, ReachabilityGcConfig};
use siphon_store::{ScopeId, StoreError};

use super::checkpoint::write_checkpoint;

const VERSION: &[u8; 4] = b"OGC\x01";

pub(super) struct GcCheckpoint {
    directory: PathBuf,
    path: PathBuf,
    scope: ScopeId,
}

impl GcCheckpoint {
    pub(super) fn new(directory: &Path, scope: ScopeId) -> Self {
        Self {
            directory: directory.into(),
            path: directory.join(format!("{}.gc", hex::encode(scope.0))),
            scope,
        }
    }

    pub(super) fn config(
        &self,
        grace_ms: Option<NonZeroU64>,
        anchor_revision: u64,
    ) -> io::Result<Option<ReachabilityGcConfig>> {
        let publication_cutoff_ms = self.read()?;
        match (grace_ms, anchor_revision, publication_cutoff_ms) {
            (Some(grace_ms), 0, _) => Ok(Some(ReachabilityGcConfig {
                grace_ms,
                publication_cutoff_ms,
            })),
            (None, _, None) => Ok(None),
            (Some(_), _, _) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Hub collection requires bootstrap rosters at revision zero",
            )),
            (None, _, Some(_)) => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Hub collection has an existing publication fence and requires --gc-grace-ms",
            )),
        }
    }

    fn read(&self) -> io::Result<Option<u64>> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let Some((version, bytes)) = bytes.split_first_chunk::<4>() else {
            return Err(invalid_checkpoint());
        };
        let Some((scope, cutoff)) = bytes.split_first_chunk::<16>() else {
            return Err(invalid_checkpoint());
        };
        if version != VERSION || scope != &self.scope.0 {
            return Err(invalid_checkpoint());
        }
        let cutoff = cutoff.try_into().map_err(|_| invalid_checkpoint())?;
        Ok(Some(u64::from_le_bytes(cutoff)))
    }
}

fn invalid_checkpoint() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid Hub publication fence")
}

impl HubGcCheckpoint for GcCheckpoint {
    async fn advance_gc_cutoff(&self, scope: ScopeId, cutoff_ms: u64) -> siphon_hub::Result<()> {
        if scope != self.scope {
            return Err(StoreError::Unauthorized.into());
        }
        if self
            .read()
            .map_err(StoreError::from)?
            .is_some_and(|previous| cutoff_ms < previous)
        {
            return Err(StoreError::RollbackAttack.into());
        }
        write_checkpoint(
            &self.directory,
            &self.path,
            &[VERSION, &scope.0, &cutoff_ms.to_le_bytes()],
        )
        .map_err(StoreError::from)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn restores_scope_bound_publication_fence_and_rejects_rollback() {
        let directory = tempfile::tempdir().unwrap();
        let scope = ScopeId([1; 16]);
        let checkpoint = GcCheckpoint::new(directory.path(), scope);
        let grace = NonZeroU64::new(120_000);
        assert!(checkpoint.config(grace, 1).is_err());
        assert!(checkpoint.config(None, 0).unwrap().is_none());
        assert!(
            checkpoint
                .advance_gc_cutoff(ScopeId([2; 16]), 10)
                .await
                .is_err()
        );
        checkpoint.advance_gc_cutoff(scope, 20).await.unwrap();
        assert!(checkpoint.advance_gc_cutoff(scope, 10).await.is_err());

        let reopened = GcCheckpoint::new(directory.path(), scope);
        assert!(reopened.config(None, 0).is_err());
        assert_eq!(
            reopened
                .config(grace, 0)
                .unwrap()
                .unwrap()
                .publication_cutoff_ms,
            Some(20)
        );
        fs::write(&reopened.path, b"invalid").unwrap();
        assert_eq!(
            reopened.config(grace, 0).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
