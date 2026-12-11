//! Bounded monotonic-`seq` kernel event bus with gap-free cursor replay and
//! per-subscriber `SessionId` / `GrantScope` authorization filtering.

use std::collections::{BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};

use octoii_core::{ActorId, EventSubId, KernelEvent, KernelEventKind, SessionId};
use tokio::sync::{broadcast, watch};

/// Bounded ring capacity for in-memory cursor replay (`events.watch(after_seq)`).
pub const MAX_RETAINED_EVENTS: usize = 4096;
const BROADCAST_CAPACITY: usize = 512;

struct EventLogState {
    next_seq: u64,
    retained: VecDeque<KernelEvent>,
}

/// Thread-safe monotonic event bus owned by `KernelRuntime`.
#[derive(Clone)]
pub struct EventBus {
    state: Arc<Mutex<EventLogState>>,
    tx: broadcast::Sender<KernelEvent>,
}

impl Default for EventBus {
    fn default() -> Self {
        Self::new()
    }
}

impl EventBus {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        Self {
            state: Arc::new(Mutex::new(EventLogState {
                next_seq: 1,
                retained: VecDeque::with_capacity(256),
            })),
            tx,
        }
    }

    /// Publishes an event, assigning the next strictly monotonic `seq` number.
    pub fn publish(
        &self,
        timestamp_ms: u64,
        actor: ActorId,
        session_id: Option<SessionId>,
        kind: KernelEventKind,
    ) -> KernelEvent {
        let mut guard = self.state.lock().expect("event bus lock poisoned");
        let seq = guard.next_seq;
        guard.next_seq = guard.next_seq.saturating_add(1);
        let event = KernelEvent {
            seq,
            timestamp_ms,
            actor,
            session_id,
            kind,
        };
        if guard.retained.len() >= MAX_RETAINED_EVENTS {
            guard.retained.pop_front();
        }
        guard.retained.push_back(event.clone());
        let _ = self.tx.send(event.clone());
        event
    }

    /// Subscribes to events strictly newer than `after_seq`, filtered by both the caller's
    /// requested `session_filter` and their authorized `allowed_sessions` grant scope.
    ///
    /// Returns `(latest_seq, SubscribedEventStream, cancel_tx)`.
    pub fn subscribe(
        &self,
        sub_id: EventSubId,
        after_seq: u64,
        session_filter: Option<SessionId>,
        allowed_sessions: Option<BTreeSet<SessionId>>,
    ) -> (u64, SubscribedEventStream, watch::Sender<bool>) {
        // Subscribe while holding the lock so no event can slip between snapshot and live rx.
        let guard = self.state.lock().expect("event bus lock poisoned");
        let latest_seq = guard.next_seq.saturating_sub(1);
        let rx = self.tx.subscribe();
        let replay: VecDeque<KernelEvent> = guard
            .retained
            .iter()
            .filter(|ev| {
                ev.seq > after_seq && matches_scope(ev, session_filter, allowed_sessions.as_ref())
            })
            .cloned()
            .collect();
        drop(guard);

        let (cancel_tx, cancel_rx) = watch::channel(false);
        let stream = SubscribedEventStream {
            sub_id,
            session_filter,
            allowed_sessions,
            last_sent_seq: after_seq,
            replay,
            rx,
            cancel_rx,
        };
        (latest_seq, stream, cancel_tx)
    }
}

fn matches_scope(
    event: &KernelEvent,
    session_filter: Option<SessionId>,
    allowed_sessions: Option<&BTreeSet<SessionId>>,
) -> bool {
    if let Some(allowed) = allowed_sessions {
        match event.session_id {
            Some(sid) if allowed.contains(&sid) => {}
            _ => return false,
        }
    }
    if let Some(filter_sid) = session_filter {
        return event.session_id == Some(filter_sid);
    }
    true
}

/// Active per-connection subscription stream drained by UDS/QUIC connection tasks.
pub struct SubscribedEventStream {
    pub sub_id: EventSubId,
    session_filter: Option<SessionId>,
    allowed_sessions: Option<BTreeSet<SessionId>>,
    last_sent_seq: u64,
    replay: VecDeque<KernelEvent>,
    rx: broadcast::Receiver<KernelEvent>,
    cancel_rx: watch::Receiver<bool>,
}

impl SubscribedEventStream {
    /// Returns the next matching event, or `None` when cancelled or the bus closes.
    pub async fn next_event(&mut self) -> Option<KernelEvent> {
        if *self.cancel_rx.borrow() {
            return None;
        }
        if let Some(ev) = self.replay.pop_front() {
            self.last_sent_seq = self.last_sent_seq.max(ev.seq);
            return Some(ev);
        }
        loop {
            let received = tokio::select! {
                biased;
                _ = self.cancel_rx.changed() => return None,
                ev = self.rx.recv() => ev,
            };
            match received {
                Ok(ev) => {
                    if ev.seq <= self.last_sent_seq {
                        continue;
                    }
                    if !matches_scope(&ev, self.session_filter, self.allowed_sessions.as_ref()) {
                        continue;
                    }
                    self.last_sent_seq = ev.seq;
                    return Some(ev);
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }
}
