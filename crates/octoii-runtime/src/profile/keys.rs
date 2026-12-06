use std::{
    fs,
    io::{self, ErrorKind, Write as _},
    path::Path,
    sync::OnceLock,
};

use crate::Result;

use super::AUTHORITY_FILE;

/// Resident custody for the authority signing key and account root key.
/// The on-disk authority record holds a reference when the host installs a store.
pub trait ProfileRootStore: Send + Sync {
    fn put(&self, material: &[u8]) -> io::Result<Vec<u8>>;
    fn get(&self, record: &[u8]) -> io::Result<Vec<u8>>;
    fn remove(&self, record: &[u8]) -> io::Result<()>;
}

const PORTABLE_AUTHORITY: &[u8] = b"octoii-portable-authority-v1:";
static HOST_ROOT_STORE: OnceLock<Box<dyn ProfileRootStore>> = OnceLock::new();

// Embedding hosts without a native key store use this distinct record format.
// The resident macOS entry point binds its Login Keychain before opening profiles.
struct PortableRootStore;

impl ProfileRootStore for PortableRootStore {
    fn put(&self, material: &[u8]) -> io::Result<Vec<u8>> {
        Ok([PORTABLE_AUTHORITY, material].concat())
    }

    fn get(&self, record: &[u8]) -> io::Result<Vec<u8>> {
        record
            .strip_prefix(PORTABLE_AUTHORITY)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| {
                io::Error::new(ErrorKind::InvalidData, "invalid portable authority record")
            })
    }

    fn remove(&self, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
}

/// The application entry point installs its store before opening any profile.
pub fn install_profile_root_store(store: impl ProfileRootStore + 'static) -> io::Result<()> {
    HOST_ROOT_STORE.set(Box::new(store)).map_err(|_| {
        io::Error::new(
            ErrorKind::AlreadyExists,
            "profile key store already installed",
        )
    })
}

fn host_store() -> &'static dyn ProfileRootStore {
    HOST_ROOT_STORE
        .get_or_init(|| Box::new(PortableRootStore))
        .as_ref()
}

fn root_store(name: &str) -> Option<&'static dyn ProfileRootStore> {
    #[cfg(target_os = "linux")]
    if name == super::IDENTITY_FILE && super::linux::enabled() {
        return Some(host_store());
    }
    (name == AUTHORITY_FILE).then(host_store)
}

#[cfg(unix)]
pub(crate) fn load_host_secret(directory: &Path, name: &str) -> io::Result<Vec<u8>> {
    host_store().get(&fs::read(directory.join(name))?)
}

#[cfg(unix)]
pub(crate) fn persist_host_secret(directory: &Path, name: &str, material: &[u8]) -> io::Result<()> {
    persist_record(directory, name, material, Some(host_store()))
}

#[cfg(target_os = "linux")]
pub(crate) fn persist_sealed(directory: &Path, name: &str, sealed: &[u8]) -> io::Result<()> {
    persist_record(directory, name, sealed, None)
}

pub fn read_profile_key(directory: &Path, name: &str) -> Result<Vec<u8>> {
    let record = fs::read(directory.join(name))?;
    match root_store(name) {
        Some(store) => store.get(&record),
        None => Ok(record),
    }
}

pub fn persist_profile_key(directory: &Path, name: &str, material: &[u8]) -> Result<()> {
    persist_record(directory, name, material, root_store(name))
}

fn persist_record(
    directory: &Path,
    name: &str,
    material: &[u8],
    store: Option<&dyn ProfileRootStore>,
) -> io::Result<()> {
    let path = directory.join(name);
    if path.try_exists()? {
        return Ok(());
    }
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    let record = store.map(|store| store.put(material)).transpose()?;
    let published = (|| {
        file.write_all(record.as_deref().unwrap_or(material))?;
        file.as_file().sync_all()?;
        file.persist_noclobber(path).map_err(|error| error.error)
    })();
    match published {
        Ok(_) => fs::File::open(directory)?.sync_all()?,
        Err(error) => {
            if let (Some(store), Some(record)) = (store, record) {
                store.remove(&record)?;
            }
            if error.kind() != ErrorKind::AlreadyExists {
                return Err(error);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn portable_authority_rejects_untyped_keys_and_login_references() {
        let material = [0x3c; 64];
        let record = PortableRootStore.put(&material).unwrap();
        assert_eq!(PortableRootStore.get(&record).unwrap(), material);
        assert!(PortableRootStore.get(&material).is_err());
        assert!(
            PortableRootStore
                .get(b"octoii-login-keychain-v1:00000000000000000000000000000000")
                .is_err()
        );
    }
}
