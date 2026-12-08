#![cfg(unix)]

use std::{io, path::PathBuf, sync::Arc, time::Duration};

use octoii_client::client::OctoiiClient;
use octoii_core::{
    BlockKind, BlockRef, ProcId, ProcInstance, PtySize, SessionId, TerminalAttachment,
    TerminalFrame, TerminalKey, ViewerId, secrets::Redacted,
};
use octoii_host::{
    HostRuntime, PlatformAdapter, Result,
    config_watcher::ConfigWatcher,
    platform::{FilePickerRequest, HostNotification, SubscriptionGuard, SystemAppearance},
    session_host::{DisplayEffects, SessionHost},
    settings_backend::{OperatorSlot, SettingsBackend},
    terminal::{TerminalControlSession, TerminalObserver, TerminalSnapshot},
};
use octoii_protocol::{
    config::{ConfigDiagnostic, ConfigEvent, ConfigSnapshot, PublishedConfig},
    rpc::{RpcCall, RpcCredential, RpcFrame, RpcReply, RpcRequest, SOCKET_NAME},
    settings::{OperatorReview, SettingsReply, SettingsRequest},
    storage::{VolumeCursor, VolumeId},
    syscall::{Syscall, SyscallReply},
    window::{
        MountedBlock, PaneRef, TerminalControl, WindowCommand, WindowReply, WindowRequest,
        WindowResult,
    },
};
use octoii_runtime::profile::{CredentialKey, CredentialStore};
use octoii_wire::framing::{read_frame, write_frame};
use tokio::{
    io::AsyncWriteExt,
    net::{UnixListener, UnixStream},
    sync::{mpsc, oneshot},
    time::timeout,
};

const WAIT: Duration = Duration::from_secs(5);
const HOST: [u8; 32] = [1; 32];
const TICKET: [u8; 32] = [2; 32];
const WINDOW: [u8; 32] = [3; 32];

struct FixtureStore;

impl CredentialStore for FixtureStore {
    fn load(&self, key: CredentialKey<'_>) -> io::Result<Option<Redacted<Vec<u8>>>> {
        assert!(key.path().ends_with("operator-fixture"));
        Ok(Some(Redacted::new(HOST.to_vec())))
    }

    fn store(&self, _: CredentialKey<'_>, _: &Redacted<Vec<u8>>) -> io::Result<()> {
        unreachable!()
    }

    fn delete(&self, _: CredentialKey<'_>) -> io::Result<()> {
        unreachable!()
    }
}

struct FixturePlatform;

impl PlatformAdapter for FixturePlatform {
    fn system_appearance(&self) -> SystemAppearance {
        SystemAppearance::Dark
    }

    fn subscribe_appearance(
        &self,
        _: Box<dyn Fn(SystemAppearance) + Send + Sync>,
    ) -> SubscriptionGuard {
        SubscriptionGuard::new(|| {})
    }

    fn open_external_url(&self, _: &url::Url) -> Result<()> {
        Ok(())
    }

    fn pick_files(&self, _: FilePickerRequest) -> Result<Vec<PathBuf>> {
        Ok(Vec::new())
    }

    fn show_notification(&self, _: HostNotification) {}

    fn credential_store(&self) -> Arc<dyn CredentialStore> {
        Arc::new(FixtureStore)
    }
}

fn fixture(test: impl AsyncFnOnce(tokio::runtime::Handle, PathBuf, UnixListener)) {
    let runtime = HostRuntime::new(Arc::new(FixturePlatform)).unwrap();
    let directory = tempfile::tempdir().unwrap();
    let handle = runtime.handle();
    handle.block_on(async {
        let socket = UnixListener::bind(directory.path().join(SOCKET_NAME)).unwrap();
        timeout(
            WAIT,
            test(handle.clone(), directory.path().to_owned(), socket),
        )
        .await
        .unwrap();
    });
}

fn operator(directory: &std::path::Path) -> OctoiiClient {
    OctoiiClient::new(directory.join(SOCKET_NAME), RpcCredential::Host(HOST))
}

