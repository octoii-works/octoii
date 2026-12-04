use bytes::Bytes;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::{DaemonWriter, OctoiiStore, SessionKey, Volume, invalid_operation};
use crate::{HlcTimestamp, LeaseGuard, ReadView, StoreError, VolumeReader, VolumeWriter, WriteOp};

/// A durable cross-Session message. Receipt of this record is not execution.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OutboxMessage {
    pub dispatch_id: [u8; 16],
    pub source: [u8; 16],
    pub target: [u8; 16],
    pub recipient: [u8; 16],
    pub payload: Bytes,
}

/// A scheduled delivery. Firing an alarm queues a durable delivery record.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Alarm {
    pub due: HlcTimestamp,
    pub message: OutboxMessage,
}

impl<S: VolumeReader + VolumeWriter> OctoiiStore<S, DaemonWriter> {
    /// Persist the source record before a relay may attempt delivery.
    pub async fn enqueue_outbox(
        &self,
        lease: &LeaseGuard,
        message: &OutboxMessage,
    ) -> Result<(), StoreError> {
        if message.source == message.target {
            return Err(invalid_operation("outbox target must be another Session"));
        }
        let wire = encode(message)?;
        let digest = Bytes::copy_from_slice(blake3::hash(&wire).as_bytes());
        self.insert_message(
            lease,
            Volume::Session(message.source),
            SessionKey::Outbox(message.dispatch_id).encode(),
            wire,
            Some((SessionKey::OutboxAck(message.dispatch_id).encode(), digest)),
            None,
        )
        .await
    }

    /// Insert the target record exactly once before acknowledging it at the source.
    /// A crash between the two commits leaves a retryable source record.
    pub async fn deliver_outbox(
        &self,
        source: [u8; 16],
        dispatch_id: [u8; 16],
        source_lease: &LeaseGuard,
        target_lease: &LeaseGuard,
    ) -> Result<bool, StoreError> {
        let source_volume = Volume::Session(source);
        self.require_volume_lease(source_volume, source_lease)?;
        let source_key = SessionKey::Outbox(dispatch_id).encode();
        let view = self.open_view(source_volume).await?;
        let Some(wire) = view.get(&source_key).await? else {
            return Ok(false);
        };
        let message: OutboxMessage = decode(&wire)?;
        if message.source != source
            || message.dispatch_id != dispatch_id
            || message.source == message.target
        {
            return Err(invalid_operation(
                "outbox message does not match its source",
            ));
        }
        self.substrate.lease_time(source_lease).await?;
        self.insert_message(
            target_lease,
            Volume::Session(message.target),
            SessionKey::Delivery(dispatch_id).encode(),
            wire.clone(),
            None,
            Some(dispatch_id),
        )
        .await?;
        self.commit(
            source_volume,
            source_lease,
            Some(view.cursor()),
            vec![
                expect_value(source_key.clone(), &wire),
                WriteOp::Put {
                    key: SessionKey::OutboxAck(dispatch_id).encode(),
                    value: Bytes::copy_from_slice(blake3::hash(&wire).as_bytes()),
                    blobs: Vec::new(),
                },
                WriteOp::Delete { key: source_key },
            ],
        )
        .await?;
        Ok(true)
    }

    pub async fn schedule_alarm(
        &self,
        lease: &LeaseGuard,
        alarm: &Alarm,
    ) -> Result<(), StoreError> {
        let message = &alarm.message;
        let acknowledgement = if message.target == message.source {
            Some((
                SessionKey::Delivery(message.dispatch_id).encode(),
                encode(message)?,
            ))
        } else {
            None
        };
        self.insert_message(
            lease,
            Volume::Session(message.source),
            SessionKey::Alarm(message.dispatch_id).encode(),
            encode(alarm)?,
            acknowledgement,
            None,
        )
        .await
    }

