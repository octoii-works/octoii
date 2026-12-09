//! Local authenticated transport for desktop hosts.

use std::{future::Future, pin::Pin, sync::Arc, time::Duration};

use futures_util::{StreamExt, stream};
use octoii_client::client::{OctoiiClient, RpcClientError};
use octoii_core::*;
use octoii_protocol::{
    approval::ApprovalRequest,
    attachments::ComposerAttachment,
    config_rpc::{ConfigEvent, ConfigRequest, ConfigSnapshot},
    interaction::InteractionReply,
    orchestration::{ProcReadReply, ProcReadRequest},
    rpc::{EntryFrame, SessionHealthView},
    settings::{ModelInfo, ModelSelection, SettingsReply, SettingsRequest},
    synced_home::{SyncedHomeReply, SyncedHomeRequest},
    syscall::{EntryPage, Syscall, SyscallReply, WorktreeDiff},
    terminal::TerminalHistory,
};
use tokio::{sync::watch, time::timeout};

use crate::{
    HostError, HostRuntime, Result,
    config_watcher::ConfigWatcher,
    session_host::{SessionAccess, SessionHost},
    settings_backend::SettingsBackend,
    terminal::{TerminalControlSession, TerminalObserver},
};

use super::backend::*;

const DEADLINE: Duration = Duration::from_secs(8);

pub struct LocalDaemonBackend {
    session: SessionHost,
    settings: Arc<SettingsBackend>,
    connectivity: watch::Sender<ConnectivityState>,
    _runtime: Arc<HostRuntime>,
}

impl LocalDaemonBackend {
    /// The caller supplies an authenticated client with its own credential.
    pub fn new(runtime: Arc<HostRuntime>, client: OctoiiClient) -> Self {
        let handle = runtime.handle();
        Self {
            session: SessionHost::new(handle.clone(), client.clone()),
            settings: Arc::new(SettingsBackend::new(handle, client)),
            connectivity: watch::channel(ConnectivityState::Live).0,
            _runtime: runtime,
        }
    }

    pub fn with_settings(mut self, settings: SettingsBackend) -> Self {
        self.settings = Arc::new(settings);
        self
    }

    fn syscall<T: Send + 'static>(
        &self,
        syscall: Syscall,
        extract: impl FnOnce(SyscallReply) -> Result<T> + Send + 'static,
    ) -> HostFuture<T> {
        let access = self.session.access();
        Box::pin(async move {
            access
                .call(move |client| async move {
                    let reply = timeout(DEADLINE, client.call_syscall(syscall))
                        .await
                        .map_err(|_| HostError::Timeout)??;
                    extract(reply)
                })
                .await
        })
    }

    fn ack(&self, syscall: Syscall) -> HostFuture<()> {
        self.syscall(syscall, |reply| {
            if reply == SyscallReply::Ack {
                Ok(())
            } else {
                Err(HostError::InvalidReply)
            }
        })
    }
}

impl AppBackend for LocalDaemonBackend {
    fn connectivity(&self) -> watch::Receiver<ConnectivityState> {
        self.connectivity.subscribe()
    }

    fn observe_overview(&self) -> HostFuture<OverviewFeed> {
        let access = self.session.access();
        Box::pin(async move {
            let feed = access
                .call(|client| async move { Ok(client.observe_overview().await?) })
                .await?;
            Ok(rpc_feed(&access, feed, |feed| Box::pin(feed.next_frame())))
        })
    }

    fn create_session(&self, workspace: WorkspaceId, title: String) -> HostFuture<SessionRecord> {
        self.syscall(
            Syscall::SessionCreate { workspace, title },
            move |reply| match reply {
                SyscallReply::Session(row) if row.workspace == workspace => Ok(row),
                _ => Err(HostError::InvalidReply),
            },
        )
    }

    fn spawn_proc(&self, session: SessionId, spec: SpawnRequest) -> HostFuture<ProcRecord> {
        self.syscall(Syscall::Spawn { session, spec }, move |reply| match reply {
            SyscallReply::Spawned(row) if row.session_id == session => Ok(row),
            _ => Err(HostError::InvalidReply),
        })
    }

    fn stop_proc(&self, target: ProcRef, cascade: Cascade) -> HostFuture<Vec<ProcInstance>> {
        self.syscall(Syscall::Stop { target, cascade }, |reply| match reply {
            SyscallReply::Stopped(rows) => Ok(rows),
            _ => Err(HostError::InvalidReply),
        })
    }

