//! Persisted profile records shared by readers and the membership authority.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    fs,
    io::ErrorKind,
    path::Path,
    sync::Arc,
};

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use octoii_core::{catalog::catalog_scope_id, memory::memory_scope_id, secrets::secrets_scope_id};
use serde::{Deserialize, Serialize};
use siphon::TargetProfile;
use siphon_db::{NodeCache, ScopeConfig, ScopeReader};
use siphon_store::{
    AuthError, AuthVerifier, ChunkCrypto, ChunkId, CipherSuite, Codec, DeviceId, DeviceRoster,
    EncryptedChunkAccess, FramingProfile, KeyEnvelope, LocallySignedHead, MasterRootKey, Padding,
    Permission, PersonalMembership, PersonalVerifier, ScopeId, ScopeKeyMode, ScopeKeyResolver,
    SignedRefHead, SignedRequest, VerifiedActor,
};
use x25519_dalek::{PublicKey, StaticSecret};

use crate::{Error, Result};

mod keys;
pub use keys::{ProfileRootStore, install_profile_root_store, persist_profile_key};
#[cfg(unix)]
pub(crate) use keys::{load_host_secret, persist_host_secret};

pub const IDENTITY_FILE: &str = "identity";
pub const AUTHORITY_FILE: &str = "authority";
pub const MEMBERSHIP_FILE: &str = "membership.json";
const REQUEST_DOMAIN: &[u8] = b"octoii/v1/device-request\0";
const SUITE: CipherSuite = CipherSuite::XChaCha20Poly1305;

/// Cost defaults shared by the native profile writer and its readers.
pub const fn native_target_profile() -> TargetProfile {
    if cfg!(any(target_os = "ios", target_os = "android")) {
        TargetProfile::Mobile
    } else if cfg!(target_os = "linux") {
        TargetProfile::CloudNode
    } else {
        TargetProfile::Desktop
    }
}

pub struct Identity {
    pub signer: SigningKey,
    pub agreement: StaticSecret,
}

impl Identity {
    pub fn load(directory: &Path) -> Result<Self> {
        let [signer, agreement] = read_secret(directory, IDENTITY_FILE)?;
        Ok(Self {
            signer: SigningKey::from_bytes(&signer),
            agreement: StaticSecret::from(agreement),
        })
    }

    pub fn id(&self) -> DeviceId {
        DeviceId(self.signer.verifying_key().to_bytes())
    }

    pub fn agreement_key(&self) -> [u8; 32] {
        PublicKey::from(&self.agreement).to_bytes()
    }

    pub fn request(&self, name: String) -> Result<DeviceRequest> {
        let mut request = DeviceRequest {
            device: self.id(),
            agreement_key: self.agreement_key(),
            name,
            os: std::env::consts::OS.into(),
            signature: String::new(),
        };
        request.validate_metadata()?;
        request.signature = hex::encode(self.signer.sign(&request.message()).to_bytes());
        Ok(request)
    }
}

pub struct Owner {
    pub signer: SigningKey,
    pub root: MasterRootKey,
}

impl Owner {
    pub fn read(directory: &Path) -> Result<Self> {
        let [signer, root] = read_secret(directory, AUTHORITY_FILE)?;
        Ok(Self {
            signer: SigningKey::from_bytes(&signer),
            root: MasterRootKey(root),
        })
    }
}

fn read_secret<const N: usize>(directory: &Path, name: &str) -> Result<[[u8; 32]; N]> {
    let bytes = keys::read_profile_key(directory, name)?;
    bytes
        .as_chunks::<32>()
        .0
        .try_into()
        .ok()
        .filter(|_| bytes.len() == N * 32)
        .ok_or(Error::InvalidIdentity)
}

/// Public, self-signed introduction issued by the joining device.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceRequest {
    #[serde(with = "octoii_core::schema::device_id")]
    pub device: DeviceId,
    pub agreement_key: [u8; 32],
    pub name: String,
    pub os: String,
    signature: String,
}

