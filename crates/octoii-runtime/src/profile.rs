//! Host identity and authenticated volume grants for the resident and embedded runtimes.
use std::{
    cell::RefCell,
    collections::{BTreeMap, btree_map::Entry},
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

use ed25519_dalek::SigningKey;
use octoii_e2ee::{
    DeviceId, DeviceRoster, KeyEnvelope, KeyError, MasterRootKey, Permission, PersonalVerifier,
    RosterDevice, ScopeId, ScopeKeyMode,
};
use rand::{RngCore as _, rngs::OsRng};
use serde::{Deserialize, Serialize};
use x25519_dalek::{PublicKey, StaticSecret};
use zeroize::Zeroizing;

use crate::{HostClock, Result};

#[cfg(unix)]
mod credentials;
mod keys;
#[cfg(unix)]
pub use credentials::{CredentialKey, load_credential, persist_credential};
pub use keys::{
    ProfileRootStore, install_profile_root_store, persist_profile_key, read_profile_key,
};

pub const IDENTITY_FILE: &str = "identity";
pub const AUTHORITY_FILE: &str = "authority";

#[derive(Debug)]
pub struct UninitializedProfile;

impl std::fmt::Display for UninitializedProfile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("initialize a local profile with octoii init")
    }
}

impl std::error::Error for UninitializedProfile {}

#[cfg(unix)]
mod exec_grants;
#[cfg(unix)]
mod exec_replica;
#[cfg(unix)]
pub use exec_grants::{ExecPeerGrant, ExecPeerGrants, VerifiedExecPeer};
#[cfg(unix)]
pub use exec_replica::ExecReplicaGrant;

const MEMBERSHIP: &str = "membership.json";

pub struct LocalProfile {
    directory: PathBuf,
    identity: SigningKey,
    recipient: StaticSecret,
    authority: SigningKey,
    root: MasterRootKey,
    clock: HostClock,
}

pub struct ProcVolumeCredentials {
    pub volume: [u8; 16],
    pub authority: [u8; 32],
    pub device: [u8; 32],
    pub trusted_roster: [u8; 32],
    pub rosters: Vec<Vec<u8>>,
    pub envelopes: Vec<Vec<u8>>,
    pub recipient_secret: Zeroizing<[u8; 32]>,
    pub signer: Zeroizing<[u8; 32]>,
}

