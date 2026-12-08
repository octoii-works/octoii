//! Locally authoritative native volume enrollment and signed roster transitions.

use super::*;

use ed25519_dalek::{Signature, Signer};
use octoii_core::HostId;
use octoii_e2ee::{KeyError, PersonalVerifier, RosterDevice, ScopeKey, ScopeKeyMode};

pub struct NativeEnrollment {
    directory: PathBuf,
    authority: SigningKey,
    device: DeviceId,
    signer: Zeroizing<[u8; 32]>,
    recipient: XWingSecretKey,
    root: MasterRootKey,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RosterRotation {
    pub volume: [u8; 16],
    pub revoked: HostId,
    predecessor: [u8; 32],
    pub successor: Vec<u8>,
    envelopes: Vec<Vec<u8>>,
    signature: [[u8; 32]; 2],
}

impl RosterRotation {
    fn digest(&self) -> Result<Vec<u8>> {
        let mut message = b"octoii/v1/pending-volume-roster\0".to_vec();
        serde_json::to_writer(
            &mut message,
            &(
                self.volume,
                self.revoked,
                self.predecessor,
                &self.successor,
                &self.envelopes,
            ),
        )
        .map_err(io::Error::other)?;
        Ok(message)
    }

    pub fn other_envelopes(&self) -> usize {
        self.envelopes.len().saturating_sub(1)
    }
}

impl NativeEnrollment {
    pub(super) fn open(profile: &LocalProfile, directory: &Path) -> Result<Self> {
        let enrollment = Self {
            directory: directory.to_owned(),
            authority: profile.authority.clone(),
            device: profile.device_id(),
            signer: Zeroizing::new(profile.identity.to_bytes()),
            recipient: XWingSecretKey::from_seed(xwing_seed(&profile.recipient))
                .map_err(io::Error::other)?,
            root: MasterRootKey(profile.root.0),
        };
        enrollment.grants()?;
        Ok(enrollment)
    }

    fn grants(&self) -> Result<BTreeMap<ScopeId, VolumeGrant>> {
        let mut volumes = BTreeMap::new();
        let verifier = self.authority.verifying_key();
        if let Some(grants) = read_grants(&self.directory)? {
            if grants.authority != hex::encode(verifier.to_bytes()) {
                return Err(invalid("volume grants belong to another authority"));
            }
            let mut verifier = PersonalVerifier::new(verifier);
            for grant in grants.scopes {
                let mut scope = None;
                for encoded in &grant.rosters {
                    let roster = decode_roster(encoded)?;
                    if scope.is_some_and(|previous| previous != roster.scope_id) {
                        return Err(invalid("roster chain spans multiple volumes"));
                    }
                    scope = Some(roster.scope_id);
                    verifier.install_roster(roster).map_err(io::Error::other)?;
                }
                let scope = scope.ok_or_else(|| invalid("empty volume roster chain"))?;
                if volumes.insert(scope, grant).is_some() {
                    return Err(invalid("duplicate volume grant"));
                }
            }
        }
        Ok(volumes)
    }

    pub fn credentials(&self, volume: [u8; 16]) -> Result<ProcVolumeCredentials> {
        let scope = ScopeId(volume);
        let mut volumes = self.grants()?;
        if let std::collections::btree_map::Entry::Vacant(entry) = volumes.entry(scope) {
            let public = self.recipient.public_key();
            let mut roster = DeviceRoster::new(scope, 0, 0, ScopeKeyMode::Enveloped);
            roster.devices.insert(
                self.device,
                RosterDevice {
                    agreement_key: public.clone(),
                    permissions: [
                        Permission::Read,
                        Permission::Write,
                        Permission::AcquireLease,
                        Permission::Admin,
                    ]
                    .into(),
                },
            );
            roster.sign(&self.authority).map_err(io::Error::other)?;
            let envelope = KeyEnvelope::seal(
                scope,
                0,
                &self.root.derive_scope_key(scope, 0),
                &public,
                &self.authority,
                &mut OsRng,
            )
            .map_err(io::Error::other)?;
            entry.insert(VolumeGrant {
                rosters: vec![hex::encode(roster.encode().map_err(io::Error::other)?)],
                envelopes: vec![hex::encode(envelope.encode())],
            });
            publish_grants(&self.directory, &self.authority, &volumes)?;
        }
        self.credentials_from(scope, &volumes[&scope])
    }

