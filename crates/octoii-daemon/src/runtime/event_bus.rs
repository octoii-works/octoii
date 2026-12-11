//! Bounded monotonic-`seq` kernel event bus with durable versioned `O1` append-only log
//! persistence, gap-free cursor replay across restarts, and per-subscriber `SessionId` /
//! `GrantScope` authorization filtering.

use std::collections::{BTreeSet, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use octoii_core::{ActorId, EventSubId, KernelEvent, KernelEventKind, SessionId};
use octoii_runtime::node::{ensure_private_dir, write_private_file};
use octoii_storage::codec::{RecordSchema, families};
use tokio::sync::{broadcast, watch};

/// Bounded ring capacity for in-memory cursor replay (`events.watch(after_seq)`).
pub const MAX_RETAINED_EVENTS: usize = 4096;
const COMPACT_THRESHOLD_RECORDS: usize = MAX_RETAINED_EVENTS * 2;
const MAX_SINGLE_EVENT_RECORD_BYTES: usize = 512 * 1024;
const BROADCAST_CAPACITY: usize = 512;

const EVENT_SCHEMA: RecordSchema<KernelEvent> = RecordSchema::for_family(families::EVENT_LOG);

struct PersistentEventLog {
    path: PathBuf,
    file: File,
    records_on_disk: usize,
}

impl PersistentEventLog {
    fn open(path: PathBuf) -> io::Result<(Self, u64, VecDeque<KernelEvent>)> {
        if let Some(parent) = path.parent() {
            ensure_private_dir(parent)?;
        }
        let mut retained = VecDeque::with_capacity(256);
        let mut highest_seq: u64 = 0;
        let mut valid_len: u64 = 0;
        let mut total_records: usize = 0;

        if path.exists() {
            let mut reader = File::open(&path)?;
            let mut raw = Vec::new();
            reader.read_to_end(&mut raw)?;
            let mut cursor = 0usize;
            while cursor + 4 <= raw.len() {
                let len = u32::from_be_bytes([
                    raw[cursor],
                    raw[cursor + 1],
                    raw[cursor + 2],
                    raw[cursor + 3],
                ]) as usize;
                if len == 0 || len > MAX_SINGLE_EVENT_RECORD_BYTES || cursor + 4 + len > raw.len() {
                    break;
                }
                let slice = &raw[cursor + 4..cursor + 4 + len];
                let Ok(event) = EVENT_SCHEMA.decode(slice) else {
                    break;
                };
                highest_seq = highest_seq.max(event.seq);
                if retained.len() >= MAX_RETAINED_EVENTS {
                    retained.pop_front();
                }
                retained.push_back(event);
                total_records += 1;
                cursor += 4 + len;
                valid_len = cursor as u64;
            }
            // Truncate any torn trailing bytes left by a sudden crash.
            if (cursor as u64) < raw.len() as u64 {
                let trunc_file = OpenOptions::new().write(true).open(&path)?;
                trunc_file.set_len(valid_len)?;
            }
        }

        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&path)?;
        let log = Self {
            path,
            file,
            records_on_disk: total_records,
        };
        Ok((log, highest_seq.saturating_add(1), retained))
    }

    fn append(&mut self, event: &KernelEvent, retained: &VecDeque<KernelEvent>) -> io::Result<()> {
        let encoded = EVENT_SCHEMA
            .encode(event)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
        let len = u32::try_from(encoded.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "event record too large"))?;
        self.file.write_all(&len.to_be_bytes())?;
        self.file.write_all(&encoded)?;
        self.records_on_disk += 1;
        if self.records_on_disk >= COMPACT_THRESHOLD_RECORDS {
            self.compact(retained)?;
        }
        Ok(())
    }

    fn compact(&mut self, retained: &VecDeque<KernelEvent>) -> io::Result<()> {
        let mut buf = Vec::new();
        for ev in retained {
            let encoded = EVENT_SCHEMA
                .encode(ev)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
            let len = u32::try_from(encoded.len()).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "event record too large")
            })?;
            buf.extend_from_slice(&len.to_be_bytes());
            buf.extend_from_slice(&encoded);
        }
        write_private_file(&self.path, &buf)?;
        self.file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&self.path)?;
        self.records_on_disk = retained.len();
        Ok(())
    }
}

struct EventLogState {
    next_seq: u64,
    retained: VecDeque<KernelEvent>,
    disk: Option<PersistentEventLog>,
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
                disk: None,
            })),
            tx,
        }
    }

    /// Opens a durable event bus backed by a private `0600` versioned `O1` append-only log,
    /// recovering retained events and continuing `seq` monotonically across restarts.
    pub fn with_log_path(path: impl AsRef<Path>) -> io::Result<Self> {
        let (disk, next_seq, retained) = PersistentEventLog::open(path.as_ref().to_path_buf())?;
        let (tx, _) = broadcast::channel(BROADCAST_CAPACITY);
        Ok(Self {
            state: Arc::new(Mutex::new(EventLogState {
                next_seq,
                retained,
                disk: Some(disk),
            })),
            tx,
        })
    }

    /// Publishes an event, assigning the next strictly monotonic `seq` number and persisting it
    /// to the durable append-only log when configured.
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
        let state = &mut *guard;
        if let Some(disk) = state.disk.as_mut()
            && let Err(err) = disk.append(&event, &state.retained)
        {
            tracing::warn!(%err, seq = event.seq, "failed to persist kernel event");
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::SessionStatus;

    #[tokio::test]
    async fn event_bus_persists_recovers_torn_tail_and_continues_monotonic_seq() {
        let dir = tempfile::tempdir().unwrap();
        let log_path = dir.path().join("events.o1.log");
        let actor = ActorId([0x11; 32]);
        let sid = SessionId([0x22; 16]);

        {
            let bus = EventBus::with_log_path(&log_path).unwrap();
            let e1 = bus.publish(
                1000,
                actor,
                Some(sid),
                KernelEventKind::SessionUpdated {
                    session_id: sid,
                    rev: 1,
                    status: SessionStatus::Active,
                },
            );
            let e2 = bus.publish(
                1001,
                actor,
                Some(sid),
                KernelEventKind::SessionUpdated {
                    session_id: sid,
                    rev: 2,
                    status: SessionStatus::Archived,
                },
            );
            assert_eq!(e1.seq, 1);
            assert_eq!(e2.seq, 2);
        }

        // Simulate a torn trailing write at the end of the log file.
        let mut f = OpenOptions::new().append(true).open(&log_path).unwrap();
        f.write_all(&[0x00, 0x00, 0x00, 0x40, 0xde, 0xad]).unwrap();
        drop(f);

        // Reopen recovers events 1..=2, truncates torn tail, and assigns seq = 3 next.
        let bus2 = EventBus::with_log_path(&log_path).unwrap();
        let e3 = bus2.publish(
            2000,
            actor,
            Some(sid),
            KernelEventKind::SessionUpdated {
                session_id: sid,
                rev: 3,
                status: SessionStatus::Deleted,
            },
        );
        assert_eq!(e3.seq, 3);

        let (latest, mut stream, _cancel) = bus2.subscribe(EventSubId(1), 1, Some(sid), None);
        assert_eq!(latest, 3);
        let r2 = stream.next_event().await.unwrap();
        let r3 = stream.next_event().await.unwrap();
        assert_eq!(r2.seq, 2);
        assert_eq!(r3.seq, 3);
    }
}