    /// Atomically convert a due timer to an outbox message. The commit verifies
    /// the lease again, so a stale timer cannot publish after a transfer of authority.
    pub async fn fire_alarm(
        &self,
        session: [u8; 16],
        dispatch_id: [u8; 16],
        lease: &LeaseGuard,
    ) -> Result<bool, StoreError> {
        let volume = Volume::Session(session);
        self.require_volume_lease(volume, lease)?;
        let now = self.substrate.lease_time(lease).await?;
        let view = self.open_view(volume).await?;
        let key = SessionKey::Alarm(dispatch_id).encode();
        let Some(wire) = view.get(&key).await? else {
            return Ok(false);
        };
        let alarm: Alarm = decode(&wire)?;
        if alarm.message.source != session || alarm.message.dispatch_id != dispatch_id {
            return Err(invalid_operation("alarm does not match its source"));
        }
        if alarm.due > now {
            return Ok(false);
        }
        let destination = if alarm.message.target == session {
            SessionKey::Delivery(dispatch_id)
        } else {
            SessionKey::Outbox(dispatch_id)
        }
        .encode();
        let value = encode(&alarm.message)?;
        let mut writes = vec![
            expect_value(key.clone(), &wire),
            WriteOp::Delete { key },
            WriteOp::ExpectAbsent {
                key: destination.clone(),
            },
            WriteOp::Put {
                key: destination,
                value: value.clone(),
                blobs: Vec::new(),
            },
        ];
        if alarm.message.target == session {
            enqueue_ready(dispatch_id, value, &mut writes);
        }
        self.commit(volume, lease, Some(view.cursor()), writes)
            .await?;
        Ok(true)
    }

    async fn insert_message(
        &self,
        lease: &LeaseGuard,
        volume: Volume,
        key: Bytes,
        value: Bytes,
        acknowledgement: Option<(Bytes, Bytes)>,
        ready: Option<[u8; 16]>,
    ) -> Result<(), StoreError> {
        self.require_volume_lease(volume, lease)?;
        let view = self.open_view(volume).await?;
        if let Some((key, expected)) = acknowledgement
            && let Some(digest) = view.get(&key).await?
        {
            self.substrate.lease_time(lease).await?;
            return if digest == expected {
                Ok(())
            } else {
                Err(invalid_operation(
                    "different delivery already uses this dispatch ID",
                ))
            };
        }
        if let Some(existing) = view.get(&key).await? {
            if existing != value {
                return Err(invalid_operation(
                    "different delivery already uses this dispatch ID",
                ));
            }
            self.substrate.lease_time(lease).await?;
            return Ok(());
        }
        let mut writes = vec![
            WriteOp::ExpectAbsent { key: key.clone() },
            WriteOp::Put {
                key,
                value: value.clone(),
                blobs: Vec::new(),
            },
        ];
        if let Some(id) = ready {
            enqueue_ready(id, value, &mut writes);
        }
        self.commit(volume, lease, Some(view.cursor()), writes)
            .await?;
        Ok(())
    }

    fn require_volume_lease(&self, volume: Volume, lease: &LeaseGuard) -> Result<(), StoreError> {
        if self.volume_id(volume) != lease.volume {
            return Err(StoreError::Unauthorized);
        }
        Ok(())
    }
}

fn enqueue_ready(id: [u8; 16], value: Bytes, writes: &mut Vec<WriteOp>) {
    let key = SessionKey::ReadyDelivery(id).encode();
    writes.push(WriteOp::ExpectAbsent { key: key.clone() });
    writes.push(WriteOp::Put {
        key,
        value,
        blobs: Vec::new(),
    });
}

fn expect_value(key: Bytes, value: &[u8]) -> WriteOp {
    WriteOp::ExpectHash {
        key,
        blake3: *blake3::hash(value).as_bytes(),
    }
}

fn encode(value: &impl Serialize) -> Result<Bytes, StoreError> {
    postcard::to_stdvec(value)
        .map(Bytes::from)
        .map_err(|_| invalid_operation("could not encode delivery"))
}

fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, StoreError> {
    let (value, rest) = postcard::take_from_bytes(bytes)
        .map_err(|_| invalid_operation("invalid delivery record"))?;
    if !rest.is_empty() {
        return Err(invalid_operation("invalid delivery record tail"));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HostId, MemVolumeStore};
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };

    const AUTHORITY: HostId = HostId([41; 32]);
    const SOURCE: [u8; 16] = [42; 16];
    const TARGET: [u8; 16] = [43; 16];
    const ID: [u8; 16] = [44; 16];

    fn fixture(clock: &Arc<AtomicU64>) -> OctoiiStore<MemVolumeStore> {
        let clock = clock.clone();
        OctoiiStore::daemon_writer(
            MemVolumeStore::new(AUTHORITY, move || HlcTimestamp {
                physical_ms: clock.load(Ordering::Relaxed),
                ..HlcTimestamp::default()
            }),
            AUTHORITY,
        )
    }

    fn message(target: [u8; 16]) -> OutboxMessage {
        OutboxMessage {
            dispatch_id: ID,
            source: SOURCE,
            target,
            recipient: [45; 16],
            payload: Bytes::from_static(b"queued message"),
        }
    }

    #[tokio::test]
    async fn retry_after_target_receipt_deduplicates_and_removes_source() {
        let store = fixture(&Arc::new(AtomicU64::new(10)));
        for id in [SOURCE, TARGET] {
            store.open_volume(Volume::Session(id)).await.unwrap();
        }
        let source = store
            .acquire_lease(Volume::Session(SOURCE), 500)
            .await
            .unwrap();
        let target = store
            .acquire_lease(Volume::Session(TARGET), 500)
            .await
            .unwrap();
        let message = message(TARGET);
        let receipt = SessionKey::Delivery(ID).encode();
        let wire = encode(&message).unwrap();
        store.enqueue_outbox(&source, &message).await.unwrap();
        // Model the last durable state after a crash between target receipt and source acknowledgement.
        store
            .insert_message(
                &target,
                Volume::Session(TARGET),
                receipt.clone(),
                wire.clone(),
                None,
                Some(ID),
            )
            .await
            .unwrap();
        let before = store
            .open_view(Volume::Session(TARGET))
            .await
            .unwrap()
            .cursor()
            .clone();
        assert!(
            store
                .deliver_outbox(SOURCE, ID, &source, &target)
                .await
                .unwrap()
        );
        let view = store.open_view(Volume::Session(TARGET)).await.unwrap();
        assert_eq!(view.cursor(), &before);
        assert_eq!(view.get(&receipt).await.unwrap(), Some(wire));
        assert!(
            !store
                .deliver_outbox(SOURCE, ID, &source, &target)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn lease_loss_stops_due_alarm_and_next_epoch_fires_persisted_alarm_once() {
        let clock = Arc::new(AtomicU64::new(10));
        let store = fixture(&clock);
        let volume = Volume::Session(SOURCE);
        store.open_volume(volume).await.unwrap();
        let old = store.acquire_lease(volume, 5).await.unwrap();
        store
            .schedule_alarm(
                &old,
                &Alarm {
                    due: HlcTimestamp {
                        physical_ms: 23,
                        ..HlcTimestamp::default()
                    },
                    message: message(SOURCE),
                },
            )
            .await
            .unwrap();
        assert!(!store.fire_alarm(SOURCE, ID, &old).await.unwrap());
        clock.store(24, Ordering::Relaxed);
        assert!(matches!(
            store.fire_alarm(SOURCE, ID, &old).await,
            Err(StoreError::EpochFenced(_))
        ));
        let replacement = store.acquire_lease(volume, 500).await.unwrap();
        assert!(store.fire_alarm(SOURCE, ID, &replacement).await.unwrap());
        assert!(!store.fire_alarm(SOURCE, ID, &replacement).await.unwrap());
        let view = store.open_view(volume).await.unwrap();
        assert_eq!(
            view.get(&SessionKey::Delivery(ID).encode()).await.unwrap(),
            Some(encode(&message(SOURCE)).unwrap())
        );
    }
}
