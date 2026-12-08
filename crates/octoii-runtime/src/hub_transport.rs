use std::{
    fmt, io,
    sync::{Mutex, mpsc},
    time::{Duration, Instant},
};

use http_body_util::Full;
use hyper::{
    Method, Request, StatusCode,
    body::Bytes,
    header::{ACCEPT, ACCEPT_ENCODING, CONTENT_TYPE},
};
use octoii_storage::native::AuthenticatedHubTransport;
use tokio::runtime::{self, Handle};
use url::Url;

use crate::https::{HttpsClient, bounded_body, timed_out};

// Matches the native Siphon Hub wire limit, including the signed envelope.
const MAX_HUB_MESSAGE: usize = 34 * 1024 * 1024;
const HUB_TIMEOUT: Duration = Duration::from_secs(30);
const SYNC_PATH: &str = "/sync";

/// Exchanges signed Siphon Hub messages over certificate-verified HTTPS.
pub struct HttpsHub {
    endpoint: Url,
    client: HttpsClient,
    runtime: Handle,
    timeout: Duration,
}

impl fmt::Debug for HttpsHub {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("HttpsHub")
            .field("endpoint", &self.endpoint)
            .finish_non_exhaustive()
    }
}

impl HttpsHub {
    /// Accepts an HTTPS origin or its `/sync` URL, using the bundled Mozilla roots.
    ///
    /// Captures the running Tokio handle, or uses the process-wide Hub I/O
    /// runtime when created on a thread without an entered Tokio runtime.
    pub fn new(endpoint: &str) -> io::Result<Self> {
        let endpoint = parse_endpoint(endpoint)?;
        let runtime = match Handle::try_current() {
            Ok(handle) => handle,
            Err(_) => background_runtime()?,
        };
        Self::for_endpoint(endpoint, runtime)
    }

    /// Uses an explicitly selected, running Tokio I/O runtime.
    pub fn with_runtime(endpoint: &str, runtime: Handle) -> io::Result<Self> {
        Self::for_endpoint(parse_endpoint(endpoint)?, runtime)
    }

    fn for_endpoint(endpoint: Url, runtime: Handle) -> io::Result<Self> {
        Ok(Self {
            endpoint,
            client: HttpsClient::mozilla()?,
            runtime,
            timeout: HUB_TIMEOUT,
        })
    }
}

fn parse_endpoint(endpoint: &str) -> io::Result<Url> {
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
    Ok(endpoint)
}

fn background_runtime() -> io::Result<Handle> {
    static RUNTIME: Mutex<Option<runtime::Runtime>> = Mutex::new(None);
    let mut slot = RUNTIME
        .lock()
        .map_err(|_| io::Error::other("Hub HTTPS I/O runtime lock poisoned"))?;
    if let Some(runtime) = slot.as_ref() {
        return Ok(runtime.handle().clone());
    }
    let runtime = runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .thread_name("octoii-hub-io")
        .enable_io()
        .enable_time()
        .build()?;
    let handle = runtime.handle().clone();
    *slot = Some(runtime);
    Ok(handle)
}

impl AuthenticatedHubTransport for HttpsHub {
    fn exchange(&mut self, request: &[u8]) -> io::Result<Vec<u8>> {
        // The native ABI calls on its own OS worker. Waiting directly on any
        // Tokio thread could starve the executor running the HTTP exchange.
        if Handle::try_current().is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "synchronous Hub exchange requires a native worker outside Tokio",
            ));
        }
        if !(1..=MAX_HUB_MESSAGE).contains(&request.len()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Hub request must contain 1 to {MAX_HUB_MESSAGE} bytes"),
            ));
        }

        let deadline = Instant::now() + self.timeout;
        let request = Request::builder()
            .method(Method::POST)
            .header(CONTENT_TYPE, "application/octet-stream")
            .header(ACCEPT, "application/octet-stream")
            .header(ACCEPT_ENCODING, "identity")
            .body(Full::new(Bytes::copy_from_slice(request)))
            .expect("constant Hub request headers");
        let (send, receive) = mpsc::sync_channel(1);
        let endpoint = self.endpoint.clone();
        let client = self.client.clone();
        let task = self.runtime.spawn(async move {
            let result = client
                .request(&endpoint, request, deadline, hub_response)
                .await;
            let _ = send.send(result);
        });
        match receive.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                task.abort();
                Err(timed_out("Hub HTTPS request timed out"))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(io::Error::other("Hub HTTPS task ended without a reply"))
            }
        }
    }
}

