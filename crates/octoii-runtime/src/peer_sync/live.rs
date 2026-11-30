//! Drive both directions of a SY v2 scope on its existing control and bulk lanes.

use std::{
    collections::{BTreeMap, HashSet, VecDeque},
    io,
    sync::Arc,
    time::Duration,
};

use bytes::{BufMut, Bytes, BytesMut};
use futures_util::{StreamExt as _, future::LocalBoxFuture, stream::FuturesUnordered};
use siphon_store::{
    ChunkId, ChunkPin, ChunkStore, Durability, MAX_WIRE_CHUNK_LEN, PackStore, RefHash, RefStore,
    SignedRefHead, StoreError, WatchFilter,
};
use siphon_sync::{
    ApplyOutcome, ChunkBytes, MAX_DELTA_BYTES, SyncAction, SyncFrame, TransferId, WireChunk,
};
use tokio::{
    sync::{Mutex, OwnedSemaphorePermit, Semaphore, mpsc, oneshot},
    time::{Instant, MissedTickBehavior, interval, sleep_until, timeout},
};

use super::{
    transfer::{MergeMode, PeerScope, Session, mark_blobs, verify_blobs},
    wire::{BULK_LIMIT, CONTROL_LIMIT, SyncStream, SyncWriter},
};
use crate::{Error, Result};

const REFRESH: Duration = Duration::from_millis(250);
const IO_DEADLINE: Duration = Duration::from_secs(120);
const BLOB_PREFIX: &[u8] = b"OB\x01";

pub(super) enum Side {
    Initiator(mpsc::Sender<Result<()>>),
    Acceptor,
}

pub(super) async fn follow_scope(
    scope: &PeerScope,
    authorize: impl Fn() -> Result<()>,
    control: SyncStream,
    bulk: SyncStream,
    side: Side,
) -> Result<()> {
    let reader = scope.scope.reader();
    let refs = reader
        .refs()
        .watch_refs(WatchFilter::Scope(scope.scope.id()));
    let session = scope.session()?;
    let (control_write, control_read) = control.split();
    let (bulk_write, bulk_read) = bulk.split();
    let (control, control_frames) = SendFrames::new(CONTROL_LIMIT * 4);
    let (bulk, bulk_frames) = SendFrames::new(BULK_LIMIT);
    let driver = Route {
        scope,
        authorize: &authorize,
        session,
        offered: BTreeMap::new(),
        received: BTreeMap::new(),
        last_head: None,
        previous_head: None,
        detached: None,
        control,
        bulk,
        blob_credit: Arc::new(Semaphore::new(1)),
    };
    tokio::select! {
        result = Box::pin(driver.drive(refs, control_read, bulk_read, side)) => result,
        result = write_frames(control_write, control_frames, &authorize) => result,
        result = write_frames(bulk_write, bulk_frames, &authorize) => result,
    }
}

struct Outbound {
    body: Bytes,
    _blob_credit: Option<OwnedSemaphorePermit>,
    _lane_credit: OwnedSemaphorePermit,
}

struct SendFrames {
    frames: mpsc::Sender<Outbound>,
    bytes: Arc<Semaphore>,
}

impl SendFrames {
    fn new(limit: usize) -> (Self, mpsc::Receiver<Outbound>) {
        let (frames, incoming) = mpsc::channel(64);
        (
            Self {
                frames,
                bytes: Arc::new(Semaphore::new(limit)),
            },
            incoming,
        )
    }

    fn send(&self, body: Bytes, blob: Option<OwnedSemaphorePermit>) -> Result<()> {
        let bytes = u32::try_from(body.len().max(1)).map_err(|_| StoreError::Overflow)?;
        let permit = Arc::clone(&self.bytes)
            .try_acquire_many_owned(bytes)
            .map_err(|_| StoreError::Overflow)?;
        let frame = Outbound {
            body,
            _blob_credit: blob,
            _lane_credit: permit,
        };
        self.frames.try_send(frame).map_err(|error| match error {
            mpsc::error::TrySendError::Full(_) => StoreError::Overflow.into(),
            mpsc::error::TrySendError::Closed(_) => Error::RuntimeStopped,
        })
    }
}
type BlobReply = oneshot::Sender<siphon_store::Result<Bytes>>;
type Applied = (TransferId, ApplyOutcome);

