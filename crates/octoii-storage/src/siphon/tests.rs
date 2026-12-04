use std::cell::Cell;
use std::sync::Arc;

use ed25519_dalek::SigningKey;
use futures_util::StreamExt;
use rand::rngs::OsRng;
use siphon_db::{InlineWorkPool, NodeCache, ScopeConfig};
use siphon_store::{
    CipherSuite, Codec, EncryptedChunkAccess, PackStore, PackStoreConfig, Padding, Permission,
    StaticMembership,
};
use x25519_dalek::PublicKey;

use super::*;
use crate::{OctoiiStore, SessionKey};

type Keys = Arc<StaticMembership>;
type Pack = Arc<PackStore>;
type Daemon = SiphonVolumeStore<Pack, Pack, Keys, Keys>;

fn reader<K: ScopeKeyResolver>(
    pack: &Pack,
    config: ScopeConfig,
    members: &Keys,
    keys: K,
) -> ScopeReader<Pack, Pack, Keys, K> {
    ScopeReader::new(
        EncryptedChunkAccess::new(
            pack.clone(),
            keys,
            CipherSuite::XChaCha20Poly1305,
            Codec::None,
            Padding::Padme,
        ),
        pack.clone(),
        members.clone(),
        config,
        Arc::new(NodeCache::default()),
    )
}

fn scope(
    pack: &Pack,
    config: ScopeConfig,
    members: &Keys,
    signer: &SigningKey,
) -> Scope<Pack, Pack, Keys, Keys> {
    Scope::new(
        reader(pack, config, members, members.clone()),
        signer.clone(),
        InlineWorkPool,
    )
}

fn clock(tick: &Rc<Cell<u64>>) -> impl Fn() -> HlcTimestamp + 'static {
    let tick = tick.clone();
    move || HlcTimestamp {
        physical_ms: tick.get(),
        logical: 0,
        node_id: 11,
    }
}

fn pack(directory: &tempfile::TempDir) -> Pack {
    Arc::new(
        PackStore::open_with_config(
            directory.path(),
            PackStoreConfig {
                segment_target_bytes: 1,
                gc_live_ratio: 1.0,
                ..PackStoreConfig::DEFAULT
            },
        )
        .unwrap(),
    )
}

fn members(scopes: &[ScopeId], signers: &[&SigningKey]) -> Keys {
    let mut members = StaticMembership::new();
    for &scope in scopes {
        members.insert_scope_key(scope, 0, ScopeKey([21; 32]));
        members.insert_scope_key(scope, 1, ScopeKey([22; 32]));
        for signer in signers {
            members.set_permissions(
                scope,
                DeviceId(signer.verifying_key().to_bytes()),
                [
                    Permission::Read,
                    Permission::Write,
                    Permission::AcquireLease,
                    Permission::Admin,
                ],
            );
        }
    }
    Arc::new(members)
}