async fn request(socket: &UnixListener) -> (UnixStream, RpcRequest) {
    let (mut stream, _) = socket.accept().await.unwrap();
    let request = read_frame::<RpcRequest>(&mut stream).await.unwrap();
    assert!(request.is_current());
    (stream, request)
}

async fn window(socket: &UnixListener) -> UnixStream {
    let (mut stream, request_data) = request(socket).await;
    assert!(matches!(&request_data.credential, RpcCredential::Host(bearer) if *bearer == HOST));
    assert!(matches!(request_data.call, RpcCall::WindowIssueTicket));
    write_frame(
        &mut stream,
        &RpcFrame::reply(Ok(RpcReply::WindowTicket(TICKET))),
    )
    .await
    .unwrap();
    let (mut stream, request_data) = request(socket).await;
    assert!(matches!(&request_data.credential, RpcCredential::Window(ticket) if *ticket == TICKET));
    assert!(matches!(request_data.call, RpcCall::WindowAttach { ticket } if ticket == TICKET));
    write_frame(
        &mut stream,
        &RpcFrame::WindowAttached {
            draft_token: WINDOW,
        },
    )
    .await
    .unwrap();
    stream
}

fn terminal(block_session: SessionId) -> MountedBlock {
    let owner = ProcInstance {
        proc_id: ProcId([7; 16]),
        instance_gen: 4,
    };
    let kind = BlockKind::Terminal(owner.proc_id);
    MountedBlock {
        title: "Terminal fixture".into(),
        pane: PaneRef {
            block: BlockRef::for_kind(block_session, &kind),
            kind,
            owner,
            recorded: None,
            source_cursor: VolumeCursor::new(VolumeId([5; 16]), 1, 0, 1, [8; 32]),
        },
        text: None,
        browser: None,
        browser_evidence: None,
    }
}

#[test]
fn window_preserves_partial_frames_and_binds_terminal_control_to_its_credential() {
    fixture(async |handle, directory, socket| {
        let block = terminal(SessionId([6; 16]));
        let pane = block.pane.clone();
        let (partial, got_partial) = oneshot::channel();
        let service = handle.spawn({
            let pane = pane.clone();
            async move {
                let mut display = window(&socket).await;
                let next = RpcFrame::WindowRequest(Box::new(WindowRequest {
                    id: 1, command: WindowCommand::FollowBlock(block),
                }));
                let mut wire = Vec::new();
                write_frame(&mut wire, &next).await.unwrap();
                display.write_all(&wire[..3]).await.unwrap();
                partial.send(()).unwrap();

                let (mut follow, rpc) = request(&socket).await;
                assert!(matches!(&rpc.credential, RpcCredential::Window(bearer) if *bearer == WINDOW));
                assert!(matches!(rpc.call, RpcCall::WindowAction(octoii_protocol::window::WindowAction::FocusFollow { enabled: true })));
                display.write_all(&wire[3..]).await.unwrap();
                let RpcFrame::WindowResponse(reply) = read_frame(&mut display).await.unwrap() else {
                    panic!("expected display response");
                };
                assert_eq!(reply.id, 1);
                assert_eq!(reply.result, Ok(WindowReply::Ack));
                write_frame(&mut follow, &RpcFrame::window(Ok(WindowResult::Ack))).await.unwrap();

                let (mut control, rpc) = request(&socket).await;
                assert!(matches!(&rpc.credential, RpcCredential::Window(bearer) if *bearer == WINDOW));
                assert!(matches!(rpc.call, RpcCall::WindowControlTerminal { pane: requested } if requested == pane));
                let binding = TerminalControl {
                    block: pane.block, target: pane.owner, viewer: ViewerId(7), attachment_gen: 8, owner_epoch: 9,
                };
                write_frame(&mut control, &RpcFrame::window(Ok(WindowResult::TerminalControl(binding)))).await.unwrap();
                let rpc = read_frame::<RpcRequest>(&mut control).await.unwrap();
                assert!(matches!(&rpc.credential, RpcCredential::Window(bearer) if *bearer == WINDOW));
                assert!(matches!(rpc.call, RpcCall::WindowTerminalInput(input)
                    if input.control == binding && input.keys == vec![TerminalKey::Enter]));
                write_frame(&mut control, &RpcFrame::window(Ok(WindowResult::Ack))).await.unwrap();

                let (mut observer, rpc) = request(&socket).await;
                assert!(matches!(&rpc.credential, RpcCredential::Window(bearer) if *bearer == WINDOW));
                assert!(matches!(rpc.call, RpcCall::ObserveTerminal { target: octoii_protocol::window::TerminalTarget::Pane(ref current) } if *current == pane));
                write_frame(&mut observer, &RpcFrame::syscall(Ok(SyscallReply::Attached(TerminalAttachment {
                    target: pane.owner, viewer: ViewerId(10), attachment_gen: 11, owner_epoch: None,
                    size: PtySize { cols: 80, rows: 24 }, stream_offset: 3, ansi: b"abc".to_vec(),
                })))).await.unwrap();
                write_frame(&mut observer, &RpcFrame::Terminal(TerminalFrame::Data { stream_offset: 4, bytes: b"gap".to_vec() })).await.unwrap();
                let mut eof = [0u8];
                assert_eq!(tokio::io::AsyncReadExt::read(&mut display, &mut eof).await.unwrap(), 0);
            }
        });
        let session = SessionHost::connect(
            handle.clone(),
            directory.clone(),
            operator(&directory),
            DisplayEffects::default(),
        )
        .await
        .unwrap();
        got_partial.await.unwrap();
        session.set_follow(true).await.unwrap();
        assert_eq!(session.latest().status().pane, Some(pane.clone()));
        let access = session.access();
        let control = TerminalControlSession::connect(&access, pane.clone())
            .await
            .unwrap();
        assert_eq!(control.control().owner_epoch, 9);
        control.send_keys(vec![TerminalKey::Enter]).await.unwrap();
        let observer = TerminalObserver::connect(&access, pane).await.unwrap();
        let mut updates = observer.subscribe();
        updates
            .wait_for(|state| *state == TerminalSnapshot::NeedsRejoin)
            .await
            .unwrap();
        drop(session);
        access.closed().await;
        assert!(!access.is_connected());
        control.closed().await;
        service.await.unwrap();
    });
}

