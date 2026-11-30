use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::{Bytes, BytesMut};
use ed25519_dalek::SigningKey;
use futures_util::{FutureExt as _, SinkExt as _, StreamExt as _};
use octoii_tunnel::{FramedStream, PeerAddr, Session, Tunnel, framing::MAX_FRAME_LEN};
use rand::{RngCore, rngs::OsRng};
use reqwest::Url;
use siphon_hub::{HubOperation, HubResponse};
use siphon_store::{ChunkId, DeviceId, ScopeId, SignedRequest, StoreError};
use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _},
    net::TcpStream,
    sync::Mutex,
};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, tungstenite};

use crate::SYNC_ALPN;

use super::{AUDIENCE_REQUEST, HubReply, HubRequest, MAX_HUB_MESSAGE, wire::check_size};

type Result<T> = std::result::Result<T, StoreError>;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub struct HubClient {
    endpoint: Endpoint,
}

#[derive(Clone)]
enum Endpoint {
    Http { client: reqwest::Client, url: Url },
    WebSocket(Url),
    Tcp(SocketAddr),
    Tunnel(Arc<TunnelEndpoint>),
}

impl Endpoint {
    fn is_authenticated(&self) -> bool {
        match self {
            Self::Http { url, .. } => url.scheme() == "https" || is_loopback(url),
            Self::WebSocket(url) => url.scheme() == "wss" || is_loopback(url),
            Self::Tcp(address) => address.ip().is_loopback(),
            Self::Tunnel(_) => true,
        }
    }
}

fn is_loopback(url: &Url) -> bool {
    url.host_str().is_some_and(|host| {
        host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    })
}

struct TunnelEndpoint {
    tunnel: Arc<Tunnel>,
    peer: PeerAddr,
    session: Mutex<Option<Session>>,
}

impl TunnelEndpoint {
    async fn session(&self) -> Result<Session> {
        let mut cached = self.session.lock().await;
        if let Some(session) = &*cached
            && session.closed().now_or_never().is_none()
        {
            return Ok(session.clone());
        }
        let session = Box::pin(self.tunnel.connect(self.peer.clone(), SYNC_ALPN))
            .await
            .map_err(io::Error::other)?;
        *cached = Some(session.clone());
        Ok(session)
    }
}

impl HubClient {
    pub fn same_endpoint(&self, other: &Self) -> bool {
        match (&self.endpoint, &other.endpoint) {
            (Endpoint::Http { url: left, .. }, Endpoint::Http { url: right, .. })
            | (Endpoint::WebSocket(left), Endpoint::WebSocket(right)) => left == right,
            (Endpoint::Tcp(left), Endpoint::Tcp(right)) => left == right,
            (Endpoint::Tunnel(left), Endpoint::Tunnel(right)) => Arc::ptr_eq(left, right),
            _ => false,
        }
    }

    pub fn http(mut url: Url) -> Self {
        if url.path() == "/" {
            url.set_path("/sync");
        }
        let builder = reqwest::Client::builder().redirect(reqwest::redirect::Policy::none());
        let builder = if is_loopback(&url) {
            builder.no_proxy()
        } else {
            builder
        };
        let client = builder
            .build()
            .expect("fixed Hub HTTP client configuration");
        Self {
            endpoint: Endpoint::Http { client, url },
        }
    }

    pub fn websocket(mut url: Url) -> Self {
        if url.path() == "/" {
            url.set_path("/sync");
        }
        Self {
            endpoint: Endpoint::WebSocket(url),
        }
    }

    pub fn tcp(address: SocketAddr) -> Self {
        Self {
            endpoint: Endpoint::Tcp(address),
        }
    }

    pub fn tunnel(tunnel: Arc<Tunnel>, peer: PeerAddr) -> Self {
        Self {
            endpoint: Endpoint::Tunnel(Arc::new(TunnelEndpoint {
                tunnel,
                peer,
                session: Mutex::new(None),
            })),
        }
    }

    pub fn is_tunnel(&self) -> bool {
        matches!(self.endpoint, Endpoint::Tunnel(_))
    }

    pub async fn tunnel_session(&self) -> Result<Option<Session>> {
        let Endpoint::Tunnel(endpoint) = &self.endpoint else {
            return Ok(None);
        };
        with_timeout(CONNECT_TIMEOUT, endpoint.session())
            .await
            .map(Some)
    }

