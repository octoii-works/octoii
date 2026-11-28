use bytes::Bytes;
use siphon_db::{KeyRange, Scope, ScopeReader, ScopeSnapshot, ScopeTx, WorkPool};
use siphon_durable::{
    Clock, DurableEngine, EffectRunner, RoutedSignal, SignalId, SignalReceipt, enqueue_signal,
};
use siphon_store::{
    AuthVerifier, ChunkStore, DeviceId, Durability, HlcTimestamp, RefStore, ScopeKeyResolver,
};

use super::{
    AgentError, AgentMachine, INBOX_TOPIC, InboxItem, ThreadEvent, VIEW_INBOX_TOPIC,
    ViewInboxNotice,
};
use crate::schema::{EVENTS, INBOX, decode, encode, inbox_key};

/// Publish an offline proposal even when the canonical head has another device's lease.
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
    loop {
        let mut tx = scope.begin_non_fenced().await?;
        let key = stage_inbox(&mut tx, &mut at, scope.writer(), item)?;
        let published = if has_foreign_lease(&tx, scope.writer()) {
            scope
                .commit_non_fenced(
                    tx,
                    at,
                    &crate::schema::thread_policies(),
                    Durability::FullSync,
                )
                .await
        } else {
            scope.commit(tx, at, Durability::FullSync).await
        };
        match published {
            Ok(_) => return Ok(key),
            Err(siphon_db::DbError::Conflict) => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

/// Write a detached inbox proposal using a cached foreign lease, without a canonical write.
pub async fn propose_inbox<C, R, A, K, W>(
    mirror: &Scope<C, R, A, K, W>,
    mut at: HlcTimestamp,
    item: &InboxItem,
) -> Result<Option<Bytes>, AgentError>
where
    C: ChunkStore,
    R: RefStore,
    A: AuthVerifier,
    K: ScopeKeyResolver,
    W: WorkPool,
{
    loop {
        let mut tx = mirror.begin_non_fenced().await?;
        if !has_foreign_lease(&tx, mirror.writer()) {
            return Ok(None);
        }
        let key = stage_inbox(&mut tx, &mut at, mirror.writer(), item)?;
        match mirror
            .commit_non_fenced(
                tx,
                at,
                &crate::schema::thread_policies(),
                Durability::FullSync,
            )
            .await
        {
            Ok(_) => return Ok(Some(key)),
            Err(siphon_db::DbError::Conflict) => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

fn has_foreign_lease(tx: &ScopeTx, device: DeviceId) -> bool {
    tx.snapshot()
        .head()
        .and_then(|head| head.lease)
        .is_some_and(|lease| lease.owner != device)
}

fn stage_inbox(
    tx: &mut ScopeTx,
    at: &mut HlcTimestamp,
    device: DeviceId,
    item: &InboxItem,
) -> Result<Bytes, AgentError> {
    if let Some(head) = tx.snapshot().head().filter(|head| head.hlc >= *at) {
        at.observe(head.hlc, at.physical_ms)?;
    }
    let key = inbox_key(*at, device);
    tx.put(key.clone(), encode(item)?);
    Ok(key)
}

/// Forward the inbox in HLC order using Siphon's durable signal receipts.
///
/// The handler removes each inbox row in the same transaction as the resulting
/// timeline update. A crashed forwarder can retry without duplicating input.
pub async fn drain_inbox<C, R, A, K, W, T, E>(
    scope: &Scope<C, R, A, K, W>,
    engine: &mut DurableEngine<'_, Scope<C, R, A, K, W>, AgentMachine, T, E>,
    clock: &T,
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
    let snapshot = scope.reader().snapshot().await?;
    for (key, bytes) in scope
        .reader()
        .range(&snapshot, KeyRange::prefix(INBOX))
        .await?
    {
        let item: InboxItem = decode(&bytes)?;
        let signal = delivery(scope.id(), key.clone(), &item)?;
        if engine.accept_signal(signal).await? == SignalReceipt::Queued {
            queued += 1;
        }
        if matches!(item, InboxItem::Signal(_)) {
            remove_relay(scope, key, clock).await?;
        }
    }
    Ok(queued)
}

/// Pump inputs while DurableEngine::run owns its engine. Native receipts make
/// a crash between enqueue and envelope deletion safe to retry.
pub async fn forward_inbox<C, R, A, K, W, T>(
    scope: &Scope<C, R, A, K, W>,
    clock: &T,
) -> Result<usize, AgentError>
where
    C: ChunkStore,
    R: RefStore,
    A: AuthVerifier,
    K: ScopeKeyResolver,
    W: WorkPool,
    T: Clock,
{
    let snapshot = scope.reader().snapshot().await?;
    let mut queued = 0;
    for (key, bytes) in scope
        .reader()
        .range(&snapshot, KeyRange::prefix(INBOX))
        .await?
    {
        let item: InboxItem = decode(&bytes)?;
        if enqueue_signal(scope, clock, delivery(scope.id(), key.clone(), &item)?).await?
            == SignalReceipt::Queued
        {
            queued += 1;
        }
        if matches!(item, InboxItem::Signal(_)) {
            remove_relay(scope, key, clock).await?;
        }
    }
    Ok(queued)
}
fn delivery(
    scope: siphon_store::ScopeId,
    key: Bytes,
    item: &InboxItem,
) -> Result<RoutedSignal, AgentError> {
    match item {
        InboxItem::Signal(signal) => signal.routed(scope),
        InboxItem::SetViewVisibility { id, .. } => {
            let payload = encode(&ViewInboxNotice {
                key: key.to_vec(),
                id: id.clone(),
            })?;
            let mut delivery = inbox_signal(scope, key);
            delivery.topic = Bytes::from_static(VIEW_INBOX_TOPIC);
            delivery.payload = payload;
            Ok(delivery)
        }
        _ => Ok(inbox_signal(scope, key)),
    }
}
async fn remove_relay<C, R, A, K, W, T>(
    scope: &Scope<C, R, A, K, W>,
    key: Bytes,
    clock: &T,
) -> Result<(), AgentError>
where
    C: ChunkStore,
    R: RefStore,
    A: AuthVerifier,
    K: ScopeKeyResolver,
    W: WorkPool,
    T: Clock,
{
    loop {
        let mut tx = scope.begin().await?;
        if scope.get_in(&tx, &key).await?.is_none() {
            return Ok(());
        }
        tx.delete(key.clone());
        let mut at = HlcTimestamp {
            physical_ms: clock.now_ms(),
            logical: 0,
            node_id: u32::from_be_bytes(scope.writer().0[..4].try_into().expect("device ID width")),
        };
        if let Some(head) = tx.snapshot().head() {
            at.observe(head.hlc, clock.now_ms())?;
        }
        match scope.commit(tx, at, Durability::FullSync).await {
            Ok(_) => return Ok(()),
            Err(siphon_db::DbError::Conflict) => continue,
            Err(error) => return Err(error.into()),
        }
    }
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

pub async fn read_timeline<C, R, A, K>(
    scope: &ScopeReader<C, R, A, K>,
    snapshot: &ScopeSnapshot,
) -> Result<Vec<(u64, ThreadEvent)>, AgentError>
where
    C: ChunkStore,
    R: RefStore,
    A: AuthVerifier,
    K: ScopeKeyResolver,
{
    scope
        .range(snapshot, KeyRange::prefix(EVENTS))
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
