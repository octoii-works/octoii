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
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use zeroize::Zeroizing;

use crate::policy::{validate_target_url, SecretBinding, ValidatedTarget};
use crate::redact::StreamingRedactor;
use crate::ssrf::validate_resolved_addrs;
use crate::ProxyError;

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

/// Direct `hyper` HTTP/1 forwarder that connects to the already-validated `SocketAddr`
/// and never follows `3xx` redirects.
#[derive(Debug, Default, Clone, Copy)]
pub struct HyperHttpForwarder;

impl UpstreamForwarder for HyperHttpForwarder {
    fn forward<'a>(
        &'a self,
        _target: &'a ValidatedTarget,
        resolved_addr: SocketAddr,
        req: Request<ProxyBoxBody>,
    ) -> ForwardFuture<'a> {
        Box::pin(async move {
            let stream = TcpStream::connect(resolved_addr)
                .await
                .map_err(|e| ProxyError::UpstreamFailed(e.to_string()))?;
            let io = TokioIo::new(stream);
            let (mut sender, conn) = hyper::client::conn::http1::handshake(io)
                .await
                .map_err(|e| ProxyError::UpstreamFailed(e.to_string()))?;

            tokio::spawn(async move {
                let _ = conn.await;
            });

            let resp = sender
                .send_request(req)
                .await
                .map_err(|e| ProxyError::UpstreamFailed(e.to_string()))?;
            let (parts, body) = resp.into_parts();
            Ok(Response::from_parts(parts, body.boxed()))
        })
    }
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

        let proxy = VaultProxyServer::bind(vault, resolver, Arc::new(HyperHttpForwarder))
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

        let proxy = VaultProxyServer::bind(vault, resolver, Arc::new(HyperHttpForwarder))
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
}
