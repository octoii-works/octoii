use std::future::Future;

use octoii_client::client::OctoiiClient;
use octoii_core::{
    ProcInstance, ProcTarget, PtySize, SendReceipt, SessionId, TerminalAttachment, TerminalFrame,
    TerminalKey, TerminalRole,
};
use octoii_protocol::terminal::TerminalHistory;
use tokio::sync::watch;

use crate::{
    HostError, Result,
    runtime::{AbortOnDrop, on_runtime},
    session_host::SessionAccess,
};

use super::{FrameOutcome, TerminalPresentation, TerminalSnapshot};

pub struct TerminalObserver {
    attachment: TerminalAttachment,
    state: watch::Receiver<TerminalSnapshot>,
    _task: AbortOnDrop,
}

impl TerminalObserver {
    pub async fn connect(access: &SessionAccess, target: ProcInstance) -> Result<Self> {
        let handle = access.handle.clone();
        let mut lifetime = access.lifetime.clone();
        access
            .call(move |client| async move {
                let mut feed = client
                    .observe_terminal(ProcTarget::Exact(target), TerminalRole::Observer)
                    .await?;
                let attachment = feed.attachment.clone();
                let mut presentation = TerminalPresentation::start(&attachment)?;
                let fence = presentation.fence();
                let (publish, state) = watch::channel(presentation.snapshot());
                let clear = ClearSnapshot(publish);
                let task = handle.spawn(async move {
                    loop {
                        let frame = tokio::select! {
                            biased;
                            _ = lifetime.changed() => break,
                            frame = feed.next_frame() => frame,
                        };
                        let Ok(Some(frame)) = frame else {
                            break;
                        };
                        if presentation.apply(&fence, &frame) != FrameOutcome::Applied {
                            break;
                        }
                        let current = presentation.snapshot();
                        clear.0.send_if_modified(|last| {
                            if *last == current {
                                return false;
                            }
                            *last = current;
                            true
                        });
                    }
                });
                Ok(Self {
                    attachment,
                    state,
                    _task: AbortOnDrop(task.abort_handle()),
                })
            })
            .await
    }

    pub fn attachment(&self) -> &TerminalAttachment {
        &self.attachment
    }

    pub fn subscribe(&self) -> watch::Receiver<TerminalSnapshot> {
        self.state.clone()
    }

    pub fn latest(&self) -> TerminalSnapshot {
        self.state.borrow().clone()
    }

    pub async fn history(
        access: &SessionAccess,
        session: SessionId,
        target: ProcInstance,
        before_line: u64,
        limit: u16,
    ) -> Result<TerminalHistory> {
        access
            .call(move |client| async move {
                Ok(client
                    .terminal_history(session, target, before_line, limit)
                    .await?)
            })
            .await
    }
}

struct ClearSnapshot(watch::Sender<TerminalSnapshot>);

impl Drop for ClearSnapshot {
    fn drop(&mut self) {
        self.0.send_replace(TerminalSnapshot::NeedsRejoin);
    }
}

/// The resident grants control to one exact attachment. Leaving the Host or
/// dropping the controller closes its feed and releases the resident seat.
pub struct TerminalControlSession {
    attachment: TerminalAttachment,
    lifetime: watch::Receiver<()>,
    access: SessionAccess,
    _task: AbortOnDrop,
}

impl TerminalControlSession {
    pub async fn connect(access: &SessionAccess, target: ProcInstance) -> Result<Self> {
        let owner = access.clone();
        access
            .call(move |client| async move {
                let mut feed = client
                    .observe_terminal(ProcTarget::Exact(target), TerminalRole::Controller)
                    .await?;
                let attachment = feed.attachment.clone();
                if attachment.owner_epoch.is_none() {
                    return Err(HostError::TerminalBusy);
                }
                let lifetime = feed.lifetime();
                let mut host = owner.lifetime.clone();
                let task = owner.handle.spawn(async move {
                    loop {
                        let frame = tokio::select! {
                            biased;
                            _ = host.changed() => break,
                            frame = feed.next_frame() => frame,
                        };
                        match frame {
                            Ok(Some(TerminalFrame::ResyncRequired)) | Ok(None) | Err(_) => break,
                            Ok(Some(_)) => {}
                        }
                    }
                });
                Ok(Self {
                    attachment,
                    lifetime,
                    access: owner,
                    _task: AbortOnDrop(task.abort_handle()),
                })
            })
            .await
    }

    pub fn attachment(&self) -> &TerminalAttachment {
        &self.attachment
    }

