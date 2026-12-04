use std::collections::BTreeMap;
use std::num::{NonZeroU64, NonZeroUsize};

use bytes::{BufMut, Bytes, BytesMut};
use octoii_durable_contract::{Cursor, ObjectId};
use octoii_durable_object::{
    AlarmUpdate, BoxFuture, EffectDirective, EffectId, EffectRequest, KvOp as ObjectKvOp,
    ObjectError, ObjectSnapshot, ObjectStore, PersistedEvent, TurnCommit as ObjectTurnCommit,
};
use siphon_db::{KeyRange, Scope, WorkPool};
use siphon_durable::{
    DurableScope, EVENT_PREFIX, KvOp, ReadScopeCx, TurnCommit, claim_and_commit_turn, commit_turn,
};
use siphon_store::{
    AuthVerifier, ChunkStore, DeviceId, Lease, RefHash, RefStore, ScopeId, ScopeKeyResolver,
};

const USER_PREFIX: &[u8] = b"\x01octoii-bridge/v1/kv/";
const IN_FLIGHT_PREFIX: &[u8] = b"\x01octoii-bridge/v1/in-flight/";
const ALARM_KEY: &[u8] = b"\x01octoii-bridge/v1/alarm";
// Activation uses a bounded recent history. The event table retains the full replay range.
const ACTIVATION_HISTORY: u64 = 256;

/// Configuration for one trusted tenant's object-store worker.
pub struct ObjectStoreConfig {
    pub tenant: String,
    pub lease_ms: NonZeroU64,
    pub queue_capacity: NonZeroUsize,
}

/// Adapts the upstream object-store seam to fenced Siphon scope transactions.
///
/// A worker is the storage authority for one upstream single-writer namespace
/// within its tenant. Give independently running hosts different admitted
/// writer identities. A scope's captured parent prevents an external update
/// from being overwritten by an actor whose in-memory snapshot is stale.
pub struct SiphonObjectStore {
    #[cfg(not(target_arch = "wasm32"))]
    commands: async_channel::Sender<native::Command>,
    #[cfg(not(target_arch = "wasm32"))]
    worker: Option<std::thread::JoinHandle<()>>,
    #[cfg(target_arch = "wasm32")]
    local: Box<dyn ObjectStore>,
}

struct Shard<F, N> {
    config: ObjectStoreConfig,
    factory: F,
    now_ms: N,
    parents: BTreeMap<ScopeId, Option<RefHash>>,
}

impl<F, N> Shard<F, N> {
    fn new(config: ObjectStoreConfig, factory: F, now_ms: N) -> Self {
        Self {
            config,
            factory,
            now_ms,
            parents: BTreeMap::new(),
        }
    }
}

