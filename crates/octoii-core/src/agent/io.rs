use std::ops::RangeInclusive;

use bytes::Bytes;
use siphon_db::{KeyRange, Scope, ScopeSnapshot, ScopeTx, WorkPool};
use siphon_durable::{
    Clock, DetachedScope, DurableEngine, DurableError, DurableReader, EffectRunner, ReadScopeCx,
    RoutedSignal, SignalId, SignalReceipt, enqueue_signal, post_detached_signal,
};
use siphon_store::{
    AuthVerifier, ChunkStore, DeviceId, Durability, HlcTimestamp, RefStore, ScopeKeyResolver,
};

use super::{AgentError, AgentMachine, INBOX_TOPIC, InboxItem, LOCAL_INBOX_TOPIC, ThreadEvent};
use crate::compaction::Window;
use crate::schema::{INBOX, decode, encode, inbox_key};

/// Publish an offline proposal even when the canonical head has another device's lease.
pub async fn submit_inbox(
    scope: &impl DetachedScope,
    mut at: HlcTimestamp,
    item: &InboxItem,
) -> Result<Bytes, AgentError> {
    loop {
        let mut tx = scope.begin_non_fenced().await?;
        let key = stage_inbox(&mut tx, &mut at, scope.writer(), item)?;
        let published = if has_foreign_lease(&tx, scope.writer()) {
            match post_offline(scope, at, item).await {
                Ok(()) => return Ok(key),
                Err(DurableError::Db(siphon_db::DbError::Conflict(_))) => continue,
                Err(error) => return Err(error.into()),
            }
        } else {
            scope.commit(tx, at).await
        };
        match published {
            Ok(_) => return Ok(key),
            Err(siphon_db::DbError::Conflict(_)) => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

/// Write a detached inbox proposal using a cached foreign lease, without a canonical write.
pub async fn propose_inbox(
    mirror: &impl DetachedScope,
    mut at: HlcTimestamp,
    item: &InboxItem,
) -> Result<Option<Bytes>, AgentError> {
    loop {
        let mut tx = mirror.begin_non_fenced().await?;
        if !has_foreign_lease(&tx, mirror.writer()) {
            return Ok(None);
        }
        let key = stage_inbox(&mut tx, &mut at, mirror.writer(), item)?;
        match post_offline(mirror, at, item).await {
            Ok(()) => return Ok(Some(key)),
            Err(DurableError::Db(siphon_db::DbError::Conflict(_))) => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

async fn post_offline(
    scope: &impl DetachedScope,
    at: HlcTimestamp,
    item: &InboxItem,
) -> Result<(), DurableError> {
    let invalid = |error: AgentError| siphon_durable::HandlerError::new(error.to_string());
    let signal = if let InboxItem::Signal(signal) = item {
        signal.routed(scope.id()).map_err(invalid)?
    } else {
        // Native detached drains admit rows by SignalId. Keep one writer's
        // queue controls in HLC order, including submissions in the same ms.
        let physical = at.physical_ms.to_be_bytes();
        if physical[..2] != [0; 2] {
            return Err(DurableError::Overflow);
        }
        let sender = blake3::hash(&scope.writer().0);
        let mut id = [0; 16];
        id[..6].copy_from_slice(&physical[2..]);
        id[6..10].copy_from_slice(&at.logical.to_be_bytes());
        id[10..].copy_from_slice(&sender.as_bytes()[..6]);
        RoutedSignal {
            id: SignalId(id),
            target: scope.id(),
            topic: Bytes::from_static(INBOX_TOPIC),
            payload: encode(item).map_err(AgentError::from).map_err(invalid)?,
        }
    };
    post_detached_signal(scope, &signal, at.physical_ms).await?;
    Ok(())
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
        at.observe(head.hlc, at.physical_ms)
            .map_err(siphon_store::StoreError::from)?;
    }
    let key = inbox_key(*at, device);
    tx.put(key.clone(), encode(item)?)?;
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
        tx.delete(key.clone())?;
        let mut at = HlcTimestamp {
            physical_ms: clock.now_ms(),
            logical: 0,
            node_id: u32::from_be_bytes(scope.writer().0[..4].try_into().expect("device ID width")),
        };
        if let Some(head) = tx.snapshot().head() {
            at.observe(head.hlc, clock.now_ms())
                .map_err(siphon_store::StoreError::from)?;
        }
        match scope.commit(tx, at, Durability::FullSync).await {
            Ok(_) => return Ok(()),
            Err(siphon_db::DbError::Conflict(_)) => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

/// Build a notification for a committed inbox key. Online callers may deliver
/// it immediately to the lease holder. The holder also discovers it by scan.
pub fn inbox_signal(scope: siphon_store::ScopeId, key: Bytes) -> RoutedSignal {
    let hash = blake3::derive_key("octoii/v1/inbox-signal", &key);
    RoutedSignal {
        id: SignalId(*hash.first_chunk().expect("signal ID fits in a BLAKE3 hash")),
        target: scope,
        topic: Bytes::from_static(LOCAL_INBOX_TOPIC),
        payload: key,
    }
}

pub async fn read_timeline(
    scope: &impl DurableReader,
    snapshot: &ScopeSnapshot,
) -> Result<Vec<(u64, ThreadEvent)>, AgentError> {
    read_timeline_range(&ReadScopeCx::at(scope, snapshot), 1..=u64::MAX).await
}

pub async fn read_timeline_entry(
    scope: &impl DurableReader,
    snapshot: &ScopeSnapshot,
    seq: u64,
) -> Result<Option<ThreadEvent>, AgentError> {
    Ok(
        read_timeline_range(&ReadScopeCx::at(scope, snapshot), seq..=seq)
            .await?
            .into_iter()
            .next()
            .map(|(_, event)| event),
    )
}

pub async fn read_timeline_tail(
    scope: &impl DurableReader,
    snapshot: &ScopeSnapshot,
    limit: usize,
) -> Result<Vec<(u64, ThreadEvent)>, AgentError> {
    decode_timeline(
        ReadScopeCx::at(scope, snapshot)
            .read_latest_events(limit)
            .await,
    )
}

/// Storage reads used to build a model context window.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ContextReadMode {
    /// Read the active suffix and its retained input.
    #[default]
    Bounded,
    /// Read from the first event through the same cursor before applying the window.
    FullHistory,
}

/// Read the events needed for a model window at one verified snapshot.
/// Both modes stop at the inclusive end of the range.
///
/// Compaction appends its recap after the cut and can retain one earlier input
/// that was visible when the recap was written. Any subsequent revert that
/// affects the recap or its retained input is in the active suffix.
pub async fn read_window_events(
    scope: &impl DurableReader,
    snapshot: &ScopeSnapshot,
    range: RangeInclusive<u64>,
    mode: ContextReadMode,
) -> Result<Vec<(u64, ThreadEvent)>, AgentError> {
    if range.is_empty() {
        return Ok(Vec::new());
    }
    let read = ReadScopeCx::at(scope, snapshot);
    if mode == ContextReadMode::FullHistory {
        return read_timeline_range(&read, 1..=*range.end()).await;
    }
    let start = *range.start();
    let mut events = read_timeline_range(&read, range).await?;
    if start > 1
        && let Some(seq) = Window::new(&events, start)
            .carried_user
            .filter(|seq| *seq < start)
    {
        let retained = read_timeline_range(&read, seq..=seq)
            .await?
            .pop()
            .ok_or(AgentError::Invalid("compaction retained input is missing"))?;
        events.insert(0, retained);
    }
    Ok(events)
}

async fn read_timeline_range(
    read: &ReadScopeCx<'_, impl DurableReader>,
    range: RangeInclusive<u64>,
) -> Result<Vec<(u64, ThreadEvent)>, AgentError> {
    decode_timeline(read.read_events_range(range).await)
}

fn decode_timeline(
    events: Result<Vec<(u64, Bytes)>, DurableError>,
) -> Result<Vec<(u64, ThreadEvent)>, AgentError> {
    events
        .map_err(|error| match error {
            DurableError::Db(error) => AgentError::Db(error),
            error => AgentError::Durable(error),
        })?
        .into_iter()
        .map(|(seq, value)| Ok((seq, decode(&value)?)))
        .collect()
}
