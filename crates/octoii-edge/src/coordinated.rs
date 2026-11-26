use std::io;
use std::time::Duration;

use siphon_db::{DbError, Scope, WorkPool};
use siphon_store::{
    AuthVerifier, CasOutcome, ChunkStore, Durability, Lease, RefHash, RefStore, RefWatch, ScopeId,
    ScopeKeyResolver, SignedRefHead, StoreError, WatchFilter,
};
use tokio::sync::Mutex;

use crate::transport::{ConnectedHub, unix_millis};
use crate::{EdgeError, EdgeSyncClient, HubCredential, Result};

/// A single scope whose ref authority is the hub, with a verified local mirror.
///
/// The outer Siphon Scope shares the mirror's chunk store and membership.
/// Publish the initial ref explicitly before opening the execution scope.
/// Reads and writes through this adapter fail closed if the hub is offline.
pub struct HubCoordinatedRefStore<C, R, A, K, W> {
    mirror: Scope<C, R, A, K, W>,
    client: EdgeSyncClient,
    credential: HubCredential,
    membership: (A, K),
    serial: Mutex<()>,
}

impl<C, R, A, K, W> HubCoordinatedRefStore<C, R, A, K, W> {
    pub fn new(
        mirror: Scope<C, R, A, K, W>,
        client: EdgeSyncClient,
        credential: HubCredential,
        membership: (A, K),
    ) -> Self {
        Self {
            mirror,
            client,
            credential,
            membership,
            serial: Mutex::new(()),
        }
    }
}

impl<C: ChunkStore, R: RefStore, A: AuthVerifier, K: ScopeKeyResolver, W: WorkPool>
    HubCoordinatedRefStore<C, R, A, K, W>
{
    fn check_scope(&self, scope: ScopeId) -> siphon_store::Result<()> {
        if scope != self.mirror.id() {
            return Err(StoreError::Unauthorized);
        }
        Ok(())
    }

    async fn remote_head(&self, current: Option<SignedRefHead>) -> Result<SignedRefHead> {
        let mut hub = self.client.hub(self.mirror.id(), &self.credential).await?;
        let previous = current.as_ref().map(SignedRefHead::hash).transpose()?;
        for _ in 0..3 {
            let head = hub.head().await?.ok_or(EdgeError::Protocol(
                "coordinated scope needs a published initial ref",
            ))?;
            if previous == Some(head.hash()?) {
                return Ok(head);
            }
            let result = hub
                .receive(
                    self.mirror.reader().chunks(),
                    (&self.membership.0, &self.membership.1),
                    head,
                )
                .await;
            match result {
                Ok((head, _retention)) => {
                    self.update_mirror(&mut hub, current.as_ref(), &head)
                        .await?;
                    return Ok(head);
                }
                Err(EdgeError::Conflict) => {}
                Err(error) => return Err(error),
            }
        }
        Err(EdgeError::Conflict)
    }

    async fn update_mirror(
        &self,
        hub: &mut ConnectedHub<'_>,
        current: Option<&SignedRefHead>,
        latest: &SignedRefHead,
    ) -> Result<()> {
        match self
            .mirror
            .adopt_head(latest.clone(), Durability::FullSync)
            .await
        {
            Ok(_) => return Ok(()),
            Err(DbError::Store(StoreError::EpochFenced)) if current.is_some() => {}
            Err(error) => return Err(error.into()),
        }
        replay_lease_history(
            &self.mirror,
            hub,
            current.expect("the mirror has an earlier lease"),
            latest,
        )
        .await
    }

    async fn publish(&self, expected: RefHash, next: SignedRefHead) -> Result<CasOutcome> {
        if !next.parents.contains(&expected) {
            return Err(EdgeError::Protocol(
                "coordinated writes extend the authoritative head",
            ));
        }
        let mut hub = self.client.hub(self.mirror.id(), &self.credential).await?;
        let hash = next.hash()?;
        let snapshot = self.mirror.reader().snapshot_at(Some(next.clone())).await?;
        // Siphon sorts merge parents by hash. The authoritative head must be
        // among them, and every additional history must be durable before CAS.
        let ids: Vec<_> = self
            .mirror
            .reader()
            .reachable_ids(
                &snapshot,
                if next.parents.len() > 1 {
                    usize::MAX
                } else {
                    0
                },
            )
            .await?
            .into_iter()
            .collect();
        let _retention = self.mirror.reader().chunks().pin_batch(&ids).await?;
        hub.upload(self.mirror.reader().chunks(), &ids).await?;
        match hub.cas(Some(expected), &next).await {
            Ok(()) => {}
            Err(EdgeError::Conflict) => {
                return Ok(CasOutcome::Conflict {
                    current: hub.head().await?,
                });
            }
            Err(error) => return Err(error),
        }
        self.mirror.adopt_head(next, Durability::FullSync).await?;
        Ok(CasOutcome::Committed(hash))
    }

    fn active_budget(&self, lease: Option<Lease>) -> Result<Option<Duration>> {
        let Some(lease) = lease.filter(|lease| lease.owner == self.mirror.writer()) else {
            return Ok(None);
        };
        let remaining = lease.expires_at.physical_ms.saturating_sub(unix_millis()?);
        Ok((remaining > 0).then_some(Duration::from_millis(remaining)))
    }
}

