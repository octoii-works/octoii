//! Descriptor-relative regular file access.

use std::{
    ffi::{CStr, CString, OsStr},
    fs::{File, Metadata},
    io::{self, Read},
    mem::MaybeUninit,
    os::{
        fd::{AsRawFd, BorrowedFd, FromRawFd, RawFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::Path,
};

/// Read a bounded regular file below an independently authorized directory.
///
/// Absolute paths, noncanonical path components, and symlinks are rejected.
/// A size that exceeds `max_bytes` returns `InvalidData`. A non-regular entry
/// or a changed inode returns `PermissionDenied`.
pub fn read_regular_bounded(
    dir_fd: BorrowedFd<'_>,
    rel_path: &Path,
    max_bytes: usize,
) -> io::Result<Vec<u8>> {
    read_regular_bounded_checked(dir_fd, rel_path, max_bytes, |_| Ok(()))
}

/// Like [`read_regular_bounded`], with caller policy checked on the very file
/// descriptor that supplies the bytes.
pub fn read_regular_bounded_checked(
    dir_fd: BorrowedFd<'_>,
    rel_path: &Path,
    max_bytes: usize,
    check: impl FnOnce(&Metadata) -> io::Result<()>,
) -> io::Result<Vec<u8>> {
    if rel_path
        .as_os_str()
        .as_bytes()
        .split(|&byte| byte == b'/')
        .any(|part| part.is_empty() || matches!(part, b"." | b"..") || part.contains(&0))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a canonical relative file path",
        ));
    }
    let parent = rel_path.parent().expect("validated file path");
    let name = component_name(rel_path.file_name().expect("validated file name"));
    let parent = walk_directories(dir_fd.as_raw_fd(), parent).map_err(entry_error)?;
    let (file, metadata) = open_regular_at(parent.as_raw_fd(), &name, FileAccess::Read)?;
    check(&metadata)?;
    read_bounded(file, &metadata, max_bytes)
}

pub(crate) fn component_name(name: &OsStr) -> CString {
    CString::new(name.as_bytes()).expect("validated path has no NUL")
}

pub(crate) fn walk_directories(start: RawFd, relative: &Path) -> io::Result<File> {
    let mut parts = relative.iter();
    let mut directory = match parts.next() {
        Some(part) => open_directory_at(start, &component_name(part))?,
        // A fresh directory descriptor has its own enumeration offset.
        None => open_directory_at(start, c".")?,
    };
    for part in parts {
        directory = open_directory_at(directory.as_raw_fd(), &component_name(part))?;
    }
    Ok(directory)
}

pub(crate) fn open_directory_at(parent: RawFd, name: &CStr) -> io::Result<File> {
    open_at(parent, name, libc::O_RDONLY | libc::O_DIRECTORY)
}

#[derive(Clone, Copy)]
pub(crate) enum FileAccess {
    Read,
    Write,
}

pub(crate) fn open_regular_at(
    parent: RawFd,
    name: &CStr,
    access: FileAccess,
) -> io::Result<(File, Metadata)> {
    let (file, metadata) = open_leaf(parent, name, access)?;
    // Only the now-verified regular inode may switch back to blocking I/O.
    // SAFETY: both fcntl calls operate on a live, exclusively owned descriptor.
    let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
    if flags < 0
        || unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK) } < 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok((file, metadata))
}

#[cfg(target_os = "linux")]
fn open_leaf(parent: RawFd, name: &CStr, access: FileAccess) -> io::Result<(File, Metadata)> {
    use std::os::unix::fs::OpenOptionsExt;

    let descriptor = match open_at(parent, name, libc::O_PATH) {
        Ok(descriptor) => descriptor,
        Err(error)
            if error.kind() == io::ErrorKind::NotFound && matches!(access, FileAccess::Write) =>
        {
            return create_regular(parent, name);
        }
        Err(error) => return Err(entry_error(error)),
    };
    let expected = descriptor.metadata()?;
    if !expected.is_file() {
        return Err(not_regular());
    }
    // O_PATH pins the inode without invoking its open handler. The procfs
    // link names the verified inode for as long as this descriptor stays open.
    let mut options = std::fs::OpenOptions::new();
    match access {
        FileAccess::Read => options.read(true),
        FileAccess::Write => options.write(true),
    };
    let file = options
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(format!("/proc/self/fd/{}", descriptor.as_raw_fd()))?;
    verify_opened(file, expected.dev(), expected.ino())
}

#[cfg(not(target_os = "linux"))]
fn open_leaf(parent: RawFd, name: &CStr, access: FileAccess) -> io::Result<(File, Metadata)> {
    let expected = match entry_stat(parent, name)? {
        Some(stat) if stat.st_mode & libc::S_IFMT == libc::S_IFREG => stat,
        Some(_) => return Err(not_regular()),
        None if matches!(access, FileAccess::Write) => return create_regular(parent, name),
        None => return Err(io::ErrorKind::NotFound.into()),
    };
    let flags = match access {
        FileAccess::Read => libc::O_RDONLY,
        FileAccess::Write => libc::O_WRONLY,
    };
    let file = open_at(parent, name, flags | libc::O_NOCTTY).map_err(entry_error)?;
    verify_opened(file, expected.st_dev as u64, expected.st_ino as u64)
}

