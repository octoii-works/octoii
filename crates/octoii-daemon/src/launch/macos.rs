//! The resident creates its own Keychain authority and digest records.

use std::{
    fs,
    io::{self, ErrorKind, Read as _},
    path::Path,
    sync::Arc,
};

use nix::{
    sys::stat::{SFlag, fstat},
    unistd::geteuid,
};
use octoii_core::secrets::Redacted;
use octoii_runtime::{
    LocalProfile,
    profile::{
        AUTHORITY_FILE, CredentialKey, CredentialStore, IDENTITY_FILE,
        keychain::{ClientKind, OsCredentialStore, prepare_profile, publish_host_identity},
    },
};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

pub(super) fn initialize(directory: &Path) -> io::Result<()> {
    let digest = read_host_digest()?;
    let directory = prepare_profile(directory)?;
    let credentials = Arc::new(OsCredentialStore::selected());
    let slot = CredentialKey::host(&directory);
    if credentials.load(slot)?.is_none() {
        for name in [IDENTITY_FILE, AUTHORITY_FILE] {
            match fs::symlink_metadata(directory.join(name)) {
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error),
                Ok(_) => {
                    return Err(io::Error::new(
                        ErrorKind::AlreadyExists,
                        "existing profile has no resident provisioning digest",
                    ));
                }
            }
        }
        credentials.store(slot, &Redacted::new(digest.to_vec()))?;
    }
    if !bool::from(slot.load_32(credentials.as_ref())?.ct_eq(&digest)) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "CLI and resident provisioning records differ",
        ));
    }
    initialize_profile(&directory, credentials)
}

#[tokio::main(flavor = "current_thread")]
async fn initialize_profile(
    directory: &Path,
    credentials: Arc<OsCredentialStore>,
) -> io::Result<()> {
    let profile = LocalProfile::init(directory, credentials).await?;
    publish_host_identity(&profile)
}

fn read_host_digest() -> io::Result<[u8; 32]> {
    let stdin = io::stdin();
    let metadata = fstat(&stdin)?;
    let mode = SFlag::from_bits_truncate(metadata.st_mode);
    if mode.intersection(SFlag::S_IFMT) != SFlag::S_IFIFO || metadata.st_uid != geteuid().as_raw() {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "profile provisioning requires a private pipe from the daemon user",
        ));
    }
    let mut bytes = stdin.lock();
    let mut token = Zeroizing::new([0; 32]);
    bytes.read_exact(token.as_mut())?;
    let mut excess = Zeroizing::new([0]);
    if bytes.read(excess.as_mut())? != 0 || token.iter().all(|byte| *byte == 0) {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "expected exactly one binary client token",
        ));
    }
    Ok(octoii_daemon::host_client_digest(ClientKind::Cli, &token))
}
