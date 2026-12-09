//! Bounded live delivery alongside the authoritative, paged Proc log.

use crate::error::DaemonError;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use octoii_core::{
    CallerPrincipal, DispatchId, EntryApply, EntryDelta, EntryPatch, EntryProjection, ProcEntry,
    ProcInstance,
};
use octoii_protocol::rpc::EntryFrame;
use tokio::sync::broadcast::{self, error::RecvError};

use crate::exec::{ProcManager, drivers::MAX_RUN_BYTES};

const QUEUE_CAPACITY: usize = 64;
const CHECK_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Clone, Default)]
pub(crate) struct EventHub(Arc<Mutex<BTreeMap<ProcInstance, Weak<Source>>>>);

impl EventHub {
    fn get(&self, target: ProcInstance) -> Arc<Source> {
        let mut sources = self.0.lock().expect("event hub sources");
        if let Some(source) = sources.get(&target).and_then(Weak::upgrade) {
            return source;
        }
        sources.retain(|_, source| source.strong_count() != 0);
        let source = Arc::new(Source {
            updates: broadcast::channel(QUEUE_CAPACITY).0,
            active: Mutex::new(None),
        });
        sources.insert(target, Arc::downgrade(&source));
        source
    }

    pub(crate) fn start(
        &self,
        target: ProcInstance,
        dispatch: DispatchId,
        cancellable: bool,
    ) -> LiveRun {
        let source = self.get(target);
        let lease = source.start(dispatch, cancellable);
        LiveRun {
            publisher: Publisher {
                source,
                dispatch,
                lease,
            },
            committed: false,
        }
    }

    pub(crate) fn publish_committed(&self, target: ProcInstance) {
        let source = self
            .0
            .lock()
            .expect("event hub sources")
            .get(&target)
            .and_then(Weak::upgrade);
        if let Some(source) = source {
            let _ = source.updates.send(Update::Committed);
        }
    }

    pub(crate) fn subscribe(
        &self,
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
    Live(Arc<EntryDelta>),
    TurnChanged,
    Committed,
    Reset,
}

struct Source {
    updates: broadcast::Sender<Update>,
    active: Mutex<Option<Active>>,
}

struct Active {
    dispatch: DispatchId,
    lease: Arc<()>,
    cancellable: bool,
    projection: Option<EntryProjection>,
    remaining: usize,
}

impl Source {
    fn start(&self, dispatch: DispatchId, cancellable: bool) -> Arc<()> {
        let lease = Arc::new(());
        let mut active = self.active.lock().expect("live entry source");
        *active = Some(Active {
            dispatch,
            lease: lease.clone(),
            cancellable,
            projection: Some(EntryProjection::default()),
            remaining: MAX_RUN_BYTES,
        });
        if cancellable {
            let _ = self.updates.send(Update::TurnChanged);
        }
        lease
    }

    fn active_turn(&self) -> Option<DispatchId> {
        self.active
            .lock()
            .expect("live entry source")
            .as_ref()
            .filter(|turn| turn.cancellable)
            .map(|turn| turn.dispatch)
    }

    fn subscribe(&self) -> (broadcast::Receiver<Update>, VecDeque<EntryDelta>) {
        let active = self.active.lock().expect("live entry source");
        let updates = self.updates.subscribe();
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

    fn finish(&self, lease: &Arc<()>, entries: &[ProcEntry], committed: bool) {
        let keys: BTreeSet<_> = entries.iter().map(|item| &item.key).collect();
        let mut active = self.active.lock().expect("live entry source");
        if active
            .as_ref()
            .is_none_or(|active| !Arc::ptr_eq(lease, &active.lease))
        {
            return;
        }
        let finished = active.take().expect("checked dispatch");
        if finished
            .projection
            .is_some_and(|projection| projection.entries().any(|item| !keys.contains(&item.key)))
        {
            let _ = self.updates.send(Update::Reset);
        } else if committed {
            let _ = self.updates.send(Update::Committed);
        } else if finished.cancellable {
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
            .finish(&self.publisher.lease, entries, true);
    }
}

impl Drop for LiveRun {
    fn drop(&mut self) {
        if !self.committed {
            self.publisher
                .source
                .finish(&self.publisher.lease, &[], false);
        }
    }
}

#[derive(Clone)]
pub(crate) struct Publisher {
    source: Arc<Source>,
    dispatch: DispatchId,
    lease: Arc<()>,
}

impl Publisher {
    pub(crate) fn emit(&self, delta: Option<EntryDelta>) {
        let Some(delta) = delta.filter(|delta| delta.dispatch_id == Some(self.dispatch)) else {
            return;
        };
        let size = postcard::experimental::serialized_size(&delta).ok();
        let mut active = self.source.active.lock().expect("live entry source");
        let Some(active) = active
            .as_mut()
            .filter(|active| Arc::ptr_eq(&self.lease, &active.lease))
        else {
            return;
        };
        let Some(projection) = &mut active.projection else {
            return;
        };
        let remaining = size.and_then(|size| active.remaining.checked_sub(size));
        if let Some(remaining) = remaining {
            match projection.apply_live(delta.clone()) {
                EntryApply::Updated => {
                    active.remaining = remaining;
                    let _ = self.source.updates.send(Update::Live(Arc::new(delta)));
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
    source: Arc<Source>,
    principal: CallerPrincipal,
    target: ProcInstance,
    after: Option<u64>,
    updates: broadcast::Receiver<Update>,
    snapshot: VecDeque<EntryDelta>,
    pending_live: Option<Arc<EntryDelta>>,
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
                let active_turn = if terminal {
                    None
                } else {
                    self.source.active_turn()
                };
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
                return Ok(Some(EntryFrame::Live(Arc::unwrap_or_clone(delta))));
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

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::{EntryBody, EntryId, EntryKey, MessageRole, ProcId, RunId};

    #[test]
    fn replacing_a_dispatch_fences_its_previous_publisher_and_keeps_one_snapshot() {
        let hub = EventHub::default();
        let target = ProcInstance {
            proc_id: ProcId([1; 16]),
            instance_gen: 1,
        };
        let dispatch = DispatchId([2; 16]);
        let delta = |markdown: &str| EntryDelta {
            key: EntryKey {
                run_id: RunId("run".into()),
                entry_id: EntryId("message".into()),
            },
            dispatch_id: Some(dispatch),
            revision: 1,
            update: EntryPatch::Replace(EntryBody::Message {
                role: MessageRole::Assistant,
                markdown: markdown.into(),
                attachments: Vec::new(),
            }),
        };

        let previous = hub.start(target, dispatch, true);
        let stale = previous.publisher();
        let mut tail = hub.subscribe(CallerPrincipal::human_root(), target, Some(1));
        let replacement = hub.clone().start(target, dispatch, true);
        drop(previous);
        stale.emit(Some(delta("stale")));
        assert_eq!(tail.source.active_turn(), Some(dispatch));
        assert!(matches!(tail.updates.try_recv(), Ok(Update::TurnChanged)));
        assert!(matches!(
            tail.updates.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));

        let current = delta("current");
        replacement.publisher().emit(Some(current.clone()));
        assert!(matches!(tail.updates.try_recv(), Ok(Update::Live(delta)) if *delta == current));
        let mut late = hub.subscribe(CallerPrincipal::human_root(), target, Some(1));
        assert_eq!(late.snapshot.pop_front(), Some(current));
        assert!(late.snapshot.is_empty());
        assert!(matches!(
            late.updates.try_recv(),
            Err(broadcast::error::TryRecvError::Empty)
        ));
    }
}
