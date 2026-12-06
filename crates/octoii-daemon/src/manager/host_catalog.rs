//! Publish and project the encrypted signed Host Catalog for the resident daemon.

use octoii_core::{GateError, HostContact, HostId, HostProfile};

use super::{ProcManager, Result, State, host_error};
use crate::exec_peer::ExecEndpoint;

impl ProcManager {
    pub(crate) async fn install_exec_endpoint(&mut self, endpoint: ExecEndpoint) -> Result<()> {
        {
            let mut state = self.state.lock().await;
            endpoint
                .replace_contacts(state.store.host_contacts().await?)
                .map_err(host_error)?;
            state.host_directory = endpoint.directory();
            state.mesh_endpoint = Some(endpoint.clone());
        }
        self.exec_endpoint = Some(endpoint);
        self.refresh_host_contacts().await
    }

    pub(crate) async fn refresh_host_contacts(&self) -> Result<()> {
        let endpoint = self.exec_endpoint().ok_or_else(unavailable)?;
        let state = self.state.lock().await;
        state.ensure_writer()?;
        let contacts = state.store.host_contacts().await?;
        let previous = contacts
            .iter()
            .find(|contact| contact.host_id == state.kernel.host());
        let profile = previous.map_or_else(
            || endpoint.default_profile(),
            |contact| contact.profile.clone(),
        );
        let pinned_endpoint = previous.and_then(|contact| contact.pinned_endpoint.clone());
        let issued_ms = previous.map_or(self.now(), |contact| {
            self.now().max(contact.issued_ms.saturating_add(1))
        });
        let contact = endpoint
            .signed_contact(profile, pinned_endpoint, issued_ms)
            .map_err(host_error)?;
        let changed = previous.is_none_or(|current| {
            let mut advertised = contact.profile.clone();
            advertised.updated_at_ms = current.profile.updated_at_ms;
            current.profile != advertised
                || current.endpoints != contact.endpoints
                || current.allow_relay != contact.allow_relay
                || current.pinned_endpoint != contact.pinned_endpoint
        });
        let updated = if changed {
            state.store.put_host_contact(&contact).await?;
            state.store.host_contacts().await?
        } else {
            contacts
        };
        endpoint.replace_contacts(updated).map_err(host_error)
    }

    pub(crate) async fn accept_host_contact(
        &self,
        expected: HostId,
        contact: HostContact,
    ) -> Result<()> {
        let endpoint = self.exec_endpoint().ok_or_else(unavailable)?;
        let state = self.state.lock().await;
        state.ensure_writer()?;
        if expected != contact.host_id || expected == state.kernel.host() {
            return Err(GateError::Unauthorized.into());
        }
        state.store.put_host_contact(&contact).await?;
        endpoint
            .replace_contacts(state.store.host_contacts().await?)
            .map_err(host_error)
    }

    pub(crate) async fn remove_host_contact(&self, host: HostId) -> Result<()> {
        let endpoint = self.exec_endpoint().ok_or_else(unavailable)?;
        let state = self.state.lock().await;
        if host == state.kernel.host() {
            return Err(
                GateError::InvalidRequest("cannot remove the local Host contact".into()).into(),
            );
        }
        endpoint.disconnect_peer(host);
        state.ensure_writer()?;
        state.store.remove_host_contact(host).await?;
        endpoint
            .replace_contacts(state.store.host_contacts().await?)
            .map_err(host_error)
    }

    pub(crate) async fn host_profiles(&self) -> Result<Vec<HostProfile>> {
        self.state.lock().await.host_profiles().await
    }
}

impl State {
    pub(super) fn local_host_contact(&self) -> Result<HostContact> {
        self.host_directory
            .get(self.kernel.host())
            .ok_or_else(|| GateError::UnknownHost.into())
    }

    pub(super) async fn host_profiles(&self) -> Result<Vec<HostProfile>> {
        let endpoint = self.mesh_endpoint.as_ref().ok_or_else(unavailable)?;
        let local = self.kernel.host();
        let contacts = self.store.host_contacts().await?;
        let mut profiles = Vec::new();
        for mut contact in contacts {
            if contact.host_id != local && !endpoint.enrolled(contact.host_id) {
                continue;
            }
            // Connectivity comes from authenticated connections. A signed
            // contact advertises candidate routes, not proof of being online.
            contact.profile.online =
                contact.host_id == local || endpoint.connected(contact.host_id);
            profiles.push(contact.profile);
        }
        profiles.sort_by(|left, right| {
            left.name
                .cmp(&right.name)
                .then(left.host_id.cmp(&right.host_id))
        });
        Ok(profiles)
    }
}

fn unavailable() -> GateError {
    GateError::Unsupported("Host mesh endpoint is unavailable".into())
}