#[test]
fn config_subscription_consumes_the_initial_snapshot_and_preserves_it_on_diagnostic() {
    fixture(async |handle, directory, socket| {
        let snapshot = ConfigSnapshot {
            approved: Some(PublishedConfig {
                digest: [9; 32],
                shortcuts: Vec::new(),
                pickers: Vec::new(),
                schedules: Vec::new(),
            }),
        };
        let (post, mut events) = mpsc::channel(1);
        let service = handle.spawn({
            let snapshot = snapshot.clone();
            async move {
                let (mut stream, rpc) = request(&socket).await;
                assert!(matches!(&rpc.credential, RpcCredential::Host(bearer) if *bearer == HOST));
                assert!(matches!(rpc.call, RpcCall::ObserveConfigEvents));
                write_frame(&mut stream, &RpcFrame::syscall(Ok(SyscallReply::Ack)))
                    .await
                    .unwrap();
                write_frame(
                    &mut stream,
                    &RpcFrame::Config(Box::new(ConfigEvent::Snapshot(snapshot))),
                )
                .await
                .unwrap();
                while let Some(event) = events.recv().await {
                    write_frame(&mut stream, &RpcFrame::Config(Box::new(event)))
                        .await
                        .unwrap();
                }
            }
        });
        let watcher = ConfigWatcher::connect(handle, operator(&directory))
            .await
            .unwrap();
        assert_eq!(watcher.latest().snapshot, snapshot);
        let mut changes = watcher.subscribe();
        post.send(ConfigEvent::Diagnostic(ConfigDiagnostic::StaleReview))
            .await
            .unwrap();
        let state = changes
            .wait_for(|state| state.diagnostic.is_some())
            .await
            .unwrap()
            .clone();
        assert_eq!(state.snapshot, snapshot);
        post.send(ConfigEvent::Snapshot(ConfigSnapshot::default()))
            .await
            .unwrap();
        let state = changes
            .wait_for(|state| state.snapshot.approved.is_none())
            .await
            .unwrap()
            .clone();
        assert_eq!(state.diagnostic, None);
        drop(post);
        service.await.unwrap();
        changes.wait_for(|state| !state.connected).await.unwrap();
    });
}

