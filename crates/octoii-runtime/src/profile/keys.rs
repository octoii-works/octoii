use std::{
    fs::{self, File},
    io::{self, ErrorKind, Read as _, Write as _},
};

use octoii_core::secrets::Redacted;

use super::CredentialKey;

const MAX_RECORD: u64 = 32 * 1024;

pub(super) fn read_record(key: CredentialKey<'_>) -> io::Result<Option<Redacted<Vec<u8>>>> {
    let path = key.path();
    let metadata = match path.symlink_metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "profile credential must be a regular file",
        ));
    }
    let file = File::open(path)?;
    let opened = file.metadata()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if opened.mode() & 0o077 != 0 {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                "profile credentials must be private",
            ));
        }
        if (opened.dev(), opened.ino()) != (metadata.dev(), metadata.ino()) {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "profile credential changed while opening",
            ));
        }
    }
    if !opened.is_file() || opened.len() > MAX_RECORD {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "invalid profile credential record",
        ));
    }
    let mut bytes = zeroize::Zeroizing::new(Vec::new());
    file.take(MAX_RECORD + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_RECORD {
        return Err(io::Error::new(
            ErrorKind::InvalidData,
            "profile credential record exceeds size limit",
        ));
    }
    Ok(Some(Redacted::new(std::mem::take(&mut *bytes))))
}

/// Publish without clobbering an existing record. Release native custody if
/// the reference could not be installed.
pub(super) fn write_record(
    key: CredentialKey<'_>,
    create: impl FnOnce() -> io::Result<Redacted<Vec<u8>>>,
    discard: impl FnOnce(&[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let path = key.path();
    if path.try_exists()? {
        return Ok(());
    }
    let mut file = tempfile::NamedTempFile::new_in(key.directory())?;
    let record = create()?;
    let published = (|| {
        record.with(|bytes| file.write_all(bytes))?;
        file.as_file().sync_all()?;
        file.persist_noclobber(path).map_err(|error| error.error)
    })();
    match published {
        Ok(_) => File::open(key.directory())?.sync_all(),
        Err(error) => {
            record.with(|bytes| discard(bytes))?;
            if error.kind() == ErrorKind::AlreadyExists {
                Ok(())
            } else {
                Err(error)
            }
        }
    }
}

pub(super) fn delete_record(key: CredentialKey<'_>) -> io::Result<()> {
    match fs::remove_file(key.path()) {
        Ok(()) => File::open(key.directory())?.sync_all(),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}
