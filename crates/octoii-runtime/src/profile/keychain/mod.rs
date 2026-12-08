use std::{
    env,
    io::{self, ErrorKind},
    path::PathBuf,
};

use core_foundation::base::TCFType;
use octoii_core::secrets::Redacted;

use super::{CredentialKey, CredentialStore, keys};
use security_framework::{base::Error, os::macos::keychain::SecKeychain};

mod provision;
pub use provision::{ClientKind, prepare_profile, publish_host_identity, read_host_identity};

const SERVICE: &str = "com.octoii.profile-authority";
const REFERENCE: &[u8] = b"octoii-login-keychain-v1:";
const ITEM_NOT_FOUND: i32 = -25300;

/// The selected Keychain stores authority, RPC and resident extension slots.
pub struct OsCredentialStore {
    path: Option<PathBuf>,
}

impl OsCredentialStore {
    pub fn selected() -> Self {
        Self {
            path: env::var_os("OCTOII_PROFILE_KEYCHAIN").map(PathBuf::from),
        }
    }

    fn open(&self) -> io::Result<SecKeychain> {
        self.path
            .as_ref()
            .map_or_else(SecKeychain::default, SecKeychain::open)
            .map_err(keychain_error)
    }

    pub fn locked(&self) -> io::Result<bool> {
        // security-framework supplies the native Security framework linkage.
        unsafe extern "C" {
            fn SecKeychainGetStatus(keychain: *const std::ffi::c_void, status: *mut u32) -> i32;
        }
        const UNLOCKED: u32 = 1; // kSecUnlockStateStatus
        let keychain = self.open()?;
        let mut status = 0;
        // The live Keychain reference and writable status pointer last through the call.
        let result =
            unsafe { SecKeychainGetStatus(keychain.as_concrete_TypeRef().cast(), &mut status) };
        if result == 0 {
            Ok(status & UNLOCKED == 0)
        } else {
            Err(io::Error::other(
                "Could not read the profile Keychain lock state",
            ))
        }
    }

    pub fn unlock(&self) -> io::Result<()> {
        self.open()?.unlock(None).map_err(keychain_error)
    }

    fn put(&self, material: &[u8]) -> io::Result<Vec<u8>> {
        let account = hex::encode(rand::random::<[u8; 16]>());
        self.open()?
            .add_generic_password(SERVICE, &account, material)
            .map_err(keychain_error)?;
        Ok([REFERENCE, account.as_bytes()].concat())
    }

    fn get(&self, record: &[u8]) -> io::Result<Redacted<Vec<u8>>> {
        let keychain = self.open()?;
        let (secret, _) = keychain
            .find_generic_password(SERVICE, account(record)?)
            .map_err(keychain_error)?;
        Ok(Redacted::new(secret.as_ref().to_vec()))
    }

    fn remove(&self, record: &[u8]) -> io::Result<()> {
        let keychain = self.open()?;
        let account = account(record)?;
        let (_, item) = keychain
            .find_generic_password(SERVICE, account)
            .map_err(keychain_error)?;
        item.delete();
        match keychain.find_generic_password(SERVICE, account) {
            Err(error) if error.code() == ITEM_NOT_FOUND => Ok(()),
            Err(error) => Err(keychain_error(error)),
            Ok(_) => Err(io::Error::other("profile authority entry was not deleted")),
        }
    }
}

impl CredentialStore for OsCredentialStore {
    fn load(&self, key: CredentialKey<'_>) -> io::Result<Option<Redacted<Vec<u8>>>> {
        let record = keys::read_record(key)?;
        if key.is_identity() {
            // The device identity lives in its private on-disk slot.
            return Ok(record);
        }
        record
            .map(|record| record.with(|bytes| self.get(bytes)))
            .transpose()
    }

    fn store(&self, key: CredentialKey<'_>, secret: &Redacted<Vec<u8>>) -> io::Result<()> {
        if key.is_identity() {
            return keys::write_record(key, || Ok(secret.clone()), |_| Ok(()));
        }
        keys::write_record(
            key,
            || secret.with(|bytes| self.put(bytes)).map(Redacted::new),
            |record| self.remove(record),
        )
    }

    fn delete(&self, key: CredentialKey<'_>) -> io::Result<()> {
        if !key.is_identity()
            && let Some(record) = keys::read_record(key)?
        {
            record.with(|bytes| self.remove(bytes))?;
        }
        keys::delete_record(key)
    }
}

fn account(record: &[u8]) -> io::Result<&str> {
    record
        .strip_prefix(REFERENCE)
        .and_then(|id| std::str::from_utf8(id).ok())
        .filter(|id| id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .ok_or_else(|| {
            io::Error::new(
                ErrorKind::InvalidData,
                "invalid profile authority Keychain reference",
            )
        })
}

fn keychain_error(error: Error) -> io::Error {
    io::Error::other(format!(
        "profile authority Keychain operation failed ({})",
        error.code()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires an unlocked macOS Login Keychain"]
    fn macos_profile_authority_round_trips_in_a_native_keychain() {
        let store = OsCredentialStore { path: None };
        let secret = [0x7e; 64];
        let record = store.put(&secret).unwrap();
        let read = store.get(&record);
        let plaintext = store.get(&secret);
        let deleted = store.remove(&record);
        assert!(record.starts_with(REFERENCE));
        read.unwrap()
            .with(|bytes| assert_eq!(bytes.as_slice(), secret));
        assert!(plaintext.is_err());
        deleted.unwrap();
        assert!(store.get(&record).is_err());
    }
}
