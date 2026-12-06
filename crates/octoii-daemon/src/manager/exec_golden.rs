use octoii_runtime::profile::AUTHORITY_FILE;
use std::fs;

use ed25519_dalek::SigningKey;
use octoii_client::scoped_reader::PROFILE_DIR;
use octoii_core::{AccessMode, ProcHost};
use octoii_e2ee::{
    DeviceRoster, KeyEnvelope, Permission, RosterDevice, ScopeId, ScopeKey, ScopeKeyMode,
};
use octoii_runtime::{ExecPeerGrant, ExecReplicaGrant};
use octoii_storage::{
    HostId as StoreHostId, ReadView, StoreKey, Volume, VolumeReader,
    native::{VolumeReadAccess, load_pack_library},
};

use crate::{
    exec_peer::{ExecEndpoint, set_route},
    exec_protocol::ExecExit,
    manager::test_hub::{Loopback, open_device, profile_pair, profile_recipient_seed, serve_hub},
    state::{HubTransport, files},
};

use super::*;

#[tokio::test]
#[ignore = "requires OCTOII_SIPHON_LOCK and SIPHON_HUB_TEST_BINARY"]
async fn authenticated_remote_exit_converges_after_origin_restart() {
    tokio::task::LocalSet::new()
        .run_until(tokio::time::timeout(
            Duration::from_secs(45),
            Box::pin(exec_journey()),
        ))
        .await
        .expect("remote exec journey timed out");
}

async fn exec_journey() {
    let root = tempfile::tempdir().unwrap();
    let origin = crate::LocalProfile::init(&root.path().join("origin"))
        .await
        .unwrap();
    let receiver = crate::LocalProfile::init(&root.path().join("receiver"))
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
    let workspace = WorkspaceId([44; 16]);
    let session = SessionId([45; 16]);
    let scope = Volume::Session(session.0);
    let authority = StoreHostId(origin.authority_id().to_ed25519_bytes());
    let volume = scope.id(authority);
    let [authority_seed, _] = profile_pair(&origin, AUTHORITY_FILE);
    let authority_key = SigningKey::from_bytes(&authority_seed);
    let origin_public = origin.exec_agreement_key();
    let receiver_public = receiver.exec_agreement_key();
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
    let receiver_grant = ExecReplicaGrant {
        session,
        authority: hex::encode(authority.0),
        rosters: vec![hex::encode(&roster_wire)],
        envelopes: vec![hex::encode(envelope(&receiver_public))],
    };
    files::publish(
        &receiver_private.join("exec-replicas.json"),
        &serde_json::to_vec(&[receiver_grant]).unwrap(),
    )
    .unwrap();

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

    let mut origin_store = StateStore::open_with_hub_route(&origin, Box::new(route))
        .await
        .unwrap();
    let origin_socket = origin.directory().join(octoii_client::rpc::SOCKET_NAME);
    let registration =
        ProcManager::open_with_store(&origin, origin_socket.clone(), None, origin_store)
            .await
            .unwrap();
    register(&registration, origin_workspace, workspace).await;
    drop(registration);
    origin_store = StateStore::open_with_hub_route(&origin, Box::new(route))
        .await
        .unwrap();
    origin_store
        .write_session(&SessionRecord {
            id: session,
            workspace,
            title: "Remote exec fixture".into(),
            created_ms: origin.clock().now_ms(),
        })
        .await
        .unwrap();
    let mut origin_runtime =
        ProcManager::open_with_store(&origin, origin_socket.clone(), None, origin_store)
            .await
            .unwrap();

    let receiver_store = StateStore::open_with_hub_route(&receiver, Box::new(route))
        .await
        .unwrap();
    let receiver_runtime = Rc::new(
        ProcManager::open_with_store(
            &receiver,
            receiver.directory().join(octoii_client::rpc::SOCKET_NAME),
            None,
            receiver_store,
        )
        .await
        .unwrap(),
    );
    register(&receiver_runtime, receiver_workspace.clone(), workspace).await;
    receiver
        .grant_exec_peer(
            origin_id,
            origin.exec_agreement_key(),
            ExecPeerGrant {
                workspace,
                generation: 1,
                ceiling: AccessMode::Full,
            },
        )
        .unwrap();
    let inbound = ExecEndpoint::bind(&receiver, vec![]).await.unwrap();
    let contact = root.path().join("receiver.addr.json");
    let contact_data = inbound.address();
    assert!(
        !contact_data.direct.is_empty(),
        "the receiver must expose a real UDP contact"
    );
    fs::write(&contact, serde_json::to_vec(&contact_data).unwrap()).unwrap();
    set_route(&origin, receiver_id, &contact, Some("vps")).unwrap();
    let outbound = ExecEndpoint::bind(&origin, vec![]).await.unwrap();
    origin_runtime.install_exec_endpoint(outbound.clone());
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

    let SyscallReply::Spawned(proc) = call(
        &origin_runtime,
        Syscall::SpawnRemote(octoii_core::RemoteSpawnRequest {
            session,
            executor: ProcHost::Name("vps".into()),
            checkout: receiver_workspace.clone(),
            name: Some("receiver".into()),
            initial_pty_size: None,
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
    drop(origin_runtime);

    // This second pack is a read probe. It never obtains or renews the lease.
    let probe_root = root.path().join("probe");
    fs::create_dir(&probe_root).unwrap();
    let origin_seed = origin.exec_device_signer().to_bytes();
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
        let authoritative: ProcRecord = crate::state::decode(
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

    let store = StateStore::open_with_hub_route(&origin, Box::new(route))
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
    restarted.install_exec_endpoint(outbound.clone());
    verify_pipe_and_pty_stop(&restarted, session, &receiver_workspace).await;
    super::remote_terminal_golden::exercise(
        &restarted,
        &origin,
        &receiver,
        session,
        workspace,
        &receiver_workspace,
    )
    .await;
    outbound.close().await;
    inbound.close().await;
    listener.abort();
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
            Syscall::SpawnRemote(octoii_core::RemoteSpawnRequest {
                session,
                executor: ProcHost::Name("vps".into()),
                checkout: checkout.to_owned(),
                name: Some(name.into()),
                initial_pty_size,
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
        let stop = || Syscall::Stop {
            target: target.clone(),
            cascade: Cascade::No,
        };
        let SyscallReply::Stopped(stopped) = call(runtime, stop()).await else {
            panic!("expected a stop receipt")
        };
        assert_eq!(stopped, [*instance]);
        assert_eq!(
            get(runtime, target.clone()).await.state,
            ProcState::Exited { code: None }
        );
        let SyscallReply::Stopped(again) = call(runtime, stop()).await else {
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
    runtime
        .call(&CallerPrincipal::human_root(), syscall)
        .await
        .unwrap()
}