#[tokio::test]
async fn pack_rotation_gc_and_second_device_keep_the_cold_attachment() {
    let first_directory = tempfile::tempdir().unwrap();
    let second_directory = tempfile::tempdir().unwrap();
    let first_pack = pack(&first_directory);
    let second_pack = pack(&second_directory);
    let first_key = SigningKey::from_bytes(&[6; 32]);
    let second_key = SigningKey::from_bytes(&[7; 32]);
    let authority = HostId(first_key.verifying_key().to_bytes());
    let session = Volume::Session([8; 16]);
    let scope_id = ScopeId(session.id(authority).0);
    let config = ScopeConfig::new(scope_id);
    let members = members(&[scope_id], &[&first_key, &second_key]);
    let tick = Rc::new(Cell::new(100));
    let mut store = Daemon::daemon_writer(authority, clock(&tick));
    store.attach_local_pack(first_pack.clone());
    let id = store
        .enroll(
            session,
            scope(&first_pack, config, &members, &first_key),
            Vec::new(),
        )
        .unwrap();
    store.open_volume(session.spec(authority)).await.unwrap();
    let lease = store.acquire_lease(id, 200).await.unwrap();
    let first_reader = reader(&first_pack, config, &members, members.clone());
    let body = Bytes::from(vec![17; 90_000]);
    let staged = store.stage_blob(id, body.clone()).await.unwrap();
    let blob = staged.blob_ref().clone();
    let mut proc = [0x2f; 16];
    proc[3] = 0xff;
    let stream = SessionKey::log_prefix(proc);
    let ops = [
        WriteOp::Put {
            key: SessionKey::Log { proc, seq: 1 }.encode(),
            value: postcard::to_allocvec(&(
                Bytes::from_static(b"cold event with binary stream ID"),
                &blob,
            ))
            .unwrap()
            .into(),
            blobs: vec![BlobAttach::Staged(staged)],
        },
        WriteOp::Put {
            key: Bytes::from_static(b"artifacts/hot"),
            value: Bytes::from_static(b"hot attachment reference"),
            blobs: vec![BlobAttach::Existing(blob.clone())],
        },
    ]
    .into_iter()
    .chain((2..=1540).map(|seq| WriteOp::Put {
        key: SessionKey::Log { proc, seq }.encode(),
        value: seq.to_be_bytes().to_vec().into(),
        blobs: Vec::new(),
    }))
    .collect();
    tick.set(101);
    let before_archive = store.commit(&lease, None, ops).await.unwrap();
    tick.set(102);
    store
        .archive_stream(&lease, b"log/", &proc)
        .await
        .unwrap()
        .unwrap();
    tick.set(103);
    store
        .archive_stream(&lease, b"log/", &proc)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        store.advance(id, &before_archive).await.unwrap(),
        AdvanceOutcome::ResyncRequired { .. }
    ));
    tick.set(104);
    store
        .commit(
            &lease,
            None,
            vec![WriteOp::Delete {
                key: Bytes::from_static(b"artifacts/hot"),
            }],
        )
        .await
        .unwrap();
    let hot_view = first_reader.snapshot().await.unwrap();
    let key = SessionKey::Log { proc, seq: 1 }.encode();
    assert!(first_reader.get(&hot_view, &key).await.unwrap().is_none());
    assert!(
        first_reader
            .row_blobs(&hot_view, b"artifacts/hot")
            .await
            .unwrap()
            .is_empty()
    );

    let mut rotated_config = config;
    rotated_config.key_epoch = 1;
    let rotated_scope = scope(&first_pack, rotated_config, &members, &first_key);
    for physical_ms in 105..=108 {
        rotated_scope
            .commit(
                rotated_scope.begin().await.unwrap(),
                DbTimestamp {
                    physical_ms,
                    logical: 0,
                    node_id: 11,
                },
                Durability::FullSync,
            )
            .await
            .unwrap();
    }
    let gc = store.run_gc(Some(id)).await.unwrap();
    assert!(gc.bytes_removed > 0);
    let current = rotated_scope.reader().snapshot().await.unwrap();
    let head = current.head().unwrap();
    assert_eq!(head.key_epoch, 1);
    rotated_scope
        .reader()
        .verify_scope_invariants(head)
        .await
        .unwrap();
    let ids: Vec<_> = rotated_scope
        .reader()
        .reachable_ids(&current, 0)
        .await
        .unwrap()
        .into_iter()
        .collect();
    let values = first_pack.get_batch(&ids).await.unwrap();
    let chunks: Vec<_> = ids
        .into_iter()
        .zip(values.into_iter().map(Option::unwrap))
        .collect();
    second_pack
        .put_batch(&chunks, Durability::FullSync)
        .await
        .unwrap();
    let replica = scope(&second_pack, rotated_config, &members, &second_key);
    replica
        .adopt_head(head.clone(), Durability::FullSync)
        .await
        .unwrap();

    let host = OctoiiStore::daemon_writer((), authority);
    assert!(matches!(
        host.read_only_envelope([Volume::Secrets]),
        Err(StoreError::Unauthorized)
    ));
    let allowed = host.read_only_envelope([session]).unwrap();
    let recipient = StaticSecret::from([91; 32]);
    let encrypted_keys: Vec<_> = [(0, ScopeKey([21; 32])), (1, ScopeKey([22; 32]))]
        .iter()
        .map(|(epoch, key)| {
            KeyEnvelope::seal(
                scope_id,
                *epoch,
                key,
                &PublicKey::from(&recipient),
                &first_key,
                &mut OsRng,
            )
            .unwrap()
        })
        .collect();
    assert!(matches!(
        SiphonReadKeys::open_envelopes(&allowed, Volume::Secrets, &recipient, &encrypted_keys),
        Err(StoreError::Unauthorized)
    ));
    let keys =
        SiphonReadKeys::open_envelopes(&allowed, session, &recipient, &encrypted_keys).unwrap();
    let mut desktop = SiphonVolumeStore::desktop(allowed);
    desktop
        .enroll(
            session,
            reader(&second_pack, rotated_config, &members, keys),
            Vec::new(),
        )
        .unwrap();
    let view = desktop.open_view(id).await.unwrap();
    assert!(matches!(
        desktop.open_view(Volume::Secrets.id(authority)).await,
        Err(StoreError::Unauthorized)
    ));
    assert!(matches!(
        desktop
            .advance(Volume::Catalog.id(authority), view.cursor())
            .await,
        Err(StoreError::IntegrityViolation(
            IntegrityKind::CursorVolumeMismatch
        ))
    ));
    let cold = view
        .scan_prefix(&stream, ScanOrder::Asc, None, 2)
        .await
        .unwrap();
    let (message, attachment): (Bytes, BlobRef) = postcard::from_bytes(&cold.entries[0].1).unwrap();
    assert_eq!(message, b"cold event with binary stream ID".as_slice());
    assert_eq!(view.get_blob(&attachment).await.unwrap(), body);
    let family = view
        .scan_prefix(b"log/", ScanOrder::Asc, None, 1)
        .await
        .unwrap();
    assert_eq!(family.entries[0], cold.entries[0]);
}

