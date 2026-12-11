//! Loopback (`127.0.0.1:0`) `hyper 1` credential-injection proxy server.

use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use bytes::Bytes;
use http::header::{HeaderName, HeaderValue, HOST};
use http::{Request, Response, StatusCode, Uri};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::{Body, Frame, Incoming};
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use zeroize::Zeroizing;

use crate::policy::{validate_target_url, SecretBinding, ValidatedTarget};
use crate::redact::StreamingRedactor;
use crate::ssrf::validate_resolved_addrs;
use crate::ProxyError;

pub use crate::egress::HyperHttpForwarder;

pub const HEADER_PROXY_TOKEN: &str = "x-octoii-proxy-token";
pub const HEADER_SECRET_REF: &str = "x-octoii-secret-ref";
pub const HEADER_TARGET_URL: &str = "x-octoii-target-url";

pub type ProxyBoxBody = BoxBody<Bytes, hyper::Error>;
pub type ResolveFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Vec<SocketAddr>, ProxyError>> + Send + 'a>>;
pub type ForwardFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Response<ProxyBoxBody>, ProxyError>> + Send + 'a>>;

/// Decoupled vault interface for authenticating callers and resolving secret bindings.
pub trait SecretVault: Send + Sync {
    fn resolve(
        &self,
        caller_token: &str,
        secret_ref: &str,
    ) -> Result<(SecretBinding, Zeroizing<String>), ProxyError>;
}

/// Pluggable DNS resolver interface (injectable for deterministic offline SSRF testing).
pub trait HostResolver: Send + Sync {
    fn resolve<'a>(&'a self, host: &'a str, port: u16) -> ResolveFuture<'a>;
}

/// Default OS resolver backed by `tokio::net::lookup_host`.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemHostResolver;

impl HostResolver for SystemHostResolver {
    fn resolve<'a>(&'a self, host: &'a str, port: u16) -> ResolveFuture<'a> {
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((host, port))
                .await
                .map_err(|e| ProxyError::DnsResolutionFailed(e.to_string()))?;
            Ok(addrs.collect())
        })
    }
}

/// Pluggable upstream HTTP forwarder.
pub trait UpstreamForwarder: Send + Sync {
    fn forward<'a>(
        &'a self,
        target: &'a ValidatedTarget,
        resolved_addr: SocketAddr,
        req: Request<ProxyBoxBody>,
    ) -> ForwardFuture<'a>;
}

/// Running loopback `vault.proxy` HTTP server handle.
pub struct VaultProxyServer {
    local_addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
    join_handle: Option<JoinHandle<()>>,
}

impl VaultProxyServer {
    /// Binds exclusively to `127.0.0.1:0` and spawns the loopback proxy loop.
    pub async fn bind<V, R, F>(
        vault: Arc<V>,
        resolver: Arc<R>,
        forwarder: Arc<F>,
    ) -> std::io::Result<Self>
    where
        V: SecretVault + 'static,
        R: HostResolver + 'static,
        F: UpstreamForwarder + 'static,
    {
        let loopback = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
        let listener = TcpListener::bind(loopback).await?;
        let local_addr = listener.local_addr()?;
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();

        let join_handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accept_res = listener.accept() => {
                        let Ok((stream, _peer)) = accept_res else {
                            break;
                        };
                        let vault = Arc::clone(&vault);
                        let resolver = Arc::clone(&resolver);
                        let forwarder = Arc::clone(&forwarder);
                        tokio::spawn(async move {
                            let io = TokioIo::new(stream);
                            let svc = service_fn(move |req| {
                                let vault = Arc::clone(&vault);
                                let resolver = Arc::clone(&resolver);
                                let forwarder = Arc::clone(&forwarder);
                                async move {
                                    Ok::<_, std::convert::Infallible>(
                                        handle_request(req, vault.as_ref(), resolver.as_ref(), forwarder.as_ref()).await
                                    )
                                }
                            });
                            let _ = hyper::server::conn::http1::Builder::new()
                                .serve_connection(io, svc)
                                .await;
                        });
                    }
                }
            }
        });

        Ok(Self {
            local_addr,
            shutdown_tx: Some(shutdown_tx),
            join_handle: Some(join_handle),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.await;
        }
    }
}

impl Drop for VaultProxyServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

async fn handle_request(
    req: Request<Incoming>,
    vault: &dyn SecretVault,
    resolver: &dyn HostResolver,
    forwarder: &dyn UpstreamForwarder,
) -> Response<ProxyBoxBody> {
    match process_request(req, vault, resolver, forwarder).await {
        Ok(resp) => resp,
        Err(err) => error_response(err),
    }
}

async fn process_request(
    req: Request<Incoming>,
    vault: &dyn SecretVault,
    resolver: &dyn HostResolver,
    forwarder: &dyn UpstreamForwarder,
) -> Result<Response<ProxyBoxBody>, ProxyError> {
    let caller_token = extract_required_header(req.headers(), HEADER_PROXY_TOKEN)?;
    let secret_ref = extract_required_header(req.headers(), HEADER_SECRET_REF)?;
    let target_url = extract_required_header(req.headers(), HEADER_TARGET_URL)?;

    // 1. Authenticate caller and resolve binding + secret.
    let (binding, secret) = vault.resolve(caller_token, secret_ref)?;

    // 2. Validate target URL against scheme, userinfo, and host allowlist.
    let target = validate_target_url(target_url, &binding)?;

    // 3. Resolve host and enforce SSRF private/reserved IP checks.
    let addrs = resolver.resolve(&target.host, target.port).await?;
    let resolved_addr = validate_resolved_addrs(&addrs, binding.allow_private)?;

    // 4. Rebuild upstream request: strip internal proxy headers & inject target secret.
    let (mut parts, body) = req.into_parts();
    strip_internal_and_hop_headers(&mut parts.headers);

    let header_name = HeaderName::from_bytes(binding.header_name.as_bytes())
        .map_err(|_| ProxyError::InvalidPolicy("invalid header_name".to_string()))?;
    let injected_raw = Zeroizing::new(format!("{}{}", binding.value_prefix, secret.as_str()));
    let injected_val = HeaderValue::from_str(injected_raw.as_str())
        .map_err(|_| ProxyError::InvalidPolicy("secret cannot be encoded as HTTP header".to_string()))?;
    parts.headers.remove(&header_name);
    parts.headers.insert(header_name, injected_val);

    let host_header = format_host_header(&target);
    let host_val = HeaderValue::from_str(&host_header)
        .map_err(|_| ProxyError::InvalidTargetUrl("invalid host header".to_string()))?;
    parts.headers.insert(HOST, host_val);

    let path_and_query = &target.url[url::Position::BeforePath..];
    let origin_uri: Uri = (if path_and_query.is_empty() {
        "/"
    } else {
        path_and_query
    })
    .parse()
    .map_err(|e: http::uri::InvalidUri| ProxyError::InvalidTargetUrl(e.to_string()))?;
    parts.uri = origin_uri;

    let upstream_req = Request::from_parts(parts, body.boxed());

    // 5. Forward without following 3xx redirects.
    let upstream_resp = forwarder.forward(&target, resolved_addr, upstream_req).await?;

    // 6. Scrub echoed secrets from response headers AND stream body through zero-buffer StreamingRedactor.
    let (mut resp_parts, resp_body) = upstream_resp.into_parts();
    resp_parts.headers.remove(http::header::CONTENT_LENGTH);
    resp_parts.headers.remove(http::header::TRANSFER_ENCODING);
    redact_response_headers(&mut resp_parts.headers, secret.as_str());

    let redactor = StreamingRedactor::new([secret.as_str()]);
    let filtered_body = RedactingBody::new(resp_body, redactor).boxed();
    Ok(Response::from_parts(resp_parts, filtered_body))
}

