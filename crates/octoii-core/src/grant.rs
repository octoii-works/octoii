//! RFC-0002 §2.1: Unified Object-Capability `Actor`, 8-bit `Caps`, `NetScope`,
//! Ed25519 chained `CapabilityGrant`, and O(1) instant revocation.

use std::collections::BTreeSet;

use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};

use crate::{AccessMode, NodeId, SessionId, ids::id_type};

use super::error::KernelError;
use super::fs_scope::FsScope;

id_type!(ActorId, 32);
id_type!(GrantId, 16);

impl ActorId {
    pub fn from_verifying_key(key: &VerifyingKey) -> Self {
        Self(key.to_bytes())
    }

    pub fn verifying_key(self) -> Result<VerifyingKey, KernelError> {
        VerifyingKey::from_bytes(&self.0)
            .map_err(|_| KernelError::eperm("invalid Ed25519 ActorId public key"))
    }
}

/// 8-bit orthogonal capability bitmap per RFC-0002 §2.1.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq, Serialize, Deserialize)]
pub struct Caps(pub u8);

impl Caps {
    pub const NONE: Self = Self(0);
    pub const READ: Self = Self(1 << 0);
    pub const SEND: Self = Self(1 << 1);
    pub const SPAWN: Self = Self(1 << 2);
    pub const CROSS_SESSION: Self = Self(1 << 3);
    pub const REMOTE: Self = Self(1 << 4);
    pub const VAULT: Self = Self(1 << 5);
    pub const APPROVE: Self = Self(1 << 6);
    pub const ADMIN: Self = Self(1 << 7);

    pub const ALL: Self = Self(0xFF);
    pub const OWNER_FULL: Self = Self::ALL;
    pub const COLLABORATOR_RO: Self = Self::READ;
    pub const COLLABORATOR_RW: Self = Self(Self::READ.0 | Self::SEND.0);
    pub const CHANNEL_BRIDGE: Self = Self(Self::READ.0 | Self::SEND.0);

    pub const fn contains(self, required: Self) -> bool {
        (self.0 & required.0) == required.0
    }

    pub const fn is_subset_of(self, superset: Self) -> bool {
        (self.0 & !superset.0) == 0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    pub const fn difference(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }
}

/// Monotonic network access ladder (`None < ProxyOnly < Full`) per RFC-0002 §2.1.
#[derive(Clone, Copy, Debug, Default, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetScope {
    None,
    ProxyOnly,
    #[default]
    Full,
}

/// Physical scope constraints attached to a `CapabilityGrant`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GrantScope {
    /// `None` means all sessions owned by the issuer; `Some(set)` restricts to exact sessions.
    pub sessions: Option<BTreeSet<SessionId>>,
    /// Optional directory scope ceiling.
    pub fs_scope: Option<FsScope>,
    /// Monotonic network egress ceiling (`None < ProxyOnly < Full`).
    pub net_scope: NetScope,
    /// Monotonic access-mode ceiling (`ReadOnly < Ask < Auto < Full`).
    pub max_access: AccessMode,
    /// Secret references permitted to be consumed via `vault.proxy` / `proc.spawn`.
    pub allowed_secrets: BTreeSet<String>,
    /// `None` means any authorized node; `Some(set)` restricts to specific `NodeId`s.
    pub allowed_nodes: Option<BTreeSet<NodeId>>,
}

impl Default for GrantScope {
    fn default() -> Self {
        Self {
            sessions: None,
            fs_scope: None,
            net_scope: NetScope::Full,
            max_access: AccessMode::Full,
            allowed_secrets: BTreeSet::new(),
            allowed_nodes: None,
        }
    }
}

/// Monotonic resource budget carried by a `CapabilityGrant`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GrantBudget {
    pub max_depth: u8,
    pub max_concurrent_children: u16,
    pub max_total_spawns: u32,
    pub idle_ttl_secs: Option<u64>,
}

impl Default for GrantBudget {
    fn default() -> Self {
        Self {
            max_depth: 3,
            max_concurrent_children: 8,
            max_total_spawns: 64,
            idle_ttl_secs: None,
        }
    }
}