    fn observe_entries(&self, target: ProcInstance, after: Option<u64>) -> HostFuture<EntryStream> {
        let access = self.session.access();
        Box::pin(async move {
            let feed = access
                .call(move |client| async move { Ok(client.observe_entries(target, after).await?) })
                .await?;
            Ok(rpc_feed(&access, feed, |feed| Box::pin(feed.next_frame())))
        })
    }

    fn read_entries_before(
        &self,
        target: ProcInstance,
        before_seq: u64,
        limit: u16,
    ) -> HostFuture<EntryPage> {
        let access = self.session.access();
        Box::pin(async move {
            if limit == 0 || before_seq <= 1 {
                return Ok(EntryPage {
                    entries: vec![],
                    next_after: None,
                    cold_gap: false,
                });
            }
            access
                .call(move |client| async move {
                    timeout(DEADLINE, async move {
                        // Resident Proc sequence numbers are assigned contiguously.
                        // Pin the wanted window using the existing forward cursor.
                        let after = before_seq.saturating_sub(u64::from(limit) + 1);
                        let mut feed = client.observe_entries(target, Some(after)).await?;
                        let mut entries = Vec::new();
                        let mut cold_gap = false;
                        while let Some(frame) = feed.next_frame().await? {
                            match frame {
                                EntryFrame::Committed { seq, item } => {
                                    let seen = entries.last().map_or(after, |(seq, _)| *seq);
                                    if seq <= seen {
                                        return Err(HostError::InvalidReply);
                                    }
                                    if seq >= before_seq {
                                        break;
                                    }
                                    entries.push((seq, item));
                                    if seq == before_seq - 1 {
                                        break;
                                    }
                                }
                                EntryFrame::ColdGap => {
                                    cold_gap = true;
                                    break;
                                }
                                EntryFrame::Ended => break,
                                EntryFrame::ResyncRequired => return Err(HostError::Disconnected),
                                _ => {}
                            }
                        }
                        Ok(EntryPage {
                            entries,
                            next_after: None,
                            cold_gap,
                        })
                    })
                    .await
                    .map_err(|_| HostError::Timeout)?
                })
                .await
        })
    }

    fn send_message(
        &self,
        target: ProcInstance,
        text: String,
        attachments: Vec<ComposerAttachment>,
    ) -> HostFuture<SendOutcome> {
        let access = self.session.access();
        Box::pin(async move {
            access
                .send(target, text, attachments)
                .await
                .map(SendOutcome::Live)
        })
    }

    fn cancel_turn(&self, target: ProcInstance, dispatch: DispatchId) -> HostFuture<()> {
        let access = self.session.access();
        Box::pin(async move { access.cancel_turn(target, dispatch).await })
    }

    fn fork_session(
        &self,
        session: SessionId,
        title: String,
        spec: SpawnRequest,
    ) -> HostFuture<SessionRecord> {
        let access = self.session.access();
        Box::pin(async move {
            access
                .call(move |client| async move {
                    timeout(DEADLINE, async move {
                        let SyscallReply::Spawned(proc) = client
                            .call_syscall(Syscall::SessionFork {
                                session,
                                title,
                                spec,
                            })
                            .await?
                        else {
                            return Err(HostError::InvalidReply);
                        };
                        if proc.session_id == session {
                            return Err(HostError::InvalidReply);
                        }
                        match client
                            .call_syscall(Syscall::SessionRead {
                                session: proc.session_id,
                            })
                            .await?
                        {
                            SyscallReply::Session(row) if row.id == proc.session_id => Ok(row),
                            _ => Err(HostError::InvalidReply),
                        }
                    })
                    .await
                    .map_err(|_| HostError::Timeout)?
                })
                .await
        })
    }

    fn configure_proc(
        &self,
        target: ProcInstance,
        work: WorkMode,
        access: AccessMode,
    ) -> HostFuture<()> {
        let session = self.session.access();
        Box::pin(async move { session.configure(target, work, access).await })
    }

    fn proc_model(
        &self,
        target: ProcInstance,
        selection: Option<ModelSelection>,
    ) -> HostFuture<Option<ModelInfo>> {
        let access = self.session.access();
        Box::pin(async move { access.model(target, selection).await })
    }

    fn review_approval(&self, ticket: String) -> HostFuture<ApprovalRequest> {
        self.syscall(
            Syscall::ReviewApproval {
                ticket: ticket.clone(),
            },
            move |reply| match reply {
                SyscallReply::ApprovalReview(review)
                    if review.matches_ticket()
                        && ticket == format!("{}/{}", review.ticket.session, review.ticket.id) =>
                {
                    Ok(review)
                }
                _ => Err(HostError::InvalidReply),
            },
        )
    }