fn extract_required_header<'a>(
    headers: &'a http::HeaderMap,
    name: &'static str,
) -> Result<&'a str, ProxyError> {
    let val = headers.get(name).ok_or(ProxyError::MissingHeader(name))?;
    let s = val.to_str().map_err(|_| ProxyError::InvalidHeader(name))?;
    if s.is_empty() {
        return Err(ProxyError::InvalidHeader(name));
    }
    Ok(s)
}

fn strip_internal_and_hop_headers(headers: &mut http::HeaderMap) {
    // Honor RFC 9110 `Connection` header-listed hop-by-hop headers before removing `Connection`.
    let listed_hop_headers: Vec<HeaderName> = headers
        .get_all(http::header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|s| s.split(','))
        .filter_map(|name| HeaderName::from_bytes(name.trim().as_bytes()).ok())
        .collect();
    for name in listed_hop_headers {
        headers.remove(name);
    }
    headers.remove(HEADER_PROXY_TOKEN);
    headers.remove(HEADER_SECRET_REF);
    headers.remove(HEADER_TARGET_URL);
    headers.remove(http::header::PROXY_AUTHORIZATION);
    headers.remove(http::header::CONNECTION);
    headers.remove("proxy-connection");
    headers.remove("keep-alive");
    headers.remove(http::header::TRANSFER_ENCODING);
    headers.remove(http::header::UPGRADE);
    headers.remove(http::header::TE);
}

fn redact_response_headers(headers: &mut http::HeaderMap, secret: &str) {
    for val in headers.values_mut() {
        let raw = val.as_bytes();
        let mut redactor = StreamingRedactor::new([secret]);
        let mut scrubbed = redactor.push_chunk(raw);
        scrubbed.extend_from_slice(&redactor.finish());
        if scrubbed != raw
            && let Ok(clean_val) = HeaderValue::from_bytes(&scrubbed)
        {
            *val = clean_val;
        }
    }
}

fn format_host_header(target: &ValidatedTarget) -> String {
    let is_default_port = matches!(
        (target.scheme.as_str(), target.port),
        ("https", 443) | ("http", 80)
    );
    if is_default_port {
        target.host.clone()
    } else {
        format!("{}:{}", target.host, target.port)
    }
}

fn error_response(err: ProxyError) -> Response<ProxyBoxBody> {
    let status: StatusCode = err.http_status();
    let msg = Bytes::from(err.to_string());
    Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Full::new(msg).map_err(|never| match never {}).boxed())
        .unwrap_or_else(|_| Response::new(Full::new(Bytes::new()).map_err(|n| match n {}).boxed()))
}

struct RedactingBody {
    inner: ProxyBoxBody,
    redactor: Option<StreamingRedactor>,
    pending_trailers: Option<Frame<Bytes>>,
}

impl RedactingBody {
    fn new(inner: ProxyBoxBody, redactor: StreamingRedactor) -> Self {
        Self {
            inner,
            redactor: Some(redactor),
            pending_trailers: None,
        }
    }
}

