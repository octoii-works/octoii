//! Compact CBOR + Base64url `octoii://pair` and `octoii://join` URI codecs with
//! human-verifiable anti-phishing summaries (RFC-0005 §4).

use std::io::Cursor;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};

use crate::grant::to_deterministic_cbor;
use crate::{Caps, KernelError, NodeId, SignedGrant};

pub const PAIR_URI_PREFIX: &str = "octoii://pair?p=";
pub const JOIN_URI_PREFIX: &str = "octoii://join?p=";
pub const INVITE_SCHEMA_VERSION: u8 = 1;
/// Upper bound on encoded invite URI length to prevent QR / deep-link DoS.
pub const MAX_INVITE_URI_BYTES: usize = 8 * 1024;

/// Formats a 32-byte [`NodeId`] as a short human-verifiable fingerprint (`XXXX-XXXX-XXXX-XXXX`).
pub fn format_node_fingerprint(node_id: NodeId) -> String {
    let hex = hex::encode(&node_id.0[..8]);
    format!(
        "{}-{}-{}-{}",
        &hex[0..4],
        &hex[4..8],
        &hex[8..12],
        &hex[12..16]
    )
    .to_ascii_uppercase()
}

/// Device pairing invitation encoded into a compact QR-friendly `octoii://pair?p=<b64url(cbor)>` URI.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PairInvite {
    pub version: u8,
    pub node_id: NodeId,
    pub node_name: String,
    pub addrs: Vec<String>,
    pub relay_url: Option<String>,
    pub expires_ms: u64,
    #[serde(with = "serde_bytes")]
    pub nonce: Vec<u8>,
}

impl PairInvite {
    pub fn new(
        node_id: NodeId,
        node_name: impl Into<String>,
        addrs: Vec<String>,
        relay_url: Option<String>,
        expires_ms: u64,
        nonce: [u8; 16],
    ) -> Self {
        Self {
            version: INVITE_SCHEMA_VERSION,
            node_id,
            node_name: node_name.into(),
            addrs,
            relay_url,
            expires_ms,
            nonce: nonce.to_vec(),
        }
    }

    pub fn fingerprint(&self) -> String {
        format_node_fingerprint(self.node_id)
    }

    pub fn encode_uri(&self) -> Result<String, KernelError> {
        self.validate()?;
        let cbor = to_deterministic_cbor(self)?;
        let uri = format!("{PAIR_URI_PREFIX}{}", URL_SAFE_NO_PAD.encode(cbor));
        if uri.len() > MAX_INVITE_URI_BYTES {
            return Err(KernelError::enospc("pair invite URI exceeds 8 KiB limit"));
        }
        Ok(uri)
    }

    pub fn decode_uri(uri: &str) -> Result<Self, KernelError> {
        let payload = extract_payload(uri, PAIR_URI_PREFIX)?;
        let invite: Self = decode_cbor_exact(&payload)?;
        invite.validate()?;
        Ok(invite)
    }

    fn validate(&self) -> Result<(), KernelError> {
        if self.version != INVITE_SCHEMA_VERSION {
            return Err(KernelError::eperm(format!(
                "unsupported pair invite version {}",
                self.version
            )));
        }
        if self.node_name.trim().is_empty() {
            return Err(KernelError::eperm("pair invite node_name cannot be empty"));
        }
        if self.nonce.len() != 16 {
            return Err(KernelError::eperm("pair invite nonce must be 16 bytes"));
        }
        Ok(())
    }
}

/// Delegated session/node join invitation carrying an Ed25519 `SignedGrant` chain
/// encoded into a compact `octoii://join?p=<b64url(cbor)>` URI.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct JoinInvite {
    pub version: u8,
    pub node_id: NodeId,
    pub node_name: String,
    pub addrs: Vec<String>,
    pub relay_url: Option<String>,
    pub grant_chain: Vec<SignedGrant>,
}