impl DeviceRequest {
    fn message(&self) -> Vec<u8> {
        let name_len = u64::try_from(self.name.len())
            .expect("name fits into u64")
            .to_be_bytes();
        [
            REQUEST_DOMAIN,
            &self.device.0,
            &self.agreement_key,
            &name_len,
            self.name.as_bytes(),
            self.os.as_bytes(),
        ]
        .concat()
    }

    fn validate_metadata(&self) -> Result<()> {
        if self.name.trim().is_empty()
            || self.name.len() > 128
            || self.name.chars().any(char::is_control)
            || self.os.is_empty()
            || self.os.len() > 32
            || self.os.chars().any(char::is_control)
        {
            return Err(Error::InvalidEnrollment(
                "invalid device name or operating system",
            ));
        }
        Ok(())
    }

    pub fn verify(&self) -> Result<()> {
        self.validate_metadata()?;
        let public = VerifyingKey::from_bytes(&self.device.0)
            .map_err(|_| Error::InvalidEnrollment("invalid device signing key"))?;
        let mut signature = [0; 64];
        hex::decode_to_slice(&self.signature, &mut signature)
            .map_err(|_| Error::InvalidEnrollment("invalid device request signature"))?;
        public
            .verify_strict(&self.message(), &Signature::from_bytes(&signature))
            .map_err(|_| Error::InvalidEnrollment("invalid device request signature"))?;
        Ok(())
    }
}

/// Authority-signed rosters and Siphon key envelopes addressed to a single device.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceGrant {
    #[serde(with = "octoii_core::schema::device_id")]
    pub authority: DeviceId,
    pub scopes: Vec<ScopeGrant>,
}

impl DeviceGrant {
    pub fn into_scopes(self) -> Result<BTreeMap<ScopeId, ScopeGrant>> {
        let authority = self.authority;
        let scopes = self.into_scope_map()?;
        if personal_scopes(authority)
            .iter()
            .any(|id| !scopes.contains_key(id))
        {
            return Err(Error::InvalidEnrollment(
                "the enrollment grant is missing a personal scope roster",
            ));
        }
        Ok(scopes)
    }

