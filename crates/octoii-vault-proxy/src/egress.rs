//! Egress transport and HTTP/1 upstream forwarder supporting direct TLS,
//! HTTP `CONNECT` tunneling (plain or TLS proxy), and RFC 1928/1929 `SOCKS5h`.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use http::{Request, Response};
use http_body_util::BodyExt;
use hyper_util::rt::TokioIo;
use rustls::ClientConfig;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use url::Url;
use zeroize::Zeroizing;

use crate::policy::{UpstreamProxy, ValidatedTarget};
use crate::server::{ForwardFuture, ProxyBoxBody, UpstreamForwarder};
use crate::tls::{default_tls_client_config, parse_server_name, strip_ipv6_brackets};
use crate::ProxyError;

const EGRESS_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_CONNECT_RESPONSE_BYTES: usize = 16 * 1024;
const SOCKS5_DEFAULT_PORT: u16 = 1080;

pub(crate) trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncStream for T {}
pub(crate) type BoxedStream = Box<dyn AsyncStream>;

/// Upstream HTTP/1 forwarder supporting direct connections (plain HTTP when `allow_private`,
/// or verified TLS for HTTPS) and outbound `HTTP CONNECT` / `SOCKS5h` egress proxies.
///
/// Underlying `hyper::client::conn::http1` never follows `3xx` redirects.
#[derive(Debug, Clone)]
pub struct HyperHttpForwarder {
    upstream_proxy: UpstreamProxy,
    tls_config: Option<Arc<ClientConfig>>,
}

impl Default for HyperHttpForwarder {
    fn default() -> Self {
        Self::new(UpstreamProxy::Direct)
    }
}

impl HyperHttpForwarder {
    /// Creates a forwarder using `upstream_proxy` and the cached OS + WebPKI TLS root configuration.
    pub fn new(upstream_proxy: UpstreamProxy) -> Self {
        Self {
            upstream_proxy,
            tls_config: default_tls_client_config().ok(),
        }
    }

    /// Creates a forwarder with explicit `upstream_proxy` and custom `rustls::ClientConfig`.
    pub fn with_tls_config(upstream_proxy: UpstreamProxy, tls: Arc<ClientConfig>) -> Self {
        Self {
            upstream_proxy,
            tls_config: Some(tls),
        }
    }

    /// Creates a forwarder reading `HTTPS_PROXY` / `ALL_PROXY` (falling back to `Direct`).
    pub fn from_env() -> Result<Self, ProxyError> {
        Self::from_env_lookup(|name| std::env::var(name).ok())
    }

    pub(crate) fn from_env_lookup<F>(mut lookup: F) -> Result<Self, ProxyError>
    where
        F: FnMut(&str) -> Option<String>,
    {
        let raw = ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
            .into_iter()
            .find_map(|key| lookup(key).filter(|val| !val.trim().is_empty()));
        let proxy = UpstreamProxy::parse(raw.as_deref())?;
        Ok(Self::new(proxy))
    }

    pub fn upstream_proxy(&self) -> &UpstreamProxy {
        &self.upstream_proxy
    }

    fn resolve_tls_config(&self) -> Result<Arc<ClientConfig>, ProxyError> {
        match &self.tls_config {
            Some(cfg) => Ok(Arc::clone(cfg)),
            None => default_tls_client_config(),
        }
    }

    async fn connect_target(
        &self,
        target: &ValidatedTarget,
        resolved_addr: SocketAddr,
    ) -> Result<BoxedStream, ProxyError> {
        tokio::time::timeout(EGRESS_CONNECT_TIMEOUT, async {
            let tunnel = match &self.upstream_proxy {
                UpstreamProxy::Direct => {
                    let tcp = TcpStream::connect(resolved_addr)
                        .await
                        .map_err(|e| ProxyError::UpstreamFailed(e.to_string()))?;
                    Box::new(tcp) as BoxedStream
                }
                UpstreamProxy::HttpConnect(proxy_url) => {
                    self.connect_via_http_connect(proxy_url, target).await?
                }
                UpstreamProxy::Socks5h(proxy_url) => {
                    self.connect_via_socks5h(proxy_url, target).await?
                }
            };

            if target.scheme == "https" {
                let tls_cfg = self.resolve_tls_config()?;
                let server_name = parse_server_name(&target.host).ok_or_else(|| {
                    ProxyError::InvalidTargetUrl(format!("invalid TLS server name `{}`", target.host))
                })?;
                let tls = TlsConnector::from(tls_cfg)
                    .connect(server_name, tunnel)
                    .await
                    .map_err(|e| ProxyError::UpstreamFailed(format!("TLS handshake failed: {e}")))?;
                Ok(Box::new(tls) as BoxedStream)
            } else {
                Ok(tunnel)
            }
        })
        .await
        .map_err(|_| ProxyError::UpstreamFailed("upstream connection timed out".to_string()))?
    }

