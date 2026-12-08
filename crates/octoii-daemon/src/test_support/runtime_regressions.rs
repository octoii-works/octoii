use crate::error::DaemonError;
use octoii_core::{
    AccessMode, ProcIsolation,
    schedule::{
        SchedulePolicy, ScheduleReply, ScheduleRequest, ScheduleSpec, ScheduleTarget, Trigger,
    },
};
use octoii_storage::{FenceState, HlcTimestamp, StoreError};
use tokio::sync::oneshot;

use crate::{
    exec::{
        BEARER_ACTIVATION_MS, ExecContext, ProcManager, Result, Start,
        bearers::{self, Lookup as BearerLookup, PendingBearerRegistration},
        digest, drivers,
    },
    store::ProcCredentialRecord,
};
use octoii_core::*;
use octoii_protocol::{
    rpc::RpcCredential,
    syscall::{Syscall, SyscallReply},
};
use std::{rc::Rc, time::Duration};
use tokio::sync::watch;

async fn runtime() -> (
    tempfile::TempDir,
    tempfile::TempDir,
    Rc<ProcManager>,
    WorkspaceId,
    [u8; 32],
) {
    let profile_dir = tempfile::tempdir().unwrap();
    let workspace_dir = tempfile::tempdir().unwrap();
    let profile = crate::test_profile::init(profile_dir.path()).await.unwrap();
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
    let host = crate::test_profile::load_host(&profile).unwrap();
    (profile_dir, workspace_dir, runtime, workspace.id, host)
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
    host: [u8; 32],
) -> (
    octoii_client::client::OctoiiClient,
    tokio::task::JoinHandle<()>,
) {
    let listener = crate::ipc::LocalListener::bind(runtime.socket.clone())
        .await
        .unwrap();
    let client =
        octoii_client::client::OctoiiClient::new(runtime.socket.clone(), RpcCredential::Host(host));
    let runtime = runtime.clone();
    let server = tokio::task::spawn_local(async move {
        let (_live, closing) = watch::channel(());
        let mut clients = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                connection = listener.accept() => {
                    clients.spawn_local(crate::rpc::dispatch::connection(
                        connection.unwrap(), runtime.clone(), closing.clone(),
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

async fn assert_list_latency(runtime: &Rc<ProcManager>, host: [u8; 32]) {
    const SAMPLES: usize = 100;
    let (client, server) = fixture_server(runtime, host).await;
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
fn slow_durable_publication_releases_the_execution_guard() {
    crate::test_support::hub::run_native_fixture(|| async {
        let (_profile, _work, runtime, workspace, host) = runtime().await;
        let session = new_session(&runtime, workspace, "Storage latency").await;
        let (started, admitted) = tokio::sync::oneshot::channel();
        runtime
            .store
            .call(move |store| {
                Box::pin(async move {
                    *store.proc_write_pause.borrow_mut() =
                        Some((session, started, Duration::from_secs(2)));
                    Ok(())
                })
            })
            .await
            .unwrap();
        let waiting = {
            let runtime = runtime.clone();
            tokio::task::spawn_local(async move {
                call(
                    &runtime,
                    Syscall::Spawn {
                        session,
                        spec: builtin(),
                    },
                )
                .await
            })
        };
        tokio::time::timeout(Duration::from_secs(5), admitted)
            .await
            .unwrap()
            .unwrap();
        assert!(
            runtime.kernel.processes().next().is_none(),
            "unacknowledged Proc became visible"
        );
        assert!(runtime.kernel.publication_pending(session));
        assert_list_latency(&runtime, host).await;
        tokio::time::timeout(Duration::from_secs(8), waiting)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(!runtime.kernel.publication_pending(session));
    });
}

#[test]
fn slow_worktree_does_not_block_rpc_and_stopped_start_is_cleaned_up() {
    assert_stopped_worktree_start(false);
}

#[test]
fn stopped_worktree_start_settles_when_cleanup_overlaps_the_stop_publication() {
    assert_stopped_worktree_start(true);
}

fn assert_stopped_worktree_start(overlap: bool) {
    crate::test_support::hub::run_native_fixture(move || async move {
        let (profile, work, runtime, workspace, host) = runtime().await;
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
                crate::worktree::git(work.path(), args)
                    .status()
                    .await
                    .unwrap()
                    .success()
            );
        }
        let (started, slow) = oneshot::channel();
        let worktrees = runtime.state.clone().worktrees.clone();
        worktrees
            .inject_slow_create(started, Duration::from_secs(2))
            .await
            .unwrap();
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
        let pending = runtime.kernel.processes().next().unwrap().instance();
        let created = overlap.then(|| {
            let worktrees = worktrees.clone();
            tokio::task::spawn_local(async move { worktrees.contains(pending).await })
        });
        assert_list_latency(&runtime, host).await;
        assert_eq!(
            runtime.kernel.proc(pending).unwrap().state,
            ProcState::Starting
        );
        let target = ProcRef::local(pending.proc_id.to_string());
        let stop = call(
            &runtime,
            Syscall::Stop {
                target,
                cascade: Cascade::No,
            },
        );
        let stopped = if let Some(created) = created {
            let (started, held) = oneshot::channel();
            let (release, released) = oneshot::channel();
            let store = runtime.store.clone();
            let owner = tokio::task::spawn_local(async move {
                store
                    .call(move |_| {
                        Box::pin(async move {
                            let _ = started.send(());
                            let _ = released.await;
                            Ok(())
                        })
                    })
                    .await
            });
            tokio::time::timeout(Duration::from_secs(5), held)
                .await
                .unwrap()
                .unwrap();
            let (stopped, ()) = tokio::join!(stop, async {
                // Bound fixture preparation while persistence is held. The
                // terminal outcome still has five seconds after release.
                tokio::time::timeout(Duration::from_secs(15), async {
                    while !runtime.kernel.publication_pending(session) {
                        tokio::task::yield_now().await;
                    }
                    // The first query was queued behind creation and before
                    // Stop. Keep the Store owner held until cleanup finishes.
                    assert!(created.await.unwrap().unwrap());
                    while worktrees.contains(pending).await.unwrap() {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("detached Worktree cleanup was not completed");
                release.send(()).unwrap();
                owner.await.unwrap().unwrap();
            });
            stopped
        } else {
            stop.await
        }
        .unwrap();
        waiting.abort();
        let settled = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let state = runtime.state.clone();
                if state.kernel.proc(pending).unwrap().state.is_terminal() {
                    assert!(!state.executions.driver(pending, |driver| driver.is_some()));
                    break;
                }
                drop(state);
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        if settled.is_err() {
            let state = runtime.state.clone();
            let outcome = state.local_outcomes.get(&pending);
            panic!(
                "detached start did not settle: stop={stopped:?}, state={:?}, stopping={}, publication_pending={}, writer={:?}, outcome={:?}",
                state.kernel.proc(pending).unwrap().state,
                state.kernel.is_stopping(pending),
                state.kernel.publication_pending(session),
                state.session_health.check(session),
                outcome.map(|outcome| (outcome.status, outcome.reconcile)),
            );
        }
        if overlap {
            let stored = runtime
                .store
                .load_kernel(runtime.kernel.host())
                .await
                .unwrap();
            assert!(matches!(
                stored.proc(pending).unwrap().state,
                ProcState::Failed { .. }
            ));
            assert!(!stored.is_stopping(pending));
            assert!(!runtime.state.local_outcomes.contains_key(&pending));
        }
        assert!(!worktrees.contains(pending).await.unwrap());
        let entries = std::fs::read_dir(profile.path().join("proc.v1/worktrees"))
            .unwrap()
            .collect::<std::io::Result<Vec<_>>>()
            .unwrap();
        assert!(entries.is_empty(), "{entries:?}");
    });
}

#[test]
fn scheduled_quickjs_worker_does_not_block_rpc() {
    crate::test_support::hub::run_native_fixture(|| async {
        let (_profile, _work, runtime, workspace, host) = runtime().await;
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
        runtime
            .state
            .clone()
            .automation
            .schedule_vm_delay
            .replace(Some((started, Duration::from_secs(2))));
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
        assert_list_latency(&runtime, host).await;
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
    crate::test_support::hub::run_native_fixture(|| async {
        let (_profile, _work, runtime, workspace, host) = runtime().await;
        let impaired = new_session(&runtime, workspace, "Impaired").await;
        let healthy = new_session(&runtime, workspace, "Healthy").await;
        let (client, server) = fixture_server(&runtime, host).await;
        let mut feed = client.observe_session_health(impaired).await.unwrap();
        assert!(matches!(
            feed.next_frame().await.unwrap().unwrap().health,
            octoii_protocol::rpc::SessionHealthView::Healthy { .. }
        ));
        let fault = (
            impaired,
            StoreError::Transient {
                detail: "commit acknowledgment lost".into(),
            },
            true,
        );
        runtime
            .store
            .call(move |store| {
                Box::pin(async move {
                    *store.proc_write_fault.borrow_mut() = Some(fault);
                    Ok(())
                })
            })
            .await
            .unwrap();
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
        assert!(runtime.state.clone().session_health.is_degraded(impaired));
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
            let state = runtime.state.clone();
            assert!(!state.session_health.is_degraded(impaired));
            let abandoned = state
                .kernel
                .processes()
                .find(|proc| proc.session_id == impaired)
                .unwrap();
            assert!(matches!(abandoned.state, ProcState::Failed { .. }));
            assert!(
                !state
                    .executions
                    .driver(abandoned.instance(), |driver| driver.is_some())
            );
        }
        let publish_tool_owner = async |session| {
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
            // Complete the fixture start without opening a model connection.
            let mut state = ExecContext::clone(&runtime.state);
            publish_native_start(&mut state, proc.instance(), runtime.now()).await;
            proc.instance()
        };
        let impaired_owner = publish_tool_owner(impaired).await;
        let healthy_owner = publish_tool_owner(healthy).await;

        let fault = (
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
        );
        runtime
            .store
            .call(move |store| {
                Box::pin(async move {
                    *store.proc_write_fault.borrow_mut() = Some(fault);
                    Ok(())
                })
            })
            .await
            .unwrap();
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
        let commands = runtime.start_tool_commands().await.unwrap();
        let gateway = |owner| {
            let claims = runtime
                .kernel
                .proc_claims(owner, runtime.now() + 60_000)
                .unwrap();
            runtime.tool_gateway(CallerPrincipal::from_proc_claims(claims))
        };
        let code = r#"return "fixture".repeat(4000)"#;
        let denied = gateway(impaired_owner).await.execute(code).await;
        assert!(
            matches!(denied, Err(DaemonError::Store(StoreError::EpochFenced(_)))),
            "{denied:?}"
        );
        let reply = gateway(healthy_owner).await.execute(code).await.unwrap();
        let artifact: octoii_core::ArtifactLink =
            serde_json::from_value(reply["value"]["artifact"].clone()).unwrap();
        let pointer = artifact.content;
        assert!(
            runtime
                .store
                .artifact_manifest(impaired, pointer.digest, false)
                .await
                .unwrap()
                .is_none()
        );
        let manifest = runtime
            .store
            .artifact_manifest(healthy, pointer.digest, false)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(manifest.owner, healthy_owner);
        assert_eq!(manifest.pointer, pointer);
        commands.close().await.unwrap();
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
        let wrong = octoii_client::client::OctoiiClient::new(
            runtime.socket.clone(),
            RpcCredential::Host([0; 32]),
        );
        assert!(matches!(wrong.observe_session_health(impaired).await,
            Err(octoii_client::client::RpcClientError::Remote(error)) if matches!(*error, octoii_protocol::rpc::RpcError::Unauthorized)));
        assert!(matches!(wrong.recover_session_writer(impaired).await,
            Err(octoii_client::client::RpcClientError::Remote(error)) if matches!(*error, octoii_protocol::rpc::RpcError::Unauthorized)));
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

fn mailbox_models() -> (
    std::sync::Arc<octoii_ai::models::Models>,
    String,
    std::sync::Arc<octoii_runtime::llm::MockTransport>,
) {
    use std::sync::Arc;

    use octoii_ai::{
        drivers,
        models::{Host, Models, Provider},
    };
    use octoii_runtime::llm::{Credential, CredentialStore, Credentials, MockTransport};

    let catalogue = octoii_ai::catalogue::bundled();
    let model = catalogue
        .iter()
        .find(|item| item.provider == "openai")
        .unwrap()
        .reference();
    let credentials = Arc::new(CredentialStore::default());
    credentials
        .keep(
            "openai",
            &Credential::ApiKey {
                api_key: "fixture".into(),
            },
        )
        .unwrap();
    let transport = Arc::new(MockTransport::default());
    transport.responses.lock().unwrap().push_back(vec![
        bytes::Bytes::from_static(b"data: {\"type\":\"response.completed\",\"response\":{\"id\":\"mailbox-turn\",\"status\":\"completed\",\"output\":[]}}\n\n")
    ]);
    let models = Arc::new(Models::new(
        Host {
            credentials,
            transport: transport.clone(),
            new_id: Arc::new(|| "fixture".into()),
            clock: Arc::new(|| 0),
        },
        vec![Provider::of(Arc::new(drivers::OPENAI))],
        catalogue,
    ));
    (models, model, transport)
}

#[test]
fn waiting_proc_resumes_durable_mail_after_native_reopen() {
    crate::test_support::hub::run_native_fixture(|| async {
        let directory = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let profile = crate::test_profile::init(directory.path()).await.unwrap();
        let socket = directory.path().join("fixture.sock");
        let (models, model, transport) = mailbox_models();
        let runtime = ProcManager::open(
            &profile,
            socket.clone(),
            Some((models.clone(), model.clone())),
        )
        .await
        .unwrap();
        let SyscallReply::Workspace(workspace) = call(
            &runtime,
            Syscall::WorkspaceRegister {
                path: workspace.path().to_owned(),
                id: None,
            },
        )
        .await
        .unwrap() else {
            panic!("expected Workspace")
        };
        let session = new_session(&runtime, workspace.id, "Waiting fixture").await;
        let SyscallReply::Spawned(proc) = call(
            &runtime,
            Syscall::Spawn {
                session,
                spec: builtin(),
            },
        )
        .await
        .unwrap() else {
            panic!("expected Builtin Proc")
        };
        let instance = proc.instance();
        let mut state = ExecContext::clone(&runtime.state);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let current = state.kernel.proc(instance).unwrap().state;
                if current == ProcState::Idle {
                    break;
                }
                assert_eq!(current, ProcState::Starting);
                runtime.tick().await;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let driver_evidence = state.kernel.policy(instance).unwrap().verified_caps;
        assert!(driver_evidence.is_some());

        let now = runtime.now();
        let (_, delta) = state
            .kernel
            .stage(|tx| tx.park_waiting(instance, Default::default(), now))
            .unwrap();
        state.publish(delta).await.unwrap();
        runtime.tick().await;
        assert!(!runtime.local_working());
        let parked = state.kernel.proc(instance).unwrap();
        assert_eq!(
            parked.state,
            ProcState::Waiting {
                pending_children: Default::default()
            }
        );
        assert!(!parked.state.accepts_input());
        assert!(!parked.state.is_terminal());
        assert_eq!(parked.state.blocked_ticket(), None);

        for body in ["fixture input", "durable follow-up"] {
            runtime
                .store
                .append_mailbox(
                    session,
                    instance,
                    crate::store::mailbox::MailboxInput {
                        from: octoii_core::EnvelopeSender::Human,
                        kind: octoii_core::EnvelopeKind::Message,
                        body: body.into(),
                        artifacts: Vec::new(),
                        correlation: None,
                        created_ms: now,
                        effect: None,
                    },
                    None,
                )
                .await
                .unwrap();
        }
        assert!(transport.requests.lock().unwrap().is_empty());
        runtime.shutdown_store().await.unwrap();
        drop(state);
        drop(runtime);

        let reopened = ProcManager::open(&profile, socket, Some((models, model)))
            .await
            .unwrap();
        let SyscallReply::Waited(waited) = call(
            &reopened,
            Syscall::Wait {
                targets: vec![instance.proc_id.to_string().parse().unwrap()],
                mode: WaitMode::All,
                timeout_ms: Some(1000),
            },
        )
        .await
        .unwrap() else {
            panic!("expected parked Proc receipt")
        };
        assert_eq!(waited.processes, [parked]);
        assert!(waited.turn.is_none());
        assert_eq!(
            reopened
                .state
                .kernel
                .policy(instance)
                .unwrap()
                .verified_caps,
            driver_evidence
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            while transport.requests.lock().unwrap().is_empty() {
                reopened.tick().await;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        {
            let requests = transport.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            let body = std::str::from_utf8(requests[0].body()).unwrap();
            assert!(body.contains("fixture input") && body.contains("durable follow-up"));
        }
        assert!(
            reopened
                .store
                .pending_mailbox(session, instance)
                .await
                .unwrap()
                .is_empty()
        );
        reopened.shutdown_store().await.unwrap();
    });
}

#[test]
fn wake_activity_follows_committed_local_transitions_during_lock_contention() {
    crate::test_support::hub::run_native_fixture(|| async {
        let (_profile, _work, runtime, workspace, host) = runtime().await;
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
        let mut state = ExecContext::clone(&runtime.state);
        assert!(!runtime.local_working());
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
        let (_, delta) = state
            .kernel
            .stage(|next| {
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
                Ok(())
            })
            .unwrap();
        state.publish(delta).await.unwrap();
        runtime
            .state
            .executions
            .observe_while_locked(|| assert!(runtime.local_working()));
        let token = ProcToken::from_bytes([42; 32]);
        let claims = state.kernel.proc_claims(instance, now + 60_000).unwrap();
        state.bearers.insert(digest(&token), claims);
        drop(state);
        let (_operator, server) = fixture_server(&runtime, host).await;
        let reader = octoii_client::client::OctoiiClient::new(
            runtime.socket.clone(),
            RpcCredential::Proc(token),
        );
        let mut feed = reader.observe_session_health(session).await.unwrap();
        assert_eq!(feed.next_frame().await.unwrap().unwrap().session, session);
        assert!(matches!(reader.observe_session_health(unrelated).await,
            Err(octoii_client::client::RpcClientError::Remote(error)) if matches!(*error, octoii_protocol::rpc::RpcError::Gate(GateError::Unauthorized))));
        assert!(matches!(reader.recover_session_writer(session).await,
            Err(octoii_client::client::RpcClientError::Remote(error)) if matches!(*error, octoii_protocol::rpc::RpcError::Gate(GateError::Unauthorized))));
        runtime.clock.account_for_suspend(Duration::from_secs(61));
        assert!(
            matches!(tokio::time::timeout(Duration::from_secs(1), feed.next_frame()).await.unwrap(),
            Err(octoii_client::client::RpcClientError::Remote(error)) if matches!(*error, octoii_protocol::rpc::RpcError::Gate(GateError::Expired)))
        );
        let mut state = ExecContext::clone(&runtime.state);

        state
            .transition(instance, ProcState::Exited { code: Some(0) }, now)
            .await
            .unwrap();
        assert!(!runtime.local_working());
        server.abort();
    });
}

async fn pending_native_bearer(
    runtime: &ProcManager,
    session: SessionId,
    lifetime_ms: u64,
) -> (ProcInstance, ProcToken, PendingBearerRegistration) {
    let SyscallReply::Spawned(proc) = call(
        runtime,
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
        claims: ProcClaims::pty(instance, session, runtime.now() + lifetime_ms),
    };
    let registration = runtime.state.clone().stage_bearer(&credential).unwrap();
    (instance, token, registration)
}

fn wait_for_native_bearer(
    process: &Rc<ProcManager>,
    token: &ProcToken,
) -> tokio::task::JoinHandle<Result<CallerPrincipal>> {
    let process = process.clone();
    let token = token.clone();
    tokio::task::spawn_local(async move { process.principal(RpcCredential::Proc(token)).await })
}

async fn wait_for_bearer_waiter_count(runtime: &ProcManager, digest: [u8; 32], count: usize) {
    tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            let state = runtime.state.clone();
            assert!(!state.bearers.contains_key(&digest));
            let waiters = state.bearers.pending_waiters(&digest).unwrap();
            if waiters == count {
                break;
            }
            drop(state);
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("bearer waiter count was not reached");
}

async fn publish_native_start(state: &mut ExecContext, instance: ProcInstance, now: u64) {
    let (_, delta) = state
        .kernel
        .stage(|next| {
            next.complete_start(instance, DriverAdmission::native_pty(), now)
                .unwrap();
            Ok(())
        })
        .unwrap();
    state.publish(delta).await.unwrap();
}

#[test]
fn pending_native_bearer_activates_after_durable_start_or_closes_on_stop() {
    crate::test_support::hub::run_native_fixture(|| async {
        let (_profile, _work, runtime, workspace, _host) = runtime().await;
        let session = new_session(&runtime, workspace, "Pending native bearer").await;
        for should_start in [true, false] {
            let (instance, token, registration) =
                pending_native_bearer(&runtime, session, 60_000).await;
            let auth = wait_for_native_bearer(&runtime, &token);
            wait_for_bearer_waiter_count(&runtime, registration.digest, 1).await;
            assert!(!auth.is_finished());
            assert!(matches!(
                runtime
                    .principal(RpcCredential::Proc(ProcToken::from_bytes(rand::random())))
                    .await,
                Err(DaemonError::Unauthorized)
            ));

            if should_start {
                let mut state = ExecContext::clone(&runtime.state);
                assert!(matches!(
                    state.activate_bearer(&registration),
                    Err(DaemonError::Gate(GateError::InvalidTransition))
                ));
                publish_native_start(&mut state, instance, runtime.now()).await;
                state.activate_bearer(&registration).unwrap();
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
                    tokio::time::timeout(Duration::from_secs(1), auth)
                        .await
                        .unwrap()
                        .unwrap(),
                    Err(DaemonError::Unauthorized)
                ));
            }
        }
    });
}

#[test]
fn pending_native_bearer_caps_waiters_and_rejects_late_activation() {
    crate::test_support::hub::run_native_fixture(|| async {
        let (_profile, _work, runtime, workspace, _host) = runtime().await;
        let session = new_session(&runtime, workspace, "Bounded bearer").await;
        let (instance, token, registration) =
            pending_native_bearer(&runtime, session, 60_000).await;
        let duplicate = ProcCredentialRecord {
            digest: digest(&ProcToken::from_bytes(rand::random())),
            claims: registration.activation.claims.clone(),
        };
        assert!(matches!(
            runtime.state.clone().stage_bearer(&duplicate),
            Err(DaemonError::Gate(GateError::AlreadyExists))
        ));
        let mut waiters = (0..bearers::MAX_PENDING_WAITERS)
            .map(|_| wait_for_native_bearer(&runtime, &token))
            .collect::<Vec<_>>();
        wait_for_bearer_waiter_count(&runtime, registration.digest, bearers::MAX_PENDING_WAITERS)
            .await;
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), runtime.principal(RpcCredential::Proc(token.clone()))).await.unwrap(),
            Err(DaemonError::Gate(GateError::InvalidRequest(message))) if message.contains("too many requests")
        ));
        let cancelled = waiters.pop().unwrap();
        cancelled.abort();
        assert!(cancelled.await.unwrap_err().is_cancelled());
        waiters.push(wait_for_native_bearer(&runtime, &token));
        wait_for_bearer_waiter_count(&runtime, registration.digest, bearers::MAX_PENDING_WAITERS)
            .await;

        runtime
            .clock
            .account_for_suspend(Duration::from_millis(BEARER_ACTIVATION_MS));
        for waiter in waiters {
            assert!(matches!(
                tokio::time::timeout(Duration::from_secs(1), waiter)
                    .await
                    .unwrap()
                    .unwrap(),
                Err(DaemonError::Gate(GateError::Expired))
            ));
        }
        let mut state = ExecContext::clone(&runtime.state);
        publish_native_start(&mut state, instance, runtime.now()).await;
        assert!(matches!(
            state.activate_bearer(&registration),
            Err(DaemonError::Gate(GateError::Expired))
        ));
        assert!(!state.bearers.contains_key(&registration.digest));
        assert!(
            state
                .bearers
                .pending_waiters(&registration.digest)
                .is_none()
        );
    });
}

#[test]
fn pending_native_bearer_honors_original_expiry_and_rechecks_after_activation() {
    crate::test_support::hub::run_native_fixture(|| async {
        let (_profile, _work, runtime, workspace, _host) = runtime().await;
        let session = new_session(&runtime, workspace, "Bearer deadline").await;

        let (instance, token, registration) = pending_native_bearer(&runtime, session, 2_000).await;
        let auth = wait_for_native_bearer(&runtime, &token);
        wait_for_bearer_waiter_count(&runtime, registration.digest, 1).await;
        assert_eq!(
            registration.activation.deadline_ms,
            registration.activation.claims.expires_ms
        );
        runtime.clock.account_for_suspend(Duration::from_secs(2));
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), auth)
                .await
                .unwrap()
                .unwrap(),
            Err(DaemonError::Gate(GateError::Expired))
        ));
        {
            let mut state = ExecContext::clone(&runtime.state);
            publish_native_start(&mut state, instance, runtime.now()).await;
            assert!(matches!(
                state.activate_bearer(&registration),
                Err(DaemonError::Gate(GateError::Expired))
            ));
        }

        let (instance, token, registration) =
            pending_native_bearer(&runtime, session, 60_000).await;
        let auth = wait_for_native_bearer(&runtime, &token);
        wait_for_bearer_waiter_count(&runtime, registration.digest, 1).await;
        let mut state = ExecContext::clone(&runtime.state);
        publish_native_start(&mut state, instance, runtime.now()).await;
        state.activate_bearer(&registration).unwrap();
        // The ready event is visible. Advance the clock before the waiting
        // request runs so it must recheck the original activation deadline.
        runtime
            .clock
            .account_for_suspend(Duration::from_millis(BEARER_ACTIVATION_MS));
        drop(state);
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), auth)
                .await
                .unwrap()
                .unwrap(),
            Err(DaemonError::Gate(GateError::Expired))
        ));
        assert!(runtime.principal(RpcCredential::Proc(token)).await.is_ok());
    });
}

