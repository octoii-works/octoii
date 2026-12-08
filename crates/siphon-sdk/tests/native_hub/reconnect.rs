use std::{
    fs, io,
    path::Path,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use ed25519_dalek::SigningKey;
use octoii_e2ee::{
    ApprovalContext, DeviceId, DeviceRoster, E2eeError, KeyEnvelope, Permission, RosterDevice,
    ScopeId, ScopeKey, ScopeKeyMode, SignedApproval, XWingSecretKey,
};
use sha2::{Digest, Sha256};
use siphon_sdk::{
    AuthenticatedHubTransport, Error, FenceState, NativeSiphon, StoreError, VolumeReadAccess,
    native::LocalFuture,
    volume::{HostId, InboxEntry, VolumeId, WriteOp},
};

use super::{Loopback, serve};

struct MobileTransport {
    loopback: Loopback,
    online: Arc<AtomicBool>,
}

impl AuthenticatedHubTransport for MobileTransport {
    fn exchange(&mut self, request: &[u8]) -> io::Result<Vec<u8>> {
        if !self.online.load(Ordering::SeqCst) {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "mobile offline",
            ));
        }
        self.loopback.exchange(request)
    }
}

#[derive(Clone, Copy, Debug)]
enum ReconnectOrder {
    MobileFirst,
    OwnerFirst,
}

#[tokio::test]
#[ignore = "requires the locally built Siphon library and Blind Hub service"]
async fn offline_inbox_rebases_past_hub_gc_in_both_reconnect_orders() {
    let library = std::env::var_os("SIPHON_FFI_TEST_LIBRARY").unwrap();
    let library = Path::new(&library);
    let digest = Sha256::digest(fs::read(library).unwrap()).into();
    let native = NativeSiphon::load_verified(library, digest).unwrap();

    for order in [ReconnectOrder::MobileFirst, ReconnectOrder::OwnerFirst] {
        tokio::time::timeout(Duration::from_secs(20), reconnect(&native, order))
            .await
            .unwrap_or_else(|_| panic!("{order:?} reconnect timed out"));
    }
}

