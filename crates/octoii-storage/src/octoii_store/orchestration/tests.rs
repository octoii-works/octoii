use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use super::*;
use crate::{HlcTimestamp, MemVolumeStore, PreconditionKind};

const HOST: HostId = HostId([41; 32]);
const OTHER_HOST: HostId = HostId([42; 32]);
const SESSION: [u8; 16] = [43; 16];
const OTHER_SESSION: [u8; 16] = [44; 16];
const PROC: [u8; 16] = *b"id/with/slashes\0";
const OTHER_PROC: [u8; 16] = [46; 16];
const VOLUME: Volume = Volume::Session(SESSION);
const GENERATION: NonZeroU64 = NonZeroU64::new(7).unwrap();
type Record = MailboxRecord<u64>;

async fn fixture() -> (OctoiiStore<MemVolumeStore>, LeaseGuard, Arc<AtomicU64>) {
    let clock = Arc::new(AtomicU64::new(10));
    let time = clock.clone();
    let store = OctoiiStore::daemon_writer(
        MemVolumeStore::new(HOST, move || HlcTimestamp {
            physical_ms: time.load(Ordering::Relaxed),
            ..HlcTimestamp::default()
        }),
        HOST,
    );
    store.open_volume(VOLUME).await.unwrap();
    let lease = store.acquire_lease(VOLUME, 10).await.unwrap();
    (store, lease, clock)
}

fn seq(value: u64) -> NonZeroU64 {
    NonZeroU64::new(value).unwrap()
}

fn mailbox(proc: [u8; 16], value: u64) -> StoreKey<'static> {
    StoreKey::Mailbox {
        proc,
        seq: seq(value),
    }
}

fn head(value: u64, pending: &[u64]) -> Record {
    Record::Head {
        session: SESSION,
        proc: PROC,
        instance_gen: GENERATION,
        high_water: seq(value),
        pending: pending.iter().map(|&seq_no| seq(seq_no)).collect(),
    }
}

fn envelope(value: u64) -> Record {
    Record::Envelope {
        session: SESSION,
        proc: PROC,
        instance_gen: GENERATION,
        seq: seq(value),
        envelope: value,
    }
}

fn worktree() -> WorktreeLease {
    WorktreeLease {
        session: SESSION,
        proc: PROC,
        instance_gen: seq(7),
        host: HOST,
        workspace: [47; 16],
        workspace_root: "/workspace/repository".into(),
        workspace_generation: seq(3),
        workspace_identity: WorktreeIdentity {
            device: 1,
            inode: 10,
        },
        git_identity: WorktreeIdentity {
            device: 1,
            inode: 11,
        },
        checkout_identity: None,
        path: "/profile/worktrees/fixture-7".into(),
        branch: "octoii/wt/fixture-7".into(),
        base_commit: "a".repeat(40),
        created_ms: 10,
        state: WorktreeLeaseState::Reserved,
    }
}

#[test]
fn orchestration_keys_use_exact_binary_coordinates_and_numeric_order() {
    let prefix = StoreKey::mailbox_prefix(PROC);
    assert_eq!(
        prefix.as_ref(),
        &[b"proc_mailbox/".as_slice(), &PROC, b"/"].concat()
    );
    let keys = [1, 255, 256, 65_536, u64::MAX].map(|value| {
        let expected = mailbox(PROC, value);
        let bytes = expected.encode();
        assert_eq!(StoreKey::decode(&bytes), Some(expected));
        assert_eq!(&bytes[..prefix.len()], prefix.as_ref());
        assert_eq!(&bytes[prefix.len()..], &value.to_be_bytes());
        bytes
    });
    assert!(keys.windows(2).all(|pair| pair[0] < pair[1]));
    let head = StoreKey::MailboxHead(PROC).encode();
    let lease = StoreKey::WorktreeLease(PROC).encode();
    assert_eq!(
        &head[..],
        &[b"proc_mailbox_head/".as_slice(), &PROC].concat()
    );
    assert_eq!(&lease[..], &[b"proc_worktree/".as_slice(), &PROC].concat());
    assert_eq!(StoreKey::decode(&head), Some(StoreKey::MailboxHead(PROC)));
    assert_eq!(
        StoreKey::decode(&lease),
        Some(StoreKey::WorktreeLease(PROC))
    );
    assert!(!head.starts_with(&prefix));
    assert!(!lease.starts_with(&prefix));
    assert!(!mailbox(OTHER_PROC, 1).encode().starts_with(&prefix));

    let mut missing_separator = keys[0].to_vec();
    missing_separator.remove(prefix.len() - 1);
    let mut bad_family = keys[0].to_vec();
    bad_family[0] = b'X';
    for malformed in [
        [prefix.as_ref(), &[0; 8]].concat(),
        prefix.to_vec(),
        missing_separator,
        bad_family,
        keys[0][..keys[0].len() - 1].to_vec(),
        [keys[0].as_ref(), &[1]].concat(),
        head[..head.len() - 1].to_vec(),
        [head.as_ref(), &[1]].concat(),
        lease[..lease.len() - 1].to_vec(),
        [lease.as_ref(), &[1]].concat(),
    ] {
        assert_eq!(StoreKey::decode(&malformed), None);
    }
}

