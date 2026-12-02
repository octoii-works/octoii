//! Filesystem half of the relocation intent. Every public rename is exclusive and
//! synchronized. A copied tree becomes visible only after its contents are verified.

use std::{
    collections::HashMap,
    fs::{self, File, Metadata},
    io::{self, Read},
    path::{Path, PathBuf},
};

use crate::{Error, Result, WorkspaceCopier, workspace_tools::directory_identity};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub(super) struct Stage {
    path: PathBuf,
    identity: String,
}

impl Stage {
    pub(super) fn new(path: &Path) -> Result<Self> {
        Ok(Self {
            path: path.into(),
            identity: identity(path)?,
        })
    }

    pub(super) fn discard(&self) -> Result<()> {
        if let Some(current) = existing_identity(&self.path)? {
            if current != self.identity {
                return Err(Error::InvalidWorkspace);
            }
            fs::remove_dir_all(&self.path)?;
        }
        File::open(parent(&self.path)?)?.sync_all()?;
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) enum Move {
    Bind {
        identity: String,
    },
    Rename {
        identity: String,
    },
    Copy {
        source_identity: String,
        staged_identity: String,
        staging: PathBuf,
        retired: PathBuf,
        digest: [u8; 32],
    },
}

impl Move {
    pub(super) fn prepare(
        source: &Path,
        target: &Path,
        copier: Option<WorkspaceCopier>,
        record_stage: impl FnOnce(&Stage) -> Result<()>,
    ) -> Result<Self> {
        if existing_identity(target)?.is_some() {
            return Err(Error::InvalidWorkspace);
        }
        let source_identity = identity(source)?;
        if device_number(&source.metadata()?) != device_number(&parent(target)?.metadata()?) {
            let copy = copier.ok_or(Error::InvalidService(
                "cross-filesystem relocation is unavailable on this host",
            ))?;
            return Self::prepare_copy(source, target, source_identity, copy, record_stage);
        }
        Ok(Self::Rename {
            identity: source_identity,
        })
    }

    pub(super) fn prepare_copy(
        source: &Path,
        target: &Path,
        source_identity: String,
        copy: WorkspaceCopier,
        record_stage: impl FnOnce(&Stage) -> Result<()>,
    ) -> Result<Self> {
        let digest = tree_digest(source, false)?;
        let staging = tempfile::Builder::new()
            .prefix(".octoii-stage-")
            .tempdir_in(parent(target)?)?;
        let stage = Stage::new(staging.path())?;
        File::open(parent(target)?)?.sync_all()?;
        record_stage(&stage)?;
        copy(source, staging.path())?;
        if tree_digest(staging.path(), true)? != digest || tree_digest(source, false)? != digest {
            return Err(Error::InvalidService("checkout changed while copying"));
        }
        let retired =
            parent(source)?.join(format!(".octoii-retired-{:032x}", rand::random::<u128>()));
        Ok(Self::Copy {
            source_identity,
            staged_identity: stage.identity,
            staging: staging.keep(),
            retired,
            digest,
        })
    }

    pub(super) fn matches_git(&self, before: &Option<String>, after: &Option<String>) -> bool {
        match self {
            // A copied .git directory necessarily acquires a different device/inode.
            Self::Copy { .. } => before.is_some() == after.is_some(),
            _ => before == after,
        }
    }

    pub(super) fn publish(&self, source: &Path, target: &Path) -> Result<()> {
        match self {
            Self::Bind { identity: expected } => check_dir(target, expected),
            Self::Rename { identity: expected } => {
                if existing_identity(target)?.as_ref() == Some(expected) {
                    return sync_parents(source, target);
                }
                check_dir(source, expected)?;
                rename_exclusive(source, target)
            }
            Self::Copy {
                source_identity,
                staged_identity,
                staging,
                retired,
                digest,
            } => {
                match existing_identity(target)? {
                    Some(identity) if identity == *staged_identity => {
                        sync_parents(staging, target)?;
                    }
                    Some(_) => return Err(Error::InvalidWorkspace),
                    None => {
                        check_dir(staging, staged_identity)?;
                        check_dir(source, source_identity)?;
                        if tree_digest(staging, false)? != *digest
                            || tree_digest(source, false)? != *digest
                        {
                            return Err(Error::InvalidService("checkout changed after staging"));
                        }
                        rename_exclusive(staging, target)?;
                    }
                }
                if existing_identity(retired)?.is_some() {
                    check_dir(retired, source_identity)?;
                    return sync_parents(source, retired);
                }
                if existing_identity(source)?.as_ref() == Some(source_identity) {
                    if tree_digest(target, false)? != *digest
                        || tree_digest(source, false)? != *digest
                    {
                        return Err(Error::InvalidService(
                            "checkout changed before source retirement",
                        ));
                    }
                    rename_exclusive(source, retired)?;
                }
                Ok(())
            }
        }
    }

