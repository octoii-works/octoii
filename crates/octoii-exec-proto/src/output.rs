//! Bounded process output and connection-local credit accounting.

use std::collections::{BTreeMap, VecDeque};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};

use bytes::Bytes;

use crate::frame::{
    LaunchMode, MAX_OUTPUT_CHUNK_BYTES, MAX_OUTPUT_CREDIT, OutputChunk, OutputStream,
    OutputWatermarks, RemoteError,
};
use octoii_sandbox::{Result, SandboxError};

const MAX_STREAM_SUBSCRIPTIONS: usize = 64;

/// Bounded output sinks for a trusted process executor.
#[derive(Clone)]
pub struct ProcessOutput {
    streams: [Arc<Mutex<Stream>>; 3],
}

impl ProcessOutput {
    pub(crate) fn open(capacity: NonZeroUsize, mode: LaunchMode) -> Self {
        let producers = match mode {
            LaunchMode::Pipes => [Producer::Open, Producer::Open, Producer::Closed],
            LaunchMode::Pty(_) => [Producer::Closed, Producer::Closed, Producer::Open],
        };
        Self::restore(capacity, OutputWatermarks::default(), producers)
    }

    pub(crate) fn closed(capacity: NonZeroUsize, output: OutputWatermarks) -> Self {
        Self::restore(capacity, output, [Producer::Closed; 3])
    }

    fn restore(capacity: NonZeroUsize, output: OutputWatermarks, producers: [Producer; 3]) -> Self {
        let totals = [
            output.stdout_bytes,
            output.stderr_bytes,
            output.terminal_bytes,
        ];
        Self {
            streams: std::array::from_fn(|index| {
                Arc::new(Mutex::new(Stream {
                    capacity: capacity.get(),
                    ring: VecDeque::new(),
                    total_bytes: totals[index],
                    producer: producers[index],
                    next_listener: 0,
                    listeners: BTreeMap::new(),
                }))
            }),
        }
    }

    fn stream(&self, stream: OutputStream) -> &Arc<Mutex<Stream>> {
        &self.streams[match stream {
            OutputStream::Stdout => 0,
            OutputStream::Stderr => 1,
            OutputStream::Terminal => 2,
        }]
    }

    /// Append ordered bytes. The oldest bytes expire once the ring is full.
    pub fn append(&self, stream: OutputStream, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let mut state = lock(self.stream(stream));
        match state.producer {
            Producer::Open => {}
            Producer::Fenced { .. } => return Ok(()),
            Producer::Closed => return Err(SandboxError::Invalid("output producer is closed")),
        }
        let total_bytes = state
            .total_bytes
            .checked_add(data.len() as u64)
            .ok_or(SandboxError::Overflow)?;
        let capacity = state.capacity;
        let data = &data[data.len().saturating_sub(capacity)..];
        let expired = state.ring.len().saturating_sub(capacity - data.len());
        let needed = state.ring.len() - expired + data.len();
        if state.ring.capacity() < needed {
            let target = needed
                .max(state.ring.capacity().saturating_mul(2))
                .min(capacity);
            let additional = target - state.ring.len();
            state
                .ring
                .try_reserve_exact(additional)
                .map_err(|_| SandboxError::Overflow)?;
        }
        state.ring.drain(..expired);
        state.ring.extend(data.iter().copied());
        state.total_bytes = total_bytes;
        notify(state, Notice::Bytes);
        Ok(())
    }

    /// Close one output producer and wake subscribed consumers.
    pub fn finish(&self, stream: OutputStream) {
        let mut state = lock(self.stream(stream));
        if state.producer == Producer::Open {
            state.producer = Producer::Closed;
            notify(state, Notice::Terminal);
        }
    }

    pub(crate) fn finish_all(&self) {
        for stream in [
            OutputStream::Stdout,
            OutputStream::Stderr,
            OutputStream::Terminal,
        ] {
            self.finish(stream);
        }
    }

    pub(crate) fn discard(&self) {
        for stream in &self.streams {
            let mut state = lock(stream);
            if !matches!(state.producer, Producer::Fenced { .. }) {
                state.producer = Producer::Closed;
            }
            state.ring = VecDeque::new();
            notify(state, Notice::Terminal);
        }
    }

    pub(crate) fn fence(&self, current_epoch: u64) {
        for stream in &self.streams {
            let mut state = lock(stream);
            state.producer = Producer::Fenced { current_epoch };
            state.ring = VecDeque::new();
            notify(state, Notice::Terminal);
        }
    }

    pub(crate) fn watermarks(&self) -> OutputWatermarks {
        let [stdout_bytes, stderr_bytes, terminal_bytes] = self
            .streams
            .each_ref()
            .map(|stream| lock(stream).total_bytes);
        OutputWatermarks {
            stdout_bytes,
            stderr_bytes,
            terminal_bytes,
        }
    }