struct Route<'a, A> {
    scope: &'a PeerScope,
    authorize: &'a A,
    session: Session<'a>,
    offered: BTreeMap<TransferId, Graph>,
    received: BTreeMap<TransferId, Inbound>,
    last_head: Option<SignedRefHead>,
    previous_head: Option<(RefHash, SignedRefHead)>,
    detached: Option<TransferId>,
    control: SendFrames,
    bulk: SendFrames,
    blob_credit: Arc<Semaphore>,
}

struct Graph {
    parent: Option<RefHash>,
    nodes: HashSet<ChunkId>,
    blobs: HashSet<ChunkId>,
    _pin: ChunkPin,
    opened: Instant,
}

struct Inbound {
    pins: ChunkPin,
    opened: Instant,
}

impl Default for Inbound {
    fn default() -> Self {
        Self {
            pins: ChunkPin::default(),
            opened: Instant::now(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lane {
    Control,
    Bulk,
}

struct BlobRequest {
    transfer: TransferId,
    id: ChunkId,
    reply: BlobReply,
}

enum Bootstrap {
    AcceptorOffers,
    InitiatorWaits(mpsc::Sender<Result<()>>),
    InitiatorOffers(mpsc::Sender<Result<()>>),
    AcceptorWaits,
    Following,
}

impl<A: Fn() -> Result<()>> Route<'_, A> {
    async fn drive(
        mut self,
        mut refs: siphon_store::RefWatch,
        mut control: super::wire::SyncReader,
        mut bulk: super::wire::SyncReader,
        side: Side,
    ) -> Result<()> {
        let mut refresh = interval(REFRESH);
        refresh.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let (requests, mut requested) = mpsc::channel::<BlobRequest>(1);
        let mut request: Option<BlobRequest> = None;
        let mut applied = FuturesUnordered::<LocalBoxFuture<'_, Result<Applied>>>::new();
        let mut bootstrap = match side {
            Side::Acceptor => {
                self.publish_current().await?;
                self.publish_detached().await?;
                Bootstrap::AcceptorOffers
            }
            Side::Initiator(ready) => Bootstrap::InitiatorWaits(ready),
        };
        let deadline = Instant::now() + IO_DEADLINE;
        loop {
            self.flush().await?;
            if self.offered.is_empty() {
                bootstrap = match bootstrap {
                    Bootstrap::AcceptorOffers => {
                        self.finish_bootstrap_offer()?;
                        Bootstrap::AcceptorWaits
                    }
                    Bootstrap::InitiatorOffers(ready) => {
                        self.finish_bootstrap_offer()?;
                        let _ = ready.try_send(Ok(()));
                        Bootstrap::Following
                    }
                    stage => stage,
                };
            }
            let following = matches!(bootstrap, Bootstrap::Following);
            let actions = tokio::select! {
                raw = control.message() => {
                    let raw = raw?;
                    if raw.is_empty() {
                        (self.authorize)()?;
                        if !self.received.is_empty() || !applied.is_empty() {
                            return Err(StoreError::InvalidFormat("peer bootstrap ended before its offers settled").into());
                        }
                        self.publish_current().await?;
                        self.publish_detached().await?;
                        bootstrap = match bootstrap {
                            Bootstrap::InitiatorWaits(ready) => Bootstrap::InitiatorOffers(ready),
                            Bootstrap::AcceptorWaits => Bootstrap::Following,
                            _ => return Err(StoreError::InvalidFormat("unexpected peer bootstrap marker").into()),
                        };
                        continue;
                    }
                    if let Some(frame) = blob_frame(&raw)? {
                        self.serve_blob(frame).await?;
                        continue;
                    }
                    self.handle_frame(raw, Lane::Control)?
                }
                raw = bulk.message() => {
                    let raw = raw?;
                    (self.authorize)()?;
                    if let Some(frame) = blob_frame(&raw)? {
                        complete_blob(request.take(), frame)?;
                        continue;
                    }
                    self.handle_frame(raw, Lane::Bulk)?
                }
                Some(next) = requested.recv(), if request.is_none() => {
                    (self.authorize)()?;
                    self.queue(&self.control, SyncFrame::Want {
                        transfer: next.transfer,
                        chunks: vec![ChunkBytes { id: next.id, bytes: MAX_WIRE_CHUNK_LEN as u32 }],
                    }, Some(BlobMessage::Request))?;
                    request = Some(next);
                    continue;
                }
                Some(done) = applied.next(), if !applied.is_empty() => {
                    let (transfer, outcome) = done?;
                    self.session.confirm_apply(transfer, outcome)?
                }
                update = refs.recv(), if following => {
                    update.ok_or(Error::RuntimeStopped)?;
                    self.publish_current().await?;
                    continue;
                }
                _ = refresh.tick() => {
                    if self.offered.values().any(|graph| graph.opened.elapsed() >= IO_DEADLINE)
                        || self.received.values().any(|graph| graph.opened.elapsed() >= IO_DEADLINE)
                    {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "peer sync transfer stalled").into());
                    }
                    self.session.set_receive_credit(self.scope.receive_credit());
                    if following {
                        self.publish_detached().await?;
                    }
                    continue;
                }
                _ = sleep_until(deadline), if !following => {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "peer scope bootstrap stalled").into());
                }
            };
            let mode = if following {
                MergeMode::Live
            } else {
                MergeMode::Bootstrap
            };
            self.perform(actions, &requests, &mut applied, mode).await?;
        }
    }

    fn finish_bootstrap_offer(&self) -> Result<()> {
        self.control.send(Bytes::new(), None)
    }

    async fn publish_current(&mut self) -> Result<()> {
        let scope = &self.scope.scope;
        let Some(head) = scope.reader().refs().get_ref(scope.id()).await? else {
            return Ok(());
        };
        (self.authorize)()?;
        if self.last_head.as_ref() != Some(&head) {
            self.session.publish_local_head(head.clone())?;
            self.previous_head = self
                .last_head
                .replace(head)
                .map(|head| Ok::<_, StoreError>((head.hash()?, head)))
                .transpose()?;
        }
        Ok(())
    }

    async fn publish_detached(&mut self) -> Result<()> {
        let scope = &self.scope.scope;
        let Some(head) = scope
            .reader()
            .refs()
            .get_branch_ref(scope.id(), scope.writer())
            .await?
        else {
            return Ok(());
        };
        let transfer = TransferId {
            scope: scope.id(),
            head: head.hash()?,
        };
        if self.detached != Some(transfer)
            && self
                .detached
                .is_none_or(|pending| !self.offered.contains_key(&pending))
        {
            (self.authorize)()?;
            self.session.offer_detached(head)?;
            self.detached = Some(transfer);
        }
        Ok(())
    }

    fn handle_frame(&mut self, raw: Bytes, lane: Lane) -> Result<Vec<SyncAction>> {
        (self.authorize)()?;
        let frame = SyncFrame::decode(raw).map_err(io::Error::other)?;
        if !frame.belongs_to_scope(self.scope.scope.id()) || frame.is_bulk() != (lane == Lane::Bulk)
        {
            return Err(StoreError::Unauthorized.into());
        }
        let settled = match &frame {
            SyncFrame::TransferDone(transfer) => Some(*transfer),
            _ => None,
        };
        let actions = self.session.handle_frame(frame)?;
        if let Some(id) = settled {
            self.offered.remove(&id);
        }
        Ok(actions)
    }

    async fn flush(&mut self) -> Result<()> {
        while let Some(frame) = self.session.poll_control_frame() {
            if let SyncFrame::Head { transfer, head } | SyncFrame::LiveHead { transfer, head } =
                &frame
                && !self.offered.contains_key(transfer)
            {
                let graph = self.retain_offer(SignedRefHead::decode(head)?).await?;
                self.offered.insert(*transfer, graph);
            }
            if let SyncFrame::Fetch { transfer, .. } = &frame {
                self.received.entry(*transfer).or_default();
            }
            self.queue(&self.control, frame, None)?;
        }
        while let Some(frame) = self.session.poll_bulk_frame() {
            self.queue(&self.bulk, frame, None)?;
        }
        Ok(())
    }

    fn queue(
        &self,
        channel: &SendFrames,
        frame: SyncFrame,
        blob: Option<BlobMessage>,
    ) -> Result<()> {
        let body = frame.encode().map_err(io::Error::other)?;
        match blob {
            None => channel.send(body, None),
            Some(blob) => {
                let mut payload = BytesMut::with_capacity(BLOB_PREFIX.len() + body.len());
                payload.put_slice(BLOB_PREFIX);
                payload.put_slice(&body);
                let credit = match blob {
                    BlobMessage::Request => None,
                    BlobMessage::Response(credit) => Some(credit),
                };
                channel.send(payload.freeze(), credit)
            }
        }
    }

    async fn retain_offer(&self, head: SignedRefHead) -> Result<Graph> {
        let scope = &self.scope.scope;
        let reader = scope.reader();
        let parent = match head.parents.as_slice() {
            [parent] => Some(*parent),
            _ => None,
        };
        let snapshot = reader.snapshot_at(Some(head)).await?;
        let nodes = reader.reachable_ids(&snapshot, usize::MAX).await?;
        let mut blobs = HashSet::new();
        mark_blobs(&self.scope.authority, scope, &snapshot, &mut blobs).await?;
        let ids: Vec<_> = nodes.union(&blobs).copied().collect();
        let pin = reader.chunks().pin_batch(&ids).await?;
        Ok(Graph {
            parent,
            nodes,
            blobs,
            _pin: pin,
            opened: Instant::now(),
        })
    }

    async fn perform<'a>(
        &mut self,
        actions: Vec<SyncAction>,
        requests: &mpsc::Sender<BlobRequest>,
        applied: &mut FuturesUnordered<LocalBoxFuture<'a, Result<Applied>>>,
        mode: MergeMode,
    ) -> Result<()>
    where
        Self: 'a,
    {
        let store = self.scope.scope.reader().chunks();
        let mut actions = VecDeque::from(actions);
        while let Some(action) = actions.pop_front() {
            (self.authorize)()?;
            match action {
                SyncAction::Prepare {
                    transfer,
                    base,
                    inline_credit,
                    ..
                } => {
                    let graph = self
                        .offered
                        .get(&transfer)
                        .ok_or(StoreError::Unauthorized)?;
                    let bundle = self.inline_bundle(graph, base, inline_credit).await?;
                    self.session.start_live_transfer(transfer, bundle)?;
                }
                SyncAction::Serve { transfer, ids } => {
                    authorized_chunks(&self.offered, transfer, &ids)?;
                    let chunks = read_chunks(store, &ids).await?;
                    self.session.provide_chunks(transfer, chunks)?;
                }
                SyncAction::Read { transfer, ids } => {
                    self.received
                        .entry(transfer)
                        .or_default()
                        .pins
                        .extend(store.pin_batch(&ids).await?);
                    let wires = store.get_batch(&ids).await?;
                    actions.extend(
                        self.session
                            .provide_local(transfer, ids.into_iter().zip(wires).collect())?,
                    );
                }
                SyncAction::Store { transfer, chunks } => {
                    let chunks: Vec<_> = chunks
                        .into_iter()
                        .map(|chunk| (chunk.id, chunk.wire))
                        .collect();
                    let ids: Vec<_> = chunks.iter().map(|(id, _)| *id).collect();
                    self.received
                        .entry(transfer)
                        .or_default()
                        .pins
                        .extend(store.pin_batch(&ids).await?);
                    store.put_batch(&chunks, Durability::FullSync).await?;
                    actions.extend(self.session.confirm_stored(transfer, &ids)?);
                }
                SyncAction::Apply { transfer, head, .. } => {
                    let pins = self.received.remove(&transfer).unwrap_or_default().pins;
                    applied.push(Box::pin(verify_and_apply(
                        self.scope,
                        self.authorize,
                        requests.clone(),
                        transfer,
                        *head,
                        pins,
                        mode,
                    )));
                }
                SyncAction::ServeSnapshot { .. } | SyncAction::Rebuild { .. } => {
                    return Err(StoreError::InvalidFormat("unexpected snapshot sync action").into());
                }
            }
        }
        Ok(())
    }

    async fn inline_bundle(
        &self,
        graph: &Graph,
        base: Option<RefHash>,
        credit: u32,
    ) -> Result<Vec<WireChunk>> {
        // The SY delta limit measures authenticated commits, not just bytes.
        // An exact direct parent bounds this transfer to one commit.
        let Some(base) = base.filter(|base| graph.parent == Some(*base) && credit > 0) else {
            return Ok(Vec::new());
        };
        let reader = self.scope.scope.reader();
        if let Some((_, head)) = self
            .previous_head
            .as_ref()
            .filter(|(hash, _)| *hash == base)
        {
            let snapshot = reader.snapshot_at(Some(head.clone())).await?;
            let previous = reader.reachable_ids(&snapshot, usize::MAX).await?;
            return inline_graph(reader.chunks(), &graph.nodes, &previous, credit).await;
        }
        Ok(Vec::new())
    }

    async fn serve_blob(&self, frame: SyncFrame) -> Result<()> {
        let SyncFrame::Want { transfer, chunks } = frame else {
            return Err(StoreError::InvalidFormat("expected a peer blob request").into());
        };
        let [want] = chunks.as_slice() else {
            return Err(StoreError::InvalidFormat("expected a single peer blob address").into());
        };
        (self.authorize)()?;
        authorized_chunks(&self.offered, transfer, &[want.id])?;
        let credit = Arc::clone(&self.blob_credit)
            .try_acquire_owned()
            .map_err(|_| StoreError::Overflow)?;
        let chunks = read_chunks(self.scope.scope.reader().chunks(), &[want.id]).await?;
        if chunks[0].wire.len() > want.bytes as usize {
            return Err(StoreError::Overflow.into());
        }
        self.queue(
            &self.bulk,
            SyncFrame::Chunks { transfer, chunks },
            Some(BlobMessage::Response(credit)),
        )
    }
}