/// Unsigned grant claims signed with Ed25519 under domain `octoii-grant-v1\0`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct GrantClaims {
    pub id: GrantId,
    pub parent_grant_id: Option<GrantId>,
    pub issuer: ActorId,
    pub subject: ActorId,
    pub caps: Caps,
    pub scope: GrantScope,
    pub budget: GrantBudget,
    pub issued_ms: u64,
    /// Optional expiration timestamp in Unix milliseconds (`None` = non-expiring until revoked).
    pub expires_ms: Option<u64>,
}

const GRANT_SIGNATURE_DOMAIN: &[u8] = b"octoii-grant-cbor-v1\x00";

/// Recursively sorts CBOR map entries by RFC 8949 §4.2.1 bytewise lexicographic key order.
pub(crate) fn canonicalize_cbor_value(value: &mut ciborium::Value) -> Result<(), KernelError> {
    match value {
        ciborium::Value::Array(items) => {
            for item in items {
                canonicalize_cbor_value(item)?;
            }
        }
        ciborium::Value::Map(entries) => {
            for (k, v) in entries.iter_mut() {
                canonicalize_cbor_value(k)?;
                canonicalize_cbor_value(v)?;
            }
            let mut keyed: Vec<(Vec<u8>, ciborium::Value, ciborium::Value)> =
                Vec::with_capacity(entries.len());
            for (k, v) in entries.drain(..) {
                let mut key_bytes = Vec::new();
                ciborium::into_writer(&k, &mut key_bytes)
                    .map_err(|e| KernelError::einternal(format!("cbor key encode failed: {e}")))?;
                keyed.push((key_bytes, k, v));
            }
            keyed.sort_by(|a, b| a.0.cmp(&b.0));
            entries.extend(keyed.into_iter().map(|(_, k, v)| (k, v)));
        }
        ciborium::Value::Tag(_, inner) => {
            canonicalize_cbor_value(inner)?;
        }
        _ => {}
    }
    Ok(())
}

/// Encodes any `Serialize` value into RFC 8949 §4.2 deterministic CBOR bytes.
pub(crate) fn to_deterministic_cbor<T: Serialize>(value: &T) -> Result<Vec<u8>, KernelError> {
    let mut cbor_val = ciborium::Value::serialized(value)
        .map_err(|e| KernelError::einternal(format!("cbor serialization failed: {e}")))?;
    canonicalize_cbor_value(&mut cbor_val)?;
    let mut out = Vec::new();
    ciborium::into_writer(&cbor_val, &mut out)
        .map_err(|e| KernelError::einternal(format!("cbor encode failed: {e}")))?;
    Ok(out)
}

impl GrantClaims {
    /// Returns domain-separated RFC 8949 §4.2 deterministic CBOR bytes for Ed25519 signing.
    pub fn canonical_signing_bytes(&self) -> Result<Vec<u8>, KernelError> {
        let cbor = to_deterministic_cbor(self)?;
        let mut msg = Vec::with_capacity(GRANT_SIGNATURE_DOMAIN.len() + cbor.len());
        msg.extend_from_slice(GRANT_SIGNATURE_DOMAIN);
        msg.extend_from_slice(&cbor);
        Ok(msg)
    }

