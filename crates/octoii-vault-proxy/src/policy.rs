//! Secret-to-origin allowlist policy and upstream egress proxy validation.

use serde::{Deserialize, Serialize};
use url::Url;

use crate::ProxyError;

/// Policy binding a stored secret reference to allowed target hosts and injection header format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretBinding {
    pub secret_ref: String,
    pub allowed_hosts: Vec<String>,
    pub header_name: String,
    pub value_prefix: String,
    pub allow_private: bool,
}

/// Outbound egress proxy configuration, strictly separated from the target origin URL.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UpstreamProxy {
    #[default]
    Direct,
    HttpConnect(Url),
    Socks5h(Url),
}

impl UpstreamProxy {
    /// Parses an optional upstream proxy URL (`http://`, `https://`, or `socks5h://`).
    pub fn parse(raw: Option<&str>) -> Result<Self, ProxyError> {
        let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(Self::Direct);
        };
        let url = Url::parse(trimmed)
            .map_err(|e| ProxyError::InvalidUpstreamProxy(format!("invalid URL: {e}")))?;
        let Some(host) = url.host_str().filter(|h| !h.is_empty()) else {
            return Err(ProxyError::InvalidUpstreamProxy(
                "missing proxy host".to_string(),
            ));
        };
        let _ = host;
        match url.scheme().to_ascii_lowercase().as_str() {
            "http" | "https" => Ok(Self::HttpConnect(url)),
            "socks5h" => Ok(Self::Socks5h(url)),
            other => Err(ProxyError::InvalidUpstreamProxy(format!(
                "unsupported proxy scheme `{other}` (expected http, https, or socks5h)"
            ))),
        }
    }

    pub fn is_direct(&self) -> bool {
        matches!(self, Self::Direct)
    }

    pub fn proxy_url(&self) -> Option<&Url> {
        match self {
            Self::Direct => None,
            Self::HttpConnect(url) | Self::Socks5h(url) => Some(url),
        }
    }
}

/// Parsed and policy-verified target URL ready for DNS resolution and forwarding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedTarget {
    pub url: Url,
    pub host: String,
    pub port: u16,
    pub scheme: String,
}

/// Validates a target URL against `binding`'s scheme, userinfo, and host allowlist rules.
pub fn validate_target_url(
    raw_url: &str,
    binding: &SecretBinding,
) -> Result<ValidatedTarget, ProxyError> {
    if binding.allowed_hosts.is_empty() {
        return Err(ProxyError::InvalidPolicy(
            "allowed_hosts cannot be empty".to_string(),
        ));
    }
    for pattern in &binding.allowed_hosts {
        validate_host_pattern(pattern)?;
    }

    let url = Url::parse(raw_url).map_err(|e| ProxyError::InvalidTargetUrl(e.to_string()))?;

    let raw_authority_has_at = raw_url
        .split_once("://")
        .map(|(_, rest)| {
            let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            rest[..authority_end].contains('@')
        })
        .unwrap_or(false);

    if !url.username().is_empty()
        || url.password().is_some()
        || url.authority().contains('@')
        || raw_authority_has_at
    {
        return Err(ProxyError::UserinfoForbidden);
    }

    let scheme = url.scheme().to_ascii_lowercase();
    match scheme.as_str() {
        "https" => {}
        "http" if binding.allow_private => {}
        _ => return Err(ProxyError::DisallowedScheme(scheme)),
    }

    let raw_host = url
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| ProxyError::InvalidTargetUrl("missing target host".to_string()))?;
    let host = normalize_host(raw_host);

    let port = url
        .port_or_known_default()
        .ok_or_else(|| ProxyError::InvalidTargetUrl("missing target port".to_string()))?;

    let matched = binding
        .allowed_hosts
        .iter()
        .any(|pattern| host_matches_pattern(&host, pattern));

    if !matched {
        return Err(ProxyError::HostNotAllowed(host));
    }

    Ok(ValidatedTarget {
        url,
        host,
        port,
        scheme,
    })
}

fn validate_host_pattern(pattern: &str) -> Result<(), ProxyError> {
    let norm = normalize_host(pattern);
    if norm.is_empty() {
        return Err(ProxyError::InvalidPolicy(
            "empty host pattern in allowed_hosts".to_string(),
        ));
    }
    if norm == "*" || norm == "*." {
        return Err(ProxyError::InvalidPolicy(
            "wildcard `*` allow-all is forbidden".to_string(),
        ));
    }
    if let Some(rest) = norm.strip_prefix("*.") {
        if rest.is_empty() || rest.contains('*') || rest.starts_with('.') {
            return Err(ProxyError::InvalidPolicy(format!(
                "invalid wildcard host pattern `{pattern}`"
            )));
        }
    } else if norm.contains('*') {
        return Err(ProxyError::InvalidPolicy(format!(
            "wildcards are only supported as `*.domain` prefix: `{pattern}`"
        )));
    }
    Ok(())
}