    async fn connect_via_http_connect(
        &self,
        proxy_url: &Url,
        target: &ValidatedTarget,
    ) -> Result<BoxedStream, ProxyError> {
        let scheme = proxy_url.scheme().to_ascii_lowercase();
        if !matches!(scheme.as_str(), "http" | "https") {
            return Err(ProxyError::InvalidUpstreamProxy(format!(
                "unsupported HTTP CONNECT proxy scheme `{scheme}`"
            )));
        }
        let proxy_host = extract_proxy_host(proxy_url)?;
        let proxy_port = proxy_url.port_or_known_default().ok_or_else(|| {
            ProxyError::InvalidUpstreamProxy("missing HTTP CONNECT proxy port".to_string())
        })?;

        let tcp = TcpStream::connect((strip_ipv6_brackets(proxy_host), proxy_port))
            .await
            .map_err(|e| ProxyError::UpstreamFailed(format!("proxy TCP connect failed: {e}")))?;

        let mut stream: BoxedStream = if scheme == "https" {
            let tls_cfg = self.resolve_tls_config()?;
            let server_name = parse_server_name(proxy_host).ok_or_else(|| {
                ProxyError::InvalidUpstreamProxy(format!(
                    "invalid TLS server name for proxy `{proxy_host}`"
                ))
            })?;
            let tls = TlsConnector::from(tls_cfg)
                .connect(server_name, tcp)
                .await
                .map_err(|e| ProxyError::UpstreamFailed(format!("proxy TLS handshake failed: {e}")))?;
            Box::new(tls)
        } else {
            Box::new(tcp)
        };

        perform_http_connect(&mut stream, proxy_url, &target.host, target.port).await?;
        Ok(stream)
    }

    async fn connect_via_socks5h(
        &self,
        proxy_url: &Url,
        target: &ValidatedTarget,
    ) -> Result<BoxedStream, ProxyError> {
        let scheme = proxy_url.scheme().to_ascii_lowercase();
        if scheme != "socks5h" {
            return Err(ProxyError::InvalidUpstreamProxy(format!(
                "unsupported SOCKS5 proxy scheme `{scheme}`"
            )));
        }
        let proxy_host = extract_proxy_host(proxy_url)?;
        let proxy_port = proxy_url.port().unwrap_or(SOCKS5_DEFAULT_PORT);

        let tcp = TcpStream::connect((strip_ipv6_brackets(proxy_host), proxy_port))
            .await
            .map_err(|e| ProxyError::UpstreamFailed(format!("SOCKS5 proxy TCP connect failed: {e}")))?;
        let mut stream: BoxedStream = Box::new(tcp);

        perform_socks5h_connect(&mut stream, proxy_url, &target.host, target.port).await?;
        Ok(stream)
    }
}

impl UpstreamForwarder for HyperHttpForwarder {
    fn forward<'a>(
        &'a self,
        target: &'a ValidatedTarget,
        resolved_addr: SocketAddr,
        req: Request<ProxyBoxBody>,
    ) -> ForwardFuture<'a> {
        Box::pin(async move {
            let stream = self.connect_target(target, resolved_addr).await?;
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

fn extract_proxy_host(proxy_url: &Url) -> Result<&str, ProxyError> {
    proxy_url
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| ProxyError::InvalidUpstreamProxy("missing proxy host".to_string()))
}

fn validate_tunnel_host(host: &str) -> Result<(), ProxyError> {
    if host.is_empty() || host.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(ProxyError::InvalidTargetUrl(
            "invalid target host for egress tunnel".to_string(),
        ));
    }
    Ok(())
}