    fn into_scope_map(self) -> Result<BTreeMap<ScopeId, ScopeGrant>> {
        let mut scopes = BTreeMap::new();
        for grant in self.scopes {
            let scope = grant
                .rosters()?
                .pop()
                .ok_or(Error::MissingScopeRoster)?
                .scope_id;
            if scopes.insert(scope, grant).is_some() {
                return Err(Error::InvalidEnrollment(
                    "duplicate scope in membership grant",
                ));
            }
        }
        Ok(scopes)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScopeGrant {
    pub rosters: Vec<String>,
    pub envelopes: Vec<String>,
}

impl ScopeGrant {
    pub fn rosters(&self) -> Result<Vec<DeviceRoster>> {
        self.rosters
            .iter()
            .map(|value| {
                let bytes = hex::decode(value)
                    .map_err(|_| Error::InvalidEnrollment("invalid binary roster"))?;
                Ok(DeviceRoster::decode(&bytes)?)
            })
            .collect()
    }

    pub fn append(&mut self, roster: &DeviceRoster) -> Result<()> {
        self.rosters.push(hex::encode(roster.encode()?));
        Ok(())
    }
}

pub struct ProfileMembership {
    pub authority: VerifyingKey,
    pub owner: Option<Owner>,
    pub scopes: RefCell<BTreeMap<ScopeId, ScopeGrant>>,
}

pub fn personal_scopes(authority: DeviceId) -> [ScopeId; 3] {
    [
        catalog_scope_id(authority),
        memory_scope_id(authority),
        secrets_scope_id(authority),
    ]
}

impl ProfileMembership {
    pub fn load(directory: &Path) -> Result<Self> {
        let mut membership = Self::load_reader(directory)?;
        membership.owner = match Owner::read(directory) {
            Ok(owner) if owner.signer.verifying_key() == membership.authority => Some(owner),
            Ok(_) => {
                return Err(Error::InvalidEnrollment(
                    "local authority does not match the account",
                ));
            }
            Err(Error::Uninitialized) => None,
            Err(error) => return Err(error),
        };
        Ok(membership)
    }

    pub(crate) fn load_reader(directory: &Path) -> Result<Self> {
        let grant = read_grant(directory)?;
        Ok(Self {
            authority: authority_key(grant.authority)?,
            owner: None,
            scopes: RefCell::new(grant.into_scopes()?),
        })
    }

    pub fn authority_id(&self) -> DeviceId {
        DeviceId(self.authority.to_bytes())
    }

    pub fn existing_authority(
        &self,
        scope: ScopeId,
        identity: &Identity,
    ) -> Result<ScopeAuthority> {
        let scopes = self.scopes.borrow();
        self.scope_authority(
            scopes.get(&scope).ok_or(Error::MissingScopeRoster)?,
            identity,
        )
    }

    pub fn current(&self, scope: ScopeId) -> Result<DeviceRoster> {
        let scopes = self.scopes.borrow();
        let grant = scopes.get(&scope).ok_or(Error::MissingScopeRoster)?;
        grant.rosters()?.pop().ok_or(Error::MissingScopeRoster)
    }
    pub fn current_rosters(&self) -> Result<Vec<DeviceRoster>> {
        self.scopes
            .borrow()
            .values()
            .map(|grant| grant.rosters()?.pop().ok_or(Error::MissingScopeRoster))
            .collect()
    }

    pub fn scope_authority(
        &self,
        grant: &ScopeGrant,
        identity: &Identity,
    ) -> Result<ScopeAuthority> {
        let rosters = grant.rosters()?;
        let latest = rosters.last().ok_or(Error::MissingScopeRoster)?;
        let device = latest
            .devices
            .get(&identity.id())
            .filter(|entry| entry.agreement_key == identity.agreement_key())
            .ok_or(Error::DeviceNotAuthorized)?;
        if !device.permissions.contains(&Permission::Read) {
            return Err(Error::DeviceNotAuthorized);
        }
        let mut native = PersonalVerifier::new(self.authority);
        let mut historical = BTreeMap::new();
        let mut epochs = BTreeSet::new();
        for roster in &rosters {
            if roster.scope_id != latest.scope_id || roster.key_mode != ScopeKeyMode::Enveloped {
                return Err(Error::InvalidEnrollment(
                    "inconsistent scope or key-envelope mode",
                ));
            }
            let hash = native.install_roster(roster.clone())?;
            if roster != latest {
                historical.insert(hash, roster.clone());
            }
            epochs.insert(roster.key_epoch);
        }
        let mut membership = PersonalMembership::from_verifier(native.clone());
        for value in &grant.envelopes {
            let encoded = hex::decode(value)
                .map_err(|_| Error::InvalidEnrollment("invalid binary key envelope"))?;
            let envelope = KeyEnvelope::decode(&encoded)?;
            if envelope.scope_id != latest.scope_id || !epochs.contains(&envelope.key_epoch) {
                return Err(Error::InvalidEnrollment(
                    "key envelope does not belong to the scope history",
                ));
            }
            membership.install_envelope(&envelope, &identity.agreement)?;
        }
        for epoch in epochs {
            membership.resolve_scope_key(latest.scope_id, epoch)?;
        }
        let framing = if latest.scope_id == secrets_scope_id(self.authority_id()) {
            let profile = FramingProfile::HighSensitivity;
            (profile.codec(), profile.padding())
        } else {
            (Codec::Lz4, Padding::Padme)
        };
        Ok(ScopeAuthority {
            roster: latest.clone(),
            verifier: ScopeVerifier { native, historical },
            membership,
            framing,
        })
    }
}

fn read_grant(directory: &Path) -> Result<DeviceGrant> {
    let bytes = match fs::read(directory.join(MEMBERSHIP_FILE)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Err(Error::Uninitialized),
        Err(error) => return Err(error.into()),
    };
    Ok(serde_json::from_slice(&bytes)?)
}

pub fn public_grant_scopes(
    directory: &Path,
    authority: &VerifyingKey,
) -> Result<BTreeMap<ScopeId, ScopeGrant>> {
    verified_grant(directory, authority)?.into_scopes()
}

/// Open the roster list of a separately authorized pack.
pub fn pack_grant_scopes(
    directory: &Path,
    authority: &VerifyingKey,
) -> Result<BTreeMap<ScopeId, ScopeGrant>> {
    verified_grant(directory, authority)?.into_scope_map()
}

fn verified_grant(directory: &Path, authority: &VerifyingKey) -> Result<DeviceGrant> {
    let grant = read_grant(directory)?;
    if grant.authority.0 != authority.to_bytes() {
        return Err(Error::InvalidEnrollment(
            "membership belongs to another authority",
        ));
    }
    Ok(grant)
}

pub fn authority_key(id: DeviceId) -> Result<VerifyingKey> {
    VerifyingKey::from_bytes(&id.0)
        .map_err(|_| Error::InvalidEnrollment("invalid authority signing key"))
}

pub struct ScopeAuthority {
    pub roster: DeviceRoster,
    pub verifier: ScopeVerifier,
    pub membership: PersonalMembership,
    framing: (Codec, Padding),
}

impl ScopeAuthority {
    pub fn into_reader<C, R>(
        self,
        chunks: C,
        refs: R,
        cache: Arc<NodeCache>,
    ) -> Result<ScopeReader<C, R, ScopeVerifier, PersonalMembership>> {
        let mut config =
            native_target_profile().scope_config(ScopeConfig::new(self.roster.scope_id));
        config.auth_ref = Some(self.roster.id()?);
        config.key_epoch = self.roster.key_epoch;
        let (codec, padding) = self.framing;
        let access = EncryptedChunkAccess::new(chunks, self.membership, SUITE, codec, padding);
        Ok(ScopeReader::new(access, refs, self.verifier, config, cache))
    }

    pub fn crypto(&self, key_epoch: u32) -> Result<ChunkCrypto> {
        let scope = self.roster.scope_id;
        let key = self.membership.resolve_scope_key(scope, key_epoch)?;
        let (codec, padding) = self.framing;
        Ok(ChunkCrypto::new(
            scope, key_epoch, &key, SUITE, codec, padding,
        ))
    }
}

/// Historical signed rosters authorize reads of retained heads. New local
/// publications always use the current roster through Siphon's native verifier.
#[derive(Clone)]
pub struct ScopeVerifier {
    native: PersonalVerifier,
    historical: BTreeMap<ChunkId, DeviceRoster>,
}

impl AuthVerifier for ScopeVerifier {
    fn verify_head(
        &self,
        scope: ScopeId,
        head: &SignedRefHead,
        required: Permission,
    ) -> std::result::Result<VerifiedActor, AuthError> {
        match self.native.verify_head(scope, head, required) {
            Err(AuthError::RosterMismatch) => {
                let roster = head
                    .auth_ref
                    .and_then(|id| self.historical.get(&id))
                    .ok_or(AuthError::RosterMismatch)?;
                self.native
                    .verify_historical_head(scope, head, roster, required)
            }
            result => result,
        }
    }

    fn verify_local_head(
        &self,
        scope: ScopeId,
        signed: LocallySignedHead<'_>,
        required: Permission,
    ) -> std::result::Result<VerifiedActor, AuthError> {
        self.native.verify_local_head(scope, signed, required)
    }

    fn verify_request(
        &self,
        scope: ScopeId,
        request: &SignedRequest,
        required: Permission,
        now_ms: u64,
        max_skew_ms: u64,
    ) -> std::result::Result<VerifiedActor, AuthError> {
        self.native
            .verify_request(scope, request, required, now_ms, max_skew_ms)
    }
}