#[test]
fn cancelling_native_spawn_revokes_pending_bearer_without_the_manager_lock() {
    crate::test_support::hub::run_native_fixture(|| async {
        let (_profile, _work, runtime, workspace, _host) = runtime().await;
        let session = new_session(&runtime, workspace, "Cancelled native bearer").await;
        let pty = runtime.state.clone().pty.clone();
        // Hold the driver before launching any external process so the real
        // spawn suspends after registration but before creating a PTY.
        let _driver = pty.lock().await;
        let actor = runtime.clone();
        let task = tokio::task::spawn_local(async move {
            // The RPC owner deliberately detaches admitted launches. Cancel the
            // actual lifecycle task so its pending registration is dropped.
            let mut state = ExecContext::clone(&actor.state);
            state
                .spawn(
                    &CallerPrincipal::human_root(),
                    Start::Existing(ExecutorEntrance::Spawn(session)),
                    SpawnRequest {
                        program: "/bin/sh".into(),
                        kind: ProcKind::Agent,
                        ..Default::default()
                    },
                    &actor.socket,
                    actor.now(),
                )
                .await
        });
        let (instance, digest, mut waiting) = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let state = runtime.state.clone();
                let digest = state.bearers.pending_key();
                if let Some(digest) = digest {
                    let BearerLookup::Pending(activation, waiting) =
                        state.bearers.lookup(&digest, runtime.now()).unwrap()
                    else {
                        panic!("expected a pending credential")
                    };
                    break (activation.claims.instance, digest, waiting);
                }
                drop(state);
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("native spawn did not stage its bearer");
        let state = runtime.state.clone();
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert!(state.bearers.pending_waiters(&digest).is_none());
        assert!(!state.bearers.contains_key(&digest));
        assert!(
            tokio::time::timeout(Duration::from_secs(1), waiting.changed())
                .await
                .unwrap()
                .is_err()
        );
        assert!(
            state
                .store
                .load_binding(instance.proc_id)
                .await
                .unwrap()
                .is_none()
        );
    });
}