impl<F, N, S> Shard<F, N>
where
    F: FnMut(ScopeId) -> Result<S, ObjectError>,
    N: Fn() -> u64,
    S: DurableScope,
{
    fn open(&mut self, id: &ObjectId) -> Result<S, ObjectError> {
        let expected = crate::scope_id(&self.config.tenant, id);
        let scope = (self.factory)(expected)?;
        if scope.id() != expected {
            return Err(storage("scope factory returned a different scope"));
        }
        Ok(scope)
    }

    async fn snapshot(&mut self, id: &ObjectId) -> Result<ObjectSnapshot, ObjectError> {
        let scope = self.open(id)?;
        let base = scope.begin().await.map_err(storage)?;
        let now_ms = (self.now_ms)();
        // The upstream actor delivers Interrupted immediately on activation.
        // Refuse to activate it while a different writer still owns this scope.
        owned_active_lease(
            base.snapshot().head().and_then(|head| head.lease),
            scope.writer(),
            now_ms,
        )?;
        let read = ReadScopeCx::new(&scope, &base);
        let kv = read
            .range(KeyRange::prefix(USER_PREFIX))
            .await
            .map_err(storage)?
            .into_iter()
            .map(|(key, value)| Ok((text_suffix(&key, USER_PREFIX)?, value.to_vec())))
            .collect::<Result<_, ObjectError>>()?;
        let last_cursor = Cursor(read.event_cursor().await.map_err(storage)?);
        let events = read_events(
            &read,
            Cursor(last_cursor.0.saturating_sub(ACTIVATION_HISTORY)),
        )
        .await?;
        let deadline = read
            .get(ALARM_KEY)
            .await
            .map_err(storage)?
            .map(|bytes| decode_deadline(bytes.as_ref()))
            .transpose()?;
        let in_flight_effects = read
            .range(KeyRange::prefix(IN_FLIGHT_PREFIX))
            .await
            .map_err(storage)?
            .into_iter()
            .map(|(key, value)| {
                let id = EffectId(text_suffix(&key, IN_FLIGHT_PREFIX)?);
                let (_, kind, payload) = decode_effect(&value)?;
                Ok(EffectRequest {
                    id,
                    kind: kind.to_owned(),
                    payload: payload.to_vec(),
                })
            })
            .collect::<Result<_, ObjectError>>()?;

        self.parents.insert(scope.id(), base.snapshot().ref_hash());
        Ok(ObjectSnapshot {
            kv,
            last_cursor,
            events,
            pending_alarm_ms: deadline.map(|at| at.saturating_sub((self.now_ms)())),
            in_flight_effects,
        })
    }

    async fn replay(
        &mut self,
        id: &ObjectId,
        since: Cursor,
    ) -> Result<Vec<PersistedEvent>, ObjectError> {
        let scope = self.open(id)?;
        let base = scope.begin().await.map_err(storage)?;
        read_events(&ReadScopeCx::new(&scope, &base), since).await
    }

    async fn commit(&mut self, id: &ObjectId, input: ObjectTurnCommit) -> Result<(), ObjectError> {
        let scope = self.open(id)?;
        let base = scope.begin().await.map_err(storage)?;
        let parent = base.snapshot().ref_hash();
        if self
            .parents
            .get(&scope.id())
            .is_some_and(|expected| *expected != parent)
        {
            return Err(storage("object snapshot is stale"));
        }

        let now_ms = (self.now_ms)();
        let previous = base.snapshot().head();
        let active =
            owned_active_lease(previous.and_then(|head| head.lease), scope.writer(), now_ms)?;
        let epoch = match active {
            Some(lease) => lease.epoch,
            None => previous
                .map_or(0, |head| head.epoch)
                .checked_add(1)
                .ok_or_else(|| storage("scope epoch exhausted"))?,
        };
        let read = ReadScopeCx::new(&scope, &base);
        let cursor = read.event_cursor().await.map_err(storage)?;
        let turn = stage_turn(input, cursor, now_ms, epoch)?;

        let receipt = match active {
            Some(lease) => commit_turn(&scope, base, lease.epoch, now_ms, turn).await,
            None => claim_and_commit_turn(&scope, base, now_ms, self.config.lease_ms, turn).await,
        }
        .map_err(storage)?;
        self.parents.insert(scope.id(), Some(receipt.ref_hash));
        Ok(())
    }
}

fn owned_active_lease(
    lease: Option<Lease>,
    writer: DeviceId,
    now_ms: u64,
) -> Result<Option<Lease>, ObjectError> {
    let lease = lease.filter(|lease| lease.expires_at.physical_ms > now_ms);
    if lease.is_some_and(|lease| lease.owner != writer) {
        return Err(storage("another worker owns the scope lease"));
    }
    Ok(lease)
}

async fn read_events<S: DurableScope>(
    read: &ReadScopeCx<'_, S>,
    since: Cursor,
) -> Result<Vec<PersistedEvent>, ObjectError> {
    Ok(read
        .read_events_since(since.0)
        .await
        .map_err(storage)?
        .into_iter()
        .map(|(cursor, payload)| PersistedEvent {
            cursor: Cursor(cursor),
            payload: payload.to_vec(),
        })
        .collect())
}

/// Wait for a durable event suffix using the key-only ring as a wake source.
///
/// Register before checking the snapshot to cover concurrent commits. A lag
/// reset triggers the same durable cursor scan, so a notification gap cannot
/// become an event gap.
pub async fn wait_for_events<C, R, A, K, W>(
    scope: &Scope<C, R, A, K, W>,
    since: Cursor,
) -> Result<Vec<PersistedEvent>, ObjectError>
where
    C: ChunkStore,
    R: RefStore,
    A: AuthVerifier,
    K: ScopeKeyResolver,
    W: WorkPool,
{
    let mut watch = scope
        .reader()
        .watch_prefix(EVENT_PREFIX)
        .await
        .map_err(storage)?;
    loop {
        let base = scope.begin().await.map_err(storage)?;
        let events = read_events(&ReadScopeCx::new(scope, &base), since).await?;
        if !events.is_empty() {
            return Ok(events);
        }
        if watch.recv().await.map_err(storage)?.is_none() {
            return Ok(Vec::new());
        }
    }
}