#[test]
fn v1_schemas_require_exact_kind_coordinate_and_complete_payload() {
    let head = head(7, &[]);
    let envelope = envelope(7);
    let head_wire = encode_record(&head).unwrap();
    let envelope_wire = encode_record(&envelope).unwrap();
    assert_eq!(&head_wire[..7], b"O1\x00\x21\x00\x01\x00");
    assert_eq!(&envelope_wire[..7], b"O1\x00\x21\x00\x01\x01");
    assert_eq!(
        Record::decode_at(SESSION, StoreKey::MailboxHead(PROC), &head_wire),
        Ok(head)
    );
    assert_eq!(
        Record::decode_at(SESSION, mailbox(PROC, 7), &envelope_wire),
        Ok(envelope)
    );
    for (session, key, wire) in [
        (OTHER_SESSION, StoreKey::MailboxHead(PROC), &head_wire),
        (SESSION, StoreKey::MailboxHead(OTHER_PROC), &head_wire),
        (SESSION, mailbox(PROC, 7), &head_wire),
        (SESSION, StoreKey::MailboxHead(PROC), &envelope_wire),
        (SESSION, mailbox(PROC, 8), &envelope_wire),
    ] {
        assert!(matches!(
            Record::decode_at(session, key, wire),
            Err(StoreError::Corrupt { .. })
        ));
    }
    let mut newer = envelope_wire.clone();
    newer[5] = 2;
    assert!(matches!(
        Record::decode_at(SESSION, mailbox(PROC, 7), &newer),
        Err(StoreError::UnsupportedSchemaVersion { tag: 0x21, .. })
    ));
    for wire in [
        &envelope_wire[..envelope_wire.len() - 1],
        &[envelope_wire.as_slice(), &[1]].concat(),
        &vec![0; MAX_MAILBOX_RECORD_BYTES + 1],
    ] {
        assert!(matches!(
            Record::decode_at(SESSION, mailbox(PROC, 7), wire),
            Err(StoreError::Corrupt { .. })
        ));
    }
    let worktree = worktree();
    let wire = encode_record(&worktree).unwrap();
    assert_eq!(&wire[..6], b"O1\x00\x22\x00\x01");
    assert_eq!(WorktreeLease::decode_at(SESSION, PROC, &wire), Ok(worktree));
    assert!(matches!(
        WorktreeLease::decode_at(SESSION, PROC, &head_wire),
        Err(StoreError::SchemaMismatch {
            expected: 0x22,
            found: 0x21
        })
    ));
    assert!(matches!(
        WorktreeLease::decode_at(SESSION, OTHER_PROC, &wire),
        Err(StoreError::Corrupt { .. })
    ));
}