impl ProcVolumeCredentials {
    pub fn inbox_signers(&self) -> Result<Vec<[u8; 32]>> {
        let wire = self
            .rosters
            .last()
            .ok_or_else(|| invalid("missing current volume roster"))?;
        let roster = DeviceRoster::decode(wire).map_err(io::Error::other)?;
        Ok(roster
            .devices
            .into_iter()
            .filter_map(|(id, member)| {
                (member.permissions.contains(&Permission::Read)
                    && member.permissions.contains(&Permission::Write))
                .then_some(id.0)
            })
            .collect())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct VolumeGrants {
    authority: String,
    scopes: Vec<VolumeGrant>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct VolumeGrant {
    rosters: Vec<String>,
    envelopes: Vec<String>,
}

impl LocalProfile {
    pub async fn init(directory: &Path) -> Result<Self> {
        create_private_directory(directory)?;
        for slot in [IDENTITY_FILE, AUTHORITY_FILE] {
            let mut key = Zeroizing::new([0u8; 64]);
            OsRng.fill_bytes(key.as_mut());
            persist_profile_key(directory, slot, key.as_ref())?;
        }
        Self::open(directory).await
    }

    pub async fn open(directory: &Path) -> Result<Self> {
        let directory = directory.canonicalize()?;
        let [identity, secret] = read_pair(&directory, IDENTITY_FILE)?;
        let [authority, root] = read_pair(&directory, AUTHORITY_FILE)?;
        Ok(Self {
            directory,
            identity: SigningKey::from_bytes(&identity),
            recipient: StaticSecret::from(secret),
            authority: SigningKey::from_bytes(&authority),
            root: MasterRootKey(root),
            clock: HostClock::new(),
        })
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn host_id(&self) -> octoii_core::HostId {
        octoii_core::HostId::from_verifying_key(&self.identity.verifying_key())
    }

    pub fn device_id(&self) -> DeviceId {
        DeviceId(self.identity.verifying_key().to_bytes())
    }

    pub fn authority_id(&self) -> DeviceId {
        DeviceId(self.authority.verifying_key().to_bytes())
    }

    pub fn clock(&self) -> HostClock {
        self.clock
    }

    #[cfg(unix)]
    pub fn desktop_read_issuer(
        &self,
        recipient: [u8; 32],
    ) -> impl Fn(&ProcVolumeCredentials) -> Result<octoii_client::scoped_reader::ReadGrant> + use<>
    {
        let authority = self.authority.clone();
        let recipient = PublicKey::from(&StaticSecret::from(recipient));
        move |writer| {
            use octoii_client::scoped_reader::ReadGrant;
            let writer_secret = StaticSecret::from(*writer.recipient_secret);
            let delegates = writer
                .envelopes
                .iter()
                .map(|wire| {
                    let envelope = KeyEnvelope::decode(wire).map_err(io::Error::other)?;
                    let key = envelope
                        .open(&writer_secret, &authority.verifying_key())
                        .map_err(io::Error::other)?;
                    let delegation = KeyEnvelope::seal(
                        envelope.scope_id,
                        envelope.key_epoch,
                        &key,
                        &recipient,
                        &authority,
                        &mut OsRng,
                    )
                    .map_err(io::Error::other)?;
                    Ok(delegation.encode().to_vec())
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(ReadGrant {
                authority: writer.authority,
                volume: writer.volume,
                trusted_roster: writer.trusted_roster,
                rosters: writer.rosters.clone(),
                envelopes: delegates,
            })
        }
    }

    pub fn proc_native_enrollment(
        &self,
        directory: &Path,
    ) -> Result<impl Fn([u8; 16]) -> Result<ProcVolumeCredentials> + use<>> {
        let directory = directory.to_owned();
        let authority = self.authority.clone();
        let device = self.device_id();
        let signer = Zeroizing::new(self.identity.to_bytes());
        let recipient = self.recipient.clone();
        let root = MasterRootKey(self.root.0);
        let mut volumes = BTreeMap::new();
        let mut verifier = PersonalVerifier::new(authority.verifying_key());
        if let Some(grants) = read_grants(&directory)? {
            if grants.authority != hex::encode(self.authority_id().0) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "volume grants belong to another authority",
                ));
            }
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
        let volumes = RefCell::new(volumes);
        Ok(move |volume| {
            let scope = ScopeId(volume);
            let mut volumes = volumes.borrow_mut();
            if let Entry::Vacant(entry) = volumes.entry(scope) {
                let public = PublicKey::from(&recipient);
                let mut roster = DeviceRoster::new(scope, 0, 0, ScopeKeyMode::Enveloped);
                roster.devices.insert(
                    device,
                    RosterDevice {
                        agreement_key: public.to_bytes(),
                        permissions: [
                            Permission::Read,
                            Permission::Write,
                            Permission::AcquireLease,
                            Permission::Admin,
                        ]
                        .into(),
                    },
                );
                roster.sign(&authority).map_err(io::Error::other)?;
                let envelope = KeyEnvelope::seal(
                    scope,
                    0,
                    &root.derive_scope_key(scope, 0),
                    &public,
                    &authority,
                    &mut OsRng,
                )
                .map_err(io::Error::other)?;
                let grant = VolumeGrant {
                    rosters: vec![hex::encode(roster.encode().map_err(io::Error::other)?)],
                    envelopes: vec![hex::encode(envelope.encode())],
                };
                entry.insert(grant);
                if let Err(error) = publish_grants(&directory, &authority, &volumes) {
                    volumes.remove(&scope);
                    return Err(error);
                }
            }
            let grant = &volumes[&scope];
            let roster = decode_roster(
                grant
                    .rosters
                    .last()
                    .ok_or_else(|| invalid("empty volume roster chain"))?,
            )?;
            let agreement = PublicKey::from(&recipient).to_bytes();
            if !roster.devices.get(&device).is_some_and(|member| {
                member.agreement_key == agreement
                    && member.permissions.contains(&Permission::Read)
                    && member.permissions.contains(&Permission::Write)
            }) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "device is not a volume writer",
                ));
            }
            let mut envelopes = BTreeMap::new();
            for value in &grant.envelopes {
                let bytes = hex::decode(value).map_err(io::Error::other)?;
                let candidate = KeyEnvelope::decode(&bytes).map_err(io::Error::other)?;
                if candidate.scope_id != scope || candidate.key_epoch > roster.key_epoch {
                    return Err(invalid("envelope outside its volume or trusted epoch"));
                }
                match candidate.open(&recipient, &authority.verifying_key()) {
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
            let rosters = grant
                .rosters
                .iter()
                .map(hex::decode)
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(io::Error::other)?;
            Ok(ProcVolumeCredentials {
                volume: scope.0,
                authority: authority.verifying_key().to_bytes(),
                device: device.0,
                trusted_roster: roster.id().map_err(io::Error::other)?.0,
                rosters,
                envelopes: envelopes.into_values().collect(),
                recipient_secret: Zeroizing::new(recipient.to_bytes()),
                signer: signer.clone(),
            })
        })
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn decode_roster(encoded: &str) -> Result<DeviceRoster> {
    let bytes = hex::decode(encoded).map_err(io::Error::other)?;
    DeviceRoster::decode(&bytes).map_err(io::Error::other)
}

fn read_pair(directory: &Path, slot: &str) -> Result<[[u8; 32]; 2]> {
    let metadata = directory.join(slot).symlink_metadata()?;
    if !metadata.is_file() {
        return Err(invalid("profile key must be a regular file"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "profile keys must be private",
            ));
        }
    }
    let material = Zeroizing::new(read_profile_key(directory, slot)?);
    let ([left, right], []) = material.as_chunks::<32>() else {
        return Err(invalid("invalid profile key material"));
    };
    Ok([*left, *right])
}

fn read_grants(directory: &Path) -> Result<Option<VolumeGrants>> {
    match File::open(directory.join(MEMBERSHIP)) {
        Ok(file) => serde_json::from_reader(file)
            .map(Some)
            .map_err(io::Error::other),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn publish_grants(
    directory: &Path,
    signer: &SigningKey,
    volumes: &BTreeMap<ScopeId, VolumeGrant>,
) -> Result<()> {
    #[derive(Serialize)]
    struct GrantSet<'a> {
        authority: String,
        scopes: Vec<&'a VolumeGrant>,
    }
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer(
        &mut file,
        &GrantSet {
            authority: hex::encode(signer.verifying_key().to_bytes()),
            scopes: volumes.values().collect(),
        },
    )
    .map_err(io::Error::other)?;
    file.as_file().sync_all()?;
    file.persist(directory.join(MEMBERSHIP))
        .map_err(|error| error.error)?;
    File::open(directory)?.sync_all()
}

fn create_private_directory(directory: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(directory)?;
    let metadata = directory.symlink_metadata()?;
    if !metadata.is_dir() {
        return Err(invalid("profile path is not a real directory"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o022 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "profile directory may only be writable by its owner",
            ));
        }
    }
    Ok(())
}
