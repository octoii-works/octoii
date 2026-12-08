use std::ffi::{CString, OsStr};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::{
    ffi::OsStrExt,
    fs::{MetadataExt, OpenOptionsExt},
};
use std::path::{Component, Path, PathBuf};

use nix::libc;
use octoii_core::WorkspaceRegistration;
use octoii_protocol::window::{Screenshot, WindowError};

const MAX_PNG_BYTES: usize = 12 * 1024 * 1024;
const MAX_PIXELS: u64 = 16 * 1024 * 1024;

pub(super) struct ExportRoot {
    path: PathBuf,
    directory: File,
}

impl ExportRoot {
    pub(super) fn open(path: PathBuf) -> io::Result<Self> {
        let directory = open_directory(&path)?;
        Ok(Self { path, directory })
    }

    pub(super) fn try_clone(&self) -> io::Result<Self> {
        Ok(Self {
            path: self.path.clone(),
            directory: self.directory.try_clone()?,
        })
    }

    fn checked_directory(&self) -> Result<File, WindowError> {
        let named = fs::symlink_metadata(&self.path).map_err(|_| WindowError::UnauthorizedPath)?;
        let held = self.directory.metadata().map_err(host_error)?;
        if !named.is_dir() || (named.dev(), named.ino()) != (held.dev(), held.ino()) {
            return Err(WindowError::UnauthorizedPath);
        }
        self.directory.try_clone().map_err(host_error)
    }
}

fn open_directory(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(path)
}

pub(super) fn export(
    exports: &ExportRoot,
    workspace: Option<&WorkspaceRegistration>,
    path: Option<&Path>,
    width: u32,
    height: u32,
    png: &[u8],
) -> Result<Screenshot, WindowError> {
    validate_png(width, height, png)?;
    let generated = PathBuf::from(format!("stage-{:016x}.png", rand::random::<u64>()));
    let requested = path.unwrap_or(&generated);
    let (base, relative, root) = destination(exports, workspace, requested)?;
    let mut parts = relative.components().peekable();
    let mut dir = root;
    let file = loop {
        let Some(Component::Normal(part)) = parts.next() else {
            return Err(WindowError::UnauthorizedPath);
        };
        if parts.peek().is_none() {
            break cstring(part)?;
        }
        dir = open_at(
            dir.as_raw_fd(),
            &cstring(part)?,
            libc::O_RDONLY | libc::O_DIRECTORY,
            0,
        )
        .map_err(|_| WindowError::UnauthorizedPath)?;
    };
    publish(&dir, &file, png).map_err(host_error)?;
    Ok(Screenshot {
        path: base.join(relative),
        width,
        height,
    })
}

fn destination<'a>(
    exports: &'a ExportRoot,
    workspace: Option<&'a WorkspaceRegistration>,
    requested: &'a Path,
) -> Result<(&'a Path, &'a Path, File), WindowError> {
    if requested.is_relative() {
        return Ok((&exports.path, requested, exports.checked_directory()?));
    }
    if let Ok(relative) = requested.strip_prefix(&exports.path) {
        return Ok((&exports.path, relative, exports.checked_directory()?));
    }
    let workspace = workspace.ok_or(WindowError::UnauthorizedPath)?;
    let relative = requested
        .strip_prefix(&workspace.root)
        .map_err(|_| WindowError::UnauthorizedPath)?;
    let root = open_directory(&workspace.root).map_err(|_| WindowError::UnauthorizedPath)?;
    let metadata = root.metadata().map_err(host_error)?;
    if (metadata.dev(), metadata.ino()) != (workspace.identity.device, workspace.identity.inode) {
        return Err(WindowError::UnauthorizedPath);
    }
    Ok((&workspace.root, relative, root))
}

fn cstring(name: &OsStr) -> Result<CString, WindowError> {
    CString::new(name.as_bytes()).map_err(|_| WindowError::UnauthorizedPath)
}

fn open_at(dir: RawFd, name: &CString, flags: i32, mode: libc::c_uint) -> io::Result<File> {
    // SAFETY: the directory and C string live across openat. A successful call returns an owned FD.
    let fd = unsafe {
        libc::openat(
            dir,
            name.as_ptr(),
            flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            mode,
        )
    };
    if fd < 0 {
        Err(io::Error::last_os_error())
    } else {
        // SAFETY: openat returned a new descriptor which is transferred to File exactly once.
        Ok(unsafe { File::from_raw_fd(fd) })
    }
}

struct Unpublished<'a> {
    directory: &'a File,
    name: CString,
}

