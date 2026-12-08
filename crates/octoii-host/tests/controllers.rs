#![cfg(unix)]

use std::{io, path::PathBuf, sync::Arc, time::Duration};

use octoii_client::client::OctoiiClient;
use octoii_client::transport::{read_frame, write_frame};
use octoii_core::{
    ProcId, ProcInstance, ProcTarget, PtySize, SendReceipt, SessionId, TerminalAttachment,
    TerminalAttachmentId, TerminalKey, TerminalRole, secrets::Redacted,
};
use octoii_host::{
    HostRuntime, PlatformAdapter, Result,
    config_watcher::ConfigWatcher,
    platform::{FilePickerRequest, HostNotification, SubscriptionGuard, SystemAppearance},
    session_host::SessionHost,
    settings_backend::{OperatorSlot, SettingsBackend},
    terminal::{TerminalControlSession, TerminalObserver, TerminalSnapshot},
};
use octoii_protocol::{
    config_rpc::{ConfigDiagnostic, ConfigEvent, ConfigSnapshot},
    rpc::{RpcCall, RpcCredential, RpcFrame, RpcRequest, SOCKET_NAME},
    settings::{OperatorReview, SettingsReply, SettingsRequest},
    syscall::{Syscall, SyscallReply},
};
use octoii_runtime::profile::{CredentialKey, CredentialStore};
use tokio::{
    io::AsyncReadExt,
    net::{UnixListener, UnixStream},
    time::timeout,
};

const WAIT: Duration = Duration::from_secs(5);
const HOST: [u8; 32] = [1; 32];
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

#[test]
fn config_feed_keeps_the_last_snapshot_and_rejects_a_foreign_scope() {
    use octoii_core::WorkspaceId;

    fixture(async |handle, directory, socket| {
        let workspace = Some(WorkspaceId([4; 16]));
        let snapshot = ConfigSnapshot {
            workspace,
            digest: [5; 32],
            effective_json: "{}".into(),
            pending: None,
        };
        let diagnostic = ConfigDiagnostic {
            message: "Invalid configuration".into(),
            line: Some(2),
            column: Some(3),
        };
        let server = handle.spawn({
            let snapshot = snapshot.clone();
            let diagnostic = diagnostic.clone();
            async move {
                let (mut stream, call) = request(&socket).await;
                assert!(matches!(&call.credential, RpcCredential::Host(bearer) if *bearer == HOST));
                assert!(matches!(call.call, RpcCall::ObserveConfigEvents { workspace: scope } if scope == workspace));
                write_frame(&mut stream, &RpcFrame::syscall(Ok(SyscallReply::Ack))).await.unwrap();
                for event in [
                    ConfigEvent::Snapshot(snapshot.clone()),
                    ConfigEvent::Diagnostic { workspace, diagnostic },
                    ConfigEvent::Snapshot(ConfigSnapshot {
                        workspace: Some(WorkspaceId([6; 16])),
                        digest: [7; 32],
                        ..snapshot
                    }),
                ] {
                    write_frame(&mut stream, &RpcFrame::Config(Box::new(event))).await.unwrap();
                }
            }
        });

        let host = SessionHost::new(handle, operator(&directory));
        let watcher = ConfigWatcher::connect(&host.access(), workspace)
            .await
            .unwrap();
        let mut state = watcher.subscribe();
        let disconnected = state
            .wait_for(|state| !state.connected)
            .await
            .unwrap()
            .clone();
        assert_eq!(disconnected.snapshot, snapshot);
        assert_eq!(disconnected.diagnostic, Some(diagnostic));
        server.await.unwrap();
    });
}

