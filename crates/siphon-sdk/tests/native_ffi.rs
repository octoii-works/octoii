//! Real native-library lifecycle, fencing, and storage fixtures.

#![cfg(all(unix, not(target_os = "ios")))]

use std::rc::Rc;

use bytes::Bytes;
use ed25519_dalek::SigningKey;
use octoii_e2ee::{
    DeviceId, DeviceRoster, KeyEnvelope, Permission, RosterDevice, ScopeId, ScopeKey, ScopeKeyMode,
    XWingSecretKey,
};
use sha2::{Digest, Sha256};
use siphon_sdk::{
    Error, FenceState, NativeSiphon, NativeVolumeStore, PreconditionKind, StoreError,
    VolumeReadAccess,
    native::SyncTransport,
    volume::{
        AdvanceOutcome, ArchivePolicy, BackupOptions, BlobAttach, ColdSegmentPolicy, HostId,
        InboxEntry, MergeRule, ReadView, RestoreOptions, ScanOrder, SyncConfig, SyncStatus,
        VolumeAdmin, VolumeId, VolumePrivacy, VolumeReader, VolumeSpec, VolumeWriter, WriteOp,
    },
};

// The FFI v1 engine-closed status.
const ENGINE_CLOSED: u32 = 2;

#[tokio::test]
#[ignore = "requires a built siphon-ffi shared library"]
async fn verified_library_drains_dropped_requests_and_terminates_the_watch() {
    let file = std::path::PathBuf::from(std::env::var_os("SIPHON_FFI_TEST_LIBRARY").unwrap());
    let digest = Sha256::digest(std::fs::read(&file).unwrap());
    let artifacts = tempfile::tempdir().unwrap();
    let lock = artifacts.path().join("siphon-sdk.lock");
    let library = artifacts.path().join(format!(
        "{}siphon{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    ));
    std::fs::copy(&file, &library).unwrap();
    std::fs::write(&lock, format!("siphon_abi_v1\nsha256 {digest:x}\n")).unwrap();
    let native = NativeSiphon::load_locked(&lock).unwrap();
    std::fs::write(library, b"substituted after verification").unwrap();
    assert!(matches!(
        NativeSiphon::load_locked(&lock),
        Err(Error::DigestMismatch)
    ));
    let directory = tempfile::tempdir().unwrap();
    let engine = native.open(directory.path()).unwrap();
    let reader = native.open_read_only(directory.path()).unwrap();
    drop(native);
    let scope = [46; 16];
    let mut read_watch = reader.watch(scope).unwrap();
    let read_view = reader.head_view(scope).unwrap();
    assert!(reader.head(scope).unwrap().await.unwrap().is_none());
    reader.close().unwrap().await.unwrap();
    assert!(read_watch.next().await.is_none());
    drop(read_watch);
    drop(reader);
    assert!(matches!(
        read_view.head(),
        Err(Error::Status(ENGINE_CLOSED))
    ));
    let mut watch = engine.watch(scope).unwrap();
    let view = engine.head_view(scope).unwrap();
    drop(engine.head(scope).unwrap());
    assert!(engine.head(scope).unwrap().await.unwrap().is_none());
    let quiesced = engine.close().unwrap();
    assert!(matches!(engine.close(), Err(Error::Status(ENGINE_CLOSED))));
    quiesced.await.unwrap();
    assert!(watch.next().await.is_none());
    assert!(matches!(
        engine.head(scope),
        Err(Error::Status(ENGINE_CLOSED))
    ));
    assert_eq!(engine.pending_request_count().unwrap(), 0);
    drop(watch);
    drop(engine);
    assert!(matches!(view.head(), Err(Error::Status(ENGINE_CLOSED))));
}

#[derive(Default)]
struct FixtureTransport(std::sync::Mutex<Vec<HostId>>);
impl SyncTransport for FixtureTransport {
    fn configure(&self, config: SyncConfig) -> Result<(), StoreError> {
        *self.0.lock().unwrap() = config.peers;
        Ok(())
    }
    fn status(&self) -> Result<SyncStatus, StoreError> {
        Ok(SyncStatus {
            connected: self.0.lock().unwrap().clone(),
        })
    }
}

#[tokio::test]
#[ignore = "requires a built siphon-ffi shared library"]
async fn native_commit_survives_future_drop_and_releases_pins_after_close() {
    let file = std::path::PathBuf::from(std::env::var_os("SIPHON_FFI_TEST_LIBRARY").unwrap());
    let digest = Sha256::digest(std::fs::read(&file).unwrap()).into();
    let native = NativeSiphon::load_verified(&file, digest).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let engine = Rc::new(native.open(dir.path()).unwrap());
    let authority = SigningKey::from_bytes(&[17; 32]);
    let signer_seed = [18; 32];
    let signer = SigningKey::from_bytes(&signer_seed);
    let device = DeviceId::from_ed25519_key(&signer.verifying_key());
    let peer_seed = [19; 32];
    let peer_device =
        DeviceId::from_ed25519_key(&SigningKey::from_bytes(&peer_seed).verifying_key());
    let peer_recipient_seed = [33; 32];
    let peer_recipient = XWingSecretKey::from_seed(&peer_recipient_seed)
        .unwrap()
        .public_key();
    let scope = ScopeId([91; 16]);
    let recipient_seed = [32; 32];
    let recipient = XWingSecretKey::from_seed(&recipient_seed)
        .unwrap()
        .public_key();
    let mut roster = DeviceRoster::new(scope, 0, 0, ScopeKeyMode::Enveloped);
    roster.devices.insert(
        device,
        RosterDevice {
            agreement_key: recipient.clone(),
            permissions: [
                Permission::Read,
                Permission::Write,
                Permission::AcquireLease,
                Permission::Admin,
            ]
            .into(),
        },
    );
    roster.sign(&authority).unwrap();
    roster.devices.insert(
        peer_device,
        RosterDevice {
            agreement_key: peer_recipient.clone(),
            permissions: [Permission::Read, Permission::Write].into(),
        },
    );
    roster.sign(&authority).unwrap();
    let envelope = KeyEnvelope::seal(
        scope,
        0,
        &ScopeKey([27; 32]),
        &recipient,
        &authority,
        &mut rand::rngs::OsRng,
    )
    .unwrap()
    .encode();
    let peer_envelope = KeyEnvelope::seal(
        scope,
        0,
        &ScopeKey([27; 32]),
        &peer_recipient,
        &authority,
        &mut rand::rngs::OsRng,
    )
    .unwrap()
    .encode();
    let trusted_roster = roster.id().unwrap().0;
    let rosters = [roster.encode().unwrap()];
    let envelopes = [envelope.to_vec()];
    let peer_envelopes = [peer_envelope.to_vec()];
    let access = || VolumeReadAccess {
        volume: VolumeId(scope.0),
        authority: authority.verifying_key().to_bytes(),
        trusted_roster,
        device: device.to_ed25519_bytes(),
        recipient_seed: &recipient_seed,
        rosters: &rosters,
        envelopes: &envelopes,
        strict: true,
    };
    let writer = engine
        .open_volume_writer(access(), &signer_seed, &[])
        .unwrap();
    let lease = writer.lease(None, 30_000).unwrap().await.unwrap();
    drop(engine.open_volume_view_async(access(), &[]).unwrap());
    drop(
        writer
            .stage_blob_async(b"pin whose future was dropped")
            .unwrap(),
    );
    let (initial, mut watch) = engine
        .watch_volume(access(), &[], None, &[Bytes::from_static(b"stored")])
        .unwrap();
    let key = Bytes::from_static(b"stored\0key");
    let attachment = writer.stage_blob(b"attachment from C ABI").unwrap();
    let retained = writer.stage_blob(b"held through engine close").unwrap();
    let staged_ref = attachment.blob_ref().clone();
    let initial_cursor = initial.cursor().unwrap();
    drop(
        writer
            .commit(
                &lease,
                &initial_cursor,
                vec![WriteOp::Put {
                    key: key.clone(),
                    value: Bytes::from_static(b"persisted"),
                    blobs: vec![BlobAttach::Staged(attachment)],
                }],
            )
            .unwrap(),
    );
    // A head request queued behind the dropped completion is a worker barrier.
    assert!(engine.head(scope.0).unwrap().await.unwrap().is_some());
    let change = tokio::time::timeout(std::time::Duration::from_secs(3), watch.next())
        .await
        .unwrap();
    assert!(
        matches!(change, Some(Ok(siphon_sdk::volume::WatchEvent::Changed { keys, .. })) if keys == vec![key.clone()])
    );
    assert!(initial.get(&key).unwrap().await.unwrap().is_none());
    let latest = engine.open_volume_view(access()).unwrap();
    assert_eq!(
        latest.get(&key).unwrap().await.unwrap().unwrap().as_slice(),
        b"persisted"
    );
    let refs = latest.row_blobs(&key).unwrap().await.unwrap();
    assert_eq!(refs, vec![staged_ref.clone()]);
    let page = latest
        .scan_prefix(b"sto", siphon_sdk::volume::ScanOrder::Asc, None, 1)
        .unwrap()
        .await
        .unwrap();
    assert_eq!(
        page.entries,
        [(key.clone(), Bytes::from_static(b"persisted"))]
    );
    assert!(page.cold_gap.is_none());
    assert_eq!(
        latest.get_blob(&refs[0]).unwrap().await.unwrap().as_slice(),
        b"attachment from C ABI"
    );
    let stale = writer
        .commit(&lease, &initial_cursor, Vec::new())
        .unwrap()
        .await
        .unwrap_err();
    assert!(matches!(
        stale,
        Error::Store(StoreError::HeadConflict {
            current_seq: Some(_),
            ..
        })
    ));
    let expected = latest.cursor().unwrap();
    let failure = writer
        .commit(
            &lease,
            &expected,
            vec![WriteOp::ExpectAbsent { key: key.clone() }],
        )
        .unwrap()
        .await
        .unwrap_err();
    assert!(
        matches!(failure, Error::Store(StoreError::PreconditionFailed { key: observed, kind: PreconditionKind::AlreadyExists }) if observed == key)
    );
    let mut stale_guard = lease.clone();
    stale_guard.expires_hlc.logical = 17;
    let fenced = writer
        .lease(Some(&stale_guard), 30_000)
        .unwrap()
        .await
        .unwrap_err();
    assert!(
        matches!(fenced, Error::Store(StoreError::EpochFenced(FenceState::Held { expires_hlc, .. })) if expires_hlc == lease.expires_hlc)
    );
    writer
        .commit(
            &lease,
            &expected,
            vec![WriteOp::Put {
                key: key.clone(),
                value: Bytes::from_static(b"updated"),
                blobs: vec![BlobAttach::Existing(staged_ref.clone())],
            }],
        )
        .unwrap()
        .await
        .unwrap();
    let payload = InboxEntry {
        id: [42; 16],
        sender: HostId(peer_device.to_ed25519_bytes()),
        hlc_ms: 1,
        base_cursor: Some(expected),
        expires_ms: None,
        payload: Bytes::from_static(b"detached through ABI"),
        blobs: vec![],
    };
    let peer = engine
        .open_volume_writer(
            VolumeReadAccess {
                device: peer_device.to_ed25519_bytes(),
                recipient_seed: &peer_recipient_seed,
                envelopes: &peer_envelopes,
                ..access()
            },
            &peer_seed,
            &[],
        )
        .unwrap();
    peer.enqueue_inbox(payload.clone(), Vec::new())
        .unwrap()
        .await
        .unwrap();
    drop(peer);
    let batches = writer.peek_inbox_heads(&lease, 1).unwrap().await.unwrap();
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].entries, [payload]);
    let pending = engine.open_volume_view(access()).unwrap();
    assert_eq!(
        pending.read_inbox_pending(1).unwrap().await.unwrap(),
        batches
    );
    let desktop_key = XWingSecretKey::from_seed(&[34; 32]).unwrap();
    let desktop_envelope = KeyEnvelope::seal(
        scope,
        0,
        &ScopeKey([27; 32]),
        &desktop_key.public_key(),
        &authority,
        &mut rand::rngs::OsRng,
    )
    .unwrap()
    .encode();
    let desktop_secret = desktop_key.as_seed().try_into().unwrap();
    let desktop = Rc::new(native.open_read_only(dir.path()).unwrap());
    let desktop_view = desktop
        .open_volume_view(VolumeReadAccess {
            device: VolumeReadAccess::DELEGATED_READER,
            recipient_seed: &desktop_secret,
            envelopes: &[desktop_envelope.to_vec()],
            ..access()
        })
        .unwrap();
    assert_eq!(
        desktop_view.read_inbox_pending(1).unwrap().await.unwrap(),
        batches
    );
    drop(desktop_view);
    drop(desktop);
    let ack = &batches[0];
    let ack_cursor = writer
        .commit(
            &lease,
            &pending.cursor().unwrap(),
            vec![WriteOp::AckInboxHead {
                writer: ack.writer,
                head_hash: ack.head_hash,
                batch_digest: ack.batch_digest,
            }],
        )
        .unwrap()
        .await
        .unwrap();
    drop(pending);
    let head = engine.open_volume_view(access()).unwrap();
    assert!(
        head.read_inbox_pending(1)
            .unwrap()
            .await
            .unwrap()
            .is_empty()
    );
    drop(head);

    engine
        .bind_sync_transport(FixtureTransport::default())
        .unwrap();
    let mut store = NativeVolumeStore::new(engine.clone()).unwrap();
    let spec = VolumeSpec {
        id: VolumeId(scope.0),
        privacy: VolumePrivacy::Strict,
        merge_rule: MergeRule::Fenced,
        archive_policies: vec![ArchivePolicy {
            prefix: Bytes::from_static(b"log/"),
            stream_prefix_len: 2,
            hot_tail_keys: 1,
            segment_keys: 2,
            segment_max_bytes: 1024,
        }],
    };
    store
        .enroll(spec.clone(), access(), Some(&signer_seed))
        .unwrap();
    assert!(matches!(
        store.session_volume(spec.id),
        Err(StoreError::Unauthorized)
    ));
    store.configure_admin(spec.id, Some(&[7; 32])).unwrap();
    store.open_volume(spec.clone()).await.unwrap();
    store
        .configure_sync(SyncConfig {
            peers: vec![HostId(device.to_ed25519_bytes())],
        })
        .await
        .unwrap();
    assert_eq!(
        store.sync_status().await.unwrap().connected,
        [HostId(device.to_ed25519_bytes())]
    );
    assert_eq!(store.metrics_snapshot().await.unwrap().rows, 1);
    let backup = dir.path().join("recovery.siphon");
    let exported = store
        .export_backup(
            backup.clone(),
            BackupOptions {
                cold_segments: ColdSegmentPolicy::RequireComplete,
            },
        )
        .await
        .unwrap();
    assert_eq!(exported.heads, std::slice::from_ref(&ack_cursor));
    let imported = store
        .restore_backup(
            backup,
            RestoreOptions {
                trusted_heads: vec![ack_cursor.clone()],
            },
        )
        .await
        .unwrap();
    assert_eq!(imported, exported);
    let isolated = Rc::new(engine.open_restored().unwrap());
    assert!(
        isolated
            .open_volume_writer(access(), &signer_seed, &[])
            .is_err()
    );
    let recovered_view = isolated.open_volume_view(access()).unwrap();
    assert_eq!(recovered_view.cursor().unwrap(), ack_cursor);
    store.run_gc(Some(spec.id)).await.unwrap();
    let fresh = store.open_view(spec.id).await.unwrap();
    assert_eq!(fresh.cursor(), &ack_cursor);
    assert_eq!(
        fresh.get(b"stored\0key").await.unwrap().unwrap(),
        b"updated".as_slice()
    );
    drop(fresh);
    let log_key = |seq: u64| Bytes::from([b"log//a/".as_slice(), &seq.to_be_bytes()].concat());
    let cold = log_key(1);
    let before_seal = store
        .commit(
            &lease,
            Some(&ack_cursor),
            vec![
                WriteOp::Put {
                    key: cold.clone(),
                    value: Bytes::from_static(b"cold record"),
                    blobs: vec![BlobAttach::Existing(staged_ref.clone())],
                },
                WriteOp::Put {
                    key: log_key(2),
                    value: Bytes::from_static(b"hot record"),
                    blobs: Vec::new(),
                },
                WriteOp::Put {
                    key: log_key(3),
                    value: Bytes::from_static(b"eligible record"),
                    blobs: Vec::new(),
                },
                WriteOp::Put {
                    key: log_key(4),
                    value: Bytes::from_static(b"tail"),
                    blobs: Vec::new(),
                },
                WriteOp::Delete { key: key.clone() },
            ],
        )
        .await
        .unwrap();
    let (_, mut archive_watch) = store
        .watch_prefixes(
            spec.id,
            Some(before_seal.clone()),
            vec![Bytes::from_static(b"log/")],
        )
        .await
        .unwrap();
    store
        .archive_stream(&lease, b"log/", b"/a")
        .await
        .unwrap()
        .unwrap();
    use futures_util::StreamExt as _;
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), archive_watch.next())
            .await
            .is_err()
    );
    let sealed = store
        .archive_stream(&lease, b"log/", b"/a")
        .await
        .unwrap()
        .unwrap();
    assert!(
        store
            .archive_stream(&lease, b"log/", b"/a")
            .await
            .unwrap()
            .is_none()
    );
    assert!(matches!(
        store.advance(spec.id, &before_seal).await.unwrap(),
        AdvanceOutcome::ResyncRequired { .. }
    ));
    let view = store.open_view(spec.id).await.unwrap();
    assert_eq!(view.cursor(), &sealed);
    assert!(view.get(&key).await.unwrap().is_none());
    let page = view
        .scan_prefix(b"log/", ScanOrder::Asc, None, 2)
        .await
        .unwrap();
    assert_eq!(
        page.entries[0],
        (cold.clone(), Bytes::from_static(b"cold record"))
    );
    assert_eq!(
        view.row_blobs(&cold).await.unwrap(),
        std::slice::from_ref(&staged_ref)
    );
    assert_eq!(
        view.get_blob(&staged_ref).await.unwrap(),
        b"attachment from C ABI".as_slice()
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), archive_watch.next())
            .await
            .is_err()
    );
    store.tombstone_volume(spec.id).await.unwrap();
    let event = tokio::time::timeout(std::time::Duration::from_secs(3), archive_watch.next())
        .await
        .unwrap();
    assert!(
        matches!(event, Some(Ok(siphon_sdk::volume::WatchEvent::Tombstoned { volume })) if volume == spec.id)
    );
    assert!(matches!(
        view.get(&cold).await,
        Err(StoreError::VolumeTombstoned)
    ));
    drop(view);
    drop(archive_watch);
    drop(store);
    watch.close();
    drop(watch);
    engine.close().unwrap().await.unwrap();
    drop(engine);
    assert_eq!(
        recovered_view
            .get(b"stored\0key")
            .unwrap()
            .await
            .unwrap()
            .unwrap()
            .as_slice(),
        b"updated"
    );
    drop(recovered_view);
    isolated.close().unwrap().await.unwrap();
    assert!(matches!(latest.cursor(), Err(Error::Status(ENGINE_CLOSED))));
    drop(writer);
    drop(initial);
    drop(latest);
    drop(retained);
    // Every allocation, including the staging pin, has released the pack.
    assert!(native.open(dir.path()).is_ok());
}