    pub fn existing_credentials(&self, volume: [u8; 16]) -> Result<Option<ProcVolumeCredentials>> {
        let scope = ScopeId(volume);
        self.grants()?
            .get(&scope)
            .map(|grant| self.credentials_from(scope, grant))
            .transpose()
    }

    pub fn prepare_revoke(
        &self,
        volume: [u8; 16],
        revoked: HostId,
    ) -> Result<Option<RosterRotation>> {
        let scope = ScopeId(volume);
        let volumes = self.grants()?;
        let Some(grant) = volumes.get(&scope) else {
            return Ok(None);
        };
        let mut roster = tip(grant)?;
        let device = DeviceId::from_ed25519_bytes(revoked.0);
        let Some(revoked_member) = roster.devices.get(&device) else {
            return Ok(None);
        };
        if roster.key_mode != ScopeKeyMode::Enveloped
            || self.device == device
            || !roster
                .devices
                .get(&self.device)
                .is_some_and(|member| member.permissions.contains(&Permission::Admin))
        {
            return Err(invalid("local device cannot rotate the enrolled roster"));
        }
        if roster.devices.iter().any(|(id, member)| {
            *id != device
                && member.permissions.contains(&Permission::Read)
                && member.agreement_key == revoked_member.agreement_key
        }) {
            return Err(invalid(
                "revoked device shares its agreement key with a remaining reader",
            ));
        }
        self.credentials_from(scope, grant)?;
        let predecessor = roster.id().map_err(io::Error::other)?;
        roster.devices.remove(&device);
        roster.revision = roster
            .revision
            .checked_add(1)
            .ok_or_else(|| invalid("roster revision exhausted"))?;
        roster.key_epoch = roster
            .key_epoch
            .checked_add(1)
            .ok_or_else(|| invalid("roster key epoch exhausted"))?;
        roster.prev_roster_id = Some(predecessor);
        roster.sign(&self.authority).map_err(io::Error::other)?;
        let mut random = Zeroizing::new([0; 32]);
        OsRng
            .try_fill_bytes(&mut *random)
            .map_err(io::Error::other)?;
        let scope_key = ScopeKey(*random);
        let mut envelopes = Vec::new();
        for member in roster
            .devices
            .values()
            .filter(|member| member.permissions.contains(&Permission::Read))
        {
            let envelope = KeyEnvelope::seal(
                scope,
                roster.key_epoch,
                &scope_key,
                &member.agreement_key,
                &self.authority,
                &mut OsRng,
            )
            .map_err(io::Error::other)?;
            envelopes.push(envelope.encode().to_vec());
        }
        let mut rotation = RosterRotation {
            volume,
            revoked,
            predecessor: predecessor.0,
            successor: roster.encode().map_err(io::Error::other)?,
            envelopes,
            signature: [[0; 32]; 2],
        };
        let signature = self.authority.sign(&rotation.digest()?).to_bytes();
        rotation
            .signature
            .as_flattened_mut()
            .copy_from_slice(&signature);
        Ok(Some(rotation))
    }

    pub fn verify_pending(&self, rotation: &RosterRotation) -> Result<()> {
        self.authority
            .verifying_key()
            .verify_strict(
                &rotation.digest()?,
                &Signature::from_slice(rotation.signature.as_flattened())
                    .map_err(io::Error::other)?,
            )
            .map_err(io::Error::other)
    }

    pub fn successor_credentials(
        &self,
        rotation: &RosterRotation,
    ) -> Result<ProcVolumeCredentials> {
        let scope = ScopeId(rotation.volume);
        let mut volumes = self.grants()?;
        let grant = volumes
            .get_mut(&scope)
            .ok_or_else(|| invalid("pending rotation has no enrollment"))?;
        self.apply_rotation(grant, rotation)?;
        self.credentials_from(scope, grant)
    }

