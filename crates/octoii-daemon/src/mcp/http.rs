//! Direct Streamable HTTP MCP with bounded JSON/SSE responses and no redirects.

use std::{io, net::SocketAddr, time::Duration};

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{
    Method, Request, Response, StatusCode,
    body::Incoming,
    client::conn::http1,
    header::{
        ACCEPT, CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HOST, HeaderMap, HeaderName, HeaderValue,
    },
};
use hyper_util::rt::TokioIo;
use octoii_protocol::config::McpServer;
use octoii_runtime::{HostClock, https::HttpsClient};
use serde_json::Value;
use tokio::{
    net::TcpStream,
    runtime::Handle,
    time::{Instant, timeout_at},
};
use url::{Host, Position, Url};
use zeroize::{Zeroize, Zeroizing};

use super::{
    Admission, CLEANUP_TIMEOUT, MAX_FRAME_BYTES, MAX_NOTIFICATIONS, MAX_RESPONSE_BYTES, McpError,
    Result, decode, secrets::LoadedSecrets,
};

const SESSION: &str = "mcp-session-id";
const VERSION: &str = "mcp-protocol-version";

pub(super) struct Endpoint {
    url: Url,
    loopback: Option<SocketAddr>,
}

impl Endpoint {
    pub(super) fn for_target(spec: &McpServer) -> Result<Option<Self>> {
        let McpServer::StreamableHttp { url, headers, .. } = spec else {
            return Ok(None);
        };
        if headers
            .keys()
            .any(|name| reserved_header(&name.to_ascii_lowercase()))
        {
            return Err(McpError::InvalidSecret);
        }
        let url = Url::parse(url).map_err(|_| McpError::InvalidServer)?;
        let port = url
            .port_or_known_default()
            .filter(|&port| port != 0)
            .ok_or(McpError::InvalidServer)?;
        let loopback = match (url.scheme(), url.host()) {
            ("https", Some(_)) => None,
            ("http", Some(Host::Ipv4(ip))) if ip.is_loopback() && headers.is_empty() => {
                Some((ip, port).into())
            }
            ("http", Some(Host::Ipv6(ip))) if ip.is_loopback() && headers.is_empty() => {
                Some((ip, port).into())
            }
            _ => return Err(McpError::InvalidServer),
        };
        Ok(Some(Self { url, loopback }))
    }

    pub(super) fn tls(&self) -> bool {
        self.loopback.is_none()
    }

    async fn exchange<T>(
        &self,
        tls: Option<&HttpsClient>,
        request: Request<Full<Bytes>>,
        deadline: Instant,
        receive: impl AsyncFnOnce(Response<Incoming>) -> Result<T>,
    ) -> Result<T> {
        if let Some(client) = tls {
            return client
                .request(
                    &self.url,
                    request,
                    deadline.into_std(),
                    |response| async move { Ok(receive(response).await) },
                )
                .await
                .map_err(map_io)?;
        }
        let destination = self.loopback.ok_or(McpError::InvalidServer)?;
        timeout_at(deadline, loopback(&self.url, destination, request, receive))
            .await
            .map_err(|_| McpError::Timeout)?
    }
}

pub(super) struct Http {
    runtime: Handle,
    state: Option<State>,
}

struct State {
    clock: HostClock,
    endpoint: Endpoint,
    tls: Option<HttpsClient>,
    headers: HeaderMap,
    session: Option<HeaderValue>,
    version: Option<&'static str>,
    remaining: usize,
    in_flight: Option<u64>,
    _admission: Admission,
}

impl Http {
    pub(super) fn new(
        endpoint: Endpoint,
        tls: Option<HttpsClient>,
        secrets: &LoadedSecrets,
        admission: Admission,
        clock: HostClock,
    ) -> Result<Self> {
        let mut headers = HeaderMap::new();
        for (name, value) in secrets.fields() {
            if !endpoint.tls() {
                return Err(McpError::InvalidSecret);
            }
            let name =
                HeaderName::from_bytes(name.as_bytes()).map_err(|_| McpError::InvalidSecret)?;
            headers.insert(name, value.with(|bytes| sensitive_header(bytes))?);
        }
        Ok(Self {
            runtime: Handle::current(),
            state: Some(State {
                clock,
                endpoint,
                tls,
                headers,
                session: None,
                version: None,
                remaining: MAX_RESPONSE_BYTES,
                in_flight: None,
                _admission: admission,
            }),
        })
    }

    pub(super) fn set_version(&mut self, version: &'static str) {
        self.state.as_mut().expect("live MCP HTTP session").version = Some(version);
    }

    pub(super) fn reset_budget(&mut self) {
        self.state
            .as_mut()
            .expect("live MCP HTTP session")
            .remaining = MAX_RESPONSE_BYTES;
    }

