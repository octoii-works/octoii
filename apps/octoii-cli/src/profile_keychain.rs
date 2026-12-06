use std::{
    env,
    io::{self, ErrorKind},
    path::PathBuf,
};

use core_foundation::base::TCFType;
use octoii_runtime::profile::{ProfileRootStore, install_profile_root_store};
use security_framework::{base::Error, os::macos::keychain::SecKeychain};

const SERVICE: &str = "com.octoii.profile-authority";
const REFERENCE: &[u8] = b"octoii-login-keychain-v1:";
const ITEM_NOT_FOUND: i32 = -25300;

pub(super) fn install() -> io::Result<()> {
    install_profile_root_store(LoginKeychain::selected())
}

struct LoginKeychain {
    path: Option<PathBuf>,
}

impl LoginKeychain {
    fn selected() -> Self {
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
}

pub(super) fn locked() -> io::Result<bool> {
    #[link(name = "Security", kind = "framework")]
    unsafe extern "C" {
        fn SecKeychainGetStatus(keychain: *const std::ffi::c_void, status: *mut u32) -> i32;
    }
    const UNLOCKED: u32 = 1; // kSecUnlockStateStatus
    let keychain = LoginKeychain::selected().open()?;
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

pub(super) fn unlock() -> io::Result<()> {
    LoginKeychain::selected()
        .open()?
        .unlock(None)
        .map_err(keychain_error)
}

impl ProfileRootStore for LoginKeychain {
    fn put(&self, material: &[u8]) -> io::Result<Vec<u8>> {
        let account = hex::encode(rand::random::<[u8; 16]>());
        self.open()?
            .add_generic_password(SERVICE, &account, material)
            .map_err(keychain_error)?;
        Ok([REFERENCE, account.as_bytes()].concat())
    }

    fn get(&self, record: &[u8]) -> io::Result<Vec<u8>> {
        let keychain = self.open()?;
        let (secret, _) = keychain
            .find_generic_password(SERVICE, account(record)?)
            .map_err(keychain_error)?;
        Ok(secret.as_ref().to_vec())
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
        let store = LoginKeychain { path: None };
        let secret = [0x7e; 64];
        let record = store.put(&secret).unwrap();
        let read = store.get(&record);
        let plaintext = store.get(&secret);
        let deleted = store.remove(&record);
        assert!(record.starts_with(REFERENCE));
        assert_eq!(read.unwrap(), secret);
        assert!(plaintext.is_err());
        deleted.unwrap();
        assert!(store.get(&record).is_err());
    }
}
