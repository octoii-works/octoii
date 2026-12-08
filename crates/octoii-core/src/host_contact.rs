//! Portable signed Host contact and public scheduling metadata.

use std::{
    collections::BTreeSet,
    net::{IpAddr, SocketAddr},
};

use ed25519_dalek::{Signature, Signer, SigningKey};
use serde::{Deserialize, Serialize};

use crate::{AccessMode, HostId, canonical::CanonicalEncoder};

const MAX_CONTACT_BYTES: usize = 16 * 1024;
const MAX_ENDPOINTS: usize = 32;
const MAX_LABELS: usize = 32;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostProfile {
    pub host_id: HostId,
    pub name: String,
    pub os: String,
    pub arch: String,
    pub tags: Vec<String>,
    /// Published repository labels. Filesystem paths belong to local workspace registrations.
    pub repos: Vec<String>,
    pub online: bool,
    /// Scheduling hint. The receiver's authenticated grants own authorization.
    pub ceiling: AccessMode,
    /// Publication time of the signed profile.
    pub updated_at_ms: u64,
}

impl HostProfile {
    pub fn valid_name(name: &str) -> bool {
        label(name)
    }
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EndpointCandidate {
    Lan(SocketAddr),
    Tailnet(SocketAddr),
    Public(SocketAddr),
    Relay(String),
}

impl EndpointCandidate {
    pub fn direct(address: SocketAddr) -> Self {
        match direct_class(address.ip()) {
            AddressClass::Lan => Self::Lan(address),
            AddressClass::Tailnet => Self::Tailnet(address),
            AddressClass::Public => Self::Public(address),
        }
    }
}

#[derive(Clone, Copy)]
enum AddressClass {
    Lan,
    Tailnet,
    Public,
}

fn direct_class(ip: IpAddr) -> AddressClass {
    match ip {
        IpAddr::V4(ip) => {
            let [first, second, ..] = ip.octets();
            if first == 100 && (64..=127).contains(&second) {
                AddressClass::Tailnet
            } else if ip.is_private() || ip.is_link_local() || ip.is_loopback() {
                AddressClass::Lan
            } else {
                AddressClass::Public
            }
        }
        IpAddr::V6(ip) => {
            let [a, b, c, ..] = ip.segments();
            if (a, b, c) == (0xfd7a, 0x115c, 0xa1e0) {
                AddressClass::Tailnet
            } else if ip.is_unique_local() || ip.is_unicast_link_local() || ip.is_loopback() {
                AddressClass::Lan
            } else {
                AddressClass::Public
            }
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostContact {
    pub host_id: HostId,
    pub profile: HostProfile,
    pub endpoints: Vec<EndpointCandidate>,
    pub pinned_endpoint: Option<String>,
    pub allow_relay: bool,
    pub issued_ms: u64,
    signature: [[u8; 32]; 2],
}

#[derive(Debug, thiserror::Error)]
pub enum HostContactError {
    #[error("invalid Host contact")]
    Invalid,
    #[error("Host contact signature does not match its identity")]
    Signature,
    #[error("invalid serialized Host contact: {0}")]
    Encoding(#[from] serde_json::Error),
}

impl HostContact {
    pub fn sign(
        mut profile: HostProfile,
        endpoints: Vec<EndpointCandidate>,
        pinned_endpoint: Option<String>,
        allow_relay: bool,
        issued_ms: u64,
        signer: &SigningKey,
    ) -> Result<Self, HostContactError> {
        profile.updated_at_ms = issued_ms;
        let mut contact = Self {
            host_id: profile.host_id,
            profile,
            endpoints,
            pinned_endpoint,
            allow_relay,
            issued_ms,
            signature: [[0; 32]; 2],
        };
        if !contact
            .host_id
            .matches_verifying_key(&signer.verifying_key())
        {
            return Err(HostContactError::Signature);
        }
        contact.validate()?;
        let signature = signer.sign(&contact.digest()).to_bytes();
        contact
            .signature
            .as_flattened_mut()
            .copy_from_slice(&signature);
        Ok(contact)
    }

    pub fn verify(&self) -> Result<(), HostContactError> {
        self.validate()?;
        let key = self
            .host_id
            .verifying_key()
            .map_err(|_| HostContactError::Signature)?;
        let signature = Signature::from_slice(self.signature.as_flattened())
            .map_err(|_| HostContactError::Signature)?;
        key.verify_strict(&self.digest(), &signature)
            .map_err(|_| HostContactError::Signature)
    }

    pub fn encode(&self) -> Result<Vec<u8>, HostContactError> {
        self.verify()?;
        let bytes = serde_json::to_vec(self)?;
        if bytes.len() > MAX_CONTACT_BYTES {
            return Err(HostContactError::Invalid);
        }
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, HostContactError> {
        if bytes.len() > MAX_CONTACT_BYTES {
            return Err(HostContactError::Invalid);
        }
        let contact: Self = serde_json::from_slice(bytes)?;
        contact.verify()?;
        Ok(contact)
    }

    fn digest(&self) -> [u8; 32] {
        let profile = &self.profile;
        let mut fields = CanonicalEncoder::default();
        fields.fixed(&self.host_id.0);
        fields.fixed(&profile.host_id.0);
        fields.text(&profile.name);
        fields.text(&profile.os);
        fields.text(&profile.arch);
        fields.text_list(&profile.tags);
        fields.text_list(&profile.repos);
        fields.discriminant(u8::from(profile.online));
        fields.discriminant(match profile.ceiling {
            AccessMode::ReadOnly => 0,
            AccessMode::Ask => 1,
            AccessMode::Auto => 2,
            AccessMode::Full => 3,
        });
        fields.fixed(&profile.updated_at_ms.to_be_bytes());
        fields.len(self.endpoints.len());
        for endpoint in &self.endpoints {
            fields.discriminant(match endpoint {
                EndpointCandidate::Lan(_) => 0,
                EndpointCandidate::Tailnet(_) => 1,
                EndpointCandidate::Public(_) => 2,
                EndpointCandidate::Relay(_) => 3,
            });
            match endpoint {
                EndpointCandidate::Lan(addr)
                | EndpointCandidate::Tailnet(addr)
                | EndpointCandidate::Public(addr) => encode_address(&mut fields, addr),
                EndpointCandidate::Relay(url) => fields.text(url),
            }
        }
        fields.optional_text(self.pinned_endpoint.as_deref());
        fields.discriminant(u8::from(self.allow_relay));
        fields.fixed(&self.issued_ms.to_be_bytes());
        blake3::derive_key("octoii/v1/signed-host-contact", fields.as_bytes())
    }

    fn validate(&self) -> Result<(), HostContactError> {
        let profile = &self.profile;
        if self.host_id != profile.host_id
            || self.issued_ms == 0
            || profile.updated_at_ms != self.issued_ms
            || !HostProfile::valid_name(&profile.name)
            || !label(&profile.os)
            || !label(&profile.arch)
            || !labels(&profile.tags)
            || !labels(&profile.repos)
            || self.endpoints.len() > MAX_ENDPOINTS
            || self.endpoints.iter().collect::<BTreeSet<_>>().len() != self.endpoints.len()
            || self
                .pinned_endpoint
                .as_deref()
                .is_some_and(|endpoint| !valid_pin(endpoint))
            || self
                .endpoints
                .iter()
                .any(|candidate| !self.valid_candidate(candidate))
        {
            return Err(HostContactError::Invalid);
        }
        Ok(())
    }

    fn valid_candidate(&self, candidate: &EndpointCandidate) -> bool {
        match candidate {
            EndpointCandidate::Lan(addr)
            | EndpointCandidate::Tailnet(addr)
            | EndpointCandidate::Public(addr) => {
                valid_address(*addr)
                    && !matches!(addr, SocketAddr::V6(addr) if addr.ip().is_unicast_link_local())
                    && (EndpointCandidate::direct(*addr) == *candidate
                        || matches!(candidate, EndpointCandidate::Tailnet(_)))
            }
            EndpointCandidate::Relay(url) => self.allow_relay && valid_relay(url),
        }
    }
}

fn encode_address(fields: &mut CanonicalEncoder, address: &SocketAddr) {
    match address {
        SocketAddr::V4(address) => {
            fields.discriminant(4);
            fields.fixed(&address.ip().octets());
            fields.fixed(&address.port().to_be_bytes());
        }
        SocketAddr::V6(address) => {
            fields.discriminant(6);
            fields.fixed(&address.ip().octets());
            fields.fixed(&address.port().to_be_bytes());
            fields.fixed(&address.flowinfo().to_be_bytes());
            fields.fixed(&address.scope_id().to_be_bytes());
        }
    }
}

fn label(text: &str) -> bool {
    (1..=63).contains(&text.len())
        && text.as_bytes()[0].is_ascii_alphanumeric()
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
}

fn labels(words: &[String]) -> bool {
    words.len() <= MAX_LABELS
        && words.iter().all(|word| label(word))
        && words.iter().collect::<BTreeSet<_>>().len() == words.len()
}

fn valid_address(addr: SocketAddr) -> bool {
    addr.port() != 0
        && !addr.ip().is_unspecified()
        && !addr.ip().is_multicast()
        && !matches!(addr, SocketAddr::V6(addr) if addr.scope_id() != 0 || addr.flowinfo() != 0)
}

fn valid_pin(endpoint: &str) -> bool {
    if let Ok(addr) = endpoint.parse::<SocketAddr>() {
        return valid_address(addr);
    }
    endpoint.rsplit_once(':').is_some_and(|(host, port)| {
        !host.is_empty()
            && host.len() <= 253
            && host.split('.').all(label)
            && port.parse::<u16>().is_ok_and(|port| port != 0)
    })
}

fn valid_relay(value: &str) -> bool {
    value.len() <= 256
        && !value
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace() || byte == b'\\')
        && value.split_once("://").is_some_and(|(scheme, rest)| {
            scheme.eq_ignore_ascii_case("https")
                && !rest.split('/').next().unwrap_or_default().contains('@')
                && !rest.starts_with('/')
        })
        && url::Url::parse(value).is_ok_and(|url| {
            url.host().is_some() && url.query().is_none() && url.fragment().is_none()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(key: &SigningKey) -> HostProfile {
        HostProfile {
            host_id: HostId::from_verifying_key(&key.verifying_key()),
            name: "workstation".into(),
            os: "linux".into(),
            arch: "aarch64".into(),
            tags: vec!["gpu".into()],
            repos: vec!["project".into()],
            online: true,
            ceiling: AccessMode::Ask,
            updated_at_ms: 0,
        }
    }

    #[test]
    fn signed_contact_binds_every_discovery_and_profile_field() {
        let signer = SigningKey::from_bytes(&[42; 32]);
        let lan = "192.168.0.5:41642".parse().unwrap();
        let tailnet = "100.83.2.4:41642".parse().unwrap();
        let contact = HostContact::sign(
            profile(&signer),
            vec![
                EndpointCandidate::direct(lan),
                EndpointCandidate::direct(tailnet),
            ],
            Some("vps.tailnet.ts.net:41642".into()),
            false,
            10,
            &signer,
        )
        .unwrap();
        assert_eq!(
            contact.endpoints,
            [
                EndpointCandidate::Lan(lan),
                EndpointCandidate::Tailnet(tailnet)
            ]
        );
        assert_eq!(
            HostContact::decode(&contact.encode().unwrap()).unwrap(),
            contact
        );
        let mut altered = contact;
        altered.profile.ceiling = AccessMode::Full;
        assert!(matches!(altered.verify(), Err(HostContactError::Signature)));
    }

    #[test]
    fn contact_signature_survives_reordered_json_keys() {
        let signer = SigningKey::from_bytes(&[42; 32]);
        let contact =
            HostContact::sign(profile(&signer), vec![], None, false, 10, &signer).unwrap();
        assert_eq!(
            hex::encode(contact.digest()),
            "9153cdd6a0eb8c1c5939592adc8bf736457d026cd5fc2dd8172d543e61ef33e7"
        );
        let encoded = contact.encode().unwrap();
        let fields: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
        let reordered = format!(
            r#"{{"signature":{},"issued_ms":{},"allow_relay":{},"pinned_endpoint":{},"endpoints":{},"profile":{},"host_id":{}}}"#,
            fields["signature"],
            fields["issued_ms"],
            fields["allow_relay"],
            fields["pinned_endpoint"],
            fields["endpoints"],
            fields["profile"],
            fields["host_id"],
        );
        assert_ne!(reordered.as_bytes(), encoded);
        let decoded = HostContact::decode(reordered.as_bytes()).unwrap();
        assert_eq!(decoded.digest(), contact.digest());
    }

    #[test]
    fn signing_rejects_private_paths_and_relays_for_direct_only_contacts() {
        let signer = SigningKey::from_bytes(&[17; 32]);
        let mut invalid = profile(&signer);
        invalid.repos.push("/Users/a/private".into());
        assert!(HostContact::sign(invalid, vec![], None, false, 1, &signer).is_err());
        assert!(
            HostContact::sign(
                profile(&signer),
                vec![EndpointCandidate::Relay("https://relay.example/".into())],
                None,
                false,
                1,
                &signer
            )
            .is_err()
        );
    }
}
