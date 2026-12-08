//! Bounded live delivery alongside the authoritative, paged Proc log.

use crate::error::DaemonError;
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, VecDeque},
    rc::{Rc, Weak},
    time::Duration,
};

use octoii_core::{
    CallerPrincipal, DispatchId, EntryApply, EntryDelta, EntryPatch, EntryProjection, ProcEntry,
    ProcInstance,
};
use octoii_protocol::rpc::EntryFrame;
use tokio::sync::broadcast::{self, error::RecvError};

use crate::manager::{ProcManager, drivers::MAX_RUN_BYTES};

const QUEUE_CAPACITY: usize = 64;
const CHECK_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Default)]
pub(crate) struct EventHub(BTreeMap<ProcInstance, Weak<Source>>);

impl EventHub {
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

    pub(crate) fn start(
        &mut self,
        target: ProcInstance,
        dispatch: DispatchId,
        cancellable: bool,
    ) -> LiveRun {
        let source = self.get(target);
        *source.active.borrow_mut() = Some(Active {
            dispatch,
            cancellable,
            projection: Some(EntryProjection::default()),
            remaining: MAX_RUN_BYTES,
        });
        if cancellable {
            let _ = source.updates.send(Update::TurnChanged);
        }
        LiveRun {
            publisher: Publisher { source, dispatch },
            committed: false,
        }
    }

    pub(crate) fn publish_checkpoint(&self, target: ProcInstance) {
        if let Some(source) = self.0.get(&target).and_then(Weak::upgrade) {
            let _ = source.updates.send(Update::Committed);
        }
    }

    pub(crate) fn subscribe(
        &mut self,
        principal: CallerPrincipal,
        target: ProcInstance,
        after: Option<u64>,
    ) -> EntryTail {
        let source = self.get(target);
        let (updates, snapshot) = source.subscribe();
        EntryTail {
            source,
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
            track_turn: false,
            active_turn: None,
        }
    }
}

#[derive(Clone)]
enum Update {
    Live(Rc<EntryDelta>),
    TurnChanged,
    Committed,
    Reset,
}

struct Source {
    updates: broadcast::Sender<Update>,
    active: RefCell<Option<Active>>,
}

struct Active {
    dispatch: DispatchId,
    cancellable: bool,
    projection: Option<EntryProjection>,
    remaining: usize,
}

impl Source {
    fn subscribe(&self) -> (broadcast::Receiver<Update>, VecDeque<EntryDelta>) {
        let updates = self.updates.subscribe();
        let active = self.active.borrow();
        let snapshot = active
            .as_ref()
            .and_then(|active| active.projection.as_ref())
            .into_iter()
            .flat_map(EntryProjection::entries)
            .cloned()
            .map(|item| EntryDelta {
                key: item.key,
                dispatch_id: item.dispatch_id,
                revision: item.revision,
                update: EntryPatch::Replace(item.body),
            })
            .collect();
        (updates, snapshot)
    }

    fn finish(&self, dispatch: DispatchId, entries: &[ProcEntry], committed: bool) {
        let mut active = self.active.borrow_mut();
        if active
            .as_ref()
            .is_none_or(|active| active.dispatch != dispatch)
        {
            return;
        }
        let active = active.take().expect("checked dispatch");
        let keys: BTreeSet<_> = entries.iter().map(|item| &item.key).collect();
        if active
            .projection
            .is_some_and(|projection| projection.entries().any(|item| !keys.contains(&item.key)))
        {
            let _ = self.updates.send(Update::Reset);
        } else if committed {
            let _ = self.updates.send(Update::Committed);
        } else if active.cancellable {
            let _ = self.updates.send(Update::TurnChanged);
        }
    }
}

pub(crate) struct LiveRun {
    publisher: Publisher,
    committed: bool,
}

impl LiveRun {
    pub(crate) fn publisher(&self) -> Publisher {
        self.publisher.clone()
    }