fn normalize_host(raw: &str) -> String {
    raw.trim().trim_end_matches('.').to_ascii_lowercase()
}

fn host_matches_pattern(host: &str, pattern: &str) -> bool {
    let norm_pattern = normalize_host(pattern);
    if let Some(suffix_domain) = norm_pattern.strip_prefix("*.") {
        // Require at least `<label>.<suffix_domain>` so `example.com` and `evil-example.com` do not match.
        let dot_suffix = format!(".{suffix_domain}");
        host.len() > dot_suffix.len() && host.ends_with(&dot_suffix)
    } else {
        host == norm_pattern
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn openai_binding() -> SecretBinding {
        SecretBinding {
            secret_ref: "openai".to_string(),
            allowed_hosts: vec![
                "API.OpenAI.com".to_string(),
                "*.inference.example.com".to_string(),
            ],
            header_name: "authorization".to_string(),
            value_prefix: "Bearer ".to_string(),
            allow_private: false,
        }
    }

    #[test]
    fn allows_exact_and_wildcard_hosts_case_insensitively() {
        let binding = openai_binding();

        let t1 = validate_target_url("https://api.openai.com/v1/responses", &binding).unwrap();
        assert_eq!(t1.host, "api.openai.com");
        assert_eq!(t1.port, 443);
        assert_eq!(t1.scheme, "https");

        // Single-level and multi-level subdomain match
        assert!(validate_target_url("https://us.INFERENCE.example.com:8443/chat", &binding).is_ok());
        assert!(
            validate_target_url("https://a.b.inference.example.com/chat", &binding).is_ok()
        );

        // Bare wildcard suffix or prefix-spoofed domain rejected
        assert!(matches!(
            validate_target_url("https://inference.example.com/", &binding),
            Err(ProxyError::HostNotAllowed(_))
        ));
        assert!(matches!(
            validate_target_url("https://evil-inference.example.com/", &binding),
            Err(ProxyError::HostNotAllowed(_))
        ));
        assert!(matches!(
            validate_target_url("https://evil.com/", &binding),
            Err(ProxyError::HostNotAllowed(_))
        ));
    }

    #[test]
    fn enforces_https_unless_allow_private_and_blocks_userinfo() {
        let mut binding = openai_binding();

        assert!(matches!(
            validate_target_url("http://api.openai.com/v1/chat", &binding),
            Err(ProxyError::DisallowedScheme(s)) if s == "http"
        ));
        assert!(matches!(
            validate_target_url("https://user:pass@api.openai.com/v1/chat", &binding),
            Err(ProxyError::UserinfoForbidden)
        ));
        assert!(matches!(
            validate_target_url("https://@api.openai.com/v1/chat", &binding),
            Err(ProxyError::UserinfoForbidden)
        ));

        binding.allow_private = true;
        binding.allowed_hosts = vec!["127.0.0.1".to_string(), "localhost".to_string()];
        let local = validate_target_url("http://localhost:11434/api/chat", &binding).unwrap();
        assert_eq!(local.scheme, "http");
        assert_eq!(local.port, 11434);
    }

    #[test]
    fn rejects_empty_or_wildcard_all_policies_and_validates_upstream_proxy() {
        let mut bad = openai_binding();
        bad.allowed_hosts = vec![];
        assert!(matches!(
            validate_target_url("https://api.openai.com/", &bad),
            Err(ProxyError::InvalidPolicy(_))
        ));

        bad.allowed_hosts = vec!["*".to_string()];
        assert!(matches!(
            validate_target_url("https://api.openai.com/", &bad),
            Err(ProxyError::InvalidPolicy(_))
        ));

        assert_eq!(UpstreamProxy::parse(None).unwrap(), UpstreamProxy::Direct);
        assert!(matches!(
            UpstreamProxy::parse(Some("http://127.0.0.1:8080")).unwrap(),
            UpstreamProxy::HttpConnect(_)
        ));
        assert!(matches!(
            UpstreamProxy::parse(Some("socks5h://127.0.0.1:1080")).unwrap(),
            UpstreamProxy::Socks5h(_)
        ));
        assert!(matches!(
            UpstreamProxy::parse(Some("socks5://127.0.0.1:1080")),
            Err(ProxyError::InvalidUpstreamProxy(_))
        ));
    }
}