    pub fn complete_rotation(&self, rotation: &RosterRotation) -> Result<()> {
        let scope = ScopeId(rotation.volume);
        let mut volumes = self.grants()?;
        let grant = volumes
            .get_mut(&scope)
            .ok_or_else(|| invalid("pending rotation has no enrollment"))?;
        if self.apply_rotation(grant, rotation)? {
            self.credentials_from(scope, grant)?;
            publish_grants(&self.directory, &self.authority, &volumes)?;
        }
        Ok(())
    }

    fn apply_rotation(&self, grant: &mut VolumeGrant, rotation: &RosterRotation) -> Result<bool> {
        self.verify_pending(rotation)?;
        let roster = DeviceRoster::decode(&rotation.successor).map_err(io::Error::other)?;
        let current = tip(grant)?;
        let current_id = current.id().map_err(io::Error::other)?;
        if roster.id().map_err(io::Error::other)? == current_id {
            if rotation
                .envelopes
                .iter()
                .any(|wire| !grant.envelopes.contains(&hex::encode(wire)))
            {
                return Err(invalid(
                    "completed roster is missing its successor envelopes",
                ));
            }
            return Ok(false);
        }
        if current_id.0 != rotation.predecessor
            || roster.scope_id != ScopeId(rotation.volume)
            || roster.prev_roster_id != Some(current_id)
            || current.revision.checked_add(1) != Some(roster.revision)
            || current.key_epoch.checked_add(1) != Some(roster.key_epoch)
            || roster.key_mode != current.key_mode
        {
            return Err(invalid(
                "pending roster does not follow the local enrollment",
            ));
        }
        let mut retained = current.devices;
        if retained
            .remove(&DeviceId::from_ed25519_bytes(rotation.revoked.0))
            .is_none()
            || retained != roster.devices
        {
            return Err(invalid(
                "pending roster does not remove exactly the revoked Host",
            ));
        }
        let mut verifier = PersonalVerifier::new(self.authority.verifying_key());
        for encoded in &grant.rosters {
            verifier
                .install_roster(decode_roster(encoded)?)
                .map_err(io::Error::other)?;
        }
        verifier.install_roster(roster).map_err(io::Error::other)?;
        grant.rosters.push(hex::encode(&rotation.successor));
        grant
            .envelopes
            .extend(rotation.envelopes.iter().map(hex::encode));
        Ok(true)
    }

    fn credentials_from(
        &self,
        scope: ScopeId,
        grant: &VolumeGrant,
    ) -> Result<ProcVolumeCredentials> {
        let roster = tip(grant)?;
        let agreement = self.recipient.public_key();
        if roster.scope_id != scope
            || !roster.devices.get(&self.device).is_some_and(|member| {
                member.agreement_key == agreement
                    && member.permissions.contains(&Permission::Read)
                    && member.permissions.contains(&Permission::Write)
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "device is not a volume writer",
            ));
        }
        let authority = self.authority.verifying_key();
        let mut envelopes = BTreeMap::new();
        for value in &grant.envelopes {
            let bytes = hex::decode(value).map_err(io::Error::other)?;
            let candidate = KeyEnvelope::decode(&bytes).map_err(io::Error::other)?;
            if candidate.scope_id != scope || candidate.key_epoch > roster.key_epoch {
                return Err(invalid("envelope outside its volume or trusted epoch"));
            }
            match candidate.open(&self.recipient, &authority) {
                Ok(_) => {
                    if envelopes.insert(candidate.key_epoch, bytes).is_some() {
                        return Err(invalid("multiple envelopes for one device and epoch"));
                    }
                }
                Err(KeyError::RecipientMismatch) => {}
                Err(error) => return Err(io::Error::other(error)),
            }
        }
        if !envelopes.contains_key(&roster.key_epoch) {
            return Err(invalid("missing current volume envelope"));
        }
        Ok(ProcVolumeCredentials {
            volume: scope.0,
            authority: authority.to_bytes(),
            device: self.device.to_ed25519_bytes(),
            trusted_roster: roster.id().map_err(io::Error::other)?.0,
            rosters: grant
                .rosters
                .iter()
                .map(hex::decode)
                .collect::<std::result::Result<_, _>>()
                .map_err(io::Error::other)?,
            envelopes: envelopes.into_values().collect(),
            recipient_seed: Zeroizing::new(*xwing_seed(&self.recipient)),
            signer: self.signer.clone(),
        })
    }
}

