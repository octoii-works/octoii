use super::*;
use octoii_runtime::profile::AUTHORITY_FILE;

use std::{
    fs,
    sync::atomic::{AtomicBool, Ordering},
};

use ed25519_dalek::SigningKey;
use octara::prelude::{AppDefinition, WindowDefinition, WindowId, WindowOptions};
use octara_inspect::HeadlessDriver;
use octoii_client::{
    projection::{ApprovalSnapshot, PendingState, read_session},
    rpc::WindowSnapshot,
    scoped_reader::{PROFILE_DIR, ScopedReader, ScopedVolume},
};
use octoii_core::{
    ApprovalChoice, ApprovalReceipt, ApprovalStatus, ApprovalTicket, DispatchId, MessageRole,
    StatusEntry,
};
use octoii_e2ee::XWingSecretKey;
use octoii_e2ee::{
    DeviceId, DeviceRoster, KeyEnvelope, Permission, RosterDevice, ScopeId, ScopeKey, ScopeKeyMode,
};
use octoii_runtime::{DeviceApprover, ExecReplicaGrant};
use octoii_storage::{
    FenceState, HostId as StoreHostId, InboxEntry, InboxHeadBatch, InboxStore, LeaseGuard,
    ReadView, StoreError, Volume, VolumeId, VolumeReader, VolumeWriter, WriteOp,
    keys::StoreKey,
    native::{NativeVolumeStore, VolumeReadAccess, load_pack_library},
};
use octoii_ui::{
    WindowMount,
    approval::{self, ApprovalMount, ApprovalPresentation},
};
use tokio::time::sleep;

use crate::manager::test_hub::{
    Loopback, open_device, profile_pair, profile_recipient_seed, serve_hub,
};
use crate::state::HubTransport;

enum ReconnectOrder {
    MobileFirst,
    ResidentFirst,
}

#[test]
#[ignore = "requires OCTOII_SIPHON_LOCK and SIPHON_HUB_TEST_BINARY"]
fn approver_reconnects_before_resident_after_hub_gc() {
    run_approval_journey(ReconnectOrder::MobileFirst);
}

#[test]
#[ignore = "requires OCTOII_SIPHON_LOCK and SIPHON_HUB_TEST_BINARY"]
fn approver_reconnects_after_resident_after_hub_gc() {
    run_approval_journey(ReconnectOrder::ResidentFirst);
}

fn run_approval_journey(order: ReconnectOrder) {
    crate::manager::test_hub::run_native_fixture(move || async move {
        tokio::time::timeout(Duration::from_secs(75), Box::pin(approval_journey(order)))
            .await
            .expect("approval journey timed out");
    });
}

