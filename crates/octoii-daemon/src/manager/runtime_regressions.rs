use crate::error::DaemonError;
use octoii_core::{
    AccessMode, ProcIsolation,
    schedule::{
        SchedulePolicy, ScheduleReply, ScheduleRequest, ScheduleSpec, ScheduleTarget, Trigger,
    },
};
use octoii_storage::{FenceState, HlcTimestamp, StoreError};
use tokio::sync::oneshot;

use super::*;

async fn runtime() -> (
    tempfile::TempDir,
    tempfile::TempDir,
    Rc<ProcManager>,
    WorkspaceId,
) {
    let profile_dir = tempfile::tempdir().unwrap();
    let workspace_dir = tempfile::tempdir().unwrap();
    let profile = crate::LocalProfile::init(profile_dir.path()).await.unwrap();
    let runtime = Rc::new(
        ProcManager::open(&profile, profile_dir.path().join("fixture.sock"), None)
            .await
            .unwrap(),
    );
    let SyscallReply::Workspace(workspace) = call(
        &runtime,
        Syscall::WorkspaceRegister {
            path: workspace_dir.path().to_owned(),
            id: None,
        },
    )
    .await
    .unwrap() else {
        panic!("expected Workspace")
    };
    (profile_dir, workspace_dir, runtime, workspace.id)
}

async fn call(runtime: &ProcManager, syscall: Syscall) -> Result<SyscallReply> {
    runtime.call(&CallerPrincipal::human_root(), syscall).await
}

async fn new_session(runtime: &ProcManager, workspace: WorkspaceId, title: &str) -> SessionId {
    let SyscallReply::Session(session) = call(
        runtime,
        Syscall::SessionCreate {
            workspace,
            title: title.into(),
        },
    )
    .await
    .unwrap() else {
        panic!("expected Session")
    };
    session.id
}

fn builtin() -> SpawnRequest {
    SpawnRequest {
        kind: ProcKind::Agent,
        driver: DriverKind::Builtin,
        access_mode: AccessMode::Full,
        ..Default::default()
    }
}

async fn fixture_server(
    runtime: &Rc<ProcManager>,
) -> (
    octoii_client::rpc::OctoiiClient,
    tokio::task::JoinHandle<()>,
) {
    let listener = crate::ipc::LocalListener::bind(runtime.socket.clone())
        .await
        .unwrap();
    let window = Rc::new(
        crate::rpc::window::WindowService::open(
            runtime.socket.parent().unwrap().to_owned(),
            runtime.clone(),
        )
        .unwrap(),
    );
    let client = octoii_client::rpc::OctoiiClient::new(
        runtime.socket.clone(),
        RpcCredential::Host(*runtime.host_secret.as_bytes()),
    );
    let runtime = runtime.clone();
    let server = tokio::task::spawn_local(async move {
        let (_live, closing) = watch::channel(());
        let mut clients = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                connection = listener.accept() => {
                    clients.spawn_local(crate::rpc::dispatch::connection(
                        connection.unwrap(), runtime.clone(), window.clone(), closing.clone(),
                    ));
                }
                Some(result) = clients.join_next() => {
                    result.unwrap().unwrap();
                }
            }
        }
    });
    (client, server)
}

async fn assert_list_latency(runtime: &Rc<ProcManager>) {
    const SAMPLES: usize = 100;
    let (client, server) = fixture_server(runtime).await;
    let mut samples = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let start = std::time::Instant::now();
        tokio::time::timeout(
            Duration::from_millis(500),
            client.call_syscall(Syscall::List { session: None }),
        )
        .await
        .expect("List RPC waited for unrelated work")
        .unwrap();
        samples.push(start.elapsed());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    server.abort();
    samples.sort_unstable();
    assert!(
        samples[98] < Duration::from_millis(50),
        "List RPC p99 was {:?}",
        samples[98]
    );
}

