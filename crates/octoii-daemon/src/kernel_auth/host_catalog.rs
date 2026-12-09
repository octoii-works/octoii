//! Publish and project the encrypted signed Host Catalog for the resident daemon.

use octoii_core::{GateError, HostContact, HostId, HostProfile};

use crate::peer_mesh::transport::ExecEndpoint;
use crate::{
    exec::{ExecContext, ProcManager, Result},
    store::host_error,
};

impl ProcManager {
    pub(crate) async fn install_exec_endpoint(&mut self, endpoint: ExecEndpoint) -> Result<()> {
        {
            let state = self.state.clone();
            endpoint
                .replace_contacts(state.store.host_contacts().await?)
                .map_err(host_error)?;
            state
                .host_directory
                .update(|directory| *directory = endpoint.directory());
            state
                .mesh_endpoint
                .update(|active| *active = Some(endpoint.clone()));
        }
        self.exec_endpoint = Some(endpoint);
        self.refresh_host_contacts().await
    }

    pub(crate) async fn refresh_host_contacts(&self) -> Result<()> {
        let endpoint = self.exec_endpoint().ok_or_else(unavailable)?;
        let state = self.state.clone();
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
        endpoint.replace_contacts(updated).map_err(host_error)?;
        if changed {
            state.kernel.overview_changed();
        }
        Ok(())
    }

    pub(crate) async fn accept_host_contact(
        &self,
        expected: HostId,
        contact: HostContact,
    ) -> Result<()> {
        let endpoint = self.exec_endpoint().ok_or_else(unavailable)?;
        let state = self.state.clone();
        state.ensure_writer()?;
        if expected != contact.host_id || expected == state.kernel.host() {
            return Err(GateError::Unauthorized.into());
        }
        state.store.put_host_contact(&contact).await?;
        endpoint
            .replace_contacts(state.store.host_contacts().await?)
            .map_err(host_error)?;
        state.kernel.overview_changed();
        Ok(())
    }

    pub(crate) async fn set_local_host_label(&self, label: String) -> Result<()> {
        let endpoint = self.exec_endpoint().ok_or_else(unavailable)?;
        if !endpoint.can_edit_name() {
            return Err(GateError::Unsupported(
                "Host name is set in its provisioned configuration".into(),
            )
            .into());
        }
        if !HostProfile::valid_name(&label) {
            return Err(GateError::InvalidRequest(
                "Use 1–63 ASCII letters, digits, hyphens or underscores. Start with a letter or digit.".into(),
            ).into());
        }
        let state = self.state.clone();
        state.ensure_writer()?;
        let previous = state.local_host_contact()?;
        if previous.profile.name == label {
            return Ok(());
        }
        let mut contacts = state.store.host_contacts().await?;
        if contacts.iter().any(|contact| {
            contact.host_id != previous.host_id && contact.profile.name.eq_ignore_ascii_case(&label)
        }) {
            return Err(GateError::AlreadyExists.into());
        }
        let mut profile = previous.profile;
        profile.name = label;
        let issued_ms = self.now().max(previous.issued_ms.saturating_add(1));
        let updated = endpoint
            .signed_contact(profile, previous.pinned_endpoint, issued_ms)
            .map_err(host_error)?;
        state.store.put_host_contact(&updated).await?;
        contacts.retain(|contact| contact.host_id != updated.host_id);
        contacts.push(updated);
        endpoint.replace_contacts(contacts).map_err(host_error)?;
        state.kernel.overview_changed();
        Ok(())
    }

    pub(crate) async fn remove_host_contact(&self, host: HostId) -> Result<()> {
        let endpoint = self.exec_endpoint().ok_or_else(unavailable)?;
        let state = self.state.clone();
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
            .map_err(host_error)?;
        state.kernel.overview_changed();
        Ok(())
    }

    pub(crate) async fn host_profiles(&self) -> Result<Vec<HostProfile>> {
        let (endpoint, local, contacts) = {
            let state = self.state.clone();
            (
                state.mesh_endpoint.get().ok_or_else(unavailable)?,
                state.kernel.host(),
                state.store.host_contacts().await?,
            )
        };
        tokio::task::spawn_blocking(move || {
            let mut profiles = Vec::new();
            for mut contact in contacts {
                if contact.host_id != local && !endpoint.enrolled(contact.host_id) {
                    continue;
                }
                contact.profile.online =
                    contact.host_id == local || endpoint.connected(contact.host_id);
                profiles.push(contact.profile);
            }
            profiles.sort_by(|left, right| {
                left.name
                    .cmp(&right.name)
                    .then(left.host_id.cmp(&right.host_id))
            });
            profiles
        })
        .await
        .map_err(host_error)
    }
}

impl ExecContext {
    pub(crate) fn local_host_contact(&self) -> Result<HostContact> {
        self.host_directory
            .get()
            .get(self.kernel.host())
            .ok_or_else(|| GateError::UnknownHost.into())
    }
}

fn unavailable() -> GateError {
    GateError::Unsupported("Host mesh endpoint is unavailable".into())
}
