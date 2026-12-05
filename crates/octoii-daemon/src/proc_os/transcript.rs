//! Bounded live delivery alongside the authoritative, paged Proc log.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, VecDeque},
    rc::{Rc, Weak},
    time::Duration,
};

use octoii_client::proc_os::{ProcRpcError, TranscriptFrame};
use octoii_core::proc_kernel::{
    CallerPrincipal, DispatchId, LiveDelta, ProcInstance, TranscriptApply, TranscriptDelta,
    TranscriptItem, TranscriptProjection,
};
use tokio::sync::broadcast::{self, error::RecvError};

use super::{runtime::Runtime, structured::MAX_RUN_BYTES};

const QUEUE_CAPACITY: usize = 64;
const CHECK_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(super) struct Sources(BTreeMap<ProcInstance, Weak<Source>>);

impl Sources {
    fn get(&mut self, target: ProcInstance) -> Rc<Source> {
        if let Some(source) = self.0.get(&target).and_then(Weak::upgrade) {
            return source;
        }
        self.0.retain(|_, source| source.strong_count() != 0);
        let source = Rc::new(Source {
            updates: broadcast::channel(QUEUE_CAPACITY).0,
            active: RefCell::new(None),
        });
        self.0.insert(target, Rc::downgrade(&source));
        source
    }

    pub(super) fn start(&mut self, target: ProcInstance, dispatch: DispatchId) -> LiveRun {
        let source = self.get(target);
        *source.active.borrow_mut() = Some(Active {
            dispatch,
            projection: Some(TranscriptProjection::default()),
            remaining: MAX_RUN_BYTES,
        });
        LiveRun {
            publisher: Publisher { source, dispatch },
            committed: false,
        }
    }

    pub(super) fn subscribe(
        &mut self,
        principal: CallerPrincipal,
        target: ProcInstance,
        after: Option<u64>,
    ) -> TranscriptTail {
        let source = self.get(target);
        let (updates, snapshot) = source.subscribe();
        TranscriptTail {
            _source: source,
            principal,
            target,
            after,
            updates,
            snapshot,
            pending_live: None,
            committed: VecDeque::new(),
            replay: true,
            terminal: false,
            cold_gap: false,
            closed: false,
        }
    }
}

#[derive(Clone)]
enum Update {
    Live(Rc<LiveDelta>),
    Committed,
    Reset,
}

struct Source {
    updates: broadcast::Sender<Update>,
    active: RefCell<Option<Active>>,
}

struct Active {
    dispatch: DispatchId,
    projection: Option<TranscriptProjection>,
    remaining: usize,
}

impl Source {
    fn subscribe(&self) -> (broadcast::Receiver<Update>, VecDeque<LiveDelta>) {
        let updates = self.updates.subscribe();
        let active = self.active.borrow();
        let snapshot = active
            .as_ref()
            .and_then(|active| active.projection.as_ref())
            .into_iter()
            .flat_map(TranscriptProjection::items)
            .cloned()
            .map(|item| LiveDelta {
                key: item.key,
                dispatch_id: item.dispatch_id,
                revision: item.revision,
                update: TranscriptDelta::Replace(item.content),
            })
            .collect();
        (updates, snapshot)
    }

    fn finish(&self, dispatch: DispatchId, items: &[TranscriptItem], committed: bool) {
        let mut active = self.active.borrow_mut();
        if active
            .as_ref()
            .is_none_or(|active| active.dispatch != dispatch)
        {
            return;
        }
        let active = active.take().expect("checked dispatch");
        let keys: BTreeSet<_> = items.iter().map(|item| &item.key).collect();
        if active
            .projection
            .is_some_and(|projection| projection.items().any(|item| !keys.contains(&item.key)))
        {
            let _ = self.updates.send(Update::Reset);
        } else if committed {
            let _ = self.updates.send(Update::Committed);
        }
    }
}

pub(super) struct LiveRun {
    publisher: Publisher,
    committed: bool,
}

impl LiveRun {
    pub(super) fn publisher(&self) -> Publisher {
        self.publisher.clone()
    }