fn encode_effect(request: EffectRequest, started_epoch: u64) -> Result<Bytes, ObjectError> {
    let kind_len =
        u32::try_from(request.kind.len()).map_err(|_| storage("effect kind is too long"))?;
    let mut bytes = BytesMut::with_capacity(12 + request.kind.len() + request.payload.len());
    bytes.put_u64(started_epoch);
    bytes.put_u32(kind_len);
    bytes.extend_from_slice(request.kind.as_bytes());
    bytes.extend_from_slice(&request.payload);
    Ok(bytes.freeze())
}

fn decode_effect(value: &[u8]) -> Result<(u64, &str, &[u8]), ObjectError> {
    let (epoch, rest) = value
        .split_first_chunk::<8>()
        .ok_or_else(|| storage("truncated in-flight effect epoch"))?;
    let (kind_len, rest) = rest
        .split_first_chunk::<4>()
        .ok_or_else(|| storage("truncated in-flight effect kind length"))?;
    let (kind, payload) = rest
        .split_at_checked(u32::from_be_bytes(*kind_len) as usize)
        .ok_or_else(|| storage("truncated in-flight effect kind"))?;
    let kind = std::str::from_utf8(kind).map_err(serialization)?;
    Ok((u64::from_be_bytes(*epoch), kind, payload))
}

/// Epoch at which an upstream effect was durably handed off for dispatch.
/// Useful when recovering a stored effect into an API that preserves epochs.
pub async fn started_effect_epoch(
    scope: &impl DurableScope,
    id: &EffectId,
) -> Result<Option<u64>, ObjectError> {
    let base = scope.begin().await.map_err(storage)?;
    ReadScopeCx::new(scope, &base)
        .get(&key_with_prefix(IN_FLIGHT_PREFIX, id.as_str()))
        .await
        .map_err(storage)?
        .map(|value| decode_effect(value.as_ref()).map(|(epoch, _, _)| epoch))
        .transpose()
}

fn stage_turn(
    input: ObjectTurnCommit,
    mut cursor: u64,
    now_ms: u64,
    epoch: u64,
) -> Result<TurnCommit, ObjectError> {
    let mut kv_ops = Vec::with_capacity(
        input.kv_ops.len() + input.effects.len() + input.resolved_effects.len() + 1,
    );
    for op in input.kv_ops {
        kv_ops.push(match op {
            ObjectKvOp::Put { key, value } => KvOp::Put {
                key: key_with_prefix(USER_PREFIX, &key),
                value: value.into(),
            },
            ObjectKvOp::Delete { key } => KvOp::Delete {
                key: key_with_prefix(USER_PREFIX, &key),
            },
        });
    }

    match input.alarm {
        AlarmUpdate::Unchanged => {}
        AlarmUpdate::Set { after_ms } => {
            let due = now_ms
                .checked_add(after_ms)
                .ok_or_else(|| storage("alarm deadline overflow"))?;
            kv_ops.push(KvOp::Put {
                key: Bytes::from_static(ALARM_KEY),
                value: Bytes::copy_from_slice(&due.to_be_bytes()),
            });
        }
        AlarmUpdate::Clear => kv_ops.push(KvOp::Delete {
            key: Bytes::from_static(ALARM_KEY),
        }),
    }

    // The upstream actor invokes its own runner only after the atomic commit
    // succeeds. Persist its in-flight IDs here so activation delivers its
    // Interrupted callback instead of dispatching the request again.
    for effect in input.resolved_effects {
        kv_ops.push(KvOp::Delete {
            key: key_with_prefix(IN_FLIGHT_PREFIX, effect.as_str()),
        });
    }
    for effect in input.effects {
        kv_ops.push(match effect {
            EffectDirective::Schedule(request) => {
                let key = key_with_prefix(IN_FLIGHT_PREFIX, request.id.as_str());
                KvOp::Put {
                    key,
                    value: encode_effect(request, epoch)?,
                }
            }
            EffectDirective::Cancel(id) => KvOp::Delete {
                key: key_with_prefix(IN_FLIGHT_PREFIX, id.as_str()),
            },
        });
    }

    let mut event_appends = Vec::with_capacity(input.events.len());
    for event in input.events {
        cursor = cursor
            .checked_add(1)
            .ok_or_else(|| storage("event cursor exhausted"))?;
        if event.cursor.0 != cursor {
            return Err(storage("nonconsecutive object event cursor"));
        }
        event_appends.push(Bytes::from(event.payload));
    }

    Ok(TurnCommit {
        kv_ops,
        event_appends,
        ..TurnCommit::default()
    })
}