#[tokio::test]
async fn one_batch_orders_high_sequences_and_retention_never_rewinds() {
    let (mut store, lease, _) = fixture().await;
    let view = store.open_view(VOLUME).await.unwrap();
    // Seed a retained baseline without writing hundreds of obsolete envelopes.
    store
        .substrate_mut()
        .commit(
            &lease,
            Some(view.cursor()),
            vec![put(
                StoreKey::MailboxHead(PROC).encode(),
                encode_record(&head(254, &[])).unwrap().into(),
            )],
        )
        .await
        .unwrap();
    let view = store.open_view(VOLUME).await.unwrap();
    let mut batch = store.orchestration_batch(SESSION, &view).unwrap();
    assert_eq!(
        batch
            .append_mailbox(PROC, GENERATION, None, |seq| Ok(seq.get()))
            .await
            .unwrap(),
        MailboxAppend {
            seq: seq(255),
            appended: true
        }
    );
    assert_eq!(
        batch
            .append_mailbox(PROC, GENERATION, None, |seq| Ok(seq.get()))
            .await
            .unwrap(),
        MailboxAppend {
            seq: seq(256),
            appended: true
        }
    );
    assert_eq!(
        batch
            .append_mailbox(OTHER_PROC, GENERATION, None, |seq| Ok(seq.get()))
            .await
            .unwrap(),
        MailboxAppend {
            seq: seq(1),
            appended: true
        }
    );
    store
        .commit_orchestration(&lease, batch, vec![])
        .await
        .unwrap();

    let view = store.open_view(VOLUME).await.unwrap();
    let page = view
        .scan_prefix(&StoreKey::mailbox_prefix(PROC), ScanOrder::Asc, None, 16)
        .await
        .unwrap();
    assert_eq!(
        page.entries
            .iter()
            .map(|(key, _)| StoreKey::decode(key).unwrap())
            .collect::<Vec<_>>(),
        [mailbox(PROC, 255), mailbox(PROC, 256)]
    );
    let range = view
        .scan_range(
            &mailbox(PROC, 255).encode(),
            &mailbox(PROC, 256).encode(),
            ScanOrder::Asc,
            None,
            16,
        )
        .await
        .unwrap();
    assert_eq!(range.entries, page.entries[..1]);
    for (key, wire) in &page.entries {
        let decoded = StoreKey::decode(key).unwrap();
        let StoreKey::Mailbox { seq, .. } = decoded else {
            panic!("unexpected mailbox key")
        };
        assert_eq!(
            Record::decode_at(SESSION, decoded, wire),
            Ok(envelope(seq.get()))
        );
    }

    let mut consumed = store.orchestration_batch::<u64>(SESSION, &view).unwrap();
    for value in [255, 256] {
        consumed
            .consume_mailbox(PROC, GENERATION, seq(value), value, value + 1)
            .await
            .unwrap();
    }
    store
        .commit_orchestration(&lease, consumed, vec![])
        .await
        .unwrap();
    let view = store.open_view(VOLUME).await.unwrap();
    // Model retention of all message rows by the backend. The head remains live.
    store
        .substrate_mut()
        .commit(
            &lease,
            Some(view.cursor()),
            page.entries
                .into_iter()
                .map(|(key, _)| WriteOp::Delete { key })
                .collect(),
        )
        .await
        .unwrap();
    let view = store.open_view(VOLUME).await.unwrap();
    let mut batch = store.orchestration_batch(SESSION, &view).unwrap();
    assert_eq!(
        batch
            .append_mailbox(PROC, GENERATION, None, |seq| Ok(seq.get()))
            .await
            .unwrap(),
        MailboxAppend {
            seq: seq(257),
            appended: true
        }
    );
    store
        .commit_orchestration(&lease, batch, vec![])
        .await
        .unwrap();
    let view = store.open_view(VOLUME).await.unwrap();
    let wire = view
        .get(&StoreKey::MailboxHead(PROC).encode())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        Record::decode_at(SESSION, StoreKey::MailboxHead(PROC), &wire),
        Ok(head(257, &[257]))
    );
}

