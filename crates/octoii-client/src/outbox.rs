//! Offline-capable idempotent client Outbox backed by atomic CBOR persistence.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use octoii_core::AskId;
use octoii_protocol::SendProcMessageRequest;
use serde::{Deserialize, Serialize};

use crate::{ClientError, OctoiiClient};

const OUTBOX_FORMAT_VERSION: u16 = 1;
static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(1);

/// Queued idempotent operation stored inside [`Outbox`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum OutboxAction {
    ProcSend(SendProcMessageRequest),
    AskReply {
        id: AskId,
        digest: [u8; 32],
        answer: String,
    },
}

/// Persisted FIFO outbox item waiting to be replayed to Ring 0.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OutboxEntry {
    pub idempotency_key: String,
    pub action: OutboxAction,
    pub queued_ms: u64,
    pub attempts: u32,
}

/// Summary produced by [`Outbox::flush`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct OutboxFlushReport {
    pub delivered: usize,
    pub dropped_permanent: usize,
    pub remaining: usize,
}

#[derive(Serialize)]
struct OutboxFileRef<'a> {
    version: u16,
    entries: &'a [OutboxEntry],
}

#[derive(Deserialize)]
struct OutboxFile {
    version: u16,
    entries: Vec<OutboxEntry>,
}

/// Offline FIFO outbox with idempotency-key deduplication and atomic CBOR disk persistence.
#[derive(Clone, Debug)]
pub struct Outbox {
    path: Option<PathBuf>,
    entries: Vec<OutboxEntry>,
}

impl Outbox {
    /// Creates an ephemeral in-memory outbox (no disk persistence).
    pub fn in_memory() -> Self {
        Self {
            path: None,
            entries: Vec::new(),
        }
    }

    /// Opens or creates a CBOR-persisted outbox at `path`, automatically recovering any pending entries.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let entries = match fs::read(&path) {
            Ok(bytes) => {
                if bytes.is_empty() {
                    Vec::new()
                } else {
                    let mut cursor = io::Cursor::new(bytes.as_slice());
                    let decoded: OutboxFile = ciborium::from_reader(&mut cursor).map_err(|e| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("corrupt CBOR outbox: {e}"),
                        )
                    })?;
                    if cursor.position() as usize != bytes.len() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "trailing bytes in CBOR outbox",
                        ));
                    }
                    if decoded.version != OUTBOX_FORMAT_VERSION {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("unsupported outbox version {}", decoded.version),
                        ));
                    }
                    decoded.entries
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(err) => return Err(err),
        };

        Ok(Self {
            path: Some(path),
            entries,
        })
    }

    /// Enqueues `action` under `idempotency_key` with caller-supplied `now_ms`.
    /// Returns `Ok(false)` if an entry with the same `idempotency_key` is already pending.
    pub fn enqueue(
        &mut self,
        idempotency_key: impl Into<String>,
        action: OutboxAction,
        now_ms: u64,
    ) -> io::Result<bool> {
        let idempotency_key = idempotency_key.into();
        if self
            .entries
            .iter()
            .any(|entry| entry.idempotency_key == idempotency_key)
        {
            return Ok(false);
        }

        self.entries.push(OutboxEntry {
            idempotency_key,
            action,
            queued_ms: now_ms,
            attempts: 0,
        });
        if let Err(err) = self.persist() {
            self.entries.pop();
            return Err(err);
        }
        Ok(true)
    }

    pub fn pending(&self) -> &[OutboxEntry] {
        &self.entries
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Replays pending entries in FIFO order through `client`, forwarding each entry's
    /// `idempotency_key` and stopping immediately on transient transport errors.
    pub async fn flush(&mut self, client: &OctoiiClient) -> io::Result<OutboxFlushReport> {
        let mut delivered = 0usize;
        let mut dropped_permanent = 0usize;
        let mut dirty = false;

        while let Some(entry) = self.entries.first().cloned() {
            let key = entry.idempotency_key.clone();
            let outcome = match &entry.action {
                OutboxAction::ProcSend(req) => {
                    let mut req = req.clone();
                    req.idempotency_key = Some(key);
                    client.proc_send(req).await.map(|_| ())
                }
                OutboxAction::AskReply { id, digest, answer } => client
                    .ask_reply(*id, *digest, answer.clone(), Some(key))
                    .await
                    .map(|_| ()),
            };

            match outcome {
                Ok(()) => {
                    self.entries.remove(0);
                    delivered += 1;
                    dirty = true;
                }
                Err(ClientError::Kernel(_)) => {
                    self.entries.remove(0);
                    dropped_permanent += 1;
                    dirty = true;
                }
                Err(
                    ClientError::Io(_)
                    | ClientError::Wire(_)
                    | ClientError::Closed
                    | ClientError::UnexpectedReply,
                ) => {
                    if let Some(head) = self.entries.first_mut() {
                        head.attempts = head.attempts.saturating_add(1);
                    }
                    dirty = true;
                    break;
                }
            }
        }

        if dirty {
            self.persist()?;
        }

        Ok(OutboxFlushReport {
            delivered,
            dropped_permanent,
            remaining: self.entries.len(),
        })
    }

    fn persist(&self) -> io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let snapshot = OutboxFileRef {
            version: OUTBOX_FORMAT_VERSION,
            entries: &self.entries,
        };
        let mut encoded = Vec::new();
        ciborium::into_writer(&snapshot, &mut encoded)
            .map_err(|e| io::Error::other(format!("encode CBOR outbox: {e}")))?;
        atomic_write_private(path, &encoded)
    }
}