async fn hub_response(response: hyper::Response<hyper::body::Incoming>) -> io::Result<Vec<u8>> {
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
    let reply = bounded_body(response, MAX_HUB_MESSAGE).await?;
    if reply.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "Hub response is empty",
        ));
    }
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::https::tests::TlsFixture;
    use futures_util::stream;
    use http_body_util::{BodyExt, StreamBody};
    use hyper::{
        Response,
        body::Frame,
        header::{CONTENT_LENGTH, LOCATION},
    };
    use std::{convert::Infallible, sync::Arc};
    use tokio::{
        sync::{Notify, oneshot},
        time,
    };

    fn fixture_hub(fixture: &TlsFixture, timeout: Duration) -> HttpsHub {
        let mut hub = HttpsHub::with_runtime(fixture.endpoint.as_str(), Handle::current()).unwrap();
        hub.client = fixture.client.clone();
        hub.timeout = timeout;
        hub
    }

    fn native_exchange(
        mut hub: HttpsHub,
        request: &'static [u8],
    ) -> oneshot::Receiver<io::Result<Vec<u8>>> {
        let (send, receive) = oneshot::channel();
        std::thread::spawn(move || {
            let _ = send.send(hub.exchange(request));
        });
        receive
    }

    #[tokio::test]
    async fn native_worker_runs_https_concurrently_and_cancels_only_its_stalled_request() {
        struct NotifyOnDrop(Arc<Notify>);
        impl Drop for NotifyOnDrop {
            fn drop(&mut self) {
                self.0.notify_one();
            }
        }

        let waiting = Arc::new(Notify::new());
        let cancelled = Arc::new(Notify::new());
        let fixture = TlsFixture::serve({
            let waiting = waiting.clone();
            let cancelled = cancelled.clone();
            move |request| {
                let waiting = waiting.clone();
                let cancelled = cancelled.clone();
                async move {
                    assert_eq!(request.method(), Method::POST);
                    assert_eq!(request.uri().path(), SYNC_PATH);
                    assert_eq!(request.headers()[CONTENT_TYPE], "application/octet-stream");
                    assert_eq!(request.headers()[ACCEPT_ENCODING], "identity");
                    let body = request.into_body().collect().await.unwrap().to_bytes();
                    if body == b"slow".as_slice() {
                        let _inflight = NotifyOnDrop(cancelled);
                        waiting.notify_one();
                        std::future::pending::<()>().await;
                    }
                    Response::new(Full::new(body))
                }
            }
        })
        .await;

        let mut fast = fixture_hub(&fixture, Duration::from_secs(3));
        assert_eq!(
            fast.exchange(b"wrong thread").unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );

        let mut slow = native_exchange(fixture_hub(&fixture, Duration::from_secs(1)), b"slow");
        time::timeout(Duration::from_secs(2), waiting.notified())
            .await
            .unwrap();
        let healthy = native_exchange(fast, b"healthy");
        assert_eq!(
            time::timeout(Duration::from_secs(2), healthy)
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            b"healthy"
        );
        assert!(matches!(
            slow.try_recv(),
            Err(oneshot::error::TryRecvError::Empty)
        ));
        let failure = time::timeout(Duration::from_secs(2), slow)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert_eq!(failure.kind(), io::ErrorKind::TimedOut);
        time::timeout(Duration::from_secs(2), cancelled.notified())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn fallback_io_runtime_executes_a_native_exchange_without_an_entered_runtime() {
        let fixture = TlsFixture::serve(|_| async {
            Response::new(Full::new(Bytes::from_static(b"fallback")))
        })
        .await;
        let endpoint = fixture.endpoint.to_string();
        let client = fixture.client.clone();
        let (send, receive) = oneshot::channel();
        std::thread::spawn(move || {
            assert!(Handle::try_current().is_err());
            let mut hub = HttpsHub::new(&endpoint).unwrap();
            let second = HttpsHub::new(&endpoint).unwrap();
            assert_eq!(hub.runtime.id(), second.runtime.id());
            hub.client = client;
            let _ = send.send(hub.exchange(b"fallback"));
        });
        assert_eq!(
            time::timeout(Duration::from_secs(3), receive)
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            b"fallback"
        );
    }

    #[tokio::test]
    async fn rejects_oversized_length_and_streamed_data_at_the_hub_limit() {
        let fixture = TlsFixture::serve(|request| async move {
            let body = request.into_body().collect().await.unwrap().to_bytes();
            if body == b"claimed".as_slice() {
                Response::builder()
                    .header(CONTENT_LENGTH, MAX_HUB_MESSAGE + 1)
                    .body(
                        StreamBody::new(stream::pending::<Result<Frame<Bytes>, Infallible>>())
                            .boxed(),
                    )
                    .unwrap()
            } else {
                let chunk = Bytes::from(vec![b'x'; 1024 * 1024]);
                let frames = (0..35).map(move |_| Ok::<_, Infallible>(Frame::data(chunk.clone())));
                Response::new(StreamBody::new(stream::iter(frames)).boxed())
            }
        })
        .await;
        for request in [b"claimed".as_slice(), b"streamed".as_slice()] {
            let reply = native_exchange(fixture_hub(&fixture, Duration::from_secs(5)), request);
            let error = time::timeout(Duration::from_secs(5), reply)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(
                error.to_string(),
                "HTTPS response body exceeds its byte limit"
            );
        }
    }

    #[tokio::test]
    async fn hub_status_errors_discard_bodies_and_never_follow_redirects() {
        let redirect = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let location = format!("http://{}/redirected", redirect.local_addr().unwrap());
        let fixture = TlsFixture::serve(move |request| {
            let location = location.clone();
            async move {
                let body = request.into_body().collect().await.unwrap().to_bytes();
                let status = if body == b"forbidden".as_slice() {
                    StatusCode::FORBIDDEN
                } else {
                    StatusCode::TEMPORARY_REDIRECT
                };
                Response::builder()
                    .status(status)
                    .header(LOCATION, location)
                    .body(Full::new(Bytes::from_static(b"private-reply-sentinel")))
                    .unwrap()
            }
        })
        .await;
        for (request, expected) in [
            (b"forbidden".as_slice(), io::ErrorKind::PermissionDenied),
            (b"redirect".as_slice(), io::ErrorKind::Other),
        ] {
            let reply = native_exchange(fixture_hub(&fixture, Duration::from_secs(3)), request);
            let error = time::timeout(Duration::from_secs(2), reply)
                .await
                .unwrap()
                .unwrap()
                .unwrap_err();
            assert_eq!(error.kind(), expected);
            assert!(!format!("{error:?}").contains("private-reply-sentinel"));
        }
        assert!(
            time::timeout(Duration::from_millis(25), redirect.accept())
                .await
                .is_err()
        );
    }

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
