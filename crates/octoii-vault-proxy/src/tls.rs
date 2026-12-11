//! TLS client configuration assembly using OS native root certificates with WebPKI fallback.

use std::sync::{Arc, Mutex, OnceLock};

use rustls::crypto::CryptoProvider;
use rustls::{ClientConfig, RootCertStore};
use rustls_pki_types::{CertificateDer, ServerName};

use crate::ProxyError;

static DEFAULT_TLS_CONFIG: OnceLock<Arc<ClientConfig>> = OnceLock::new();
static DEFAULT_TLS_INIT_LOCK: Mutex<()> = Mutex::new(());

/// Builds a `rustls::ClientConfig` backed by `ring`, loading OS native root
/// certificates first (supporting corporate/enterprise proxy CAs), supplementing
/// with `webpki_roots::TLS_SERVER_ROOTS`, and appending any caller-supplied `extra_roots`.
pub fn build_tls_client_config(
    extra_roots: &[CertificateDer<'static>],
) -> Result<Arc<ClientConfig>, ProxyError> {
    let mut root_store = RootCertStore::empty();

    let native = rustls_native_certs::load_native_certs();
    let _ = root_store.add_parsable_certificates(native.certs);
    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

    for cert in extra_roots {
        root_store.add(cert.clone()).map_err(|e| {
            ProxyError::UpstreamFailed(format!("invalid extra root certificate: {e}"))
        })?;
    }

    let mut config = ClientConfig::builder_with_provider(ring_crypto_provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| {
            ProxyError::UpstreamFailed(format!("failed to configure TLS protocol versions: {e}"))
        })?
        .with_root_certificates(root_store)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];

    Ok(Arc::new(config))
}

/// Returns the `ring` `CryptoProvider` (`Cargo.toml` pins `rustls` with `ring` only).
#[allow(deprecated)]
pub(crate) fn ring_crypto_provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Returns the process-cached default `ClientConfig` (OS native CAs + WebPKI roots).
pub(crate) fn default_tls_client_config() -> Result<Arc<ClientConfig>, ProxyError> {
    if let Some(cfg) = DEFAULT_TLS_CONFIG.get() {
        return Ok(Arc::clone(cfg));
    }
    let _guard = DEFAULT_TLS_INIT_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(cfg) = DEFAULT_TLS_CONFIG.get() {
        return Ok(Arc::clone(cfg));
    }
    let cfg = build_tls_client_config(&[])?;
    let _ = DEFAULT_TLS_CONFIG.set(Arc::clone(&cfg));
    Ok(cfg)
}

/// Parses a normalized host string (including bracketed IPv6 literals) into a `ServerName`.
pub(crate) fn parse_server_name(host: &str) -> Option<ServerName<'static>> {
    let bare = strip_ipv6_brackets(host);
    ServerName::try_from(bare.to_string()).ok()
}

pub(crate) fn strip_ipv6_brackets(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_tls_client_config_configures_http11_alpn_and_accepts_extra_roots() {
        let mut ca_params = rcgen::CertificateParams::default();
        ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![
            rcgen::KeyUsagePurpose::KeyCertSign,
            rcgen::KeyUsagePurpose::DigitalSignature,
        ];
        let ca_key = rcgen::KeyPair::generate().unwrap();
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();

        let cfg = build_tls_client_config(std::slice::from_ref(ca_cert.der())).unwrap();
        assert_eq!(cfg.alpn_protocols, vec![b"http/1.1".to_vec()]);
    }

    #[test]
    fn build_tls_client_config_rejects_invalid_extra_root_der() {
        let bad = CertificateDer::from(vec![0x01, 0x02, 0x03]);
        assert!(matches!(
            build_tls_client_config(&[bad]),
            Err(ProxyError::UpstreamFailed(_))
        ));
    }

    #[test]
    fn default_tls_client_config_caches_same_arc_instance() {
        let first = default_tls_client_config().unwrap();
        let second = default_tls_client_config().unwrap();
        assert!(Arc::ptr_eq(&first, &second));
    }
}