    pub fn is_connected(&self) -> bool {
        self.lifetime.has_changed().is_ok() && self.access.lifetime.has_changed().is_ok()
    }

    pub async fn closed(&self) {
        let mut host = self.access.lifetime.clone();
        let mut terminal = self.lifetime.clone();
        tokio::select! {
            _ = host.changed() => {}
            _ = terminal.changed() => {}
        }
    }

    pub async fn send_keys(&self, keys: Vec<TerminalKey>) -> Result<SendReceipt> {
        self.call(move |client, attachment| async move {
            Ok(client.terminal_keys(&attachment, keys).await?)
        })
        .await
    }

    pub async fn resize(&self, size: PtySize) -> Result<()> {
        self.call(move |client, attachment| async move {
            Ok(client.resize_terminal(&attachment, size).await?)
        })
        .await
    }

    async fn call<T, F>(
        &self,
        request: impl FnOnce(OctoiiClient, TerminalAttachment) -> F + Send + 'static,
    ) -> Result<T>
    where
        T: Send + 'static,
        F: Future<Output = Result<T>> + Send + 'static,
    {
        let attachment = self.attachment.clone();
        let mut lifetime = self.lifetime.clone();
        self.access
            .call(move |client| async move {
                tokio::select! {
                    biased;
                    _ = lifetime.changed() => Err(HostError::Disconnected),
                    result = request(client, attachment) => result,
                }
            })
            .await
    }
}

/// Terminal hints do not take control or open an attachment. Notifications are
/// transient events and never enter the snapshot or replay on a new feed.
pub struct TerminalActivity {
    state: watch::Receiver<
        std::collections::BTreeMap<octoii_core::ProcInstance, octoii_core::TerminalActivity>,
    >,
    notices: tokio::sync::broadcast::Sender<octoii_core::TerminalNotice>,
    _task: AbortOnDrop,
}

impl TerminalActivity {
    pub async fn connect(access: &SessionAccess) -> Result<Self> {
        use octoii_core::TerminalActivityFrame;
        let handle = access.handle.clone();
        let client = access.client.clone();
        let mut lifetime = access.lifetime.clone();
        on_runtime(&handle.clone(), async move {
            let mut feed = tokio::select! {
                biased;
                _ = lifetime.changed() => return Err(HostError::Disconnected),
                feed = client.observe_terminal_activity() => feed?,
            };
            let snapshot = tokio::select! {
                biased;
                _ = lifetime.changed() => return Err(HostError::Disconnected),
                frame = tokio::time::timeout(std::time::Duration::from_secs(5), feed.next_frame()) => {
                    frame.map_err(|_| HostError::Timeout)??
                }
            };
            let Some(TerminalActivityFrame::Snapshot(snapshot)) = snapshot else {
                return Err(HostError::InvalidReply);
            };
            let (publish, state) = watch::channel(snapshot.into_iter().map(|row| (row.target, row)).collect());
            let publish = ActivitySubscription(publish);
            let (notices, _) = tokio::sync::broadcast::channel(64);
            let notify = notices.clone();
            let task = handle.spawn(async move {
                loop {
                    let frame = tokio::select! {
                        biased;
                        _ = lifetime.changed() => break,
                        frame = feed.next_frame() => frame,
                    };
                    let Ok(Some(frame)) = frame else { break; };
                    match frame {
                        TerminalActivityFrame::Snapshot(rows) => {
                            publish.0.send_replace(rows.into_iter().map(|row| (row.target, row)).collect());
                        }
                        TerminalActivityFrame::Updated(row) => {
                            publish.0.send_modify(|rows| { rows.insert(row.target, row); });
                        }
                        TerminalActivityFrame::Removed(target) => {
                            publish.0.send_if_modified(|rows| rows.remove(&target).is_some());
                        }
                        TerminalActivityFrame::Notification(notice) => {
                            let _ = notify.send(notice);
                        }
                    }
                }
            });
            Ok(Self { state, notices, _task: AbortOnDrop(task.abort_handle()) })
        }).await
    }

    pub fn subscribe(&self) -> watch::Receiver<ActivityRows> {
        self.state.clone()
    }

    pub fn subscribe_notices(
        &self,
    ) -> tokio::sync::broadcast::Receiver<octoii_core::TerminalNotice> {
        self.notices.subscribe()
    }
}

pub type ActivityRows =
    std::collections::BTreeMap<octoii_core::ProcInstance, octoii_core::TerminalActivity>;

struct ActivitySubscription(watch::Sender<ActivityRows>);

impl Drop for ActivitySubscription {
    fn drop(&mut self) {
        self.0.send_modify(|rows| rows.clear());
    }
}
