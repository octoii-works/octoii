//! Direct HTTPS exchanges for runtime services.

use std::{
    future::Future,
    io,
    net::SocketAddr,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use http_body_util::Full;
use hyper::{
    Request, Response,
    body::{Bytes, Incoming},
    client::conn::http1,
    header::{CONNECTION, HOST, HeaderValue},
};
use hyper_util::rt::TokioIo;
use rustls::{ClientConfig, RootCertStore, crypto::aws_lc_rs, pki_types::ServerName};
use tokio::{net::TcpStream, time};
use tokio_rustls::{TlsConnector, client::TlsStream};
use url::{Host, Position, Url};
#[cfg(any(test, feature = "native-storage"))]
use {http_body_util::BodyExt, hyper::header::CONTENT_LENGTH};

const DNS_TIMEOUT: Duration = Duration::from_secs(5);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub struct HttpsClient {
    config: Arc<ClientConfig>,
    dns_timeout: Duration,
    connect_timeout: Duration,
}

impl HttpsClient {
    pub fn mozilla() -> io::Result<Self> {
        static CONFIG: OnceLock<io::Result<Arc<ClientConfig>>> = OnceLock::new();
        let config = CONFIG
            .get_or_init(|| {
                let roots =
                    RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
                Self::client_config(roots)
            })
            .as_ref()
            .map_err(|error| {
                io::Error::new(error.kind(), "could not configure HTTPS TLS versions")
            })?;
        Ok(Self::new(config.clone()))
    }

    fn new(config: Arc<ClientConfig>) -> Self {
        Self {
            config,
            dns_timeout: DNS_TIMEOUT,
            connect_timeout: CONNECT_TIMEOUT,
        }
    }

    fn client_config(roots: RootCertStore) -> io::Result<Arc<ClientConfig>> {
        let mut config =
            ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
                .with_safe_default_protocol_versions()
                .map_err(|_| io::Error::other("could not configure HTTPS TLS versions"))?
                .with_root_certificates(roots)
                .with_no_client_auth();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(config))
    }

    #[cfg(feature = "test-support")]
    pub fn with_roots(roots: RootCertStore) -> io::Result<Self> {
        Self::client_config(roots).map(Self::new)
    }

    pub async fn request<T, Receive>(
        &self,
        endpoint: &Url,
        mut request: Request<Full<Bytes>>,
        deadline: Instant,
        receive: impl FnOnce(Response<Incoming>) -> Receive,
    ) -> io::Result<T>
    where
        Receive: Future<Output = io::Result<T>>,
    {
        let exchange = async {
            let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "invalid HTTPS endpoint");
            if endpoint.scheme() != "https"
                || !endpoint.username().is_empty()
                || endpoint.password().is_some()
                || endpoint.fragment().is_some()
            {
                return Err(invalid());
            }
            let host = endpoint.host().ok_or_else(invalid)?;
            let port = endpoint.port_or_known_default().ok_or_else(invalid)?;
            if port == 0 {
                return Err(invalid());
            }
            *request.uri_mut() = endpoint[Position::BeforePath..Position::AfterQuery]
                .parse()
                .map_err(|_| invalid())?;
            request.headers_mut().insert(
                HOST,
                HeaderValue::from_str(&endpoint[Position::BeforeHost..Position::AfterPort])
                    .map_err(|_| invalid())?,
            );
            request
                .headers_mut()
                .insert(CONNECTION, HeaderValue::from_static("close"));

            let tls = self.connect(host, port).await?;
            let (mut sender, connection) = http1::handshake(TokioIo::new(tls))
                .await
                .map_err(protocol_error)?;
            let response = async {
                let response = sender.send_request(request).await.map_err(protocol_error)?;
                receive(response).await
            };
            tokio::pin!(connection, response);
            // The driver is owned by this request. Dropping the request
            // also closes its connection, including on bridge cancellation.
            tokio::select! {
                biased;
                result = &mut response => result,
                result = &mut connection => {
                    result.map_err(protocol_error)?;
                    response.await
                }
            }
        };
        tokio::select! {
            biased;
            _ = time::sleep_until(deadline.into()) => Err(timed_out("HTTPS request timed out")),
            result = exchange => result,
        }
    }

    async fn connect(&self, host: Host<&str>, port: u16) -> io::Result<TlsStream<TcpStream>> {
        let (addresses, server_name): (Vec<SocketAddr>, ServerName<'static>) = match host {
            Host::Domain(domain) => {
                let name = ServerName::try_from(domain.to_owned()).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "invalid HTTPS server name")
                })?;
                let addresses =
                    time::timeout(self.dns_timeout, tokio::net::lookup_host((domain, port)))
                        .await
                        .map_err(|_| timed_out("HTTPS DNS resolution timed out"))?
                        .map_err(|error| with_kind(error, "HTTPS DNS resolution failed"))?
                        .collect();
                (addresses, name)
            }
            Host::Ipv4(address) => (vec![(address, port).into()], address.into()),
            Host::Ipv6(address) => (vec![(address, port).into()], address.into()),
        };
        time::timeout(self.connect_timeout, async {
            let tcp = TcpStream::connect(addresses.as_slice())
                .await
                .map_err(|error| with_kind(error, "HTTPS TCP connection failed"))?;
            TlsConnector::from(self.config.clone())
                .connect(server_name, tcp)
                .await
                .map_err(|error| with_kind(error, "HTTPS TLS handshake failed"))
        })
        .await
        .map_err(|_| timed_out("HTTPS connection timed out"))?
    }
}

#[cfg(any(test, feature = "native-storage"))]
pub(super) async fn bounded_body(
    response: Response<Incoming>,
    limit: usize,
) -> io::Result<Vec<u8>> {
    if let Some(length) = response.headers().get(CONTENT_LENGTH) {
        let length = length
            .to_str()
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid HTTPS Content-Length")
            })?;
        if length > limit as u64 {
            return Err(body_too_large());
        }
    }
    let mut body = response.into_body();
    let mut bytes = Vec::new();
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(protocol_error)?;
        if let Ok(chunk) = frame.into_data() {
            if chunk.len() > limit - bytes.len() {
                return Err(body_too_large());
            }
            bytes.extend_from_slice(&chunk);
        }
    }
    Ok(bytes)
}

#[cfg(any(test, feature = "native-storage"))]
fn body_too_large() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "HTTPS response body exceeds its byte limit",
    )
}

fn protocol_error(error: hyper::Error) -> io::Error {
    // Neither upstream headers nor the response body belong in diagnostics.
    let kind = if error.is_incomplete_message() {
        io::ErrorKind::UnexpectedEof
    } else {
        io::ErrorKind::InvalidData
    };
    io::Error::new(kind, "HTTPS protocol exchange failed")
}

fn with_kind(error: io::Error, message: &'static str) -> io::Error {
    io::Error::new(error.kind(), message)
}

pub(super) fn timed_out(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, message)
}

#[cfg(test)]
pub(super) mod tests;
