//! Host identity and authenticated volume grants for the resident and embedded runtimes.
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use ed25519_dalek::{Signature, Signer as _, SigningKey, VerifyingKey};
use octoii_core::secrets::Redacted;
use octoii_e2ee::{
    DeviceId, DeviceRoster, KeyEnvelope, MasterRootKey, Permission, ScopeId, XWingPublicKey,
    XWingSecretKey,
};
use rand::{RngCore as _, rngs::OsRng};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::{HostClock, Result};

mod credentials;
#[cfg(any(
    test,
    feature = "test-support",
    target_os = "linux",
    all(target_os = "macos", feature = "os-keychain")
))]
mod keys;
mod volume_roster;
#[cfg(any(test, feature = "test-support"))]
pub use credentials::MemoryCredentialStore;
pub use credentials::{CredentialKey, CredentialStore};
pub use volume_roster::{NativeEnrollment, RosterRotation};
#[cfg(all(target_os = "macos", feature = "os-keychain"))]
pub mod keychain;
#[cfg(target_os = "linux")]
pub mod linux;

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

const IDENTITY_VERSION: u8 = 1;
const IDENTITY_HEADER: [u8; 3] = [b'O', b'I', IDENTITY_VERSION];
const IDENTITY_PAYLOAD_LEN: usize = 32 + XWingSecretKey::SEED_LEN + XWingPublicKey::ENCODED_LEN;
const MEMBERSHIP: &str = "membership.json";

pub struct LocalProfile {
    directory: PathBuf,
    credentials: Arc<dyn CredentialStore>,
    identity: SigningKey,
    recipient: XWingSecretKey,
    authority: SigningKey,
    root: MasterRootKey,
    clock: HostClock,
}

/// Local operator signing capability. The authority seed remains private.
pub struct ProfileAuthority(SigningKey);

impl ProfileAuthority {
    pub fn verifying_key(&self) -> VerifyingKey {
        self.0.verifying_key()
    }

    pub fn sign_roster(&self, roster: &mut DeviceRoster) -> Result<()> {
        roster.sign(&self.0).map_err(io::Error::other)
    }

    pub fn sign(&self, bytes: &[u8]) -> Signature {
        self.0.sign(bytes)
    }
}

