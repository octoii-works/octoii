use std::{io, path::Path};

use super::keys::{load_host_secret, persist_host_secret};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CredentialKey {
    Host,
    Holder(u64),
}

impl CredentialKey {
    fn filename(self) -> String {
        match self {
            Self::Host => "proc-host.v1".into(),
            Self::Holder(generation) => format!("term-holder.{generation}.v1"),
        }
    }
}

/// The profile's host-installed credential store opens this private record.
pub fn load_credential(directory: &Path, key: CredentialKey) -> io::Result<[u8; 32]> {
    #[cfg(target_os = "linux")]
    if key == CredentialKey::Host && super::linux::enabled() {
        return super::linux::load_rpc_credential(directory, &key.filename());
    }
    load_host_secret(directory, &key.filename())?
        .try_into()
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid Agent-OS credential length",
            )
        })
}

/// Publishes a profile reference atomically. The installed store keeps the secret.
pub fn persist_credential(
    directory: &Path,
    key: CredentialKey,
    material: &[u8; 32],
) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    if key == CredentialKey::Host && super::linux::enabled() {
        return super::linux::persist_rpc_credential(directory, &key.filename(), material);
    }
    persist_host_secret(directory, &key.filename(), material)
}
