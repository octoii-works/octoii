use octoii_core::Preferences;
use octoii_script::config::CheckedConfig;
use octoii_storage::{ReadView, Volume};
use serde::{Deserialize, Serialize};

use super::{Result, StateStore, decode, host_error, put};

const PREFERENCES: &[u8] = b"octoii/preferences/v1";
const APPROVED_SCRIPTS: &[u8] = b"octoii/approved-scripts/v1";

#[derive(Deserialize, Serialize)]
pub(crate) struct ApprovedScripts {
    pub(crate) config: CheckedConfig,
    pub(crate) approved_at_ms: u64,
}

impl StateStore {
    pub(crate) async fn preferences(&self) -> Result<Preferences> {
        let view = self.volumes.open_view(Volume::Catalog).await?;
        let preferences: Preferences = view
            .get(PREFERENCES)
            .await?
            .as_deref()
            .map(decode)
            .transpose()?
            .unwrap_or_default();
        preferences.validate()?;
        Ok(preferences)
    }

    pub(crate) async fn set_preferences(&self, preferences: &Preferences) -> Result<()> {
        preferences.validate()?;
        self.commit(
            Volume::Catalog,
            vec![put(PREFERENCES.to_vec().into(), preferences)?],
        )
        .await
    }

    pub(crate) async fn approved_scripts(&self) -> Result<Option<ApprovedScripts>> {
        let view = self.volumes.open_view(Volume::Catalog).await?;
        view.get(APPROVED_SCRIPTS)
            .await?
            .as_deref()
            .map(|bytes| serde_json::from_slice(bytes).map_err(host_error))
            .transpose()
    }

    pub(crate) async fn approved_config(&self) -> Result<Option<CheckedConfig>> {
        Ok(self
            .approved_scripts()
            .await?
            .map(|approved| approved.config))
    }

    pub(crate) async fn approve_config(
        &self,
        config: CheckedConfig,
        approved_at_ms: u64,
    ) -> Result<()> {
        // Use the same data representation as the approved Snapshot IPC. In
        // particular script registrations may include JSON-typed picker data.
        let value = serde_json::to_vec(&ApprovedScripts {
            config,
            approved_at_ms,
        })
        .map_err(host_error)?;
        self.commit(
            Volume::Catalog,
            vec![octoii_storage::WriteOp::Put {
                key: APPROVED_SCRIPTS.to_vec().into(),
                value: value.into(),
                blobs: Vec::new(),
            }],
        )
        .await
    }
}