pub struct ProcVolumeCredentials {
    pub volume: [u8; 16],
    pub authority: [u8; 32],
    pub device: [u8; 32],
    pub trusted_roster: [u8; 32],
    pub rosters: Vec<Vec<u8>>,
    pub envelopes: Vec<Vec<u8>>,
    pub recipient_seed: Zeroizing<[u8; 32]>,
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
                .then_some(id.to_ed25519_bytes())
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
    pub async fn init(directory: &Path, credentials: Arc<dyn CredentialStore>) -> Result<Self> {
        create_private_directory(directory)?;
        let directory = directory.canonicalize()?;
        match read_identity(credentials.as_ref(), &directory) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let identity = SigningKey::generate(&mut OsRng);
                let recipient = XWingSecretKey::generate(&mut OsRng).map_err(io::Error::other)?;
                let public = recipient.public_key();
                let mut record = Vec::with_capacity(IDENTITY_HEADER.len() + IDENTITY_PAYLOAD_LEN);
                record.extend_from_slice(&IDENTITY_HEADER);
                record.extend_from_slice(identity.as_bytes());
                record.extend_from_slice(recipient.as_seed());
                record.extend_from_slice(public.as_bytes());
                credentials.store(CredentialKey::identity(&directory), &Redacted::new(record))?;
                read_identity(credentials.as_ref(), &directory)?;
            }
            Err(error) => return Err(error),
        }
        let mut key = vec![0u8; 64];
        OsRng.fill_bytes(&mut key);
        credentials.store(CredentialKey::authority(&directory), &Redacted::new(key))?;
        Self::open(&directory, credentials).await
    }

    pub async fn open(directory: &Path, credentials: Arc<dyn CredentialStore>) -> Result<Self> {
        let directory = directory.canonicalize()?;
        let (identity, recipient) = read_identity(credentials.as_ref(), &directory)?;
        let authority = load_required(credentials.as_ref(), CredentialKey::authority(&directory))?;
        let (authority, root) = authority.with(|secret| {
            let ([authority, root], []) = secret.as_chunks::<32>() else {
                return Err(invalid("invalid profile key material"));
            };
            Ok((SigningKey::from_bytes(authority), MasterRootKey(*root)))
        })?;
        Ok(Self {
            directory,
            credentials,
            identity,
            recipient,
            authority,
            root,
            clock: HostClock::new(),
        })
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn credential_store(&self) -> Arc<dyn CredentialStore> {
        Arc::clone(&self.credentials)
    }

    pub fn device_signer(&self) -> SigningKey {
        self.identity.clone()
    }

    pub fn signing_authority(&self) -> ProfileAuthority {
        ProfileAuthority(self.authority.clone())
    }

    pub fn agreement_key(&self) -> XWingPublicKey {
        self.recipient.public_key()
    }

    pub fn volume_recipient(&self) -> &XWingSecretKey {
        &self.recipient
    }

    pub fn host_id(&self) -> octoii_core::HostId {
        octoii_core::HostId::from_verifying_key(&self.identity.verifying_key())
    }

    pub fn sign_host_contact(
        &self,
        profile: octoii_core::HostProfile,
        endpoints: Vec<octoii_core::EndpointCandidate>,
        pinned_endpoint: Option<String>,
        allow_relay: bool,
        issued_ms: u64,
    ) -> Result<octoii_core::HostContact> {
        octoii_core::HostContact::sign(
            profile,
            endpoints,
            pinned_endpoint,
            allow_relay,
            issued_ms,
            &self.identity,
        )
        .map_err(io::Error::other)
    }

    pub fn device_id(&self) -> DeviceId {
        DeviceId::from_ed25519_key(&self.identity.verifying_key())
    }

    pub fn authority_id(&self) -> DeviceId {
        DeviceId::from_ed25519_key(&self.authority.verifying_key())
    }

    pub fn clock(&self) -> HostClock {
        self.clock.clone()
    }

    #[cfg(unix)]
    pub fn scoped_read_issuer(
        &self,
        recipient: XWingPublicKey,
    ) -> impl Fn(&ProcVolumeCredentials) -> Result<octoii_storage::grant::ReadGrant> + use<> {
        let authority = self.authority.clone();
        move |writer| {
            use octoii_storage::grant::ReadGrant;
            let writer_secret =
                XWingSecretKey::from_seed(&writer.recipient_seed).map_err(io::Error::other)?;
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

    pub fn proc_native_enrollment(&self, directory: &Path) -> Result<NativeEnrollment> {
        NativeEnrollment::open(self, directory)
    }
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn decode_roster(encoded: &str) -> Result<DeviceRoster> {
    let bytes = hex::decode(encoded).map_err(io::Error::other)?;
    DeviceRoster::decode(&bytes).map_err(io::Error::other)
}

fn xwing_seed(recipient: &XWingSecretKey) -> &[u8; XWingSecretKey::SEED_LEN] {
    recipient.as_seed().try_into().expect("X-Wing seed width")
}

fn read_identity(
    credentials: &dyn CredentialStore,
    directory: &Path,
) -> Result<(SigningKey, XWingSecretKey)> {
    let material = load_required(credentials, CredentialKey::identity(directory))?;
    material.with(|material| {
        let invalid_identity = || invalid("invalid device identity record");
        let material = material
            .strip_prefix(&IDENTITY_HEADER)
            .filter(|payload| payload.len() == IDENTITY_PAYLOAD_LEN)
            .ok_or_else(invalid_identity)?;
        let (signer, material) = material
            .split_first_chunk::<32>()
            .ok_or_else(invalid_identity)?;
        let (seed, public) = material
            .split_first_chunk::<{ XWingSecretKey::SEED_LEN }>()
            .ok_or_else(invalid_identity)?;
        let recipient = XWingSecretKey::from_seed(seed).map_err(|_| invalid_identity())?;
        let public = XWingPublicKey::decode(public).map_err(|_| invalid_identity())?;
        if recipient.public_key() != public {
            return Err(invalid_identity());
        }
        Ok((SigningKey::from_bytes(signer), recipient))
    })
}

fn load_required(
    credentials: &dyn CredentialStore,
    key: CredentialKey<'_>,
) -> Result<Redacted<Vec<u8>>> {
    credentials
        .load(key)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "profile credential is missing"))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn profile_persists_a_fresh_xwing_seed_and_checks_the_public_key() {
        let directory = tempfile::tempdir().unwrap();
        let credentials: Arc<dyn CredentialStore> = Arc::new(MemoryCredentialStore::default());
        let a = LocalProfile::init(&directory.path().join("a"), credentials.clone())
            .await
            .unwrap();
        let b = LocalProfile::init(&directory.path().join("b"), credentials.clone())
            .await
            .unwrap();
        assert_ne!(a.recipient.public_key(), b.recipient.public_key());
        let reopened = LocalProfile::init(a.directory(), credentials.clone())
            .await
            .unwrap();
        assert_eq!(reopened.host_id(), a.host_id());
        assert_eq!(reopened.recipient.public_key(), a.recipient.public_key());

        let key = CredentialKey::identity(a.directory());
        let material = credentials.load(key).unwrap().unwrap();
        let mut tampered = material.with(|secret| secret.clone());
        let public = b.recipient.public_key();
        tampered[IDENTITY_HEADER.len() + 32 + XWingSecretKey::SEED_LEN..]
            .copy_from_slice(public.as_bytes());
        let tampered = Redacted::new(tampered);
        credentials.delete(key).unwrap();
        credentials.store(key, &tampered).unwrap();
        assert!(
            LocalProfile::open(a.directory(), credentials.clone())
                .await
                .is_err()
        );
        assert!(
            LocalProfile::init(a.directory(), credentials.clone())
                .await
                .is_err()
        );
        assert_eq!(credentials.load(key).unwrap(), Some(tampered));
    }

    #[tokio::test]
    async fn initialization_requires_the_exact_identity_header_version_and_length() {
        let directory = tempfile::tempdir().unwrap();
        let credentials: Arc<dyn CredentialStore> = Arc::new(MemoryCredentialStore::default());
        let profile = LocalProfile::init(&directory.path().join("profile"), credentials.clone())
            .await
            .unwrap();
        let key = CredentialKey::identity(profile.directory());
        let authority = CredentialKey::authority(profile.directory());
        let valid = credentials.load(key).unwrap().unwrap();
        let authority_before = credentials.load(authority).unwrap();
        valid.with(|record| {
            assert_eq!(&record[..3], b"OI\x01");
            assert_eq!(record.len(), IDENTITY_HEADER.len() + IDENTITY_PAYLOAD_LEN);
        });

        let corruptions: [fn(&mut Vec<u8>); 5] = [
            |record| record[0] = b'X',
            |record| record[2] = 0,
            |record| record[2] = 2,
            |record| {
                record.pop();
            },
            |record| record.push(0),
        ];
        for corrupt in corruptions {
            let malformed = valid.with(|record| {
                let mut record = record.clone();
                corrupt(&mut record);
                Redacted::new(record)
            });
            credentials.delete(key).unwrap();
            credentials.store(key, &malformed).unwrap();
            let error = LocalProfile::init(profile.directory(), credentials.clone())
                .await
                .err()
                .expect("malformed identity must fail initialization");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(credentials.load(key).unwrap(), Some(malformed));
            assert_eq!(credentials.load(authority).unwrap(), authority_before);
        }
    }

    #[tokio::test]
    async fn reopening_uses_only_the_injected_credential_custody() {
        let directory = tempfile::tempdir().unwrap();
        let credentials: Arc<dyn CredentialStore> = Arc::new(MemoryCredentialStore::default());
        let profile = LocalProfile::init(&directory.path().join("profile"), credentials.clone())
            .await
            .unwrap();
        let other: Arc<dyn CredentialStore> = Arc::new(MemoryCredentialStore::default());
        assert_eq!(
            LocalProfile::open(profile.directory(), other)
                .await
                .err()
                .unwrap()
                .kind(),
            io::ErrorKind::PermissionDenied,
        );
        assert_eq!(
            LocalProfile::open(profile.directory(), credentials)
                .await
                .unwrap()
                .host_id(),
            profile.host_id(),
        );
    }
}