#[tokio::test]
async fn sequence_exhaustion_and_missing_or_rewound_heads_fail_before_building() {
    let (mut store, lease, _) = fixture().await;
    let view = store.open_view(VOLUME).await.unwrap();
    store
        .substrate_mut()
        .commit(
            &lease,
            Some(view.cursor()),
            vec![put(
                StoreKey::MailboxHead(PROC).encode(),
                encode_record(&head(u64::MAX, &[])).unwrap().into(),
            )],
        )
        .await
        .unwrap();
    let view = store.open_view(VOLUME).await.unwrap();
    let mut batch = store.orchestration_batch::<u64>(SESSION, &view).unwrap();
    assert_eq!(
        batch
            .append_mailbox(PROC, GENERATION, None, |_| panic!(
                "overflow called builder"
            ))
            .await,
        Err(invalid_operation("mailbox sequence exhausted"))
    );
    let output = store
        .commit_orchestration(&lease, batch, vec![])
        .await
        .unwrap();
    assert_eq!(&output, view.cursor());
    store
        .substrate_mut()
        .commit(
            &lease,
            Some(view.cursor()),
            vec![
                WriteOp::Delete {
                    key: StoreKey::MailboxHead(PROC).encode(),
                },
                put(
                    mailbox(PROC, 10).encode(),
                    encode_record(&envelope(10)).unwrap().into(),
                ),
            ],
        )
        .await
        .unwrap();
    let view = store.open_view(VOLUME).await.unwrap();
    let mut batch = store.orchestration_batch::<u64>(SESSION, &view).unwrap();
    assert!(matches!(
        batch
            .append_mailbox(PROC, GENERATION, None, |_| panic!(
                "missing head called builder"
            ))
            .await,
        Err(StoreError::Corrupt { .. })
    ));
    store
        .substrate_mut()
        .commit(
            &lease,
            Some(view.cursor()),
            vec![put(
                StoreKey::MailboxHead(PROC).encode(),
                encode_record(&head(9, &[])).unwrap().into(),
            )],
        )
        .await
        .unwrap();
    let view = store.open_view(VOLUME).await.unwrap();
    let mut batch = store.orchestration_batch::<u64>(SESSION, &view).unwrap();
    assert!(matches!(
        batch
            .append_mailbox(PROC, GENERATION, None, |_| panic!(
                "rewound head called builder"
            ))
            .await,
        Err(StoreError::Corrupt { .. })
    ));
}

