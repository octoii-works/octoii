//! A capability URL for a single, receiver-authorized loopback HTTP service.
//!
//! The receiving operator provisions `browser-ports.json` in its profile
//! directory as a file owned by the daemon user with mode 0600. For example:
//!
//! `[{"peer":"<64 hex>","workspace":"<32 hex>","generation":1,"port":3000}]`
//!
//! The row supplements the peer's live ExecPeerGrant. Remove the row to
//! revoke that port. The service address is always IPv4 127.0.0.1.

use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    convert::Infallible,
    io,
    net::{Ipv4Addr, SocketAddrV4},
    path::Path,
    rc::{Rc, Weak},
    sync::{Arc, Mutex as LeaseLock},
    time::Duration,
};

use bytes::Bytes;
use http_body_util::{BodyExt as _, Empty, Full};
use hyper::{
    Method, Request, Response, StatusCode, Version, body::Incoming, client, header, server,
    service::service_fn,
};
use hyper_util::rt::{TokioIo, TokioTimer};
use octoii_core::browser::validate_host_port_path;
use octoii_core::{
    AccessMode, CallerPrincipal, GateError, HostId, Operation, SessionId, WorkspaceId,
};
use rand::{RngCore as _, rngs::OsRng};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq as _;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{OwnedSemaphorePermit, Semaphore, oneshot, watch},
    task::{JoinHandle, JoinSet},
    time::timeout,
};

use super::{ExecContext, ProcManager, Result, host_error};
use crate::{
    peer_mesh::transport::{ExecConnection, ExecEndpoint, ExecPeerError},
    store::files,
};

pub(crate) const HOST_PORT_TAG: &[u8] = b"octoii/exec/v1/host-port\0";
const POLICY_FILE: &str = "browser-ports.json";
const MAX_POLICY_BYTES: usize = 32 * 1024;
const MAX_PATH: usize = 2048;
const MAX_HEADERS: usize = 16 * 1024;
const MAX_BODY: usize = 1024 * 1024;
const MAX_CONNECTIONS: usize = 6;
const MAX_LEASE_MS: u64 = 30 * 60 * 1000;
const MAX_LEASES: usize = 8;
const CONNECT_LIMIT: Duration = Duration::from_secs(12);
const UPSTREAM_LIMIT: Duration = Duration::from_secs(5);
const LOCAL_LIMIT: Duration = Duration::from_secs(16);
// A page script can read the capability from location.href. Keep this lane
// passive until the native WebView can authenticate outside the document URL.
const ORIGIN_POLICY: &str = concat!(
    "sandbox allow-same-origin; ",
    "default-src 'none'; img-src 'self' data:; font-src 'self'; ",
    "style-src 'self' 'unsafe-inline'; script-src 'none'; ",
    "base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
);

pub(crate) struct PortLeasePool {
    permits: Arc<Semaphore>,
    active: Arc<LeaseLock<BTreeMap<u16, u64>>>,
}

impl Default for PortLeasePool {
    fn default() -> Self {
        Self {
            permits: Arc::new(Semaphore::new(MAX_LEASES)),
            active: Arc::default(),
        }
    }
}

impl PortLeasePool {
    fn reserve(&self) -> Result<PortLease> {
        let permit = self
            .permits
            .clone()
            .try_acquire_owned()
            .map_err(|_| GateError::InvalidRequest("too many Browser port leases".into()))?;
        Ok(PortLease {
            _permit: permit,
            active: self.active.clone(),
            port: None,
        })
    }
}

struct PortLease {
    _permit: OwnedSemaphorePermit,
    active: Arc<LeaseLock<BTreeMap<u16, u64>>>,
    port: Option<u16>,
}

impl PortLease {
    fn bind(&mut self, port: u16, expires_ms: u64) -> Result<()> {
        if self.port.is_some() {
            return Err(GateError::AlreadyExists.into());
        }
        let mut active = self.active.lock().expect("lease map lock");
        let Entry::Vacant(entry) = active.entry(port) else {
            return Err(GateError::AlreadyExists.into());
        };
        entry.insert(expires_ms);
        self.port = Some(port);
        Ok(())
    }
}

impl Drop for PortLease {
    fn drop(&mut self) {
        if let Some(port) = self.port {
            self.active.lock().expect("lease map lock").remove(&port);
        }
    }
}