fn tip(grant: &VolumeGrant) -> Result<DeviceRoster> {
    decode_roster(
        grant
            .rosters
            .last()
            .ok_or_else(|| invalid("empty volume roster chain"))?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pending_rotation_binds_exact_host_and_can_finalize_twice() {
        let root = tempfile::tempdir().unwrap();
        let credentials = std::sync::Arc::new(crate::profile::MemoryCredentialStore::default());
        let issuer = LocalProfile::init(&root.path().join("issuer"), credentials.clone())
            .await
            .unwrap();
        let revoked = LocalProfile::init(&root.path().join("revoked"), credentials)
            .await
            .unwrap();
        let directory = root.path().join("membership");
        create_private_directory(&directory).unwrap();
        let volume = [91; 16];
        let scope = ScopeId(volume);
        let mut roster = DeviceRoster::new(scope, 0, 0, ScopeKeyMode::Enveloped);
        for (profile, permissions) in [
            (
                &issuer,
                [
                    Permission::Read,
                    Permission::Write,
                    Permission::AcquireLease,
                    Permission::Admin,
                ]
                .into(),
            ),
            (&revoked, [Permission::Read].into()),
        ] {
            roster.devices.insert(
                profile.device_id(),
                RosterDevice {
                    agreement_key: profile.recipient.public_key(),
                    permissions,
                },
            );
        }
        roster.sign(&issuer.authority).unwrap();
        let first = KeyEnvelope::seal(
            scope,
            0,
            &ScopeKey([92; 32]),
            &issuer.recipient.public_key(),
            &issuer.authority,
            &mut OsRng,
        )
        .unwrap();
        publish_grants(
            &directory,
            &issuer.authority,
            &BTreeMap::from([(
                scope,
                VolumeGrant {
                    rosters: vec![hex::encode(roster.encode().unwrap())],
                    envelopes: vec![hex::encode(first.encode())],
                },
            )]),
        )
        .unwrap();
        let enrollment = issuer.proc_native_enrollment(&directory).unwrap();
        let before = enrollment.credentials(volume).unwrap();
        let rotation = enrollment
            .prepare_revoke(volume, revoked.host_id())
            .unwrap()
            .unwrap();
        let mut edited = rotation.clone();
        edited.revoked = issuer.host_id();
        assert!(enrollment.successor_credentials(&edited).is_err());
        let staged = enrollment.successor_credentials(&rotation).unwrap();
        assert_eq!(
            before.trusted_roster,
            enrollment.credentials(volume).unwrap().trusted_roster
        );
        assert_eq!(staged.envelopes[0], before.envelopes[0]);
        assert_eq!(staged.envelopes.len(), 2);
        enrollment.complete_rotation(&rotation).unwrap();
        enrollment.complete_rotation(&rotation).unwrap();
        let after = enrollment.credentials(volume).unwrap();
        assert_eq!(after.trusted_roster, staged.trusted_roster);
        let next = DeviceRoster::decode(after.rosters.last().unwrap()).unwrap();
        assert_eq!(next.key_epoch, 1);
        assert_eq!(next.prev_roster_id, Some(roster.id().unwrap()));
        assert_eq!(next.devices.len(), 1);
        assert!(next.devices.contains_key(&issuer.device_id()));

        roster
            .devices
            .get_mut(&revoked.device_id())
            .unwrap()
            .agreement_key = issuer.recipient.public_key();
        roster.sign(&issuer.authority).unwrap();
        publish_grants(
            &directory,
            &issuer.authority,
            &BTreeMap::from([(
                scope,
                VolumeGrant {
                    rosters: vec![hex::encode(roster.encode().unwrap())],
                    envelopes: vec![hex::encode(first.encode())],
                },
            )]),
        )
        .unwrap();
        assert!(
            enrollment
                .prepare_revoke(volume, revoked.host_id())
                .is_err()
        );
    }
}