async fn write_frames(
    mut stream: SyncWriter,
    mut frames: mpsc::Receiver<Outbound>,
    authorize: &impl Fn() -> Result<()>,
) -> Result<()> {
    while let Some(outbound) = frames.recv().await {
        authorize()?;
        timeout(IO_DEADLINE, stream.send(outbound.body))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "peer sync lane stalled"))??;
    }
    Err(Error::RuntimeStopped)
}

enum BlobMessage {
    Request,
    Response(OwnedSemaphorePermit),
}

fn blob_frame(raw: &Bytes) -> Result<Option<SyncFrame>> {
    if raw.starts_with(BLOB_PREFIX) {
        return Ok(Some(
            SyncFrame::decode(raw.slice(BLOB_PREFIX.len()..)).map_err(io::Error::other)?,
        ));
    }
    Ok(None)
}

fn complete_blob(request: Option<BlobRequest>, frame: SyncFrame) -> Result<()> {
    let request = request.ok_or(StoreError::Unauthorized)?;
    let SyncFrame::Chunks {
        transfer,
        mut chunks,
    } = frame
    else {
        return Err(StoreError::InvalidFormat("expected a peer blob response").into());
    };
    if transfer != request.transfer || chunks.len() != 1 {
        return Err(StoreError::IntegrityMismatch.into());
    }
    let chunk = chunks.pop().unwrap();
    if chunk.id != request.id
        || chunk.wire.len() > MAX_WIRE_CHUNK_LEN
        || ChunkId::of(&chunk.wire) != request.id
    {
        return Err(StoreError::IntegrityMismatch.into());
    }
    request
        .reply
        .send(Ok(chunk.wire))
        .map_err(|_| Error::RuntimeStopped)
}

