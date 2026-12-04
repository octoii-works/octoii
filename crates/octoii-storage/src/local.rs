//! A single-machine development store. Atomic local image replacement here does
//! not verify the production Siphon PackStore crash or replication contract.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use crate::StoreError;
use crate::mem::{Image, Store, persistence};
use crate::volume::{HlcTimestamp, HostId};

const MAGIC: &[u8; 8] = b"OCTVOL\x01\0";
const IMAGE_NAME: &str = "volumes.v1";
const IMAGE_LIMIT: usize = 128 * 1024 * 1024;

type Result<T> = std::result::Result<T, StoreError>;

/// Exclusive single-machine writer over a private, crash-recoverable local image.
/// Strict volumes require a keyed production backend.
pub type LocalVolumeStore = Store<Local>;

#[doc(hidden)]
pub enum Local {}

impl LocalVolumeStore {
    pub fn open(directory: impl AsRef<Path>, host: HostId) -> Result<Self> {
        let node_id = u32::from_be_bytes(blake3::hash(&host.0).as_bytes()[..4].try_into().unwrap());
        Self::open_with_clock(directory, host, move || {
            let physical_ms = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                .try_into()
                .unwrap_or(u64::MAX);
            HlcTimestamp {
                physical_ms,
                logical: 0,
                node_id,
            }
        })
    }

    pub fn open_with_clock(
        directory: impl AsRef<Path>,
        host: HostId,
        clock: impl Fn() -> HlcTimestamp + Send + Sync + 'static,
    ) -> Result<Self> {
        let disk = Disk::open(directory.as_ref())?;
        let image = disk.load()?;
        Ok(Self::from_image(host, Arc::new(clock), image, Some(disk)))
    }
}

pub(crate) struct Disk {
    directory: PathBuf,
    _writer_guard: File,
}

pub(crate) struct SaveFailure {
    pub(crate) error: StoreError,
    pub(crate) uncertain: bool,
}

impl Disk {
    fn open(directory: &Path) -> Result<Self> {
        ensure_private_directory(directory)
            .map_err(|error| persistence("open directory", error))?;
        let lock_path = directory.join("writer.lock");
        let mut open = OpenOptions::new();
        open.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            open.mode(0o600);
        }
        let lock = open
            .open(lock_path)
            .map_err(|error| persistence("open writer lock", error))?;
        lock.try_lock()
            .map_err(|error| persistence("take writer lock", error))?;
        Ok(Self {
            directory: directory.to_owned(),
            _writer_guard: lock,
        })
    }

    fn load(&self) -> Result<Image> {
        let file = match File::open(self.directory.join(IMAGE_NAME)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Image::default()),
            Err(error) => return Err(persistence("open image", error)),
        };
        let mut envelope = Vec::new();
        file.take((IMAGE_LIMIT + 1) as u64)
            .read_to_end(&mut envelope)
            .map_err(|error| persistence("read image", error))?;
        if envelope.len() > IMAGE_LIMIT {
            return Err(persistence(
                "read image",
                "local image exceeds the size limit",
            ));
        }
        let (checksum, payload) = envelope
            .strip_prefix(MAGIC)
            .and_then(|image| image.split_at_checked(32))
            .ok_or_else(|| persistence("verify image", "invalid local image header"))?;
        if checksum != blake3::hash(payload).as_bytes() {
            return Err(persistence("verify image", "local image checksum mismatch"));
        }
        let (image, remaining) = postcard::take_from_bytes(payload)
            .map_err(|error| persistence("decode image", error))?;
        if !remaining.is_empty() {
            return Err(persistence("decode image", "trailing local image data"));
        }
        Ok(image)
    }

    pub(crate) fn save(&self, image: &Image) -> std::result::Result<(), SaveFailure> {
        let stage = |error| SaveFailure {
            error,
            uncertain: false,
        };
        let payload = postcard::to_stdvec(image)
            .map_err(|error| stage(persistence("encode image", error)))?;
        if payload.len() > IMAGE_LIMIT - MAGIC.len() - 32 {
            return Err(stage(persistence(
                "encode image",
                "local image exceeds the size limit",
            )));
        }
        let mut file = tempfile::NamedTempFile::new_in(&self.directory)
            .map_err(|error| stage(persistence("stage image", error)))?;
        file.write_all(MAGIC)
            .and_then(|()| file.write_all(blake3::hash(&payload).as_bytes()))
            .and_then(|()| file.write_all(&payload))
            .and_then(|()| file.as_file().sync_all())
            .map_err(|error| stage(persistence("flush staged image", error)))?;
        file.persist(self.directory.join(IMAGE_NAME))
            .map_err(|error| stage(persistence("publish image", error.error)))?;
        File::open(&self.directory)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| SaveFailure {
                error: persistence("flush image directory", error),
                uncertain: true,
            })?;
        Ok(())
    }
}

fn ensure_private_directory(directory: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(directory)?;
    let metadata = fs::symlink_metadata(directory)?;
    if !metadata.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "local store path must be a directory",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "local store directory must be private",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use crate::{
        MergeRule, ReadView, VolumeAdmin, VolumeId, VolumePrivacy, VolumeReader, VolumeSpec,
        VolumeWriter, WriteOp,
    };

    use super::*;

    #[tokio::test]
    async fn local_restart_reopens_the_last_complete_publication_and_excludes_second_writer() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("volumes");
        let host = HostId([5; 32]);
        let volume = VolumeId([6; 16]);
        let first = LocalVolumeStore::open(&path, host).unwrap();
        assert!(matches!(
            LocalVolumeStore::open(&path, host),
            Err(StoreError::Persistence { .. })
        ));
        let mut spec = VolumeSpec {
            id: volume,
            privacy: VolumePrivacy::Strict,
            merge_rule: MergeRule::Fenced,
            archive_policies: Vec::new(),
        };
        assert!(matches!(
            first.open_volume(spec.clone()).await,
            Err(StoreError::Unsupported { .. })
        ));
        spec.privacy = VolumePrivacy::Standard;
        first.open_volume(spec).await.unwrap();
        let lease = first.acquire_lease(volume, 300).await.unwrap();
        let key = Bytes::from_static(b"proc");
        let value = Bytes::from_static(b"committed");
        let cursor = first
            .commit(
                &lease,
                None,
                vec![WriteOp::Put {
                    key: key.clone(),
                    value: value.clone(),
                    blobs: Vec::new(),
                }],
            )
            .await
            .unwrap();
        drop(first);
        let reopened = LocalVolumeStore::open(&path, host).unwrap();
        let view = reopened.open_view(volume).await.unwrap();
        assert_eq!(view.cursor(), &cursor);
        assert_eq!(view.get(&key).await.unwrap(), Some(value));
        drop(reopened);
        let mut corrupt = fs::read(path.join(IMAGE_NAME)).unwrap();
        *corrupt.last_mut().unwrap() ^= 1;
        fs::write(path.join(IMAGE_NAME), corrupt).unwrap();
        assert!(matches!(
            LocalVolumeStore::open(&path, host),
            Err(StoreError::Persistence { .. })
        ));
    }
}
