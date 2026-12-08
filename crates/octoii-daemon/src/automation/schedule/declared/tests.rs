use std::{fs, path::Path, sync::Arc, time::Duration};

use octoii_protocol::{config_rpc::ConfigRequest, syscall::Syscall};
use octoii_storage::{codec::decode_record, keys::ALARM_PREFIX};

use super::*;
use crate::test_support::hub::run_native_fixture;

const REPO_TRIGGER: &str = r#"{
    "version": 1,
    "triggers": [{
        "id": "reviewed",
        "on": "session.idle",
        "proc": {"kind":"agent","profile":"fixture","prompt":"Review this workspace"}
    }]
}"#;

#[test]
fn declared_ready_is_exact_and_duplicate_occurrences_do_not_spawn() {
    run_native_fixture(|| async {
        let directory = tempfile::tempdir().unwrap();
        let profile_path = directory.path().join("profile");
        let profile = crate::test_profile::init(&profile_path).await.unwrap();
        fs::create_dir_all(profile_path.join("agents")).unwrap();
        fs::write(
            profile_path.join("agents/fixture.md"),
            "---\ndriver: builtin\n---\nReview the files.\n",
        )
        .unwrap();
        let work = directory.path().join("work");
        let repo = write_trigger(&work, REPO_TRIGGER);

        let (models, model, transport) = fixture_model();
        let runtime = Rc::new(
            ProcManager::open(
                &profile,
                profile_path.join("trigger.sock"),
                Some((models, model)),
            )
            .await
            .unwrap(),
        );
        let _commands = runtime.start_tool_commands().await.unwrap();
        let human = CallerPrincipal::human_root();
        let SyscallReply::Workspace(workspace) = runtime
            .call(
                &human,
                Syscall::WorkspaceRegister {
                    path: work,
                    id: None,
                },
            )
            .await
            .unwrap()
        else {
            panic!("expected Workspace")
        };
        let SyscallReply::Session(session) = runtime
            .call(
                &human,
                Syscall::SessionCreate {
                    workspace: workspace.id,
                    title: "Trigger fixture".into(),
                },
            )
            .await
            .unwrap()
        else {
            panic!("expected Session")
        };
        let session = session.id;
        let mut state = ExecContext::clone(&runtime.state);

        state.poll_schedules(session, runtime.now()).await.unwrap();
        assert!(state.store.schedules(session).await.unwrap().is_empty());

        approve(&runtime, &human, workspace.id).await;
        let SyscallReply::Session(other) = runtime
            .call(
                &human,
                Syscall::SessionCreate {
                    workspace: workspace.id,
                    title: "Another eligible Session".into(),
                },
            )
            .await
            .unwrap()
        else {
            panic!("expected another Session")
        };
        for id in [session, other.id] {
            state.poll_schedules(id, runtime.now()).await.unwrap();
            assert!(state.store.schedules(id).await.unwrap().is_empty());
        }
        let mut selected: serde_json::Value = serde_json::from_str(REPO_TRIGGER).unwrap();
        selected["triggers"][0]["session"] = serde_json::to_value(session).unwrap();
        fs::write(&repo, selected.to_string()).unwrap();
        approve(&runtime, &human, workspace.id).await;
        state.poll_schedules(other.id, runtime.now()).await.unwrap();
        assert!(state.store.schedules(other.id).await.unwrap().is_empty());
        state.poll_schedules(session, runtime.now()).await.unwrap();
        let alarm = alarm(&state, session).await;
        assert!(state.store.fire_alarm(&alarm).await.is_ok());
        let value = encode_record(&alarm.message).unwrap();
        assert_eq!(state.kernel.processes().count(), 0);
        let launched = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                runtime.tick().await;
                if let Some(proc) = state.kernel.processes().next() {
                    break proc;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("declared Agent started");
        assert_eq!(launched.session_id, session);
        assert_eq!(launched.kind, ProcKind::Agent);
        assert_eq!(state.kernel.sessions().count(), 2);
        let schedules = state.store.schedules(session).await.unwrap();
        assert_eq!(schedules[0].active.unwrap().proc, Some(launched.instance()));

        assert!(
            state
                .dispatch_declared_delivery(
                    session,
                    alarm.message.dispatch_id,
                    &alarm.message,
                    &value,
                    runtime.now()
                )
                .await
                .unwrap()
        );
        state.poll_schedules(session, runtime.now()).await.unwrap();
        assert_eq!(state.kernel.processes().count(), 1);
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                runtime.tick().await;
                state.poll_schedules(session, runtime.now()).await.unwrap();
                let row = state.store.schedules(session).await.unwrap().remove(0);
                if row.view.recent[0].status == ScheduleRunStatus::Done {
                    assert_eq!(row.view.recent[0].id.0, alarm.message.dispatch_id);
                    assert_eq!(row.view.runs, 1);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(transport.requests.lock().unwrap().len(), 1);
        assert_eq!(state.kernel.processes().count(), 1);

        fs::remove_file(&repo).unwrap();
        assert!(state.check_declaration(&schedules[0]).await.is_err());
        let changed = REPO_TRIGGER.replace("session.idle", "proc.blocked");
        fs::write(&repo, changed).unwrap();
        assert!(state.check_declaration(&schedules[0]).await.is_err());
        assert!(
            state
                .config
                .active_actions(
                    &state.kernel,
                    &state.store,
                    state.kernel.workspace(workspace.id).as_ref()
                )
                .await
                .unwrap()
                .triggers
                .is_empty()
        );
    });
}

fn fixture_model() -> (
    Arc<octoii_ai::models::Models>,
    String,
    Arc<octoii_runtime::llm::MockTransport>,
) {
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
        bytes::Bytes::from_static(b"data: {\"type\":\"response.completed\",\"response\":{\"id\":\"trigger-turn\",\"status\":\"completed\",\"output\":[]}}\n\n")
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
fn revoked_occurrence_is_consumed_without_spawn() {
    run_native_fixture(|| async {
        let directory = tempfile::tempdir().unwrap();
        let profile_path = directory.path().join("profile");
        let profile = crate::test_profile::init(&profile_path).await.unwrap();
        let work = directory.path().join("work");
        let repo = write_trigger(&work, REPO_TRIGGER);
        let runtime = ProcManager::open(&profile, profile_path.join("trigger.sock"), None)
            .await
            .unwrap();
        let human = CallerPrincipal::human_root();
        let SyscallReply::Workspace(workspace) = runtime
            .call(
                &human,
                Syscall::WorkspaceRegister {
                    path: work,
                    id: None,
                },
            )
            .await
            .unwrap()
        else {
            panic!("expected Workspace")
        };
        let SyscallReply::Session(session) = runtime
            .call(
                &human,
                Syscall::SessionCreate {
                    workspace: workspace.id,
                    title: "Revocation".into(),
                },
            )
            .await
            .unwrap()
        else {
            panic!("expected Session")
        };
        let mut state = ExecContext::clone(&runtime.state);
        approve(&runtime, &human, workspace.id).await;
        state
            .poll_schedules(session.id, runtime.now())
            .await
            .unwrap();
        let alarm = alarm(&state, session.id).await;
        fs::remove_file(repo).unwrap();
        state.store.fire_alarm(&alarm).await.unwrap();
        let value = encode_record(&alarm.message).unwrap();
        for _ in 0..2 {
            assert!(
                state
                    .dispatch_declared_delivery(
                        session.id,
                        alarm.message.dispatch_id,
                        &alarm.message,
                        &value,
                        runtime.now()
                    )
                    .await
                    .unwrap()
            );
        }
        assert_eq!(state.kernel.processes().count(), 0);
        let schedules = state.store.schedules(session.id).await.unwrap();
        assert!(schedules[0].active.is_none());
        assert_eq!(
            schedules[0].view.recent[0].status,
            ScheduleRunStatus::Blocked
        );
        let relocated = directory.path().join("relocated");
        write_trigger(&relocated, REPO_TRIGGER);
        let SyscallReply::Workspace(current) = runtime
            .call(
                &human,
                Syscall::WorkspaceRelocate {
                    workspace: workspace.id,
                    destination: relocated,
                },
            )
            .await
            .unwrap()
        else {
            panic!("expected relocated Workspace")
        };
        assert_ne!(workspace.generation, current.generation);
        state
            .poll_schedules(session.id, runtime.now())
            .await
            .unwrap();
        assert_eq!(state.kernel.processes().count(), 0);
        assert!(state.check_declaration(&schedules[0]).await.is_err());
    });
}

fn write_trigger(work: &Path, content: &str) -> std::path::PathBuf {
    let dot = work.join(".octoii");
    fs::create_dir_all(&dot).unwrap();
    let repo = dot.join("octoii.jsonc");
    fs::write(&repo, content).unwrap();
    repo
}

async fn approve(
    runtime: &ProcManager,
    human: &CallerPrincipal,
    workspace: octoii_core::WorkspaceId,
) {
    let SyscallReply::Config(snapshot) = runtime
        .call(
            human,
            Syscall::Config(ConfigRequest::Check {
                workspace: Some(workspace),
            }),
        )
        .await
        .unwrap()
    else {
        panic!("expected config snapshot")
    };
    let digest = snapshot.pending.unwrap().digest;
    runtime
        .call(
            human,
            Syscall::Config(ConfigRequest::ApproveWorkspace { workspace, digest }),
        )
        .await
        .unwrap();
}

async fn alarm(state: &ExecContext, session: SessionId) -> Alarm {
    let page = state
        .store
        .session(session)
        .scan_delivery_queue(ALARM_PREFIX, None)
        .await
        .unwrap();
    assert_eq!(page.entries.len(), 1);
    decode_record(&page.entries[0].1).unwrap()
}
