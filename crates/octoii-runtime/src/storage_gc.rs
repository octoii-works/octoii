//! Mark product-owned blob capabilities along with Siphon's retained roots.

use std::{collections::HashSet, convert::identity, io, sync::Arc, time::Duration};

use octoii_core::{
    agent::{
        AgentState, INBOX_TOPIC, InboxItem, MessagePart, QueuedMessageAction, ScriptCheckpoint,
        ThreadEvent,
    },
    llm::InputContent,
    schema::{INBOX, STATE, decode},
    view::{ArtifactManifest, ViewEvidence},
};
use siphon_db::{BlobCap, BlobStore, KeyRange, ScopeSnapshot};
use siphon_durable::ReadScopeCx;
use siphon_node::gc::{DbScopeRoots, GcCoordinator, GcError, ScopeRoots};
use siphon_store::{ChunkId, ChunkStore, GcOutcome, SignedRefHead, StoreError};
use tokio::time::{Instant, MissedTickBehavior, interval_at};

use crate::{
    LocalProfile, LocalScope, Result as RuntimeResult,
    history::result_media,
    session::{OUTBOX, SIGNALS},
    sync,
};

const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(60 * 60);
const EVENT_READ_BATCH: usize = 256;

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
        mark_scope_head(
            self,
            head,
            history_depth,
            self.catalog().reader().chunks(),
            live,
        )
        .await
    }
}

/// Mark one authenticated scope head for collection. Callers discard the mark on error.
pub(crate) async fn mark_scope_head(
    profile: &LocalProfile,
    head: &SignedRefHead,
    history_depth: usize,
    blob_chunks: &impl ChunkStore,
    live: &mut HashSet<ChunkId>,
) -> Result<(), GcError> {
    let scope = profile.scope(head.scope_id).map_err(profile_error)?;
    let reader = scope.reader();
    let snapshot = reader.snapshot_at(Some(head.clone())).await?;
    for prefix in [SIGNALS, OUTBOX] {
        if !reader
            .range(&snapshot, KeyRange::prefix(prefix))
            .await?
            .is_empty()
        {
            // Native queues may still hold product capabilities. Defer until the
            // payload reaches the application state or its routed destination.
            return Err(StoreError::Io(io::Error::new(
                io::ErrorKind::WouldBlock,
                "native signal queue is not drained",
            ))
            .into());
        }
    }
    DbScopeRoots::new(reader, identity)
        .mark_head(head, history_depth, live)
        .await?;
    let authority = profile
        .scope_authority(head.scope_id)
        .map_err(profile_error)?;
    for cap in blob_references(&scope, &snapshot)
        .await
        .map_err(profile_error)?
    {
        let mut resolved = Err(StoreError::MissingChunk(cap.id()).into());
        for epoch in (0..=authority.roster.key_epoch).rev() {
            let Ok(crypto) = authority.crypto(epoch) else {
                continue;
            };
            let blobs = BlobStore::new(blob_chunks, &crypto);
            resolved = async {
                // Reachability follows the manifests. Authenticate the payload too
                // so a missing leaf defers both local and blind collection.
                let mut stream = blobs.reader(&cap).await?;
                while stream.next_chunk().await?.is_some() {}
                blobs.reachable_ids(&cap).await
            }
            .await;
            match &resolved {
                Err(error) if sync::wrong_epoch(error) => continue,
                _ => break,
            }
        }
        live.extend(resolved?);
    }
    Ok(())
}