#[test]
fn authenticated_mailbox_send_crosses_workspaces_and_read_consumes_child_notice() {
    use octoii_core::{CallerPrincipal, Capability, EnvelopeSender};
    use octoii_protocol::orchestration::{ProcReadRequest, ProcSendRequest};

    crate::test_support::hub::run_native_fixture(|| async {
        let directory = tempfile::tempdir().unwrap();
        let checkout = tempfile::tempdir().unwrap();
        let profile = crate::test_profile::init(directory.path()).await.unwrap();
        let (models, model, transport) = mailbox_models();
        let runtime = ProcManager::open(
            &profile,
            directory.path().join("mailbox.sock"),
            Some((models, model)),
        )
        .await
        .unwrap();
        let SyscallReply::Workspace(home_workspace) = call(
            &runtime,
            Syscall::WorkspaceRegister {
                path: checkout.path().to_owned(),
                id: None,
            },
        )
        .await
        .unwrap() else {
            panic!("expected home Workspace");
        };
        let home = new_session(&runtime, home_workspace.id, "Mailbox sender").await;
        let other_checkout = tempfile::tempdir().unwrap();
        let SyscallReply::Workspace(other) = call(
            &runtime,
            Syscall::WorkspaceRegister {
                path: other_checkout.path().to_owned(),
                id: None,
            },
        )
        .await
        .unwrap() else {
            panic!("expected other Workspace");
        };
        let destination = new_session(&runtime, other.id, "Mailbox target").await;
        let SyscallReply::Spawned(parent) = call(
            &runtime,
            Syscall::Spawn {
                session: home,
                spec: SpawnRequest {
                    granted_caps: [Capability::SendInput, Capability::Spawn].into(),
                    ..builtin()
                },
            },
        )
        .await
        .unwrap() else {
            panic!("expected mailbox sender");
        };
        let SyscallReply::Spawned(target) = call(
            &runtime,
            Syscall::Spawn {
                session: destination,
                spec: builtin(),
            },
        )
        .await
        .unwrap() else {
            panic!("expected mailbox target");
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            while [parent.instance(), target.instance()]
                .into_iter()
                .any(|instance| runtime.kernel.proc(instance).unwrap().state != ProcState::Idle)
            {
                runtime.tick().await;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let now = runtime.now();
        let mut state = ExecContext::clone(&runtime.state);
        state
            .transition(
                target.instance(),
                ProcState::Blocked {
                    reason: octoii_core::BlockReason::Terminal,
                    summary: "fixture barrier".into(),
                },
                now,
            )
            .await
            .unwrap();
        let caller = CallerPrincipal::from_proc_claims(
            runtime
                .kernel
                .proc_claims(parent.instance(), now + 60_000)
                .unwrap(),
        );
        assert!(
            runtime
                .kernel
                .authorize(
                    &caller,
                    octoii_core::Operation::SendProc(target.instance()),
                    now
                )
                .is_err()
        );
        let SyscallReply::MailboxSent(accepted) = runtime
            .call(
                &caller,
                Syscall::MailboxSend(ProcSendRequest {
                    target: ProcTarget::Exact(target.instance()),
                    body: "cross-workspace review".into(),
                    artifacts: Vec::new(),
                    steer: true,
                }),
            )
            .await
            .unwrap()
        else {
            panic!("expected mailbox acceptance");
        };
        let queued = runtime
            .store
            .pending_mailbox(destination, target.instance())
            .await
            .unwrap();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].seq, accepted.seq);
        assert_eq!(queued[0].from, EnvelopeSender::Proc(parent.instance()));
        assert!(!accepted.steered);

        let SyscallReply::Spawned(child) = runtime
            .call(
                &caller,
                Syscall::Spawn {
                    session: home,
                    spec: builtin(),
                },
            )
            .await
            .unwrap()
        else {
            panic!("expected child");
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            while runtime.kernel.proc(child.instance()).unwrap().state != ProcState::Idle {
                runtime.tick().await;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        state
            .transition(
                child.instance(),
                ProcState::Exited { code: Some(0) },
                runtime.now(),
            )
            .await
            .unwrap();
        let SyscallReply::MailboxRead(read) = runtime
            .call(
                &caller,
                Syscall::MailboxRead(ProcReadRequest {
                    target: ProcTarget::Exact(child.instance()),
                    include_mailbox: false,
                    tail_lines: Some(10),
                }),
            )
            .await
            .unwrap()
        else {
            panic!("expected child result");
        };
        assert_eq!(read.process.state, ProcState::Exited { code: Some(0) });
        assert!(
            runtime
                .store
                .pending_mailbox(home, parent.instance())
                .await
                .unwrap()
                .is_empty()
        );
        runtime.tick().await;
        assert!(
            runtime
                .store
                .pending_mailbox(home, parent.instance())
                .await
                .unwrap()
                .is_empty()
        );
        let SyscallReply::Spawned(reusable) = runtime
            .call(
                &caller,
                Syscall::Spawn {
                    session: home,
                    spec: builtin(),
                },
            )
            .await
            .unwrap()
        else {
            panic!("expected reusable child");
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            while runtime.kernel.proc(reusable.instance()).unwrap().state != ProcState::Idle {
                runtime.tick().await;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let now = runtime.now();
        let (_, parked) = state
            .kernel
            .stage(|tx| tx.park_waiting(parent.instance(), [reusable.id].into(), now))
            .unwrap();
        state.publish(parked).await.unwrap();
        let (_, settled) = state
            .kernel
            .stage(|tx| {
                tx.transition(reusable.instance(), ProcState::Running, now)?;
                tx.record_settled_turn(
                    reusable.instance(),
                    SettledTurn {
                        dispatch: DispatchId([41; 16]),
                        notified_parent: false,
                    },
                )?;
                tx.transition(reusable.instance(), ProcState::Idle, now)
            })
            .unwrap();
        state.publish(settled).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while transport.requests.lock().unwrap().is_empty() {
                runtime.tick().await;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            runtime.kernel.proc(reusable.instance()).unwrap().state,
            ProcState::Idle
        );
        assert!(
            runtime
                .store
                .pending_mailbox(home, parent.instance())
                .await
                .unwrap()
                .is_empty()
        );
        {
            let requests = transport.requests.lock().unwrap();
            assert_eq!(requests.len(), 1);
            assert!(String::from_utf8_lossy(requests[0].body()).contains("child_settled"));
        }
        runtime.shutdown_store().await.unwrap();
    });
}