fn format_authority(host: &str, port: u16) -> String {
    let bare = strip_ipv6_brackets(host);
    if bare.contains(':') {
        format!("[{bare}]:{port}")
    } else {
        format!("{bare}:{port}")
    }
}

async fn perform_http_connect(
    stream: &mut BoxedStream,
    proxy_url: &Url,
    target_host: &str,
    target_port: u16,
) -> Result<(), ProxyError> {
    validate_tunnel_host(target_host)?;
    let authority = format_authority(target_host, target_port);

    let mut req_buf = Zeroizing::new(Vec::with_capacity(128));
    req_buf.extend_from_slice(
        format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n").as_bytes(),
    );
    if let Some(auth_value) = basic_proxy_auth_value(proxy_url) {
        req_buf.extend_from_slice(b"Proxy-Authorization: ");
        req_buf.extend_from_slice(auth_value.as_bytes());
        req_buf.extend_from_slice(b"\r\n");
    }
    req_buf.extend_from_slice(b"\r\n");

    stream
        .write_all(&req_buf)
        .await
        .map_err(|e| ProxyError::UpstreamFailed(format!("failed writing CONNECT request: {e}")))?;
    stream
        .flush()
        .await
        .map_err(|e| ProxyError::UpstreamFailed(format!("failed flushing CONNECT request: {e}")))?;

    // Read 1 byte at a time until `\r\n\r\n` so no post-handshake TLS bytes are ever over-read.
    let mut header_buf = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    loop {
        let n = stream.read(&mut byte).await.map_err(|e| {
            ProxyError::UpstreamFailed(format!("failed reading CONNECT response: {e}"))
        })?;
        if n == 0 {
            return Err(ProxyError::UpstreamFailed(
                "HTTP CONNECT proxy closed connection before headers completed".to_string(),
            ));
        }
        header_buf.push(byte[0]);
        if header_buf.ends_with(b"\r\n\r\n") {
            break;
        }
        if header_buf.len() >= MAX_CONNECT_RESPONSE_BYTES {
            return Err(ProxyError::UpstreamFailed(
                "HTTP CONNECT proxy response headers exceeded limit".to_string(),
            ));
        }
    }

    let header_str = std::str::from_utf8(&header_buf).map_err(|_| {
        ProxyError::UpstreamFailed("HTTP CONNECT proxy returned non-UTF-8 headers".to_string())
    })?;
    let status_line = header_str.split("\r\n").next().unwrap_or("");
    let rest = status_line
        .strip_prefix("HTTP/1.1 ")
        .or_else(|| status_line.strip_prefix("HTTP/1.0 "))
        .ok_or_else(|| {
            ProxyError::UpstreamFailed(format!(
                "invalid HTTP CONNECT response status line `{status_line}`"
            ))
        })?;
    let status_code = rest.split_ascii_whitespace().next().unwrap_or("");
    if status_code != "200" {
        return Err(ProxyError::UpstreamFailed(format!(
            "HTTP CONNECT proxy rejected tunnel with `{status_line}`"
        )));
    }

    Ok(())
}

