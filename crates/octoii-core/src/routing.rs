use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use siphon_store::DeviceId;

use crate::catalog::{DeviceCapability, DeviceProfile, WorkspaceSpec};
use crate::schema::WorkspaceId;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeviceSelector {
    Local,
    WorkspaceHost(WorkspaceId),
    Capability(DeviceCapability),
    CloudEdge,
}

#[derive(Debug, thiserror::Error, Eq, PartialEq)]
pub enum RoutingError {
    #[error("workspace {0} is unknown")]
    UnknownWorkspace(WorkspaceId),
    #[error("workspace host {0:?} is unavailable")]
    WorkspaceHostUnavailable(DeviceId),
    #[error("workspace {0} has no unambiguous ready checkout")]
    WorkspaceCheckoutUnavailable(WorkspaceId),
    #[error("no eligible device offers {0:?}")]
    UnavailableCapability(DeviceCapability),
}

pub struct CapabilityRouter {
    pub local: DeviceId,
    pub online: BTreeSet<DeviceId>,
    pub devices: BTreeMap<DeviceId, DeviceProfile>,
    pub workspaces: BTreeMap<WorkspaceId, WorkspaceSpec>,
}

impl CapabilityRouter {
    pub fn resolve(&self, selector: &DeviceSelector) -> Result<DeviceId, RoutingError> {
        match selector {
            DeviceSelector::Local => Ok(self.local),
            DeviceSelector::WorkspaceHost(id) => {
                let (host, _) = self
                    .workspaces
                    .get(id)
                    .ok_or_else(|| RoutingError::UnknownWorkspace(id.clone()))?
                    .select_checkout(self.local)
                    .ok_or_else(|| RoutingError::WorkspaceCheckoutUnavailable(id.clone()))?;
                if self.available(host) {
                    return Ok(host);
                }
                Err(RoutingError::WorkspaceHostUnavailable(host))
            }
            DeviceSelector::Capability(capability) => self.with_capability(*capability),
            DeviceSelector::CloudEdge => self.with_capability(DeviceCapability::CloudEdge),
        }
    }

    fn available(&self, id: DeviceId) -> bool {
        id == self.local || self.online.contains(&id)
    }

    fn with_capability(&self, capability: DeviceCapability) -> Result<DeviceId, RoutingError> {
        let supports = |device: &&DeviceProfile| {
            self.available(device.id) && device.capabilities.contains(&capability)
        };
        self.devices
            .values()
            .filter(supports)
            .min_by_key(|device| (device.id != self.local, device.id))
            .map(|device| device.id)
            .ok_or(RoutingError::UnavailableCapability(capability))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_devices_are_ineligible_even_with_the_requested_capability() {
        let local = DeviceId([3; 32]);
        let peer = DeviceId([1; 32]);
        let profiles = [peer, local].map(|id| {
            (
                id,
                DeviceProfile {
                    id,
                    name: "node".into(),
                    os: "linux".into(),
                    capabilities: BTreeSet::from([
                        DeviceCapability::Sandbox,
                        DeviceCapability::Browser,
                    ]),
                    relays: vec![],
                    direct_addrs: vec![],
                    last_seen_hlc: Default::default(),
                },
            )
        });
        let mut router = CapabilityRouter {
            local,
            online: BTreeSet::from([peer]),
            devices: profiles.into(),
            workspaces: BTreeMap::new(),
        };
        assert_eq!(
            router.resolve(&DeviceSelector::Capability(DeviceCapability::Browser)),
            Ok(local)
        );
        router.devices.remove(&local);
        assert_eq!(
            router.resolve(&DeviceSelector::Capability(DeviceCapability::Browser)),
            Ok(peer)
        );
        router.online.remove(&peer);
        assert_eq!(
            router.resolve(&DeviceSelector::Capability(DeviceCapability::Browser)),
            Err(RoutingError::UnavailableCapability(
                DeviceCapability::Browser
            ))
        );
    }
}
