//! RFC-0002 `vault.proxy`: kernel-held loopback credential-injection HTTP proxy core.

#![forbid(unsafe_code)]

pub mod egress;
pub mod policy;
pub mod redact;
pub mod server;
pub mod ssrf;
pub mod tls;

pub use tls::build_tls_client_config;

use http::StatusCode;
use thiserror::Error;

/// Unified error type for `vault.proxy` policy validation, SSRF checks, and request forwarding.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ProxyError {
    #[error("unauthorized proxy caller")]
    Unauthorized,

    #[error("unknown or inaccessible secret reference: {0}")]
    SecretNotFound(String),

    #[error("missing required header: {0}")]
    MissingHeader(&'static str),

    #[error("invalid header value for `{0}`")]
    InvalidHeader(&'static str),

    #[error("invalid target URL: {0}")]
    InvalidTargetUrl(String),

    #[error("target scheme `{0}` is not allowed")]
    DisallowedScheme(String),

    #[error("target URL must not contain userinfo")]
    UserinfoForbidden,

    #[error("target host `{0}` is not allowed by binding policy")]
    HostNotAllowed(String),

    #[error("invalid binding policy: {0}")]
    InvalidPolicy(String),

    #[error("invalid upstream proxy configuration: {0}")]
    InvalidUpstreamProxy(String),

    #[error("SSRF blocked private or reserved address: {0}")]
    SsrfBlocked(String),

    #[error("DNS resolution returned no addresses")]
    EmptyResolution,

    #[error("DNS resolution failed: {0}")]
    DnsResolutionFailed(String),

    #[error("upstream request failed: {0}")]
    UpstreamFailed(String),
}

impl ProxyError {
    /// Maps a `ProxyError` to the HTTP status returned to the proxy caller.
    pub fn http_status(&self) -> StatusCode {
        match self {
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::SecretNotFound(_)
            | Self::DisallowedScheme(_)
            | Self::UserinfoForbidden
            | Self::HostNotAllowed(_)
            | Self::SsrfBlocked(_) => StatusCode::FORBIDDEN,
            Self::MissingHeader(_)
            | Self::InvalidHeader(_)
            | Self::InvalidTargetUrl(_)
            | Self::InvalidPolicy(_)
            | Self::InvalidUpstreamProxy(_) => StatusCode::BAD_REQUEST,
            Self::EmptyResolution | Self::DnsResolutionFailed(_) | Self::UpstreamFailed(_) => {
                StatusCode::BAD_GATEWAY
            }
        }
    }
}
