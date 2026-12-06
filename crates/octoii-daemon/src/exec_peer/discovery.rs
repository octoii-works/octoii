//! Link-local discovery supplies dial hints for identities already in the Catalog.
//! The exec tunnel still authenticates the expected Host and its grants.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    net::{IpAddr, SocketAddr},
    sync::{Arc, Mutex},
};

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use octoii_core::{EndpointCandidate, HostId};
use tokio::task::JoinHandle;

use super::HostDirectory;

const SERVICE: &str = "_octoii._udp.local.";
const HINT_LIMIT: usize = 16;
type Hints = BTreeMap<HostId, (String, Vec<SocketAddr>)>;

pub(super) struct Discovery {
    mdns: ServiceDaemon,
    host: HostId,
    instance: String,
    listener: JoinHandle<()>,
    hints: Arc<Mutex<Hints>>,
    last: Mutex<Vec<SocketAddr>>,
}

impl Discovery {
    pub(super) fn start(host: HostId, directory: HostDirectory) -> io::Result<Self> {
        let mdns = ServiceDaemon::new().map_err(io::Error::other)?;
        let events = mdns.browse(SERVICE).map_err(|error| {
            let _ = mdns.shutdown();
            io::Error::other(error)
        })?;
        let hints: Arc<Mutex<Hints>> = Arc::default();
        let receive = hints.clone();
        let listener = tokio::spawn(async move {
            while let Ok(event) = events.recv_async().await {
                match event {
                    ServiceEvent::ServiceResolved(info) => {
                        let Some(id) = info
                            .get_property_val_str("host-id")
                            .and_then(|value| value.parse::<HostId>().ok())
                        else {
                            continue;
                        };
                        if id == host || !directory.contains(id) {
                            continue;
                        }
                        let addresses: BTreeSet<_> = info
                            .get_addresses()
                            .iter()
                            .map(|ip| SocketAddr::new(ip.to_ip_addr(), info.get_port()))
                            .filter(|&addr| shareable(addr))
                            .take(HINT_LIMIT)
                            .collect();
                        if !addresses.is_empty() {
                            let mut hints =
                                receive.lock().unwrap_or_else(|error| error.into_inner());
                            hints.retain(|&id, _| directory.contains(id));
                            hints.insert(
                                id,
                                (
                                    info.get_fullname().to_owned(),
                                    addresses.into_iter().collect(),
                                ),
                            );
                        }
                    }
                    ServiceEvent::ServiceRemoved(_, fullname) => {
                        receive
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .retain(|_, (entry, _)| *entry != fullname);
                    }
                    _ => {}
                }
            }
        });
        let instance = format!("octoii-{}", &host.to_string()[..20]);
        Ok(Self {
            mdns,
            host,
            instance,
            listener,
            hints,
            last: Mutex::default(),
        })
    }

    pub(super) fn candidates(&self, id: HostId) -> Vec<SocketAddr> {
        self.hints
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&id)
            .map_or_else(Vec::new, |(_, addresses)| addresses.clone())
    }

    pub(super) fn announce(&self, advertised: &[SocketAddr]) {
        let mut addresses: Vec<_> = advertised
            .iter()
            .copied()
            .filter(|&addr| shareable(addr))
            .collect();
        addresses.sort_unstable();
        addresses.dedup();
        let mut last = self.last.lock().unwrap_or_else(|error| error.into_inner());
        if addresses == *last {
            return;
        }
        let Some(first) = addresses.first() else {
            let _ = self
                .mdns
                .unregister(&format!("{}.{SERVICE}", self.instance));
            last.clear();
            return;
        };
        let ips: Vec<IpAddr> = addresses
            .iter()
            .filter(|addr| addr.port() == first.port())
            .map(|addr| addr.ip())
            .collect();
        let host = self.host.to_string();
        let hostname = format!("{}.local.", self.instance);
        let properties = [("host-id", host.as_str())];
        let result = ServiceInfo::new(
            SERVICE,
            &self.instance,
            &hostname,
            ips.as_slice(),
            first.port(),
            &properties[..],
        )
        .and_then(|service| self.mdns.register(service));
        match result {
            Ok(()) => *last = addresses,
            Err(error) => tracing::debug!(%error, "could not advertise the local exec endpoint"),
        }
    }

    pub(super) fn close(&self) {
        self.listener.abort();
        let _ = self.mdns.shutdown();
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        self.close();
    }
}

fn shareable(addr: SocketAddr) -> bool {
    addr.port() != 0
        && !addr.ip().is_loopback()
        && !matches!(addr, SocketAddr::V6(addr) if addr.ip().is_unicast_link_local())
        && matches!(EndpointCandidate::direct(addr), EndpointCandidate::Lan(_))
}