pub(crate) async fn replay_lease_history<C, R, A, K, W>(
    scope: &Scope<C, R, A, K, W>,
    hub: &mut ConnectedHub<'_>,
    current: &SignedRefHead,
    latest: &SignedRefHead,
) -> Result<()>
where
    C: ChunkStore,
    R: RefStore,
    A: AuthVerifier,
    K: ScopeKeyResolver,
    W: WorkPool,
{
    let target = current.hash()?;
    let mut chain = vec![latest.clone()];
    // Siphon rejects a jump over a lease renewal after the locally observed
    // expiry. Replay accepted head transitions through the same Scope CAS.
    while let Some(head) = chain.last() {
        if head.parents.contains(&target) {
            break;
        }
        let mut predecessor = None;
        for &parent in &head.parents {
            let Some(candidate) = hub.historical_head(parent).await? else {
                continue;
            };
            let version = (candidate.epoch, candidate.seq);
            if version >= (head.epoch, head.seq) || version <= (current.epoch, current.seq) {
                continue;
            }
            if predecessor
                .as_ref()
                .is_none_or(|previous: &SignedRefHead| version > (previous.epoch, previous.seq))
            {
                predecessor = Some(candidate);
            }
        }
        chain.push(predecessor.ok_or(EdgeError::Protocol("missing authoritative lease history"))?);
    }
    for head in chain.into_iter().rev() {
        scope.adopt_head(head, Durability::FullSync).await?;
    }
    Ok(())
}

impl<C: ChunkStore, R: RefStore, A: AuthVerifier, K: ScopeKeyResolver, W: WorkPool> RefStore
    for HubCoordinatedRefStore<C, R, A, K, W>
{
    async fn get_branch_ref(
        &self,
        scope: ScopeId,
        writer: siphon_store::DeviceId,
    ) -> siphon_store::Result<Option<SignedRefHead>> {
        self.check_scope(scope)?;
        self.mirror
            .reader()
            .refs()
            .get_branch_ref(scope, writer)
            .await
    }

    async fn cas_branch_ref(
        &self,
        scope: ScopeId,
        expected: Option<RefHash>,
        head: SignedRefHead,
        durability: Durability,
    ) -> siphon_store::Result<CasOutcome> {
        self.check_scope(scope)?;
        self.mirror
            .reader()
            .refs()
            .cas_branch_ref(scope, expected, head, durability)
            .await
    }

    async fn get_ref(&self, scope: ScopeId) -> siphon_store::Result<Option<SignedRefHead>> {
        self.check_scope(scope)?;
        let _serial = self.serial.lock().await;
        let current = self.mirror.reader().refs().get_ref(scope).await?;
        let lease = current.as_ref().and_then(|head| head.lease);
        let budget = self.active_budget(lease).map_err(store_error)?;
        let head = before_lease_expiry(budget, Box::pin(self.remote_head(current)))
            .await
            .map_err(store_error)?;
        Ok(Some(head))
    }

    async fn cas_ref(
        &self,
        scope: ScopeId,
        expected: Option<RefHash>,
        next: SignedRefHead,
        _durability: Durability,
    ) -> siphon_store::Result<CasOutcome> {
        self.check_scope(scope)?;
        let expected = expected.ok_or(StoreError::Unauthorized)?;
        let _serial = self.serial.lock().await;
        let current = self.mirror.reader().refs().get_ref(scope).await?;
        if current.as_ref().map(SignedRefHead::hash).transpose()? != Some(expected) {
            return Ok(CasOutcome::Conflict { current });
        }
        let lease = current
            .and_then(|head| head.lease)
            .filter(|lease| lease.epoch == next.epoch);
        let budget = self
            .active_budget(lease.or(next.lease))
            .map_err(store_error)?;
        before_lease_expiry(budget, Box::pin(self.publish(expected, next)))
            .await
            .map_err(store_error)
    }

    async fn list_refs(&self) -> siphon_store::Result<Vec<(ScopeId, RefHash)>> {
        let scope = self.mirror.id();
        match self.get_ref(scope).await? {
            Some(head) => Ok(vec![(scope, head.hash()?)]),
            None => Ok(Vec::new()),
        }
    }

    fn watch_refs(&self, filter: WatchFilter) -> RefWatch {
        self.mirror.reader().refs().watch_refs(match filter {
            WatchFilter::All => WatchFilter::Scope(self.mirror.id()),
            filter => filter,
        })
    }
}

