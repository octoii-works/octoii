use octoii_client::client::{OverviewFeed, RpcClientError};
use octoii_protocol::{overview::OverviewEvent, rpc::RpcError};

use super::*;

async fn next(feed: &mut OverviewFeed) -> Option<OverviewEvent> {
    tokio::time::timeout(Duration::from_secs(5), feed.next_frame())
        .await
        .expect("Overview event timed out")
        .unwrap()
}

#[test]
fn overview_starts_with_an_authorized_snapshot_then_pushes_changes_and_resync() {
    crate::test_support::hub::run_native_fixture(|| async {
        let (_profile, _workspace, runtime, workspace, host) = runtime().await;
        let session = new_session(&runtime, workspace, "First").await;
        let instance = admit_builtin(&runtime, session).await;
        let (operator, server) = fixture_server(&runtime, host).await;
        let mut feed = operator.observe_overview().await.unwrap();
        let Some(OverviewEvent::Snapshot(initial)) = next(&mut feed).await else {
            panic!("expected initial Overview snapshot")
        };
        assert_eq!(initial.local_host, runtime.kernel.host());
        assert_eq!(initial.hosts[0].host_id, initial.local_host);
        assert_eq!(
            initial.workspaces,
            operator.list_workspaces().await.unwrap()
        );
        assert_eq!(initial.sessions[0].id, session);
        assert_eq!(initial.procs[0].instance(), instance);

        let other = tempfile::tempdir().unwrap();
        let SyscallReply::Workspace(second) = call(
            &runtime,
            Syscall::WorkspaceRegister {
                path: other.path().into(),
                id: None,
            },
        )
        .await
        .unwrap() else {
            panic!("expected second Workspace")
        };
        assert_eq!(
            next(&mut feed).await,
            Some(OverviewEvent::WorkspaceUpdated(second.clone()))
        );
        let second_session = new_session(&runtime, second.id, "Other Session").await;
        assert!(matches!(next(&mut feed).await,
            Some(OverviewEvent::SessionUpdated(row)) if row.id == second_session));

        let token = ProcToken::from_bytes([17; 32]);
        let claims = runtime
            .kernel
            .proc_claims(instance, runtime.now() + 60_000)
            .unwrap();
        runtime.state.bearers.insert(digest(&token), claims);
        let proc = OctoiiClient::new(runtime.socket.clone(), RpcCredential::Proc(token));
        assert_eq!(proc.list_workspaces().await.unwrap(), initial.workspaces);
        let mut scoped = proc.observe_overview().await.unwrap();
        let Some(OverviewEvent::Snapshot(scoped_snapshot)) = next(&mut scoped).await else {
            panic!("expected scoped Overview snapshot");
        };
        assert_eq!(scoped_snapshot.sessions, initial.sessions);
        assert_eq!(scoped_snapshot.workspaces, initial.workspaces);
        assert_eq!(scoped_snapshot.procs, initial.procs);

        let mut state = runtime.state.clone();
        state
            .transition(instance, ProcState::Idle, runtime.now())
            .await
            .unwrap();
        for feed in [&mut feed, &mut scoped] {
            assert!(matches!(next(feed).await,
                Some(OverviewEvent::ProcUpdated(row)) if row.instance() == instance && row.state == ProcState::Idle));
        }
        // Publish a full ring before returning to either connection task.
        for _ in 0..128 {
            runtime.kernel.overview_changed();
        }
        assert_eq!(next(&mut feed).await, Some(OverviewEvent::ResyncRequired));
        assert!(next(&mut feed).await.is_none());

        let invalid = OctoiiClient::new(runtime.socket.clone(), RpcCredential::Host([0; 32]));
        assert!(
            matches!(invalid.observe_overview().await, Err(RpcClientError::Remote(error)) if matches!(*error, RpcError::Unauthorized))
        );
        server.abort();
    });
}

