//! Mark product-owned blob capabilities along with Siphon's retained roots.

use std::{collections::HashSet, convert::identity, io, sync::Arc, time::Duration};

use siphon::node::gc::{DbScopeRoots, GcCoordinator, GcError, ScopeRoots};
use siphon_db::{BlobStore, KeyRange};
use siphon_store::{ChunkId, GcOutcome, SignedRefHead, StoreError};
use tokio::time::{Instant, MissedTickBehavior, interval_at};

use crate::{
    LocalProfile,
    session::{OUTBOX, SIGNALS},
    sync,
};

const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(60 * 60);

impl LocalProfile {
    /// Runs online maintenance on the host's existing local event loop.
    pub async fn run_storage_maintenance(&self) {
        let mut ticks = interval_at(Instant::now() + MAINTENANCE_INTERVAL, MAINTENANCE_INTERVAL);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            ticks.tick().await;
            if let Err(error) = Box::pin(self.collect_storage()).await {
                tracing::warn!(%error, "could not collect Octoii storage");
            }
        }
    }

    async fn collect_storage(&self) -> Result<GcOutcome, GcError> {
        let store = Arc::clone(self.catalog().reader().chunks());
        // Hub ancestry proofs can require any canonical parent after an offline interval.
        let mark = match GcCoordinator::new(usize::MAX).mark_pack(&store, self).await {
            Ok(mark) => mark,
            Err(GcError::Store(StoreError::Io(error)))
                if error.kind() == io::ErrorKind::WouldBlock =>
            {
                return Ok(GcOutcome::Stale);
            }
            Err(error) => return Err(error),
        };
        tokio::task::spawn_blocking(move || mark.sweep(&store))
            .await
            .map_err(|error| StoreError::Io(io::Error::other(error)))?
    }
}

impl ScopeRoots for LocalProfile {
    async fn mark_head(
        &self,
        head: &SignedRefHead,
        history_depth: usize,
        live: &mut HashSet<ChunkId>,
    ) -> Result<(), GcError> {
        let scope = self.scope(head.scope_id).map_err(profile_error)?;
        let reader = scope.reader();
        let snapshot = reader.snapshot_at(Some(head.clone())).await?;
        if !head.is_detached() {
            for prefix in [SIGNALS, OUTBOX] {
                if !reader
                    .range(&snapshot, KeyRange::prefix(prefix))
                    .await?
                    .is_empty()
                {
                    // Native queued payloads can still contain application blob caps.
                    // Sweep after the engine admits them to application rows.
                    return Err(StoreError::Io(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        "native signal queue is not drained",
                    ))
                    .into());
                }
            }
        }
        DbScopeRoots::new(reader, identity)
            .mark_head(head, history_depth, live)
            .await?;
        let authority = self.scope_authority(head.scope_id).map_err(profile_error)?;
        for cap in sync::blob_references(&scope, &snapshot)
            .await
            .map_err(profile_error)?
        {
            let mut last_error = StoreError::MissingChunk(cap.0.id).into();
            let mut found = false;
            for epoch in (0..=authority.roster.key_epoch).rev() {
                let Ok(crypto) = authority.crypto(epoch) else {
                    continue;
                };
                match BlobStore::new(reader.chunks(), &crypto)
                    .reachable_ids(&cap)
                    .await
                {
                    Ok(ids) => {
                        live.extend(ids);
                        found = true;
                        break;
                    }
                    Err(error) if sync::wrong_epoch(&error) => last_error = error,
                    Err(error) => return Err(error.into()),
                }
            }
            // Partial or invalid graphs fence the whole sweep.
            if !found {
                return Err(GcError::Database(last_error));
            }
        }
        Ok(())
    }
}

fn profile_error(error: crate::Error) -> GcError {
    StoreError::Io(io::Error::other(error)).into()
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use bytes::Bytes;
    use octoii_client::NewThread;
    use octoii_core::{
        permissions::Mode,
        schema::{artifact_key, encode},
        view::{ArtifactEntry, ArtifactManifest},
    };
    use siphon_durable::{
        Clock, RoutedSignal, SignalId, TurnCommit, claim_and_commit_turn, enqueue_signal,
    };
    use siphon_store::Durability;

    use super::*;

    #[tokio::test]
    async fn online_mark_includes_artifact_blob_capabilities() {
        let dir = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(dir.path()).await.unwrap();
        let thread = profile
            .create_thread(NewThread {
                title: "Retained artifact".into(),
                model: "openai/gpt-4.1-mini".into(),
                workspace: None,
                mode: Mode::Default,
            })
            .await
            .unwrap();
        let scope = profile.scope(thread.scope_id).unwrap();
        let mut tx = scope.begin().await.unwrap();
        let bytes = b"retained artifact contents";
        let staged = BlobStore::new(scope.reader().chunks(), tx.snapshot().crypto())
            .write(bytes.as_slice(), Durability::FullSync)
            .await
            .unwrap();
        let (blob, pin) = staged.into_parts();
        tx.retain(pin);
        let id = blob.0.id;
        let artifact = ArtifactManifest {
            id: "artifact".into(),
            title: "Artifact".into(),
            files: [(
                "output.txt".into(),
                ArtifactEntry {
                    media_type: "text/plain".into(),
                    size: bytes.len() as u64,
                    blob,
                },
            )]
            .into(),
        };
        tx.put(artifact_key(&artifact.id), encode(&artifact).unwrap());
        let at = profile.commit_time(tx.snapshot()).unwrap();
        scope.commit(tx, at, Durability::FullSync).await.unwrap();

        let mark = GcCoordinator::new(usize::MAX)
            .mark_pack(scope.reader().chunks(), &profile)
            .await
            .unwrap();
        assert!(mark.roots().contains(&id));
    }

    #[tokio::test]
    async fn online_sweep_waits_for_admitted_payloads_to_reach_application_rows() {
        let dir = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(dir.path()).await.unwrap();
        let thread = profile
            .create_thread(NewThread {
                title: "Pending signal".into(),
                model: "openai/gpt-4.1-mini".into(),
                workspace: None,
                mode: Mode::Default,
            })
            .await
            .unwrap();
        let scope = profile.scope(thread.scope_id).unwrap();
        let clock = profile.clock();
        claim_and_commit_turn(
            &scope,
            scope.begin().await.unwrap(),
            clock.now_ms(),
            NonZeroU64::new(5_000).unwrap(),
            TurnCommit::default(),
        )
        .await
        .unwrap();
        enqueue_signal(
            &scope,
            &clock,
            RoutedSignal {
                id: SignalId([7; 16]),
                target: scope.id(),
                topic: Bytes::from_static(b"test/pending"),
                payload: Bytes::new(),
            },
        )
        .await
        .unwrap();
        assert_eq!(profile.collect_storage().await.unwrap(), GcOutcome::Stale);
    }
}