    pub(crate) fn read(
        &self,
        stream: OutputStream,
        offset: u64,
        max_bytes: u32,
    ) -> std::result::Result<OutputChunk, RemoteError> {
        if max_bytes == 0 || max_bytes > MAX_OUTPUT_CHUNK_BYTES {
            return Err(RemoteError::Invalid("invalid output read size".into()));
        }
        let state = lock(self.stream(stream));
        state.check_offset(offset)?;
        Ok(state.chunk(stream, offset, max_bytes))
    }

    pub(crate) fn subscribe(
        &self,
        stream: OutputStream,
        offset: u64,
        credit: u32,
        lease_epoch: Arc<AtomicU64>,
        fencing_epoch: u64,
    ) -> std::result::Result<Subscription, RemoteError> {
        if credit > MAX_OUTPUT_CREDIT {
            return Err(RemoteError::Capacity);
        }
        let source = self.stream(stream);
        let mut state = lock(source);
        state.check_offset(offset)?;
        if state.listeners.len() == MAX_STREAM_SUBSCRIPTIONS {
            return Err(RemoteError::Capacity);
        }
        let listener = state.next_listener;
        state.next_listener = listener.checked_add(1).ok_or(RemoteError::Overflow)?;
        state.listeners.insert(listener, Waiter::Idle);
        Ok(Subscription {
            source: Arc::clone(source),
            stream,
            listener,
            offset,
            credit,
            granted: u64::from(credit),
            lease_epoch,
            fencing_epoch,
        })
    }
}

fn lock(stream: &Mutex<Stream>) -> MutexGuard<'_, Stream> {
    stream.lock().unwrap_or_else(PoisonError::into_inner)
}

enum Notice {
    Bytes,
    Terminal,
}

#[derive(Debug)]
enum Waiter {
    Idle,
    Data(Waker),
    Terminal(Waker),
}

impl Waiter {
    fn take(&mut self, notice: &Notice) -> Option<Waker> {
        match (&self, notice) {
            (Self::Idle, _) | (Self::Terminal(_), Notice::Bytes) => None,
            _ => match std::mem::replace(self, Self::Idle) {
                Self::Data(waker) | Self::Terminal(waker) => Some(waker),
                Self::Idle => unreachable!("idle waiter was skipped"),
            },
        }
    }
}