#[test]
fn synced_home_rpc_checks_operator_cas_paths_and_tombstones() {
    use octoii_protocol::{
        storage::{PreconditionKind, StorageError},
        synced_home::{SyncedHomeReply, SyncedHomeRequest},
    };
    crate::test_support::hub::run_native_fixture(|| async {
        let (_profile, _workspace, runtime, workspace, host) = runtime().await;
        let session = new_session(&runtime, workspace, "Synced Home").await;
        let instance = admit_builtin(&runtime, session).await;
        let token = ProcToken::from_bytes([18; 32]);
        let claims = runtime
            .kernel
            .proc_claims(instance, runtime.now() + 60_000)
            .unwrap();
        runtime.state.bearers.insert(digest(&token), claims);
        let (operator, server) = fixture_server(&runtime, host).await;
        let proc = OctoiiClient::new(runtime.socket.clone(), RpcCredential::Proc(token));
        let path = "topics/note.md";
        let write = |expected_rev, content: &str| SyncedHomeRequest::Write {
            path: path.into(),
            content: content.into(),
            expected_rev,
        };
        assert!(matches!(proc.synced_home(write(None, "agent")).await,
            Err(RpcClientError::Remote(error)) if matches!(*error, RpcError::Gate(GateError::Unauthorized))));
        let SyncedHomeReply::Written(first) =
            operator.synced_home(write(None, "first")).await.unwrap()
        else {
            panic!("expected a written file");
        };
        assert_eq!(first.rev, 1);
        assert!(
            matches!(operator.synced_home(write(None, "overwrite")).await,
            Err(RpcClientError::Remote(error)) if matches!(*error, RpcError::Store(StorageError::PreconditionFailed { kind: PreconditionKind::AlreadyExists, .. })))
        );
        let SyncedHomeReply::Written(second) = operator
            .synced_home(write(Some(first.rev), "second"))
            .await
            .unwrap()
        else {
            panic!("expected a new revision");
        };
        assert_eq!(second.rev, 2);
        assert!(
            matches!(operator.synced_home(write(Some(first.rev), "stale")).await,
            Err(RpcClientError::Remote(error)) if matches!(*error, RpcError::Store(StorageError::PreconditionFailed { kind: PreconditionKind::HashMismatch, .. })))
        );
        let read = || SyncedHomeRequest::Read { path: path.into() };
        let SyncedHomeReply::File(file) = operator.synced_home(read()).await.unwrap() else {
            panic!("expected the current text");
        };
        assert_eq!(file.entry, second);
        assert_eq!(file.content, "second");
        let list = || SyncedHomeRequest::List {
            prefix: Some("topics/".into()),
        };
        assert_eq!(
            operator.synced_home(list()).await.unwrap(),
            SyncedHomeReply::Entries(vec![second.clone()])
        );

        assert_eq!(
            operator
                .synced_home(SyncedHomeRequest::Delete {
                    path: path.into(),
                    expected_rev: second.rev
                })
                .await
                .unwrap(),
            SyncedHomeReply::Deleted
        );
        assert_eq!(
            operator.synced_home(list()).await.unwrap(),
            SyncedHomeReply::Entries(vec![])
        );
        assert!(
            matches!(operator.synced_home(read()).await, Err(RpcClientError::Remote(error)) if matches!(*error, RpcError::Store(StorageError::NotFound)))
        );
        assert!(matches!(
            operator
                .synced_home(write(Some(second.rev), "resurrect"))
                .await,
            Err(RpcClientError::Remote(_))
        ));
        let SyncedHomeReply::Written(recreated) = operator
            .synced_home(write(None, "explicit recreation"))
            .await
            .unwrap()
        else {
            panic!("expected a recreated file");
        };
        assert_eq!(recreated.rev, 4);
        for path in [
            "../notes",
            "/notes",
            "a//b",
            "keys/password.pem",
            ".env.local",
        ] {
            assert!(matches!(operator.synced_home(SyncedHomeRequest::Write {
                path: path.into(), content: "blocked".into(), expected_rev: None,
            }).await, Err(RpcClientError::Remote(error)) if matches!(*error, RpcError::Gate(GateError::InvalidRequest(_)))));
        }
        for invalid in [
            "a\0b".to_owned(),
            "x".repeat(octoii_storage::MAX_SYNCED_FILE_BYTES + 1),
        ] {
            assert!(
                matches!(operator.synced_home(write(Some(recreated.rev), &invalid)).await,
                Err(RpcClientError::Remote(error)) if matches!(*error, RpcError::Gate(GateError::InvalidRequest(_))))
            );
        }
        server.abort();
    });
}