fn atomic_write_private(target: &Path, bytes: &[u8]) -> io::Result<()> {
    let pid = std::process::id();
    let (tmp_path, mut tmp_file) = loop {
        let seq = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
        let candidate = target.with_extension(format!("cbor.tmp.{pid}.{seq}"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        match opts.open(&candidate) {
            Ok(file) => break (candidate, file),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    };

    let write_res = (|| {
        tmp_file.write_all(bytes)?;
        tmp_file.sync_all()?;
        drop(tmp_file);
        fs::rename(&tmp_path, target)?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::{
        ActorId, DeliveryMode, KernelError, ProcId, ProcInstance, QueueItem, QueueItemId,
        QueueItemStatus, SessionId,
    };
    use octoii_protocol::{MAX_FRAME_BYTES, RpcCall, RpcReply, WireFrame, decode_frame, encode_frame};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixListener;

    fn sample_send(session_id: SessionId, text: &str) -> OutboxAction {
        OutboxAction::ProcSend(SendProcMessageRequest {
            session_id,
            target: Some(ProcInstance {
                proc_id: ProcId([0x22; 16]),
                instance_gen: 1,
            }),
            text: text.to_string(),
            mode: DeliveryMode::Steer,
            idempotency_key: Some("caller-key-overridden".to_string()),
            attribute_sender: false,
        })
    }

    #[test]
    fn outbox_deduplicates_and_recovers_from_cbor_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("outbox.cbor");
        let sid = SessionId([0x11; 16]);
        let ask_id = AskId([0x33; 16]);
        let digest = [0x44; 32];

        let mut box1 = Outbox::open(&path).unwrap();
        assert!(box1.is_empty());
        assert_eq!(box1.len(), 0);

        assert!(
            box1.enqueue("k-send-1", sample_send(sid, "hello"), 1_000)
                .unwrap()
        );
        // Duplicate idempotency_key is ignored cleanly.
        assert!(
            !box1
                .enqueue("k-send-1", sample_send(sid, "duplicate"), 1_001)
                .unwrap()
        );
        assert!(
            box1.enqueue(
                "k-ask-1",
                OutboxAction::AskReply {
                    id: ask_id,
                    digest,
                    answer: "allow".to_string(),
                },
                2_000,
            )
            .unwrap()
        );
        assert_eq!(box1.len(), 2);
        drop(box1);

        // Reopen from CBOR file on disk and verify exact FIFO restoration.
        let box2 = Outbox::open(&path).unwrap();
        assert_eq!(box2.len(), 2);
        assert_eq!(box2.pending()[0].idempotency_key, "k-send-1");
        assert_eq!(box2.pending()[0].queued_ms, 1_000);
        assert_eq!(box2.pending()[0].attempts, 0);
        assert_eq!(box2.pending()[1].idempotency_key, "k-ask-1");
        assert_eq!(box2.pending()[1].queued_ms, 2_000);
        assert_eq!(
            box2.pending()[1].action,
            OutboxAction::AskReply {
                id: ask_id,
                digest,
                answer: "allow".to_string(),
            }
        );

        // Corrupt CBOR file returns InvalidData error instead of silent data loss.
        fs::write(&path, b"not-valid-cbor").unwrap();
        assert_eq!(
            Outbox::open(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[tokio::test]
    async fn outbox_flush_handles_ok_permanent_kernel_drop_and_transient_disconnect() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("mock.sock");
        let outbox_path = dir.path().join("outbox.cbor");
        let sid = SessionId([0xaa; 16]);
        let ask_id = AskId([0xbb; 16]);
        let digest = [0xcc; 32];

        let mut outbox = Outbox::open(&outbox_path).unwrap();
        assert!(outbox.enqueue("k-1-ok", sample_send(sid, "first"), 100).unwrap());
        assert!(
            outbox
                .enqueue(
                    "k-2-perm",
                    OutboxAction::AskReply {
                        id: ask_id,
                        digest,
                        answer: "allow".to_string(),
                    },
                    200,
                )
                .unwrap()
        );
        assert!(outbox.enqueue("k-3-retry", sample_send(sid, "third"), 300).unwrap());

        let listener = UnixListener::bind(&sock).unwrap();
        let server_task = tokio::spawn(async move {
            let mut seen_keys = Vec::new();
            // Connection 1: k-1-ok -> Ok, k-2-perm -> Kernel EREV_CONFLICT, k-3-retry -> abrupt close.
            let (stream1, _) = listener.accept().await.unwrap();
            let (mut r1, mut w1) = stream1.into_split();
            for step in 0..3 {
                let mut len_buf = [0u8; 4];
                r1.read_exact(&mut len_buf).await.unwrap();
                let len = u32::from_be_bytes(len_buf) as usize;
                assert!(len <= MAX_FRAME_BYTES);
                let mut buf = vec![0u8; len];
                r1.read_exact(&mut buf).await.unwrap();
                let WireFrame::Request { id, call, .. } = decode_frame(&buf).unwrap() else {
                    panic!("expected request");
                };
                match (step, call) {
                    (0, RpcCall::ProcSend(req)) => {
                        seen_keys.push(req.idempotency_key.clone());
                        let reply = RpcReply::QueueItem(QueueItem {
                            id: QueueItemId([1; 16]),
                            session_id: req.session_id,
                            target: req.target,
                            sender: ActorId([2; 32]),
                            text: req.text,
                            mode: req.mode,
                            status: QueueItemStatus::Delivered,
                            created_ms: 100,
                            delivered_ms: Some(101),
                            attribute_sender: false,
                        });
                        let payload = encode_frame(&WireFrame::response(id, Ok(reply))).unwrap();
                        w1.write_all(&(payload.len() as u32).to_be_bytes())
                            .await
                            .unwrap();
                        w1.write_all(&payload).await.unwrap();
                    }
                    (
                        1,
                        RpcCall::AskReply {
                            idempotency_key, ..
                        },
                    ) => {
                        seen_keys.push(idempotency_key);
                        let payload = encode_frame(&WireFrame::response(
                            id,
                            Err(KernelError::erev_conflict("stale digest")),
                        ))
                        .unwrap();
                        w1.write_all(&(payload.len() as u32).to_be_bytes())
                            .await
                            .unwrap();
                        w1.write_all(&payload).await.unwrap();
                    }
                    (2, RpcCall::ProcSend(req)) => {
                        seen_keys.push(req.idempotency_key);
                        drop(w1);
                        drop(r1);
                        break;
                    }
                    other => panic!("unexpected step/call: {other:?}"),
                }
            }

            // Connection 2: replays k-3-retry -> Ok.
            let (stream2, _) = listener.accept().await.unwrap();
            let (mut r2, mut w2) = stream2.into_split();
            let mut len_buf = [0u8; 4];
            r2.read_exact(&mut len_buf).await.unwrap();
            let len = u32::from_be_bytes(len_buf) as usize;
            let mut buf = vec![0u8; len];
            r2.read_exact(&mut buf).await.unwrap();
            let WireFrame::Request { id, call, .. } = decode_frame(&buf).unwrap() else {
                panic!("expected request");
            };
            let RpcCall::ProcSend(req) = call else {
                panic!("expected ProcSend");
            };
            seen_keys.push(req.idempotency_key.clone());
            let reply = RpcReply::QueueItem(QueueItem {
                id: QueueItemId([3; 16]),
                session_id: req.session_id,
                target: req.target,
                sender: ActorId([2; 32]),
                text: req.text,
                mode: req.mode,
                status: QueueItemStatus::Delivered,
                created_ms: 300,
                delivered_ms: Some(301),
                attribute_sender: false,
            });
            let payload = encode_frame(&WireFrame::response(id, Ok(reply))).unwrap();
            w2.write_all(&(payload.len() as u32).to_be_bytes())
                .await
                .unwrap();
            w2.write_all(&payload).await.unwrap();
            seen_keys
        });

        let client1 = OctoiiClient::connect(&sock).await.unwrap();
        let report1 = outbox.flush(&client1).await.unwrap();
        assert_eq!(
            report1,
            OutboxFlushReport {
                delivered: 1,
                dropped_permanent: 1,
                remaining: 1,
            }
        );
        assert_eq!(outbox.len(), 1);
        assert_eq!(outbox.pending()[0].idempotency_key, "k-3-retry");
        assert_eq!(outbox.pending()[0].attempts, 1);

        // Reopen persisted outbox from disk and verify remaining item + incremented attempts survived.
        let mut reopened = Outbox::open(&outbox_path).unwrap();
        assert_eq!(reopened.len(), 1);
        assert_eq!(reopened.pending()[0].idempotency_key, "k-3-retry");
        assert_eq!(reopened.pending()[0].attempts, 1);

        let client2 = OctoiiClient::connect(&sock).await.unwrap();
        let report2 = reopened.flush(&client2).await.unwrap();
        assert_eq!(
            report2,
            OutboxFlushReport {
                delivered: 1,
                dropped_permanent: 0,
                remaining: 0,
            }
        );
        assert!(reopened.is_empty());

        let seen_keys = server_task.await.unwrap();
        assert_eq!(
            seen_keys,
            vec![
                Some("k-1-ok".to_string()),
                Some("k-2-perm".to_string()),
                Some("k-3-retry".to_string()),
                Some("k-3-retry".to_string()),
            ]
        );
    }
}
