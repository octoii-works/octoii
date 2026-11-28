use std::{net::SocketAddr, str::FromStr};

use crate::{Error, Result};

/// An endpoint accepted by the Siphon sync transport.
pub enum SyncEndpoint {
    Tcp(SocketAddr),
    Http(url::Url),
    WebSocket(url::Url),
}

impl FromStr for SyncEndpoint {
    type Err = Error;

    fn from_str(endpoint: &str) -> Result<Self> {
        if let Some(address) = endpoint.strip_prefix("tcp://") {
            return address
                .parse()
                .map(Self::Tcp)
                .map_err(|_| Error::InvalidSyncEndpoint);
        }
        let url = url::Url::parse(endpoint).map_err(|_| Error::InvalidSyncEndpoint)?;
        match url.scheme() {
            "http" | "https" => Ok(Self::Http(url)),
            "ws" | "wss" => Ok(Self::WebSocket(url)),
            _ => Err(Error::InvalidSyncEndpoint),
        }
    }
}