async fn reconnect(native: &NativeSiphon, order: ReconnectOrder) {
    let scope = ScopeId([61; 16]);
    let authority = SigningKey::from_bytes(&[1; 32]);
    let authority_id = authority.verifying_key().to_bytes();
    let owner_seed = [2; 32];
    let mobile_seed = [3; 32];
    let owner_id = DeviceId::from_ed25519_key(&SigningKey::from_bytes(&owner_seed).verifying_key());
    let mobile_key = SigningKey::from_bytes(&mobile_seed);
    let mobile_id = DeviceId::from_ed25519_key(&mobile_key.verifying_key());
    let owner_secret = [4; 32];
    let mobile_secret = [5; 32];
    let owner_public = XWingSecretKey::from_seed(&owner_secret)
        .unwrap()
        .public_key();
    let mobile_public = XWingSecretKey::from_seed(&mobile_secret)
        .unwrap()
        .public_key();
    let mut roster = DeviceRoster::new(scope, 0, 0, ScopeKeyMode::Enveloped);
    roster.devices.insert(
        owner_id,
        RosterDevice {
            agreement_key: owner_public.clone(),
            permissions: [
                Permission::Read,
                Permission::Write,
                Permission::AcquireLease,
                Permission::Admin,
            ]
            .into(),
        },
    );
    roster.devices.insert(
        mobile_id,
        RosterDevice {
            agreement_key: mobile_public.clone(),
            permissions: [Permission::Read, Permission::Write].into(),
        },
    );
    roster.sign(&authority).unwrap();
    let roster_id = roster.id().unwrap();
    let rosters = [roster.encode().unwrap()];
    let seal = |public| {
        [KeyEnvelope::seal(
            scope,
            0,
            &ScopeKey([7; 32]),
            public,
            &authority,
            &mut rand::rngs::OsRng,
        )
        .unwrap()
        .encode()
        .to_vec()]
    };
    let owner_envelopes = seal(&owner_public);
    let mobile_envelopes = seal(&mobile_public);
    let owner_access = || VolumeReadAccess {
        volume: VolumeId(scope.0),
        authority: authority_id,
        trusted_roster: roster_id.0,
        device: owner_id.to_ed25519_bytes(),
        recipient_seed: &owner_secret,
        rosters: &rosters,
        envelopes: &owner_envelopes,
        strict: false,
    };
    let mobile_access = || VolumeReadAccess {
        device: mobile_id.to_ed25519_bytes(),
        recipient_seed: &mobile_secret,
        envelopes: &mobile_envelopes,
        ..owner_access()
    };

    let hub_root = tempfile::tempdir().unwrap();
    let roster_file = hub_root.path().join("roster");
    fs::write(&roster_file, &rosters[0]).unwrap();
    let (_hub, endpoint) = serve(hub_root.path(), &authority, &roster_file);
    let owner_root = tempfile::tempdir().unwrap();
    let mobile_root = tempfile::tempdir().unwrap();
    let owner = Rc::new(native.open(owner_root.path()).unwrap());
    let mobile = Rc::new(native.open(mobile_root.path()).unwrap());
    let owner_writer = owner
        .open_hub_volume_writer(
            owner_access(),
            &owner_seed,
            &[],
            Loopback::connect(endpoint),
        )
        .unwrap();
    let online = Arc::new(AtomicBool::new(true));
    let mobile_writer = mobile
        .open_hub_volume_writer(
            mobile_access(),
            &mobile_seed,
            &[],
            MobileTransport {
                loopback: Loopback::connect(endpoint),
                online: online.clone(),
            },
        )
        .unwrap();
    let old_lease = owner_writer.lease(None, 1_500).unwrap().await.unwrap();
    mobile_writer.refresh_hub().unwrap().await.unwrap();
    let cached = mobile.open_volume_view(mobile_access()).unwrap();
    let baseline = cached.cursor().unwrap();
    assert_eq!(baseline.epoch(), old_lease.epoch);
    assert_ne!(baseline.head_hash(), [0; 32]);
    let queued_at = owner_writer.lease_time(&old_lease).unwrap().await.unwrap();
    online.store(false, Ordering::SeqCst);
    assert!(mobile_writer.refresh_hub().unwrap().await.is_err());

    let approval_context = |effect_id| ApprovalContext {
        scope_id: scope,
        epoch: u64::from(baseline.key_epoch()),
        effect_id,
        action_digest: Sha256::digest(effect_id).into(),
        signer: mobile_id,
    };
    let expiry = old_lease.expires_hlc.physical_ms;
    let entries = [(1, expiry), (2, expiry + 60_000)].map(|(id, expires_at)| {
        let id = [id; 16];
        let expected = approval_context(id);
        let mut approval = SignedApproval {
            version: SignedApproval::VERSION,
            scope_id: scope,
            epoch: expected.epoch,
            effect_id: id,
            action_digest: expected.action_digest,
            expires_at,
            writer: mobile_id,
            signature: [0; 64],
        };
        approval.sign(&mobile_key).unwrap();
        approval.verify(&expected, queued_at.physical_ms).unwrap();
        InboxEntry {
            id,
            sender: HostId(mobile_id.to_ed25519_bytes()),
            hlc_ms: queued_at.physical_ms,
            base_cursor: Some(baseline.clone()),
            expires_ms: None,
            payload: approval.encode().unwrap().into(),
            blobs: Vec::new(),
        }
    });
    for entry in &entries {
        mobile_writer
            .enqueue_inbox(entry.clone(), Vec::new())
            .unwrap()
            .await
            .unwrap();
    }
    let offline = cached.read_inbox_pending(2).unwrap().await.unwrap();
    assert_eq!(offline.len(), 1);
    assert_eq!(offline[0].entries, entries);
    drop(cached);

    loop {
        match owner_writer.lease_time(&old_lease).unwrap().await {
            Ok(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            Err(Error::Store(StoreError::EpochFenced(FenceState::NoLease {
                observed_epoch: Some(epoch),
            }))) if epoch == old_lease.epoch => break,
            Err(error) => panic!("checking the old lease expiry: {error}"),
        }
    }
    owner_writer.prepare_hub_gc().unwrap().await.unwrap();
    let checkpoint = hub_root
        .path()
        .join("rosters")
        .join(format!("{}.gc", hex::encode(scope.0)));
    let cutoff = loop {
        match fs::read(&checkpoint) {
            Ok(bytes) => {
                let bytes: [u8; 28] = bytes.try_into().unwrap();
                assert_eq!(&bytes[..4], b"OGC\x01");
                assert_eq!(&bytes[4..20], &scope.0);
                break u64::from_le_bytes(bytes[20..].try_into().unwrap());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(error) => panic!("reading the Hub GC checkpoint: {error}"),
        }
    };
    assert!(cutoff > expiry);
    let acquire = || owner_writer.lease(None, 20_000);
    let early = acquire().unwrap().await;
    assert!(
        matches!(early, Err(Error::Store(StoreError::GcPublicationFenced { cutoff_ms })) if cutoff_ms == cutoff),
        "{order:?}: expected the Hub to fence lease publication at {cutoff}, got {early:?}"
    );

    let publish_mobile = async || {
        online.store(true, Ordering::SeqCst);
        mobile_writer.refresh_hub().unwrap().await.unwrap();
        after_cutoff(cutoff, || mobile_writer.rebase_inbox(cutoff)).await;
    };
    let lease = match order {
        ReconnectOrder::MobileFirst => {
            publish_mobile().await;
            after_cutoff(cutoff, acquire).await
        }
        ReconnectOrder::OwnerFirst => {
            let lease = after_cutoff(cutoff, acquire).await;
            let pending = owner_writer
                .peek_inbox_heads(&lease, 2)
                .unwrap()
                .await
                .unwrap();
            assert!(pending.is_empty());
            publish_mobile().await;
            lease
        }
    };
    assert!(lease.epoch > old_lease.epoch);
    let pending = owner_writer
        .peek_inbox_heads(&lease, 2)
        .unwrap()
        .await
        .unwrap();
    assert_eq!(pending.len(), 1);
    let batch = &pending[0];
    assert_eq!(batch.writer, HostId(mobile_id.to_ed25519_bytes()));
    assert_ne!(batch.head_hash, offline[0].head_hash);
    assert_eq!(batch.entries, entries);
    let mobile_view = mobile.open_volume_view(mobile_access()).unwrap();
    assert_eq!(
        mobile_view.read_inbox_pending(2).unwrap().await.unwrap(),
        pending
    );
    drop(mobile_view);

    let now = owner_writer
        .lease_time(&lease)
        .unwrap()
        .await
        .unwrap()
        .physical_ms;
    let stale = SignedApproval::decode(&batch.entries[0].payload).unwrap();
    stale.verify_signature().unwrap();
    assert!(matches!(
        stale.verify(&approval_context(entries[0].id), now),
        Err(E2eeError::ApprovalExpired)
    ));
    let valid = SignedApproval::decode(&batch.entries[1].payload).unwrap();
    valid.verify(&approval_context(entries[1].id), now).unwrap();

    let cursor = owner
        .open_volume_view(owner_access())
        .unwrap()
        .cursor()
        .unwrap();
    let ack = || WriteOp::AckInboxHead {
        writer: batch.writer,
        head_hash: batch.head_hash,
        batch_digest: batch.batch_digest,
    };
    let stale_ack = owner_writer
        .commit(&old_lease, &cursor, vec![ack()])
        .unwrap()
        .await;
    assert!(matches!(
        stale_ack,
        Err(Error::Store(StoreError::EpochFenced(FenceState::Held { epoch, .. })))
            if epoch == lease.epoch
    ));
    let acknowledged = owner_writer
        .commit(&lease, &cursor, vec![ack()])
        .unwrap()
        .await
        .unwrap();
    assert_ne!(acknowledged, cursor);
    assert!(
        owner_writer
            .peek_inbox_heads(&lease, 2)
            .unwrap()
            .await
            .unwrap()
            .is_empty()
    );
    mobile_writer.refresh_hub().unwrap().await.unwrap();
    let mobile_view = mobile.open_volume_view(mobile_access()).unwrap();
    assert_eq!(mobile_view.cursor().unwrap(), acknowledged);
    assert!(
        mobile_view
            .read_inbox_pending(2)
            .unwrap()
            .await
            .unwrap()
            .is_empty()
    );
}

async fn after_cutoff<T>(
    cutoff: u64,
    operation: impl Fn() -> Result<LocalFuture<Result<T, Error>>, Error>,
) -> T {
    loop {
        match operation().unwrap().await {
            Ok(value) => return value,
            Err(Error::Store(StoreError::GcPublicationFenced { cutoff_ms }))
                if cutoff_ms == cutoff =>
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(error) => panic!("publishing after Hub GC cutoff {cutoff}: {error}"),
        }
    }
}
