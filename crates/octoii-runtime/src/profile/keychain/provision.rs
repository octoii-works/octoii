//! Local provisioning records shared as data between the CLI and resident.

use std::{
    io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use ed25519_dalek::{Signature, Signer as _, VerifyingKey};
use octoii_core::{HostId, secrets::Redacted};

use super::super::{CredentialKey, LocalProfile, create_private_directory, keys};

const IDENTITY_NAME: &str = "host-identity.v1";
const IDENTITY_DOMAIN: &[u8] = b"octoii/v1/local-host-identity\0";

/// Native clients own separate Keychain records with scoped bearer tokens.
#[derive(Clone, Copy)]
pub enum ClientKind {
    Cli,
}

impl ClientKind {
    pub fn slot(self, directory: &Path) -> CredentialKey<'_> {
        match self {
            Self::Cli => {
                CredentialKey::named(directory, "proc-client.v1").expect("fixed slot name")
            }
        }
    }
}

pub fn prepare_profile(directory: &Path) -> io::Result<PathBuf> {
    create_private_directory(directory)?;
    owned_profile(directory)
}

fn owned_profile(directory: &Path) -> io::Result<PathBuf> {
    let metadata = directory.symlink_metadata()?;

    unsafe extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: geteuid has no arguments and returns the process's effective user ID.
    let user = unsafe { geteuid() };
    if !metadata.is_dir() || metadata.uid() != user || metadata.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Octoii profile must be private to its owner",
        ));
    }
    directory.canonicalize()
}

/// Publish the signed public identity after successfully provisioning the resident.
pub fn publish_host_identity(profile: &LocalProfile) -> io::Result<()> {
    let key = CredentialKey::named(profile.directory(), IDENTITY_NAME)?;
    keys::write_record(
        key,
        || {
            let signer = profile.device_signer();
            let identity = signer.verifying_key().to_bytes();
            let signature = signer.sign(&[IDENTITY_DOMAIN, &identity].concat());
            Ok(Redacted::new(
                [identity.as_slice(), signature.to_bytes().as_slice()].concat(),
            ))
        },
        |_| Ok(()),
    )?;
    if read_host_identity(profile.directory())? != profile.host_id() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "public Host identity differs from the resident",
        ));
    }
    Ok(())
}

/// Read public profile identity without opening any private credential slot.
pub fn read_host_identity(directory: &Path) -> io::Result<HostId> {
    let directory = owned_profile(directory)?;
    let key = CredentialKey::named(&directory, IDENTITY_NAME)?;
    let record = keys::read_record(key)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "no completed Octoii profile provisioning record",
        )
    })?;
    record.with(|bytes| {
        let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid public Host identity");
        let (public, signature) = bytes.split_first_chunk::<32>().ok_or_else(invalid)?;
        let signature = Signature::from_slice(signature).map_err(|_| invalid())?;
        let key = VerifyingKey::from_bytes(public).map_err(|_| invalid())?;
        if key.is_weak() {
            return Err(invalid());
        }
        key.verify_strict(&[IDENTITY_DOMAIN, public].concat(), &signature)
            .map_err(|_| invalid())?;
        Ok(HostId::from_verifying_key(&key))
    })
}

#[cfg(test)]
mod tests {
    use std::{fs, sync::Arc};

    use super::*;
    use crate::profile::MemoryCredentialStore;

    #[tokio::test]
    async fn published_identity_matches_resident_and_rejects_tampering() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("profile");
        let profile = LocalProfile::init(&directory, Arc::new(MemoryCredentialStore::default()))
            .await
            .unwrap();
        publish_host_identity(&profile).unwrap();
        assert_eq!(
            read_host_identity(profile.directory()).unwrap(),
            profile.host_id()
        );
        let path = profile.directory().join(IDENTITY_NAME);
        let mut wire = fs::read(&path).unwrap();
        wire[0] ^= 1;
        fs::write(path, wire).unwrap();
        assert!(read_host_identity(profile.directory()).is_err());
        assert!(publish_host_identity(&profile).is_err());
    }
}
