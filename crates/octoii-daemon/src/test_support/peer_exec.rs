use crate::error::DaemonError;

use std::fs;

use crate::{
    peer_mesh::transport::grants::ExecPeerGrant, store::exec_authority::replica::ExecReplicaGrant,
};
use ed25519_dalek::SigningKey;
use octoii_core::{AccessMode, ProcHost, ProcIsolation};
use octoii_e2ee::{
    DeviceRoster, KeyEnvelope, Permission, RosterDevice, ScopeId, ScopeKey, ScopeKeyMode,
};
use octoii_storage::grant::PROFILE_DIR;
use octoii_storage::{FenceState, OctoiiStore, StoreError, WriteOp};
use octoii_storage::{
    HostId as StoreHostId, ReadView, Volume, VolumeReader,
    keys::StoreKey,
    native::{VolumeReadAccess, load_pack_library},
};

use crate::{
    peer_mesh::protocol::ExecExit,
    peer_mesh::transport::ExecEndpoint,
    store::{HubTransport, files},
    test_support::hub::{Loopback, open_device, profile_pair, profile_recipient_seed, serve_hub},
};

use crate::{exec::ProcManager, store::StoreActor};
use octoii_core::*;
use octoii_protocol::syscall::{Syscall, SyscallReply};
use std::{
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

#[test]
#[ignore = "requires OCTOII_SIPHON_LOCK and SIPHON_HUB_TEST_BINARY"]
fn authenticated_remote_exit_converges_after_origin_restart() {
    run_exec_journey(ExecJourney::RemoteExit);
}

#[test]
#[ignore = "requires OCTOII_SIPHON_LOCK and SIPHON_HUB_TEST_BINARY"]
fn authenticated_dirty_worktree_returns_reviewable_diff() {
    run_exec_journey(ExecJourney::DirtyWorktree);
}

#[test]
#[ignore = "requires OCTOII_SIPHON_LOCK and SIPHON_HUB_TEST_BINARY"]
fn explicit_session_recovery_does_not_displace_a_live_foreign_writer() {
    run_exec_journey(ExecJourney::ForeignLease);
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ExecJourney {
    RemoteExit,
    DirtyWorktree,
    ForeignLease,
}

fn run_exec_journey(journey: ExecJourney) {
    crate::test_support::hub::run_native_fixture(move || async move {
        tokio::time::timeout(Duration::from_secs(45), Box::pin(exec_journey(journey)))
            .await
            .expect("remote exec journey timed out");
    });
}

async fn exec_journey(journey: ExecJourney) {
    let root = tempfile::tempdir().unwrap();
    let origin = crate::test_profile::init(&root.path().join("origin"))
        .await
        .unwrap();
    let receiver = crate::test_profile::init(&root.path().join("receiver"))
        .await
        .unwrap();
    assert_ne!(origin.device_id(), receiver.device_id());
    assert_ne!(origin.authority_id(), receiver.authority_id());
    let origin_id = origin.host_id();
    let receiver_id = receiver.host_id();
    let origin_workspace = root.path().join("origin-workspace");
    let receiver_workspace = root.path().join("receiver-workspace");
    fs::create_dir(&origin_workspace).unwrap();
    fs::create_dir(&receiver_workspace).unwrap();
    let receiver_workspace = receiver_workspace.canonicalize().unwrap();
    git_fixture(&origin_workspace, &["init", "--quiet"]);
    fs::write(origin_workspace.join("task.txt"), "base\n").unwrap();
    git_fixture(&origin_workspace, &["add", "--", "task.txt"]);
    git_fixture(
        &origin_workspace,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "--quiet",
            "-m",
            "base",
        ],
    );
    git_fixture(
        &origin_workspace,
        &[
            "clone",
            "--quiet",
            "--local",
            "--",
            ".",
            receiver_workspace.to_str().unwrap(),
        ],
    );
    let workspace = WorkspaceId([44; 16]);
    let session = SessionId([45; 16]);
    let scope = Volume::Session(session.0);
    let authority = StoreHostId(origin.authority_id().to_ed25519_bytes());
    let volume = scope.id(authority);
    let [authority_seed, _] = profile_pair(&origin);
    let authority_key = SigningKey::from_bytes(&authority_seed);
    let origin_public = origin.agreement_key();
    let receiver_public = receiver.agreement_key();
    let mut roster = DeviceRoster::new(ScopeId(volume.0), 0, 0, ScopeKeyMode::Enveloped);
    roster.devices.insert(
        origin.device_id(),
        RosterDevice {
            agreement_key: origin_public.clone(),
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
        receiver.device_id(),
        RosterDevice {
            agreement_key: receiver_public.clone(),
            permissions: [Permission::Read, Permission::Write].into(),
        },
    );
    if journey == ExecJourney::ForeignLease {
        roster
            .devices
            .get_mut(&receiver.device_id())
            .unwrap()
            .permissions
            .insert(Permission::AcquireLease);
    }
    roster.sign(&authority_key).unwrap();
    let roster_wire = roster.encode().unwrap();
    let envelope = |recipient: &octoii_e2ee::XWingPublicKey| {
        KeyEnvelope::seal(
            roster.scope_id,
            0,
            &ScopeKey([46; 32]),
            recipient,
            &authority_key,
            &mut rand::rngs::OsRng,
        )
        .unwrap()
        .encode()
        .to_vec()
    };

    let origin_private = origin.directory().join(PROFILE_DIR);
    let receiver_private = receiver.directory().join(PROFILE_DIR);
    files::private_directory(&origin_private).unwrap();
    files::private_directory(&receiver_private).unwrap();
    let origin_envelope = envelope(&origin_public);
    let membership = serde_json::json!({
        "authority": hex::encode(authority.0),
        "scopes": [{ "rosters": [hex::encode(&roster_wire)], "envelopes": [hex::encode(&origin_envelope)] }]
    });
    files::publish(
        &origin_private.join("membership.json"),
        &serde_json::to_vec(&membership).unwrap(),
    )
    .unwrap();
    if journey != ExecJourney::ForeignLease {
        let receiver_grant = ExecReplicaGrant {
            session,
            authority: hex::encode(authority.0),
            rosters: vec![hex::encode(&roster_wire)],
            envelopes: vec![hex::encode(envelope(&receiver_public))],
        };
        files::publish(
            &receiver_private.join("exec-replicas.json"),
            &serde_json::to_vec(std::slice::from_ref(&receiver_grant)).unwrap(),
        )
        .unwrap();
    }

    let hub_root = root.path().join("hub");
    fs::create_dir(&hub_root).unwrap();
    let roster_path = hub_root.join("bootstrap.roster");
    fs::write(&roster_path, &roster_wire).unwrap();
    let (_hub, address) = serve_hub(&hub_root, authority, &roster_path).await;
    let route = move |id| {
        if id == volume {
            Ok(Some(HubTransport(Box::new(Loopback::connect(
                address, None,
            )?))))
        } else {
            Ok(None)
        }
    };

    let mut origin_store = StoreActor::open_with_hub_route(&origin, Box::new(route))
        .await
        .unwrap();
    let origin_socket = origin.directory().join(octoii_protocol::rpc::SOCKET_NAME);
    let registration =
        ProcManager::open_with_store(&origin, origin_socket.clone(), None, origin_store)
            .await
            .unwrap();
    register(&registration, origin_workspace.clone(), workspace).await;
    registration.store.shutdown().await.unwrap();
    drop(registration);
    origin_store = StoreActor::open_with_hub_route(&origin, Box::new(route))
        .await
        .unwrap();
    let session_row = SessionRecord {
        id: session,
        workspace,
        title: "Remote exec fixture".into(),
        created_ms: origin.clock().now_ms(),
    };
    if journey == ExecJourney::ForeignLease {
        let seed = profile_recipient_seed(&receiver);
        let signer = receiver.device_signer();
        let rosters = [roster_wire.clone()];
        let envelopes = [envelope(&receiver_public)];
        let access = VolumeReadAccess {
            volume,
            authority: authority.0,
            trusted_roster: roster.id().unwrap().0,
            device: receiver.device_id().to_ed25519_bytes(),
            recipient_seed: &seed,
            rosters: &rosters,
            envelopes: &envelopes,
            strict: false,
        };
        let native = load_pack_library(&std::env::current_exe().unwrap()).unwrap();
        let pack = root.path().join("foreign-writer");
        fs::create_dir(&pack).unwrap();
        let (_engine, foreign) = open_device(
            &native,
            &pack,
            scope,
            access,
            signer.as_bytes(),
            Loopback::connect(address, None).unwrap(),
        );
        let foreign_store = OctoiiStore::daemon_writer(foreign, authority);
        let lease = foreign_store.acquire_lease(scope, 20_000).await.unwrap();
        let view = foreign_store.open_view(scope).await.unwrap();
        foreign_store
            .commit(
                scope,
                &lease,
                Some(view.cursor()),
                vec![WriteOp::Put {
                    key: StoreKey::Meta.encode(),
                    value: crate::store::records::SESSION
                        .encode(&session_row)
                        .unwrap()
                        .into(),
                    blobs: vec![],
                }],
            )
            .await
            .unwrap();

        origin_store
            .enroll_test_foreign_session(session)
            .await
            .unwrap();
        let runtime = ProcManager::open_with_store(&origin, origin_socket, None, origin_store)
            .await
            .unwrap();
        let human = CallerPrincipal::human_root();
        {
            let state = runtime.state.clone();
            state.session_health.failed(
                session,
                &DaemonError::Store(StoreError::EpochFenced(FenceState::Unobserved)),
                runtime.now(),
            );
            assert!(state.session_health.is_degraded(session));
        }
        let error = runtime
            .recover_session_writer(&human, session)
            .await
            .unwrap_err();
        assert!(
            matches!(error, DaemonError::Store(StoreError::EpochFenced(FenceState::Held { holder, epoch, .. }))
            if holder == lease.holder && epoch == lease.epoch),
            "{error:?}"
        );
        assert!(matches!(
            *runtime
                .observe_session_health(&human, session)
                .await
                .unwrap()
                .borrow(),
            octoii_protocol::rpc::SessionHealthView::FenceLost { .. }
        ));
        let error = runtime
            .call(
                &human,
                Syscall::Spawn {
                    session,
                    spec: SpawnRequest {
                        kind: ProcKind::Agent,
                        driver: DriverKind::Builtin,
                        ..Default::default()
                    },
                },
            )
            .await
            .unwrap_err();
        assert!(
            matches!(error, DaemonError::Store(StoreError::EpochFenced(FenceState::Held { holder, epoch, .. }))
            if holder == lease.holder && epoch == lease.epoch),
            "{error:?}"
        );
        assert!(foreign_store.lease_time(&lease).await.is_ok());

        let updated = SessionRecord {
            title: "Renamed by the verified writer".into(),
            ..session_row
        };
        let view = foreign_store.open_view(scope).await.unwrap();
        foreign_store
            .commit(
                scope,
                &lease,
                Some(view.cursor()),
                vec![WriteOp::Put {
                    key: StoreKey::Meta.encode(),
                    value: crate::store::records::SESSION
                        .encode(&updated)
                        .unwrap()
                        .into(),
                    blobs: Vec::new(),
                }],
            )
            .await
            .unwrap();
        assert_ne!(
            runtime.state.clone().kernel.session(session).unwrap().title,
            updated.title
        );
        tokio::time::timeout(Duration::from_secs(25), async {
            loop {
                match foreign_store.lease_time(&lease).await {
                    Ok(now) => {
                        tokio::time::sleep(Duration::from_millis(
                            lease
                                .expires_hlc
                                .physical_ms
                                .saturating_sub(now.physical_ms)
                                .max(10),
                        ))
                        .await;
                    }
                    Err(StoreError::EpochFenced(FenceState::NoLease {
                        observed_epoch: Some(epoch),
                    })) if epoch == lease.epoch => break,
                    result => panic!("foreign lease expiry did not verify: {result:?}"),
                }
            }
        })
        .await
        .expect("foreign lease did not expire");
        let recovered = runtime
            .recover_session_writer(&human, session)
            .await
            .unwrap();
        assert!(matches!(
            recovered,
            octoii_protocol::rpc::SessionHealthView::Healthy { lease_gen } if lease_gen > lease.epoch
        ));
        assert_eq!(
            runtime.state.clone().kernel.session(session),
            Some(&updated).cloned()
        );
        return;
    }
    origin_store.write_session(&session_row).await.unwrap();
    let mut origin_runtime =
        ProcManager::open_with_store(&origin, origin_socket.clone(), None, origin_store)
            .await
            .unwrap();

    let receiver_store = StoreActor::open_with_hub_route(&receiver, Box::new(route))
        .await
        .unwrap();
    let mut receiver_runtime = ProcManager::open_with_store(
        &receiver,
        receiver.directory().join(octoii_protocol::rpc::SOCKET_NAME),
        None,
        receiver_store,
    )
    .await
    .unwrap();
    register(&receiver_runtime, receiver_workspace.clone(), workspace).await;
    crate::peer_mesh::transport::grants::grant_exec_peer(
        &receiver,
        origin_id,
        origin.agreement_key(),
        ExecPeerGrant {
            workspace,
            generation: 1,
            ceiling: AccessMode::Full,
        },
    )
    .unwrap();
    crate::peer_mesh::transport::grants::grant_exec_peer(
        &origin,
        receiver_id,
        receiver.agreement_key(),
        ExecPeerGrant {
            workspace,
            generation: 1,
            ceiling: AccessMode::ReadOnly,
        },
    )
    .unwrap();
    let inbound = ExecEndpoint::bind(&receiver, vec![]).await.unwrap();
    let outbound = ExecEndpoint::bind(&origin, vec![]).await.unwrap();
    origin_runtime
        .install_exec_endpoint(outbound.clone())
        .await
        .unwrap();
    let mut advertised = inbound.default_profile();
    advertised.name = "vps".into();
    let contact = inbound
        .signed_contact(advertised, None, origin.clock().now_ms())
        .unwrap();
    assert!(!contact.endpoints.is_empty());
    origin_runtime
        .accept_host_contact(receiver_id, contact)
        .await
        .unwrap();
    receiver_runtime
        .install_exec_endpoint(inbound.clone())
        .await
        .unwrap();
    let mut origin_contact = outbound.default_profile();
    origin_contact.name = "artifact-origin".into();
    let origin_contact = outbound
        .signed_contact(origin_contact, None, origin.clock().now_ms())
        .unwrap();
    receiver_runtime
        .accept_host_contact(origin_id, origin_contact)
        .await
        .unwrap();
    let origin_runtime = Rc::new(origin_runtime);
    let receiver_runtime = Rc::new(receiver_runtime);
    if journey == ExecJourney::RemoteExit {
        Box::pin(crate::exec::artifacts::tests::verified_peer_transfer(
            &origin_runtime,
            &receiver_runtime,
            &outbound,
            session,
        ))
        .await;
    }
    let listener = tokio::task::spawn_local({
        let inbound = inbound.clone();
        let receiver_runtime = receiver_runtime.clone();
        async move {
            let mut peers = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    connection = inbound.accept() => {
                        let Ok(connection) = connection else { break };
                        let runtime = receiver_runtime.clone();
                        peers.spawn_local(async move { runtime.receive_exec(connection).await });
                    }
                    Some(_) = peers.join_next() => {}
                }
            }
        }
    });

    if journey == ExecJourney::DirtyWorktree {
        Box::pin(verify_dirty_worktree(
            &origin_runtime,
            &receiver_runtime,
            session,
            &origin_workspace,
            &receiver_workspace,
        ))
        .await;
        outbound.close().await;
        inbound.close().await;
        listener.abort();
        return;
    }

    let SyscallReply::Spawned(proc) = call(
        &origin_runtime,
        Syscall::SpawnRemote(octoii_protocol::syscall::RemoteSpawnRequest {
            session,
            executor: ProcHost::Name("vps".into()),
            checkout: receiver_workspace.clone(),
            name: Some("receiver".into()),
            initial_pty_size: None,
            isolation: ProcIsolation::Shared,
            sync_dirty: false,
            command: vec![
                "/bin/sh".into(),
                "-c".into(),
                "printf remote-out; printf remote-err >&2; while [ ! -f finish ]; do /bin/sleep 0.05; done; exit 37".into(),
            ],
        }),
    )
    .await
    else {
        panic!("expected an issuer-owned remote Proc")
    };
    assert_eq!(proc.host, receiver_id);
    assert_eq!(proc.state, ProcState::Running);
    let target: ProcRef = "vps/receiver".parse().unwrap();
    assert_eq!(
        proc.instance(),
        get(&origin_runtime, target.clone()).await.instance()
    );
    let SyscallReply::Pipe(read) = call(
        &origin_runtime,
        Syscall::Read {
            target: target.clone(),
            since: Some(0),
            history_lines: 0,
        },
    )
    .await
    else {
        panic!("expected authenticated pipe output");
    };
    assert_eq!(read.stdout.bytes, b"remote-out");
    assert_eq!(read.stderr.bytes, b"remote-err");
    outbound.close().await;
    origin_runtime.store.shutdown().await.unwrap();
    drop(origin_runtime);

    // This second pack is a read probe. It never obtains or renews the lease.
    let probe_root = root.path().join("probe");
    fs::create_dir(&probe_root).unwrap();
    let origin_seed = origin.device_signer().to_bytes();
    let origin_secret = profile_recipient_seed(&origin);
    let native = load_pack_library(&std::env::current_exe().unwrap()).unwrap();
    let (_probe_engine, probe) = open_device(
        &native,
        &probe_root,
        scope,
        VolumeReadAccess {
            volume,
            authority: authority.0,
            trusted_roster: roster.id().unwrap().0,
            device: origin_id.0,
            recipient_seed: &origin_secret,
            rosters: &[roster_wire],
            envelopes: &[origin_envelope],
            strict: false,
        },
        &origin_seed,
        Loopback::connect(address, None).unwrap(),
    );
    let view = probe.open_view(volume).await.unwrap();
    assert!(view.read_inbox_pending(4).await.unwrap().is_empty());
    fs::write(receiver_workspace.join("finish"), []).unwrap();

    let signed_exit = loop {
        receiver_runtime.tick().await;
        let view = probe.open_view(volume).await.unwrap();
        let authoritative: ProcRecord = crate::store::records::PROC
            .decode(
                &view
                    .get(&StoreKey::Proc(proc.id.0).encode())
                    .await
                    .unwrap()
                    .unwrap(),
            )
            .unwrap();
        assert_eq!(authoritative.state, ProcState::Running);
        let heads = view.read_inbox_pending(4).await.unwrap();
        if let Some(batch) = heads.first() {
            assert_eq!(batch.writer.0, receiver_id.0);
            let [entry] = batch.entries.as_slice() else {
                panic!("expected exactly one exit intention")
            };
            break ExecExit::verify(&entry.payload, receiver_id).unwrap();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert_eq!(signed_exit.target.instance, proc.instance());
    assert_eq!(signed_exit.target.volume, volume.0);
    assert_eq!(signed_exit.authority.writer, origin_id);
    assert_eq!(signed_exit.code, Some(37));

    let store = StoreActor::open_with_hub_route(&origin, Box::new(route))
        .await
        .unwrap();
    let mut restarted = ProcManager::open_with_store(&origin, origin_socket, None, store)
        .await
        .unwrap();
    assert_eq!(
        get(&restarted, target.clone()).await.state,
        ProcState::Running
    );
    let (reply, ()) = tokio::join!(
        call(
            &restarted,
            Syscall::Wait {
                targets: vec![target],
                mode: WaitMode::All,
                timeout_ms: Some(5_000),
            }
        ),
        restarted.tick(),
    );
    let SyscallReply::Waited(waited) = reply else {
        panic!("expected remote wait outcome");
    };
    assert_eq!(waited.processes[0].instance(), proc.instance());
    assert_eq!(
        waited.processes[0].state,
        ProcState::Exited { code: Some(37) }
    );
    assert!(
        probe
            .open_view(volume)
            .await
            .unwrap()
            .read_inbox_pending(4)
            .await
            .unwrap()
            .is_empty()
    );
    let outbound = ExecEndpoint::bind(&origin, vec![]).await.unwrap();
    restarted
        .install_exec_endpoint(outbound.clone())
        .await
        .unwrap();
    let restarted = Rc::new(restarted);
    let commands = restarted.start_tool_commands().await.unwrap();
    verify_pipe_and_pty_stop(&restarted, session, &receiver_workspace).await;
    Box::pin(verify_dirty_worktree(
        &restarted,
        &receiver_runtime,
        session,
        &origin_workspace,
        &receiver_workspace,
    ))
    .await;
    super::remote_terminal::exercise(
        &restarted,
        &origin,
        &receiver,
        session,
        workspace,
        &receiver_workspace,
    )
    .await;
    commands.close().await.unwrap();
    outbound.close().await;
    inbound.close().await;
    listener.abort();
}

fn git_fixture(root: &Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

async fn verify_dirty_worktree(
    origin: &ProcManager,
    receiver: &ProcManager,
    session: SessionId,
    origin_workspace: &Path,
    receiver_workspace: &Path,
) {
    let sibling = receiver_workspace
        .parent()
        .unwrap()
        .join("outside-receiver.txt");
    let outside_write = sibling.with_extension("write");
    fs::write(&sibling, "synthetic private fixture\n").unwrap();
    fs::write(origin_workspace.join("task.txt"), "origin dirty\n").unwrap();
    fs::write(origin_workspace.join("added.txt"), "staged input\n").unwrap();
    git_fixture(origin_workspace, &["add", "--", "added.txt"]);
    let SyscallReply::Spawned(proc) = call(origin, Syscall::SpawnRemote(octoii_protocol::syscall::RemoteSpawnRequest {
        session,
        executor: ProcHost::Name("vps".into()),
        checkout: receiver_workspace.to_owned(),
        name: Some("dirty-worktree".into()),
        command: vec![
            "/bin/sh".into(), "-c".into(),
            "test \"$(/bin/cat task.txt)\" = 'origin dirty' && test \"$(/bin/cat added.txt)\" = 'staged input' || exit 17; if /bin/cat \"$1\" || /bin/cat \"$2\" || (printf forbidden > \"$3\"); then exit 18; fi; printf 'remote edit\\n' >> task.txt".into(),
            "workspace-test".into(), sibling.to_string_lossy().into_owned(),
            receiver_workspace.join("task.txt").to_string_lossy().into_owned(),
            outside_write.to_string_lossy().into_owned(),
        ],
        initial_pty_size: None,
        isolation: ProcIsolation::Worktree { base_ref: None },
        sync_dirty: true,
    })).await else { panic!("expected remote Worktree Proc") };
    let target: ProcRef = "vps/dirty-worktree".parse().unwrap();
    let exited = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            receiver.tick().await;
            origin.tick().await;
            let record = get(origin, target.clone()).await;
            if record.state.is_terminal() {
                break record;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("remote Worktree exit must reach origin");
    assert_eq!(exited.instance(), proc.instance());
    assert_eq!(exited.state, ProcState::Exited { code: Some(0) });
    let SyscallReply::WorktreeDiff(diff) = call(origin, Syscall::ReadWorktreeDiff { target }).await
    else {
        panic!("expected an authenticated Worktree diff")
    };
    assert!(
        diff.patch.contains("-base\n+origin dirty\n+remote edit\n"),
        "{diff:?}"
    );
    assert!(diff.patch.contains("+staged input\n"));
    assert_eq!(
        fs::read_to_string(origin_workspace.join("task.txt")).unwrap(),
        "origin dirty\n"
    );
    assert_eq!(
        fs::read_to_string(receiver_workspace.join("task.txt")).unwrap(),
        "base\n"
    );
    assert!(!receiver_workspace.join("added.txt").exists());
    assert_eq!(
        fs::read_to_string(sibling).unwrap(),
        "synthetic private fixture\n"
    );
    assert!(!outside_write.exists());
}

async fn verify_pipe_and_pty_stop(runtime: &ProcManager, session: SessionId, checkout: &Path) {
    let mut commands = Vec::new();
    for (name, initial_pty_size) in [
        ("stop-pipe", None),
        ("stop-pty", Some(PtySize { rows: 24, cols: 80 })),
    ] {
        let command = if initial_pty_size.is_some() {
            vec![
                "/bin/sh".into(),
                "-c".into(),
                "while [ ! -f keep-pty ]; do /bin/sleep 0.05; done; printf surviving > still-running; /bin/sleep 60".into(),
            ]
        } else {
            vec!["/bin/sleep".into(), "60".into()]
        };
        let SyscallReply::Spawned(proc) = call(
            runtime,
            Syscall::SpawnRemote(octoii_protocol::syscall::RemoteSpawnRequest {
                session,
                executor: ProcHost::Name("vps".into()),
                checkout: checkout.to_owned(),
                name: Some(name.into()),
                initial_pty_size,
                isolation: ProcIsolation::Shared,
                sync_dirty: false,
                command,
            }),
        )
        .await
        else {
            panic!("expected remote command")
        };
        assert_eq!(proc.state, ProcState::Running);
        commands.push((
            format!("vps/{name}").parse::<ProcRef>().unwrap(),
            proc.instance(),
        ));
    }
    for (target, instance) in &commands {
        let read = call(
            runtime,
            Syscall::Read {
                target: target.clone(),
                since: None,
                history_lines: 0,
            },
        )
        .await;
        if *instance == commands[0].1 {
            assert!(matches!(read, SyscallReply::Pipe(_)));
        } else {
            assert!(matches!(read, SyscallReply::Terminal(_)));
            assert!(matches!(
                call(
                    runtime,
                    Syscall::Send {
                        target: octoii_core::ProcTarget::Ref(target.clone()),
                        text: "test input".into(),
                        artifacts: Vec::new(),
                        fresh: false,
                        wait: false,
                    }
                )
                .await,
                SyscallReply::Sent(octoii_core::SendReceipt::Written)
            ));
        }
        let stop = || {
            call(
                runtime,
                Syscall::Stop {
                    target: target.clone(),
                    cascade: octoii_core::Cascade::No,
                },
            )
        };
        let SyscallReply::Stopped(stopped) = stop().await else {
            panic!("expected a stop receipt")
        };
        assert_eq!(stopped, [*instance]);
        assert_eq!(
            get(runtime, target.clone()).await.state,
            ProcState::Exited { code: None }
        );
        let SyscallReply::Stopped(again) = stop().await else {
            panic!("expected terminal retry state")
        };
        assert!(again.is_empty());
        if *instance == commands[0].1 {
            assert_eq!(
                get(runtime, commands[1].0.clone()).await.state,
                ProcState::Running
            );
            fs::write(checkout.join("keep-pty"), []).unwrap();
            tokio::time::timeout(Duration::from_secs(3), async {
                while fs::read(checkout.join("still-running")).as_deref().ok() != Some(b"surviving")
                {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .expect("stopping the pipe must leave the remote PTY process running");
        }
    }
}

async fn register(runtime: &ProcManager, path: PathBuf, id: WorkspaceId) {
    let SyscallReply::Workspace(workspace) =
        call(runtime, Syscall::WorkspaceRegister { path, id: Some(id) }).await
    else {
        panic!("expected explicit workspace registration");
    };
    assert_eq!(workspace.id, id);
    assert_eq!(workspace.generation, 1);
}

async fn get(runtime: &ProcManager, target: ProcRef) -> ProcRecord {
    let SyscallReply::Process(proc) = call(runtime, Syscall::Get { target }).await else {
        panic!("expected exact host-qualified Proc");
    };
    proc
}

async fn call(runtime: &ProcManager, syscall: Syscall) -> SyscallReply {
    Box::pin(runtime.call(&CallerPrincipal::human_root(), syscall))
        .await
        .unwrap()
}