    fn decide_approval(
        &self,
        ticket: String,
        approved: bool,
        review_digest: [u8; 32],
    ) -> HostFuture<()> {
        self.ack(Syscall::DecideApproval {
            ticket,
            approved,
            review_digest,
        })
    }

    fn respond_interaction(
        &self,
        request_id: String,
        response: InteractionReply,
    ) -> HostFuture<()> {
        let access = self.session.access();
        Box::pin(async move {
            access
                .call(move |client| async move {
                    Ok(client.respond_interaction(request_id, response).await?)
                })
                .await
        })
    }

    fn observe_config(&self, workspace: Option<WorkspaceId>) -> HostFuture<ConfigStream> {
        let access = self.session.access();
        Box::pin(async move {
            let watcher = ConfigWatcher::connect(&access, workspace).await?;
            let state = watcher.subscribe();
            let changes = watch_feed(watcher, state);
            let feed = changes
                .scan(None, move |previous, state| {
                    let event = if !state.connected {
                        None
                    } else if previous.as_ref() == Some(&state.snapshot) {
                        Some(state.diagnostic.map(|diagnostic| {
                            Ok(ConfigEvent::Diagnostic {
                                workspace,
                                diagnostic,
                            })
                        }))
                    } else {
                        *previous = Some(state.snapshot.clone());
                        Some(Some(Ok(ConfigEvent::Snapshot(state.snapshot))))
                    };
                    std::future::ready(event)
                })
                .filter_map(std::future::ready);
            Ok(Box::pin(feed) as ConfigStream)
        })
    }

    fn approve_workspace_config(
        &self,
        workspace: WorkspaceId,
        digest: [u8; 32],
    ) -> HostFuture<ConfigSnapshot> {
        let access = self.session.access();
        Box::pin(async move {
            access
                .config(ConfigRequest::ApproveWorkspace { workspace, digest })
                .await
        })
    }

    fn read_artifact(&self, session: SessionId, pointer: ArtifactPointer) -> HostFuture<Vec<u8>> {
        let access = self.session.access();
        Box::pin(async move { access.read_artifact(session, pointer).await })
    }

    fn read_mailbox(
        &self,
        target: ProcInstance,
        include_mailbox: bool,
    ) -> HostFuture<ProcReadReply> {
        self.syscall(
            Syscall::MailboxRead(ProcReadRequest {
                target: ProcTarget::Exact(target),
                include_mailbox,
                tail_lines: None,
            }),
            move |reply| match reply {
                SyscallReply::MailboxRead(reply)
                    if reply.process.instance == target && reply.validate().is_ok() =>
                {
                    Ok(*reply)
                }
                _ => Err(HostError::InvalidReply),
            },
        )
    }

    fn read_worktree_diff(&self, target: ProcRef) -> HostFuture<WorktreeDiff> {
        self.syscall(Syscall::ReadWorktreeDiff { target }, |reply| match reply {
            SyscallReply::WorktreeDiff(diff) => Ok(diff),
            _ => Err(HostError::InvalidReply),
        })
    }

    fn observe_session_health(&self, session: SessionId) -> HostFuture<SessionHealthStream> {
        let access = self.session.access();
        Box::pin(async move {
            let feed = access
                .call(
                    move |client| async move { Ok(client.observe_session_health(session).await?) },
                )
                .await?;
            let stream = rpc_feed(&access, feed, |feed| Box::pin(feed.next_frame()));
            Ok(
                Box::pin(stream.map(|event| event.map(|event| event.health)))
                    as SessionHealthStream,
            )
        })
    }

    fn recover_session_writer(&self, session: SessionId) -> HostFuture<SessionHealthView> {
        let access = self.session.access();
        Box::pin(async move {
            access
                .call(
                    move |client| async move { Ok(client.recover_session_writer(session).await?) },
                )
                .await
        })
    }

    fn observe_terminal(&self, target: ProcInstance) -> HostFuture<TerminalObserverHandle> {
        let access = self.session.access();
        Box::pin(async move {
            let observer = TerminalObserver::connect(&access, target).await?;
            let state = observer.subscribe();
            Ok(Box::pin(watch_feed(observer, state).map(Ok)) as TerminalObserverHandle)
        })
    }

    fn control_terminal(&self, target: ProcInstance) -> HostFuture<TerminalControlHandle> {
        let access = self.session.access();
        Box::pin(async move {
            Ok(Arc::new(LocalTerminalControl(Arc::new(
                TerminalControlSession::connect(&access, target).await?,
            ))) as TerminalControlHandle)
        })
    }

