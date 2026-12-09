#![cfg(unix)]

use std::{sync::Arc, time::Duration};

use futures_util::StreamExt;
use octoii_client::{
    client::OctoiiClient,
    transport::{read_frame, write_frame},
};
use octoii_core::{
    EntryBody, EntryId, EntryKey, HostId, NoticeKind, ProcEntry, RunId, SessionId, SpawnRequest,
};
use octoii_host::{
    HostRuntime,
    app::{AppBackend, FixtureBackend, LocalDaemonBackend, fixture_backend::DemoIds},
};
use octoii_protocol::{
    overview::{OverviewEvent, OverviewSnapshot},
    rpc::{EntryFrame, RpcCall, RpcCredential, RpcFrame, RpcRequest},
    syscall::{Syscall, SyscallReply},
};
use tokio::{
    io::AsyncReadExt,
    net::{UnixListener, UnixStream},
};

async fn auth(listener: &UnixListener) -> (UnixStream, RpcCall) {
    let (mut stream, _) = listener.accept().await.unwrap();
    let request: RpcRequest = read_frame(&mut stream).await.unwrap();
    assert!(request.is_current());
    assert!(matches!(request.credential, RpcCredential::Host(bytes) if bytes == [8; 32]));
    (stream, request.call)
}

async fn send(wire: &mut UnixStream, reply: SyscallReply) {
    write_frame(wire, &RpcFrame::syscall(Ok(reply)))
        .await
        .unwrap();
}

fn entry(seq: u64) -> ProcEntry {
    ProcEntry {
        key: EntryKey {
            run_id: RunId("run".into()),
            entry_id: EntryId(seq.to_string()),
        },
        dispatch_id: None,
        revision: 1,
        timestamp_ms: Some(seq),
        body: EntryBody::Status(octoii_core::StatusEntry::Notice {
            kind: NoticeKind::Information,
            summary: "fixture".into(),
        }),
    }
}

#[tokio::test]
async fn local_backend_reads_overview_pages_and_forks_through_authenticated_unix_sockets() {
    let runtime = Arc::new(HostRuntime::new().unwrap());
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("fixture.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let backend = LocalDaemonBackend::new(
        runtime,
        OctoiiClient::new(socket, RpcCredential::Host([8; 32])),
    );
    let view = FixtureBackend::demo().snapshot();
    let target = DemoIds::MAIN_PROC;
    let destination = SessionId([35; 16]);

    let server = async {
        let (mut wire, call) = auth(&listener).await;
        assert!(matches!(call, RpcCall::ObserveOverview));
        send(&mut wire, SyscallReply::Ack).await;
        let snapshot = OverviewSnapshot {
            local_host: HostId([3; 32]),
            hosts: vec![],
            workspaces: vec![],
            sessions: vec![],
            procs: vec![],
        };
        write_frame(
            &mut wire,
            &RpcFrame::Overview(Box::new(OverviewEvent::Snapshot(snapshot))),
        )
        .await
        .unwrap();
        assert_eq!(wire.read(&mut [0]).await.unwrap(), 0);

        let (mut wire, call) = auth(&listener).await;
        assert!(
            matches!(call, RpcCall::ObserveEntries {target: actual, after: Some(7)} if actual == target)
        );
        send(&mut wire, SyscallReply::Ack).await;
        for seq in 8..=10 {
            write_frame(
                &mut wire,
                &RpcFrame::Entry(Box::new(EntryFrame::Committed {
                    seq,
                    item: entry(seq),
                })),
            )
            .await
            .unwrap();
        }
        assert_eq!(wire.read(&mut [0]).await.unwrap(), 0);

        let (mut wire, call) = auth(&listener).await;
        assert!(
            matches!(call, RpcCall::Syscall(ref request) if matches!(&**request,
            Syscall::SessionFork { session, title, .. } if *session == DemoIds::WORKING && title == "New fork"))
        );
        let mut child = view.procs[&target.proc_id].clone();
        child.session_id = destination;
        send(&mut wire, SyscallReply::Spawned(child)).await;

        let (mut wire, call) = auth(&listener).await;
        assert!(
            matches!(call, RpcCall::Syscall(ref request) if matches!(&**request,
            Syscall::SessionRead { session } if *session == destination))
        );
        let mut session = view.sessions[&DemoIds::WORKING].clone();
        session.id = destination;
        session.title = "New fork".into();
        send(&mut wire, SyscallReply::Session(session)).await;
    };

    let client = async {
        let mut feed = backend.observe_overview().await.unwrap();
        assert!(matches!(feed.next().await.unwrap().unwrap(),
            OverviewEvent::Snapshot(snapshot) if snapshot.local_host == HostId([3; 32])));
        drop(feed);
        let page = backend.read_entries_before(target, 11, 3).await.unwrap();
        assert_eq!(
            page.entries,
            (8..=10).map(|seq| (seq, entry(seq))).collect::<Vec<_>>()
        );
        let fork = backend
            .fork_session(DemoIds::WORKING, "New fork".into(), SpawnRequest::default())
            .await
            .unwrap();
        assert_eq!(fork.id, destination);
        assert_eq!(fork.title, "New fork");
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(server, client);
    })
    .await
    .unwrap();
}