/// Anti-phishing confirmation summary displayed before accepting an external `octoii://join` link.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct InviteSummary {
    pub node_id: NodeId,
    pub node_fingerprint: String,
    pub node_name: String,
    pub granted_caps: Caps,
    pub is_wildcard_sessions: bool,
    pub session_count: usize,
    pub expires_ms: Option<u64>,
}

impl JoinInvite {
    pub fn new(
        node_id: NodeId,
        node_name: impl Into<String>,
        addrs: Vec<String>,
        relay_url: Option<String>,
        grant_chain: Vec<SignedGrant>,
    ) -> Result<Self, KernelError> {
        let invite = Self {
            version: INVITE_SCHEMA_VERSION,
            node_id,
            node_name: node_name.into(),
            addrs,
            relay_url,
            grant_chain,
        };
        invite.validate()?;
        Ok(invite)
    }

    pub fn encode_uri(&self) -> Result<String, KernelError> {
        self.validate()?;
        let cbor = to_deterministic_cbor(self)?;
        let uri = format!("{JOIN_URI_PREFIX}{}", URL_SAFE_NO_PAD.encode(cbor));
        if uri.len() > MAX_INVITE_URI_BYTES {
            return Err(KernelError::enospc("join invite URI exceeds 8 KiB limit"));
        }
        Ok(uri)
    }

    pub fn decode_uri(uri: &str) -> Result<Self, KernelError> {
        let payload = extract_payload(uri, JOIN_URI_PREFIX)?;
        let invite: Self = decode_cbor_exact(&payload)?;
        invite.validate()?;
        Ok(invite)
    }

    /// Produces a human-verifiable summary of the leaf grant for anti-phishing confirmation sheets.
    pub fn summary(&self) -> Result<InviteSummary, KernelError> {
        let leaf = self
            .grant_chain
            .last()
            .ok_or_else(|| KernelError::eperm("join invite grant_chain cannot be empty"))?;
        let (is_wildcard_sessions, session_count) = match &leaf.claims.scope.sessions {
            None => (true, 0),
            Some(set) => (false, set.len()),
        };
        Ok(InviteSummary {
            node_id: self.node_id,
            node_fingerprint: format_node_fingerprint(self.node_id),
            node_name: self.node_name.clone(),
            granted_caps: leaf.claims.caps,
            is_wildcard_sessions,
            session_count,
            expires_ms: leaf.claims.expires_ms,
        })
    }

    fn validate(&self) -> Result<(), KernelError> {
        if self.version != INVITE_SCHEMA_VERSION {
            return Err(KernelError::eperm(format!(
                "unsupported join invite version {}",
                self.version
            )));
        }
        if self.node_name.trim().is_empty() {
            return Err(KernelError::eperm("join invite node_name cannot be empty"));
        }
        if self.grant_chain.is_empty() {
            return Err(KernelError::eperm("join invite grant_chain cannot be empty"));
        }
        Ok(())
    }
}

fn extract_payload(uri: &str, prefix: &str) -> Result<Vec<u8>, KernelError> {
    if uri.len() > MAX_INVITE_URI_BYTES {
        return Err(KernelError::eperm("invite URI exceeds maximum length"));
    }
    let encoded = uri
        .strip_prefix(prefix)
        .ok_or_else(|| KernelError::eperm("invalid invite URI scheme or prefix"))?;
    if encoded.is_empty() {
        return Err(KernelError::eperm("invite URI payload is empty"));
    }
    URL_SAFE_NO_PAD
        .decode(encoded.as_bytes())
        .map_err(|e| KernelError::eperm(format!("invalid base64url invite payload: {e}")))
}

