use std::{io, time::Duration};

use octoii_storage::native::AuthenticatedHubTransport;
use ureq::{Agent, http::StatusCode};
use url::Url;

// Matches the native Siphon Hub wire limit, including the signed envelope.
const MAX_HUB_MESSAGE: usize = 34 * 1024 * 1024;
const SYNC_PATH: &str = "/sync";

/// Exchanges signed Siphon Hub messages over certificate-verified HTTPS.
#[derive(Debug)]
pub struct HttpsHub {
    endpoint: Url,
    agent: Agent,
}

impl HttpsHub {
    /// Accepts an HTTPS origin or its `/sync` URL, using the bundled Mozilla roots.
    pub fn new(endpoint: &str) -> io::Result<Self> {
        let invalid_endpoint = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Hub endpoint must be an HTTPS origin or its /sync URL without credentials, query, or fragment",
            )
        };
        let (scheme, address) = endpoint.split_once("://").ok_or_else(invalid_endpoint)?;
        let (authority, path) = address.split_once('/').unwrap_or((address, ""));
        if !scheme.eq_ignore_ascii_case("https")
            || authority.is_empty()
            || authority.contains('@')
            || !matches!(path, "" | "sync")
            || endpoint.contains(|ch: char| ch.is_whitespace() || ch.is_control() || ch == '\\')
        {
            return Err(invalid_endpoint());
        }
        let mut endpoint = Url::parse(endpoint).map_err(|_| invalid_endpoint())?;
        if endpoint.host().is_none()
            || endpoint.port() == Some(0)
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
        {
            return Err(invalid_endpoint());
        }
        endpoint.set_path(SYNC_PATH);

        // Rustls validates the server name and chain with the bundled roots, so
        // the native engine worker never needs to consult a system keychain.
        let agent = Agent::config_builder()
            .https_only(true)
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_resolve(Some(Duration::from_secs(5)))
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(Some(Duration::from_secs(30)))
            .build()
            .new_agent();
        Ok(Self { endpoint, agent })
    }
}

impl AuthenticatedHubTransport for HttpsHub {
    fn exchange(&mut self, request: &[u8]) -> io::Result<Vec<u8>> {
        if !(1..=MAX_HUB_MESSAGE).contains(&request.len()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Hub request must contain 1 to {MAX_HUB_MESSAGE} bytes"),
            ));
        }
        let response = self
            .agent
            .post(self.endpoint.as_str())
            .header("Content-Type", "application/octet-stream")
            .header("Accept", "application/octet-stream")
            .header("Accept-Encoding", "identity")
            .send(request)
            .map_err(exchange_error)?;
        let status = response.status();
        if status != StatusCode::OK {
            let kind = match status {
                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => io::ErrorKind::PermissionDenied,
                _ => io::ErrorKind::Other,
            };
            return Err(io::Error::new(
                kind,
                format!("Hub POST /sync returned HTTP {status}"),
            ));
        }
        let body = response.into_body();
        if body
            .content_length()
            .is_some_and(|len| len > MAX_HUB_MESSAGE as u64)
        {
            return Err(exchange_error(ureq::Error::BodyExceedsLimit(
                MAX_HUB_MESSAGE as u64,
            )));
        }
        let reply = body
            .into_with_config()
            .limit(MAX_HUB_MESSAGE as u64)
            .read_to_vec()
            .map_err(exchange_error)?;
        if reply.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Hub response is empty",
            ));
        }
        Ok(reply)
    }
}

fn exchange_error(error: ureq::Error) -> io::Error {
    let kind = match &error {
        ureq::Error::Timeout(_) => io::ErrorKind::TimedOut,
        ureq::Error::BodyExceedsLimit(_) => io::ErrorKind::InvalidData,
        ureq::Error::Io(error) => error.kind(),
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, format!("Hub POST /sync failed: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_https_origins_and_sync_urls() {
        for (endpoint, expected) in [
            ("https://hub.example", "https://hub.example/sync"),
            ("https://hub.example/", "https://hub.example/sync"),
            ("HTTPS://Hub.Example:443/sync", "https://hub.example/sync"),
            ("https://[::1]:8443/sync", "https://[::1]:8443/sync"),
        ] {
            assert_eq!(HttpsHub::new(endpoint).unwrap().endpoint.as_str(), expected);
        }
    }

    #[test]
    fn rejects_invalid_and_ambiguous_endpoints() {
        for endpoint in [
            "http://hub.example/sync",
            "hub.example/sync",
            "https://",
            "https:///sync",
            "https:hub.example://sync",
            "https://hub.example:0",
            "https://hub.example:65536",
            "https://user:secret@hub.example/sync",
            "https://@hub.example/sync",
            "https://hub.example/sync?",
            "https://hub.example#fragment",
            "https://hub.example/other",
            "https://hub.example/other/../sync",
            "https://hub.example/sync/",
            "https://hub.example\\sync",
            " https://hub.example",
        ] {
            assert_eq!(
                HttpsHub::new(endpoint).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "{endpoint}"
            );
        }
    }
}