    pub(super) async fn post(
        &mut self,
        message: Vec<u8>,
        id: Option<u64>,
        deadline: Instant,
        secrets: &LoadedSecrets,
    ) -> Result<Option<Value>> {
        let state = self.state.as_mut().expect("live MCP HTTP session");
        let request = state.request(Method::POST, Bytes::from(message));
        // MCP initialization is never cancelled by an explicit notification.
        state.in_flight = state.version.and(id);
        let result = state
            .endpoint
            .exchange(state.tls.as_ref(), request, deadline, async |response| {
                if let Some(header) = response.headers().get(SESSION) {
                    if response.headers().get_all(SESSION).iter().count() != 1 {
                        return Err(McpError::Protocol);
                    }
                    match &state.session {
                        Some(current) if current != header => return Err(McpError::Protocol),
                        None if state.version.is_some() => return Err(McpError::Protocol),
                        None if response.status() == StatusCode::OK => {
                            let token = header.as_bytes();
                            if token.is_empty()
                                || token.len() > 256
                                || !token.iter().all(|&byte| (0x21..=0x7e).contains(&byte))
                            {
                                return Err(McpError::Protocol);
                            }
                            state.session = Some(sensitive_header(token)?);
                        }
                        _ => {}
                    }
                }
                if id.is_none() {
                    return if response.status() == StatusCode::ACCEPTED {
                        let mut body = response.into_body();
                        match body.frame().await {
                            None => Ok(None),
                            _ => Err(McpError::Protocol),
                        }
                    } else {
                        Err(McpError::Transport)
                    };
                }
                if response.status() != StatusCode::OK {
                    return Err(McpError::Transport);
                }
                let id = id.ok_or(McpError::Protocol)?;
                let content = response
                    .headers()
                    .get(CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.split(';').next())
                    .map(str::trim)
                    .ok_or(McpError::Protocol)?;
                if content.eq_ignore_ascii_case("application/json") {
                    let body = collect_json(response, &mut state.remaining).await?;
                    decode(&body, id, secrets)?
                        .map(Some)
                        .ok_or(McpError::Protocol)
                } else if content.eq_ignore_ascii_case("text/event-stream") {
                    read_sse(response, &mut state.remaining, id, secrets)
                        .await
                        .map(Some)
                } else {
                    Err(McpError::Protocol)
                }
            })
            .await;
        if matches!(result, Ok(_) | Err(McpError::Rejected)) {
            state.in_flight = None;
        }
        result
    }
}

impl Drop for Http {
    fn drop(&mut self) {
        if let Some(state) = self.state.take()
            && (state.session.is_some() || state.in_flight.is_some())
        {
            self.runtime.spawn(async move {
                let deadline = state.clock.monotonic_now() + CLEANUP_TIMEOUT;
                state.close(deadline).await;
            });
        }
    }
}

impl State {
    fn request(&self, method: Method, message: Bytes) -> Request<Full<Bytes>> {
        let mut request = Request::new(Full::new(message));
        *request.method_mut() = method;
        let headers = request.headers_mut();
        headers.clone_from(&self.headers);
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/json, text/event-stream"),
        );
        if *request.method() == Method::POST {
            request
                .headers_mut()
                .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        }
        if let Some(id) = &self.session {
            request.headers_mut().insert(SESSION, id.clone());
        }
        if let Some(version) = self.version {
            request
                .headers_mut()
                .insert(VERSION, HeaderValue::from_static(version));
        }
        request
    }

    async fn close(self, deadline: Instant) {
        if let Some(id) = self.in_flight {
            let cancelled = serde_json::json!({
                "jsonrpc": "2.0", "method": "notifications/cancelled",
                "params": {"requestId": id},
            });
            let request = self.request(Method::POST, Bytes::from(cancelled.to_string()));
            let cancel_deadline =
                deadline.min(self.clock.monotonic_now() + Duration::from_millis(500));
            let _ = self
                .endpoint
                .exchange(
                    self.tls.as_ref(),
                    request,
                    cancel_deadline,
                    async |_| Ok(()),
                )
                .await;
        }
        if self.session.is_some() {
            let request = self.request(Method::DELETE, Bytes::new());
            let _ = self
                .endpoint
                .exchange(self.tls.as_ref(), request, deadline, async |_| Ok(()))
                .await;
        }
    }
}

fn reserved_header(name: &str) -> bool {
    name.starts_with("mcp-")
        || name.starts_with("proxy-")
        || matches!(
            name,
            "accept"
                | "content-type"
                | "content-length"
                | "content-encoding"
                | "transfer-encoding"
                | "host"
                | "connection"
                | "upgrade"
                | "expect"
                | "origin"
                | "te"
                | "trailer"
                | "keep-alive"
        )
}

struct HeaderBytes(Zeroizing<Vec<u8>>);

impl AsRef<[u8]> for HeaderBytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