/// Keep the capability and listener on the owning window lease. Only the
/// native WebView may receive the URL. Dropping the handle cancels in-flight
/// reads as well as future connections.
pub(crate) struct BrowserPort {
    origin: String,
    token: String,
    bind_window: Option<oneshot::Sender<watch::Receiver<()>>>,
    listener: JoinHandle<()>,
}

impl BrowserPort {
    pub(crate) fn base_url(&self) -> String {
        format!("{}/{}/", self.origin(), self.token)
    }

    pub(crate) fn origin(&self) -> &str {
        &self.origin
    }

    /// Cancel even if an in-flight Window RPC still holds the Browser row.
    pub(crate) fn bind_window(&mut self, window: watch::Receiver<()>) -> Result<()> {
        self.bind_window
            .take()
            .ok_or(GateError::AlreadyExists)?
            .send(window)
            .map_err(|_| GateError::Expired.into())
    }
}

impl Drop for BrowserPort {
    fn drop(&mut self) {
        self.listener.abort();
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct Scope {
    host: HostId,
    workspace: WorkspaceId,
    generation: u64,
    port: u16,
}

#[derive(Serialize, Deserialize)]
struct Query {
    scope: Scope,
    request: PortRequest,
}

#[derive(Serialize, Deserialize)]
enum PortRequest {
    Probe,
    Read { method: ReadMethod, path: String },
}

#[derive(Serialize, Deserialize)]
enum ReadMethod {
    Get,
    Head,
}

impl ReadMethod {
    fn as_http(&self) -> Method {
        match self {
            Self::Get => Method::GET,
            Self::Head => Method::HEAD,
        }
    }
}

#[derive(Serialize, Deserialize)]
enum Reply {
    Allowed,
    Denied,
    Unavailable,
    Page {
        status: u16,
        content_type: Option<String>,
        body: Bytes,
    },
}

// The receiving operator writes a private (0600) array of these exact grants
// into the receiver profile's browser-ports.json. Missing policy denies all.
// peer and workspace are the same hexadecimal IDs printed by octoii.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublishedPort {
    peer: String,
    workspace: String,
    generation: u64,
    port: u16,
}

struct LocalPort {
    state: Weak<super::ExecFields>,
    principal: CallerPrincipal,
    session: SessionId,
    endpoint: ExecEndpoint,
    scope: Scope,
    authority: String,
    token: String,
}

impl ProcManager {
    pub(crate) async fn open_browser_port(
        &self,
        principal: &CallerPrincipal,
        session: SessionId,
        host: HostId,
        port: u16,
    ) -> Result<BrowserPort> {
        if port == 0 {
            return Err(
                GateError::InvalidRequest("Browser requires a nonzero Host port".into()).into(),
            );
        }
        let scope = {
            let state = self.state.clone();
            let (workspace, generation) = authorize_local(&state, principal, session)?;
            if host == state.kernel.host() {
                return Err(GateError::UnknownHost.into());
            }
            Scope {
                host,
                workspace,
                generation,
                port,
            }
        };
        let endpoint = self
            .exec_endpoint()
            .cloned()
            .ok_or(GateError::UnknownHost)?;
        let mut lease = self.browsers.ports.reserve()?;
        match exchange(&endpoint, scope, PortRequest::Probe).await? {
            Reply::Allowed => (),
            Reply::Denied => return Err(GateError::Unauthorized.into()),
            _ => return Err(host_error("Browser port is unavailable")),
        }
        let listener = TcpListener::bind(loopback(0)).await.map_err(host_error)?;
        let address = listener.local_addr().map_err(host_error)?;
        let authority = address.to_string();
        let expires_ms = self.now().saturating_add(MAX_LEASE_MS);
        lease.bind(address.port(), expires_ms)?;
        let origin = format!("http://{authority}");
        let mut token = [0; 32];
        OsRng.fill_bytes(&mut token);
        let token = hex::encode(token);
        let port = Rc::new(LocalPort {
            state: Rc::downgrade(&self.state.0),
            principal: principal.clone(),
            session,
            endpoint,
            scope,
            authority,
            token: token.clone(),
        });
        let (bind_window, window) = oneshot::channel::<watch::Receiver<()>>();
        let clock = self.clock.clone();
        let listener = tokio::task::spawn_local(async move {
            let _lease = lease;
            let window_closed = async move {
                if let Ok(mut window) = window.await {
                    let _ = window.wait_for(|_| false).await;
                }
            };
            tokio::select! {
                biased;
                _ = clock.sleep_until(expires_ms) => {}
                _ = window_closed => {}
                _ = accept_local(listener, port) => {}
            }
        });
        Ok(BrowserPort {
            origin,
            token,
            bind_window: Some(bind_window),
            listener,
        })
    }

