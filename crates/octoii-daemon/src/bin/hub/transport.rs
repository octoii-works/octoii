use std::future::IntoFuture as _;
use std::io;
use std::time::Duration;

use axum::{
    Router,
    extract::{DefaultBodyLimit, State, WebSocketUpgrade, ws},
    http::StatusCode,
    response::Response,
    routing::post,
};
use bytes::Bytes;
use futures_util::{StreamExt as _, stream::FuturesUnordered};
use octoii_runtime::hub::{MAX_HUB_MESSAGE, read_hub_message, write_hub_message};
use siphon_store::{Result, StoreError};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{mpsc, oneshot},
};

use super::NativeHub;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_CONNECTIONS: usize = 128;
const QUEUE_SIZE: usize = 32;

type Request = (Bytes, oneshot::Sender<Result<Bytes>>);
type Proxy = mpsc::Sender<Request>;

pub(in super::super) async fn serve_http(listener: TcpListener, hub: NativeHub) -> io::Result<()> {
    let (proxy, requests) = mpsc::channel(QUEUE_SIZE);
    let router = Router::new()
        .route("/sync", post(http_request).get(websocket_upgrade))
        .layer(DefaultBodyLimit::max(MAX_HUB_MESSAGE))
        .with_state(proxy);
    tokio::select! {
        result = axum::serve(listener, router).into_future() => result,
        result = run_handler(hub, requests) => result,
    }
}

pub(in super::super) async fn serve_tcp(listener: TcpListener, hub: NativeHub) -> io::Result<()> {
    let (proxy, requests) = mpsc::channel(QUEUE_SIZE);
    tokio::select! {
        result = accept_tcp(listener, proxy) => result,
        result = run_handler(hub, requests) => result,
    }
}

async fn run_handler(hub: NativeHub, requests: mpsc::Receiver<Request>) -> io::Result<()> {
    // The native Hub GC backend uses blocking pack I/O. Keep its authority
    // serialized on one worker while listeners drive connections independently.
    let (stop, stopped) = oneshot::channel::<()>();
    let runtime = tokio::runtime::Handle::current();
    let worker = tokio::task::spawn_blocking(move || {
        runtime.block_on(async {
            tokio::select! {
                _ = stopped => {}
                () = handle_requests(hub, requests) => {}
            }
        });
    });
    let result = worker.await.map_err(io::Error::other);
    drop(stop);
    result
}

async fn accept_tcp(listener: TcpListener, proxy: Proxy) -> io::Result<()> {
    let mut connections = FuturesUnordered::new();
    loop {
        tokio::select! {
            connection = listener.accept(), if connections.len() < MAX_CONNECTIONS => {
                let (stream, _) = connection?;
                connections.push(serve_tcp_connection(stream, &proxy));
            }
            _ = connections.next(), if !connections.is_empty() => {}
        }
    }
}

async fn serve_tcp_connection(mut stream: TcpStream, proxy: &Proxy) -> Result<()> {
    stream.set_nodelay(true)?;
    loop {
        let next = tokio::time::timeout(REQUEST_TIMEOUT, async {
            let Some(message) = read_hub_message(&mut stream).await? else {
                return Ok::<_, StoreError>(None);
            };
            let response = request(proxy, message).await?;
            write_hub_message(&mut stream, response).await?;
            Ok(Some(()))
        })
        .await
        .map_err(|error| io::Error::new(io::ErrorKind::TimedOut, error))??;
        if next.is_none() {
            return Ok(());
        }
    }
}

async fn handle_requests(mut hub: NativeHub, mut requests: mpsc::Receiver<Request>) {
    let mut gc = tokio::time::interval(Duration::from_secs(1));
    gc.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let (message, response) = tokio::select! {
            next = requests.recv() => {
                let Some(next) = next else { return };
                next
            }
            _ = gc.tick() => {
                hub.sweep().await;
                continue;
            }
        };
        if !response.is_closed() {
            let result = hub.handle(message).await;
            let _ = response.send(result);
        }
    }
}

async fn request(proxy: &Proxy, message: Bytes) -> Result<Bytes> {
    let (send, reply) = oneshot::channel();
    proxy
        .send((message, send))
        .await
        .map_err(|_| StoreError::ReadOnly)?;
    reply.await.map_err(|_| StoreError::ReadOnly)?
}

async fn http_request(
    State(proxy): State<Proxy>,
    message: Bytes,
) -> std::result::Result<Bytes, StatusCode> {
    let reply = tokio::time::timeout(REQUEST_TIMEOUT, request(&proxy, message))
        .await
        .map_err(|_| StatusCode::GATEWAY_TIMEOUT)?;
    reply.map_err(|error| match error {
        StoreError::ReadOnly => StatusCode::SERVICE_UNAVAILABLE,
        StoreError::Overflow => StatusCode::PAYLOAD_TOO_LARGE,
        StoreError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::BAD_REQUEST,
    })
}

async fn websocket_upgrade(socket: WebSocketUpgrade, State(proxy): State<Proxy>) -> Response {
    socket
        .max_message_size(MAX_HUB_MESSAGE)
        .max_frame_size(MAX_HUB_MESSAGE)
        .on_upgrade(move |socket| serve_websocket(socket, proxy))
}

async fn serve_websocket(mut socket: ws::WebSocket, proxy: Proxy) {
    while let Ok(Some(Ok(message))) = tokio::time::timeout(REQUEST_TIMEOUT, socket.recv()).await {
        match message {
            ws::Message::Binary(message) => {
                let exchange = async {
                    let response = request(&proxy, message).await.map_err(io::Error::other)?;
                    socket
                        .send(ws::Message::Binary(response))
                        .await
                        .map_err(io::Error::other)
                };
                if !matches!(
                    tokio::time::timeout(REQUEST_TIMEOUT, exchange).await,
                    Ok(Ok(()))
                ) {
                    return;
                }
            }
            ws::Message::Ping(_) | ws::Message::Pong(_) => {}
            _ => return,
        }
    }
}