async fn approval_journey(order: ReconnectOrder) {
    let profile_root = tempfile::tempdir().unwrap();
    let profile = crate::LocalProfile::init(profile_root.path())
        .await
        .unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let mobile_pack = tempfile::tempdir().unwrap();
    let paired_profile_root = tempfile::tempdir().unwrap();
    let paired_profile = crate::LocalProfile::init(paired_profile_root.path())
        .await
        .unwrap();
    let resident_probe_pack = tempfile::tempdir().unwrap();
    let hub_pack = tempfile::tempdir().unwrap();
    let executable = std::env::current_exe().unwrap();
    let native = load_pack_library(&executable).unwrap();
    let session = SessionId([57; 16]);
    let scope = Volume::Session(session.0);
    let authority = StoreHostId(profile.authority_id().to_ed25519_bytes());
    let volume = scope.id(authority);
    let mobile_key = paired_profile.exec_device_signer();
    let mobile_id = HostId::from_verifying_key(&mobile_key.verifying_key());
    let approver = DeviceApprover::new(mobile_key.clone());
    let mobile_secret = profile_recipient_seed(&paired_profile);

    let resident_seed = profile.exec_device_signer().to_bytes();
    let resident_secret = profile_recipient_seed(&profile);
    let [authority_seed, _] = profile_pair(&profile, AUTHORITY_FILE);
    let authority_key = SigningKey::from_bytes(&authority_seed);
    let resident = profile.device_id();
    let resident_public = profile.exec_agreement_key();
    let mobile_public = XWingSecretKey::from_seed(&mobile_secret)
        .unwrap()
        .public_key();
    let mut roster = DeviceRoster::new(ScopeId(volume.0), 0, 0, ScopeKeyMode::Enveloped);
    roster.devices.insert(
        resident,
        RosterDevice {
            agreement_key: resident_public.clone(),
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
        DeviceId::from_ed25519_bytes(mobile_id.0),
        RosterDevice {
            agreement_key: mobile_public.clone(),
            permissions: [Permission::Read, Permission::Write].into(),
        },
    );
    roster.sign(&authority_key).unwrap();
    let rosters = [roster.encode().unwrap()];
    let envelope = |recipient| {
        KeyEnvelope::seal(
            roster.scope_id,
            0,
            &ScopeKey([84; 32]),
            recipient,
            &authority_key,
            &mut rand::rngs::OsRng,
        )
        .unwrap()
        .encode()
        .to_vec()
    };
    let resident_envelopes = [envelope(&resident_public)];
    let mobile_envelopes = [envelope(&mobile_public)];
    let private = profile.directory().join(PROFILE_DIR);
    crate::state::files::private_directory(&private).unwrap();
    fs::write(
        private.join("membership.json"),
        serde_json::to_vec(&serde_json::json!({
            "authority": hex::encode(authority.0),
            "scopes": [{
                "rosters": [hex::encode(&rosters[0])],
                "envelopes": [hex::encode(&resident_envelopes[0]), hex::encode(&mobile_envelopes[0])],
            }],
        })).unwrap(),
    ).unwrap();

    let roster_path = hub_pack.path().join("bootstrap.roster");
    fs::write(&roster_path, &rosters[0]).unwrap();
    let (_hub, address) = serve_hub(hub_pack.path(), authority, &roster_path).await;
    let trusted_roster = roster.id().unwrap().0;
    let resident_access = VolumeReadAccess {
        volume,
        authority: authority.0,
        trusted_roster,
        device: resident.to_ed25519_bytes(),
        recipient_seed: &resident_secret,
        rosters: &rosters,
        envelopes: &resident_envelopes,
        strict: false,
    };
    let mobile_access = VolumeReadAccess {
        device: mobile_id.0,
        recipient_seed: &mobile_secret,
        envelopes: &mobile_envelopes,
        ..resident_access
    };
    // Lease probes and the GC mark use the resident identity in a separate pack.
    // ProcManager owns the Session writes, Inbox acknowledgements, and ACP dispatch.
    let (_, resident_probe) = open_device(
        &native,
        resident_probe_pack.path(),
        scope,
        resident_access,
        &resident_seed,
        Loopback::connect(address, None).unwrap(),
    );
    let online = Arc::new(AtomicBool::new(true));
    let (_, mobile) = open_device(
        &native,
        mobile_pack.path(),
        scope,
        mobile_access,
        &mobile_key.to_bytes(),
        Loopback::connect(address, Some(online.clone())).unwrap(),
    );
    let socket = profile.directory().join(octoii_client::rpc::SOCKET_NAME);
    let registration_runtime = ProcManager::open(&profile, socket.clone(), None)
        .await
        .unwrap();
    let SyscallReply::Workspace(registration) = call(
        &registration_runtime,
        Syscall::WorkspaceRegister {
            path: workspace.path().to_owned(),
            id: None,
        },
    )
    .await
    else {
        panic!("expected a registered workspace");
    };
    drop(registration_runtime);
    // Bootstrap the chosen Session ID because SessionCreate generates a new ID.
    // The Hub roster must already trust the resulting Session volume.
    let mut store = StateStore::open_with_hub_route(
        &profile,
        Box::new(move |id| {
            if id == volume {
                Ok(Some(HubTransport(Box::new(Loopback::connect(
                    address, None,
                )?))))
            } else {
                Ok(None)
            }
        }),
    )
    .await
    .unwrap();
    store
        .write_session(&SessionRecord {
            id: session,
            workspace: registration.id,
            title: "Mobile approval fixture".into(),
            created_ms: profile.clock().now_ms(),
        })
        .await
        .unwrap();
    let runtime = ProcManager::open_with_store(&profile, socket, None, store)
        .await
        .unwrap();
    let mut spec = acp_spec(2);
    // Make the agent report the exact prompt it received through ACP.
    spec.args.push("--echo-prompt".into());
    let SyscallReply::Spawned(spawned) = call(&runtime, Syscall::Spawn { session, spec }).await
    else {
        panic!("expected a spawned ACP Proc");
    };
    let target = spawned.id.to_string().parse().unwrap();
    wait_idle(&runtime, &target).await;
    let SyscallReply::Process(proc) = call(
        &runtime,
        Syscall::Get {
            target: target.clone(),
        },
    )
    .await
    else {
        panic!("expected the idle ACP Proc");
    };
    let desktop = ScopedReader::open_locked(profile.directory(), &executable).unwrap();
    let desktop_store = desktop.open_volume(ScopedVolume::Session(session)).unwrap();
    let mut screens = ApprovalScreens::new(session);

    let stale_text = "offline input from an earlier lease";
    let stale = request_ticket(&runtime, &target, mobile_id, stale_text).await;
    assert_eq!(stale.target, proc.instance());
    assert_eq!(stale.checkout_generation, registration.generation);
    assert_eq!(stale.writer, HostId(resident.to_ed25519_bytes()));
    let old_lease = resident_probe.acquire_lease(volume, 30_000).await.unwrap();
    assert_eq!(old_lease.epoch, stale.lease_epoch);
    mobile.open_view(volume).await.unwrap();
    let now = resident_probe
        .lease_time(&old_lease)
        .await
        .unwrap()
        .physical_ms;
    online.store(false, Ordering::SeqCst);
    assert!(mobile.refresh_hub(volume).await.is_err());
    let view = mobile.open_cached_view(volume).await.unwrap();
    assert!(matches!(
        approver.activity(&view, SessionId([58; 16]), now).await,
        Err(StoreError::Unauthorized)
    ));
    let review = approver.review(&view, stale.id, now).await.unwrap();
    assert_eq!(review.request().ticket, stale);
    assert_review_text(review.request().clone(), stale_text);
    approver
        .decide_review(&mobile, review, ApprovalChoice::Approve, now)
        .await
        .unwrap();
    let offline_view = mobile.open_cached_view(volume).await.unwrap();
    let offline = offline_view.read_inbox_pending(2).await.unwrap();
    let [detached] = offline.as_slice() else {
        panic!("expected one durable offline Inbox head");
    };
    let signed = stale
        .sign(&mobile_key, ApprovalChoice::Approve, now)
        .unwrap();
    let stale_entry = InboxEntry {
        id: stale.id.0,
        sender: StoreHostId(mobile_id.0),
        hlc_ms: now,
        base_cursor: Some(view.cursor().clone()),
        expires_ms: Some(stale.expires_ms),
        payload: signed.clone().into(),
        blobs: Vec::new(),
    };
    assert_eq!(detached.entries, std::slice::from_ref(&stale_entry));
    screens.mobile(
        approver
            .activity(&offline_view, session, now)
            .await
            .unwrap(),
        true,
        &[(stale.id, PendingState::PendingHost, false)],
        &["Pending host"],
    );
    screens.desktop(desktop.window_overview(runtime.now()).await.unwrap(), None);
    drop((view, offline_view));

    // The service clock runs independently of Tokio time.
    sleep(Duration::from_millis(
        old_lease.expires_hlc.physical_ms - now,
    ))
    .await;
    loop {
        match resident_probe.lease_time(&old_lease).await {
            Ok(_) => sleep(Duration::from_millis(20)).await,
            Err(StoreError::EpochFenced(FenceState::NoLease {
                observed_epoch: Some(epoch),
            })) if epoch == stale.lease_epoch => break,
            result => panic!("waiting for the resident lease to expire: {result:?}"),
        }
    }
    let cached = mobile.open_cached_view(volume).await.unwrap();
    screens.mobile(
        approver
            .activity(&cached, session, runtime.now())
            .await
            .unwrap(),
        true,
        &[(stale.id, PendingState::PendingHost, false)],
        &["Pending host"],
    );
    screens.desktop(desktop.window_overview(runtime.now()).await.unwrap(), None);
    drop(cached);
    resident_probe.prepare_hub_gc(volume).await.unwrap();
    let cutoff = gc_cutoff(hub_pack.path(), volume).await;
    assert!(cutoff > old_lease.expires_hlc.physical_ms);
    assert!(
        matches!(resident_probe.acquire_lease(volume, 30_000).await,
            Err(StoreError::GcPublicationFenced { cutoff_ms }) if cutoff_ms == cutoff),
        "the Hub must fence resident publication while GC is pending",
    );
    let cached = mobile.open_cached_view(volume).await.unwrap();
    screens.mobile(
        approver
            .activity(&cached, session, runtime.now())
            .await
            .unwrap(),
        true,
        &[(stale.id, PendingState::PendingHost, false)],
        &["Pending host"],
    );
    screens.desktop(desktop.window_overview(runtime.now()).await.unwrap(), None);

    drop(cached);
    let reconnect_mobile = async || {
        online.store(true, Ordering::SeqCst);
        after_gc(cutoff, || approver.reconnect(&mobile, session, cutoff)).await;
    };
    let acquire_resident = || after_gc(cutoff, || resident_probe.acquire_lease(volume, 30_000));
    let new_lease = match order {
        ReconnectOrder::MobileFirst => {
            reconnect_mobile().await;
            acquire_resident().await
        }
        ReconnectOrder::ResidentFirst => {
            let lease = acquire_resident().await;
            assert!(
                resident_probe
                    .peek_heads(&lease, 2)
                    .await
                    .unwrap()
                    .is_empty()
            );
            reconnect_mobile().await;
            lease
        }
    };
    assert!(new_lease.epoch > stale.lease_epoch);
    let now = resident_probe
        .lease_time(&new_lease)
        .await
        .unwrap()
        .physical_ms;
    // The old approval is still within its signed TTL. Its lease is the fence.
    stale.verify(&signed, now).unwrap();
    let rebased = resident_probe.peek_heads(&new_lease, 2).await.unwrap();
    let [batch] = rebased.as_slice() else {
        panic!("expected one rebased Inbox head");
    };
    assert_eq!(batch.writer, stale_entry.sender);
    assert_ne!(batch.head_hash, detached.head_hash);
    assert_eq!(batch.entries, [stale_entry]);
    assert_old_lease_fenced(&resident_probe, &old_lease, &new_lease, batch).await;

    runtime
        .state
        .lock()
        .await
        .store
        .prepare_session_store(session)
        .unwrap()
        .scan_delivery_queue(octoii_storage::keys::READY_DELIVERY_PREFIX, None)
        .await
        .unwrap();
    let current = mobile.open_view(volume).await.unwrap();
    screens.mobile(
        approver.activity(&current, session, now).await.unwrap(),
        false,
        &[(stale.id, PendingState::PendingHost, false)],
        &["Pending host"],
    );
    screens.desktop(
        desktop.window_overview(runtime.now()).await.unwrap(),
        Some("Pending host (1)"),
    );

    drop(current);
    runtime.tick().await;
    let expired = ApprovalReceipt {
        sender: mobile_id,
        id: stale.id,
        status: ApprovalStatus::Expired,
        signed,
    };
    let snapshot = read_session(&desktop_store, session, 8, runtime.now())
        .await
        .unwrap();
    assert_eq!(snapshot.approval_receipts, std::slice::from_ref(&expired));
    assert!(snapshot.pending.is_empty());
    assert!(snapshot.proc_entries[0].entries.is_empty());
    let current = mobile.open_view(volume).await.unwrap();
    screens.mobile(
        approver
            .activity(&current, session, runtime.now())
            .await
            .unwrap(),
        false,
        &[(stale.id, PendingState::Expired, true)],
        &["Expired"],
    );
    screens.desktop(
        desktop.window_overview(runtime.now()).await.unwrap(),
        Some("Expired (1)"),
    );
    assert!(matches!(
        approver.review(&current, stale.id, runtime.now()).await,
        Err(StoreError::Expired)
    ));
    drop(current);
    assert!(
        mobile
            .open_view(volume)
            .await
            .unwrap()
            .read_inbox_pending(2)
            .await
            .unwrap()
            .is_empty()
    );

    let approved_text = "run only this approved input";
    let valid = request_ticket(&runtime, &target, mobile_id, approved_text).await;
    let altered = request_ticket(
        &runtime,
        &target,
        mobile_id,
        "input with an altered approval",
    )
    .await;
    assert_eq!(valid.lease_epoch, new_lease.epoch);
    let view = mobile.open_view(volume).await.unwrap();
    let review = approver
        .review(&view, valid.id, runtime.now())
        .await
        .unwrap();
    assert_eq!(review.request().ticket, valid);
    assert_review_text(review.request().clone(), approved_text);
    let mut forged = approver.request(&view, altered.id).await.unwrap();
    // A paired signer can produce a valid signature over different request coordinates.
    forged.ticket.checkout_generation += 1;
    let now = runtime.now();
    approver
        .decide_review(&mobile, review, ApprovalChoice::Approve, now)
        .await
        .expect("the same mobile pack must accept fresh input after the stale approval is drained");
    approver
        .decide(
            &mobile,
            &forged,
            view.cursor(),
            ApprovalChoice::Approve,
            now,
        )
        .await
        .unwrap();
    let unknown = InboxEntry {
        id: [0xed; 16],
        sender: StoreHostId(mobile_id.0),
        hlc_ms: now,
        base_cursor: Some(view.cursor().clone()),
        expires_ms: None,
        payload: bytes::Bytes::from_static(b"a proposal this resident does not recognize"),
        blobs: Vec::new(),
    };
    mobile
        .enqueue(volume, unknown.clone(), Vec::new())
        .await
        .unwrap();
    drop(view);
    let signed_valid = valid
        .sign(&mobile_key, ApprovalChoice::Approve, now)
        .unwrap();
    let signed_forgery = forged
        .ticket
        .sign(&mobile_key, ApprovalChoice::Approve, now)
        .unwrap();
    assert!(altered.verify_intent(&signed_forgery).is_err());
    reconnect_mobile().await;
    runtime
        .state
        .lock()
        .await
        .store
        .prepare_session_store(session)
        .unwrap()
        .scan_delivery_queue(octoii_storage::keys::READY_DELIVERY_PREFIX, None)
        .await
        .unwrap();
    let current = mobile.open_view(volume).await.unwrap();
    screens.mobile(
        approver
            .activity(&current, session, runtime.now())
            .await
            .unwrap(),
        false,
        &[
            (stale.id, PendingState::Expired, true),
            (valid.id, PendingState::PendingHost, false),
            (altered.id, PendingState::PendingHost, false),
        ],
        &["Expired", "Pending host", "Pending host"],
    );
    screens.desktop(
        desktop.window_overview(runtime.now()).await.unwrap(),
        Some("Pending host (2) · Expired (1)"),
    );

    drop(current);
    runtime.tick().await;
    let mut expected = vec![
        expired,
        ApprovalReceipt {
            sender: mobile_id,
            id: altered.id,
            status: ApprovalStatus::Rejected,
            signed: signed_forgery,
        },
        ApprovalReceipt {
            sender: mobile_id,
            id: valid.id,
            status: ApprovalStatus::Accepted,
            signed: signed_valid,
        },
    ];
    expected.sort_by_key(|receipt| receipt.id);
    let mut accepted = read_session(&desktop_store, session, 8, runtime.now())
        .await
        .unwrap();
    accepted.approval_receipts.sort_by_key(|receipt| receipt.id);
    assert_eq!(accepted.approval_receipts, expected);
    assert!(accepted.pending.is_empty());
    let current = mobile.open_view(volume).await.unwrap();
    screens.mobile(
        approver
            .activity(&current, session, runtime.now())
            .await
            .unwrap(),
        false,
        &[
            (stale.id, PendingState::Expired, true),
            (valid.id, PendingState::Accepted, true),
            (altered.id, PendingState::Rejected, true),
        ],
        &["Expired", "Accepted", "Rejected"],
    );
    screens.desktop(
        desktop.window_overview(runtime.now()).await.unwrap(),
        Some("Expired (1) · Accepted (1) · Rejected (1)"),
    );
    drop(current);
    let view = desktop_store.open_view(volume).await.unwrap();
    let retained = view
        .get(
            &StoreKey::InboxQuarantine {
                sender: unknown.sender.0,
                id: unknown.id,
            }
            .encode(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        crate::state::records::QUARANTINED_INBOX
            .decode(&retained)
            .unwrap(),
        unknown
    );

    wait_idle(&runtime, &target).await;
    expected
        .iter_mut()
        .find(|receipt| receipt.id == valid.id)
        .unwrap()
        .status = ApprovalStatus::Executed;
    reconnect_mobile().await;
    runtime.tick().await;
    wait_idle(&runtime, &target).await;
    let mut executed = read_session(&desktop_store, session, 8, runtime.now())
        .await
        .unwrap();
    let receipt_order = executed
        .approval_receipts
        .iter()
        .map(|receipt| PendingState::from(receipt.status))
        .collect::<Vec<_>>();
    executed.approval_receipts.sort_by_key(|receipt| receipt.id);
    assert_eq!(executed.approval_receipts, expected);
    assert!(executed.pending.is_empty());
    assert!(
        mobile
            .open_view(volume)
            .await
            .unwrap()
            .read_inbox_pending(2)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(executed.procs.len(), 1);
    assert_eq!(executed.procs[0].instance(), proc.instance());
    let [stream] = executed.proc_entries.as_slice() else {
        panic!("expected one ACP Proc entry stream");
    };
    assert_eq!(stream.instance, proc.instance());
    assert!(stream.cold_gap.is_none());
    assert_eq!(stream.entries.len(), 2);
    let expected_answer = format!("ACP received: {approved_text}");
    assert!(
        stream
            .entries
            .iter()
            .all(|(_, item)| item.dispatch_id == Some(valid.id))
    );
    assert!(stream.entries.iter().any(|(_, item)| matches!(
        &item.body,
        EntryBody::Message { role: MessageRole::Assistant, markdown } if markdown == &expected_answer
    )));
    assert!(stream.entries.iter().any(|(_, item)| matches!(
        &item.body,
        EntryBody::Status(StatusEntry::Notice {
            kind: NoticeKind::Completed,
            ..
        })
    )));
    let overview = desktop.window_overview(runtime.now()).await.unwrap();
    assert_eq!(overview.pending[&session], receipt_order);
    let current = mobile.open_view(volume).await.unwrap();
    screens.mobile(
        approver
            .activity(&current, session, runtime.now())
            .await
            .unwrap(),
        false,
        &[
            (stale.id, PendingState::Expired, true),
            (valid.id, PendingState::Executed, true),
            (altered.id, PendingState::Rejected, true),
        ],
        &["Expired", "Executed", "Rejected"],
    );
    screens.desktop(overview, Some("Expired (1) · Rejected (1) · Executed (1)"));

    let paired_private = paired_profile.directory().join(PROFILE_DIR);
    crate::state::files::private_directory(&paired_private).unwrap();
    crate::state::files::publish(
        &paired_private.join("exec-replicas.json"),
        &serde_json::to_vec(&[ExecReplicaGrant {
            session,
            authority: hex::encode(authority.0),
            rosters: rosters.iter().map(hex::encode).collect(),
            envelopes: mobile_envelopes.iter().map(hex::encode).collect(),
        }])
        .unwrap(),
    )
    .unwrap();
    let paired_store = StateStore::open_with_hub_route(
        &paired_profile,
        Box::new(move |id| {
            if id == volume {
                Ok(Some(HubTransport(Box::new(Loopback::connect(
                    address, None,
                )?))))
            } else {
                Ok(None)
            }
        }),
    )
    .await
    .unwrap();
    let paired = ProcManager::open_with_store(
        &paired_profile,
        paired_profile.directory().join("proc.sock"),
        None,
        paired_store,
    )
    .await
    .unwrap();
    paired_cli_decisions(
        &runtime, &paired, &target, mobile_id, &mobile, volume, session,
    )
    .await;
    let expired = request_ticket(&runtime, &target, mobile_id, "already expired input").await;
    let lease = resident_probe.acquire_lease(volume, 30_000).await.unwrap();
    let view = resident_probe.open_view(volume).await.unwrap();
    let key = StoreKey::ApprovalRequest(&expired.id.0).encode();
    let wire = view.get(&key).await.unwrap().unwrap();
    let mut request: octoii_core::ApprovalRequest = octoii_client::records::APPROVAL_REQUEST
        .decode(&wire)
        .unwrap();
    request.ticket.expires_ms = runtime.now().saturating_sub(1);
    resident_probe
        .commit(
            &lease,
            Some(view.cursor()),
            vec![WriteOp::Put {
                key,
                value: octoii_client::records::APPROVAL_REQUEST
                    .encode(&request)
                    .unwrap()
                    .into(),
                blobs: Vec::new(),
            }],
        )
        .await
        .unwrap();
    let locator = format!("{session}/{}", hex::encode(expired.id.0));
    for approved in [false, true] {
        assert!(matches!(
            paired
                .call(
                    &CallerPrincipal::human_root(),
                    Syscall::DecideApproval {
                        ticket: locator.clone(),
                        approved,
                        review_digest: expired.review_digest(),
                    }
                )
                .await,
            Err(RpcError::Gate(GateError::Expired))
        ));
    }
    assert!(
        mobile
            .open_view(volume)
            .await
            .unwrap()
            .read_inbox_pending(2)
            .await
            .unwrap()
            .is_empty()
    );
}

async fn paired_cli_decisions(
    origin: &ProcManager,
    approver: &ProcManager,
    target: &ProcRef,
    approver_id: HostId,
    replica: &NativeVolumeStore,
    volume: VolumeId,
    session: SessionId,
) {
    let human = CallerPrincipal::human_root();
    for approved in [false, true] {
        let ticket = request_ticket(origin, target, approver_id, "review this exact input").await;
        let locator = format!("{session}/{}", hex::encode(ticket.id.0));
        let review = || Syscall::ReviewApproval {
            ticket: locator.clone(),
        };
        let decide = |approved, review_digest| Syscall::DecideApproval {
            ticket: locator.clone(),
            approved,
            review_digest,
        };
        assert!(matches!(
            origin.call(&human, review()).await,
            Err(RpcError::Gate(GateError::Unauthorized))
        ));
        assert!(matches!(
            approver
                .call(&CallerPrincipal::host_schedule(), review())
                .await,
            Err(RpcError::Gate(GateError::Unauthorized))
        ));
        let SyscallReply::ApprovalReview(request) = approver.call(&human, review()).await.unwrap()
        else {
            panic!("expected the paired replica's canonical request");
        };
        assert_eq!(request.ticket, ticket);
        assert!(matches!(
            approver.call(&human, decide(approved, [0; 32])).await,
            Err(RpcError::Gate(GateError::Unauthorized))
        ));
        assert!(matches!(
            approver
                .call(&human, decide(approved, ticket.review_digest()))
                .await
                .unwrap(),
            SyscallReply::Ack
        ));
        assert!(matches!(
            approver
                .call(&human, decide(!approved, ticket.review_digest()))
                .await,
            Err(RpcError::Gate(GateError::AlreadyExists))
        ));
        origin.tick().await;
        wait_idle(origin, target).await;
        let view = replica.open_view(volume).await.unwrap();
        let receipt_key = StoreKey::ApprovalReceipt {
            sender: approver_id.0,
            id: ticket.id.0,
        }
        .encode();
        let bytes = view.get(&receipt_key).await.unwrap().unwrap();
        let receipt: ApprovalReceipt = octoii_client::records::APPROVAL_RECEIPT
            .decode(&bytes)
            .unwrap();
        let expected = if approved {
            ApprovalChoice::Approve
        } else {
            ApprovalChoice::Deny
        };
        assert_eq!(ticket.verify_intent(&receipt.signed).unwrap(), expected);
        if approved {
            assert!(matches!(
                receipt.status,
                ApprovalStatus::Accepted | ApprovalStatus::Executed
            ));
        } else {
            assert_eq!(receipt.status, ApprovalStatus::Rejected);
            assert!(
                view.get(&StoreKey::ReadyDelivery(ticket.id.0).encode())
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                view.get(&StoreKey::Dispatch(ticket.id.0).encode())
                    .await
                    .unwrap()
                    .is_none()
            );
        }
        assert!(matches!(
            approver
                .call(&human, decide(approved, ticket.review_digest()))
                .await,
            Err(RpcError::Gate(GateError::AlreadyExists))
        ));
    }
}

struct ApprovalScreens {
    mobile: (ApprovalMount, HeadlessDriver, WindowId),
    desktop: (WindowMount, HeadlessDriver, WindowId),
}

impl ApprovalScreens {
    fn new(session: SessionId) -> Self {
        let mobile = ApprovalMount::new(session);
        let mut phone = HeadlessDriver::default();
        let phone_window = phone.launch(approval::app(mobile.clone())).unwrap()[0];
        let desktop = WindowMount::default();
        let mut computer = HeadlessDriver::default();
        let desktop_window = computer.launch(octoii_ui::app(desktop.clone())).unwrap()[0];
        Self {
            mobile: (mobile, phone, phone_window),
            desktop: (desktop, computer, desktop_window),
        }
    }

    fn mobile(
        &mut self,
        snapshot: ApprovalSnapshot,
        cached: bool,
        expected: &[(DispatchId, PendingState, bool)],
        labels: &[&str],
    ) {
        assert_eq!(snapshot.activity.len(), expected.len());
        for &(id, state, settled) in expected {
            let row = snapshot
                .activity
                .iter()
                .find(|row| row.key.id == id)
                .unwrap();
            assert_eq!((row.state, row.settled_by_host), (state, settled));
        }
        let (mount, driver, window) = &mut self.mobile;
        let state = if cached {
            ApprovalPresentation::Cached(snapshot)
        } else {
            ApprovalPresentation::Ready(snapshot)
        };
        mount.update(driver.app_mut(), *window, state).unwrap();
        let mut rendered = rendered_text(driver, *window, "mobile-approval-state");
        rendered.sort_unstable();
        let mut labels = labels.to_vec();
        labels.sort_unstable();
        assert_eq!(rendered, labels);
        assert_eq!(
            rendered_text(driver, *window, "mobile-approval-notice"),
            if cached {
                vec!["Offline · Showing verified activity on this device"]
            } else {
                vec![]
            }
        );
    }

    fn desktop(&mut self, snapshot: WindowSnapshot, expected: Option<&str>) {
        let (mount, driver, window) = &mut self.desktop;
        octoii_ui::chrome::update(mount, driver.app_mut(), *window, snapshot).unwrap();
        assert_eq!(
            rendered_text(driver, *window, "session-approval-status"),
            expected.into_iter().collect::<Vec<_>>()
        );
    }
}

fn rendered_text<'a>(driver: &'a HeadlessDriver, window: WindowId, id: &str) -> Vec<&'a str> {
    let tree = driver.app().runtime().window(window).unwrap().tree();
    tree.test_ids(id)
        .iter()
        .filter(|node| tree.is_shown(**node))
        .map(|node| tree.text(*node).unwrap().text.as_ref())
        .collect()
}

fn assert_review_text(request: octoii_core::ApprovalRequest, expected: &str) {
    let mut driver = HeadlessDriver::default();
    let window = driver
        .launch(
            AppDefinition::new()
                .window(WindowDefinition::new(WindowOptions::default(), move |_| {
                    approval::review_content(&request)
                })),
        )
        .unwrap()[0];
    assert_eq!(
        rendered_text(&driver, window, "mobile-approval-review-input"),
        [expected]
    );
}

async fn request_ticket(
    runtime: &ProcManager,
    target: &ProcRef,
    approver: HostId,
    text: &str,
) -> ApprovalTicket {
    let SyscallReply::Approval(ticket) = call(
        runtime,
        Syscall::RequestApproval {
            target: target.clone(),
            approver,
            text: text.into(),
        },
    )
    .await
    else {
        panic!("expected a Mobile approval ticket");
    };
    ticket
}

async fn assert_old_lease_fenced(
    store: &NativeVolumeStore,
    old: &LeaseGuard,
    current: &LeaseGuard,
    batch: &InboxHeadBatch,
) {
    let view = store.open_view(current.volume).await.unwrap();
    let result = store
        .commit(
            old,
            Some(view.cursor()),
            vec![WriteOp::AckInboxHead {
                writer: batch.writer,
                head_hash: batch.head_hash,
                batch_digest: batch.batch_digest,
            }],
        )
        .await;
    assert!(
        matches!(result, Err(StoreError::EpochFenced(FenceState::Held { epoch, holder, .. }))
            if epoch == current.epoch && holder == current.holder),
        "old resident lease could acknowledge the Inbox head: {result:?}",
    );
}

async fn after_gc<T>(
    cutoff: u64,
    mut operation: impl AsyncFnMut() -> std::result::Result<T, StoreError>,
) -> T {
    loop {
        match operation().await {
            Ok(value) => return value,
            Err(StoreError::GcPublicationFenced { cutoff_ms }) if cutoff_ms == cutoff => {
                sleep(Duration::from_millis(20)).await;
            }
            Err(error) => panic!("publishing after Hub GC cutoff {cutoff}: {error}"),
        }
    }
}

async fn gc_cutoff(root: &Path, volume: VolumeId) -> u64 {
    let checkpoint = root
        .join("rosters")
        .join(format!("{}.gc", hex::encode(volume.0)));
    loop {
        match fs::read(&checkpoint) {
            Ok(wire) => {
                let wire: [u8; 28] = wire.try_into().unwrap();
                assert_eq!(&wire[..4], b"OGC\x01");
                assert_eq!(&wire[4..20], &volume.0);
                return u64::from_le_bytes(wire[20..].try_into().unwrap());
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                sleep(Duration::from_millis(20)).await
            }
            Err(error) => panic!("reading Hub GC checkpoint: {error}"),
        }
    }
}