impl Unpublished<'_> {
    fn unlink(&self) -> io::Result<()> {
        // SAFETY: the directory and C string remain valid for this call.
        let result = unsafe { libc::unlinkat(self.directory.as_raw_fd(), self.name.as_ptr(), 0) };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

impl Drop for Unpublished<'_> {
    fn drop(&mut self) {
        let _ = self.unlink();
    }
}

fn publish(directory: &File, file: &CString, png: &[u8]) -> io::Result<()> {
    let name = CString::new(format!(".capture-{:016x}", rand::random::<u64>()))
        .expect("ASCII temporary name");
    let dir = directory.as_raw_fd();
    let mut output = open_at(
        dir,
        &name,
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        0o600,
    )?;
    let unpublished = Unpublished { directory, name };
    output.write_all(png)?;
    output.sync_all()?;
    // SAFETY: both C strings and the directory handle remain valid. linkat publishes without replacing.
    if unsafe { libc::linkat(dir, unpublished.name.as_ptr(), dir, file.as_ptr(), 0) } != 0 {
        return Err(io::Error::last_os_error());
    }
    unpublished.unlink()?;
    directory.sync_all()
}

fn validate_png(width: u32, height: u32, png: &[u8]) -> Result<(), WindowError> {
    if width == 0
        || height == 0
        || u64::from(width) * u64::from(height) > MAX_PIXELS
        || png.len() > MAX_PNG_BYTES
        || !png.ends_with(b"\0\0\0\0IEND\xaeB`\x82")
    {
        return Err(WindowError::CaptureUnavailable);
    }
    let decoder = png::Decoder::new_with_limits(
        io::Cursor::new(png),
        png::Limits {
            bytes: MAX_PNG_BYTES,
        },
    );
    let mut reader = decoder
        .read_info()
        .map_err(|_| WindowError::CaptureUnavailable)?;
    let info = reader.info();
    if (info.width, info.height) != (width, height)
        || info.animation_control().is_some()
        || info.bit_depth != png::BitDepth::Eight
    {
        return Err(WindowError::CaptureUnavailable);
    }
    let mut pixels = vec![
        0;
        reader
            .output_buffer_size()
            .ok_or(WindowError::CaptureUnavailable)?
    ];
    reader
        .next_frame(&mut pixels)
        .map_err(|_| WindowError::CaptureUnavailable)?;
    reader.finish().map_err(|_| WindowError::CaptureUnavailable)
}

fn host_error(error: io::Error) -> WindowError {
    WindowError::Host {
        message: error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use super::*;

    const PNG: &[u8] = b"\x89\x50\x4e\x47\x0d\x0a\x1a\x0a\x00\x00\x00\x0d\x49\x48\x44\x52\x00\x00\x00\x01\x00\x00\x00\x01\x08\x02\x00\x00\x00\x90\x77\x53\xde\x00\x00\x00\x0c\x49\x44\x41\x54\x78\x9c\x63\x50\x68\x70\x00\x00\x01\xa4\x00\xe1\xad\xd3\xa7\x81\x00\x00\x00\x00\x49\x45\x4e\x44\xae\x42\x60\x82";

    #[test]
    fn capture_rejects_path_escape_and_symlinks_and_cleans_failed_publish() {
        let root = tempfile::tempdir().unwrap();
        let export_dir = root.path().join("exports");
        fs::create_dir(&export_dir).unwrap();
        symlink(root.path(), export_dir.join("link")).unwrap();
        let exports = ExportRoot::open(export_dir.clone()).unwrap();
        for path in [Path::new("../escaped.png"), Path::new("link/escaped.png")] {
            assert_eq!(
                export(&exports, None, Some(path), 1, 1, PNG),
                Err(WindowError::UnauthorizedPath)
            );
        }
        assert_eq!(
            export(
                &exports,
                None,
                Some(Path::new("truncated.png")),
                1,
                1,
                &PNG[..24]
            ),
            Err(WindowError::CaptureUnavailable)
        );
        let path = Path::new("ok.png");
        let screenshot = export(&exports, None, Some(path), 1, 1, PNG).unwrap();
        assert_eq!(fs::read(screenshot.path).unwrap(), PNG);
        assert!(export(&exports, None, Some(path), 1, 1, PNG).is_err());
        assert_eq!(fs::read_dir(&export_dir).unwrap().count(), 2);
        assert!(!root.path().join("escaped.png").exists());
        fs::rename(&export_dir, root.path().join("old-exports")).unwrap();
        fs::create_dir(&export_dir).unwrap();
        assert_eq!(
            export(&exports, None, Some(path), 1, 1, PNG),
            Err(WindowError::UnauthorizedPath)
        );
    }
}