    pub(crate) fn commit(mut self, entries: &[ProcEntry]) {
        self.committed = true;
        self.publisher
            .source
            .finish(self.publisher.dispatch, entries, true);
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
pub(crate) struct Publisher {
    source: Rc<Source>,
    dispatch: DispatchId,
}

impl Publisher {
    pub(crate) fn emit(&self, delta: Option<EntryDelta>) {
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
                EntryApply::Updated => {
                    active.remaining = remaining;
                    let _ = self.source.updates.send(Update::Live(Rc::new(delta)));
                    return;
                }
                EntryApply::Unchanged => return,
                EntryApply::Gap => {}
            }
        }
        active.projection = None;
        let _ = self.source.updates.send(Update::Reset);
    }
}

pub(crate) struct EntryTail {
    source: Rc<Source>,
    principal: CallerPrincipal,
    target: ProcInstance,
    after: Option<u64>,
    updates: broadcast::Receiver<Update>,
    snapshot: VecDeque<EntryDelta>,
    pending_live: Option<Rc<EntryDelta>>,
    committed: VecDeque<(u64, ProcEntry)>,
    replay: bool,
    terminal: bool,
    cold_gap: bool,
    closed: bool,
    track_turn: bool,
    active_turn: Option<DispatchId>,
}

impl EntryTail {
    pub(crate) fn track_turn(&mut self) {
        self.track_turn = true;
    }

    pub(crate) async fn next(
        &mut self,
        runtime: &ProcManager,
    ) -> Result<Option<EntryFrame>, DaemonError> {
        while !self.closed {
            if self.replay && self.committed.is_empty() {
                let (page, terminal) = runtime
                    .entry_page(&self.principal, self.target, self.after)
                    .await?;
                self.committed = page.entries.into();
                self.cold_gap = page.cold_gap;
                self.replay = page.next_after.is_some() && !page.cold_gap;
                self.terminal = terminal;
            }

            let terminal = runtime.check_entries(&self.principal, self.target).await?;
            if self.track_turn {
                let active_turn = self
                    .source
                    .active
                    .borrow()
                    .as_ref()
                    .filter(|turn| turn.cancellable && !terminal)
                    .map(|turn| turn.dispatch);
                if self.active_turn != active_turn {
                    self.active_turn = active_turn;
                    return Ok(Some(EntryFrame::ActiveTurn(active_turn)));
                }
            }
            if let Some((seq, item)) = self.committed.pop_front() {
                self.after = Some(seq);
                return Ok(Some(EntryFrame::Committed { seq, item }));
            }
            if self.cold_gap {
                return self.close(EntryFrame::ColdGap);
            }
            if self.terminal {
                return self.close(EntryFrame::Ended);
            }
            if terminal {
                // A transition may have completed after the last page was read.
                self.replay = true;
                continue;
            }
            if let Some(delta) = self.snapshot.pop_front() {
                return Ok(Some(EntryFrame::Live(delta)));
            }
            if let Some(delta) = self.pending_live.take() {
                return Ok(Some(EntryFrame::Live(Rc::unwrap_or_clone(delta))));
            }

            match tokio::time::timeout(CHECK_INTERVAL, self.updates.recv()).await {
                Ok(Ok(Update::Live(delta))) => self.pending_live = Some(delta),
                Ok(Ok(Update::TurnChanged)) => {}
                Ok(Ok(Update::Committed)) => self.replay = true,
                Ok(Ok(Update::Reset) | Err(RecvError::Lagged(_))) => {
                    return self.close(EntryFrame::ResyncRequired);
                }
                Ok(Err(RecvError::Closed)) => return Ok(None),
                Err(_) => {}
            }
        }
        Ok(None)
    }

    fn close(&mut self, frame: EntryFrame) -> Result<Option<EntryFrame>, DaemonError> {
        self.closed = true;
        Ok(Some(frame))
    }
}