fn sensitive_header(value: &[u8]) -> Result<HeaderValue> {
    let bytes = Bytes::from_owner(HeaderBytes(Zeroizing::new(value.to_vec())));
    let mut header = HeaderValue::from_maybe_shared(bytes).map_err(|_| McpError::InvalidSecret)?;
    header.set_sensitive(true);
    Ok(header)
}

async fn loopback<T>(
    url: &Url,
    destination: SocketAddr,
    mut request: Request<Full<Bytes>>,
    receive: impl AsyncFnOnce(Response<Incoming>) -> Result<T>,
) -> Result<T> {
    *request.uri_mut() = url[Position::BeforePath..Position::AfterQuery]
        .parse()
        .map_err(|_| McpError::InvalidServer)?;
    let host = HeaderValue::from_str(&url[Position::BeforeHost..Position::AfterPort])
        .map_err(|_| McpError::InvalidServer)?;
    request.headers_mut().insert(HOST, host);
    request
        .headers_mut()
        .insert(CONNECTION, HeaderValue::from_static("close"));
    let socket = TcpStream::connect(destination).await.map_err(map_io)?;
    let (mut sender, driver) = http1::handshake(TokioIo::new(socket))
        .await
        .map_err(|_| McpError::Transport)?;
    let exchange = async {
        let response = sender
            .send_request(request)
            .await
            .map_err(|_| McpError::Transport)?;
        receive(response).await
    };
    tokio::pin!(exchange, driver);
    tokio::select! {
        biased;
        result = &mut exchange => result,
        status = &mut driver => {
            status.map_err(|_| McpError::Transport)?;
            exchange.await
        }
    }
}

fn map_io(error: io::Error) -> McpError {
    if error.kind() == io::ErrorKind::TimedOut {
        McpError::Timeout
    } else {
        McpError::Transport
    }
}

fn body_length(response: &Response<Incoming>, limit: usize) -> Result<()> {
    if let Some(header) = response.headers().get(CONTENT_LENGTH) {
        let bytes = header
            .to_str()
            .ok()
            .and_then(|length| length.parse::<u64>().ok())
            .ok_or(McpError::Protocol)?;
        if bytes > limit as u64 {
            return Err(McpError::Limit);
        }
    }
    Ok(())
}

async fn collect_json(
    response: Response<Incoming>,
    remaining: &mut usize,
) -> Result<Zeroizing<Vec<u8>>> {
    body_length(&response, (*remaining).min(MAX_FRAME_BYTES))?;
    let mut body = response.into_body();
    let mut json = Zeroizing::new(Vec::new());
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| McpError::Transport)?;
        if let Ok(bytes) = frame.into_data() {
            consume(remaining, bytes.len())?;
            if bytes.len() > MAX_FRAME_BYTES - json.len() {
                return Err(McpError::Limit);
            }
            json.extend_from_slice(&bytes);
        }
    }
    Ok(json)
}

async fn read_sse(
    response: Response<Incoming>,
    remaining: &mut usize,
    id: u64,
    secrets: &LoadedSecrets,
) -> Result<Value> {
    body_length(&response, *remaining)?;
    let mut body = response.into_body();
    let mut line = Zeroizing::new(Vec::new());
    let mut event = Zeroizing::new(Vec::new());
    let mut notifications = 0;
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| McpError::Transport)?;
        let Ok(bytes) = frame.into_data() else {
            continue;
        };
        consume(remaining, bytes.len())?;
        for chunk in bytes.split_inclusive(|&byte| byte == b'\n') {
            if chunk.len() > MAX_FRAME_BYTES - line.len() {
                return Err(McpError::Limit);
            }
            line.extend_from_slice(chunk);
            if chunk.last() != Some(&b'\n') {
                continue;
            }
            let record = line.strip_suffix(b"\n").expect("complete SSE line");
            let record = record.strip_suffix(b"\r").unwrap_or(record);
            if record.is_empty() && !event.is_empty() {
                // A priming SSE event has an event ID and empty data.
                if !event.iter().all(u8::is_ascii_whitespace) {
                    if let Some(value) = decode(&event, id, secrets)? {
                        return Ok(value);
                    }
                    notifications += 1;
                    if notifications > MAX_NOTIFICATIONS {
                        return Err(McpError::Limit);
                    }
                }
                event.zeroize();
            } else if let Some(data) = record.strip_prefix(b"data:") {
                let data = data.strip_prefix(b" ").unwrap_or(data);
                if data.len() >= MAX_FRAME_BYTES - event.len() {
                    return Err(McpError::Limit);
                }
                event.extend_from_slice(data);
                event.push(b'\n');
            }
            line.zeroize();
        }
    }
    Err(McpError::Protocol)
}

fn consume(remaining: &mut usize, bytes: usize) -> Result<()> {
    *remaining = remaining.checked_sub(bytes).ok_or(McpError::Limit)?;
    Ok(())
}