    pub(crate) async fn serve_browser_port(
        &self,
        mut connection: ExecConnection,
        payload: &[u8],
    ) -> io::Result<()> {
        if payload.len() > MAX_PATH + 128 {
            return Err(invalid("oversized Browser port request"));
        }
        let (query, suffix): (Query, _) =
            postcard::take_from_bytes(payload).map_err(io::Error::other)?;
        if !suffix.is_empty() {
            return Err(invalid("invalid Browser port request"));
        }
        let reply = if !self.authorize_incoming_port(&connection, query.scope).await {
            Reply::Denied
        } else {
            match query.request {
                PortRequest::Probe => Reply::Allowed,
                PortRequest::Read { method, path } => {
                    let fetch = timeout(
                        UPSTREAM_LIMIT,
                        fetch_loopback(query.scope.port, method.as_http(), &path),
                    );
                    let received = tokio::select! {
                        reply = fetch => reply,
                        _ = connection.recv() => return Ok(()),
                    };
                    if !self.authorize_incoming_port(&connection, query.scope).await {
                        Reply::Denied
                    } else {
                        received
                            .ok()
                            .and_then(std::result::Result::ok)
                            .unwrap_or(Reply::Unavailable)
                    }
                }
            }
        };
        let wire = postcard::to_stdvec(&reply).map_err(io::Error::other)?;
        timeout(UPSTREAM_LIMIT, async {
            connection
                .send(wire.into())
                .await
                .map_err(io::Error::other)?;
            // Wait for the requester to read the one response before closing
            // the last QUIC session handle.
            let _ = connection.recv().await;
            Ok(())
        })
        .await?
    }

    async fn authorize_incoming_port(&self, connection: &ExecConnection, scope: Scope) -> bool {
        let state = self.state.clone();
        if scope.host != state.kernel.host()
            || scope.port == 0
            || connection
                .authorize(scope.workspace, scope.generation, AccessMode::ReadOnly)
                .is_err()
        {
            return false;
        }
        let Some(workspace) = state.kernel.workspace(scope.workspace) else {
            return false;
        };
        workspace.generation == scope.generation
            && crate::platform::workspace::workspace_identity(&workspace.root).ok()
                == Some(workspace.identity)
            && permits_browser_port(
                &state.profile_root,
                connection.peer(),
                scope.workspace,
                scope.generation,
                scope.port,
            )
    }
}

fn authorize_local(
    state: &ExecContext,
    principal: &CallerPrincipal,
    session: SessionId,
) -> Result<(WorkspaceId, u64)> {
    state.kernel.authorize(
        principal,
        Operation::BrowserOpen(session),
        state.clock.now_ms(),
    )?;
    let workspace = state
        .kernel
        .session(session)
        .ok_or(GateError::UnknownSession)?
        .workspace;
    Ok((workspace, state.checkout_generation(session)?))
}

pub(super) fn permits_browser_port(
    profile_root: &Path,
    peer: HostId,
    workspace: WorkspaceId,
    generation: u64,
    port: u16,
) -> bool {
    published_browser_ports(profile_root, peer, workspace, generation)
        .is_some_and(|ports| ports.contains(&port))
}

pub(super) fn published_browser_ports(
    profile_root: &Path,
    peer: HostId,
    workspace: WorkspaceId,
    generation: u64,
) -> Option<BTreeSet<u16>> {
    let bytes = files::read(&profile_root.join(POLICY_FILE), MAX_POLICY_BYTES).ok()??;
    let rules: Vec<PublishedPort> = serde_json::from_slice(&bytes).ok()?;
    let peer = peer.to_string();
    let workspace = workspace.to_string();
    Some(
        rules
            .into_iter()
            .filter_map(|rule| {
                (rule.peer == peer
                    && rule.workspace == workspace
                    && rule.generation == generation
                    && rule.port != 0)
                    .then_some(rule.port)
            })
            .collect(),
    )
}

async fn exchange(endpoint: &ExecEndpoint, scope: Scope, request: PortRequest) -> Result<Reply> {
    timeout(CONNECT_LIMIT, async {
        let mut connection = endpoint.dial(scope.host).await.map_err(peer_error)?;
        let mut wire = HOST_PORT_TAG.to_vec();
        wire.extend(postcard::to_stdvec(&Query { scope, request }).map_err(host_error)?);
        connection.send(wire.into()).await.map_err(peer_error)?;
        let wire = connection
            .recv()
            .await
            .map_err(peer_error)?
            .filter(|wire| wire.len() <= MAX_BODY + 512)
            .ok_or_else(|| host_error("invalid Browser port response"))?;
        let (reply, suffix) = postcard::take_from_bytes(&wire).map_err(host_error)?;
        if !suffix.is_empty() {
            return Err(host_error("invalid Browser port response"));
        }
        Ok(reply)
    })
    .await
    .map_err(host_error)?
}

fn peer_error(error: ExecPeerError) -> crate::error::DaemonError {
    match error {
        ExecPeerError::Unauthorized | ExecPeerError::WrongPeer => GateError::Unauthorized.into(),
        _ => host_error(error),
    }
}

async fn accept_local(listener: TcpListener, port: Rc<LocalPort>) {
    let mut requests = JoinSet::new();
    loop {
        tokio::select! {
            accepted = listener.accept(), if requests.len() < MAX_CONNECTIONS => {
                let Ok((client, peer)) = accepted else { return };
                if peer.ip().is_loopback() {
                    let port = port.clone();
                    requests.spawn_local(async move {
                        let _ = timeout(LOCAL_LIMIT, serve_local(client, port)).await;
                    });
                }
            }
            Some(_) = requests.join_next(), if !requests.is_empty() => {}
        }
    }
}

async fn serve_local(client: TcpStream, port: Rc<LocalPort>) -> hyper::Result<()> {
    server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(2))
        .keep_alive(false)
        .max_headers(32)
        .max_buf_size(MAX_HEADERS)
        .serve_connection(
            TokioIo::new(client),
            service_fn(move |request| {
                let port = port.clone();
                async move { Ok::<_, Infallible>(port.respond(request).await) }
            }),
        )
        .await
}