    fn read_terminal_history(
        &self,
        session: SessionId,
        target: ProcInstance,
        before_line: u64,
        limit: u16,
    ) -> HostFuture<TerminalHistory> {
        let access = self.session.access();
        Box::pin(async move {
            TerminalObserver::history(&access, session, target, before_line, limit).await
        })
    }

    fn settings_request(&self, request: SettingsRequest) -> HostFuture<SettingsReply> {
        let settings = self.settings.clone();
        Box::pin(async move { settings.request(request).await })
    }

    fn preferences(&self) -> HostFuture<Preferences> {
        self.syscall(Syscall::Preferences, |reply| match reply {
            SyscallReply::Preferences(preferences) => Ok(preferences),
            _ => Err(HostError::InvalidReply),
        })
    }

    fn synced_home(&self, request: SyncedHomeRequest) -> HostFuture<SyncedHomeReply> {
        let access = self.session.access();
        Box::pin(async move {
            access
                .call(move |client| async move { Ok(client.synced_home(request).await?) })
                .await
        })
    }
}

type FrameRead<'a, T> =
    Pin<Box<dyn Future<Output = std::result::Result<Option<T>, RpcClientError>> + Send + 'a>>;

fn rpc_feed<S: Send + 'static, T: Send + 'static>(
    access: &SessionAccess,
    feed: S,
    read: for<'a> fn(&'a mut S) -> FrameRead<'a, T>,
) -> HostStream<T> {
    Box::pin(stream::unfold(
        Some((feed, access.lifetime.clone())),
        move |state| async move {
            let (mut feed, mut lifetime) = state?;
            tokio::select! {
                biased;
                _ = lifetime.changed() => None,
                event = read(&mut feed) => match event {
                    Ok(Some(event)) => Some((Ok(event), Some((feed, lifetime)))),
                    Ok(None) => None,
                    Err(error) => Some((Err(error.into()), None)),
                }
            }
        },
    ))
}

fn watch_feed<O: Send + 'static, T: Clone + Send + Sync + 'static>(
    owner: O,
    state: watch::Receiver<T>,
) -> impl futures_util::Stream<Item = T> + Send {
    stream::unfold(
        (owner, state, true),
        |(owner, mut state, initial)| async move {
            if !initial && state.changed().await.is_err() {
                return None;
            }
            let snapshot = state.borrow_and_update().clone();
            Some((snapshot, (owner, state, false)))
        },
    )
}

struct LocalTerminalControl(Arc<TerminalControlSession>);

impl TerminalControl for LocalTerminalControl {
    fn is_connected(&self) -> bool {
        self.0.is_connected()
    }

    fn send_keys(&self, keys: Vec<TerminalKey>) -> HostFuture<SendReceipt> {
        let control = self.0.clone();
        Box::pin(async move { control.send_keys(keys).await })
    }

    fn resize(&self, size: PtySize) -> HostFuture<()> {
        let control = self.0.clone();
        Box::pin(async move { control.resize(size).await })
    }
}

#[cfg(any(target_os = "linux", all(target_os = "macos", feature = "os-keychain")))]
impl LocalDaemonBackend {
    /// Connect to a running resident with the profile's provisioned operator bearer.
    pub fn connect_profile(
        runtime: Arc<HostRuntime>,
        directory: std::path::PathBuf,
    ) -> Result<Self> {
        let client = runtime.handle().block_on(async {
            // Keychain access may show a system authorization prompt.
            let profile = timeout(
                Duration::from_secs(30),
                tokio::task::spawn_blocking(move || profile_client(&directory)),
            )
            .await
            .map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "timed out reading the profile operator credential",
                )
            })?;
            let client = profile??;
            client.list_workspaces().await?;
            Ok::<_, HostError>(client)
        })?;
        Ok(Self::new(runtime, client))
    }
}

#[cfg(any(target_os = "linux", all(target_os = "macos", feature = "os-keychain")))]
fn profile_client(directory: &std::path::Path) -> Result<OctoiiClient> {
    use octoii_protocol::rpc::{RpcCredential, SOCKET_NAME};

    let directory = directory.canonicalize()?;
    #[cfg(target_os = "macos")]
    let bearer = {
        use octoii_runtime::profile::keychain::{ClientKind, OsCredentialStore};
        ClientKind::Cli
            .slot(&directory)
            .load_32(&OsCredentialStore::selected())?
    };
    #[cfg(target_os = "linux")]
    let bearer = {
        use octoii_runtime::profile::{CredentialKey, linux::OsCredentialStore};
        CredentialKey::host(&directory).load_32(&OsCredentialStore::rpc_only())?
    };
    Ok(OctoiiClient::new(
        directory.join(SOCKET_NAME),
        RpcCredential::Host(bearer),
    ))
}
