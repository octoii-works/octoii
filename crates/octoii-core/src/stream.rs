use std::{
    collections::{BTreeMap, VecDeque},
    future::poll_fn,
    num::NonZeroUsize,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    task::Poll,
};

use crossbeam_queue::ArrayQueue;
use futures_util::task::AtomicWaker;
use serde::{Deserialize, Serialize};

use crate::schema::ViewId;

pub const TERMINAL_BUFFER_LIMIT: usize = 256 * 1024;
/// The reconnect preview keeps at most 4 MiB of output per thread.
pub const RECENT_TERMINALS: usize = 16;
pub const MAX_TERMINAL_ID_BYTES: usize = 256;

pub fn append_terminal_bytes(bytes: &mut VecDeque<u8>, end: &mut u64, offset: u64, data: &[u8]) {
    let next = offset.saturating_add(data.len() as u64);
    if next <= *end {
        return;
    }
    if offset > *end {
        bytes.clear();
    }
    let unseen = &data[end.saturating_sub(offset) as usize..];
    let tail = &unseen[unseen.len().saturating_sub(TERMINAL_BUFFER_LIMIT)..];
    let discard = (bytes.len() + tail.len()).saturating_sub(TERMINAL_BUFFER_LIMIT);
    bytes.drain(..discard);
    bytes.extend(tail);
    *end = next;
}

