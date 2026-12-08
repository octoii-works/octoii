//! Verified on-disk Host publication for the resident.

use std::{
    fs::OpenOptions,
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

use octoii_protocol::peer::{
    HOST_PUBLICATION_FILE as FILE, HostPublication, MAX_HOST_PUBLICATION_BYTES as MAX_BYTES,
};

pub(crate) fn load(directory: &Path) -> io::Result<HostPublication> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(directory.join(FILE))
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(HostPublication::default());
        }
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.uid() != nix::unistd::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Host publication must be a private file owned by the daemon user",
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Host publication exceeds its size limit",
        ));
    }
    let publication: HostPublication = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    publication.validate()?;
    Ok(publication)
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::AccessMode;
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn publication_requires_a_bounded_private_file_and_valid_name() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(FILE);
        assert_eq!(load(directory.path()).unwrap(), HostPublication::default());
        fs::write(&path, br#"{"name":"vps-tokyo","ceiling":"Auto"}"#).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            load(directory.path()).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let publication = load(directory.path()).unwrap();
        assert_eq!(publication.name.as_deref(), Some("vps-tokyo"));
        assert_eq!(publication.ceiling, Some(AccessMode::Auto));

        fs::write(&path, br#"{"name":"hello\nworld"}"#).unwrap();
        assert!(load(directory.path()).is_err());
        fs::write(&path, [b' '; 513]).unwrap();
        assert!(load(directory.path()).is_err());
    }
}
