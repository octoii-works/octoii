use bytes::Bytes;
use octoii_storage::keys::{PREFERENCES_KEY, PROVIDER_KEY_PREFIX};
use octoii_storage::{ReadView, Volume};
use {
    octoii_core::Preferences,
    octoii_protocol::settings::{PreferenceChange, ProviderKey},
};

use super::{Result, StateStore, host_error, put_typed, records};

fn provider_key_path(provider: &str) -> Vec<u8> {
    [PROVIDER_KEY_PREFIX, provider.as_bytes()].concat()
}

impl StateStore {
    pub(super) async fn enroll_provider_secrets(&mut self, create: bool) -> Result<()> {
        use super::{StoreHostId, VolumeReadAccess};

        let volume = Volume::Secrets;
        let id = self.volumes.volume_id(volume);
        if self.volumes.substrate_mut().is_enrolled(id) {
            return Ok(());
        }
        let grant = if create {
            self.enrollment.credentials(id.0).map_err(host_error)?
        } else if let Some(grant) = self
            .enrollment
            .existing_credentials(id.0)
            .map_err(host_error)?
        {
            grant
        } else {
            return Ok(());
        };
        self.volumes.substrate_mut().enroll(
            volume.spec(StoreHostId(grant.authority)),
            VolumeReadAccess {
                volume: id,
                authority: grant.authority,
                trusted_roster: grant.trusted_roster,
                device: grant.device,
                recipient_seed: &grant.recipient_seed,
                rosters: &grant.rosters,
                envelopes: &grant.envelopes,
                strict: true,
            },
            Some(&grant.signer),
        )?;
        self.volumes.open_volume(volume).await?;
        Ok(())
    }

    pub(crate) async fn provider_key_status(&self, providers: &[&str]) -> Result<Vec<bool>> {
        let view = match self.volumes.open_view(Volume::Secrets).await {
            Ok(view) => view,
            Err(octoii_storage::StoreError::Unauthorized) => {
                return Ok(vec![false; providers.len()]);
            }
            Err(error) => return Err(error.into()),
        };
        let mut configured = Vec::with_capacity(providers.len());
        for provider in providers {
            let value = view.get(&provider_key_path(provider)).await?;
            configured.push(value.is_some());
        }
        Ok(configured)
    }

    pub(crate) async fn provider_key(&self, provider: &str) -> Result<Option<ProviderKey>> {
        let view = match self.volumes.open_view(Volume::Secrets).await {
            Ok(view) => view,
            Err(octoii_storage::StoreError::Unauthorized) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        view.get(&provider_key_path(provider))
            .await?
            .map(|bytes| {
                String::from_utf8(bytes.to_vec())
                    .map(ProviderKey)
                    .map_err(|_| host_error("invalid stored provider credential"))
            })
            .transpose()
    }

    pub(crate) async fn set_provider_key(
        &mut self,
        provider: &str,
        key: ProviderKey,
    ) -> Result<()> {
        self.enroll_provider_secrets(true).await?;
        self.commit(
            Volume::Secrets,
            vec![octoii_storage::WriteOp::Put {
                key: provider_key_path(provider).into(),
                value: Bytes::from_owner(key),
                blobs: Vec::new(),
            }],
        )
        .await
    }

    pub(crate) async fn preferences(&self) -> Result<Preferences> {
        let view = self.volumes.open_view(Volume::Catalog).await?;
        let preferences: Preferences = view
            .get(PREFERENCES_KEY)
            .await?
            .as_deref()
            .map(|bytes| records::PREFERENCES.decode(bytes))
            .transpose()?
            .unwrap_or_default();
        preferences.validate()?;
        Ok(preferences)
    }

    pub(crate) async fn set_preferences(&self, preferences: &Preferences) -> Result<()> {
        preferences.validate()?;
        self.commit(
            Volume::Catalog,
            vec![put_typed(
                Bytes::from_static(PREFERENCES_KEY),
                records::PREFERENCES,
                preferences,
            )?],
        )
        .await
    }

    pub(crate) async fn change_preference(&self, change: PreferenceChange) -> Result<Preferences> {
        let volume = Volume::Catalog;
        let lease = self.volumes.acquire_lease(volume, super::LEASE_MS).await?;
        let view = self.volumes.open_view(volume).await?;
        let mut preferences: Preferences = view
            .get(PREFERENCES_KEY)
            .await?
            .as_deref()
            .map(|bytes| records::PREFERENCES.decode(bytes))
            .transpose()?
            .unwrap_or_default();
        change.apply(&mut preferences);
        preferences.validate()?;
        let write = put_typed(
            Bytes::from_static(PREFERENCES_KEY),
            records::PREFERENCES,
            &preferences,
        )?;
        self.volumes
            .commit(volume, &lease, Some(view.cursor()), vec![write])
            .await?;
        Ok(preferences)
    }
}