/// The `through_seq` shared by a Reason effect's live stream and durable reply.
/// Item IDs are scoped to a thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AssistantItemId(pub u64);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum LiveEvent {
    TokenDelta(String),
    ReasoningDelta(String),
    ToolProgress {
        call_id: String,
        message: String,
    },
    TerminalChunk {
        terminal: String,
        offset: u64,
        data: Vec<u8>,
    },
    ViewTouched {
        id: ViewId,
        revision: u64,
    },
    ArtifactTouched {
        id: crate::schema::ArtifactId,
        revision: u64,
        updating: bool,
    },
    TurnStateChanged {
        phase: String,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalTail {
    /// Last live sequence that touched this tail, used to restore eviction order.
    pub last_sequence: u64,
    /// Total bytes received, including the prefix discarded from the tail.
    pub offset: u64,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveSnapshot {
    pub sequence: u64,
    pub generation: Option<u64>,
    pub committed_watermark: u64,
    pub committed_generation: Option<u64>,
    pub text: String,
    pub reasoning: String,
    pub tools: BTreeMap<String, String>,
    pub terminals: BTreeMap<String, TerminalTail>,
}

impl LiveSnapshot {
    /// A reconnect snapshot of the provisional assistant transcript. Full
    /// replacements avoid replaying streamed text already shown by subscribers.
    pub fn transcript_deltas(&self) -> Vec<crate::proc_kernel::LiveDelta> {
        use crate::proc_kernel::{LiveDelta, TranscriptDelta, assistant_items};
        let Some(generation) = self.generation else {
            return Vec::new();
        };
        assistant_items(generation, self.sequence, &self.text, &self.reasoning)
            .into_iter()
            .map(|item| LiveDelta {
                key: item.key,
                dispatch_id: item.dispatch_id,
                revision: item.revision,
                update: TranscriptDelta::Replace(item.content),
            })
            .collect()
    }
}

pub struct LiveSubscription {
    pub snapshot: LiveSnapshot,
    pub receiver: LiveReceiver,
}

#[derive(Clone)]
pub struct LiveEventBus {
    state: Arc<State>,
    generation: Option<u64>,
}

struct State {
    capacity: NonZeroUsize,
    live: Mutex<LiveState>,
}

#[derive(Default)]
struct LiveState {
    sequence: u64,
    active_generation: Option<u64>,
    committed_watermark: u64,
    committed_generation: Option<u64>,
    last_turn_sequence: u64,
    text: String,
    reasoning: String,
    tools: BTreeMap<String, String>,
    terminals: BTreeMap<String, TerminalBuffer>,
    subscribers: Vec<Weak<Mailbox>>,
    next_delivery: usize,
}

#[derive(Default)]
struct TerminalBuffer {
    last_sequence: u64,
    offset: u64,
    bytes: VecDeque<u8>,
}

#[derive(Clone)]
struct Delivery {
    index: usize,
    envelope: Arc<LiveEnvelope>,
}

struct Mailbox {
    queue: ArrayQueue<Delivery>,
    closed: AtomicBool,
    waker: AtomicWaker,
}

impl LiveEventBus {
    pub fn new(capacity: NonZeroUsize) -> Self {
        Self {
            generation: None,
            state: Arc::new(State {
                capacity,
                live: Mutex::default(),
            }),
        }
    }

    pub fn publish(&self, event: LiveEvent) {
        self.send(|sequence| LiveEnvelope {
            sequence: sequence.checked_add(1).expect("live sequence exhausted"),
            event,
            generation: self.generation,
        });
    }

    /// Relay an ordered upstream envelope, skipping sequences already observed.
    pub fn forward(&self, envelope: LiveEnvelope) {
        self.send(|_| envelope);
    }

    fn send(&self, envelope: impl FnOnce(u64) -> LiveEnvelope) {
        let subscribers = {
            let mut live = self.state.live.lock().unwrap();
            let envelope = envelope(live.sequence);
            if envelope.sequence <= live.sequence {
                return;
            }
            live.sequence = envelope.sequence;
            live.apply(&envelope);
            live.enqueue(envelope)
        };
        for subscriber in subscribers {
            subscriber.waker.wake();
        }
    }

    pub fn for_generation(&self, generation: u64) -> Self {
        Self {
            state: Arc::clone(&self.state),
            generation: Some(generation),
        }
    }
    pub fn generation(&self) -> Option<u64> {
        self.generation
    }

    pub fn watermark(&self) -> u64 {
        self.state.live.lock().unwrap().sequence
    }

    /// Raise the sequence floor without changing the committed turn.
    pub fn advance_watermark(&self, watermark: u64) {
        let mut live = self.state.live.lock().unwrap();
        live.sequence = live.sequence.max(watermark);
    }

    /// Retire covered turn progress while keeping terminal tails available.
    pub fn commit_turn(&self, generation: Option<u64>, watermark: u64) {
        let mut live = self.state.live.lock().unwrap();
        live.committed_watermark = live.committed_watermark.max(watermark);
        live.committed_generation = live.committed_generation.max(generation);
        let covered = match (generation, live.active_generation) {
            (Some(committed), Some(active)) => committed >= active,
            _ => watermark >= live.last_turn_sequence,
        };
        if covered {
            live.active_generation = None;
            live.text.clear();
            live.reasoning.clear();
            live.tools.clear();
        }
    }

    pub fn subscribe(&self) -> LiveReceiver {
        self.state
            .live
            .lock()
            .unwrap()
            .subscribe(self.state.capacity)
    }

    /// Capture the stream state and register for strictly newer envelopes atomically.
    pub fn subscribe_with_snapshot(&self) -> LiveSubscription {
        let mut live = self.state.live.lock().unwrap();
        let receiver = live.subscribe(self.state.capacity);
        LiveSubscription {
            snapshot: live.snapshot(),
            receiver,
        }
    }
}

impl LiveState {
    fn subscribe(&mut self, capacity: NonZeroUsize) -> LiveReceiver {
        let mailbox = Arc::new(Mailbox {
            queue: ArrayQueue::new(capacity.get()),
            closed: AtomicBool::new(false),
            waker: AtomicWaker::new(),
        });
        self.subscribers
            .retain(|subscriber| subscriber.strong_count() != 0);
        self.subscribers.push(Arc::downgrade(&mailbox));
        LiveReceiver {
            mailbox,
            next_delivery: self.next_delivery,
            pending: None,
            cleanup: None,
        }
    }

    fn enqueue(&mut self, envelope: LiveEnvelope) -> Vec<Arc<Mailbox>> {
        let delivery = Delivery {
            index: self.next_delivery,
            envelope: Arc::new(envelope),
        };
        self.next_delivery = self.next_delivery.wrapping_add(1);
        let mut wake = Vec::with_capacity(self.subscribers.len());
        self.subscribers.retain(|subscriber| {
            let Some(mailbox) = subscriber.upgrade() else {
                return false;
            };
            mailbox.queue.force_push(delivery.clone());
            wake.push(mailbox);
            true
        });
        wake
    }

    fn apply(&mut self, envelope: &LiveEnvelope) {
        if matches!(
            envelope.event,
            LiveEvent::TokenDelta(_)
                | LiveEvent::ReasoningDelta(_)
                | LiveEvent::ToolProgress { .. }
                | LiveEvent::TurnStateChanged { .. }
        ) {
            if envelope.sequence <= self.committed_watermark
                || matches!(
                    (envelope.generation, self.committed_generation),
                    (Some(generation), Some(committed)) if generation <= committed
                )
                || matches!(
                    (envelope.generation, self.active_generation),
                    (Some(generation), Some(active)) if generation < active
                )
            {
                return;
            }
            self.last_turn_sequence = envelope.sequence;
            self.active_generation = self.active_generation.max(envelope.generation);
        }
        match &envelope.event {
            LiveEvent::TokenDelta(text) => self.text.push_str(text),
            LiveEvent::ReasoningDelta(text) => self.reasoning.push_str(text),
            LiveEvent::ToolProgress { call_id, message } => {
                self.tools.insert(call_id.clone(), message.clone());
            }
            LiveEvent::TerminalChunk {
                terminal,
                offset,
                data,
            } => {
                if terminal.len() > MAX_TERMINAL_ID_BYTES || data.is_empty() {
                    return;
                }
                if self.terminals.len() == RECENT_TERMINALS
                    && !self.terminals.contains_key(terminal)
                    && let Some((oldest, _)) = self
                        .terminals
                        .iter()
                        .min_by_key(|(_, tail)| tail.last_sequence)
                {
                    self.terminals.remove(&oldest.clone());
                }
                let tail = self.terminals.entry(terminal.clone()).or_default();
                tail.last_sequence = envelope.sequence;
                append_terminal_bytes(&mut tail.bytes, &mut tail.offset, *offset, data);
            }
            LiveEvent::TurnStateChanged { phase } if phase == "running_llm" => {
                self.active_generation = envelope.generation;
                self.text.clear();
                self.reasoning.clear();
            }
            LiveEvent::ViewTouched { .. }
            | LiveEvent::ArtifactTouched { .. }
            | LiveEvent::TurnStateChanged { .. } => {}
        }
    }

    fn snapshot(&self) -> LiveSnapshot {
        LiveSnapshot {
            sequence: self.sequence,
            generation: self.active_generation,
            committed_watermark: self.committed_watermark,
            committed_generation: self.committed_generation,
            text: self.text.clone(),
            reasoning: self.reasoning.clone(),
            tools: self.tools.clone(),
            terminals: self
                .terminals
                .iter()
                .map(|(terminal, buffer)| {
                    (
                        terminal.clone(),
                        TerminalTail {
                            last_sequence: buffer.last_sequence,
                            offset: buffer.offset,
                            bytes: buffer.bytes.iter().copied().collect(),
                        },
                    )
                })
                .collect(),
        }
    }
}

impl Drop for State {
    fn drop(&mut self) {
        let live = self
            .live
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for subscriber in live.subscribers.iter().filter_map(Weak::upgrade) {
            subscriber.closed.store(true, Ordering::Release);
            subscriber.waker.wake();
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveEnvelope {
    pub sequence: u64,
    pub generation: Option<u64>,
    pub event: LiveEvent,
}

pub struct LiveReceiver {
    mailbox: Arc<Mailbox>,
    next_delivery: usize,
    pending: Option<Arc<LiveEnvelope>>,
    cleanup: Option<Box<dyn FnOnce() + Send>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum LiveRecvError {
    #[error("no live events are queued")]
    Empty,
    #[error("subscriber missed {0} live events")]
    Lagged(usize),
    #[error("live event channel is closed")]
    Closed,
}

impl LiveReceiver {
    /// Run a cleanup callback when the receiver is dropped.
    pub fn on_drop(mut self, cleanup: impl FnOnce() + Send + 'static) -> Self {
        self.cleanup = Some(Box::new(cleanup));
        self
    }

    pub fn try_recv(&mut self) -> Result<LiveEvent, LiveRecvError> {
        self.try_recv_envelope().map(|envelope| envelope.event)
    }

    pub fn try_recv_envelope(&mut self) -> Result<LiveEnvelope, LiveRecvError> {
        if let Some(envelope) = self.pending.take() {
            return Ok(Arc::unwrap_or_clone(envelope));
        }
        let closed = self.mailbox.closed.load(Ordering::Acquire);
        let Some(delivery) = self.mailbox.queue.pop() else {
            return Err(if closed {
                LiveRecvError::Closed
            } else {
                LiveRecvError::Empty
            });
        };
        // Stream sequences can jump. Only missing enqueued deliveries constitute lag.
        let missed = delivery.index.wrapping_sub(self.next_delivery);
        self.next_delivery = delivery.index.wrapping_add(1);
        if missed == 0 {
            return Ok(Arc::unwrap_or_clone(delivery.envelope));
        }
        self.pending = Some(delivery.envelope);
        Err(LiveRecvError::Lagged(missed))
    }

    pub async fn recv(&mut self) -> Result<LiveEvent, LiveRecvError> {
        self.recv_envelope().await.map(|envelope| envelope.event)
    }

    pub async fn recv_envelope(&mut self) -> Result<LiveEnvelope, LiveRecvError> {
        poll_fn(|context| {
            match self.try_recv_envelope() {
                Err(LiveRecvError::Empty) => {}
                result => return Poll::Ready(result),
            }
            self.mailbox.waker.register(context.waker());
            match self.try_recv_envelope() {
                Err(LiveRecvError::Empty) => Poll::Pending,
                result => Poll::Ready(result),
            }
        })
        .await
    }
}

impl Drop for LiveReceiver {
    fn drop(&mut self) {
        if let Some(cleanup) = self.cleanup.take() {
            cleanup();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Barrier, thread};

    use super::*;

    #[test]
    fn concurrent_publishers_and_late_join_share_one_sequence_order() {
        const PUBLISHERS: usize = 4;
        const EVENTS_PER_PUBLISHER: usize = 64;
        const TOTAL: usize = PUBLISHERS * (EVENTS_PER_PUBLISHER + 2);
        let bus = LiveEventBus::new(NonZeroUsize::new(TOTAL).unwrap());
        let mut early = bus.subscribe();
        let start = Barrier::new(PUBLISHERS + 1);
        let joined = Barrier::new(PUBLISHERS + 1);

        let LiveSubscription {
            snapshot,
            mut receiver,
        } = thread::scope(|scope| {
            for publisher in 0..PUBLISHERS {
                let bus = &bus;
                let start = &start;
                let joined = &joined;
                scope.spawn(move || {
                    bus.publish(LiveEvent::TokenDelta(format!("{publisher}:start ")));
                    start.wait();
                    for event in 0..EVENTS_PER_PUBLISHER {
                        bus.publish(LiveEvent::TokenDelta(format!("{publisher}:{event} ")));
                    }
                    joined.wait();
                    bus.publish(LiveEvent::TokenDelta(format!("{publisher}:end ")));
                });
            }
            start.wait();
            let late = bus.subscribe_with_snapshot();
            joined.wait();
            late
        });

        let mut prefix = String::new();
        let mut suffix = String::new();
        for sequence in 1..=TOTAL as u64 {
            let envelope = early.try_recv_envelope().unwrap();
            assert_eq!(envelope.sequence, sequence);
            if sequence > snapshot.sequence {
                assert_eq!(receiver.try_recv_envelope().unwrap(), envelope);
            }
            let LiveEvent::TokenDelta(text) = envelope.event else {
                panic!("expected a token delta");
            };
            if sequence <= snapshot.sequence {
                prefix.push_str(&text);
            } else {
                suffix.push_str(&text);
            }
        }
        assert_eq!(snapshot.text, prefix);
        assert_eq!(receiver.try_recv(), Err(LiveRecvError::Empty));
        assert_eq!(
            bus.subscribe_with_snapshot().snapshot.text,
            prefix + &suffix
        );
    }

    #[test]
    fn late_join_keeps_only_the_latest_terminal_bytes_with_their_end_offset() {
        let bus = LiveEventBus::new(NonZeroUsize::MIN);
        let publish = |terminal: &str, offset, data: Vec<u8>| {
            bus.publish(LiveEvent::TerminalChunk {
                terminal: terminal.into(),
                offset,
                data,
            });
        };
        publish("first", 0, vec![1; TERMINAL_BUFFER_LIMIT + 11]);
        publish("second", 0, vec![3]);
        publish("first", (TERMINAL_BUFFER_LIMIT + 11) as u64, vec![2; 42]);

        let LiveSubscription {
            snapshot,
            mut receiver,
        } = bus.subscribe_with_snapshot();
        let first = &snapshot.terminals["first"];
        assert_eq!(first.offset, (TERMINAL_BUFFER_LIMIT + 53) as u64);
        assert_eq!(first.bytes.len(), TERMINAL_BUFFER_LIMIT);
        assert!(
            first.bytes[..TERMINAL_BUFFER_LIMIT - 42]
                .iter()
                .all(|&byte| byte == 1)
        );
        assert_eq!(first.bytes[TERMINAL_BUFFER_LIMIT - 42..], [2; 42]);
        assert_eq!(snapshot.terminals["second"].bytes, [3]);
        assert_eq!(receiver.try_recv(), Err(LiveRecvError::Empty));
        publish("first", first.offset, vec![4]);
        assert_eq!(
            receiver.try_recv_envelope().unwrap(),
            LiveEnvelope {
                sequence: snapshot.sequence + 1,
                generation: None,
                event: LiveEvent::TerminalChunk {
                    terminal: "first".into(),
                    offset: first.offset,
                    data: vec![4]
                },
            }
        );
    }

    #[test]
    fn reconnect_preview_evicts_old_terminals_and_preserves_absolute_offsets() {
        let bus = LiveEventBus::new(NonZeroUsize::MIN);
        for i in 0..70 {
            bus.publish(LiveEvent::TerminalChunk {
                terminal: i.to_string(),
                offset: 0,
                data: vec![0; TERMINAL_BUFFER_LIMIT],
            });
        }
        let preview = bus.subscribe_with_snapshot().snapshot;
        assert_eq!(preview.terminals.len(), RECENT_TERMINALS);
        assert!(!preview.terminals.contains_key("0"));
        let retained: usize = preview.terminals.values().map(|t| t.bytes.len()).sum();
        assert_eq!(retained, RECENT_TERMINALS * TERMINAL_BUFFER_LIMIT);
        bus.publish(LiveEvent::TerminalChunk {
            terminal: "0".into(),
            offset: 1_000_000,
            data: b"resumed".to_vec(),
        });
        let tail = &bus.subscribe_with_snapshot().snapshot.terminals["0"];
        assert_eq!(tail.offset, 1_000_007);
        assert_eq!(tail.bytes, b"resumed");
    }

    #[test]
    fn commits_prune_turn_progress_and_keep_terminals_and_newer_generations() {
        let bus = LiveEventBus::new(NonZeroUsize::MIN);
        let old = bus.for_generation(7);
        old.publish(LiveEvent::TokenDelta("old".into()));
        let old_watermark = old.watermark();

        let current = bus.for_generation(8);
        current.publish(LiveEvent::TurnStateChanged {
            phase: "running_llm".into(),
        });
        current.publish(LiveEvent::TokenDelta("current".into()));
        current.publish(LiveEvent::ReasoningDelta("reasoning".into()));
        let current_watermark = current.watermark();
        old.publish(LiveEvent::TokenDelta("stale before commit".into()));
        old.publish(LiveEvent::ToolProgress {
            call_id: "stale".into(),
            message: "ignored".into(),
        });
        bus.publish(LiveEvent::ToolProgress {
            call_id: "call".into(),
            message: "working".into(),
        });
        bus.publish(LiveEvent::TerminalChunk {
            terminal: "pty".into(),
            offset: 0,
            data: vec![1],
        });

        bus.commit_turn(old.generation(), old_watermark);
        old.publish(LiveEvent::TurnStateChanged {
            phase: "running_llm".into(),
        });
        old.publish(LiveEvent::TokenDelta("stale".into()));
        let snapshot = bus.subscribe_with_snapshot().snapshot;
        assert_eq!(snapshot.generation, Some(8));
        assert_eq!(snapshot.text, "current");
        assert_eq!(snapshot.reasoning, "reasoning");
        assert_eq!(snapshot.tools["call"], "working");
        assert!(!snapshot.tools.contains_key("stale"));

        bus.commit_turn(current.generation(), current_watermark);
        bus.commit_turn(old.generation(), old_watermark);
        old.publish(LiveEvent::ReasoningDelta("stale".into()));
        let committed = bus.subscribe_with_snapshot().snapshot;
        assert_eq!(committed.generation, None);
        assert_eq!(committed.committed_generation, Some(8));
        assert_eq!(committed.committed_watermark, current_watermark);
        assert!(committed.text.is_empty());
        assert!(committed.reasoning.is_empty());
        assert!(committed.tools.is_empty());
        assert_eq!(committed.terminals, snapshot.terminals);
    }

    #[test]
    fn forwarding_preserves_sequences_and_filters_replays_without_false_lag() {
        let bus = LiveEventBus::new(NonZeroUsize::new(3).unwrap());
        let mut receiver = bus.subscribe();
        let old = LiveEnvelope {
            sequence: 3,
            generation: None,
            event: LiveEvent::TokenDelta("old".into()),
        };
        let current = LiveEnvelope {
            sequence: 12,
            generation: Some(8),
            event: LiveEvent::TokenDelta("current".into()),
        };
        bus.commit_turn(None, 10);
        bus.forward(old.clone());
        bus.advance_watermark(10);
        bus.advance_watermark(7);
        bus.forward(current.clone());
        bus.forward(old.clone());
        bus.forward(current.clone());
        bus.publish(LiveEvent::ReasoningDelta("next".into()));

        assert_eq!(receiver.try_recv_envelope().unwrap(), old);
        assert_eq!(receiver.try_recv_envelope().unwrap(), current);
        assert_eq!(receiver.try_recv_envelope().unwrap().sequence, 13);
        assert_eq!(receiver.try_recv(), Err(LiveRecvError::Empty));
        let snapshot = bus.subscribe_with_snapshot().snapshot;
        assert_eq!(snapshot.sequence, 13);
        assert_eq!(snapshot.text, "current");
        assert_eq!(snapshot.reasoning, "next");
    }

    #[test]
    fn slow_receivers_drop_old_events_independently() {
        let bus = LiveEventBus::new(NonZeroUsize::MIN);
        let mut slow = bus.subscribe();
        let mut active = bus.subscribe();
        bus.publish(LiveEvent::TokenDelta("one".into()));
        assert_eq!(
            active.try_recv().unwrap(),
            LiveEvent::TokenDelta("one".into())
        );
        bus.publish(LiveEvent::TokenDelta("two".into()));
        assert_eq!(
            active.try_recv().unwrap(),
            LiveEvent::TokenDelta("two".into())
        );
        assert!(matches!(slow.try_recv(), Err(LiveRecvError::Lagged(1))));
        assert_eq!(
            slow.try_recv().unwrap(),
            LiveEvent::TokenDelta("two".into())
        );
    }

    #[test]
    fn close_reports_lag_and_drains_the_queue() {
        let bus = LiveEventBus::new(NonZeroUsize::MIN);
        let mut receiver = bus.subscribe();
        bus.publish(LiveEvent::TokenDelta("missed".into()));
        bus.advance_watermark(100);
        bus.publish(LiveEvent::TokenDelta("retained".into()));
        drop(bus);

        assert_eq!(receiver.try_recv_envelope(), Err(LiveRecvError::Lagged(1)));
        assert_eq!(receiver.try_recv_envelope().unwrap().sequence, 101);
        assert_eq!(receiver.try_recv(), Err(LiveRecvError::Closed));
    }

    #[test]
    fn receiver_drop_cleans_up_while_the_bus_is_still_open() {
        let bus = LiveEventBus::new(NonZeroUsize::MIN);
        let (cleanup, cleaned) = std::sync::mpsc::channel();
        let receiver = bus.subscribe().on_drop(move || cleanup.send(()).unwrap());
        drop(receiver);
        assert_eq!(cleaned.try_recv(), Ok(()));
    }

    #[tokio::test]
    async fn close_wakes_waiting_receivers() {
        let bus = LiveEventBus::new(NonZeroUsize::MIN);
        let mut receiver = bus.subscribe();
        let subscriber = tokio::spawn(async move { receiver.recv().await });
        tokio::task::yield_now().await;
        drop(bus);
        assert_eq!(subscriber.await.unwrap(), Err(LiveRecvError::Closed));
    }
}
