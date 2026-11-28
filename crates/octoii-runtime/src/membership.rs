use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use ed25519_dalek::{SigningKey, VerifyingKey};
use octoii_client::profile::{
    AUTHORITY_FILE, DeviceGrant, DeviceRequest, IDENTITY_FILE, Identity, MEMBERSHIP_FILE, Owner,
    ProfileMembership, ScopeAuthority, ScopeGrant, authority_key, current_roster,
    decode_grant_scopes, public_grant_scopes,
};
use octoii_core::{catalog::catalog_scope_id, memory::memory_scope_id};
use rand::{RngCore, rngs::OsRng};
use siphon_store::{
    AuthError, AuthVerifier, DeviceId, DeviceRoster, KeyEnvelope, Permission, PersonalVerifier,
    RosterDevice, ScopeId, ScopeKeyMode, SignedRefHead, VerifiedActor,
};
use x25519_dalek::{PublicKey, StaticSecret};

use crate::{Error, Result};

pub(crate) fn create_identity(directory: &Path) -> Result<Identity> {
    let signer = SigningKey::generate(&mut OsRng);
    let agreement = StaticSecret::random_from_rng(OsRng);
    create_secret(
        directory,
        IDENTITY_FILE,
        [*signer.as_bytes(), agreement.to_bytes()],
    )?;
    Ok(Identity::load(directory)?)
}

fn create_owner(directory: &Path) -> Result<Owner> {
    let signer = SigningKey::generate(&mut OsRng);
    let mut root = [0; 32];
    OsRng.fill_bytes(&mut root);
    create_secret(directory, AUTHORITY_FILE, [*signer.as_bytes(), root])?;
    Ok(Owner::read(directory)?)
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

pub(crate) struct Membership {
    directory: PathBuf,
    pub(crate) data: ProfileMembership,
}

impl Membership {
    pub(crate) fn create_owner(directory: &Path, identity: &Identity) -> Result<()> {
        if directory.join(MEMBERSHIP_FILE).try_exists()? {
            return Ok(());
        }
        let owner = create_owner(directory)?;
        let authority = owner.signer.verifying_key();
        let membership = Self {
            directory: directory.to_owned(),
            data: ProfileMembership {
                authority,
                owner: Some(owner),
                scopes: RefCell::default(),
            },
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
        let authority = membership.data.authority_id();
        for scope in [catalog_scope_id(authority), memory_scope_id(authority)] {
            scopes.insert(scope, membership.first_scope(scope, devices.clone())?);
        }
        membership.persist(&scopes)?;
        Ok(())
    }

    pub(crate) fn load(directory: &Path) -> Result<Self> {
        Ok(Self {
            directory: directory.to_owned(),
            data: ProfileMembership::load(directory)?,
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
            data: ProfileMembership {
                authority,
                owner: None,
                scopes: RefCell::new(scopes),
            },
        };
        let scopes = membership.data.scopes.borrow();
        for grant in scopes.values() {
            membership.data.scope_authority(grant, identity)?;
        }
        if directory.join(MEMBERSHIP_FILE).try_exists()? {
            let previous = Self::load(directory)?;
            if previous.data.authority != membership.data.authority {
                return Err(Error::InvalidEnrollment(
                    "the local profile already belongs to another authority",
                ));
            }
            for (id, old) in previous.data.scopes.borrow().iter() {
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

    pub(crate) fn authority_for(
        &self,
        scope: ScopeId,
        catalog: ScopeId,
        identity: &Identity,
    ) -> Result<ScopeAuthority> {
        if !self.data.scopes.borrow().contains_key(&scope) {
            let devices = self.data.current(catalog)?.devices;
            let grant = self.first_scope(scope, devices)?;
            let mut updated = self.data.scopes.borrow().clone();
            updated.insert(scope, grant);
            self.persist(&updated)?;
            self.data.scopes.replace(updated);
        }
        let scopes = self.data.scopes.borrow();
        Ok(self.data.scope_authority(&scopes[&scope], identity)?)
    }

    pub(crate) fn roster_stamp(&self, scope: ScopeId) -> Result<siphon_store::ChunkId> {
        self.data
            .scopes
            .borrow()
            .get(&scope)
            .and_then(|grant| grant.rosters.last())
            .map(|roster| siphon_store::ChunkId::of(roster.as_bytes()))
            .ok_or(Error::MissingScopeRoster)
    }

    pub(crate) fn signed_roster_on_disk(&self, scope: ScopeId) -> Result<DeviceRoster> {
        let scopes = public_grant_scopes(&self.directory, &self.data.authority)?;
        let roster = current_roster(scopes.get(&scope).ok_or(Error::MissingScopeRoster)?)?;
        let mut verifier = PersonalVerifier::new(self.data.authority);
        verifier.install_roster(self.data.current(scope)?)?;
        verifier.install_roster(roster.clone())?;
        Ok(roster)
    }

    fn first_scope(
        &self,
        id: ScopeId,
        devices: BTreeMap<DeviceId, RosterDevice>,
    ) -> Result<ScopeGrant> {
        let owner = self.data.owner.as_ref().ok_or(Error::MissingScopeRoster)?;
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

    pub(crate) fn add(&self, request: &DeviceRequest, catalog: ScopeId) -> Result<()> {
        let owner = self
            .data
            .owner
            .as_ref()
            .ok_or(Error::MembershipAuthorityRequired)?;
        request.verify()?;
        let current = self.data.current(catalog)?;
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
        self.data
            .owner
            .as_ref()
            .ok_or(Error::MembershipAuthorityRequired)?;
        if device == local {
            return Err(Error::InvalidEnrollment(
                "the authority device cannot revoke itself",
            ));
        }
        {
            let scopes = self.data.scopes.borrow();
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
            .data
            .owner
            .as_ref()
            .ok_or(Error::MembershipAuthorityRequired)?;
        let mut updated = self.data.scopes.borrow().clone();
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
            let mut verifier = PersonalVerifier::new(self.data.authority);
            for roster in rosters {
                verifier.install_roster(roster)?;
            }
            verifier.install_roster(next.clone())?;
            grant.append(&next)?;
        }
        self.persist(&updated)?;
        self.data.scopes.replace(updated);
        Ok(())
    }

    pub(crate) fn export(&self, device: DeviceId, catalog: ScopeId) -> Result<DeviceGrant> {
        let owner = self
            .data
            .owner
            .as_ref()
            .ok_or(Error::MembershipAuthorityRequired)?;
        let scopes = self.data.scopes.borrow();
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
            authority: self.data.authority_id(),
            scopes: bundle,
        })
    }

    fn persist(&self, scopes: &BTreeMap<ScopeId, ScopeGrant>) -> Result<()> {
        let grant = DeviceGrant {
            authority: self.data.authority_id(),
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