    pub(super) fn finish(&self, target: &Path) -> Result<()> {
        if let Self::Copy {
            retired,
            source_identity,
            staged_identity,
            digest,
            ..
        } = self
        {
            match existing_identity(retired)? {
                None => {}
                Some(identity) if identity == *source_identity => {
                    check_dir(target, staged_identity)?;
                    if tree_digest(retired, false)? == *digest
                        && tree_digest(target, false)? == *digest
                    {
                        fs::remove_dir_all(retired)?;
                    } else {
                        tracing::warn!(path = %retired.display(), "retaining changed relocation source");
                    }
                }
                Some(_) => return Err(Error::InvalidWorkspace),
            }
            File::open(parent(retired)?)?.sync_all()?;
        }
        Ok(())
    }
}

fn parent(path: &Path) -> Result<&Path> {
    path.parent().ok_or(Error::InvalidWorkspace)
}

pub(super) fn identity(path: &Path) -> Result<String> {
    let meta = path.symlink_metadata()?;
    if !meta.is_dir() || path.canonicalize()? != path {
        return Err(Error::InvalidWorkspace);
    }
    directory_identity(&meta)
}

fn existing_identity(path: &Path) -> Result<Option<String>> {
    match path.symlink_metadata() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
        Ok(_) => identity(path).map(Some),
    }
}

fn check_dir(path: &Path, expected: &str) -> Result<()> {
    if identity(path)? != expected {
        return Err(Error::InvalidWorkspace);
    }
    Ok(())
}

fn rename_exclusive(from: &Path, to: &Path) -> Result<()> {
    // TempPath uses the host's no-clobber rename on Apple and Linux. A host
    // without directory support fails safely when its hard-link fallback fails.
    tempfile::TempPath::try_from_path(from)?
        .persist_noclobber(to)
        .map_err(|error| {
            // The source belongs to the workspace, including on a failed move.
            let _ = error.path.keep();
            error.error
        })?;
    sync_parents(from, to)
}

fn sync_parents(from: &Path, to: &Path) -> Result<()> {
    File::open(parent(from)?)?.sync_all()?;
    File::open(parent(to)?)?.sync_all()?;
    Ok(())
}

fn tree_digest(root: &Path, sync: bool) -> Result<[u8; 32]> {
    let mut hash = blake3::Hasher::new();
    let device = device_number(&root.symlink_metadata()?);
    hash_entry(
        root,
        Path::new(""),
        device,
        sync,
        &mut hash,
        &mut HashMap::new(),
    )?;
    Ok(*hash.finalize().as_bytes())
}

#[cfg(unix)]
fn device_number(metadata: &Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    metadata.dev()
}

#[cfg(not(unix))]
fn device_number(_: &Metadata) -> u64 {
    0
}

fn hash_entry(
    root: &Path,
    relative: &Path,
    device: u64,
    sync: bool,
    hash: &mut blake3::Hasher,
    links: &mut HashMap<String, PathBuf>,
) -> Result<()> {
    let path = root.join(relative);
    let metadata = path.symlink_metadata()?;
    if device_number(&metadata) != device {
        return Err(Error::InvalidService(
            "checkout contains a mounted filesystem",
        ));
    }
    let name = relative.as_os_str().as_encoded_bytes();
    hash.update(&(name.len() as u64).to_le_bytes());
    hash.update(name);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        hash.update(&metadata.mode().to_le_bytes());
        hash.update(&metadata.uid().to_le_bytes());
        hash.update(&metadata.gid().to_le_bytes());
        hash.update(&metadata.mtime().to_le_bytes());
    }
    if metadata.is_dir() {
        hash.update(b"D");
        let mut names = fs::read_dir(&path)?
            .map(|entry| entry.map(|e| e.file_name()))
            .collect::<io::Result<Vec<_>>>()?;
        names.sort();
        for name in names {
            hash_entry(root, &relative.join(name), device, sync, hash, links)?;
        }
        if sync {
            File::open(path)?.sync_all()?;
        }
    } else if metadata.is_file() {
        let identity = directory_identity(&metadata)?;
        if let Some(original) = links.get(&identity) {
            let name = original.as_os_str().as_encoded_bytes();
            hash.update(b"H");
            hash.update(&(name.len() as u64).to_le_bytes());
            hash.update(name);
            return Ok(());
        }
        links.insert(identity, relative.to_owned());
        hash.update(b"F");
        hash.update(&metadata.len().to_le_bytes());
        let mut file = File::open(path)?;
        let mut bytes = [0; 8192];
        loop {
            let n = file.read(&mut bytes)?;
            if n == 0 {
                break;
            }
            hash.update(&bytes[..n]);
        }
        if sync {
            file.sync_all()?;
        }
    } else if metadata.is_symlink() {
        hash.update(b"L");
        let link = fs::read_link(path)?;
        let bytes = link.as_os_str().as_encoded_bytes();
        hash.update(&(bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    } else {
        return Err(Error::InvalidService(
            "cross-filesystem relocation requires regular files, directories or symlinks",
        ));
    }
    Ok(())
}
