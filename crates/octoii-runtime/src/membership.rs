use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use ed25519_dalek::SigningKey;
use octoii_client::profile::{
    AUTHORITY_FILE, DeviceGrant, DeviceRequest, IDENTITY_FILE, Identity, MEMBERSHIP_FILE, Owner,
    ProfileMembership, ScopeAuthority, ScopeGrant, authority_key, pack_grant_scopes,
    persist_profile_key, personal_scopes, public_grant_scopes,
};
use rand::{RngCore, rngs::OsRng};
use siphon_store::{
    DeviceId, DeviceRoster, KeyEnvelope, Permission, PersonalVerifier, RosterDevice, ScopeId,
    ScopeKeyMode,
};
use x25519_dalek::{PublicKey, StaticSecret};

use crate::{Error, Result};

pub(crate) fn create_identity(directory: &Path) -> Result<Identity> {
    let signer = SigningKey::generate(&mut OsRng);
    let agreement = StaticSecret::random_from_rng(OsRng);
    persist_profile_key(
        directory,
        IDENTITY_FILE,
        [*signer.as_bytes(), agreement.to_bytes()].as_flattened(),
    )?;
    Ok(Identity::load(directory)?)
}

fn create_owner(directory: &Path) -> Result<Owner> {
    let signer = SigningKey::generate(&mut OsRng);
    let mut root = [0; 32];
    OsRng.fill_bytes(&mut root);
    persist_profile_key(
        directory,
        AUTHORITY_FILE,
        [*signer.as_bytes(), root].as_flattened(),
    )?;
    Ok(Owner::read(directory)?)
}

pub(crate) struct Membership {
    directory: PathBuf,
    device: DeviceId,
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
            device: identity.id(),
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
        for scope in personal_scopes(authority) {
            scopes.insert(scope, membership.first_scope(scope, devices.clone())?);
        }
        membership.persist(&scopes)?;
        Ok(())
    }

    pub(crate) fn load(directory: &Path, device: DeviceId) -> Result<Self> {
        Ok(Self {
            directory: directory.to_owned(),
            device,
            data: ProfileMembership::load(directory)?,
        })
    }

    /// Persist Agent-OS grants beside their pack so thread sync never advertises them.
    pub(crate) fn for_proc_pack(&self, directory: &Path) -> Result<Self> {
        let scopes = if directory.join(MEMBERSHIP_FILE).try_exists()? {
            pack_grant_scopes(directory, &self.data.authority)?
        } else {
            BTreeMap::new()
        };
        let owner = self
            .data
            .owner
            .as_ref()
            .map(|_| Owner::read(&self.directory))
            .transpose()?;
        Ok(Self {
            directory: directory.into(),
            device: self.device,
            data: ProfileMembership {
                authority: self.data.authority,
                owner,
                scopes: RefCell::new(scopes),
            },
        })
    }

    pub(crate) fn join(
        directory: &Path,
        identity: &Identity,
        grant: DeviceGrant,
        expected: DeviceId,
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
        let membership = Self {
            directory: directory.to_owned(),
            device: identity.id(),
            data: ProfileMembership {
                authority,
                owner: None,
                scopes: RefCell::new(grant.into_scopes()?),
            },
        };
        let scopes = membership.data.scopes.borrow();
        for grant in scopes.values() {
            membership.data.scope_authority(grant, identity)?;
        }
        if directory.join(MEMBERSHIP_FILE).try_exists()? {
            let previous = Self::load(directory, identity.id())?;
            if previous.data.authority != membership.data.authority {
                return Err(Error::InvalidEnrollment(
                    "the local profile already belongs to another authority",
                ));
            }
            for (id, old) in previous.data.scopes.borrow().iter() {
                let new = scopes.get(id).ok_or(Error::InvalidEnrollment(
                    "the grant rolls back a trusted roster history",
                ))?;
                validate_roster_extension(&old.rosters, new)?;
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
        self.open_scope(scope, identity, || Ok(self.data.current(catalog)?.devices))
    }

    pub(crate) fn open_scope(
        &self,
        scope: ScopeId,
        identity: &Identity,
        genesis_devices: impl FnOnce() -> Result<BTreeMap<DeviceId, RosterDevice>>,
    ) -> Result<ScopeAuthority> {
        if !self.data.scopes.borrow().contains_key(&scope) {
            let grant = self.first_scope(scope, genesis_devices()?)?;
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

    pub(crate) fn signed_roster_history_on_disk(
        &self,
        scope: ScopeId,
    ) -> Result<Vec<DeviceRoster>> {
        let trusted = self.data.scopes.borrow();
        let trusted = trusted.get(&scope).ok_or(Error::MissingScopeRoster)?;
        let on_disk = public_grant_scopes(&self.directory, &self.data.authority)?;
        let grant = on_disk.get(&scope).ok_or(Error::MissingScopeRoster)?;
        validate_roster_extension(&trusted.rosters, grant)?;
        let rosters = grant.rosters()?;
        let mut verifier = PersonalVerifier::new(self.data.authority);
        for roster in &rosters {
            verifier.install_roster(roster.clone())?;
        }
        Ok(rosters)
    }

    fn first_scope(
        &self,
        id: ScopeId,
        devices: BTreeMap<DeviceId, RosterDevice>,
    ) -> Result<ScopeGrant> {
        let owner = self.data.owner.as_ref().ok_or(Error::MissingScopeRoster)?;
        let mut roster = DeviceRoster::new(id, 0, 0, ScopeKeyMode::Enveloped);
        roster.devices = devices;
        roster.sign(&owner.signer)?;
        let mut grant = ScopeGrant {
            rosters: Vec::new(),
            envelopes: vec![local_envelope(owner, &roster, self.device)?],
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
            next.prev_roster_id = Some(previous.id()?);
            next.sign(&owner.signer)?;
            let mut verifier = PersonalVerifier::new(self.data.authority);
            if next.key_epoch != previous.key_epoch {
                grant
                    .envelopes
                    .push(local_envelope(owner, &next, self.device)?);
            }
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
            let epochs: BTreeSet<_> = rosters.iter().map(|roster| roster.key_epoch).collect();
            let envelopes = epochs
                .into_iter()
                .map(|epoch| seal_envelope(owner, latest.scope_id, epoch, recipient.agreement_key))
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

fn local_envelope(owner: &Owner, roster: &DeviceRoster, device: DeviceId) -> Result<String> {
    let recipient = roster
        .devices
        .get(&device)
        .ok_or(Error::DeviceNotAuthorized)?;
    seal_envelope(
        owner,
        roster.scope_id,
        roster.key_epoch,
        recipient.agreement_key,
    )
}

fn seal_envelope(
    owner: &Owner,
    scope: ScopeId,
    epoch: u32,
    agreement_key: [u8; 32],
) -> Result<String> {
    let key = owner.root.derive_scope_key(scope, epoch);
    let envelope = KeyEnvelope::seal(
        scope,
        epoch,
        &key,
        &PublicKey::from(agreement_key),
        &owner.signer,
        &mut OsRng,
    )?;
    Ok(hex::encode(envelope.encode()))
}

fn validate_roster_extension(trusted: &[String], grant: &ScopeGrant) -> Result<()> {
    if !grant.rosters.starts_with(trusted) {
        return Err(Error::InvalidEnrollment(
            "the grant rolls back a trusted roster history",
        ));
    }
    Ok(())
}