#[test]
fn slow_worktree_does_not_block_rpc_and_stopped_start_is_cleaned_up() {
    super::test_hub::run_native_fixture(|| async {
        let (profile, work, runtime, workspace) = runtime().await;
        let session = new_session(&runtime, workspace, "Worktree latency").await;
        for args in [
            &["init", "--quiet"][..],
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--allow-empty",
                "--quiet",
                "-m",
                "base",
            ][..],
        ] {
            assert!(
                worktrees::git(work.path(), args)
                    .status()
                    .await
                    .unwrap()
                    .success()
            );
        }
        let (started, slow) = oneshot::channel();
        let worktrees = runtime.state.lock().await.worktrees.clone();
        worktrees.lock().await.slow_create = Some((started, Duration::from_secs(2)));
        let caller = runtime.clone();
        let waiting = tokio::task::spawn_local(async move {
            call(
                &caller,
                Syscall::Spawn {
                    session,
                    spec: SpawnRequest {
                        isolation: ProcIsolation::Worktree { base_ref: None },
                        ..builtin()
                    },
                },
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(1), slow)
            .await
            .unwrap()
            .unwrap();
        assert_list_latency(&runtime).await;
        let pending = {
            let state = runtime.state.lock().await;
            let proc = state.kernel.processes().next().unwrap();
            assert_eq!(proc.state, ProcState::Starting);
            proc.instance()
        };
        let target = ProcRef::local(pending.proc_id.to_string());
        call(
            &runtime,
            Syscall::Stop {
                target: target.clone(),
                cascade: Cascade::No,
            },
        )
        .await
        .unwrap();
        waiting.abort();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let state = runtime.state.lock().await;
                if state.kernel.proc(pending).unwrap().state.is_terminal() {
                    assert!(!state.structured.contains_key(&pending));
                    break;
                }
                drop(state);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("detached start did not settle");
        assert!(!worktrees.lock().await.contains(pending));
        let entries = std::fs::read_dir(profile.path().join("proc.v1/worktrees"))
            .unwrap()
            .collect::<std::io::Result<Vec<_>>>()
            .unwrap();
        assert!(entries.is_empty(), "{entries:?}");
    });
}

#[test]
fn scheduled_quickjs_worker_does_not_block_rpc() {
    super::test_hub::run_native_fixture(|| async {
        let (_profile, _work, runtime, workspace) = runtime().await;
        let session = new_session(&runtime, workspace, "QuickJS latency").await;
        let SyscallReply::Schedule(ScheduleReply::Item(schedule)) = call(
            &runtime,
            Syscall::Schedule {
                request: ScheduleRequest::Create {
                    schedule: ScheduleSpec {
                        session,
                        title: "Slow VM fixture".into(),
                        host: None,
                        trigger: Trigger::Once {
                            at_ms: runtime.now() + 60_000,
                        },
                        target: ScheduleTarget::Script {
                            source: "return 42;".into(),
                        },
                        policy: SchedulePolicy::default(),
                    },
                },
            },
        )
        .await
        .unwrap() else {
            panic!("expected Schedule")
        };
        let (started, slow) = oneshot::channel();
        runtime.state.lock().await.schedule_vm_delay = Some((started, Duration::from_secs(2)));
        let caller = runtime.clone();
        let running = tokio::task::spawn_local(async move {
            call(
                &caller,
                Syscall::Schedule {
                    request: ScheduleRequest::Run {
                        session,
                        id: schedule.schedule.id,
                    },
                },
            )
            .await
        });
        tokio::time::timeout(Duration::from_secs(1), slow)
            .await
            .unwrap()
            .unwrap();
        assert_list_latency(&runtime).await;
        assert!(!running.is_finished());
        let SyscallReply::Schedule(ScheduleReply::Item(item)) = running.await.unwrap().unwrap()
        else {
            panic!("expected Schedule run");
        };
        assert_eq!(
            item.recent[0].status,
            octoii_core::schedule::ScheduleRunStatus::Done
        );
    });
}

#[test]
fn transient_commit_recovers_its_session_and_fence_loss_stays_local() {
    super::test_hub::run_native_fixture(|| async {
        let (_profile, _work, runtime, workspace) = runtime().await;
        let impaired = new_session(&runtime, workspace, "Impaired").await;
        let healthy = new_session(&runtime, workspace, "Healthy").await;
        let (client, server) = fixture_server(&runtime).await;
        let mut feed = client.observe_session_health(impaired).await.unwrap();
        assert!(matches!(
            feed.next_frame().await.unwrap().unwrap().health,
            octoii_protocol::rpc::SessionHealthView::Healthy { .. }
        ));
        *runtime
            .state
            .lock()
            .await
            .store
            .proc_write_fault
            .borrow_mut() = Some((
            impaired,
            StoreError::Transient {
                detail: "commit acknowledgment lost".into(),
            },
            true,
        ));
        assert!(matches!(
            call(
                &runtime,
                Syscall::Spawn {
                    session: impaired,
                    spec: builtin()
                }
            )
            .await,
            Err(DaemonError::Store(StoreError::Transient { .. }))
        ));
        assert!(
            runtime
                .state
                .lock()
                .await
                .session_health
                .is_degraded(impaired)
        );
        let update = feed.next_frame().await.unwrap().unwrap();
        assert_eq!(update.session, impaired);
        assert!(matches!(
            update.health,
            octoii_protocol::rpc::SessionHealthView::Degraded { attempts: 0, .. }
        ));
        call(
            &runtime,
            Syscall::Spawn {
                session: healthy,
                spec: builtin(),
            },
        )
        .await
        .unwrap();
        runtime.clock.account_for_suspend(Duration::from_secs(2));
        runtime.tick().await;
        assert!(matches!(
            feed.next_frame().await.unwrap().unwrap().health,
            octoii_protocol::rpc::SessionHealthView::Healthy { .. }
        ));

        {
            let state = runtime.state.lock().await;
            assert!(!state.session_health.is_degraded(impaired));
            let abandoned = state
                .kernel
                .processes()
                .find(|proc| proc.session_id == impaired)
                .unwrap();
            assert!(matches!(abandoned.state, ProcState::Failed { .. }));
            assert!(!state.structured.contains_key(&abandoned.instance()));
        }
        call(
            &runtime,
            Syscall::Spawn {
                session: impaired,
                spec: builtin(),
            },
        )
        .await
        .unwrap();

        *runtime
            .state
            .lock()
            .await
            .store
            .proc_write_fault
            .borrow_mut() = Some((
            impaired,
            StoreError::EpochFenced(FenceState::Held {
                holder: octoii_storage::HostId([4; 32]),
                epoch: 800,
                expires_hlc: HlcTimestamp {
                    physical_ms: runtime.now() + 60_000,
                    logical: 0,
                    node_id: 0,
                },
            }),
            false,
        ));
        for _ in 0..2 {
            assert!(matches!(
                call(
                    &runtime,
                    Syscall::Spawn {
                        session: impaired,
                        spec: builtin()
                    }
                )
                .await,
                Err(DaemonError::Store(StoreError::EpochFenced(_))),
            ));
        }
        assert!(matches!(
            feed.next_frame().await.unwrap().unwrap().health,
            octoii_protocol::rpc::SessionHealthView::FenceLost { .. }
        ));
        let host = runtime.state.lock().await.kernel.host();
        let pointer = octoii_core::ArtifactPointer {
            origin: host,
            digest: [7; 32],
            size: 64,
        };
        let human = CallerPrincipal::human_root();
        let target = octoii_core::browser::BrowserTarget::Url("https://example.test/page".into());
        let capture = |session| {
            runtime.record_host_browser_capture(
                &human,
                octoii_core::browser::BrowserHandle {
                    session,
                    id: [2; 16],
                },
                octoii_core::browser::BrowserOwner::Human,
                &target,
                (1, 1),
                pointer,
            )
        };
        assert!(matches!(
            capture(impaired).await,
            Err(DaemonError::Store(StoreError::EpochFenced(_)))
        ));
        capture(healthy).await.unwrap();
        {
            let state = runtime.state.lock().await;
            assert!(
                state
                    .store
                    .artifact_manifest(impaired, pointer.digest, false)
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(
                state
                    .store
                    .artifact_manifest(healthy, pointer.digest, false)
                    .await
                    .unwrap()
                    .is_some()
            );
        }
        call(&runtime, Syscall::SessionRead { session: impaired })
            .await
            .unwrap();
        call(
            &runtime,
            Syscall::Spawn {
                session: healthy,
                spec: builtin(),
            },
        )
        .await
        .unwrap();
        let wrong = octoii_client::rpc::OctoiiClient::new(
            runtime.socket.clone(),
            RpcCredential::Host([0; 32]),
        );
        assert!(matches!(wrong.observe_session_health(impaired).await,
            Err(octoii_client::rpc::RpcClientError::Remote(error)) if matches!(*error, octoii_protocol::rpc::RpcError::Unauthorized)));
        assert!(matches!(wrong.recover_session_writer(impaired).await,
            Err(octoii_client::rpc::RpcClientError::Remote(error)) if matches!(*error, octoii_protocol::rpc::RpcError::Unauthorized)));
        let restored = client.recover_session_writer(impaired).await.unwrap();
        assert!(matches!(
            restored,
            octoii_protocol::rpc::SessionHealthView::Healthy { .. }
        ));
        assert_eq!(feed.next_frame().await.unwrap().unwrap().health, restored);
        call(
            &runtime,
            Syscall::Spawn {
                session: impaired,
                spec: builtin(),
            },
        )
        .await
        .unwrap();
        server.abort();
    });
}

#[test]
fn wake_activity_follows_committed_local_transitions_during_lock_contention() {
    super::test_hub::run_native_fixture(|| async {
        let (_profile, _work, runtime, workspace) = runtime().await;
        let session = new_session(&runtime, workspace, "Wake count").await;
        let unrelated = new_session(&runtime, workspace, "Unrelated Session").await;
        let SyscallReply::Spawned(proc) = call(
            &runtime,
            Syscall::Spawn {
                session,
                spec: builtin(),
            },
        )
        .await
        .unwrap() else {
            panic!("expected local Proc");
        };
        let instance = proc.instance();
        let now = runtime.now();
        let mut state = runtime.state.lock().await;
        assert!(!runtime.local_working());
        let prior = state.kernel.snapshot();
        let mut next = state.kernel.clone();
        let launch = drivers::prepare(
            None,
            #[cfg(feature = "harnesses")]
            &state.profile_root,
            &CallerPrincipal::human_root(),
            &builtin(),
            None,
            None,
        )
        .unwrap();
        next.complete_start(
            instance,
            DriverAdmission {
                account_authorized: true,
                caps: launch.initial_caps(),
                ..Default::default()
            },
            now,
        )
        .unwrap();
        state.publish(&prior, next).await.unwrap();
        assert!(runtime.state.try_lock().is_err());
        assert!(runtime.local_working());
        let token = ProcToken::from_bytes([42; 32]);
        let claims = state.kernel.proc_claims(instance, now + 60_000).unwrap();
        state.bearers.insert(digest(&token), claims);
        drop(state);
        let (_operator, server) = fixture_server(&runtime).await;
        let reader = octoii_client::rpc::OctoiiClient::new(
            runtime.socket.clone(),
            RpcCredential::Proc(token),
        );
        let mut feed = reader.observe_session_health(session).await.unwrap();
        assert_eq!(feed.next_frame().await.unwrap().unwrap().session, session);
        assert!(matches!(reader.observe_session_health(unrelated).await,
            Err(octoii_client::rpc::RpcClientError::Remote(error)) if matches!(*error, octoii_protocol::rpc::RpcError::Gate(GateError::Unauthorized))));
        assert!(matches!(reader.recover_session_writer(session).await,
            Err(octoii_client::rpc::RpcClientError::Remote(error)) if matches!(*error, octoii_protocol::rpc::RpcError::Gate(GateError::Unauthorized))));
        runtime.clock.account_for_suspend(Duration::from_secs(61));
        assert!(
            matches!(tokio::time::timeout(Duration::from_secs(1), feed.next_frame()).await.unwrap(),
            Err(octoii_client::rpc::RpcClientError::Remote(error)) if matches!(*error, octoii_protocol::rpc::RpcError::Gate(GateError::Expired)))
        );
        let mut state = runtime.state.lock().await;

        state
            .transition(instance, ProcState::Exited { code: Some(0) }, now)
            .await
            .unwrap();
        assert!(!runtime.local_working());
        server.abort();
    });
}

#[test]
fn pending_native_bearer_activates_after_durable_start_or_closes_on_stop() {
    super::test_hub::run_native_fixture(|| async {
        let (_profile, _work, runtime, workspace) = runtime().await;
        let session = new_session(&runtime, workspace, "Pending native bearer").await;
        for should_start in [true, false] {
            let SyscallReply::Spawned(proc) = call(
                &runtime,
                Syscall::Spawn {
                    session,
                    spec: builtin(),
                },
            )
            .await
            .unwrap() else {
                panic!("expected a Starting Proc");
            };
            let instance = proc.instance();
            let token = ProcToken::from_bytes(rand::random());
            let credential = ProcCredentialRecord {
                digest: digest(&token),
                claims: ProcClaims::pty(instance, session, runtime.now() + 60_000),
            };
            runtime
                .state
                .lock()
                .await
                .stage_bearer(&credential)
                .unwrap();
            let process = runtime.clone();
            let auth = tokio::task::spawn_local(async move {
                process.principal(RpcCredential::Proc(token)).await
            });
            tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    let state = runtime.state.lock().await;
                    assert!(!state.bearers.contains_key(&credential.digest));
                    if state.pending_bearers[&credential.digest]
                        .activated
                        .receiver_count()
                        == 1
                    {
                        break;
                    }
                    drop(state);
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
            assert!(!auth.is_finished());

            if should_start {
                let mut state = runtime.state.lock().await;
                assert!(state.activate_bearer(&credential).is_err());
                let old = state.kernel.snapshot();
                let mut next = state.kernel.clone();
                next.complete_start(instance, DriverAdmission::native_pty(), runtime.now())
                    .unwrap();
                state.publish(&old, next).await.unwrap();
                state.activate_bearer(&credential).unwrap();
                drop(state);
                let principal = auth.await.unwrap().unwrap();
                assert_eq!(principal.proc_claims().unwrap().instance, instance);
            } else {
                call(
                    &runtime,
                    Syscall::Stop {
                        target: ProcRef::local(instance.proc_id.to_string()),
                        cascade: Cascade::No,
                    },
                )
                .await
                .unwrap();
                assert!(matches!(
                    auth.await.unwrap(),
                    Err(DaemonError::Unauthorized)
                ));
            }
        }
    });
}