fn notify(mut state: MutexGuard<'_, Stream>, notice: Notice) {
    let wakers: Vec<_> = state
        .listeners
        .values_mut()
        .filter_map(|waiter| waiter.take(&notice))
        .collect();
    drop(state);
    for waker in wakers {
        waker.wake();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Producer {
    Open,
    Closed,
    Fenced { current_epoch: u64 },
}

#[derive(Debug)]
struct Stream {
    capacity: usize,
    ring: VecDeque<u8>,
    total_bytes: u64,
    producer: Producer,
    next_listener: u64,
    listeners: BTreeMap<u64, Waiter>,
}

impl Stream {
    fn check_offset(&self, offset: u64) -> std::result::Result<(), RemoteError> {
        if let Producer::Fenced { current_epoch } = self.producer {
            return Err(RemoteError::Fenced { current_epoch });
        }
        if offset > self.total_bytes {
            return Err(RemoteError::Invalid(
                "output offset exceeds watermark".into(),
            ));
        }
        Ok(())
    }

    fn chunk(&self, stream: OutputStream, requested: u64, max_bytes: u32) -> OutputChunk {
        let base_offset = self.total_bytes - self.ring.len() as u64;
        let offset = requested.max(base_offset);
        let next_offset = offset
            .saturating_add(u64::from(max_bytes))
            .min(self.total_bytes);
        let data = if offset == next_offset {
            Bytes::new()
        } else {
            self.ring
                .range((offset - base_offset) as usize..(next_offset - base_offset) as usize)
                .copied()
                .collect::<Vec<_>>()
                .into()
        };
        OutputChunk {
            stream,
            offset,
            next_offset,
            base_offset,
            total_bytes: self.total_bytes,
            eof: self.producer == Producer::Closed && next_offset == self.total_bytes,
            data,
        }
    }
}

pub(crate) struct Subscription {
    source: Arc<Mutex<Stream>>,
    stream: OutputStream,
    listener: u64,
    offset: u64,
    credit: u32,
    granted: u64,
    lease_epoch: Arc<AtomicU64>,
    fencing_epoch: u64,
}

impl Subscription {
    pub(crate) fn grant(&mut self, allowance: u64) -> std::result::Result<(), RemoteError> {
        let current_epoch = self.lease_epoch.load(Ordering::Acquire);
        if current_epoch != self.fencing_epoch {
            return Err(RemoteError::Fenced { current_epoch });
        }
        if allowance <= self.granted {
            return Ok(());
        }
        let additional =
            u32::try_from(allowance - self.granted).map_err(|_| RemoteError::Capacity)?;
        self.credit = self
            .credit
            .checked_add(additional)
            .filter(|bytes| *bytes <= MAX_OUTPUT_CREDIT)
            .ok_or(RemoteError::Capacity)?;
        self.granted = allowance;
        let wake = lock(&self.source)
            .listeners
            .get_mut(&self.listener)
            .and_then(|waiter| waiter.take(&Notice::Terminal));
        if let Some(waker) = wake {
            waker.wake();
        }
        Ok(())
    }

    pub(crate) fn poll(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<std::result::Result<OutputChunk, RemoteError>> {
        let mut state = lock(&self.source);
        let current_epoch = self.lease_epoch.load(Ordering::Acquire);
        if current_epoch != self.fencing_epoch {
            return Poll::Ready(Err(RemoteError::Fenced { current_epoch }));
        }
        if let Err(error) = state.check_offset(self.offset) {
            return Poll::Ready(Err(error));
        }
        if (self.credit > 0 && self.offset < state.total_bytes)
            || (state.producer == Producer::Closed
                && (self.offset == state.total_bytes || state.ring.is_empty()))
        {
            let chunk = state.chunk(
                self.stream,
                self.offset,
                self.credit.min(MAX_OUTPUT_CHUNK_BYTES),
            );
            self.offset = chunk.next_offset;
            self.credit -= chunk.data.len() as u32;
            return Poll::Ready(Ok(chunk));
        }
        let waiter = state
            .listeners
            .get_mut(&self.listener)
            .expect("registered subscription");
        *waiter = if self.credit == 0 {
            Waiter::Terminal(cx.waker().clone())
        } else {
            Waiter::Data(cx.waker().clone())
        };
        Poll::Pending
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        lock(&self.source).listeners.remove(&self.listener);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;
    use std::task::Wake;

    use super::*;

    #[derive(Default)]
    struct Wakes(AtomicUsize);

    impl Wake for Wakes {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn data_wakes_only_with_credit_and_discard_finishes_an_expired_cursor() {
        let capture = ProcessOutput::open(NonZeroUsize::new(4).unwrap(), LaunchMode::Pipes);
        let stream = OutputStream::Stdout;
        let epoch = Arc::new(AtomicU64::new(7));
        let mut subscription = capture.subscribe(stream, 0, 0, epoch, 7).unwrap();
        let wakes = Arc::new(Wakes::default());
        let waker = Waker::from(Arc::clone(&wakes));
        let mut cx = Context::from_waker(&waker);
        assert!(subscription.poll(&mut cx).is_pending());
        capture.append(stream, b"abcdef").unwrap();
        assert_eq!(wakes.0.load(Ordering::Relaxed), 0);

        subscription.grant(1).unwrap();
        assert_eq!(wakes.0.load(Ordering::Relaxed), 1);
        let Poll::Ready(Ok(chunk)) = subscription.poll(&mut cx) else {
            panic!("grant should make output ready");
        };
        assert_eq!(
            (chunk.base_offset, chunk.offset, chunk.next_offset),
            (2, 2, 3)
        );
        assert_eq!(chunk.data, b"c"[..]);
        assert!(subscription.poll(&mut cx).is_pending());
        subscription.grant(1).unwrap();
        assert!(subscription.poll(&mut cx).is_pending());
        assert_eq!(wakes.0.load(Ordering::Relaxed), 1);

        capture.discard();
        assert_eq!(wakes.0.load(Ordering::Relaxed), 2);
        let Poll::Ready(Ok(chunk)) = subscription.poll(&mut cx) else {
            panic!("discard should complete the subscription");
        };
        assert_eq!((chunk.base_offset, chunk.next_offset), (6, 6));
        assert!(chunk.eof && chunk.data.is_empty());
    }

    #[test]
    fn stale_terminal_subscription_reports_current_epoch() {
        let capture = ProcessOutput::open(
            NonZeroUsize::new(4).unwrap(),
            LaunchMode::Pty(octoii_sandbox::PtySize { rows: 24, cols: 80 }),
        );
        let epoch = Arc::new(AtomicU64::new(7));
        let mut subscription = capture
            .subscribe(OutputStream::Terminal, 0, 1, Arc::clone(&epoch), 7)
            .unwrap();
        capture.append(OutputStream::Terminal, b"tail").unwrap();
        epoch.store(8, Ordering::Release);
        capture.fence(8);
        capture.append(OutputStream::Terminal, b"late").unwrap();

        assert_eq!(capture.watermarks().terminal_bytes, 4);
        assert!(matches!(
            capture.read(OutputStream::Terminal, 0, 1),
            Err(RemoteError::Fenced { current_epoch: 8 })
        ));
        assert!(matches!(
            subscription.grant(2),
            Err(RemoteError::Fenced { current_epoch: 8 })
        ));
        assert!(matches!(
            subscription.poll(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(Err(RemoteError::Fenced { current_epoch: 8 }))
        ));
    }
}