#[tokio::test]
async fn detached_watch_and_tombstone_cover_an_independent_reader_view() {
    let directory = tempfile::tempdir().unwrap();
    let pack = pack(&directory);
    let primary = SigningKey::from_bytes(&[61; 32]);
    let embedded = SigningKey::from_bytes(&[62; 32]);
    let authority = HostId(primary.verifying_key().to_bytes());
    let embedded_host = HostId(embedded.verifying_key().to_bytes());
    let embedded_device = DeviceId(embedded_host.0);
    let session = [6; 16];
    let volume = Volume::Session(session);
    let id = volume.id(authority);
    let config = ScopeConfig::new(ScopeId(id.0));
    let members = members(&[config.id], &[&primary, &embedded]);
    let tick = Rc::new(Cell::new(50));
    let mut store = Daemon::daemon_writer(authority, clock(&tick));
    store
        .enroll(
            volume,
            scope(&pack, config, &members, &primary),
            vec![embedded_device],
        )
        .unwrap();
    let lease = store.acquire_lease(id, 200).await.unwrap();
    let host = OctoiiStore::daemon_writer((), authority);
    let mut mobile =
        SiphonVolumeStore::embedded(host.read_only_envelope([volume]).unwrap(), clock(&tick));
    mobile
        .enroll_session(
            session,
            scope(&pack, config, &members, &embedded),
            vec![embedded_device],
        )
        .unwrap();

    let (view, mut watch) = store
        .watch_prefixes(id, None, vec![Bytes::from_static(b"decision/")])
        .await
        .unwrap();
    tick.set(51);
    let entry = InboxEntry {
        id: [52; 16],
        sender: embedded_host,
        hlc_ms: 51,
        base_cursor: Some(view.cursor().clone()),
        expires_ms: Some(100),
        payload: Bytes::from_static(b"original signed intention"),
        blobs: Vec::new(),
    };
    mobile.enqueue(id, entry.clone(), Vec::new()).await.unwrap();
    assert_eq!(
        watch.next().await.unwrap().unwrap(),
        WatchEvent::InboxChanged {
            volume: id,
            writer: embedded_host
        }
    );
    let source = mobile.open_view(id).await.unwrap();
    assert_eq!(
        source.read_inbox_pending(1).await.unwrap()[0].entries,
        std::slice::from_ref(&entry)
    );
    let batch = store.peek_heads(&lease, 1).await.unwrap().pop().unwrap();
    assert_eq!(batch.entries, [entry]);
    let decision = Bytes::from_static(b"decision/52");
    tick.set(52);
    let cursor = store
        .commit(
            &lease,
            Some(view.cursor()),
            vec![
                WriteOp::ExpectAbsent {
                    key: decision.clone(),
                },
                WriteOp::Put {
                    key: decision.clone(),
                    value: Bytes::from_static(b"Acked"),
                    blobs: Vec::new(),
                },
                WriteOp::AckInboxHead {
                    writer: batch.writer,
                    head_hash: batch.head_hash,
                    batch_digest: batch.batch_digest,
                },
            ],
        )
        .await
        .unwrap();
    assert_eq!(
        watch.next().await.unwrap().unwrap(),
        WatchEvent::Changed {
            cursor,
            keys: vec![decision.clone()]
        }
    );
    assert_eq!(
        watch.next().await.unwrap().unwrap(),
        WatchEvent::InboxChanged {
            volume: id,
            writer: embedded_host
        },
    );
    assert!(
        mobile
            .open_view(id)
            .await
            .unwrap()
            .read_inbox_pending(1)
            .await
            .unwrap()
            .is_empty()
    );

    store.configure_backup(&ScopeKey([92; 32]));
    let backup = directory.path().join("isolated.sbk");
    let manifest = store
        .export_backup(
            backup.clone(),
            BackupOptions {
                cold_segments: ColdSegmentPolicy::RequireComplete,
            },
        )
        .await
        .unwrap();
    assert_eq!(manifest.heads.len(), 1);
    let result = store
        .restore_backup(
            backup,
            RestoreOptions {
                trusted_heads: manifest.heads.clone(),
            },
        )
        .await
        .unwrap();
    assert_eq!(result, manifest);
    let isolated = store.isolated_backup().unwrap();
    assert_eq!(isolated.volumes().len(), 1);
    tick.set(53);
    store.tombstone_volume(id).await.unwrap();
    assert_eq!(
        watch.next().await.unwrap().unwrap(),
        WatchEvent::Tombstoned { volume: id }
    );
    assert!(watch.next().await.is_none());
    assert!(matches!(
        view.get(&decision).await,
        Err(StoreError::VolumeTombstoned)
    ));
}