#[tokio::test]
async fn publication_has_exact_head_lease_and_scope_without_partial_effects() {
    let (mut store, lease, clock) = fixture().await;
    store
        .open_volume(Volume::Session(OTHER_SESSION))
        .await
        .unwrap();
    store.open_volume(Volume::Catalog).await.unwrap();
    let other = store
        .acquire_lease(Volume::Session(OTHER_SESSION), 10)
        .await
        .unwrap();
    let catalog = store.acquire_lease(Volume::Catalog, 10).await.unwrap();
    let view = store.open_view(VOLUME).await.unwrap();
    assert!(matches!(
        store.orchestration_batch::<u64>(OTHER_SESSION, &view),
        Err(StoreError::Unauthorized)
    ));

    let mut current = store.orchestration_batch(SESSION, &view).unwrap();
    let mut stale = store.orchestration_batch(SESSION, &view).unwrap();
    let mut stale_other_proc = store.orchestration_batch(SESSION, &view).unwrap();
    stale_other_proc
        .append_mailbox(OTHER_PROC, GENERATION, None, |seq| Ok(seq.get()))
        .await
        .unwrap();
    assert_eq!(
        current
            .append_mailbox(PROC, GENERATION, None, |seq| Ok(seq.get()))
            .await
            .unwrap(),
        MailboxAppend {
            seq: seq(1),
            appended: true
        }
    );
    assert_eq!(
        stale
            .append_mailbox(PROC, GENERATION, None, |seq| Ok(seq.get()))
            .await
            .unwrap(),
        MailboxAppend {
            seq: seq(1),
            appended: true
        }
    );
    assert_eq!(
        store.commit_orchestration(&other, current, vec![]).await,
        Err(StoreError::Unauthorized)
    );

    let mut failed = store.orchestration_batch(SESSION, &view).unwrap();
    failed
        .append_mailbox(PROC, GENERATION, None, |seq| Ok(seq.get()))
        .await
        .unwrap();
    store.substrate_mut().fail_next_publication().unwrap();
    assert!(matches!(
        store.commit_orchestration(&lease, failed, vec![]).await,
        Err(StoreError::Transient { .. })
    ));
    let mut current = store.orchestration_batch(SESSION, &view).unwrap();
    assert_eq!(
        current
            .append_mailbox(PROC, GENERATION, None, |seq| Ok(seq.get()))
            .await
            .unwrap(),
        MailboxAppend {
            seq: seq(1),
            appended: true
        }
    );
    let ordinary = StoreKey::Proc(PROC).encode();
    store
        .commit_orchestration(
            &lease,
            current,
            vec![put(ordinary.clone(), Bytes::from_static(b"running"))],
        )
        .await
        .unwrap();
    assert!(matches!(
        store
            .commit_orchestration(
                &lease,
                stale,
                vec![put(ordinary.clone(), Bytes::from_static(b"stale"))]
            )
            .await,
        Err(StoreError::HeadConflict { .. } | StoreError::PreconditionFailed { .. })
    ));
    assert!(matches!(
        store
            .commit_orchestration(&lease, stale_other_proc, vec![])
            .await,
        Err(StoreError::HeadConflict { .. })
    ));
    let view = store.open_view(VOLUME).await.unwrap();
    assert_eq!(
        view.get(&ordinary).await.unwrap(),
        Some(Bytes::from_static(b"running"))
    );
    let wire = view.get(&mailbox(PROC, 1).encode()).await.unwrap().unwrap();
    assert_eq!(
        Record::decode_at(SESSION, mailbox(PROC, 1), &wire),
        Ok(envelope(1))
    );
    for (volume, guard) in [(VOLUME, &lease), (Volume::Session(OTHER_SESSION), &other)] {
        assert!(matches!(
            store
                .commit(
                    volume,
                    guard,
                    None,
                    vec![put(StoreKey::MailboxHead(PROC).encode(), Bytes::new())]
                )
                .await,
            Err(StoreError::InvalidOperation { .. })
        ));
    }

    assert_eq!(
        store
            .commit(
                Volume::Catalog,
                &catalog,
                None,
                vec![put(StoreKey::MailboxHead(PROC).encode(), Bytes::new()),]
            )
            .await,
        Err(StoreError::Unauthorized)
    );

    clock.store(21, Ordering::Relaxed);
    let mut expired = store.orchestration_batch(SESSION, &view).unwrap();
    expired
        .append_mailbox(PROC, GENERATION, None, |seq| Ok(seq.get()))
        .await
        .unwrap();
    assert!(matches!(
        store.commit_orchestration(&lease, expired, vec![]).await,
        Err(StoreError::EpochFenced(_))
    ));
    let replacement = store.acquire_lease(VOLUME, 10).await.unwrap();
    let view = store.open_view(VOLUME).await.unwrap();
    let mut batch = store.orchestration_batch(SESSION, &view).unwrap();
    assert_eq!(
        batch
            .append_mailbox(PROC, GENERATION, None, |seq| Ok(seq.get()))
            .await
            .unwrap(),
        MailboxAppend {
            seq: seq(2),
            appended: true
        }
    );
    store
        .commit_orchestration(&replacement, batch, vec![])
        .await
        .unwrap();
}