    pub(crate) async fn hub(
        &self,
        scope: ScopeId,
        credential: &HubCredential,
    ) -> Result<HubSession> {
        if !self.endpoint.is_authenticated() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "remote Hub connections require HTTPS, WSS, or a keyed tunnel",
            )
            .into());
        }
        let mut connection = with_timeout(CONNECT_TIMEOUT, async {
            match &self.endpoint {
                Endpoint::Http { client, url } => Ok(Connection::Http {
                    client: client.clone(),
                    url: url.clone(),
                }),
                Endpoint::WebSocket(url) => {
                    let config = tungstenite::protocol::WebSocketConfig::default()
                        .max_message_size(Some(MAX_HUB_MESSAGE))
                        .max_frame_size(Some(MAX_HUB_MESSAGE));
                    let (socket, _) = tokio_tungstenite::connect_async_with_config(
                        url.as_str(),
                        Some(config),
                        false,
                    )
                    .await
                    .map_err(io::Error::other)?;
                    Ok(Connection::WebSocket(Box::new(socket)))
                }
                Endpoint::Tcp(address) => {
                    let socket = TcpStream::connect(address).await?;
                    socket.set_nodelay(true)?;
                    Ok(Connection::Tcp(socket))
                }
                Endpoint::Tunnel(endpoint) => Ok(Connection::Tunnel(endpoint.session().await?)),
            }
        })
        .await?;
        let reply = connection
            .exchange(Bytes::from_static(AUDIENCE_REQUEST))
            .await?;
        let audience = reply
            .as_ref()
            .try_into()
            .map_err(|_| StoreError::InvalidFormat("invalid Hub audience"))?;
        Ok(HubSession {
            connection: Mutex::new(connection),
            scope,
            credential: credential.clone(),
            audience,
        })
    }
}

#[derive(Clone)]
pub(crate) struct HubCredential {
    signer: SigningKey,
    roster: Option<ChunkId>,
    key_epoch: u32,
}

impl HubCredential {
    pub(crate) fn new(signer: SigningKey, roster: Option<ChunkId>, key_epoch: u32) -> Self {
        Self {
            signer,
            roster,
            key_epoch,
        }
    }
}

pub(crate) struct HubSession {
    connection: Mutex<Connection>,
    scope: ScopeId,
    credential: HubCredential,
    audience: [u8; 32],
}

impl HubSession {
    pub(crate) async fn request(
        &self,
        operation: HubOperation<'_>,
    ) -> siphon_hub::Result<HubResponse> {
        let mut connection = self.connection.lock().await;
        let context = operation.request_context(self.scope, &self.audience)?;
        let mut nonce = [0; 16];
        OsRng.fill_bytes(&mut nonce);
        let mut request = SignedRequest {
            version: SignedRequest::VERSION,
            scope_id: self.scope,
            key_epoch: self.credential.key_epoch,
            auth_ref: self.credential.roster,
            action: context.action,
            timestamp_ms: unix_millis()?,
            nonce,
            payload_digest: context.payload_digest,
            writer: DeviceId(self.credential.signer.verifying_key().to_bytes()),
            signature: [0; 64],
        };
        request.sign(&self.credential.signer)?;
        let message = HubRequest::encode(&request, operation)?;
        let response = connection.exchange(message).await?;
        Ok(HubReply::decode(&response, nonce)?)
    }
}

enum Connection {
    Http { client: reqwest::Client, url: Url },
    WebSocket(Box<WebSocketStream<MaybeTlsStream<TcpStream>>>),
    Tcp(TcpStream),
    Tunnel(Session),
}