async fn perform_socks5h_connect(
    stream: &mut BoxedStream,
    proxy_url: &Url,
    target_host: &str,
    target_port: u16,
) -> Result<(), ProxyError> {
    validate_tunnel_host(target_host)?;
    let domain_str = strip_ipv6_brackets(target_host);
    let domain_bytes = domain_str.as_bytes();
    if domain_bytes.len() > u8::MAX as usize {
        return Err(ProxyError::InvalidTargetUrl(
            "target host exceeds SOCKS5 255-byte domain name limit".to_string(),
        ));
    }

    let has_auth = !proxy_url.username().is_empty() || proxy_url.password().is_some();
    if has_auth {
        stream.write_all(&[0x05, 0x02, 0x00, 0x02]).await
    } else {
        stream.write_all(&[0x05, 0x01, 0x00]).await
    }
    .map_err(|e| ProxyError::UpstreamFailed(format!("SOCKS5 greeting write failed: {e}")))?;
    stream
        .flush()
        .await
        .map_err(|e| ProxyError::UpstreamFailed(format!("SOCKS5 greeting flush failed: {e}")))?;

    let mut method_reply = [0u8; 2];
    stream
        .read_exact(&mut method_reply)
        .await
        .map_err(|e| ProxyError::UpstreamFailed(format!("SOCKS5 method reply failed: {e}")))?;
    if method_reply[0] != 0x05 {
        return Err(ProxyError::UpstreamFailed(format!(
            "invalid SOCKS5 greeting version {:#04x}",
            method_reply[0]
        )));
    }

    match method_reply[1] {
        0x00 => {}
        0x02 if has_auth => {
            let user = Zeroizing::new(percent_decode(proxy_url.username()));
            let pass = Zeroizing::new(percent_decode(proxy_url.password().unwrap_or("")));
            if user.len() > u8::MAX as usize || pass.len() > u8::MAX as usize {
                return Err(ProxyError::InvalidUpstreamProxy(
                    "SOCKS5 username or password exceeds 255 bytes".to_string(),
                ));
            }
            let mut auth_req = Zeroizing::new(Vec::with_capacity(3 + user.len() + pass.len()));
            auth_req.push(0x01);
            auth_req.push(user.len() as u8);
            auth_req.extend_from_slice(&user);
            auth_req.push(pass.len() as u8);
            auth_req.extend_from_slice(&pass);

            stream.write_all(&auth_req).await.map_err(|e| {
                ProxyError::UpstreamFailed(format!("SOCKS5 auth write failed: {e}"))
            })?;
            stream.flush().await.map_err(|e| {
                ProxyError::UpstreamFailed(format!("SOCKS5 auth flush failed: {e}"))
            })?;

            let mut auth_reply = [0u8; 2];
            stream.read_exact(&mut auth_reply).await.map_err(|e| {
                ProxyError::UpstreamFailed(format!("SOCKS5 auth reply failed: {e}"))
            })?;
            if auth_reply[0] != 0x01 || auth_reply[1] != 0x00 {
                return Err(ProxyError::UpstreamFailed(
                    "SOCKS5 username/password authentication rejected".to_string(),
                ));
            }
        }
        0xFF => {
            return Err(ProxyError::UpstreamFailed(
                "SOCKS5 proxy rejected all offered authentication methods".to_string(),
            ));
        }
        other => {
            return Err(ProxyError::UpstreamFailed(format!(
                "SOCKS5 proxy selected unsupported auth method {other:#04x}"
            )));
        }
    }

    let mut connect_req = Vec::with_capacity(4 + 1 + domain_bytes.len() + 2);
    connect_req.push(0x05); // VER = 5
    connect_req.push(0x01); // CMD = CONNECT
    connect_req.push(0x00); // RSV = 0
    connect_req.push(0x03); // ATYP = DOMAINNAME (remote DNS resolution)
    connect_req.push(domain_bytes.len() as u8);
    connect_req.extend_from_slice(domain_bytes);
    connect_req.extend_from_slice(&target_port.to_be_bytes());

    stream
        .write_all(&connect_req)
        .await
        .map_err(|e| ProxyError::UpstreamFailed(format!("SOCKS5 CONNECT write failed: {e}")))?;
    stream
        .flush()
        .await
        .map_err(|e| ProxyError::UpstreamFailed(format!("SOCKS5 CONNECT flush failed: {e}")))?;

    let mut reply_head = [0u8; 4];
    stream
        .read_exact(&mut reply_head)
        .await
        .map_err(|e| ProxyError::UpstreamFailed(format!("SOCKS5 CONNECT reply failed: {e}")))?;
    if reply_head[0] != 0x05 {
        return Err(ProxyError::UpstreamFailed(format!(
            "invalid SOCKS5 CONNECT reply version {:#04x}",
            reply_head[0]
        )));
    }
    if reply_head[1] != 0x00 {
        return Err(ProxyError::UpstreamFailed(format!(
            "SOCKS5 CONNECT rejected: {}",
            socks5_reply_reason(reply_head[1])
        )));
    }

    match reply_head[3] {
        0x01 => {
            let mut tail = [0u8; 6];
            stream.read_exact(&mut tail).await.map_err(|e| {
                ProxyError::UpstreamFailed(format!("SOCKS5 IPv4 bind tail read failed: {e}"))
            })?;
        }
        0x03 => {
            let mut len = [0u8; 1];
            stream.read_exact(&mut len).await.map_err(|e| {
                ProxyError::UpstreamFailed(format!("SOCKS5 domain bind len read failed: {e}"))
            })?;
            let mut tail = vec![0u8; len[0] as usize + 2];
            stream.read_exact(&mut tail).await.map_err(|e| {
                ProxyError::UpstreamFailed(format!("SOCKS5 domain bind tail read failed: {e}"))
            })?;
        }
        0x04 => {
            let mut tail = [0u8; 18];
            stream.read_exact(&mut tail).await.map_err(|e| {
                ProxyError::UpstreamFailed(format!("SOCKS5 IPv6 bind tail read failed: {e}"))
            })?;
        }
        other => {
            return Err(ProxyError::UpstreamFailed(format!(
                "SOCKS5 reply returned unsupported ATYP {other:#04x}"
            )));
        }
    }

    Ok(())
}