#[tokio::test]
async fn worktree_lease_requires_its_host_and_immutable_checkout_coordinate() {
    let (store, lease, _) = fixture().await;
    let reserved = worktree();
    let view = store.open_view(VOLUME).await.unwrap();
    let mut batch = store.orchestration_batch::<u64>(SESSION, &view).unwrap();
    let foreign = WorktreeLease {
        host: OTHER_HOST,
        ..reserved.clone()
    };
    batch.put_worktree(None, &foreign).unwrap();
    assert_eq!(
        store.commit_orchestration(&lease, batch, vec![]).await,
        Err(StoreError::Unauthorized)
    );
    let mut batch = store.orchestration_batch::<u64>(SESSION, &view).unwrap();
    let foreign = WorktreeLease {
        session: OTHER_SESSION,
        ..reserved.clone()
    };
    assert_eq!(
        batch.put_worktree(None, &foreign),
        Err(StoreError::Unauthorized)
    );
    batch.put_worktree(None, &reserved).unwrap();
    store
        .commit_orchestration(&lease, batch, vec![])
        .await
        .unwrap();
    let view = store.open_view(VOLUME).await.unwrap();
    let active = WorktreeLease {
        checkout_identity: Some(WorktreeIdentity {
            device: 2,
            inode: 12,
        }),
        state: WorktreeLeaseState::Active,
        ..reserved.clone()
    };
    let mut batch = store.orchestration_batch::<u64>(SESSION, &view).unwrap();
    for changed in [
        WorktreeLease {
            host: OTHER_HOST,
            ..active.clone()
        },
        WorktreeLease {
            instance_gen: seq(8),
            ..active.clone()
        },
        WorktreeLease {
            workspace_generation: seq(4),
            ..active.clone()
        },
        WorktreeLease {
            path: "/profile/worktrees/replacement".into(),
            ..active.clone()
        },
    ] {
        assert_eq!(
            batch.put_worktree(Some(&reserved), &changed),
            Err(invalid_operation("worktree lease scope cannot change"))
        );
    }
    batch.put_worktree(Some(&reserved), &active).unwrap();
    store
        .commit_orchestration(&lease, batch, vec![])
        .await
        .unwrap();

    let view = store.open_view(VOLUME).await.unwrap();
    let key = StoreKey::WorktreeLease(PROC).encode();
    let wire = view.get(&key).await.unwrap().unwrap();
    assert_eq!(
        WorktreeLease::decode_at(SESSION, PROC, &wire),
        Ok(active.clone())
    );
    let mut batch = store.orchestration_batch::<u64>(SESSION, &view).unwrap();
    let changed = WorktreeLease {
        checkout_identity: Some(WorktreeIdentity {
            device: 2,
            inode: 13,
        }),
        ..active.clone()
    };
    assert_eq!(
        batch.put_worktree(Some(&active), &changed),
        Err(invalid_operation("worktree lease scope cannot change"))
    );
    batch.remove_worktree(&reserved).unwrap();
    assert_eq!(
        store.commit_orchestration(&lease, batch, vec![]).await,
        Err(StoreError::PreconditionFailed {
            key: key.clone(),
            kind: PreconditionKind::HashMismatch
        })
    );
    let mut batch = store.orchestration_batch::<u64>(SESSION, &view).unwrap();
    batch.remove_worktree(&active).unwrap();
    store
        .commit_orchestration(&lease, batch, vec![])
        .await
        .unwrap();
    let view = store.open_view(VOLUME).await.unwrap();
    assert_eq!(view.get(&key).await.unwrap(), None);
}

#[tokio::test]
async fn consumption_requires_the_exact_pending_row_and_frees_only_its_slot() {
    let (store, lease, _) = fixture().await;
    let view = store.open_view(VOLUME).await.unwrap();
    let mut batch = store.orchestration_batch(SESSION, &view).unwrap();
    for index in 1..=MAX_MAILBOX_PENDING as u64 {
        let append = batch
            .append_mailbox(PROC, GENERATION, None, |seq| Ok(seq.get()))
            .await
            .unwrap();
        assert_eq!(append.seq, seq(index));
    }
    assert_eq!(
        batch
            .append_mailbox(PROC, GENERATION, None, |_| panic!(
                "full mailbox called builder"
            ))
            .await,
        Err(invalid_operation("mailbox pending limit reached"))
    );
    store
        .commit_orchestration(&lease, batch, vec![])
        .await
        .unwrap();

    let view = store.open_view(VOLUME).await.unwrap();
    let mut wrong = store.orchestration_batch::<u64>(SESSION, &view).unwrap();
    wrong
        .consume_mailbox(PROC, GENERATION, seq(2), 900, 0)
        .await
        .unwrap();
    assert!(matches!(
        store.commit_orchestration(&lease, wrong, vec![]).await,
        Err(StoreError::PreconditionFailed {
            kind: PreconditionKind::HashMismatch,
            ..
        })
    ));
    let mut batch = store.orchestration_batch::<u64>(SESSION, &view).unwrap();
    batch
        .consume_mailbox(PROC, GENERATION, seq(2), 2, 0)
        .await
        .unwrap();
    assert_eq!(
        batch.consume_mailbox(PROC, GENERATION, seq(2), 2, 0).await,
        Err(invalid_operation("mailbox envelope is not pending"))
    );
    let next = batch
        .append_mailbox(PROC, GENERATION, None, |seq| Ok(seq.get()))
        .await
        .unwrap();
    assert_eq!(next.seq.get(), MAX_MAILBOX_PENDING as u64 + 1);
    store
        .commit_orchestration(&lease, batch, vec![])
        .await
        .unwrap();
    let view = store.open_view(VOLUME).await.unwrap();
    let key = StoreKey::MailboxHead(PROC);
    let wire = view.get(&key.encode()).await.unwrap().unwrap();
    let MailboxRecord::Head {
        high_water,
        pending,
        ..
    } = Record::decode_at(SESSION, key, &wire).unwrap()
    else {
        panic!("unexpected mailbox record")
    };
    assert_eq!(high_water, next.seq);
    assert_eq!(pending.len(), MAX_MAILBOX_PENDING);
    assert!(pending.contains(&seq(1)));
    assert!(!pending.contains(&seq(2)));
    assert!(pending.contains(&next.seq));

    let mut batch = store.orchestration_batch::<u64>(SESSION, &view).unwrap();
    let newer = seq(GENERATION.get() + 1);
    assert_eq!(
        batch
            .append_mailbox(PROC, newer, None, |seq| Ok(seq.get()))
            .await
            .unwrap()
            .seq
            .get(),
        next.seq.get() + 1
    );
    assert_eq!(
        batch.consume_mailbox(PROC, GENERATION, seq(1), 1, 0).await,
        Err(invalid_operation("mailbox target generation is stale"))
    );
    store
        .commit_orchestration(&lease, batch, vec![])
        .await
        .unwrap();
    let view = store.open_view(VOLUME).await.unwrap();
    let wire = view.get(&key.encode()).await.unwrap().unwrap();
    let MailboxRecord::Head {
        instance_gen,
        pending,
        ..
    } = Record::decode_at(SESSION, key, &wire).unwrap()
    else {
        panic!("unexpected mailbox record")
    };
    assert_eq!(instance_gen, newer);
    assert_eq!(pending, [seq(next.seq.get() + 1)]);
}

