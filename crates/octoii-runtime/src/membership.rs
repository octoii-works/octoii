use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use octoii_core::{catalog::catalog_scope_id, memory::memory_scope_id};
use rand::{RngCore, rngs::OsRng};
use serde::{Deserialize, Serialize};
use siphon_store::{
    AuthError, AuthVerifier, ChunkCrypto, ChunkId, CipherSuite, Codec, DeviceId, DeviceRoster,
    KeyEnvelope, LocallySignedHead, MasterRootKey, Padding, Permission, PersonalMembership,
    PersonalVerifier, RosterDevice, ScopeId, ScopeKeyMode, ScopeKeyResolver, SignedRefHead,
    VerifiedActor,
};
use x25519_dalek::{PublicKey, StaticSecret};

use crate::{Error, Result};

const IDENTITY_FILE: &str = "identity";
pub(crate) const AUTHORITY_FILE: &str = "authority";
pub(crate) const MEMBERSHIP_FILE: &str = "membership.json";
const REQUEST_DOMAIN: &[u8] = b"octoii/v2/device-request\0";
pub(crate) const SUITE: CipherSuite = CipherSuite::XChaCha20Poly1305;
pub(crate) const CODEC: Codec = Codec::Lz4;
pub(crate) const PADDING: Padding = Padding::Padme;

pub(crate) struct Identity {
    pub(crate) signer: SigningKey,
    agreement: StaticSecret,
}

impl Identity {
    pub(crate) fn load(directory: &Path) -> Result<Self> {
        let [signer, agreement] = read_secret(directory, IDENTITY_FILE)?;
        Ok(Self {
            signer: SigningKey::from_bytes(&signer),
            agreement: StaticSecret::from(agreement),
        })
    }

    pub(crate) fn create(directory: &Path) -> Result<Self> {
        let signer = SigningKey::generate(&mut OsRng);
        let agreement = StaticSecret::random_from_rng(OsRng);
        create_secret(
            directory,
            IDENTITY_FILE,
            [*signer.as_bytes(), agreement.to_bytes()],
        )?;
        Self::load(directory)
    }

    pub(crate) fn id(&self) -> DeviceId {
        DeviceId(self.signer.verifying_key().to_bytes())
    }

    fn agreement_key(&self) -> [u8; 32] {
        PublicKey::from(&self.agreement).to_bytes()
    }

    pub(crate) fn request(&self, name: String) -> Result<DeviceRequest> {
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

struct Owner {
    signer: SigningKey,
    root: MasterRootKey,
}

impl Owner {
    fn read(directory: &Path) -> Result<Self> {
        let [signer, root] = read_secret(directory, AUTHORITY_FILE)?;
        Ok(Self {
            signer: SigningKey::from_bytes(&signer),
            root: MasterRootKey(root),
        })
    }

    fn create(directory: &Path) -> Result<Self> {
        let signer = SigningKey::generate(&mut OsRng);
        let mut root = [0; 32];
        OsRng.fill_bytes(&mut root);
        create_secret(directory, AUTHORITY_FILE, [*signer.as_bytes(), root])?;
        Self::read(directory)
    }
}

fn read_secret<const N: usize>(directory: &Path, name: &str) -> Result<[[u8; 32]; N]> {
    let bytes = match fs::read(directory.join(name)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Err(Error::Uninitialized),
        Err(error) => return Err(error.into()),
    };
    bytes
        .as_chunks::<32>()
        .0
        .try_into()
        .ok()
        .filter(|_| bytes.len() == N * 32)
        .ok_or(Error::InvalidIdentity)
}

fn create_secret<const N: usize>(
    directory: &Path,
    name: &str,
    material: [[u8; 32]; N],
) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    file.write_all(material.as_flattened())?;
    file.as_file().sync_all()?;
    match file.persist_noclobber(directory.join(name)) {
        Ok(_) => fs::File::open(directory)?.sync_all()?,
        Err(error) if error.error.kind() == ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error.error.into()),
    }
    Ok(())
}