fn socks5_reply_reason(rep: u8) -> &'static str {
    match rep {
        0x01 => "general SOCKS server failure",
        0x02 => "connection not allowed by ruleset",
        0x03 => "network unreachable",
        0x04 => "host unreachable",
        0x05 => "connection refused",
        0x06 => "TTL expired",
        0x07 => "command not supported",
        0x08 => "address type not supported",
        _ => "unknown error",
    }
}

fn basic_proxy_auth_value(proxy_url: &Url) -> Option<Zeroizing<String>> {
    if proxy_url.username().is_empty() && proxy_url.password().is_none() {
        return None;
    }
    let user = Zeroizing::new(percent_decode(proxy_url.username()));
    let pass = Zeroizing::new(percent_decode(proxy_url.password().unwrap_or("")));
    let mut raw = Zeroizing::new(Vec::with_capacity(user.len() + 1 + pass.len()));
    raw.extend_from_slice(&user);
    raw.push(b':');
    raw.extend_from_slice(&pass);
    let encoded = Zeroizing::new(STANDARD.encode(raw.as_slice()));
    Some(Zeroizing::new(format!("Basic {}", encoded.as_str())))
}

fn percent_decode(input: &str) -> Vec<u8> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn from_env_lookup_prioritizes_https_proxy_over_all_proxy_and_ignores_empty() {
        let mut env = HashMap::new();
        env.insert("HTTPS_PROXY", "   ");
        env.insert("ALL_PROXY", "socks5h://127.0.0.1:1080");
        let fwd = HyperHttpForwarder::from_env_lookup(|k| env.get(k).map(|s| (*s).to_string()))
            .unwrap();
        assert_eq!(
            fwd.upstream_proxy(),
            &UpstreamProxy::Socks5h(Url::parse("socks5h://127.0.0.1:1080").unwrap())
        );

        env.insert("HTTPS_PROXY", "http://user:pass@127.0.0.1:8080");
        let fwd2 = HyperHttpForwarder::from_env_lookup(|k| env.get(k).map(|s| (*s).to_string()))
            .unwrap();
        assert_eq!(
            fwd2.upstream_proxy(),
            &UpstreamProxy::HttpConnect(Url::parse("http://user:pass@127.0.0.1:8080").unwrap())
        );

        let direct = HyperHttpForwarder::from_env_lookup(|_| None).unwrap();
        assert_eq!(direct.upstream_proxy(), &UpstreamProxy::Direct);
    }

    #[test]
    fn from_env_lookup_rejects_unsupported_scheme() {
        let res = HyperHttpForwarder::from_env_lookup(|k| {
            (k == "HTTPS_PROXY").then(|| "socks5://127.0.0.1:1080".to_string())
        });
        assert!(matches!(res, Err(ProxyError::InvalidUpstreamProxy(_))));
    }

    #[test]
    fn basic_proxy_auth_value_decodes_percent_encoded_credentials() {
        let url = Url::parse("http://alice%40corp:p%40ss%3A1@127.0.0.1:8080").unwrap();
        let header = basic_proxy_auth_value(&url).unwrap();
        let expected = format!("Basic {}", STANDARD.encode("alice@corp:p@ss:1"));
        assert_eq!(header.as_str(), expected);
    }
}
