use bytes::Bytes;
use siphon_db::{KeyRange, Scope, ScopeSnapshot, WorkPool};
use siphon_durable::{Clock, DurableEngine, EffectRunner, RoutedSignal, SignalId, SignalReceipt};
use siphon_store::{
    AuthVerifier, ChunkStore, Durability, HlcTimestamp, RefStore, ScopeKeyResolver,
};

use super::{AgentError, AgentMachine, INBOX_TOPIC, InboxItem, ThreadEvent};
use crate::schema::{EVENTS, INBOX, decode, encode, inbox_key};

/// Publish an input to the thread inbox under the substrate's current writer fence.
pub async fn submit_inbox<C, R, A, K, W>(
    scope: &Scope<C, R, A, K, W>,
    mut at: HlcTimestamp,
    item: &InboxItem,
) -> Result<Bytes, AgentError>
where
    C: ChunkStore,
    R: RefStore,
    A: AuthVerifier,
    K: ScopeKeyResolver,
    W: WorkPool,
{
    let tx = scope.begin().await?;
    if let Some(head) = tx.snapshot().head().filter(|head| head.hlc >= at) {
        at.observe(head.hlc, at.physical_ms)?;
    }
    let key = inbox_key(at, scope.writer());
    let mut tx = tx;
    tx.put(key.clone(), encode(item)?);
    scope.commit(tx, at, Durability::FullSync).await?;
    Ok(key)
}

/// Forward the inbox in HLC order using Siphon's durable signal receipts.
///
/// The handler removes each inbox row in the same transaction as the resulting
/// timeline update. A crashed forwarder can retry without duplicating input.
pub async fn drain_inbox<C, R, A, K, W, T, E>(
    scope: &Scope<C, R, A, K, W>,
    engine: &mut DurableEngine<'_, C, R, A, K, W, AgentMachine, T, E>,
) -> Result<usize, AgentError>
where
    C: ChunkStore,
    R: RefStore,
    A: AuthVerifier,
    K: ScopeKeyResolver,
    W: WorkPool,
    T: Clock,
    E: EffectRunner,
{
    let mut queued = 0;
    let snapshot = scope.snapshot().await?;
    for key in scope
        .read_range(&snapshot, KeyRange::prefix(INBOX))
        .await?
        .into_keys()
    {
        if engine.accept_signal(inbox_signal(scope.id(), key)).await? == SignalReceipt::Queued {
            queued += 1;
        }
    }
    Ok(queued)
}

/// Build a notification for a committed inbox key. Online callers may deliver
/// it immediately to the lease holder. The holder also discovers it by scan.
pub fn inbox_signal(scope: siphon_store::ScopeId, key: Bytes) -> RoutedSignal {
    let hash = blake3::derive_key("octoii/v2/inbox-signal", &key);
    RoutedSignal {
        id: SignalId(*hash.first_chunk().expect("signal ID fits in a BLAKE3 hash")),
        target: scope,
        topic: Bytes::from_static(INBOX_TOPIC),
        payload: key,
    }
}

pub async fn read_timeline<C, R, A, K, W>(
    scope: &Scope<C, R, A, K, W>,
    snapshot: &ScopeSnapshot,
) -> Result<Vec<(u64, ThreadEvent)>, AgentError>
where
    C: ChunkStore,
    R: RefStore,
    A: AuthVerifier,
    K: ScopeKeyResolver,
    W: WorkPool,
{
    scope
        .read_range(snapshot, KeyRange::prefix(EVENTS))
        .await?
        .into_iter()
        .map(|(key, value)| {
            let seq = key
                .strip_prefix(EVENTS)
                .and_then(|suffix| suffix.try_into().ok())
                .map(u64::from_be_bytes)
                .ok_or(AgentError::Invalid("noncanonical event key"))?;
            Ok((seq, decode(&value)?))
        })
        .collect()
}