/// Public, self-signed introduction issued by the joining device.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceRequest {
    #[serde(with = "octoii_core::schema::device_id")]
    pub device: DeviceId,
    agreement_key: [u8; 32],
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

    pub(crate) fn verify(&self) -> Result<()> {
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
    scopes: Vec<ScopeGrant>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScopeGrant {
    rosters: Vec<String>,
    envelopes: Vec<String>,
}

impl ScopeGrant {
    fn rosters(&self) -> Result<Vec<DeviceRoster>> {
        self.rosters
            .iter()
            .map(|value| {
                let bytes = hex::decode(value)
                    .map_err(|_| Error::InvalidEnrollment("invalid binary roster"))?;
                Ok(DeviceRoster::decode(&bytes)?)
            })
            .collect()
    }

    fn append(&mut self, roster: &DeviceRoster) -> Result<()> {
        self.rosters.push(hex::encode(roster.encode()?));
        Ok(())
    }
}

pub(crate) struct Membership {
    directory: PathBuf,
    authority: VerifyingKey,
    owner: Option<Owner>,
    scopes: RefCell<BTreeMap<ScopeId, ScopeGrant>>,
}

impl Membership {
    pub(crate) fn create_owner(directory: &Path, identity: &Identity) -> Result<()> {
        if directory.join(MEMBERSHIP_FILE).try_exists()? {
            return Ok(());
        }
        let owner = Owner::create(directory)?;
        let authority = owner.signer.verifying_key();
        let membership = Self {
            directory: directory.to_owned(),
            authority,
            owner: Some(owner),
            scopes: RefCell::default(),
        };
        let mut devices = BTreeMap::new();
        devices.insert(
            identity.id(),
            RosterDevice {
                agreement_key: identity.agreement_key(),
                permissions: [
                    Permission::Read,
                    Permission::Write,
                    Permission::AcquireLease,
                    Permission::Admin,
                ]
                .into(),
            },
        );
        let mut scopes = BTreeMap::new();
        let authority = membership.authority_id();
        for scope in [catalog_scope_id(authority), memory_scope_id(authority)] {
            scopes.insert(scope, membership.first_scope(scope, devices.clone())?);
        }
        membership.persist(&scopes)?;
        Ok(())
    }

    pub(crate) fn load(directory: &Path) -> Result<Self> {
        let grant = read_grant(directory)?;
        let authority = authority_key(grant.authority)?;
        let scopes = decode_grant_scopes(grant.scopes)?;
        let owner = match Owner::read(directory) {
            Ok(owner) if owner.signer.verifying_key() == authority => Some(owner),
            Ok(_) => {
                return Err(Error::InvalidEnrollment(
                    "local authority does not match the account",
                ));
            }
            Err(Error::Uninitialized) => None,
            Err(error) => return Err(error),
        };
        Ok(Self {
            directory: directory.to_owned(),
            authority,
            owner,
            scopes: RefCell::new(scopes),
        })
    }

    pub(crate) fn join(
        directory: &Path,
        identity: &Identity,
        grant: DeviceGrant,
        expected: DeviceId,
        catalog: ScopeId,
    ) -> Result<()> {
        if expected != grant.authority {
            return Err(Error::InvalidEnrollment(
                "the enrollment authority fingerprint does not match",
            ));
        }
        let authority = authority_key(expected)?;
        if directory.join(AUTHORITY_FILE).try_exists()? {
            return Err(Error::InvalidEnrollment(
                "an authority profile cannot import a member grant",
            ));
        }
        let scopes = decode_grant_scopes(grant.scopes)?;
        if !scopes.contains_key(&catalog) {
            return Err(Error::InvalidEnrollment(
                "the enrollment grant has no catalog roster",
            ));
        }
        let membership = Self {
            directory: directory.to_owned(),
            authority,
            owner: None,
            scopes: RefCell::new(scopes),
        };
        let scopes = membership.scopes.borrow();
        for grant in scopes.values() {
            membership.scope_authority(grant, identity)?;
        }
        if directory.join(MEMBERSHIP_FILE).try_exists()? {
            let previous = Self::load(directory)?;
            if previous.authority != membership.authority {
                return Err(Error::InvalidEnrollment(
                    "the local profile already belongs to another authority",
                ));
            }
            for (id, old) in previous.scopes.borrow().iter() {
                if scopes
                    .get(id)
                    .is_none_or(|new| !new.rosters.starts_with(&old.rosters))
                {
                    return Err(Error::InvalidEnrollment(
                        "the grant rolls back a trusted roster history",
                    ));
                }
            }
        }
        membership.persist(&scopes)
    }

    pub(crate) fn authority_id(&self) -> DeviceId {
        DeviceId(self.authority.to_bytes())
    }

    pub(crate) fn authority_for(
        &self,
        scope: ScopeId,
        catalog: ScopeId,
        identity: &Identity,
    ) -> Result<ScopeAuthority> {
        if !self.scopes.borrow().contains_key(&scope) {
            let devices = self.current(catalog)?.devices;
            let grant = self.first_scope(scope, devices)?;
            let mut updated = self.scopes.borrow().clone();
            updated.insert(scope, grant);
            self.persist(&updated)?;
            self.scopes.replace(updated);
        }
        let scopes = self.scopes.borrow();
        self.scope_authority(&scopes[&scope], identity)
    }

    pub(crate) fn existing_authority(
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

    pub(crate) fn current(&self, scope: ScopeId) -> Result<DeviceRoster> {
        let scopes = self.scopes.borrow();
        let grant = scopes.get(&scope).ok_or(Error::MissingScopeRoster)?;
        grant.rosters()?.pop().ok_or(Error::MissingScopeRoster)
    }

    pub(crate) fn roster_stamp(&self, scope: ScopeId) -> Result<siphon_store::ChunkId> {
        self.scopes
            .borrow()
            .get(&scope)
            .and_then(|grant| grant.rosters.last())
            .map(|roster| siphon_store::ChunkId::of(roster.as_bytes()))
            .ok_or(Error::MissingScopeRoster)
    }

    pub(crate) fn current_rosters(&self) -> Result<Vec<DeviceRoster>> {
        self.scopes
            .borrow()
            .values()
            .map(|grant| grant.rosters()?.pop().ok_or(Error::MissingScopeRoster))
            .collect()
    }

    pub(crate) fn signed_roster_on_disk(&self, scope: ScopeId) -> Result<DeviceRoster> {
        let scopes = public_grant_scopes(&self.directory, &self.authority)?;
        let roster = current_roster(scopes.get(&scope).ok_or(Error::MissingScopeRoster)?)?;
        let mut verifier = PersonalVerifier::new(self.authority);
        verifier.install_roster(self.current(scope)?)?;
        verifier.install_roster(roster.clone())?;
        Ok(roster)
    }

    fn first_scope(
        &self,
        id: ScopeId,
        devices: BTreeMap<DeviceId, RosterDevice>,
    ) -> Result<ScopeGrant> {
        let owner = self.owner.as_ref().ok_or(Error::MissingScopeRoster)?;
        let mut roster = DeviceRoster::new(id, 1, 0, ScopeKeyMode::Enveloped);
        roster.devices = devices;
        roster.sign(&owner.signer)?;
        let mut grant = ScopeGrant {
            rosters: Vec::new(),
            envelopes: Vec::new(),
        };
        grant.append(&roster)?;
        Ok(grant)
    }

    fn scope_authority(&self, grant: &ScopeGrant, identity: &Identity) -> Result<ScopeAuthority> {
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
        if let Some(owner) = &self.owner {
            for epoch in &epochs {
                let key = owner.root.derive_scope_key(latest.scope_id, *epoch);
                let envelope = KeyEnvelope::seal(
                    latest.scope_id,
                    *epoch,
                    &key,
                    &PublicKey::from(&identity.agreement),
                    &owner.signer,
                    &mut OsRng,
                )?;
                membership.install_envelope(&envelope, &identity.agreement)?;
            }
        } else {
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
        }
        for epoch in epochs {
            membership.resolve_scope_key(latest.scope_id, epoch)?;
        }
        Ok(ScopeAuthority {
            roster: latest.clone(),
            verifier: ScopeVerifier { native, historical },
            membership,
        })
    }

    pub(crate) fn add(&self, request: &DeviceRequest, catalog: ScopeId) -> Result<()> {
        let owner = self
            .owner
            .as_ref()
            .ok_or(Error::MembershipAuthorityRequired)?;
        request.verify()?;
        let current = self.current(catalog)?;
        if let Some(existing) = current.devices.get(&request.device) {
            if existing.agreement_key != request.agreement_key {
                return Err(Error::InvalidEnrollment(
                    "the device was enrolled with a different agreement key",
                ));
            }
            return Ok(());
        }
        let key = owner.root.derive_scope_key(catalog, current.key_epoch);
        KeyEnvelope::seal(
            catalog,
            current.key_epoch,
            &key,
            &PublicKey::from(request.agreement_key),
            &owner.signer,
            &mut OsRng,
        )?;
        self.revise(|roster| {
            roster.devices.insert(
                request.device,
                RosterDevice {
                    agreement_key: request.agreement_key,
                    permissions: [
                        Permission::Read,
                        Permission::Write,
                        Permission::AcquireLease,
                    ]
                    .into(),
                },
            );
            Ok(())
        })
    }

    pub(crate) fn revoke(&self, device: DeviceId, catalog: ScopeId, local: DeviceId) -> Result<()> {
        self.owner
            .as_ref()
            .ok_or(Error::MembershipAuthorityRequired)?;
        if device == local {
            return Err(Error::InvalidEnrollment(
                "the authority device cannot revoke itself",
            ));
        }
        {
            let scopes = self.scopes.borrow();
            let rosters = scopes
                .get(&catalog)
                .ok_or(Error::MissingScopeRoster)?
                .rosters()?;
            let latest = rosters.last().ok_or(Error::MissingScopeRoster)?;
            if !latest.devices.contains_key(&device) {
                if rosters
                    .iter()
                    .any(|roster| roster.devices.contains_key(&device))
                {
                    return Ok(());
                }
                return Err(Error::DeviceNotAuthorized);
            }
        }
        self.revise(|roster| {
            if roster.devices.remove(&device).is_some() {
                roster.key_epoch = roster
                    .key_epoch
                    .checked_add(1)
                    .ok_or(Error::InvalidEnrollment("scope key epoch overflow"))?;
            }
            Ok(())
        })
    }

    fn revise(&self, change: impl Fn(&mut DeviceRoster) -> Result<()>) -> Result<()> {
        let owner = self
            .owner
            .as_ref()
            .ok_or(Error::MembershipAuthorityRequired)?;
        let mut updated = self.scopes.borrow().clone();
        for grant in updated.values_mut() {
            let rosters = grant.rosters()?;
            let previous = rosters.last().ok_or(Error::MissingScopeRoster)?;
            let mut next = previous.clone();
            change(&mut next)?;
            next.revision = next
                .revision
                .checked_add(1)
                .ok_or(Error::InvalidEnrollment("scope roster revision overflow"))?;
            next.sign(&owner.signer)?;
            let mut verifier = PersonalVerifier::new(self.authority);
            for roster in rosters {
                verifier.install_roster(roster)?;
            }
            verifier.install_roster(next.clone())?;
            grant.append(&next)?;
        }
        self.persist(&updated)?;
        self.scopes.replace(updated);
        Ok(())
    }

    pub(crate) fn export(&self, device: DeviceId, catalog: ScopeId) -> Result<DeviceGrant> {
        let owner = self
            .owner
            .as_ref()
            .ok_or(Error::MembershipAuthorityRequired)?;
        let scopes = self.scopes.borrow();
        let mut bundle = Vec::new();
        for grant in scopes.values() {
            let rosters = grant.rosters()?;
            let latest = rosters.last().ok_or(Error::MissingScopeRoster)?;
            let Some(recipient) = latest.devices.get(&device) else {
                if latest.scope_id == catalog {
                    return Err(Error::DeviceNotAuthorized);
                }
                continue;
            };
            let public = PublicKey::from(recipient.agreement_key);
            let epochs: BTreeSet<_> = rosters.iter().map(|roster| roster.key_epoch).collect();
            let envelopes = epochs
                .into_iter()
                .map(|epoch| {
                    let key = owner.root.derive_scope_key(latest.scope_id, epoch);
                    let envelope = KeyEnvelope::seal(
                        latest.scope_id,
                        epoch,
                        &key,
                        &public,
                        &owner.signer,
                        &mut OsRng,
                    )?;
                    Ok(hex::encode(envelope.encode()))
                })
                .collect::<Result<Vec<_>>>()?;
            bundle.push(ScopeGrant {
                rosters: grant.rosters.clone(),
                envelopes,
            });
        }
        Ok(DeviceGrant {
            authority: self.authority_id(),
            scopes: bundle,
        })
    }

    fn persist(&self, scopes: &BTreeMap<ScopeId, ScopeGrant>) -> Result<()> {
        let grant = DeviceGrant {
            authority: self.authority_id(),
            scopes: scopes.values().cloned().collect(),
        };
        let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
        serde_json::to_writer(&mut file, &grant)?;
        file.as_file().sync_all()?;
        file.persist(self.directory.join(MEMBERSHIP_FILE))
            .map_err(|error| error.error)?;
        fs::File::open(&self.directory)?.sync_all()?;
        Ok(())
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

fn public_grant_scopes(
    directory: &Path,
    authority: &VerifyingKey,
) -> Result<BTreeMap<ScopeId, ScopeGrant>> {
    let grant = read_grant(directory)?;
    if grant.authority.0 != authority.to_bytes() {
        return Err(Error::InvalidEnrollment(
            "membership belongs to another authority",
        ));
    }
    decode_grant_scopes(grant.scopes)
}

fn current_roster(grant: &ScopeGrant) -> Result<DeviceRoster> {
    grant.rosters()?.pop().ok_or(Error::MissingScopeRoster)
}

fn decode_grant_scopes(scopes: Vec<ScopeGrant>) -> Result<BTreeMap<ScopeId, ScopeGrant>> {
    let mut map = BTreeMap::new();
    for grant in scopes {
        let latest = current_roster(&grant)?;
        if map.insert(latest.scope_id, grant).is_some() {
            return Err(Error::InvalidEnrollment(
                "duplicate scope in membership grant",
            ));
        }
    }
    Ok(map)
}

/// Uses the profile's signed rosters to authorize peer sync without opening its keys.
pub(crate) struct PublicRosterVerifier<'a> {
    directory: &'a Path,
    authority: VerifyingKey,
    cache: RefCell<PublicRosterCache>,
}

struct PublicRosterCache {
    stamp: Option<(SystemTime, u64)>,
    scopes: BTreeSet<ScopeId>,
    verifier: PersonalVerifier,
}

impl<'a> PublicRosterVerifier<'a> {
    pub(crate) fn new(directory: &'a Path, authority: DeviceId) -> Result<Self> {
        let authority = authority_key(authority)?;
        Ok(Self {
            directory,
            authority,
            cache: RefCell::new(PublicRosterCache {
                stamp: None,
                scopes: BTreeSet::new(),
                verifier: PersonalVerifier::new(authority),
            }),
        })
    }

    fn refresh(&self, cache: &mut PublicRosterCache) -> Result<()> {
        let metadata = fs::metadata(self.directory.join(MEMBERSHIP_FILE))?;
        let stamp = (metadata.modified()?, metadata.len());
        if cache.stamp == Some(stamp) {
            return Ok(());
        }
        let grants = public_grant_scopes(self.directory, &self.authority)?;
        let mut verifier = cache.verifier.clone();
        for grant in grants.values() {
            verifier.install_roster(current_roster(grant)?)?;
        }
        cache.scopes = grants.into_keys().collect();
        cache.verifier = verifier;
        cache.stamp = Some(stamp);
        Ok(())
    }
}

impl AuthVerifier for PublicRosterVerifier<'_> {
    fn verify_head(
        &self,
        scope: ScopeId,
        head: &SignedRefHead,
        required: Permission,
    ) -> std::result::Result<VerifiedActor, AuthError> {
        let mut cache = self.cache.borrow_mut();
        self.refresh(&mut cache).map_err(|error| match error {
            Error::Membership(error) => error,
            _ => AuthError::MissingRoster,
        })?;
        if !cache.scopes.contains(&scope) {
            return Err(AuthError::MissingRoster);
        }
        cache.verifier.verify_head(scope, head, required)
    }
}

fn authority_key(id: DeviceId) -> Result<VerifyingKey> {
    VerifyingKey::from_bytes(&id.0)
        .map_err(|_| Error::InvalidEnrollment("invalid authority signing key"))
}

pub struct ScopeAuthority {
    pub roster: DeviceRoster,
    pub verifier: ScopeVerifier,
    pub membership: PersonalMembership,
}

impl ScopeAuthority {
    pub fn crypto(&self, key_epoch: u32) -> Result<ChunkCrypto> {
        let scope = self.roster.scope_id;
        let key = self.membership.resolve_scope_key(scope, key_epoch)?;
        Ok(ChunkCrypto::new(
            scope, key_epoch, &key, SUITE, CODEC, PADDING,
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
}