async fn before_lease_expiry<T>(
    budget: Option<Duration>,
    operation: impl Future<Output = Result<T>>,
) -> Result<T> {
    match budget {
        Some(budget) => tokio::time::timeout(budget, operation)
            .await
            .map_err(|_| StoreError::EpochFenced)?,
        None => operation.await,
    }
}

fn store_error(error: EdgeError) -> StoreError {
    match error {
        EdgeError::Store(error) | EdgeError::Database(DbError::Store(error)) => error,
        EdgeError::Unauthorized => StoreError::Unauthorized,
        EdgeError::Conflict | EdgeError::Database(DbError::Conflict) => StoreError::EpochFenced,
        error => StoreError::Io(io::Error::other(error)),
    }
}

#[cfg(all(test, feature = "host"))]
mod tests {
    use std::num::NonZeroU64;
    use std::sync::Arc;

    use bytes::Bytes;
    use ed25519_dalek::SigningKey;
    use siphon_db::{InlineWorkPool, MergePolicies, MergePolicy, ScopeConfig, ScopeTx};
    use siphon_durable::{
        Clock, Directive, DurableEngine, DurableEvent, DurableHandler, EffectId, EffectRunner,
        HandlerError,
    };
    use siphon_store::{
        CipherSuite, Codec, DeviceId, EncryptedChunkAccess, HlcTimestamp, MemStore, Padding,
        Permission, ScopeKey, StaticMembership,
    };
    use tokio::net::TcpListener;

    use super::*;
    use crate::{SyncHubHandler, serve_sync_tcp};

    const ID: ScopeId = ScopeId([5; 16]);
    type Membership = Arc<StaticMembership>;

    struct Handler;

    impl DurableHandler for Handler {
        fn handle(
            &mut self,
            _: &mut ScopeTx,
            _: DurableEvent,
        ) -> std::result::Result<Vec<Directive>, HandlerError> {
            Ok(Vec::new())
        }
    }

    struct Runner;

    impl EffectRunner for Runner {
        async fn run(
            &self,
            _: ScopeId,
            _: EffectId,
            _: Bytes,
            _: Bytes,
        ) -> std::result::Result<Bytes, Bytes> {
            panic!("the test only drives lease acquisition")
        }
    }

    #[derive(Clone, Copy)]
    struct ClockAt(u64);

    impl Clock for ClockAt {
        fn now_ms(&self) -> u64 {
            self.0
        }
        async fn sleep_until(&self, _: u64) {}
    }

    fn at(physical_ms: u64) -> HlcTimestamp {
        HlcTimestamp {
            physical_ms,
            logical: 0,
            node_id: 0,
        }
    }

    fn scope<R>(
        store: Arc<MemStore>,
        refs: R,
        auth: &Membership,
        signer: &SigningKey,
    ) -> Scope<Arc<MemStore>, R, Membership, Membership> {
        let access = EncryptedChunkAccess::new(
            store,
            Arc::clone(auth),
            CipherSuite::default(),
            Codec::None,
            Padding::None,
        );
        Scope::new(
            siphon_db::ScopeReader::new(
                access,
                refs,
                Arc::clone(auth),
                ScopeConfig::new(ID),
                std::sync::Arc::new(siphon_db::NodeCache::default()),
            ),
            signer.clone(),
            InlineWorkPool,
        )
    }

    type Coordinated = HubCoordinatedRefStore<
        Arc<MemStore>,
        Arc<MemStore>,
        Membership,
        Membership,
        InlineWorkPool,
    >;

    fn peer(
        client: EdgeSyncClient,
        store: Arc<MemStore>,
        auth: &Membership,
        signer: &SigningKey,
    ) -> Scope<Arc<MemStore>, Coordinated, Membership, Membership> {
        let mirror = scope(Arc::clone(&store), Arc::clone(&store), auth, signer);
        let credential = HubCredential::new(signer.clone(), None, 0);
        let refs = HubCoordinatedRefStore::new(
            mirror,
            client,
            credential,
            (Arc::clone(auth), Arc::clone(auth)),
        );
        scope(store, refs, auth, signer)
    }

