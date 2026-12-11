//! Local Node profile directory, Ed25519 identity keypair, and secret credential store.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use ed25519_dalek::SigningKey;
use octoii_core::{ActorId, HostId, secrets::Redacted};
use rand::TryRng as _;
use zeroize::Zeroizing;

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

const IDENTITY_FILE: &str = "identity.key";
const SOCKET_FILE: &str = "octoii.sock";

/// Minimal credential store for 32-byte daemon secrets (e.g. PTY holder auth tokens).
pub trait CredentialStore: Send + Sync {
    fn load_32(&self, name: &str) -> io::Result<[u8; 32]>;
    fn store_32(&self, name: &str, secret: &Redacted<[u8; 32]>) -> io::Result<()>;
}

/// In-memory credential store for ephemeral / test daemons.
#[derive(Default)]
pub struct MemoryCredentialStore {
    entries: RwLock<HashMap<String, [u8; 32]>>,
}

impl CredentialStore for MemoryCredentialStore {
    fn load_32(&self, name: &str) -> io::Result<[u8; 32]> {
        let guard = self
            .entries
            .read()
            .map_err(|_| io::Error::other("credential store lock poisoned"))?;
        guard
            .get(name)
            .copied()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "credential not found"))
    }

    fn store_32(&self, name: &str, secret: &Redacted<[u8; 32]>) -> io::Result<()> {
        let mut guard = self
            .entries
            .write()
            .map_err(|_| io::Error::other("credential store lock poisoned"))?;
        guard.insert(name.to_owned(), secret.with(|v| *v));
        Ok(())
    }
}

/// File-backed `0600` credential store rooted inside the Node profile directory.
pub struct FileCredentialStore {
    dir: PathBuf,
}

impl FileCredentialStore {
    pub fn open(dir: PathBuf) -> io::Result<Self> {
        ensure_private_dir(&dir)?;
        Ok(Self { dir })
    }

    fn path_for(&self, name: &str) -> io::Result<PathBuf> {
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid credential name",
            ));
        }
        Ok(self.dir.join(name))
    }
}

impl CredentialStore for FileCredentialStore {
    fn load_32(&self, name: &str) -> io::Result<[u8; 32]> {
        let path = self.path_for(name)?;
        let raw = Zeroizing::new(fs::read_to_string(path)?);
        let mut out = [0u8; 32];
        hex::decode_to_slice(raw.trim(), &mut out)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        Ok(out)
    }

    fn store_32(&self, name: &str, secret: &Redacted<[u8; 32]>) -> io::Result<()> {
        let path = self.path_for(name)?;
        let encoded = Zeroizing::new(secret.with(|bytes| hex::encode(bytes)));
        write_private_file(&path, encoded.as_bytes())
    }
}

/// Local Octoii Node profile owning its Ed25519 identity and filesystem paths.
#[derive(Clone)]
pub struct NodeProfile {
    root: PathBuf,
    name: String,
    signer: Arc<SigningKey>,
    credentials: Arc<dyn CredentialStore>,
}

impl NodeProfile {
    /// Default profile directory (`$OCTOII_HOME` or `$HOME/.octoii`).
    pub fn default_root() -> io::Result<PathBuf> {
        if let Ok(home) = std::env::var("OCTOII_HOME")
            && !home.trim().is_empty()
        {
            return Ok(PathBuf::from(home));
        }
        let home = std::env::var_os("HOME")
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is not set"))?;
        Ok(PathBuf::from(home).join(".octoii"))
    }

    /// Initializes or loads a Node profile on disk with `0700` directory and `0600` key file.
    pub fn open(root: impl AsRef<Path>) -> io::Result<Self> {
        let root = root.as_ref().to_path_buf();
        ensure_private_dir(&root)?;
        let creds = Arc::new(FileCredentialStore::open(root.join("credentials"))?);
        Self::open_with_credentials(root, creds)
    }

    /// Initializes or loads a Node profile with a custom credential store (e.g. in-memory tests).
    pub fn open_with_credentials(
        root: impl AsRef<Path>,
        credentials: Arc<dyn CredentialStore>,
    ) -> io::Result<Self> {
        let root = root.as_ref().to_path_buf();
        ensure_private_dir(&root)?;
        let canonical = fs::canonicalize(&root)?;
        let key_path = canonical.join(IDENTITY_FILE);
        let signer = if key_path.exists() {
            let text = Zeroizing::new(fs::read_to_string(&key_path)?);
            let mut seed = Zeroizing::new([0u8; 32]);
            hex::decode_to_slice(text.trim(), &mut *seed)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            SigningKey::from_bytes(&seed)
        } else {
            let mut seed = Zeroizing::new([0u8; 32]);
            rand::rngs::SysRng
                .try_fill_bytes(&mut *seed)
                .map_err(io::Error::other)?;
            let encoded = Zeroizing::new(hex::encode(*seed));
            write_private_file(&key_path, encoded.as_bytes())?;
            SigningKey::from_bytes(&seed)
        };
        let name = std::env::var("HOSTNAME")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "octoii-node".to_string());
        Ok(Self {
            root: canonical,
            name,
            signer: Arc::new(signer),
            credentials,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = name.into();
        self
    }

    pub fn signer(&self) -> &SigningKey {
        &self.signer
    }

    pub fn host_id(&self) -> HostId {
        HostId::from_verifying_key(&self.signer.verifying_key())
    }

    pub fn root_actor(&self) -> ActorId {
        ActorId(self.host_id().0)
    }

    pub fn credentials(&self) -> Arc<dyn CredentialStore> {
        Arc::clone(&self.credentials)
    }

    pub fn socket_path(&self) -> PathBuf {
        self.root.join(SOCKET_FILE)
    }

    pub fn storage_dir(&self) -> PathBuf {
        self.root.join("storage")
    }

    pub fn holder_dir(&self) -> PathBuf {
        self.root.join("pt")
    }
}

pub fn ensure_private_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

pub fn write_private_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut opts = OpenOptions::new();
    opts.create(true).truncate(true).write(true);
    #[cfg(unix)]
    opts.mode(0o600);
    let mut file = opts.open(path)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_profile_persists_ed25519_identity_across_reopens() {
        let dir = tempfile::tempdir().unwrap();
        let p1 = NodeProfile::open(dir.path()).unwrap();
        let p2 = NodeProfile::open(dir.path()).unwrap();
        assert_eq!(p1.host_id(), p2.host_id());
        assert_eq!(p1.root_actor(), p2.root_actor());

        let secret = Redacted::new([0x42u8; 32]);
        p1.credentials().store_32("holder.0", &secret).unwrap();
        assert_eq!(p2.credentials().load_32("holder.0").unwrap(), [0x42u8; 32]);
    }
}