#[tokio::test]
async fn mailbox_effect_survives_consumption_and_physical_retention() {
    let (mut store, lease, _) = fixture().await;
    let effect = [91; 32];
    let view = store.open_view(VOLUME).await.unwrap();
    let mut batch = store.orchestration_batch(SESSION, &view).unwrap();
    let first = batch
        .append_mailbox(PROC, GENERATION, Some(effect), |seq| Ok(seq.get()))
        .await
        .unwrap();
    let duplicate = batch
        .append_mailbox(PROC, GENERATION, Some(effect), |_| {
            panic!("duplicate effect")
        })
        .await
        .unwrap();
    assert_eq!(
        duplicate,
        MailboxAppend {
            seq: first.seq,
            appended: false
        }
    );
    store
        .commit_orchestration(&lease, batch, vec![])
        .await
        .unwrap();

    let view = store.open_view(VOLUME).await.unwrap();
    let mut batch = store.orchestration_batch::<u64>(SESSION, &view).unwrap();
    batch
        .consume_mailbox(PROC, GENERATION, first.seq, first.seq.get(), 0)
        .await
        .unwrap();
    store
        .commit_orchestration(&lease, batch, vec![])
        .await
        .unwrap();
    let view = store.open_view(VOLUME).await.unwrap();
    store
        .substrate_mut()
        .commit(
            &lease,
            Some(view.cursor()),
            vec![WriteOp::Delete {
                key: StoreKey::Mailbox {
                    proc: PROC,
                    seq: first.seq,
                }
                .encode(),
            }],
        )
        .await
        .unwrap();
    let view = store.open_view(VOLUME).await.unwrap();
    let mut batch = store.orchestration_batch::<u64>(SESSION, &view).unwrap();
    let duplicate = batch
        .append_mailbox(PROC, GENERATION, Some(effect), |_| {
            panic!("retained effect was replayed")
        })
        .await
        .unwrap();
    assert_eq!(
        duplicate,
        MailboxAppend {
            seq: first.seq,
            appended: false
        }
    );
    assert_eq!(
        batch
            .append_mailbox(PROC, seq(GENERATION.get() + 1), Some(effect), |_| panic!(
                "foreign effect was replayed"
            ))
            .await,
        Err(invalid_operation(
            "mailbox effect belongs to a different Proc generation"
        ))
    );
}