    #[tokio::test]
    async fn one_winner_and_a_mirror_can_replay_missed_renewals() {
        let first = SigningKey::from_bytes(&[11; 32]);
        let second = SigningKey::from_bytes(&[12; 32]);
        let mut auth = StaticMembership::new();
        let mut public = StaticMembership::new();
        for signer in [&first, &second] {
            let device = DeviceId(signer.verifying_key().to_bytes());
            let permissions = [
                Permission::Read,
                Permission::Write,
                Permission::AcquireLease,
            ];
            auth.set_permissions(ID, device, permissions);
            public.set_permissions(ID, device, permissions);
        }
        auth.insert_scope_key(ID, 0, ScopeKey([19; 32]));
        let auth = Arc::new(auth);
        let hub_store = Arc::new(MemStore::new());
        let hub = SyncHubHandler::new(Arc::clone(&hub_store), public);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = EdgeSyncClient::tcp(listener.local_addr().unwrap());
        let exercise = async {
            let first_store = Arc::new(MemStore::new());
            let second_store = Arc::new(MemStore::new());
            let initial = scope(
                Arc::clone(&first_store),
                Arc::clone(&first_store),
                &auth,
                &first,
            );
            let mut tx = initial.begin().await.unwrap();
            tx.put("thread", "seed");
            let now = unix_millis().unwrap();
            initial
                .commit(tx, at(now - 10), Durability::FullSync)
                .await
                .unwrap();
            client
                .sync_scope(
                    &initial,
                    &HubCredential::new(first.clone(), None, 0),
                    (&auth, &auth),
                    at(now),
                    &MergePolicies::new(MergePolicy::LwwHlc),
                )
                .await
                .unwrap();

            let a = peer(client.clone(), first_store, &auth, &first);
            let b = peer(client.clone(), second_store, &auth, &second);
            let duration = NonZeroU64::new(15_000).unwrap();
            let mut engine_a = DurableEngine::new(&a, Handler, ClockAt(now), Runner, duration);
            let mut engine_b = DurableEngine::new(&b, Handler, ClockAt(now), Runner, duration);
            let (left, right) = tokio::join!(engine_a.acquire(), engine_b.acquire());
            let (winner, observer) = match (left.unwrap(), right.unwrap()) {
                (Some(1), None) => (&a, &b),
                (None, Some(1)) => (&b, &a),
                outcomes => panic!("expected exactly one lease winner, got {outcomes:?}"),
            };
            let observed = observer.reader().snapshot().await.unwrap();
            let old = observed.head().unwrap().lease.unwrap();
            let mut fast = DurableEngine::new(
                observer,
                Handler,
                ClockAt(old.expires_at.physical_ms + 1),
                Runner,
                duration,
            );
            assert_eq!(fast.acquire().await.unwrap(), None);

            let first_renewal = Lease {
                expires_at: at(old.expires_at.physical_ms + 10_000),
                ..old
            };
            let mut tx = winner.begin().await.unwrap();
            tx.put("first", "renewal");
            winner
                .commit_lease(tx, at(now + 1), first_renewal, Durability::FullSync)
                .await
                .unwrap();
            let mut tx = winner.begin().await.unwrap();
            tx.put("second", "renewal");
            let latest = winner
                .commit_lease(
                    tx,
                    at(old.expires_at.physical_ms + 1),
                    first_renewal,
                    Durability::FullSync,
                )
                .await
                .unwrap();

            let mirror = &observer.reader().refs().mirror;
            assert_eq!(
                mirror.reader().snapshot().await.unwrap().ref_hash(),
                observed.ref_hash()
            );
            assert_eq!(
                observer.reader().snapshot().await.unwrap().ref_hash(),
                Some(latest.hash)
            );
            let caught_up = mirror.reader().snapshot().await.unwrap();
            assert_eq!(caught_up.ref_hash(), Some(latest.hash));
            assert_eq!(
                mirror
                    .reader()
                    .get(&caught_up, b"second")
                    .await
                    .unwrap()
                    .unwrap()
                    .as_ref(),
                b"renewal"
            );
            assert_eq!(
                hub_store
                    .get_ref(ID)
                    .await
                    .unwrap()
                    .unwrap()
                    .hash()
                    .unwrap(),
                latest.hash
            );
        };
        tokio::select! {
            result = serve_sync_tcp(listener, &hub) => panic!("server stopped: {result:?}"),
            _ = exercise => {},
        }
    }
}