pub(crate) async fn blob_references(
    scope: &LocalScope,
    snapshot: &ScopeSnapshot,
) -> RuntimeResult<Vec<BlobCap>> {
    let mut blobs = Vec::new();
    let reader = scope.reader();
    let read = ReadScopeCx::at(reader, snapshot);
    if snapshot.head().is_some_and(SignedRefHead::is_detached) {
        for signal in read.read_detached_inbox().await? {
            if signal.topic.as_ref() == INBOX_TOPIC {
                let item = decode(&signal.payload)
                    .map_err(|_| StoreError::InvalidFormat("invalid detached inbox item"))?;
                append_inbox_blobs(&mut blobs, item)?;
            }
        }
    }
    append_state_blobs(scope, snapshot, &mut blobs).await?;
    // The stream is append-only over both tiers. Retained snapshots need their
    // own application rows, while their event capabilities are also in this stream.
    for name in snapshot.retained_roots().keys() {
        if let Some((_, retained)) = reader.retained_snapshot(snapshot, name).await? {
            append_state_blobs(scope, &retained, &mut blobs).await?;
        }
    }
    let end = read.event_cursor().await?;
    for first in (1..=end).step_by(EVENT_READ_BATCH) {
        let last = end.min(first.saturating_add(EVENT_READ_BATCH as u64 - 1));
        let page = read.read_events_range(first..=last).await?;
        if page.len() as u64 != last - first + 1 {
            return Err(StoreError::InvalidFormat("incomplete thread timeline").into());
        }
        for (_, raw) in page {
            let event =
                decode(&raw).map_err(|_| StoreError::InvalidFormat("invalid thread timeline"))?;
            match event {
                ThreadEvent::UserMessage { parts, .. } => append_part_blobs(&mut blobs, &parts)?,
                ThreadEvent::ToolResult { output, .. }
                | ThreadEvent::ScriptToolResult { output, .. } => {
                    for media in result_media(&output) {
                        if let Some(reference) = content_reference(&media)
                            .and_then(|reference| reference.strip_prefix("blob:"))
                        {
                            blobs.push(decode_blob_cap(reference)?);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    let mut seen = HashSet::new();
    blobs.retain(|cap| seen.insert(cap.clone()));
    Ok(blobs)
}

async fn append_state_blobs(
    scope: &LocalScope,
    snapshot: &ScopeSnapshot,
    blobs: &mut Vec<BlobCap>,
) -> RuntimeResult<()> {
    let reader = scope.reader();
    for raw in reader
        .range(snapshot, KeyRange::prefix(b"a/"))
        .await?
        .into_values()
    {
        let manifest: ArtifactManifest =
            decode(&raw).map_err(|_| StoreError::InvalidFormat("invalid artifact manifest"))?;
        blobs.extend(manifest.files.into_values().map(|file| BlobCap(file.blob)));
    }
    for raw in reader
        .range(snapshot, KeyRange::prefix(b"script/"))
        .await?
        .into_values()
    {
        let checkpoint: ScriptCheckpoint =
            decode(&raw).map_err(|_| StoreError::InvalidFormat("invalid script checkpoint"))?;
        blobs.extend([BlobCap(checkpoint.source), BlobCap(checkpoint.catalog)]);
        blobs.extend(
            checkpoint
                .program
                .modules
                .into_iter()
                .map(|module| BlobCap(module.source)),
        );
    }
    if let Some(raw) = reader.get(snapshot, STATE).await? {
        let state: AgentState =
            decode(raw.as_ref()).map_err(|_| StoreError::InvalidFormat("invalid agent state"))?;
        append_part_blobs(
            blobs,
            state.pending_messages().flat_map(|message| &message.parts),
        )?;
    }
    for raw in reader
        .range(snapshot, KeyRange::prefix(INBOX))
        .await?
        .into_values()
    {
        let item = decode(&raw).map_err(|_| StoreError::InvalidFormat("invalid inbox item"))?;
        append_inbox_blobs(blobs, item)?;
    }
    Ok(())
}

fn append_inbox_blobs(blobs: &mut Vec<BlobCap>, item: InboxItem) -> RuntimeResult<()> {
    match item {
        InboxItem::SubmitMessage(message) | InboxItem::Steer(message) => {
            append_part_blobs(blobs, &message.parts)
        }
        InboxItem::QueuedMessage(QueuedMessageAction::Add(entry)) => {
            append_part_blobs(blobs, &entry.message.parts)
        }
        _ => Ok(()),
    }
}

fn append_part_blobs<'a>(
    blobs: &mut Vec<BlobCap>,
    parts: impl IntoIterator<Item = &'a MessagePart>,
) -> RuntimeResult<()> {
    for part in parts {
        match part {
            MessagePart::ViewRef(reference) => {
                if let ViewEvidence::Snapshot { blob, .. } = &reference.evidence {
                    blobs.push(BlobCap(blob.clone()));
                }
            }
            MessagePart::Content(
                InputContent::InputImage { file, .. } | InputContent::InputFile { file },
            ) => {
                let encoded =
                    file.reference
                        .strip_prefix("blob:")
                        .ok_or(StoreError::InvalidFormat(
                            "file needs an encrypted blob capability",
                        ))?;
                blobs.push(decode_blob_cap(encoded)?);
            }
            MessagePart::Content(InputContent::ResourceLink { file, .. }) => {
                if let Some(encoded) = file.reference.strip_prefix("blob:") {
                    blobs.push(decode_blob_cap(encoded)?);
                }
            }
            MessagePart::Content(InputContent::InputText { .. }) | MessagePart::Quote { .. } => {}
        }
    }
    Ok(())
}

fn content_reference(content: &InputContent) -> Option<&str> {
    match content {
        InputContent::InputImage { file, .. }
        | InputContent::InputFile { file }
        | InputContent::ResourceLink { file, .. } => Some(&file.reference),
        InputContent::InputText { .. } => None,
    }
}

fn decode_blob_cap(encoded: &str) -> RuntimeResult<BlobCap> {
    let bytes =
        hex::decode(encoded).map_err(|_| StoreError::InvalidFormat("invalid blob capability"))?;
    Ok(BlobCap::decode(&bytes)?)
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
        RoutedSignal, SignalId, TurnCommit, archive_events, claim_and_commit_turn, enqueue_signal,
    };
    use siphon_store::{ChunkId, Durability};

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
            revision: 1,
            files: [(
                "output.txt".into(),
                ArtifactEntry {
                    media_type: "text/plain".into(),
                    size: bytes.len() as u64,
                    blob: blob.0,
                },
            )]
            .into(),
        };
        tx.put(artifact_key(&artifact.id), encode(&artifact).unwrap())
            .unwrap();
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

    #[tokio::test]
    async fn online_mark_keeps_native_archive_segments_and_their_application_blobs() {
        let dir = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(dir.path()).await.unwrap();
        let thread = profile
            .create_thread(NewThread {
                title: "Archived image".into(),
                model: "openai/gpt-4.1-mini".into(),
                workspace: None,
                mode: Mode::Default,
            })
            .await
            .unwrap();
        let scope = profile.scope(thread.scope_id).unwrap();
        let reader = scope.reader();
        let mut tx = scope.begin().await.unwrap();
        let (cap, pin) = BlobStore::new(reader.chunks(), tx.snapshot().crypto())
            .write(b"tool image bytes".as_slice(), Durability::FullSync)
            .await
            .unwrap()
            .into_parts();
        tx.retain(pin);
        let result = ThreadEvent::ToolResult {
            call_id: "call".into(),
            tool_name: "read".into(),
            output: serde_json::json!({
                "type": "image",
                "media_type": "image/png",
                "blob": hex::encode(cap.encode()),
            }),
            is_error: false,
            interrupted: false,
            view_id: None,
            duration_ms: None,
            file_diff: None,
        };
        let clock = profile.clock();
        let claim = claim_and_commit_turn(
            &scope,
            tx,
            clock.now_ms(),
            NonZeroU64::new(60_000).unwrap(),
            TurnCommit {
                event_appends: vec![
                    encode(&result).unwrap(),
                    encode(&ThreadEvent::TurnCancelled).unwrap(),
                ],
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let archived = archive_events(&scope, 2, claim.epoch, clock.now_ms())
            .await
            .unwrap()
            .unwrap();
        let snapshot = reader.snapshot().await.unwrap();
        assert_eq!(
            ReadScopeCx::at(reader, &snapshot)
                .read_latest_events(2)
                .await
                .unwrap()
                .len(),
            1
        );
        let mark = GcCoordinator::new(usize::MAX)
            .mark_pack(reader.chunks(), &profile)
            .await
            .unwrap();
        assert!(mark.roots().contains(&archived.segment.blob.cap.id()));
        assert!(mark.roots().contains(&cap.id()));
    }

    #[tokio::test]
    async fn online_sweep_refuses_marks_after_a_ref_change_or_new_pin() {
        let dir = tempfile::tempdir().unwrap();
        let profile = LocalProfile::init(dir.path()).await.unwrap();
        let catalog = profile.catalog();
        let store = catalog.reader().chunks();
        let gc = GcCoordinator::new(usize::MAX);
        let mark = gc.mark_pack(store, &profile).await.unwrap();
        profile
            .create_thread(NewThread {
                title: "New root".into(),
                model: "openai/gpt-4.1-mini".into(),
                workspace: None,
                mode: Mode::Default,
            })
            .await
            .unwrap();
        assert_eq!(mark.sweep(store).unwrap(), GcOutcome::Stale);

        let mark = gc.mark_pack(store, &profile).await.unwrap();
        let _pin = store.pin_batch(&[ChunkId([7; 32])]).await.unwrap();
        assert_eq!(mark.sweep(store).unwrap(), GcOutcome::Stale);
        assert!(matches!(
            profile.collect_storage().await.unwrap(),
            GcOutcome::Compacted(_)
        ));
    }
}