fn authorized_chunks(
    offered: &BTreeMap<TransferId, Graph>,
    transfer: TransferId,
    ids: &[ChunkId],
) -> Result<()> {
    if offered.get(&transfer).is_none_or(|graph| {
        ids.iter()
            .any(|id| !graph.nodes.contains(id) && !graph.blobs.contains(id))
    }) {
        return Err(StoreError::Unauthorized.into());
    }
    Ok(())
}

async fn read_chunks(store: &PackStore, ids: &[ChunkId]) -> Result<Vec<WireChunk>> {
    let batch = store.get_batch(ids).await?;
    if batch.len() != ids.len() {
        return Err(StoreError::IntegrityMismatch.into());
    }
    ids.iter()
        .copied()
        .zip(batch)
        .map(|(id, wire)| {
            Ok(WireChunk {
                id,
                wire: wire.ok_or(StoreError::MissingChunk(id))?,
            })
        })
        .collect()
}

async fn inline_graph(
    store: &PackStore,
    nodes: &HashSet<ChunkId>,
    previous: &HashSet<ChunkId>,
    credit: u32,
) -> Result<Vec<WireChunk>> {
    let mut remaining = (credit as usize).min(MAX_DELTA_BYTES);
    let mut bundle = Vec::new();
    for &id in nodes.difference(previous) {
        if remaining == 0 {
            return Ok(Vec::new());
        }
        let chunk = read_chunks(store, &[id])
            .await?
            .pop()
            .ok_or(StoreError::MissingChunk(id))?;
        let Some(next) = remaining.checked_sub(chunk.wire.len()) else {
            return Ok(Vec::new());
        };
        remaining = next;
        bundle.push(chunk);
    }
    Ok(bundle)
}