    /// Validates that `self` (child) is monotonically narrower than or equal to `parent`.
    pub fn check_attenuation_of(&self, parent: &GrantClaims) -> Result<(), KernelError> {
        if self.issuer != parent.subject {
            return Err(KernelError::eperm(
                "delegated grant issuer must equal parent grant subject",
            ));
        }
        if self.parent_grant_id != Some(parent.id) {
            return Err(KernelError::eperm(
                "delegated grant parent_grant_id mismatch",
            ));
        }
        // ADMIN is strictly root-owner-only and cannot be escalated or delegated down.
        if !self.caps.is_subset_of(parent.caps.difference(Caps::ADMIN)) {
            return Err(KernelError::eperm(
                "delegated grant caps exceed parent caps (or attempt to delegate ADMIN)",
            ));
        }
        if self.scope.net_scope > parent.scope.net_scope {
            return Err(KernelError::eperm("delegated grant escalates NetScope"));
        }
        if self.scope.max_access > parent.scope.max_access {
            return Err(KernelError::eperm("delegated grant escalates AccessMode"));
        }
        // Session scope monotonicity
        match (&parent.scope.sessions, &self.scope.sessions) {
            (Some(_), None) => {
                return Err(KernelError::eperm(
                    "delegated grant widens restricted session scope to wildcard",
                ));
            }
            (Some(p_sessions), Some(c_sessions)) if !c_sessions.is_subset(p_sessions) => {
                return Err(KernelError::eperm(
                    "delegated grant adds session outside parent scope",
                ));
            }
            _ => {}
        }
        // Node scope monotonicity
        match (&parent.scope.allowed_nodes, &self.scope.allowed_nodes) {
            (Some(_), None) => {
                return Err(KernelError::eperm(
                    "delegated grant widens restricted node scope to wildcard",
                ));
            }
            (Some(p_nodes), Some(c_nodes)) if !c_nodes.is_subset(p_nodes) => {
                return Err(KernelError::eperm(
                    "delegated grant adds node outside parent scope",
                ));
            }
            _ => {}
        }
        // Secret whitelist monotonicity (unless parent holds ADMIN)
        if !parent.caps.contains(Caps::ADMIN)
            && !self
                .scope
                .allowed_secrets
                .is_subset(&parent.scope.allowed_secrets)
        {
            return Err(KernelError::eperm(
                "delegated grant adds secret outside parent allowed_secrets",
            ));
        }
        // FsScope monotonicity
        if let Some(p_fs) = &parent.scope.fs_scope {
            let Some(c_fs) = &self.scope.fs_scope else {
                return Err(KernelError::eperm(
                    "delegated grant drops parent FsScope restriction",
                ));
            };
            p_fs.attenuate(c_fs, self.scope.max_access)?;
        }
        // Budget monotonicity
        if self.budget.max_depth > parent.budget.max_depth
            || self.budget.max_concurrent_children > parent.budget.max_concurrent_children
            || self.budget.max_total_spawns > parent.budget.max_total_spawns
        {
            return Err(KernelError::eperm("delegated grant exceeds parent budget"));
        }
        match (parent.budget.idle_ttl_secs, self.budget.idle_ttl_secs) {
            (Some(_), None) => {
                return Err(KernelError::eperm(
                    "delegated grant removes parent idle_ttl_secs bound",
                ));
            }
            (Some(p_ttl), Some(c_ttl)) if c_ttl > p_ttl => {
                return Err(KernelError::eperm(
                    "delegated grant extends parent idle_ttl_secs",
                ));
            }
            _ => {}
        }
        // Expiry monotonicity
        match (parent.expires_ms, self.expires_ms) {
            (Some(_), None) => {
                return Err(KernelError::eperm(
                    "delegated grant removes parent expiration",
                ));
            }
            (Some(p_exp), Some(c_exp)) if c_exp > p_exp => {
                return Err(KernelError::eperm(
                    "delegated grant outlives parent expiration",
                ));
            }
            _ => {}
        }
        Ok(())
    }
}

/// Signed capability grant verifiable against its issuer's Ed25519 key.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SignedGrant {
    pub claims: GrantClaims,
    /// 64-byte Ed25519 signature encoded as a native CBOR byte string (`serde_bytes`).
    #[serde(with = "serde_bytes")]
    pub signature: Vec<u8>,
}

impl SignedGrant {
    pub fn sign(claims: GrantClaims, signing_key: &SigningKey) -> Result<Self, KernelError> {
        let issuer = ActorId::from_verifying_key(&signing_key.verifying_key());
        if claims.issuer != issuer {
            return Err(KernelError::eperm("signing key does not match grant issuer"));
        }
        let msg = claims.canonical_signing_bytes()?;
        let sig: Signature = signing_key.sign(&msg);
        Ok(Self {
            claims,
            signature: sig.to_bytes().to_vec(),
        })
    }