    pub(super) fn commit(mut self, items: &[TranscriptItem]) {
        self.committed = true;
        self.publisher
            .source
            .finish(self.publisher.dispatch, items, true);
    }
}

impl Drop for LiveRun {
    fn drop(&mut self) {
        if !self.committed {
            self.publisher
                .source
                .finish(self.publisher.dispatch, &[], false);
        }
    }
}

#[derive(Clone)]
pub(super) struct Publisher {
    source: Rc<Source>,
    dispatch: DispatchId,
}

impl Publisher {
    pub(super) fn emit(&self, delta: Option<LiveDelta>) {
        let Some(delta) = delta.filter(|delta| delta.dispatch_id == Some(self.dispatch)) else {
            return;
        };
        let mut active = self.source.active.borrow_mut();
        let Some(active) = active
            .as_mut()
            .filter(|active| active.dispatch == self.dispatch)
        else {
            return;
        };
        let Some(projection) = &mut active.projection else {
            return;
        };
        let remaining = postcard::experimental::serialized_size(&delta)
            .ok()
            .and_then(|size| active.remaining.checked_sub(size));
        if let Some(remaining) = remaining {
            match projection.apply_live(delta.clone()) {
                TranscriptApply::Updated => {
                    active.remaining = remaining;
                    let _ = self.source.updates.send(Update::Live(Rc::new(delta)));
                    return;
                }
                TranscriptApply::Unchanged => return,
                TranscriptApply::Gap => {}
            }
        }
        active.projection = None;
        let _ = self.source.updates.send(Update::Reset);
    }
}

pub(super) struct TranscriptTail {
    _source: Rc<Source>,
    principal: CallerPrincipal,
    target: ProcInstance,
    after: Option<u64>,
    updates: broadcast::Receiver<Update>,
    snapshot: VecDeque<LiveDelta>,
    pending_live: Option<Rc<LiveDelta>>,
    committed: VecDeque<(u64, TranscriptItem)>,
    replay: bool,
    terminal: bool,
    cold_gap: bool,
    closed: bool,
}

impl TranscriptTail {
    pub(super) async fn next(
        &mut self,
        runtime: &Runtime,
    ) -> Result<Option<TranscriptFrame>, ProcRpcError> {
        while !self.closed {
            if self.replay && self.committed.is_empty() {
                let (page, terminal) = runtime
                    .transcript_page(&self.principal, self.target, self.after)
                    .await?;
                self.committed = page.items.into();
                self.cold_gap = page.cold_gap;
                self.replay = page.next_after.is_some() && !page.cold_gap;
                self.terminal = terminal;
            }

            let terminal = runtime
                .check_transcript(&self.principal, self.target)
                .await?;
            if let Some((seq, item)) = self.committed.pop_front() {
                self.after = Some(seq);
                return Ok(Some(TranscriptFrame::Committed { seq, item }));
            }
            if self.cold_gap {
                return self.close(TranscriptFrame::ColdGap);
            }
            if self.terminal {
                return self.close(TranscriptFrame::Ended);
            }
            if terminal {
                // A transition may have completed after the last page was read.
                self.replay = true;
                continue;
            }
            if let Some(delta) = self.snapshot.pop_front() {
                return Ok(Some(TranscriptFrame::Live(delta)));
            }
            if let Some(delta) = self.pending_live.take() {
                return Ok(Some(TranscriptFrame::Live(Rc::unwrap_or_clone(delta))));
            }

            match tokio::time::timeout(CHECK_INTERVAL, self.updates.recv()).await {
                Ok(Ok(Update::Live(delta))) => self.pending_live = Some(delta),
                Ok(Ok(Update::Committed)) => self.replay = true,
                Ok(Ok(Update::Reset) | Err(RecvError::Lagged(_))) => {
                    return self.close(TranscriptFrame::ResyncRequired);
                }
                Ok(Err(RecvError::Closed)) => return Ok(None),
                Err(_) => {}
            }
        }
        Ok(None)
    }

    fn close(&mut self, frame: TranscriptFrame) -> Result<Option<TranscriptFrame>, ProcRpcError> {
        self.closed = true;
        Ok(Some(frame))
    }
}
