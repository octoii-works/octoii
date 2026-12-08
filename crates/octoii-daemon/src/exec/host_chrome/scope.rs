//! Fixed-origin transport for peer-authorized loopback loads.

use std::{
    collections::BTreeSet,
    convert::Infallible,
    net::{Ipv4Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{
    Method, Request, Response, StatusCode, body::Incoming, client, header, server,
    service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use octoii_core::browser::BrowserError;
use tokio::{
    net::{TcpListener, TcpStream},
    task::{JoinHandle, JoinSet},
    time::timeout,
};
use url::Url;

const MAX_HEADERS: usize = 16 * 1024;
const MAX_BODY: usize = 2 * 1024 * 1024;
const MAX_CONNECTIONS: usize = 16;

pub(super) struct Scope {
    destination: SocketAddr,
    ports: Arc<BTreeSet<u16>>,
    address: SocketAddr,
    server: JoinHandle<()>,
}

impl Scope {
    pub(super) async fn bind(url: &str, ports: BTreeSet<u16>) -> Result<Self, BrowserError> {
        let destination = destination(url).ok_or_else(|| {
            BrowserError::InvalidRequest(
                "scoped browser requires a numeric HTTP loopback origin".into(),
            )
        })?;
        if ports.len() > 16 || ports.contains(&0) || !ports.contains(&destination.port()) {
            return Err(BrowserError::InvalidRequest(
                "invalid scoped browser ports".into(),
            ));
        }
        let ports = Arc::new(ports);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(unavailable)?;
        let address = listener.local_addr().map_err(unavailable)?;
        let peers_ports = ports.clone();
        let server = tokio::spawn(async move {
            let mut peers = JoinSet::new();
            loop {
                tokio::select! {
                    _ = peers.join_next(), if !peers.is_empty() => {}
                    client = listener.accept(), if peers.len() < MAX_CONNECTIONS => {
                        let Ok((client, _)) = client else { break };
                        peers.spawn(serve(client, destination, peers_ports.clone()));
                    }
                }
            }
        });
        Ok(Self {
            destination,
            ports,
            address,
            server,
        })
    }

    pub(super) fn proxy(&self) -> SocketAddr {
        self.address
    }

    pub(super) fn allows(&self, url: &str) -> bool {
        destination(url) == Some(self.destination)
    }

    pub(super) fn allows_frame(&self, url: &str) -> bool {
        destination(url).is_some_and(|address| self.ports.contains(&address.port()))
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn destination(value: &str) -> Option<SocketAddr> {
    let authority = value
        .strip_prefix("http://")?
        .split(['/', '?', '#'])
        .next()?;
    if authority != "127.0.0.1"
        && !authority
            .strip_prefix("127.0.0.1:")
            .is_some_and(|port| !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return None;
    }
    let url = Url::parse(value).ok()?;
    if url.scheme() != "http"
        || !matches!(url.host(), Some(url::Host::Ipv4(address)) if address == Ipv4Addr::LOCALHOST)
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let port = url.port_or_known_default()?;
    (port != 0).then(|| SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
}

async fn serve(socket: TcpStream, primary: SocketAddr, ports: Arc<BTreeSet<u16>>) {
    let service = service_fn(move |request| {
        let ports = ports.clone();
        async move {
            let response = timeout(Duration::from_secs(5), forward(request, primary, &ports))
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| reply(StatusCode::FORBIDDEN, None, Bytes::new(), &ports));
            Ok::<_, Infallible>(response)
        }
    });
    let _ = timeout(
        Duration::from_secs(6),
        server::conn::http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(Duration::from_secs(2))
            .keep_alive(false)
            .max_headers(32)
            .max_buf_size(MAX_HEADERS)
            .serve_connection(TokioIo::new(socket), service),
    )
    .await;
}

async fn forward(
    request: Request<Incoming>,
    primary: SocketAddr,
    ports: &BTreeSet<u16>,
) -> Option<Response<Full<Bytes>>> {
    let upstream = destination(&request.uri().to_string())?;
    let headers = request.headers();
    let frame = matches!(
        headers
            .get("sec-fetch-dest")
            .map(header::HeaderValue::as_bytes),
        Some(b"iframe" | b"frame")
    ) && headers
        .get("sec-fetch-mode")
        .is_some_and(|mode| mode == "navigate");
    let permits =
        |address: SocketAddr| address == primary || frame && ports.contains(&address.port());
    if !matches!(*request.method(), Method::GET | Method::HEAD)
        || !permits(upstream)
        || request.headers().contains_key(header::UPGRADE)
        || request.headers().contains_key(header::TRANSFER_ENCODING)
        || request
            .headers()
            .get(header::CONTENT_LENGTH)
            .is_some_and(|length| length != "0")
    {
        return None;
    }
    let path = request.uri().path_and_query()?.as_str();
    let outbound = Request::builder()
        .method(request.method())
        .uri(path)
        .header(header::HOST, upstream.to_string())
        .header(header::CONNECTION, "close")
        .body(Full::new(Bytes::new()))
        .ok()?;
    let socket = TcpStream::connect(upstream).await.ok()?;
    let (mut sender, connection) = client::conn::http1::Builder::new()
        .max_buf_size(MAX_HEADERS)
        .handshake(TokioIo::new(socket))
        .await
        .ok()?;
    // Drive the outbound connection in this request's scope. Cancellation closes
    // the socket instead of leaving a forwarding task after the browser closes.
    let receive = async {
        let response = sender.send_request(outbound).await.ok()?;
        let (parts, body) = response.into_parts();
        if parts.status.is_redirection() {
            let location = parts.headers.get(header::LOCATION)?.to_str().ok()?;
            let original = Url::parse(&request.uri().to_string()).ok()?;
            let redirect = original.join(location).ok()?;
            if !destination(redirect.as_str()).is_some_and(permits) {
                return None;
            }
        }
        let body = Limited::new(body, MAX_BODY)
            .collect()
            .await
            .ok()?
            .to_bytes();
        let mut response = reply(
            parts.status,
            parts.headers.get(header::CONTENT_TYPE),
            body,
            ports,
        );
        if let Some(location) = parts.headers.get(header::LOCATION) {
            response
                .headers_mut()
                .insert(header::LOCATION, location.clone());
        }
        Some(response)
    };
    tokio::pin!(connection, receive);
    tokio::select! {
        response = &mut receive => response,
        result = &mut connection => {
            result.ok()?;
            receive.await
        }
    }
}

fn reply(
    status: StatusCode,
    content_type: Option<&header::HeaderValue>,
    body: Bytes,
    ports: &BTreeSet<u16>,
) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(body));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        content_type
            .cloned()
            .unwrap_or_else(|| header::HeaderValue::from_static("text/plain")),
    );
    for (name, value) in [
        (header::CACHE_CONTROL, "no-store"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
    ] {
        response
            .headers_mut()
            .insert(name, header::HeaderValue::from_static(value));
    }
    // The proxy, rather than CSP alone, controls redirects and every request.
    let frames = ports
        .iter()
        .map(|port| format!("http://127.0.0.1:{port}"))
        .collect::<Vec<_>>()
        .join(" ");
    let csp = format!(
        "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; worker-src 'none'; object-src 'none'; form-action 'self'; base-uri 'self'; frame-src 'self' {frames}"
    );
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        header::HeaderValue::from_str(&csp).expect("static policy and numeric ports"),
    );
    response
}

fn unavailable(_: std::io::Error) -> BrowserError {
    BrowserError::Driver("could not open the isolated browser origin proxy".into())
}