#[test]
fn terminal_control_and_observation_bind_to_the_authenticated_proc() {
    fixture(async |handle, directory, socket| {
        let target = ProcInstance {
            proc_id: ProcId([2; 16]),
            instance_gen: 3,
        };
        let session = SessionId([4; 16]);
        let service = handle.spawn(async move {
            let (mut observation, observing) = request(&socket).await;
            assert!(matches!(
                &observing.credential, RpcCredential::Host(bearer) if *bearer == HOST
            ));
            assert!(matches!(
                observing.call,
                RpcCall::ObserveTerminal { target: ProcTarget::Exact(proc), role: TerminalRole::Observer }
                    if proc == target
            ));
            let terminal = TerminalAttachment {
                target,
                session,
                attachment_id: TerminalAttachmentId(5),
                attachment_gen: 6,
                owner_epoch: None,
                size: PtySize { cols: 80, rows: 24 },
                stream_offset: 5,
                ansi: b"ready".to_vec(),
            };
            write_frame(
                &mut observation,
                &RpcFrame::syscall(Ok(SyscallReply::Attached(terminal.clone()))),
            )
            .await
            .unwrap();

            let (mut control, controlling) = request(&socket).await;
            assert!(matches!(
                &controlling.credential, RpcCredential::Host(bearer) if *bearer == HOST
            ));
            assert!(matches!(
                controlling.call,
                RpcCall::ObserveTerminal { target: ProcTarget::Exact(proc), role: TerminalRole::Controller }
                    if proc == target
            ));
            write_frame(
                &mut control,
                &RpcFrame::syscall(Ok(SyscallReply::Attached(TerminalAttachment {
                    attachment_id: TerminalAttachmentId(7),
                    attachment_gen: 8,
                    owner_epoch: Some(9),
                    ..terminal
                }))),
            )
            .await
            .unwrap();

            let (mut input, keys) = request(&socket).await;
            assert!(matches!(
                &keys.credential, RpcCredential::Host(bearer) if *bearer == HOST
            ));
            let RpcCall::Syscall(call) = keys.call else {
                panic!("expected a terminal input request");
            };
            assert!(matches!(
                *call,
                Syscall::Keys {
                    target: proc,
                    session: attached_session,
                    attachment_id: TerminalAttachmentId(7),
                    attachment_gen: 8,
                    owner_epoch: 9,
                    keys,
                } if proc == target && attached_session == session && keys == vec![TerminalKey::Enter]
            ));
            write_frame(&mut input, &RpcFrame::syscall(Ok(SyscallReply::Sent(SendReceipt::Written))))
                .await
                .unwrap();

            let (mut resize, request) = request(&socket).await;
            assert!(matches!(
                &request.credential, RpcCredential::Host(bearer) if *bearer == HOST
            ));
            let RpcCall::Syscall(call) = request.call else {
                panic!("expected a terminal resize request");
            };
            assert!(matches!(
                *call,
                Syscall::Resize {
                    target: proc,
                    session: attached_session,
                    attachment_id: TerminalAttachmentId(7),
                    attachment_gen: 8,
                    owner_epoch: 9,
                    size: PtySize { cols: 90, rows: 25 },
                } if proc == target && attached_session == session
            ));
            write_frame(&mut resize, &RpcFrame::syscall(Ok(SyscallReply::Ack))).await.unwrap();

            let mut eof = [0_u8];
            assert_eq!(control.read(&mut eof).await.unwrap(), 0);
            assert_eq!(observation.read(&mut eof).await.unwrap(), 0);
        });

        let host = SessionHost::new(handle, operator(&directory));
        let access = host.access();
        let observer = TerminalObserver::connect(&access, target).await.unwrap();
        assert_eq!(observer.attachment().session, session);
        assert!(matches!(observer.latest(), TerminalSnapshot::Live { .. }));

        let control = TerminalControlSession::connect(&access, target)
            .await
            .unwrap();
        assert_eq!(control.attachment().session, session);
        assert_eq!(
            control.send_keys(vec![TerminalKey::Enter]).await.unwrap(),
            SendReceipt::Written
        );
        control
            .resize(PtySize { cols: 90, rows: 25 })
            .await
            .unwrap();
        drop(host);
        control.closed().await;
        assert!(matches!(
            control.send_keys(vec![TerminalKey::Enter]).await,
            Err(octoii_host::HostError::Disconnected)
        ));
        service.await.unwrap();
        observer
            .subscribe()
            .wait_for(|snapshot| *snapshot == TerminalSnapshot::NeedsRejoin)
            .await
            .unwrap();
    });
}

#[test]
fn settings_uses_only_the_injected_operator_slot_and_the_exact_review_digest() {
    fixture(async |handle, directory, socket| {
        let server = handle.spawn(async move {
            let (mut stream, rpc) = request(&socket).await;
            assert!(matches!(&rpc.credential, RpcCredential::Host(bearer) if *bearer == HOST));
            assert!(matches!(rpc.call, RpcCall::Syscall(call)
                if matches!(*call, Syscall::Settings { request: SettingsRequest::DecidePeer { id, digest, approved: false } }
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
            for (after, seq) in [(11, 12), (12, 13)] {
                let (mut stream, rpc) = request(&socket).await;
                assert!(matches!(&rpc.credential, RpcCredential::Host(bearer) if *bearer == HOST));
                assert!(
                    matches!(rpc.call, RpcCall::ObserveEntries { target: proc, after: Some(cursor) }
                    if proc == target && cursor == after)
                );
                write_frame(&mut stream, &RpcFrame::syscall(Ok(SyscallReply::Ack)))
                    .await
                    .unwrap();
                let entry = ProcEntry {
                    key: EntryKey {
                        run_id: RunId("run".into()),
                        entry_id: EntryId(seq.to_string()),
                    },
                    dispatch_id: None,
                    revision: 1,
                    timestamp_ms: None,
                    body: EntryBody::Message {
                        role: MessageRole::Assistant,
                        markdown: seq.to_string(),
                    },
                };
                write_frame(
                    &mut stream,
                    &RpcFrame::Entry(EntryFrame::Committed { seq, item: entry }),
                )
                .await
                .unwrap();
                let end = if seq == 12 {
                    EntryFrame::ResyncRequired
                } else {
                    EntryFrame::Ended
                };
                write_frame(&mut stream, &RpcFrame::Entry(end))
                    .await
                    .unwrap();
            }
        });
        let host = SessionHost::new(handle, operator(&directory));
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