impl Connection {
    async fn exchange(&mut self, message: Bytes) -> Result<Bytes> {
        check_size(message.len())?;
        with_timeout(REQUEST_TIMEOUT, async {
            match self {
                Self::Http { client, url } => {
                    let response = client
                        .post(url.clone())
                        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
                        .body(message)
                        .send()
                        .await
                        .map_err(io::Error::other)?
                        .error_for_status()
                        .map_err(io::Error::other)?;
                    if let Some(len) = response.content_length() {
                        check_size(usize::try_from(len).map_err(|_| StoreError::Overflow)?)?;
                    }
                    let mut stream = response.bytes_stream();
                    let mut body = BytesMut::new();
                    while let Some(chunk) = stream.next().await {
                        let chunk = chunk.map_err(io::Error::other)?;
                        check_size(body.len().saturating_add(chunk.len()))?;
                        body.extend_from_slice(&chunk);
                    }
                    Ok(body.freeze())
                }
                Self::WebSocket(socket) => {
                    socket
                        .send(tungstenite::Message::Binary(message))
                        .await
                        .map_err(io::Error::other)?;
                    while let Some(message) = socket.next().await {
                        match message.map_err(io::Error::other)? {
                            tungstenite::Message::Binary(bytes) => return Ok(bytes),
                            tungstenite::Message::Ping(_) | tungstenite::Message::Pong(_) => {}
                            _ => {
                                return Err(StoreError::InvalidFormat(
                                    "unexpected Hub WebSocket response",
                                ));
                            }
                        }
                    }
                    Err(StoreError::InvalidFormat(
                        "Hub WebSocket closed before response",
                    ))
                }
                Self::Tcp(socket) => {
                    write_hub_message(socket, message).await?;
                    read_hub_message(socket)
                        .await?
                        .ok_or(StoreError::InvalidFormat(
                            "Hub TCP connection closed before response",
                        ))
                }
                Self::Tunnel(session) => {
                    let (send, recv) = session.open_bi().await.map_err(io::Error::other)?;
                    let mut stream = FramedStream::with_max_frame_len(send, recv, MAX_FRAME_LEN)
                        .map_err(io::Error::other)?;
                    send_peer_message(&mut stream, message).await?;
                    receive_peer_message(&mut stream).await
                }
            }
        })
        .await
    }
}

pub fn unix_millis() -> Result<u64> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_millis();
    millis.try_into().map_err(|_| StoreError::Overflow)
}

pub fn new_audience() -> [u8; 32] {
    let mut audience = [0; 32];
    OsRng.fill_bytes(&mut audience);
    audience
}

pub async fn write_hub_message(
    stream: &mut (impl AsyncWrite + Unpin),
    message: Bytes,
) -> Result<()> {
    check_size(message.len())?;
    stream
        .write_u32(message.len().try_into().map_err(|_| StoreError::Overflow)?)
        .await?;
    stream.write_all(&message).await?;
    stream.flush().await?;
    Ok(())
}

pub async fn read_hub_message(stream: &mut (impl AsyncRead + Unpin)) -> Result<Option<Bytes>> {
    let mut header = [0_u8; 4];
    if stream.read(&mut header[..1]).await? == 0 {
        return Ok(None);
    }
    stream.read_exact(&mut header[1..]).await?;
    let len = u32::from_be_bytes(header) as usize;
    check_size(len)?;
    let mut body = vec![0; len];
    stream.read_exact(&mut body).await?;
    Ok(Some(body.into()))
}

/// One message per direction. FIN separates HTTP-equivalent RPC messages.
pub async fn send_peer_message(stream: &mut FramedStream, message: Bytes) -> Result<()> {
    check_size(message.len())?;
    for offset in (0..message.len()).step_by(MAX_FRAME_LEN) {
        let end = (offset + MAX_FRAME_LEN).min(message.len());
        stream
            .send(message.slice(offset..end))
            .await
            .map_err(io::Error::other)?;
    }
    stream.finish().map_err(io::Error::other)?;
    Ok(())
}

pub async fn receive_peer_message(stream: &mut FramedStream) -> Result<Bytes> {
    let first = stream
        .recv()
        .await
        .map_err(io::Error::other)?
        .filter(|frame| !frame.is_empty())
        .ok_or(StoreError::InvalidFormat("missing Hub peer message"))?;
    let mut body = BytesMut::new();
    let mut len = first.len();
    while let Some(segment) = stream.recv().await.map_err(io::Error::other)? {
        if segment.is_empty() || !len.is_multiple_of(MAX_FRAME_LEN) {
            return Err(StoreError::InvalidFormat(
                "invalid Hub peer message segmentation",
            ));
        }
        check_size(len.saturating_add(segment.len()))?;
        if body.is_empty() {
            for chunk in first.chunks() {
                body.extend_from_slice(chunk);
            }
        }
        len += segment.len();
        for chunk in segment.chunks() {
            body.extend_from_slice(chunk);
        }
    }
    if body.is_empty() {
        return Ok(first.into_bytes());
    }
    Ok(body.freeze())
}

async fn with_timeout<T>(
    duration: Duration,
    operation: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::time::timeout(duration, operation)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Hub transport timed out"))?
}
