//! Subscribe to the authenticated configuration for one scope.

use std::time::Duration;

use octoii_core::WorkspaceId;
use octoii_protocol::config_rpc::{ConfigDiagnostic, ConfigEvent, ConfigSnapshot};
use tokio::{sync::watch, time::timeout};

use crate::{HostError, Result, runtime::AbortOnDrop, session_host::SessionAccess};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfigState {
    pub snapshot: ConfigSnapshot,
    pub diagnostic: Option<ConfigDiagnostic>,
    pub connected: bool,
}

pub struct ConfigWatcher {
    state: watch::Receiver<ConfigState>,
    _task: AbortOnDrop,
}

impl ConfigWatcher {
    pub async fn connect(access: &SessionAccess, workspace: Option<WorkspaceId>) -> Result<Self> {
        let handle = access.handle.clone();
        let mut lifetime = access.lifetime.clone();
        access
            .call(move |client| async move {
                let mut feed = client.observe_config_events(workspace).await?;
                let initial = timeout(Duration::from_secs(5), feed.next_frame())
                    .await
                    .map_err(|_| HostError::Timeout)??;
                let Some(ConfigEvent::Snapshot(snapshot)) = initial else {
                    return Err(HostError::InvalidReply);
                };
                let (published, state) = watch::channel(ConfigState {
                    snapshot,
                    diagnostic: None,
                    connected: true,
                });
                let publish = Subscription(published);
                let task = handle.spawn(async move {
                    loop {
                        let event = tokio::select! {
                            biased;
                            _ = lifetime.changed() => break,
                            event = feed.next_frame() => event,
                        };
                        let Ok(Some(event)) = event else {
                            break;
                        };
                        publish.0.send_modify(|state| match event {
                            ConfigEvent::Snapshot(snapshot) => {
                                state.snapshot = snapshot;
                                state.diagnostic = None;
                            }
                            ConfigEvent::Diagnostic { diagnostic, .. } => {
                                state.diagnostic = Some(diagnostic);
                            }
                        });
                    }
                });
                Ok(Self {
                    state,
                    _task: AbortOnDrop(task.abort_handle()),
                })
            })
            .await
    }

    pub fn subscribe(&self) -> watch::Receiver<ConfigState> {
        self.state.clone()
    }

    pub fn latest(&self) -> ConfigState {
        self.state.borrow().clone()
    }
}

struct Subscription(watch::Sender<ConfigState>);

impl Drop for Subscription {
    fn drop(&mut self) {
        self.0.send_modify(|state| state.connected = false);
    }
}
