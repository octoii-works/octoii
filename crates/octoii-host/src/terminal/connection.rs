use octoii_core::{TerminalAttachment, TerminalKey};
use octoii_protocol::window::{PaneRef, TerminalControl, TerminalHistory, TerminalTarget};
use tokio::sync::{mpsc, oneshot, watch};

use crate::{
    HostError, Result,
    runtime::{AbortOnDrop, on_runtime},
    session_host::WindowAccess,
};

use super::{FrameOutcome, TerminalPresentation, TerminalSnapshot};

pub struct TerminalObserver {
    attachment: TerminalAttachment,
    state: watch::Receiver<TerminalSnapshot>,
    _task: AbortOnDrop,
}

impl TerminalObserver {
    pub async fn connect(window: &WindowAccess, pane: PaneRef) -> Result<Self> {
        let handle = window.handle.clone();
        let client = window.client.clone();
        let mut lifetime = window.lifetime.clone();
        on_runtime(&handle.clone(), async move {
            let mut feed = tokio::select! {
                biased;
                _ = lifetime.changed() => return Err(HostError::Disconnected),
                feed = client.observe_terminal(TerminalTarget::Pane(pane)) => feed?,
            };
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
        window: &WindowAccess,
        pane: PaneRef,
        before_line: u64,
        limit: u16,
    ) -> Result<TerminalHistory> {
        let client = window.client.clone();
        let mut lifetime = window.lifetime.clone();
        on_runtime(&window.handle, async move {
            tokio::select! {
                biased;
                _ = lifetime.changed() => Err(HostError::Disconnected),
                result = client.terminal_history(pane, before_line, limit) => Ok(result?),
            }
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

struct Input {
    keys: Vec<TerminalKey>,
    reply: oneshot::Sender<Result<()>>,
}

pub struct TerminalControlSession {
    control: TerminalControl,
    input: mpsc::Sender<Input>,
    _task: AbortOnDrop,
}

impl TerminalControlSession {
    pub async fn connect(window: &WindowAccess, pane: PaneRef) -> Result<Self> {
        let handle = window.handle.clone();
        let client = window.client.clone();
        let mut lifetime = window.lifetime.clone();
        on_runtime(&handle.clone(), async move {
            let mut controller = tokio::select! {
                biased;
                _ = lifetime.changed() => return Err(HostError::Disconnected),
                control = client.control_terminal(pane) => control?,
            };
            let control = controller.control();
            let (input, mut requests) = mpsc::channel::<Input>(16);
            let task = handle.spawn(async move {
                loop {
                    let input = tokio::select! {
                        biased;
                        _ = lifetime.changed() => break,
                        _ = controller.closed() => break,
                        input = requests.recv() => input,
                    };
                    let Some(Input { keys, reply }) = input else {
                        break;
                    };
                    if reply.is_closed() {
                        continue;
                    }
                    let result = tokio::select! {
                        biased;
                        _ = lifetime.changed() => Err(HostError::Disconnected),
                        result = controller.send_keys(keys) => result.map_err(HostError::from),
                    };
                    let failed = result.is_err();
                    let _ = reply.send(result);
                    if failed {
                        break;
                    }
                }
            });
            Ok(Self {
                control,
                input,
                _task: AbortOnDrop(task.abort_handle()),
            })
        })
        .await
    }

    pub fn control(&self) -> TerminalControl {
        self.control
    }

    pub fn is_connected(&self) -> bool {
        !self.input.is_closed()
    }

    pub async fn closed(&self) {
        self.input.closed().await;
    }

    pub async fn send_keys(&self, keys: Vec<TerminalKey>) -> Result<()> {
        let (reply, response) = oneshot::channel();
        self.input
            .send(Input { keys, reply })
            .await
            .map_err(|_| HostError::Disconnected)?;
        response.await.map_err(|_| HostError::Disconnected)?
    }
}

/// Terminal hints do not take control or open a viewer. Notifications are
/// transient events and never enter the snapshot or replay on a new feed.
pub struct TerminalActivity {
    state: watch::Receiver<
        std::collections::BTreeMap<octoii_core::ProcInstance, octoii_core::TerminalActivity>,
    >,
    notices: tokio::sync::broadcast::Sender<octoii_core::TerminalNotice>,
    _task: AbortOnDrop,
}

impl TerminalActivity {
    pub async fn connect(window: &WindowAccess) -> Result<Self> {
        use octoii_core::TerminalActivityFrame;
        let handle = window.handle.clone();
        let client = window.client.clone();
        let mut lifetime = window.lifetime.clone();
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
