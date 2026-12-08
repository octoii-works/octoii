use std::{
    collections::BTreeSet,
    fs::{File, Metadata},
    io::{self, Write},
    os::{fd::AsFd, unix::fs::MetadataExt},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use nix::unistd::geteuid;
use octoii_sandbox::fs::read_regular_bounded_checked;
use octoii_storage::{HostId, MAX_SYNCED_FILE_BYTES, SyncedFileRecord, grant::PROFILE_DIR};
use rustix::{
    fs::{AtFlags, Dir, FileType, Mode, OFlags, mkdirat, openat, renameat, statat, unlinkat},
    io::Errno,
};

use crate::{platform::workspace::open_workspace, store::files};

use super::{Checkpoint, HOME, Hash, MAX_HOME_BYTES, Rows, eligible, quota};

const DIRECTORIES: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);
const PRIVATE_DIRECTORY: Mode = Mode::RUSR.union(Mode::WUSR).union(Mode::XUSR);

pub(super) struct Disk {
    root: File,
    checkpoint: PathBuf,
}

#[derive(Default)]
pub(super) struct LocalFiles {
    pub(super) rows: Rows,
    pub(super) blocked: BTreeSet<String>,
}

impl Disk {
    pub(super) fn open(profile: &Path) -> io::Result<Self> {
        let profile_fd = open_workspace(profile)?;
        create_directory(&profile_fd, HOME)?;
        let root = directory_at(&profile_fd, HOME)?;
        Ok(Self {
            root,
            checkpoint: profile.join(PROFILE_DIR).join("synced-home.v1"),
        })
    }

    pub(super) fn checkpoint(&self) -> io::Result<Checkpoint> {
        match files::read(&self.checkpoint, MAX_HOME_BYTES)? {
            Some(bytes) => Checkpoint::decode(&bytes),
            None => Ok(Checkpoint::default()),
        }
    }

    pub(super) fn save(&self, checkpoint: &Checkpoint) -> io::Result<()> {
        let bytes = serde_json::to_vec(checkpoint).map_err(io::Error::other)?;
        if bytes.len() > MAX_HOME_BYTES {
            return Err(io::Error::other("Synced Home checkpoint exceeds its quota"));
        }
        files::publish(&self.checkpoint, &bytes)
    }

    pub(super) fn scan(&self, host: HostId, now_ms: u64) -> io::Result<LocalFiles> {
        let mut local = LocalFiles::default();
        let mut charges = (0, 0);
        Self::walk(&self.root, "", &mut |path, kind| {
            let contents = if kind == FileType::RegularFile {
                skip_unsafe(read(&self.root, path))?
            } else {
                None
            };
            quota(
                &mut charges,
                path,
                contents.as_ref().map_or(0, |(bytes, _)| bytes.len()),
            )?;
            if let Some((content, modified)) = contents {
                let blake3 = *blake3::hash(&content).as_bytes();
                local.rows.insert(
                    path.to_owned(),
                    SyncedFileRecord {
                        content,
                        blake3,
                        rev: 1,
                        updated_by: host,
                        updated_at_ms: modified.min(now_ms),
                        deleted: false,
                    },
                );
            } else {
                local.blocked.insert(path.to_owned());
            }
            Ok(())
        })?;
        Ok(local)
    }

    fn walk(
        parent: &File,
        prefix: &str,
        visit: &mut impl FnMut(&str, FileType) -> io::Result<()>,
    ) -> io::Result<()> {
        for entry in Dir::read_from(parent)? {
            let entry = entry?;
            let Ok(name) = entry.file_name().to_str() else {
                continue;
            };
            let path = format!("{prefix}{name}");
            if !eligible(&path) {
                continue;
            }
            let stat = match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
                Ok(stat) => stat,
                Err(Errno::NOENT) => continue,
                Err(error) => return Err(error.into()),
            };
            let kind = FileType::from_raw_mode(stat.st_mode);
            visit(&path, kind)?;
            if kind == FileType::Directory
                && let Some(directory) = skip_unsafe(directory_at(parent, name))?
            {
                Self::walk(&directory, &format!("{path}/"), visit)?;
            }
        }
        Ok(())
    }

    pub(super) fn missing(&self, path: &str) -> bool {
        read(&self.root, path).is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
    }

    pub(super) fn project(
        &self,
        path: &str,
        expected: Option<Hash>,
        row: &SyncedFileRecord,
    ) -> io::Result<bool> {
        let (relative, name) = path.rsplit_once('/').unwrap_or(("", path));
        let mut parent = self.root.try_clone()?;
        for part in relative.split('/').filter(|part| !part.is_empty()) {
            if !row.deleted && expected.is_none() {
                create_directory(&parent, part)?;
            }
            parent = directory_at(&parent, part)?;
        }
        let current = fingerprint(&parent, name)?;
        let want = (!row.deleted).then_some(row.blake3);
        if want == current {
            return Ok(true);
        }
        if expected != current {
            return Ok(false);
        }
        if row.deleted {
            unlinkat(&parent, name, AtFlags::empty())?;
        } else {
            let temp = format!(".octoii-{}.tmp", hex::encode(rand::random::<[u8; 16]>()));
            let flags =
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let mut file = File::from(openat(
                &parent,
                temp.as_str(),
                flags,
                Mode::RUSR | Mode::WUSR,
            )?);
            let result = (|| -> io::Result<bool> {
                file.write_all(&row.content)?;
                file.sync_all()?;
                if fingerprint(&parent, name)? != expected {
                    return Ok(false);
                }
                renameat(&parent, temp.as_str(), &parent, name)?;
                Ok(true)
            })();
            if !matches!(result, Ok(true)) {
                let _ = unlinkat(&parent, temp.as_str(), AtFlags::empty());
                return result;
            }
        }
        parent.sync_all()?;
        Ok(true)
    }
}

fn fingerprint(parent: &File, name: &str) -> io::Result<Option<Hash>> {
    match read(parent, name) {
        Ok((content, _)) => Ok(Some(*blake3::hash(&content).as_bytes())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn read(root: &File, path: &str) -> io::Result<(Vec<u8>, u64)> {
    let mut modified = 0;
    let content = read_regular_bounded_checked(
        root.as_fd(),
        Path::new(path),
        MAX_SYNCED_FILE_BYTES,
        |meta| {
            check_owned_file(meta)?;
            modified = meta
                .modified()?
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX);
            Ok(())
        },
    )?;
    if !SyncedFileRecord::is_text(&content) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok((content, modified))
}

pub(super) fn check_owned_file(meta: &Metadata) -> io::Result<()> {
    if meta.uid() != geteuid().as_raw() || meta.mode() & 0o022 != 0 || meta.nlink() != 1 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(())
}

fn skip_unsafe<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound
                    | io::ErrorKind::PermissionDenied
                    | io::ErrorKind::NotADirectory
                    | io::ErrorKind::InvalidData
            ) =>
        {
            tracing::debug!(%error, "ignored a Synced Home entry");
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

fn create_directory(parent: &File, name: &str) -> io::Result<()> {
    match mkdirat(parent, name, PRIVATE_DIRECTORY) {
        Ok(()) | Err(Errno::EXIST) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn directory_at(parent: &File, name: &str) -> io::Result<File> {
    let directory = File::from(openat(parent, name, DIRECTORIES, Mode::empty()).map_err(
        |error| match error {
            Errno::LOOP | Errno::NOTDIR => io::Error::from(io::ErrorKind::PermissionDenied),
            _ => error.into(),
        },
    )?);
    let meta = directory.metadata()?;
    if meta.uid() != geteuid().as_raw() || meta.mode() & 0o022 != 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(directory)
}