impl LocalPort {
    async fn respond(&self, request: Request<Incoming>) -> Response<Full<Bytes>> {
        let Some(request) = self.authorize_request(&request) else {
            return reply(StatusCode::FORBIDDEN, None, Bytes::new());
        };
        if !self.authorized().await {
            return reply(StatusCode::FORBIDDEN, None, Bytes::new());
        }
        let response = exchange(&self.endpoint, self.scope, request).await;
        if !self.authorized().await {
            return reply(StatusCode::FORBIDDEN, None, Bytes::new());
        }
        match response {
            Ok(Reply::Page {
                status,
                content_type,
                body,
            }) if body.len() <= MAX_BODY => {
                let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
                if !status.is_success() && !status.is_client_error() && !status.is_server_error() {
                    return reply(StatusCode::BAD_GATEWAY, None, Bytes::new());
                }
                reply(status, content_type.as_deref(), body)
            }
            Ok(Reply::Denied) | Err(crate::error::DaemonError::Gate(GateError::Unauthorized)) => {
                reply(StatusCode::FORBIDDEN, None, Bytes::new())
            }
            _ => reply(StatusCode::BAD_GATEWAY, None, Bytes::new()),
        }
    }

    async fn authorized(&self) -> bool {
        let Some(state) = self.state.upgrade() else {
            return false;
        };
        let state = super::ExecContext(state);
        authorize_local(&state, &self.principal, self.session)
            .is_ok_and(|scope| scope == (self.scope.workspace, self.scope.generation))
    }