fn key_with_prefix(prefix: &[u8], key: &str) -> Bytes {
    let mut bytes = Vec::with_capacity(prefix.len() + key.len());
    bytes.extend_from_slice(prefix);
    bytes.extend_from_slice(key.as_bytes());
    bytes.into()
}

fn text_suffix(key: &[u8], prefix: &[u8]) -> Result<String, ObjectError> {
    let suffix = key
        .strip_prefix(prefix)
        .ok_or_else(|| storage("object row has an invalid key prefix"))?;
    String::from_utf8(suffix.to_owned()).map_err(serialization)
}

fn decode_deadline(bytes: &[u8]) -> Result<u64, ObjectError> {
    let bytes = bytes
        .try_into()
        .map_err(|_| storage("invalid object alarm deadline"))?;
    Ok(u64::from_be_bytes(bytes))
}

fn storage(error: impl std::fmt::Display) -> ObjectError {
    ObjectError::Storage(error.to_string())
}

fn serialization(error: impl std::fmt::Display) -> ObjectError {
    ObjectError::Serialization(error.to_string())
}

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use std::thread;

    use async_channel::{Receiver, Sender, bounded};

    use super::*;

    pub(super) enum Command {
        Snapshot(ObjectId, Sender<Result<ObjectSnapshot, ObjectError>>),
        Commit(ObjectId, ObjectTurnCommit, Sender<Result<(), ObjectError>>),
        Replay(
            ObjectId,
            Cursor,
            Sender<Result<Vec<PersistedEvent>, ObjectError>>,
        ),
    }

    impl SiphonObjectStore {
        /// Start a bounded, dedicated worker that polls local Siphon futures.
        /// No objects or in-progress Siphon operations cross the thread boundary.
        pub fn spawn<S, F, N>(
            config: ObjectStoreConfig,
            factory: F,
            now_ms: N,
        ) -> Result<Self, ObjectError>
        where
            S: DurableScope + 'static,
            F: FnMut(ScopeId) -> Result<S, ObjectError> + Send + 'static,
            N: Fn() -> u64 + Send + 'static,
        {
            let (commands, incoming) = bounded(config.queue_capacity.get());
            let worker = thread::Builder::new()
                .name("siphon-object-store".to_owned())
                .spawn(move || {
                    let mut shard = Shard::new(config, factory, now_ms);
                    futures_executor::block_on(run(&mut shard, incoming));
                })
                .map_err(storage)?;
            Ok(Self {
                commands,
                worker: Some(worker),
            })
        }

        async fn dispatch<T>(
            &self,
            id: &ObjectId,
            prepare: impl FnOnce(Sender<Result<T, ObjectError>>) -> Command,
        ) -> Result<T, ObjectError> {
            let (reply, received) = bounded(1);
            self.commands
                .send(prepare(reply))
                .await
                .map_err(|_| ObjectError::ActorStopped(id.clone()))?;
            received
                .recv()
                .await
                .map_err(|_| ObjectError::ActorStopped(id.clone()))?
        }
    }

    impl Drop for SiphonObjectStore {
        fn drop(&mut self) {
            self.commands.close();
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }

    async fn run<F, N, S>(shard: &mut Shard<F, N>, incoming: Receiver<Command>)
    where
        S: DurableScope,
        F: FnMut(ScopeId) -> Result<S, ObjectError>,
        N: Fn() -> u64,
    {
        while let Ok(command) = incoming.recv().await {
            match command {
                Command::Snapshot(id, reply) => {
                    let _ = reply.try_send(shard.snapshot(&id).await);
                }
                Command::Commit(id, turn, reply) => {
                    let _ = reply.try_send(shard.commit(&id, turn).await);
                }
                Command::Replay(id, since, reply) => {
                    let _ = reply.try_send(shard.replay(&id, since).await);
                }
            }
        }
    }

    impl ObjectStore for SiphonObjectStore {
        fn load_snapshot<'a>(
            &'a self,
            id: &'a ObjectId,
        ) -> BoxFuture<'a, Result<ObjectSnapshot, ObjectError>> {
            Box::pin(async move {
                self.dispatch(id, |reply| Command::Snapshot(id.clone(), reply))
                    .await
            })
        }

        fn commit_turn<'a>(
            &'a self,
            id: &'a ObjectId,
            commit: ObjectTurnCommit,
        ) -> BoxFuture<'a, Result<(), ObjectError>> {
            Box::pin(async move {
                self.dispatch(id, |reply| Command::Commit(id.clone(), commit, reply))
                    .await
            })
        }

        fn read_events_since<'a>(
            &'a self,
            id: &'a ObjectId,
            since: Cursor,
        ) -> BoxFuture<'a, Result<Vec<PersistedEvent>, ObjectError>> {
            Box::pin(async move {
                self.dispatch(id, |reply| Command::Replay(id.clone(), since, reply))
                    .await
            })
        }
    }
}

