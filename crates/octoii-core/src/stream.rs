use std::{
    future::poll_fn,
    num::NonZeroUsize,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    task::Poll,
};

use arc_swap::ArcSwap;
use crossbeam_queue::ArrayQueue;
use futures_util::task::AtomicWaker;
use serde::{Deserialize, Serialize};

use crate::schema::ViewId;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case")]
pub enum LiveEvent {
    TokenDelta(String),
    ReasoningDelta(String),
    ToolProgress { call_id: String, message: String },
    TerminalChunk { terminal: String, data: Vec<u8> },
    ViewTouched { id: ViewId, revision: u64 },
    TurnStateChanged { phase: String },
}

type Subscribers = Vec<Weak<Mailbox>>;

#[derive(Clone)]
pub struct LiveEventBus {
    state: Arc<State>,
    generation: Option<u64>,
}

struct State {
    capacity: NonZeroUsize,
    sequence: AtomicU64,
    subscribers: ArcSwap<Subscribers>,
}

struct Mailbox {
    queue: ArrayQueue<Arc<LiveEnvelope>>,
    dropped: AtomicUsize,
    closed: AtomicBool,
    waker: AtomicWaker,
}

impl LiveEventBus {
    pub fn new(capacity: NonZeroUsize) -> Self {
        Self {
            generation: None,
            state: Arc::new(State {
                capacity,
                sequence: AtomicU64::new(0),
                subscribers: ArcSwap::default(),
            }),
        }
    }

    pub fn publish(&self, event: LiveEvent) {
        let sequence = self.state.sequence.fetch_add(1, Ordering::AcqRel) + 1;
        let event = Arc::new(LiveEnvelope {
            sequence,
            event,
            generation: self.generation,
        });
        for subscriber in self
            .state
            .subscribers
            .load()
            .iter()
            .filter_map(Weak::upgrade)
        {
            if subscriber.queue.force_push(event.clone()).is_some() {
                subscriber.dropped.fetch_add(1, Ordering::Release);
            }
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
        self.state.sequence.load(Ordering::Acquire)
    }

    pub fn advance_watermark(&self, watermark: u64) {
        self.state.sequence.fetch_max(watermark, Ordering::AcqRel);
    }

    pub fn subscribe(&self) -> LiveReceiver {
        let mailbox = Arc::new(Mailbox {
            queue: ArrayQueue::new(self.state.capacity.get()),
            dropped: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
            waker: AtomicWaker::new(),
        });
        self.state.subscribers.rcu(|current| {
            current
                .iter()
                .filter(|subscriber| subscriber.strong_count() != 0)
                .cloned()
                .chain([Arc::downgrade(&mailbox)])
                .collect::<Vec<_>>()
        });
        LiveReceiver { mailbox }
    }
}

impl Drop for State {
    fn drop(&mut self) {
        for subscriber in self.subscribers.load().iter().filter_map(Weak::upgrade) {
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
    pub fn try_recv(&mut self) -> Result<LiveEvent, LiveRecvError> {
        self.try_recv_envelope().map(|envelope| envelope.event)
    }

    pub fn try_recv_envelope(&mut self) -> Result<LiveEnvelope, LiveRecvError> {
        let missed = self.mailbox.dropped.swap(0, Ordering::AcqRel);
        if missed != 0 {
            return Err(LiveRecvError::Lagged(missed));
        }
        let closed = self.mailbox.closed.load(Ordering::Acquire);
        if let Some(event) = self.mailbox.queue.pop() {
            return Ok(Arc::unwrap_or_clone(event));
        }
        if closed {
            return Err(LiveRecvError::Closed);
        }
        Err(LiveRecvError::Empty)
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

#[cfg(test)]
mod tests {
    use super::*;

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

    #[tokio::test]
    async fn close_wakes_receivers_without_discarding_queued_events() {
        let bus = LiveEventBus::new(NonZeroUsize::MIN);
        let mut receiver = bus.subscribe();
        let subscriber = tokio::spawn(async move { receiver.recv().await });
        tokio::task::yield_now().await;
        drop(bus);
        assert_eq!(subscriber.await.unwrap(), Err(LiveRecvError::Closed));
    }
}
