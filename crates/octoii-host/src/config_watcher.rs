//! Push-driven approved configuration state.

use octoii_client::client::OctoiiClient;
use octoii_protocol::config::{ConfigDiagnostic, ConfigEvent, ConfigSnapshot};
use std::time::Duration;

use tokio::{runtime::Handle, sync::watch, time::timeout};

use crate::{
    HostError, Result,
    runtime::{AbortOnDrop, on_runtime},
};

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
    pub async fn connect(handle: Handle, operator: OctoiiClient) -> Result<Self> {
        on_runtime(&handle.clone(), async move {
            let mut feed = operator.observe_config_events().await?;
            let Some(ConfigEvent::Snapshot(snapshot)) =
                timeout(Duration::from_secs(5), feed.next())
                    .await
                    .map_err(|_| HostError::Timeout)??
            else {
                return Err(HostError::InvalidReply);
            };
            let (state_tx, state) = watch::channel(ConfigState {
                snapshot,
                diagnostic: None,
                connected: true,
            });
            let publish = ConfigSubscription(state_tx);
            let task = handle.spawn(async move {
                while let Ok(Some(event)) = feed.next().await {
                    publish.0.send_modify(|state| match event {
                        ConfigEvent::Snapshot(snapshot) => {
                            state.snapshot = snapshot;
                            state.diagnostic = None;
                        }
                        ConfigEvent::Diagnostic(diagnostic) => state.diagnostic = Some(diagnostic),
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

struct ConfigSubscription(watch::Sender<ConfigState>);

impl Drop for ConfigSubscription {
    fn drop(&mut self) {
        self.0.send_modify(|state| state.connected = false);
    }
}