async fn verify_and_apply(
    scope: &PeerScope,
    authorize: &impl Fn() -> Result<()>,
    requests: mpsc::Sender<BlobRequest>,
    transfer: TransferId,
    head: SignedRefHead,
    pins: ChunkPin,
    mode: MergeMode,
) -> Result<Applied> {
    let reader = scope.scope.reader();
    let snapshot = reader.snapshot_at(Some(head.clone())).await?;
    let chunks = LiveBlobChunks {
        store: reader.chunks(),
        transfer,
        requests,
        pins: Mutex::new(pins),
    };
    verify_blobs(&scope.authority, &scope.scope, &snapshot, &chunks).await?;
    authorize()?;
    Ok((transfer, scope.apply(head, mode).await?))
}

struct LiveBlobChunks<'a> {
    store: &'a PackStore,
    transfer: TransferId,
    requests: mpsc::Sender<BlobRequest>,
    pins: Mutex<ChunkPin>,
}

impl ChunkStore for LiveBlobChunks<'_> {
    async fn get_batch(&self, ids: &[ChunkId]) -> siphon_store::Result<Vec<Option<Bytes>>> {
        let mut pins = self.pins.lock().await;
        pins.extend(self.store.pin_batch(ids).await?);
        let mut batch = self.store.get_batch(ids).await?;
        for (&id, wire) in ids.iter().zip(&mut batch) {
            if wire.is_some() {
                continue;
            }
            let (reply, result) = oneshot::channel();
            self.requests
                .send(BlobRequest {
                    transfer: self.transfer,
                    id,
                    reply,
                })
                .await
                .map_err(io::Error::other)?;
            let bytes = timeout(IO_DEADLINE, result)
                .await
                .map_err(io::Error::other)?
                .map_err(io::Error::other)??;
            self.store
                .put_batch(&[(id, bytes.clone())], Durability::FullSync)
                .await?;
            *wire = Some(bytes);
        }
        Ok(batch)
    }

    async fn put_batch(&self, _: &[(ChunkId, Bytes)], _: Durability) -> siphon_store::Result<()> {
        Err(StoreError::ReadOnly)
    }

    async fn has_batch(&self, ids: &[ChunkId]) -> siphon_store::Result<Vec<bool>> {
        self.store.has_batch(ids).await
    }

    async fn delete_batch(&self, _: &[ChunkId]) -> siphon_store::Result<()> {
        Err(StoreError::ReadOnly)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writer_byte_budget_counts_the_frame_mid_write() {
        let (lane, mut writes) = SendFrames::new(7);
        lane.send(Bytes::from_static(b"1234567"), None).unwrap();
        let writing = writes.try_recv().unwrap();
        assert!(matches!(
            lane.send(Bytes::from_static(b"x"), None),
            Err(Error::Store(StoreError::Overflow))
        ));
        drop(writing);
        lane.send(Bytes::from_static(b"x"), None).unwrap();
        assert_eq!(writes.try_recv().unwrap().body, Bytes::from_static(b"x"));
    }
}