#[test]
fn settings_uses_only_the_injected_operator_slot_and_the_exact_review_digest() {
    fixture(async |handle, directory, socket| {
        let server = handle.spawn(async move {
            let (mut stream, rpc) = request(&socket).await;
            assert!(matches!(&rpc.credential, RpcCredential::Host(bearer) if *bearer == HOST));
            assert!(matches!(rpc.call, RpcCall::Syscall(call)
                if matches!(call, Syscall::Settings { request: SettingsRequest::DecidePeer { id, digest, approved: false } }
                    if id == [7; 32] && digest == [8; 32])));
            write_frame(&mut stream, &RpcFrame::syscall(Ok(SyscallReply::Settings(Box::new(SettingsReply::Ack))))).await.unwrap();
        });
        let slot = OperatorSlot::new(directory, "operator-fixture".into(), Arc::new(FixtureStore))
            .unwrap();
        let settings = SettingsBackend::with_credentials(handle, slot);
        let reply = settings
            .decide_peer(
                OperatorReview {
                    id: [7; 32],
                    digest: [8; 32],
                    text: "Review fixture".into(),
                },
                false,
            )
            .await
            .unwrap();
        assert_eq!(reply, SettingsReply::Ack);
        server.await.unwrap();
    });
}

#[test]
fn live_entries_resubscribe_only_at_the_last_authenticated_cursor() {
    use octoii_core::{EntryBody, EntryId, EntryKey, MessageRole, ProcEntry, RunId};
    use octoii_host::live_entries::{EntryConnection, LiveEntries};
    use octoii_protocol::rpc::EntryFrame;

    fixture(async |handle, directory, socket| {
        let target = ProcInstance {
            proc_id: ProcId([9; 16]),
            instance_gen: 5,
        };
        let service = handle.spawn(async move {
            let mut display = window(&socket).await;
            for (after, seq) in [(11, 12), (12, 13)] {
                let (mut stream, rpc) = request(&socket).await;
                assert!(matches!(&rpc.credential, RpcCredential::Window(token) if *token == WINDOW));
                assert!(matches!(rpc.call, RpcCall::WindowObserveEntries { target: proc, after: Some(cursor) }
                    if proc == target && cursor == after));
                write_frame(&mut stream, &RpcFrame::syscall(Ok(SyscallReply::Ack))).await.unwrap();
                let entry = ProcEntry {
                    key: EntryKey { run_id: RunId("run".into()), entry_id: EntryId(seq.to_string()) },
                    dispatch_id: None, revision: 1,
                    body: EntryBody::Message { role: MessageRole::Assistant, markdown: seq.to_string() },
                };
                write_frame(&mut stream, &RpcFrame::Entry(EntryFrame::Committed { seq, item: entry })).await.unwrap();
                let end = if seq == 12 { EntryFrame::ResyncRequired } else { EntryFrame::Ended };
                write_frame(&mut stream, &RpcFrame::Entry(end)).await.unwrap();
            }
            let mut eof = [0u8];
            assert_eq!(tokio::io::AsyncReadExt::read(&mut display, &mut eof).await.unwrap(), 0);
        });
        let host = SessionHost::connect(
            handle,
            directory.clone(),
            operator(&directory),
            DisplayEffects::default(),
        )
        .await
        .unwrap();
        let entries = LiveEntries::connect(&host.access(), target, Some(11))
            .await
            .unwrap();
        let mut feed = entries.subscribe();
        let ended = feed
            .wait_for(|feed| feed.connection == EntryConnection::Ended)
            .await
            .unwrap()
            .clone();
        assert_eq!(ended.after, Some(13));
        assert_eq!(
            ended
                .committed
                .iter()
                .map(|(seq, _)| *seq)
                .collect::<Vec<_>>(),
            [12, 13]
        );
        drop(host);
        service.await.unwrap();
    });
}