#[cfg(target_arch = "wasm32")]
mod wasm {
    use super::*;

    struct Local<F, N>(async_lock::Mutex<Shard<F, N>>);

    impl SiphonObjectStore {
        /// Serialize a tenant's transactions on a single-threaded Wasm host.
        pub fn local<S, F, N>(config: ObjectStoreConfig, factory: F, now_ms: N) -> Self
        where
            S: DurableScope + 'static,
            F: FnMut(ScopeId) -> Result<S, ObjectError> + 'static,
            N: Fn() -> u64 + 'static,
        {
            Self {
                local: Box::new(Local(async_lock::Mutex::new(Shard::new(
                    config, factory, now_ms,
                )))),
            }
        }
    }

    impl<F, N, S> ObjectStore for Local<F, N>
    where
        S: DurableScope,
        F: FnMut(ScopeId) -> Result<S, ObjectError> + 'static,
        N: Fn() -> u64 + 'static,
    {
        fn load_snapshot<'a>(
            &'a self,
            id: &'a ObjectId,
        ) -> BoxFuture<'a, Result<ObjectSnapshot, ObjectError>> {
            Box::pin(async move { self.0.lock().await.snapshot(id).await })
        }

        fn commit_turn<'a>(
            &'a self,
            id: &'a ObjectId,
            commit: ObjectTurnCommit,
        ) -> BoxFuture<'a, Result<(), ObjectError>> {
            Box::pin(async move { self.0.lock().await.commit(id, commit).await })
        }

        fn read_events_since<'a>(
            &'a self,
            id: &'a ObjectId,
            since: Cursor,
        ) -> BoxFuture<'a, Result<Vec<PersistedEvent>, ObjectError>> {
            Box::pin(async move { self.0.lock().await.replay(id, since).await })
        }
    }

    impl ObjectStore for SiphonObjectStore {
        fn load_snapshot<'a>(
            &'a self,
            id: &'a ObjectId,
        ) -> BoxFuture<'a, Result<ObjectSnapshot, ObjectError>> {
            self.local.load_snapshot(id)
        }

        fn commit_turn<'a>(
            &'a self,
            id: &'a ObjectId,
            commit: ObjectTurnCommit,
        ) -> BoxFuture<'a, Result<(), ObjectError>> {
            self.local.commit_turn(id, commit)
        }

        fn read_events_since<'a>(
            &'a self,
            id: &'a ObjectId,
            since: Cursor,
        ) -> BoxFuture<'a, Result<Vec<PersistedEvent>, ObjectError>> {
            self.local.read_events_since(id, since)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_repeated_event_ids_and_overflowed_alarm_deadlines() {
        let event = PersistedEvent {
            cursor: Cursor(2),
            payload: Vec::new(),
        };
        let input = ObjectTurnCommit {
            events: vec![event.clone(), event],
            ..Default::default()
        };
        assert!(stage_turn(input, 1, 100, 1).is_err());

        let input = ObjectTurnCommit {
            alarm: AlarmUpdate::Set { after_ms: 1 },
            ..Default::default()
        };
        assert!(stage_turn(input, 0, u64::MAX, 1).is_err());
    }

    #[test]
    fn stores_effect_epoch_next_to_opaque_payload() {
        let effect = EffectRequest {
            id: EffectId::new("job"),
            kind: "copy".to_owned(),
            payload: vec![0, 1, 255],
        };
        let encoded = encode_effect(effect, 17).unwrap();
        assert_eq!(
            decode_effect(&encoded).unwrap(),
            (17, "copy", &[0, 1, 255][..])
        );
        assert!(decode_effect(&encoded[..13]).is_err());
    }

    #[cfg(not(target_arch = "wasm32"))]
    mod native {
        use std::future::{Future, poll_fn};
        use std::pin::pin;
        use std::sync::Arc;
        use std::task::Poll;

        use ed25519_dalek::SigningKey;
        use futures_executor::block_on;
        use siphon_db::{InlineWorkPool, NodeCache, ScopeConfig, ScopeReader};
        use siphon_store::{
            CipherSuite, Codec, Durability, EncryptedChunkAccess, HlcTimestamp, MemStore, Padding,
            Permission, ScopeKey, StaticMembership,
        };

        use super::*;

        type Backend = Arc<MemStore>;
        type Membership = Arc<StaticMembership>;
        type TestScope = Scope<Backend, Backend, Membership, Membership>;

        fn fixture() -> (SiphonObjectStore, ObjectId, TestScope) {
            let backend = Arc::new(MemStore::new());
            let factory = {
                let backend = Arc::clone(&backend);
                move |scope_id| {
                    let signer = SigningKey::from_bytes(&[9; 32]);
                    let writer = DeviceId(signer.verifying_key().to_bytes());
                    let mut membership = StaticMembership::new();
                    membership.insert_scope_key(scope_id, 0, ScopeKey([3; 32]));
                    membership.set_permissions(
                        scope_id,
                        writer,
                        [
                            Permission::Read,
                            Permission::Write,
                            Permission::AcquireLease,
                        ],
                    );
                    let membership = Arc::new(membership);
                    Scope::new(
                        ScopeReader::new(
                            EncryptedChunkAccess::new(
                                Arc::clone(&backend),
                                Arc::clone(&membership),
                                CipherSuite::XChaCha20Poly1305,
                                Codec::None,
                                Padding::None,
                            ),
                            Arc::clone(&backend),
                            Arc::clone(&membership),
                            ScopeConfig::new(scope_id),
                            Arc::new(NodeCache::default()),
                        ),
                        signer,
                        InlineWorkPool,
                    )
                }
            };
            let worker_factory = factory.clone();
            let tenant = String::from("tenant");
            let id = ObjectId::new("counter", "a");
            let scope = factory(crate::scope_id(&tenant, &id));
            let store = SiphonObjectStore::spawn(
                ObjectStoreConfig {
                    tenant,
                    lease_ms: NonZeroU64::new(100).unwrap(),
                    queue_capacity: NonZeroUsize::new(4).unwrap(),
                },
                move |scope| Ok(worker_factory(scope)),
                || 20,
            )
            .unwrap();
            (store, id, scope)
        }

        #[test]
        fn an_eventless_turn_cannot_overwrite_a_newer_external_parent() {
            let (store, id, scope) = fixture();
            block_on(async {
                assert!(store.load_snapshot(&id).await.unwrap().kv.is_empty());
                let mut tx = scope.begin().await.unwrap();
                tx.put(
                    key_with_prefix(USER_PREFIX, "other"),
                    Bytes::from_static(b"new"),
                )
                .unwrap();
                scope
                    .commit(
                        tx,
                        HlcTimestamp {
                            physical_ms: 10,
                            ..HlcTimestamp::default()
                        },
                        Durability::FullSync,
                    )
                    .await
                    .unwrap();
                let error = store
                    .commit_turn(
                        &id,
                        ObjectTurnCommit {
                            kv_ops: vec![ObjectKvOp::Delete {
                                key: String::from("other"),
                            }],
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap_err();
                assert_eq!(error, storage("object snapshot is stale"));
                assert_eq!(store.load_snapshot(&id).await.unwrap().kv["other"], b"new");
            });
        }

        #[test]
        fn event_wait_uses_cross_reader_ring_wakes_and_durable_cursor_replay() {
            let (store, id, scope) = fixture();
            block_on(async {
                let _ = store.load_snapshot(&id).await.unwrap();
                let mut pending = pin!(wait_for_events(&scope, Cursor::ZERO));
                assert!(
                    poll_fn(|cx| Poll::Ready(pending.as_mut().poll(cx)))
                        .await
                        .is_pending()
                );
                let first = PersistedEvent {
                    cursor: Cursor(1),
                    payload: b"first".to_vec(),
                };
                let second = PersistedEvent {
                    cursor: Cursor(2),
                    payload: b"second".to_vec(),
                };
                store
                    .commit_turn(
                        &id,
                        ObjectTurnCommit {
                            events: vec![first.clone(), second.clone()],
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
                assert_eq!(pending.await.unwrap(), [first, second.clone()]);
                assert_eq!(
                    store.read_events_since(&id, Cursor(1)).await.unwrap(),
                    [second]
                );
            });
        }
    }
}