fn verify_opened(file: File, device: u64, inode: u64) -> io::Result<(File, Metadata)> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || (metadata.dev(), metadata.ino()) != (device, inode) {
        return Err(not_regular());
    }
    Ok((file, metadata))
}

fn create_regular(parent: RawFd, name: &CStr) -> io::Result<(File, Metadata)> {
    let file = open_at(parent, name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)
        .map_err(entry_error)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(not_regular());
    }
    Ok((file, metadata))
}

fn not_regular() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "entry is not the same regular file",
    )
}

fn entry_error(error: io::Error) -> io::Error {
    match error.raw_os_error() {
        Some(libc::ELOOP | libc::ENOTDIR | libc::EISDIR) => not_regular(),
        _ => error,
    }
}

fn open_at(parent: RawFd, name: &CStr, flags: libc::c_int) -> io::Result<File> {
    let flags = flags | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    loop {
        // SAFETY: name is NUL-terminated. Mode is used only with O_CREAT.
        let fd = unsafe { libc::openat(parent, name.as_ptr(), flags, 0o600 as libc::c_int) };
        if fd >= 0 {
            // SAFETY: openat returned a new owned descriptor.
            return Ok(unsafe { File::from_raw_fd(fd) });
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

pub(crate) fn entry_stat(parent: RawFd, name: &CStr) -> io::Result<Option<libc::stat>> {
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: name is NUL-terminated and stat is writable for the syscall.
    if unsafe {
        libc::fstatat(
            parent,
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } == 0
    {
        // SAFETY: fstatat initialized stat on success.
        return Ok(Some(unsafe { stat.assume_init() }));
    }
    let error = io::Error::last_os_error();
    match error.kind() {
        io::ErrorKind::NotFound => Ok(None),
        _ => Err(error),
    }
}

pub(crate) fn read_bounded(
    file: File,
    metadata: &Metadata,
    max_bytes: usize,
) -> io::Result<Vec<u8>> {
    let overflow = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "regular file exceeds its byte limit",
        )
    };
    let limit = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    if metadata.len() > limit {
        return Err(overflow());
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(overflow());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        os::{fd::AsFd, unix::fs::symlink},
    };

    #[test]
    fn bounded_reader_uses_the_pinned_directory_and_same_file_metadata() {
        let temp = tempfile::tempdir().unwrap();
        let original = temp.path().join("root");
        let moved = temp.path().join("moved");
        fs::create_dir(&original).unwrap();
        fs::write(original.join("file"), b"original").unwrap();
        fs::hard_link(original.join("file"), original.join("alias")).unwrap();
        let directory = File::open(&original).unwrap();
        fs::rename(&original, &moved).unwrap();
        fs::create_dir(&original).unwrap();
        fs::write(original.join("file"), b"replacement").unwrap();

        assert_eq!(
            read_regular_bounded(directory.as_fd(), Path::new("file"), 8).unwrap(),
            b"original"
        );
        let error =
            read_regular_bounded_checked(directory.as_fd(), Path::new("file"), 8, |metadata| {
                assert_eq!((metadata.dev(), metadata.ino()), {
                    let pinned = fs::metadata(moved.join("file")).unwrap();
                    (pinned.dev(), pinned.ino())
                });
                if metadata.nlink() != 1 {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        "hard links are forbidden",
                    ));
                }
                Ok(())
            })
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(
            read_regular_bounded(directory.as_fd(), Path::new("file"), 7)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            read_regular_bounded(directory.as_fd(), Path::new("missing"), 8)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
    }

    #[test]
    fn regular_leaf_verification_rejects_a_replacement_inode() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("file");
        fs::write(&path, b"original").unwrap();
        let original = File::open(&path).unwrap();
        let expected = original.metadata().unwrap();
        fs::rename(&path, temp.path().join("original")).unwrap();
        fs::write(&path, b"replacement").unwrap();
        let error =
            verify_opened(File::open(&path).unwrap(), expected.dev(), expected.ino()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn bounded_reader_rejects_symlinks_devices_and_a_fifo_without_a_writer() {
        let temp = tempfile::tempdir().unwrap();
        let root = File::open(temp.path()).unwrap();
        let fifo = component_name(temp.path().join("pipe").as_os_str());
        // SAFETY: fifo names a fresh path in the private fixture.
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        fs::write(temp.path().join("file"), b"data").unwrap();
        symlink("file", temp.path().join("link")).unwrap();
        for name in ["pipe", "link"] {
            assert_eq!(
                read_regular_bounded(root.as_fd(), Path::new(name), 8)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::PermissionDenied
            );
        }
        for path in ["../file", "/file", "./file", "file/"] {
            assert_eq!(
                read_regular_bounded(root.as_fd(), Path::new(path), 8)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidInput
            );
        }
        let devices = File::open("/dev").unwrap();
        assert_eq!(
            read_regular_bounded(devices.as_fd(), Path::new("null"), 8)
                .unwrap_err()
                .kind(),
            io::ErrorKind::PermissionDenied
        );
    }
}