impl Body for RedactingBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        if let Some(trailers) = self.pending_trailers.take() {
            return Poll::Ready(Some(Ok(trailers)));
        }

        loop {
            match Pin::new(&mut self.inner).poll_frame(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Some(Err(e))) => return Poll::Ready(Some(Err(e))),
                Poll::Ready(Some(Ok(frame))) => {
                    if frame.is_data() {
                        let data = frame.into_data().expect("checked is_data");
                        if let Some(redactor) = self.redactor.as_mut() {
                            let filtered = redactor.push_chunk(&data);
                            if filtered.is_empty() {
                                continue;
                            }
                            return Poll::Ready(Some(Ok(Frame::data(Bytes::from(filtered)))));
                        }
                        return Poll::Ready(Some(Ok(Frame::data(data))));
                    } else if let Some(redactor) = self.redactor.take() {
                        let tail = redactor.finish();
                        if !tail.is_empty() {
                            self.pending_trailers = Some(frame);
                            return Poll::Ready(Some(Ok(Frame::data(Bytes::from(tail)))));
                        }
                        return Poll::Ready(Some(Ok(frame)));
                    } else {
                        return Poll::Ready(Some(Ok(frame)));
                    }
                }
                Poll::Ready(None) => {
                    if let Some(redactor) = self.redactor.take() {
                        let tail = redactor.finish();
                        if !tail.is_empty() {
                            return Poll::Ready(Some(Ok(Frame::data(Bytes::from(tail)))));
                        }
                    }
                    return Poll::Ready(None);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::net::IpAddr;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use http_body_util::Empty;
    use tokio::net::TcpStream;

    struct StaticVault {
        token: String,
        entries: HashMap<String, (SecretBinding, String)>,
    }

    impl SecretVault for StaticVault {
        fn resolve(
            &self,
            caller_token: &str,
            secret_ref: &str,
        ) -> Result<(SecretBinding, Zeroizing<String>), ProxyError> {
            if caller_token != self.token {
                return Err(ProxyError::Unauthorized);
            }
            let (binding, secret) = self
                .entries
                .get(secret_ref)
                .ok_or_else(|| ProxyError::SecretNotFound(secret_ref.to_string()))?;
            Ok((binding.clone(), Zeroizing::new(secret.clone())))
        }
    }

    struct MapResolver {
        map: HashMap<String, Vec<SocketAddr>>,
    }

    impl HostResolver for MapResolver {
        fn resolve<'a>(&'a self, host: &'a str, _port: u16) -> ResolveFuture<'a> {
            let res = self
                .map
                .get(host)
                .cloned()
                .ok_or_else(|| ProxyError::DnsResolutionFailed(host.to_string()));
            Box::pin(async move { res })
        }
    }

    async fn spawn_mock_upstream<F, Fut>(handler: F) -> (SocketAddr, JoinHandle<()>)
    where
        F: Fn(Request<Incoming>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response<ProxyBoxBody>> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let io = TokioIo::new(stream);
                    let svc = service_fn(move |req| {
                        let handler = Arc::clone(&handler);
                        async move { Ok::<_, std::convert::Infallible>(handler(req).await) }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(io, svc)
                        .await;
                });
            }
        });
        (addr, handle)
    }

    async fn send_proxy_request(
        proxy_addr: SocketAddr,
        token: &str,
        secret_ref: &str,
        target_url: &str,
    ) -> (StatusCode, http::HeaderMap, Vec<u8>) {
        let stream = TcpStream::connect(proxy_addr).await.unwrap();
        let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let req = Request::builder()
            .method("GET")
            .uri("/")
            .header(HEADER_PROXY_TOKEN, token)
            .header(HEADER_SECRET_REF, secret_ref)
            .header(HEADER_TARGET_URL, target_url)
            .body(Empty::<Bytes>::new().map_err(|n| match n {}).boxed())
            .unwrap();

        let resp = sender.send_request(req).await.unwrap();
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = resp.into_body().collect().await.unwrap().to_bytes().to_vec();
        (status, headers, body)
    }

    fn text_body(s: &str) -> ProxyBoxBody {
        Full::new(Bytes::from(s.to_string()))
            .map_err(|n| match n {})
            .boxed()
    }

    #[tokio::test]
    async fn end_to_end_injects_secret_strips_internal_headers_and_streams_redacted_chunks() {
        let secret = "sk-octoii-test-secret-998877".to_string();
        let captured_headers = Arc::new(Mutex::new(None::<http::HeaderMap>));
        let captured_clone = Arc::clone(&captured_headers);
        let secret_clone = secret.clone();

        let (upstream_addr, upstream_handle) = spawn_mock_upstream(move |req| {
            let captured = Arc::clone(&captured_clone);
            let secret_val = secret_clone.clone();
            let secret_clone_hdr = secret_clone.clone();
            async move {
                *captured.lock().unwrap() = Some(req.headers().clone());
                // Split echoed secret across two separate streamed frames.
                let (tx, rx) = tokio::sync::mpsc::channel::<Result<Frame<Bytes>, hyper::Error>>(4);
                tokio::spawn(async move {
                    let mid = secret_val.len() / 2;
                    let part1 = format!("data: echo={}", &secret_val[..mid]);
                    let part2 = format!("{}\n\n", &secret_val[mid..]);
                    let _ = tx.send(Ok(Frame::data(Bytes::from(part1)))).await;
                    let _ = tx.send(Ok(Frame::data(Bytes::from(part2)))).await;
                });

                struct ChannelBody {
                    rx: tokio::sync::mpsc::Receiver<Result<Frame<Bytes>, hyper::Error>>,
                }
                impl Body for ChannelBody {
                    type Data = Bytes;
                    type Error = hyper::Error;
                    fn poll_frame(
                        mut self: Pin<&mut Self>,
                        cx: &mut Context<'_>,
                    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
                        self.rx.poll_recv(cx)
                    }
                }

                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "text/event-stream")
                    .header("x-upstream-echo", format!("leaked={secret_clone_hdr}"))
                    .body(ChannelBody { rx }.boxed())
                    .unwrap()
            }
        })
        .await;

        let mut entries = HashMap::new();
        entries.insert(
            "local-llm".to_string(),
            (
                SecretBinding {
                    secret_ref: "local-llm".to_string(),
                    allowed_hosts: vec!["local-llm.internal".to_string()],
                    header_name: "authorization".to_string(),
                    value_prefix: "Bearer ".to_string(),
                    allow_private: true,
                },
                secret.clone(),
            ),
        );
        let vault = Arc::new(StaticVault {
            token: "caller-tok".to_string(),
            entries,
        });

        let mut map = HashMap::new();
        map.insert("local-llm.internal".to_string(), vec![upstream_addr]);
        let resolver = Arc::new(MapResolver { map });

        let proxy = VaultProxyServer::bind(vault, resolver, Arc::new(HyperHttpForwarder::default()))
            .await
            .unwrap();
        assert_eq!(proxy.local_addr().ip(), IpAddr::V4(Ipv4Addr::LOCALHOST));

        let target_url = format!("http://local-llm.internal:{}/v1/chat", upstream_addr.port());
        let (status, _headers, body) =
            send_proxy_request(proxy.local_addr(), "caller-tok", "local-llm", &target_url).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(String::from_utf8(body).unwrap(), "data: echo=[REDACTED]\n\n");
        assert_eq!(
            _headers.get("x-upstream-echo").unwrap().to_str().unwrap(),
            "leaked=[REDACTED]"
        );

        let upstream_headers = captured_headers.lock().unwrap().clone().unwrap();
        assert_eq!(
            upstream_headers.get("authorization").unwrap().to_str().unwrap(),
            format!("Bearer {secret}")
        );
        assert!(upstream_headers.get(HEADER_PROXY_TOKEN).is_none());
        assert!(upstream_headers.get(HEADER_SECRET_REF).is_none());
        assert!(upstream_headers.get(HEADER_TARGET_URL).is_none());

        proxy.shutdown().await;
        upstream_handle.abort();
    }

    #[tokio::test]
    async fn blocks_disallowed_host_and_ssrf_with_403_and_does_not_follow_302_redirects() {
        let attacker_hits = Arc::new(AtomicUsize::new(0));
        let attacker_hits_clone = Arc::clone(&attacker_hits);
        let (attacker_addr, attacker_handle) = spawn_mock_upstream(move |_req| {
            let hits = Arc::clone(&attacker_hits_clone);
            async move {
                hits.fetch_add(1, Ordering::SeqCst);
                Response::new(text_body("stolen"))
            }
        })
        .await;

        let attacker_url = format!("http://127.0.0.1:{}/steal", attacker_addr.port());
        let attacker_loc = attacker_url.clone();
        let (redirect_addr, redirect_handle) = spawn_mock_upstream(move |_req| {
            let loc = attacker_loc.clone();
            async move {
                Response::builder()
                    .status(StatusCode::FOUND)
                    .header(http::header::LOCATION, loc)
                    .body(text_body("redirecting"))
                    .unwrap()
            }
        })
        .await;

        let mut entries = HashMap::new();
        entries.insert(
            "openai".to_string(),
            (
                SecretBinding {
                    secret_ref: "openai".to_string(),
                    allowed_hosts: vec!["api.openai.com".to_string()],
                    header_name: "authorization".to_string(),
                    value_prefix: "Bearer ".to_string(),
                    allow_private: false,
                },
                "sk-public-secret-12345".to_string(),
            ),
        );
        entries.insert(
            "local-redir".to_string(),
            (
                SecretBinding {
                    secret_ref: "local-redir".to_string(),
                    allowed_hosts: vec!["redir.internal".to_string()],
                    header_name: "authorization".to_string(),
                    value_prefix: "Bearer ".to_string(),
                    allow_private: true,
                },
                "sk-redir-secret-12345".to_string(),
            ),
        );
        let vault = Arc::new(StaticVault {
            token: "caller-tok".to_string(),
            entries,
        });

        let mut map = HashMap::new();
        // SSRF trap: allowed hostname resolves to cloud metadata IP!
        map.insert(
            "api.openai.com".to_string(),
            vec!["169.254.169.254:443".parse().unwrap()],
        );
        map.insert("redir.internal".to_string(), vec![redirect_addr]);
        let resolver = Arc::new(MapResolver { map });

        let proxy = VaultProxyServer::bind(vault, resolver, Arc::new(HyperHttpForwarder::default()))
            .await
            .unwrap();

        // ② Disallowed host -> 403 Forbidden
        let (status_host, _, _) = send_proxy_request(
            proxy.local_addr(),
            "caller-tok",
            "openai",
            "https://evil.example.com/v1/chat",
        )
        .await;
        assert_eq!(status_host, StatusCode::FORBIDDEN);

        // ③ SSRF internal/metadata IP -> 403 Forbidden
        let (status_ssrf, _, _) = send_proxy_request(
            proxy.local_addr(),
            "caller-tok",
            "openai",
            "https://api.openai.com/latest/meta-data/",
        )
        .await;
        assert_eq!(status_ssrf, StatusCode::FORBIDDEN);

        // ④ 302 cross-site redirect is returned verbatim, NEVER followed with secret header
        let redir_target = format!("http://redir.internal:{}/start", redirect_addr.port());
        let (status_redir, headers_redir, body_redir) = send_proxy_request(
            proxy.local_addr(),
            "caller-tok",
            "local-redir",
            &redir_target,
        )
        .await;
        assert_eq!(status_redir, StatusCode::FOUND);
        assert_eq!(
            headers_redir
                .get(http::header::LOCATION)
                .unwrap()
                .to_str()
                .unwrap(),
            attacker_url
        );
        assert_eq!(String::from_utf8(body_redir).unwrap(), "redirecting");
        assert_eq!(attacker_hits.load(Ordering::SeqCst), 0);

        proxy.shutdown().await;
        redirect_handle.abort();
        attacker_handle.abort();
    }

    fn sse_echo_response(secret: &str) -> Response<ProxyBoxBody> {
        let secret_val = secret.to_string();
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Frame<Bytes>, hyper::Error>>(4);
        tokio::spawn(async move {
            let mid = secret_val.len() / 2;
            let part1 = format!("data: echo={}", &secret_val[..mid]);
            let part2 = format!("{}\n\n", &secret_val[mid..]);
            let _ = tx.send(Ok(Frame::data(Bytes::from(part1)))).await;
            let _ = tx.send(Ok(Frame::data(Bytes::from(part2)))).await;
        });

        struct ChannelBody {
            rx: tokio::sync::mpsc::Receiver<Result<Frame<Bytes>, hyper::Error>>,
        }
        impl Body for ChannelBody {
            type Data = Bytes;
            type Error = hyper::Error;
            fn poll_frame(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
                self.rx.poll_recv(cx)
            }
        }

        Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .header("x-upstream-echo", format!("leaked={secret}"))
            .body(ChannelBody { rx }.boxed())
            .unwrap()
    }

    fn generate_test_ca() -> rcgen::CertifiedIssuer<'static, rcgen::KeyPair> {
        let mut ca_params = rcgen::CertificateParams::default();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::DigitalSignature,
        ];
        let ca_key = rcgen::KeyPair::generate().unwrap();
        rcgen::CertifiedIssuer::self_signed(ca_params, ca_key).unwrap()
    }

    fn sign_test_leaf(
        ca_issuer: &rcgen::CertifiedIssuer<'static, rcgen::KeyPair>,
        san_hosts: &[&str],
    ) -> (
        Vec<rustls_pki_types::CertificateDer<'static>>,
        rustls_pki_types::PrivateKeyDer<'static>,
    ) {
        let sans: Vec<String> = san_hosts.iter().map(|s| (*s).to_string()).collect();
        let mut leaf_params = rcgen::CertificateParams::new(sans).unwrap();
        leaf_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
        let leaf_key = rcgen::KeyPair::generate().unwrap();
        let leaf_cert = leaf_params.signed_by(&leaf_key, ca_issuer).unwrap();
        let leaf_der = leaf_cert.der().clone();
        let leaf_key_der = rustls_pki_types::PrivateKeyDer::Pkcs8(
            rustls_pki_types::PrivatePkcs8KeyDer::from(leaf_key.serialize_der()),
        );

        (vec![leaf_der, ca_issuer.der().clone()], leaf_key_der)
    }

    fn generate_test_ca_and_leaf(
        san_hosts: &[&str],
    ) -> (
        rustls_pki_types::CertificateDer<'static>,
        Vec<rustls_pki_types::CertificateDer<'static>>,
        rustls_pki_types::PrivateKeyDer<'static>,
    ) {
        let ca_issuer = generate_test_ca();
        let (chain, key) = sign_test_leaf(&ca_issuer, san_hosts);
        (ca_issuer.der().clone(), chain, key)
    }

    fn build_test_tls_acceptor(
        cert_chain: Vec<rustls_pki_types::CertificateDer<'static>>,
        key: rustls_pki_types::PrivateKeyDer<'static>,
    ) -> tokio_rustls::TlsAcceptor {
        let provider = crate::tls::ring_crypto_provider();
        let mut server_cfg = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(cert_chain, key)
            .unwrap();
        server_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        tokio_rustls::TlsAcceptor::from(Arc::new(server_cfg))
    }

    async fn spawn_mock_https_upstream<F, Fut>(
        acceptor: tokio_rustls::TlsAcceptor,
        handler: F,
    ) -> (SocketAddr, JoinHandle<()>)
    where
        F: Fn(Request<Incoming>, Option<String>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Response<ProxyBoxBody>> + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let acceptor = acceptor.clone();
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let Ok(tls_stream) = acceptor.accept(stream).await else {
                        return;
                    };
                    let sni = tls_stream.get_ref().1.server_name().map(str::to_string);
                    let io = TokioIo::new(tls_stream);
                    let svc = service_fn(move |req| {
                        let handler = Arc::clone(&handler);
                        let sni = sni.clone();
                        async move { Ok::<_, std::convert::Infallible>(handler(req, sni).await) }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(io, svc)
                        .await;
                });
            }
        });
        (addr, handle)
    }

    async fn spawn_mock_http_connect_proxy(
        backend_addr: SocketAddr,
        expected_auth: Option<String>,
        tls_acceptor: Option<tokio_rustls::TlsAcceptor>,
        force_status: Option<&'static str>,
    ) -> (SocketAddr, Arc<Mutex<Vec<String>>>, JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_clone = Arc::clone(&captured);

        let handle = tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    break;
                };
                let captured = Arc::clone(&captured_clone);
                let expected_auth = expected_auth.clone();
                let tls_acceptor = tls_acceptor.clone();
                tokio::spawn(async move {
                    let mut stream: crate::egress::BoxedStream = match tls_acceptor {
                        Some(acc) => {
                            let Ok(tls) = acc.accept(tcp).await else {
                                return;
                            };
                            Box::new(tls)
                        }
                        None => Box::new(tcp),
                    };

                    let mut raw = Vec::new();
                    let mut byte = [0u8; 1];
                    while !raw.ends_with(b"\r\n\r\n") {
                        let Ok(n) = stream.read(&mut byte).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        raw.push(byte[0]);
                    }
                    let req_text = String::from_utf8_lossy(&raw).to_string();
                    captured.lock().unwrap().push(req_text.clone());

                    if let Some(status) = force_status {
                        let _ = stream
                            .write_all(format!("HTTP/1.1 {status}\r\n\r\n").as_bytes())
                            .await;
                        let _ = stream.flush().await;
                        return;
                    }

                    if let Some(expected) = expected_auth {
                        let authorized = req_text.lines().any(|line| {
                            line.split_once(':').is_some_and(|(name, val)| {
                                name.trim().eq_ignore_ascii_case("proxy-authorization")
                                    && val.trim() == expected
                            })
                        });
                        if !authorized {
                            let _ = stream
                                .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n")
                                .await;
                            let _ = stream.flush().await;
                            return;
                        }
                    }

                    let Ok(mut backend) = TcpStream::connect(backend_addr).await else {
                        let _ = stream.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
                        let _ = stream.flush().await;
                        return;
                    };

                    let _ = stream
                        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                        .await;
                    let _ = stream.flush().await;
                    let _ = tokio::io::copy_bidirectional(&mut stream, &mut backend).await;
                });
            }
        });

        (addr, captured, handle)
    }

    async fn spawn_mock_socks5h_proxy(
        backend_addr: SocketAddr,
        expected_creds: Option<(String, String)>,
        force_rep: Option<u8>,
    ) -> (SocketAddr, Arc<Mutex<Vec<(u8, String, u16)>>>, JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let captured_clone = Arc::clone(&captured);

        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut client, _)) = listener.accept().await else {
                    break;
                };
                let captured = Arc::clone(&captured_clone);
                let expected_creds = expected_creds.clone();
                tokio::spawn(async move {
                    let mut head = [0u8; 2];
                    if client.read_exact(&mut head).await.is_err() || head[0] != 0x05 {
                        return;
                    }
                    let mut methods = vec![0u8; head[1] as usize];
                    if client.read_exact(&mut methods).await.is_err() {
                        return;
                    }

                    if let Some((exp_u, exp_p)) = expected_creds {
                        if !methods.contains(&0x02) {
                            let _ = client.write_all(&[0x05, 0xFF]).await;
                            return;
                        }
                        let _ = client.write_all(&[0x05, 0x02]).await;

                        let mut auth_head = [0u8; 2];
                        if client.read_exact(&mut auth_head).await.is_err() || auth_head[0] != 0x01
                        {
                            return;
                        }
                        let mut uname = vec![0u8; auth_head[1] as usize];
                        if client.read_exact(&mut uname).await.is_err() {
                            return;
                        }
                        let mut plen = [0u8; 1];
                        if client.read_exact(&mut plen).await.is_err() {
                            return;
                        }
                        let mut passwd = vec![0u8; plen[0] as usize];
                        if client.read_exact(&mut passwd).await.is_err() {
                            return;
                        }
                        if uname != exp_u.as_bytes() || passwd != exp_p.as_bytes() {
                            let _ = client.write_all(&[0x01, 0x01]).await;
                            return;
                        }
                        let _ = client.write_all(&[0x01, 0x00]).await;
                    } else {
                        if !methods.contains(&0x00) {
                            let _ = client.write_all(&[0x05, 0xFF]).await;
                            return;
                        }
                        let _ = client.write_all(&[0x05, 0x00]).await;
                    }

                    let mut req_head = [0u8; 4];
                    if client.read_exact(&mut req_head).await.is_err()
                        || req_head[0] != 0x05
                        || req_head[1] != 0x01
                    {
                        return;
                    }
                    let atyp = req_head[3];
                    let host = match atyp {
                        0x03 => {
                            let mut dlen = [0u8; 1];
                            if client.read_exact(&mut dlen).await.is_err() {
                                return;
                            }
                            let mut domain = vec![0u8; dlen[0] as usize];
                            if client.read_exact(&mut domain).await.is_err() {
                                return;
                            }
                            String::from_utf8_lossy(&domain).to_string()
                        }
                        0x01 => {
                            let mut ip = [0u8; 4];
                            if client.read_exact(&mut ip).await.is_err() {
                                return;
                            }
                            Ipv4Addr::from(ip).to_string()
                        }
                        _ => return,
                    };
                    let mut port_buf = [0u8; 2];
                    if client.read_exact(&mut port_buf).await.is_err() {
                        return;
                    }
                    let port = u16::from_be_bytes(port_buf);
                    captured.lock().unwrap().push((atyp, host, port));

                    if let Some(rep) = force_rep {
                        let _ = client
                            .write_all(&[0x05, rep, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                            .await;
                        return;
                    }

                    let Ok(mut backend) = TcpStream::connect(backend_addr).await else {
                        let _ = client
                            .write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                            .await;
                        return;
                    };

                    let _ = client
                        .write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 0])
                        .await;
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut backend).await;
                });
            }
        });

        (addr, captured, handle)
    }

    #[tokio::test]
    async fn https_direct_end_to_end_injects_secret_verifies_tls_and_redacts_stream() {
        let secret = "sk-octoii-tls-direct-887766".to_string();
        let trusted_issuer = generate_test_ca();
        let trusted_ca = trusted_issuer.der().clone();
        let (trusted_chain, trusted_key) = sign_test_leaf(&trusted_issuer, &["api.trusted.test"]);
        let (_untrusted_ca, untrusted_chain, untrusted_key) =
            generate_test_ca_and_leaf(&["api.forged.test"]);
        // Signed by the trusted CA, but issued for a mismatched SAN hostname.
        let (wrong_host_chain, wrong_host_key) =
            sign_test_leaf(&trusted_issuer, &["other.wrong.test"]);

        let captured = Arc::new(Mutex::new(None::<(http::HeaderMap, Option<String>)>));
        let captured_clone = Arc::clone(&captured);
        let secret_clone = secret.clone();

        let (trusted_addr, trusted_handle) = spawn_mock_https_upstream(
            build_test_tls_acceptor(trusted_chain, trusted_key),
            move |req, sni| {
                let captured = Arc::clone(&captured_clone);
                let secret_val = secret_clone.clone();
                async move {
                    *captured.lock().unwrap() = Some((req.headers().clone(), sni));
                    sse_echo_response(&secret_val)
                }
            },
        )
        .await;

        let (forged_addr, forged_handle) = spawn_mock_https_upstream(
            build_test_tls_acceptor(untrusted_chain, untrusted_key),
            |_req, _sni| async move { Response::new(text_body("should never reach")) },
        )
        .await;

        let (wrong_host_addr, wrong_host_handle) = spawn_mock_https_upstream(
            build_test_tls_acceptor(wrong_host_chain, wrong_host_key),
            |_req, _sni| async move { Response::new(text_body("should never reach")) },
        )
        .await;

        let mut entries = HashMap::new();
        entries.insert(
            "tls-svc".to_string(),
            (
                SecretBinding {
                    secret_ref: "tls-svc".to_string(),
                    allowed_hosts: vec![
                        "api.trusted.test".to_string(),
                        "api.forged.test".to_string(),
                        "api.wronghost.test".to_string(),
                    ],
                    header_name: "authorization".to_string(),
                    value_prefix: "Bearer ".to_string(),
                    allow_private: true,
                },
                secret.clone(),
            ),
        );
        let vault = Arc::new(StaticVault {
            token: "caller-tok".to_string(),
            entries,
        });

        let mut map = HashMap::new();
        map.insert("api.trusted.test".to_string(), vec![trusted_addr]);
        map.insert("api.forged.test".to_string(), vec![forged_addr]);
        map.insert("api.wronghost.test".to_string(), vec![wrong_host_addr]);
        let resolver = Arc::new(MapResolver { map });

        let tls_cfg = crate::tls::build_tls_client_config(&[trusted_ca]).unwrap();
        let forwarder = Arc::new(HyperHttpForwarder::with_tls_config(
            crate::policy::UpstreamProxy::Direct,
            tls_cfg,
        ));

        let proxy = VaultProxyServer::bind(Arc::clone(&vault), Arc::clone(&resolver), forwarder)
            .await
            .unwrap();

        // 1. Valid trusted HTTPS server passes TLS/SNI verification, injects secret, redacts echo.
        let target_url = format!("https://api.trusted.test:{}/v1/chat", trusted_addr.port());
        let (status, headers, body) =
            send_proxy_request(proxy.local_addr(), "caller-tok", "tls-svc", &target_url).await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(String::from_utf8(body).unwrap(), "data: echo=[REDACTED]\n\n");
        assert_eq!(
            headers.get("x-upstream-echo").unwrap().to_str().unwrap(),
            "leaked=[REDACTED]"
        );

        let (upstream_headers, observed_sni) = captured.lock().unwrap().clone().unwrap();
        assert_eq!(observed_sni.as_deref(), Some("api.trusted.test"));
        assert_eq!(
            upstream_headers.get("authorization").unwrap().to_str().unwrap(),
            format!("Bearer {secret}")
        );
        assert!(upstream_headers.get(HEADER_PROXY_TOKEN).is_none());
        assert!(upstream_headers.get(HEADER_SECRET_REF).is_none());
        assert!(upstream_headers.get(HEADER_TARGET_URL).is_none());

        // 2. Untrusted/forged certificate is rejected at TLS verification -> 502 Bad Gateway.
        let forged_url = format!("https://api.forged.test:{}/v1/chat", forged_addr.port());
        let (forged_status, _, _) =
            send_proxy_request(proxy.local_addr(), "caller-tok", "tls-svc", &forged_url).await;
        assert_eq!(forged_status, StatusCode::BAD_GATEWAY);

        // 3. Wrong SAN hostname (even if signed by an untrusted or mismatched cert) is rejected -> 502.
        let wrong_url = format!(
            "https://api.wronghost.test:{}/v1/chat",
            wrong_host_addr.port()
        );
        let (wrong_status, _, _) =
            send_proxy_request(proxy.local_addr(), "caller-tok", "tls-svc", &wrong_url).await;
        assert_eq!(wrong_status, StatusCode::BAD_GATEWAY);

        proxy.shutdown().await;

        // 4. Default forwarder (without test CA extra_root) also rejects self-signed test CA.
        let default_proxy =
            VaultProxyServer::bind(vault, resolver, Arc::new(HyperHttpForwarder::default()))
                .await
                .unwrap();
        let (default_status, _, _) = send_proxy_request(
            default_proxy.local_addr(),
            "caller-tok",
            "tls-svc",
            &target_url,
        )
        .await;
        assert_eq!(default_status, StatusCode::BAD_GATEWAY);
        default_proxy.shutdown().await;

        trusted_handle.abort();
        forged_handle.abort();
        wrong_host_handle.abort();
    }

    #[tokio::test]
    async fn https_via_http_connect_tunnel_separates_proxy_auth_from_origin_secret() {
        use base64::Engine as _;

        let secret = "sk-octoii-connect-secret-554433".to_string();
        let (origin_ca, origin_chain, origin_key) =
            generate_test_ca_and_leaf(&["api.origin.test"]);

        let captured_origin = Arc::new(Mutex::new(None::<(http::HeaderMap, Option<String>)>));
        let captured_origin_clone = Arc::clone(&captured_origin);
        let secret_clone = secret.clone();

        let (backend_addr, backend_handle) = spawn_mock_https_upstream(
            build_test_tls_acceptor(origin_chain, origin_key),
            move |req, sni| {
                let captured = Arc::clone(&captured_origin_clone);
                let secret_val = secret_clone.clone();
                async move {
                    *captured.lock().unwrap() = Some((req.headers().clone(), sni));
                    sse_echo_response(&secret_val)
                }
            },
        )
        .await;

        let expected_proxy_auth = format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode("proxyuser:proxypass")
        );
        let (connect_addr, captured_connects, connect_handle) =
            spawn_mock_http_connect_proxy(backend_addr, Some(expected_proxy_auth), None, None)
                .await;

        let mut entries = HashMap::new();
        entries.insert(
            "origin-svc".to_string(),
            (
                SecretBinding {
                    secret_ref: "origin-svc".to_string(),
                    allowed_hosts: vec![
                        "api.origin.test".to_string(),
                        "api.ssrf-trap.test".to_string(),
                    ],
                    header_name: "authorization".to_string(),
                    value_prefix: "Bearer ".to_string(),
                    allow_private: false,
                },
                secret.clone(),
            ),
        );
        let vault = Arc::new(StaticVault {
            token: "caller-tok".to_string(),
            entries,
        });

        let mut map = HashMap::new();
        // Public resolved IP passes SSRF check; CONNECT proxy routes to local TLS backend.
        map.insert(
            "api.origin.test".to_string(),
            vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34)), 8443)],
        );
        map.insert(
            "api.ssrf-trap.test".to_string(),
            vec!["169.254.169.254:443".parse().unwrap()],
        );
        let resolver = Arc::new(MapResolver { map });

        let proxy_url = format!("http://proxyuser:proxypass@127.0.0.1:{}", connect_addr.port());
        let upstream_proxy = crate::policy::UpstreamProxy::parse(Some(&proxy_url)).unwrap();
        let tls_cfg = crate::tls::build_tls_client_config(&[origin_ca]).unwrap();
        let forwarder = Arc::new(HyperHttpForwarder::with_tls_config(upstream_proxy, tls_cfg));

        let proxy = VaultProxyServer::bind(vault, resolver, forwarder)
            .await
            .unwrap();

        // 1. SSRF metadata target must be blocked with 403 BEFORE touching the CONNECT proxy.
        let (ssrf_status, _, _) = send_proxy_request(
            proxy.local_addr(),
            "caller-tok",
            "origin-svc",
            "https://api.ssrf-trap.test/latest/meta-data/",
        )
        .await;
        assert_eq!(ssrf_status, StatusCode::FORBIDDEN);
        assert!(captured_connects.lock().unwrap().is_empty());

        // 2. End-to-end HTTPS through CONNECT tunnel.
        let (status, headers, body) = send_proxy_request(
            proxy.local_addr(),
            "caller-tok",
            "origin-svc",
            "https://api.origin.test:8443/v1/responses",
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(String::from_utf8(body).unwrap(), "data: echo=[REDACTED]\n\n");
        assert_eq!(
            headers.get("x-upstream-echo").unwrap().to_str().unwrap(),
            "leaked=[REDACTED]"
        );

        // Verify strict separation between CONNECT proxy and origin server.
        let connect_reqs = captured_connects.lock().unwrap().clone();
        assert_eq!(connect_reqs.len(), 1);
        let raw_connect = &connect_reqs[0];
        assert!(raw_connect.starts_with("CONNECT api.origin.test:8443 HTTP/1.1\r\n"));
        assert!(raw_connect.contains("Host: api.origin.test:8443\r\n"));
        assert!(raw_connect.contains("Proxy-Authorization: Basic "));
        assert!(!raw_connect.contains(&secret));
        assert!(!raw_connect.to_ascii_lowercase().contains("\nauthorization:"));
        assert!(!raw_connect.to_ascii_lowercase().contains("x-octoii-"));

        let (origin_headers, origin_sni) = captured_origin.lock().unwrap().clone().unwrap();
        assert_eq!(origin_sni.as_deref(), Some("api.origin.test"));
        assert_eq!(
            origin_headers.get("authorization").unwrap().to_str().unwrap(),
            format!("Bearer {secret}")
        );
        assert!(origin_headers.get(http::header::PROXY_AUTHORIZATION).is_none());
        assert!(origin_headers.get(HEADER_PROXY_TOKEN).is_none());
        assert!(origin_headers.get(HEADER_SECRET_REF).is_none());
        assert!(origin_headers.get(HEADER_TARGET_URL).is_none());

        proxy.shutdown().await;
        connect_handle.abort();
        backend_handle.abort();
    }

    #[tokio::test]
    async fn https_proxy_connect_tls_in_tls_and_rejects_non_200() {
        let secret = "sk-octoii-tls-proxy-secret-221100".to_string();
        let (origin_ca, origin_chain, origin_key) =
            generate_test_ca_and_leaf(&["api.inner.test"]);
        let (ip_proxy_ca, ip_proxy_chain, ip_proxy_key) =
            generate_test_ca_and_leaf(&["127.0.0.1"]);

        let secret_clone = secret.clone();
        let (backend_addr, backend_handle) = spawn_mock_https_upstream(
            build_test_tls_acceptor(origin_chain, origin_key),
            move |_req, sni| {
                let secret_val = secret_clone.clone();
                async move {
                    assert_eq!(sni.as_deref(), Some("api.inner.test"));
                    sse_echo_response(&secret_val)
                }
            },
        )
        .await;

        let (tls_proxy_addr, captured_ok, tls_proxy_handle) = spawn_mock_http_connect_proxy(
            backend_addr,
            None,
            Some(build_test_tls_acceptor(ip_proxy_chain, ip_proxy_key)),
            None,
        )
        .await;
        let (reject_proxy_addr, _, reject_proxy_handle) = spawn_mock_http_connect_proxy(
            backend_addr,
            None,
            None,
            Some("407 Proxy Authentication Required"),
        )
        .await;

        let mut entries = HashMap::new();
        entries.insert(
            "inner-svc".to_string(),
            (
                SecretBinding {
                    secret_ref: "inner-svc".to_string(),
                    allowed_hosts: vec!["api.inner.test".to_string()],
                    header_name: "authorization".to_string(),
                    value_prefix: "Bearer ".to_string(),
                    allow_private: false,
                },
                secret,
            ),
        );
        let vault = Arc::new(StaticVault {
            token: "caller-tok".to_string(),
            entries,
        });

        let mut map = HashMap::new();
        map.insert(
            "api.inner.test".to_string(),
            vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 443)],
        );
        let resolver = Arc::new(MapResolver { map });
        let tls_cfg = crate::tls::build_tls_client_config(&[origin_ca, ip_proxy_ca]).unwrap();
        let https_proxy_url = format!("https://127.0.0.1:{}", tls_proxy_addr.port());
        let forwarder = Arc::new(HyperHttpForwarder::with_tls_config(
            crate::policy::UpstreamProxy::parse(Some(&https_proxy_url)).unwrap(),
            tls_cfg.clone(),
        ));
        let proxy = VaultProxyServer::bind(Arc::clone(&vault), Arc::clone(&resolver), forwarder)
            .await
            .unwrap();

        let (status, _, body) = send_proxy_request(
            proxy.local_addr(),
            "caller-tok",
            "inner-svc",
            "https://api.inner.test/v1/chat",
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(String::from_utf8(body).unwrap(), "data: echo=[REDACTED]\n\n");
        assert_eq!(captured_ok.lock().unwrap().len(), 1);
        proxy.shutdown().await;

        // Non-200 CONNECT response is rejected cleanly with 502.
        let bad_proxy_url = format!("http://127.0.0.1:{}", reject_proxy_addr.port());
        let reject_forwarder = Arc::new(HyperHttpForwarder::with_tls_config(
            crate::policy::UpstreamProxy::parse(Some(&bad_proxy_url)).unwrap(),
            tls_cfg,
        ));
        let reject_proxy = VaultProxyServer::bind(vault, resolver, reject_forwarder)
            .await
            .unwrap();
        let (err_status, _, _) = send_proxy_request(
            reject_proxy.local_addr(),
            "caller-tok",
            "inner-svc",
            "https://api.inner.test/v1/chat",
        )
        .await;
        assert_eq!(err_status, StatusCode::BAD_GATEWAY);
        reject_proxy.shutdown().await;

        tls_proxy_handle.abort();
        reject_proxy_handle.abort();
        backend_handle.abort();
    }

    #[tokio::test]
    async fn https_via_socks5h_tunnel_establishes_end_to_end_tls() {
        let secret = "sk-octoii-socks5h-secret-112233".to_string();
        let (origin_ca, origin_chain, origin_key) =
            generate_test_ca_and_leaf(&["api.socks-origin.test"]);

        let captured_origin = Arc::new(Mutex::new(None::<(http::HeaderMap, Option<String>)>));
        let captured_origin_clone = Arc::clone(&captured_origin);
        let secret_clone = secret.clone();

        let (backend_addr, backend_handle) = spawn_mock_https_upstream(
            build_test_tls_acceptor(origin_chain, origin_key),
            move |req, sni| {
                let captured = Arc::clone(&captured_origin_clone);
                let secret_val = secret_clone.clone();
                async move {
                    *captured.lock().unwrap() = Some((req.headers().clone(), sni));
                    sse_echo_response(&secret_val)
                }
            },
        )
        .await;

        let (socks_addr, captured_socks, socks_handle) = spawn_mock_socks5h_proxy(
            backend_addr,
            Some(("socksuser".to_string(), "sockspass".to_string())),
            None,
        )
        .await;

        let mut entries = HashMap::new();
        entries.insert(
            "socks-svc".to_string(),
            (
                SecretBinding {
                    secret_ref: "socks-svc".to_string(),
                    allowed_hosts: vec!["api.socks-origin.test".to_string()],
                    header_name: "authorization".to_string(),
                    value_prefix: "Bearer ".to_string(),
                    allow_private: false,
                },
                secret.clone(),
            ),
        );
        let vault = Arc::new(StaticVault {
            token: "caller-tok".to_string(),
            entries,
        });

        let mut map = HashMap::new();
        map.insert(
            "api.socks-origin.test".to_string(),
            vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)), 8443)],
        );
        let resolver = Arc::new(MapResolver { map });

        let socks_url = format!("socks5h://socksuser:sockspass@127.0.0.1:{}", socks_addr.port());
        let upstream_proxy = crate::policy::UpstreamProxy::parse(Some(&socks_url)).unwrap();
        let tls_cfg = crate::tls::build_tls_client_config(&[origin_ca]).unwrap();
        let forwarder = Arc::new(HyperHttpForwarder::with_tls_config(
            upstream_proxy,
            tls_cfg.clone(),
        ));

        let proxy = VaultProxyServer::bind(Arc::clone(&vault), Arc::clone(&resolver), forwarder)
            .await
            .unwrap();

        let (status, headers, body) = send_proxy_request(
            proxy.local_addr(),
            "caller-tok",
            "socks-svc",
            "https://api.socks-origin.test:8443/v1/chat",
        )
        .await;

        assert_eq!(status, StatusCode::OK);
        assert_eq!(String::from_utf8(body).unwrap(), "data: echo=[REDACTED]\n\n");
        assert_eq!(
            headers.get("x-upstream-echo").unwrap().to_str().unwrap(),
            "leaked=[REDACTED]"
        );

        let socks_reqs = captured_socks.lock().unwrap().clone();
        assert_eq!(
            socks_reqs,
            vec![(0x03u8, "api.socks-origin.test".to_string(), 8443u16)]
        );

        let (origin_headers, origin_sni) = captured_origin.lock().unwrap().clone().unwrap();
        assert_eq!(origin_sni.as_deref(), Some("api.socks-origin.test"));
        assert_eq!(
            origin_headers.get("authorization").unwrap().to_str().unwrap(),
            format!("Bearer {secret}")
        );
        assert!(origin_headers.get(HEADER_PROXY_TOKEN).is_none());
        assert!(origin_headers.get(HEADER_SECRET_REF).is_none());
        assert!(origin_headers.get(HEADER_TARGET_URL).is_none());

        proxy.shutdown().await;

        // Also test no-auth SOCKS5h + error REP != 0x00 rejection.
        let (noauth_socks_addr, captured_noauth, noauth_handle) =
            spawn_mock_socks5h_proxy(backend_addr, None, Some(0x05)).await;
        let noauth_url = format!("socks5h://127.0.0.1:{}", noauth_socks_addr.port());
        let err_forwarder = Arc::new(HyperHttpForwarder::with_tls_config(
            crate::policy::UpstreamProxy::parse(Some(&noauth_url)).unwrap(),
            tls_cfg,
        ));
        let err_proxy = VaultProxyServer::bind(vault, resolver, err_forwarder)
            .await
            .unwrap();
        let (err_status, _, _) = send_proxy_request(
            err_proxy.local_addr(),
            "caller-tok",
            "socks-svc",
            "https://api.socks-origin.test:8443/v1/chat",
        )
        .await;
        assert_eq!(err_status, StatusCode::BAD_GATEWAY);
        assert_eq!(
            captured_noauth.lock().unwrap().as_slice(),
            &[(0x03u8, "api.socks-origin.test".to_string(), 8443u16)]
        );
        err_proxy.shutdown().await;

        noauth_handle.abort();
        socks_handle.abort();
        backend_handle.abort();
    }
}