    fn authorize_request(&self, request: &Request<Incoming>) -> Option<PortRequest> {
        let headers = request.headers();
        let mut hosts = headers.get_all(header::HOST).iter();
        if request.version() != Version::HTTP_11
            || hosts.next()?.as_bytes() != self.authority.as_bytes()
            || hosts.next().is_some()
            || headers.contains_key(header::TRANSFER_ENCODING)
            || headers
                .get(header::CONTENT_LENGTH)
                .is_some_and(|value| value != "0")
            || headers.contains_key(header::UPGRADE)
            || headers.contains_key(header::ORIGIN)
            || headers
                .get("sec-fetch-site")
                .is_some_and(|site| !matches!(site.as_bytes(), b"none" | b"same-origin"))
            || headers.get(header::REFERER).is_some_and(|referer| {
                !referer
                    .to_str()
                    .ok()
                    .and_then(|url| url.strip_prefix("http://"))
                    .and_then(|url| url.strip_prefix(&self.authority))
                    .is_some_and(|path| path.starts_with('/'))
            })
            || request.uri().scheme().is_some()
            || request.uri().authority().is_some()
        {
            return None;
        }
        let (token, path) = request
            .uri()
            .path_and_query()?
            .as_str()
            .strip_prefix('/')?
            .split_once('/')?;
        if token.len() != self.token.len()
            || !bool::from(token.as_bytes().ct_eq(self.token.as_bytes()))
        {
            return None;
        }
        let path = format!("/{path}");
        if !valid_path(&path) {
            return None;
        }
        let method = match *request.method() {
            Method::GET => ReadMethod::Get,
            Method::HEAD => ReadMethod::Head,
            _ => return None,
        };
        Some(PortRequest::Read { method, path })
    }
}

fn reply(status: StatusCode, content_type: Option<&str>, body: Bytes) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(body));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_TYPE, passive_content_type(content_type));
    for (name, value) in [
        (header::CACHE_CONTROL, "no-store"),
        (header::REFERRER_POLICY, "no-referrer"),
        (header::CONTENT_SECURITY_POLICY, ORIGIN_POLICY),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (
            header::HeaderName::from_static("cross-origin-resource-policy"),
            "same-origin",
        ),
    ] {
        headers.insert(name, header::HeaderValue::from_static(value));
    }
    response
}

fn passive_content_type(value: Option<&str>) -> header::HeaderValue {
    let permitted = value.filter(|value| {
        let media = value.split(';').next().unwrap_or_default().trim();
        value.len() < 256
            && matches!(
                media.to_ascii_lowercase().as_str(),
                "text/html"
                    | "text/plain"
                    | "text/css"
                    | "application/json"
                    | "image/png"
                    | "image/jpeg"
                    | "image/gif"
                    | "image/webp"
                    | "image/avif"
                    | "image/svg+xml"
                    | "image/x-icon"
                    | "image/vnd.microsoft.icon"
                    | "font/woff"
                    | "font/woff2"
            )
    });
    permitted
        .and_then(|value| header::HeaderValue::from_str(value).ok())
        .unwrap_or_else(|| header::HeaderValue::from_static("text/plain; charset=utf-8"))
}

async fn fetch_loopback(port: u16, method: Method, path: &str) -> io::Result<Reply> {
    if !valid_path(path) {
        return Err(invalid("invalid Browser request path"));
    }
    let stream = TcpStream::connect(loopback(port)).await?;
    let (mut client, connection) = client::conn::http1::Builder::new()
        .max_headers(32)
        .max_buf_size(MAX_HEADERS)
        .handshake(TokioIo::new(stream))
        .await
        .map_err(io::Error::other)?;
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, loopback(port).to_string())
        .header(header::CONNECTION, "close")
        .header(header::ACCEPT_ENCODING, "identity")
        .body(Empty::<Bytes>::new())
        .map_err(io::Error::other)?;
    let read = async move {
        let response = client
            .send_request(request)
            .await
            .map_err(io::Error::other)?;
        let status = response.status();
        if !status.is_success() && !status.is_client_error() && !status.is_server_error() {
            return Err(invalid("Browser service redirect or upgrade"));
        }
        if response
            .headers()
            .get(header::CONTENT_ENCODING)
            .is_some_and(|value| value != "identity")
        {
            return Err(invalid("Browser service returned unsupported encoding"));
        }
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .filter(|value| value.len() < 256)
            .map(str::to_owned);
        let body = http_body_util::Limited::new(response.into_body(), MAX_BODY)
            .collect()
            .await
            .map_err(io::Error::other)?
            .to_bytes();
        Ok(Reply::Page {
            status: status.as_u16(),
            content_type,
            body,
        })
    };
    tokio::pin!(read);
    tokio::select! {
        result = &mut read => result,
        result = connection => {
            result.map_err(io::Error::other)?;
            read.await
        }
    }
}

fn loopback(port: u16) -> SocketAddrV4 {
    SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)
}

fn valid_path(path: &str) -> bool {
    path.len() <= MAX_PATH && validate_host_port_path(path).is_ok()
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
pub(in crate::exec) mod tests;