    pub fn verify_signature(&self) -> Result<(), KernelError> {
        let sig_bytes: [u8; 64] = self
            .signature
            .as_slice()
            .try_into()
            .map_err(|_| KernelError::eperm("invalid Ed25519 signature length"))?;
        let sig = Signature::from_bytes(&sig_bytes);
        let key = self.claims.issuer.verifying_key()?;
        let msg = self.claims.canonical_signing_bytes()?;
        key.verify(&msg, &sig)
            .map_err(|_| KernelError::eperm("grant Ed25519 signature verification failed"))
    }
}

/// In-memory O(1) revocation table for instant microsecond grant/actor revocation.
#[derive(Clone, Debug, Default)]
pub struct RevocationTable {
    revoked_grants: BTreeSet<GrantId>,
    revoked_actors: BTreeSet<ActorId>,
}

impl RevocationTable {
    pub fn revoke_grant(&mut self, id: GrantId) {
        self.revoked_grants.insert(id);
    }

    pub fn revoke_actor(&mut self, actor: ActorId) {
        self.revoked_actors.insert(actor);
    }

    pub fn is_grant_revoked(&self, id: GrantId) -> bool {
        self.revoked_grants.contains(&id)
    }

    pub fn is_actor_revoked(&self, actor: ActorId) -> bool {
        self.revoked_actors.contains(&actor)
    }

    pub fn revoked_grants(&self) -> Vec<GrantId> {
        self.revoked_grants.iter().copied().collect()
    }

    pub fn revoked_actors(&self) -> Vec<ActorId> {
        self.revoked_actors.iter().copied().collect()
    }
}

/// Verifies a root-to-leaf Ed25519 delegation chain in O(chain_len), checking signatures,
/// revocation, expiration, monotonic attenuation, required capabilities, and optional session/node scope.
pub fn verify_grant_chain<'a>(
    root_owner: ActorId,
    chain: &'a [SignedGrant],
    revocations: &RevocationTable,
    now_ms: u64,
    required_caps: Caps,
    session: Option<SessionId>,
    node: Option<NodeId>,
) -> Result<&'a GrantClaims, KernelError> {
    if chain.is_empty() {
        return Err(KernelError::eperm("empty capability grant chain"));
    }
    if revocations.is_actor_revoked(root_owner) {
        return Err(KernelError::eperm("root owner actor is revoked"));
    }

    let first = &chain[0];
    if first.claims.issuer != root_owner || first.claims.parent_grant_id.is_some() {
        return Err(KernelError::eperm(
            "grant chain root must be issued directly by Node owner",
        ));
    }

    for (idx, grant) in chain.iter().enumerate() {
        grant.verify_signature()?;
        if revocations.is_grant_revoked(grant.claims.id)
            || revocations.is_actor_revoked(grant.claims.issuer)
            || revocations.is_actor_revoked(grant.claims.subject)
        {
            return Err(KernelError::eperm("grant or actor has been revoked"));
        }
        if let Some(exp) = grant.claims.expires_ms
            && now_ms >= exp
        {
            return Err(KernelError::eperm("capability grant has expired"));
        }
        if idx > 0 {
            grant.claims.check_attenuation_of(&chain[idx - 1].claims)?;
        }
    }

    let leaf = &chain[chain.len() - 1].claims;
    if !leaf.caps.contains(required_caps) {
        return Err(KernelError::eperm(format!(
            "grant missing required capability bits (have {:#04x}, need {:#04x})",
            leaf.caps.0, required_caps.0
        )));
    }
    if let (Some(target_session), Some(allowed)) = (session, &leaf.scope.sessions)
        && !allowed.contains(&target_session)
    {
        return Err(KernelError::eperm("grant does not cover target Session"));
    }
    if let (Some(target_node), Some(allowed)) = (node, &leaf.scope.allowed_nodes)
        && !allowed.contains(&target_node)
    {
        return Err(KernelError::eperm("grant does not cover target Node"));
    }
    Ok(leaf)
}