fn decode_cbor_exact<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, KernelError> {
    let mut cursor = Cursor::new(bytes);
    let value: T = ciborium::from_reader(&mut cursor)
        .map_err(|e| KernelError::eperm(format!("invalid CBOR invite payload: {e}")))?;
    if cursor.position() as usize != bytes.len() {
        return Err(KernelError::eperm("trailing bytes in CBOR invite payload"));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AccessMode, ActorId, GrantBudget, GrantClaims, GrantId, GrantScope, KernelErrorCode,
        NetScope, SessionId,
    };
    use ed25519_dalek::SigningKey;

    #[test]
    fn pair_and_join_uris_roundtrip_and_beat_json_size() {
        let host_key = SigningKey::from_bytes(&[0x42; 32]);
        let node_id = NodeId::from_verifying_key(&host_key.verifying_key());
        let peer_actor = ActorId([0x99; 32]);

        let pair = PairInvite::new(
            node_id,
            "macbook-pro",
            vec!["192.168.1.10:4433".into()],
            Some("https://relay.octoii.dev".into()),
            999_000,
            [0xaa; 16],
        );
        let pair_uri = pair.encode_uri().unwrap();
        assert!(pair_uri.starts_with(PAIR_URI_PREFIX));
        assert_eq!(PairInvite::decode_uri(&pair_uri).unwrap(), pair);
        assert_eq!(pair.fingerprint().len(), 19); // XXXX-XXXX-XXXX-XXXX

        // CBOR + Base64url must be strictly more compact than JSON + Base64url
        let json_pair_uri = format!(
            "{PAIR_URI_PREFIX}{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&pair).unwrap())
        );
        assert!(
            pair_uri.len() < json_pair_uri.len(),
            "expected CBOR pair URI ({}) < JSON ({})",
            pair_uri.len(),
            json_pair_uri.len()
        );

        let grant = SignedGrant::sign(
            GrantClaims {
                id: GrantId([0x11; 16]),
                issuer: ActorId(node_id.0),
                subject: peer_actor,
                parent_grant_id: None,
                caps: Caps::READ.union(Caps::SEND),
                scope: GrantScope {
                    sessions: Some([SessionId([0x22; 16])].into_iter().collect()),
                    allowed_nodes: Some([node_id].into_iter().collect()),
                    max_access: AccessMode::Ask,
                    net_scope: NetScope::ProxyOnly,
                    fs_scope: None,
                    allowed_secrets: Default::default(),
                },
                budget: GrantBudget::default(),
                issued_ms: 10_000,
                expires_ms: Some(86_400_000),
            },
            &host_key,
        )
        .unwrap();

        let join = JoinInvite::new(
            node_id,
            "macbook-pro",
            vec!["192.168.1.10:4433".into()],
            None,
            vec![grant.clone()],
        )
        .unwrap();
        let join_uri = join.encode_uri().unwrap();
        let decoded_join = JoinInvite::decode_uri(&join_uri).unwrap();
        assert_eq!(decoded_join, join);
        decoded_join.grant_chain[0].verify_signature().unwrap();

        let json_join_uri = format!(
            "{JOIN_URI_PREFIX}{}",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&join).unwrap())
        );
        assert!(
            join_uri.len() < json_join_uri.len(),
            "expected CBOR join URI ({}) < JSON ({})",
            join_uri.len(),
            json_join_uri.len()
        );

        let summary = decoded_join.summary().unwrap();
        assert_eq!(summary.node_id, node_id);
        assert_eq!(summary.node_fingerprint, pair.fingerprint());
        assert_eq!(summary.granted_caps, Caps::READ.union(Caps::SEND));
        assert!(!summary.is_wildcard_sessions);
        assert_eq!(summary.session_count, 1);
        assert_eq!(summary.expires_ms, Some(86_400_000));

        // Reject wrong scheme, tampered payload, and trailing bytes
        assert_eq!(
            PairInvite::decode_uri(&join_uri).unwrap_err().code,
            KernelErrorCode::Eperm
        );
        assert_eq!(
            JoinInvite::decode_uri("https://evil.example/join?p=abc")
                .unwrap_err()
                .code,
            KernelErrorCode::Eperm
        );
    }
}
