//! Bounded publication input and first-provisioning invariant for local init.

use std::{io, os::unix::fs::MetadataExt, path::Path};

use octoii_protocol::peer::{
    HOST_PUBLICATION_FILE as FILE, HostPublication, MAX_HOST_PUBLICATION_BYTES as MAX_BYTES,
};

/// Consume publication fields from the private bootstrap input before the unlock key.
pub(crate) fn read_bootstrap(input: impl io::BufRead) -> io::Result<HostPublication> {
    use std::io::BufRead;

    let mut bytes = Vec::new();
    input.take(MAX_BYTES + 1).read_until(b'\n', &mut bytes)?;
    if bytes.pop() != Some(b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected one bounded Host publication line",
        ));
    }
    let publication: HostPublication = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    publication.validate()?;
    Ok(publication)
}

/// Publish approved settings for a fresh profile without replacing an existing record.
pub(crate) fn install(publication: &HostPublication, directory: &Path) -> io::Result<()> {
    use octoii_runtime::profile::{AUTHORITY_FILE, IDENTITY_FILE};
    use std::{
        fs::{self, File},
        io::Write,
        os::unix::fs::DirBuilderExt,
    };

    if *publication == HostPublication::default() {
        return Ok(());
    }
    publication.validate()?;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(directory)?;
    let metadata = fs::symlink_metadata(directory)?;
    if !metadata.is_dir()
        || metadata.uid() != nix::unistd::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Host publication requires a private profile directory",
        ));
    }
    for name in [IDENTITY_FILE, AUTHORITY_FILE] {
        match fs::symlink_metadata(directory.join(name)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "Host publication requires a fresh profile",
                ));
            }
        }
    }
    let mut stage = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer(&mut stage, publication).map_err(io::Error::other)?;
    stage.flush()?;
    stage.as_file().sync_all()?;
    stage
        .persist_noclobber(directory.join(FILE))
        .map_err(|error| error.error)?;
    File::open(directory)?.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn bootstrap_reads_only_the_publication_line_and_writes_it_once() {
        let mut payload =
            b"{\"name\":\"vps-tokyo\",\"ceiling\":\"Auto\"}\nkey fixture\n".as_slice();
        let publication = read_bootstrap(&mut payload).unwrap();
        assert_eq!(payload, b"key fixture\n");
        let scratch = tempfile::tempdir().unwrap();
        let profile = scratch.path().join("new-profile");
        install(&publication, &profile).unwrap();
        assert_eq!(
            serde_json::from_slice::<HostPublication>(&fs::read(profile.join(FILE)).unwrap())
                .unwrap(),
            publication
        );
        assert_eq!(
            install(&publication, &profile).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        fs::remove_file(profile.join(FILE)).unwrap();
        fs::write(
            profile.join(octoii_runtime::profile::IDENTITY_FILE),
            b"existing",
        )
        .unwrap();
        assert_eq!(
            install(&publication, &profile).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert!(!profile.join(FILE).exists());
    }
}
