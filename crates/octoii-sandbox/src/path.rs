use std::cmp::Reverse;
use std::ffi::{CStr, CString, OsStr};
use std::fs::File;
use std::io::{self, Read, Write};
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
#[cfg(target_os = "linux")]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::ptr::NonNull;

use bytes::Bytes;
use globset::{GlobBuilder, GlobMatcher};
use memchr::memmem::Finder;

use crate::{GrepMatch, Result, SandboxError};

const MAX_FILE_BYTES: usize = 64 * 1024 * 1024;
const MAX_RESULT_BYTES: usize = 64 * 1024 * 1024;
const MAX_WALK_DEPTH: usize = 128;

/// Directory capabilities addressed by absolute path. Each root stays bound to
/// its opened directory even if the original path is renamed or replaced.
#[derive(Debug)]
pub struct PathPolicy {
    roots: Vec<Root>,
}

#[derive(Debug)]
struct Root {
    path: PathBuf,
    directory: File,
}

impl PathPolicy {
    /// Opens absolute roots one component at a time. All root components must
    /// be real directories. Overlapping paths use the most specific root.
    pub fn new(roots: impl IntoIterator<Item = PathBuf>) -> Result<Self> {
        let filesystem = open_directory_at(libc::AT_FDCWD, c"/")?;
        let mut opened = Vec::new();
        for path in roots {
            validate_path(&path)?;
            let directory = walk_directories(
                filesystem.as_raw_fd(),
                path.strip_prefix("/").expect("validated absolute path"),
            )
            .map_err(|error| path_error(error, &path))?;
            opened.push(Root {
                path: path.components().collect(),
                directory,
            });
        }
        opened.sort_by_key(|root| Reverse(root.path.as_os_str().len()));
        Ok(Self { roots: opened })
    }

    /// Returns metadata from the same directory capability used to open a cwd.
    pub fn directory_metadata(&self, path: &Path) -> Result<std::fs::Metadata> {
        Ok(self.open_dir(path)?.metadata()?)
    }

    /// Reads up to 64 MiB from a regular file at an absolute allowed path.
    pub fn read_file(&self, path: &Path) -> Result<Bytes> {
        let (parent, name) = self.open_parent(path)?;
        let file = open_regular(parent.as_raw_fd(), &name, path, FileAccess::Read)?;
        read_bounded(file)
    }

    /// Writes up to 64 MiB to a regular file at an absolute allowed path.
    /// Creates a missing file with mode `0600` subject to the process umask.
    /// Updates existing files in place. I/O errors may leave a partial write.
    pub fn write_file(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        let (parent, name) = self.open_parent(path)?;
        if bytes.len() > MAX_FILE_BYTES {
            return Err(SandboxError::Overflow);
        }
        let mut file = open_regular(parent.as_raw_fd(), &name, path, FileAccess::Write)?;
        file.write_all(bytes)?;
        file.set_len(bytes.len() as u64)?;
        Ok(())
    }

    /// Lists matching regular files and directories under an absolute allowed
    /// root, sorted by path. Patterns are relative and use shell component
    /// matching (`*`, `?`, brackets, backslash escapes). A whole `**` component
    /// matches zero or more components. Wildcards skip leading dots, and a
    /// trailing slash selects directories. Traversal and result size are bounded.
    pub fn glob(&self, root: &Path, pattern: &str) -> Result<Vec<PathBuf>> {
        let directory = self.open_dir(root)?;
        let pattern = GlobPattern::new(pattern)?;
        let mut matches = Vec::new();
        let mut result_bytes = 0;
        walk(
            directory,
            &mut root.components().collect(),
            &pattern.start(),
            &mut |entry, states| {
                let next = pattern.advance(states, entry.name);
                let (complete, pending) = next.split_last().expect("glob has an end state");
                if *complete && (!pattern.directories_only || entry.kind == EntryKind::Directory) {
                    charge_result(&mut result_bytes, entry.path, size_of::<PathBuf>())?;
                    matches.push(entry.path.to_owned());
                }
                Ok(pending.contains(&true).then_some(next))
            },
            0,
        )?;
        matches.sort_unstable();
        Ok(matches)
    }

    /// Searches regular files recursively for a byte substring. Matches are
    /// sorted by path and 1-based line number. Line bytes exclude the LF
    /// delimiter, and an empty needle matches every line. File size, traversal
    /// depth, and result size are bounded.
    pub fn grep(&self, root: &Path, needle: &[u8]) -> Result<Vec<GrepMatch>> {
        let directory = self.open_dir(root)?;
        let finder = Finder::new(needle);
        let mut matches = Vec::new();
        let mut result_bytes = 0;
        walk(
            directory,
            &mut root.components().collect(),
            &(),
            &mut |entry, &()| {
                if entry.kind == EntryKind::Directory {
                    return Ok(Some(()));
                }
                let file =
                    match open_regular(entry.parent, entry.name, entry.path, FileAccess::Read) {
                        Ok(file) => file,
                        Err(SandboxError::Denied(_)) => return Ok(None),
                        Err(SandboxError::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
                            return Ok(None);
                        }
                        Err(error) => return Err(error),
                    };
                let contents = read_bounded(file)?;
                for (index, line) in contents.split_inclusive(|&byte| byte == b'\n').enumerate() {
                    let line = line.strip_suffix(b"\n").unwrap_or(line);
                    if finder.find(line).is_some() {
                        charge_result(
                            &mut result_bytes,
                            entry.path,
                            size_of::<GrepMatch>() + line.len(),
                        )?;
                        matches.push(GrepMatch {
                            path: entry.path.to_owned(),
                            line: index as u64 + 1,
                            bytes: Bytes::copy_from_slice(line),
                        });
                    }
                }
                Ok(None)
            },
            0,
        )?;
        matches.sort_unstable_by(|a, b| a.path.cmp(&b.path).then(a.line.cmp(&b.line)));
        Ok(matches)
    }

    pub(crate) fn open_dir(&self, path: &Path) -> Result<File> {
        let (root, relative) = self.resolve(path)?;
        walk_directories(root, relative).map_err(|error| path_error(error, path))
    }

    fn open_parent(&self, path: &Path) -> Result<(File, CString)> {
        let (root, relative) = self.resolve(path)?;
        let last = path
            .as_os_str()
            .as_bytes()
            .rsplit(|&byte| byte == b'/')
            .next();
        let (Some(parent), Some(name)) = (relative.parent(), relative.file_name()) else {
            return Err(denied(path));
        };
        if last != Some(name.as_bytes()) {
            return Err(denied(path));
        }
        let directory = walk_directories(root, parent).map_err(|error| path_error(error, path))?;
        Ok((directory, component_name(name)))
    }

    fn resolve<'a>(&self, path: &'a Path) -> Result<(RawFd, &'a Path)> {
        validate_path(path)?;
        self.roots
            .iter()
            .find_map(|root| {
                let relative = path.strip_prefix(&root.path).ok()?;
                Some((root.directory.as_raw_fd(), relative))
            })
            .ok_or_else(|| denied(path))
    }
}

fn validate_path(path: &Path) -> Result<()> {
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return Err(denied(path));
    }
    if path.as_os_str().as_bytes().contains(&0) {
        return Err(SandboxError::Invalid("path contains NUL"));
    }
    Ok(())
}

fn denied(path: &Path) -> SandboxError {
    SandboxError::Denied(path.to_owned())
}

fn path_error(error: io::Error, path: &Path) -> SandboxError {
    match error.raw_os_error() {
        Some(libc::ELOOP | libc::ENOTDIR | libc::EISDIR) => denied(path),
        _ => error.into(),
    }
}

fn component_name(name: &OsStr) -> CString {
    CString::new(name.as_bytes()).expect("validated path has no NUL")
}

fn walk_directories(start: RawFd, relative: &Path) -> io::Result<File> {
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

fn open_directory_at(parent: RawFd, name: &CStr) -> io::Result<File> {
    open_at(parent, name, libc::O_RDONLY | libc::O_DIRECTORY)
}

#[derive(Clone, Copy)]
enum FileAccess {
    Read,
    Write,
}

fn open_regular(parent: RawFd, name: &CStr, path: &Path, access: FileAccess) -> Result<File> {
    let file = open_leaf(parent, name, path, access)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(denied(path));
    }
    if matches!(access, FileAccess::Read) && metadata.len() > MAX_FILE_BYTES as u64 {
        return Err(SandboxError::Overflow);
    }
    Ok(file)
}

#[cfg(target_os = "linux")]
fn open_leaf(parent: RawFd, name: &CStr, path: &Path, access: FileAccess) -> Result<File> {
    let descriptor = match open_at(parent, name, libc::O_PATH) {
        Ok(descriptor) => descriptor,
        Err(error)
            if error.kind() == io::ErrorKind::NotFound && matches!(access, FileAccess::Write) =>
        {
            return open_at(parent, name, libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL)
                .map_err(|error| path_error(error, path));
        }
        Err(error) => return Err(path_error(error, path)),
    };
    let metadata = descriptor.metadata()?;
    if !metadata.is_file() {
        return Err(denied(path));
    }
    // O_PATH pins the inode without invoking its open handler. The procfs link
    // names the verified inode for as long as we hold the descriptor.
    let mut options = std::fs::OpenOptions::new();
    match access {
        FileAccess::Read => options.read(true),
        FileAccess::Write => options.write(true),
    };
    let file = options
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(format!("/proc/self/fd/{}", descriptor.as_raw_fd()))?;
    let opened = file.metadata()?;
    if (opened.dev(), opened.ino()) != (metadata.dev(), metadata.ino()) {
        return Err(denied(path));
    }
    Ok(file)
}

#[cfg(not(target_os = "linux"))]
fn open_leaf(parent: RawFd, name: &CStr, path: &Path, access: FileAccess) -> Result<File> {
    // Reject special files before opening them. The later descriptor check is
    // authoritative because an entry can change between these syscalls.
    let create = match entry_mode(parent, name)? {
        Some(libc::S_IFREG) => 0,
        None if matches!(access, FileAccess::Write) => libc::O_CREAT | libc::O_EXCL,
        None => return Err(io::Error::from(io::ErrorKind::NotFound).into()),
        Some(_) => return Err(denied(path)),
    };
    let flags = match access {
        FileAccess::Read => libc::O_RDONLY,
        FileAccess::Write => libc::O_WRONLY | create,
    };
    open_at(parent, name, flags | libc::O_NOCTTY).map_err(|error| path_error(error, path))
}

fn open_at(parent: RawFd, name: &CStr, flags: libc::c_int) -> io::Result<File> {
    let flags = flags | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;
    loop {
        // SAFETY: `name` is NUL-terminated, and the supplied mode is used for O_CREAT.
        let fd = unsafe { libc::openat(parent, name.as_ptr(), flags, 0o600 as libc::c_int) };
        if fd >= 0 {
            // SAFETY: openat returned a fresh owned descriptor.
            return Ok(unsafe { File::from_raw_fd(fd) });
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

fn entry_mode(parent: RawFd, name: &CStr) -> io::Result<Option<libc::mode_t>> {
    let mut stat = MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `name` is NUL-terminated and `stat` is writable for the syscall.
    if unsafe {
        libc::fstatat(
            parent,
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } == 0
    {
        // SAFETY: fstatat initialized the output on success.
        return Ok(Some(unsafe { stat.assume_init() }.st_mode & libc::S_IFMT));
    }
    let error = io::Error::last_os_error();
    match error.kind() {
        io::ErrorKind::NotFound => Ok(None),
        _ => Err(error),
    }
}

fn read_bounded(file: File) -> Result<Bytes> {
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err(SandboxError::Overflow);
    }
    Ok(Bytes::from(bytes))
}

fn charge_result(total: &mut usize, path: &Path, bytes: usize) -> Result<()> {
    *total = total
        .checked_add(path.as_os_str().len())
        .and_then(|size| size.checked_add(bytes))
        .filter(|&size| size <= MAX_RESULT_BYTES)
        .ok_or(SandboxError::Overflow)?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EntryKind {
    Directory,
    Regular,
}

struct Entry<'a> {
    parent: RawFd,
    name: &'a CStr,
    path: &'a Path,
    kind: EntryKind,
}

fn walk<State>(
    directory: File,
    path: &mut PathBuf,
    state: &State,
    visit: &mut impl FnMut(Entry<'_>, &State) -> Result<Option<State>>,
    depth: usize,
) -> Result<()> {
    if depth >= MAX_WALK_DEPTH {
        return Err(SandboxError::Overflow);
    }
    let parent = directory.as_raw_fd();
    let mut entries = DirectoryStream::new(directory)?;
    while let Some(name) = entries.next_name()? {
        let kind = match entry_mode(parent, name)? {
            Some(libc::S_IFDIR) => EntryKind::Directory,
            Some(libc::S_IFREG) => EntryKind::Regular,
            _ => continue,
        };
        path.push(OsStr::from_bytes(name.to_bytes()));
        let next = visit(
            Entry {
                parent,
                name,
                path,
                kind,
            },
            state,
        )?;
        if kind == EntryKind::Directory
            && let Some(next) = next
        {
            match open_directory_at(parent, name) {
                Ok(child) => walk(child, path, &next, visit, depth + 1)?,
                Err(error)
                    if matches!(
                        error.raw_os_error(),
                        Some(libc::ENOENT | libc::ENOTDIR | libc::ELOOP)
                    ) => {}
                Err(error) => return Err(error.into()),
            }
        }
        path.pop();
    }
    Ok(())
}

struct DirectoryStream(NonNull<libc::DIR>);

impl DirectoryStream {
    fn new(directory: File) -> io::Result<Self> {
        // SAFETY: the supplied descriptor is an owned, open directory.
        let stream = unsafe { libc::fdopendir(directory.as_raw_fd()) };
        let stream = NonNull::new(stream).ok_or_else(io::Error::last_os_error)?;
        // fdopendir now owns the descriptor and closedir will release it.
        let _ = directory.into_raw_fd();
        Ok(Self(stream))
    }

    fn next_name(&mut self) -> io::Result<Option<&CStr>> {
        loop {
            // SAFETY: errno belongs to this thread. The returned dirent remains
            // valid until the next call on this stream or until it is closed.
            let name = unsafe {
                *errno_ptr() = 0;
                let entry = libc::readdir(self.0.as_ptr());
                if entry.is_null() {
                    return match *errno_ptr() {
                        0 => Ok(None),
                        error => Err(io::Error::from_raw_os_error(error)),
                    };
                }
                CStr::from_ptr((&raw const (*entry).d_name).cast())
            };
            if !matches!(name.to_bytes(), b"." | b"..") {
                return Ok(Some(name));
            }
        }
    }
}

impl Drop for DirectoryStream {
    fn drop(&mut self) {
        // SAFETY: this stream was opened by fdopendir and is closed once.
        unsafe { libc::closedir(self.0.as_ptr()) };
    }
}

#[cfg(any(target_os = "illumos", target_os = "solaris"))]
use libc::___errno as errno_ptr;
#[cfg(any(
    target_os = "android",
    target_os = "cygwin",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "nuttx",
    target_env = "newlib",
))]
use libc::__errno as errno_ptr;
#[cfg(any(
    target_os = "linux",
    target_os = "dragonfly",
    target_os = "emscripten",
    target_os = "hurd",
    target_os = "l4re",
    target_os = "redox",
))]
use libc::__errno_location as errno_ptr;
#[cfg(any(target_vendor = "apple", target_os = "freebsd"))]
use libc::__error as errno_ptr;
#[cfg(any(target_os = "nto", target_os = "qnx"))]
use libc::__get_errno_ptr as errno_ptr;
#[cfg(target_os = "aix")]
use libc::_Errno as errno_ptr;
#[cfg(target_os = "haiku")]
use libc::_errnop as errno_ptr;

struct GlobPattern {
    components: Vec<GlobComponent>,
    directories_only: bool,
}

enum GlobComponent {
    Recursive,
    Shell {
        matcher: Box<GlobMatcher>,
        leading_dot: bool,
    },
}

impl GlobPattern {
    fn new(pattern: &str) -> Result<Self> {
        if pattern.starts_with('/') {
            return Err(SandboxError::Invalid("glob requires a relative pattern"));
        }
        let mut parts = Vec::new();
        for part in pattern.split('/') {
            match part {
                "" | "." => {}
                ".." => {
                    return Err(SandboxError::Invalid(
                        "glob pattern contains parent traversal",
                    ));
                }
                "**" => parts.push(GlobComponent::Recursive),
                _ => {
                    if part.as_bytes().contains(&0) {
                        return Err(SandboxError::Invalid("glob pattern contains NUL"));
                    }
                    let glob = GlobBuilder::new(part)
                        .literal_separator(true)
                        .backslash_escape(true)
                        .build()
                        .map_err(|_| SandboxError::Invalid("invalid glob component"))?;
                    parts.push(GlobComponent::Shell {
                        matcher: Box::new(glob.compile_matcher()),
                        leading_dot: part.starts_with('.') || part.starts_with("\\."),
                    });
                }
            }
        }
        if parts.is_empty() {
            return Err(SandboxError::Invalid("glob pattern is empty"));
        }
        Ok(Self {
            components: parts,
            directories_only: pattern.ends_with('/'),
        })
    }

    fn start(&self) -> Vec<bool> {
        let mut states = vec![false; self.components.len() + 1];
        states[0] = true;
        self.skip_recursive(&mut states);
        states
    }

    fn advance(&self, states: &[bool], name: &CStr) -> Vec<bool> {
        let mut next = vec![false; states.len()];
        for (index, component) in self.components.iter().enumerate() {
            if !states[index] {
                continue;
            }
            match component {
                GlobComponent::Recursive if !name.to_bytes().starts_with(b".") => {
                    next[index] = true;
                }
                GlobComponent::Recursive => {}
                GlobComponent::Shell {
                    matcher,
                    leading_dot,
                } => {
                    let bytes = name.to_bytes();
                    next[index + 1] |= (*leading_dot || !bytes.starts_with(b"."))
                        && matcher.is_match(Path::new(OsStr::from_bytes(bytes)));
                }
            }
        }
        self.skip_recursive(&mut next);
        next
    }

    fn skip_recursive(&self, states: &mut [bool]) {
        for (index, component) in self.components.iter().enumerate() {
            if states[index] && matches!(component, GlobComponent::Recursive) {
                states[index + 1] = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    use tempfile::{TempDir, tempdir};

    use super::*;

    fn fixture() -> (TempDir, PathBuf) {
        let temp = tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        (temp, root)
    }

    #[test]
    fn creates_and_replaces_regular_files() {
        let (_temp, root) = fixture();
        fs::create_dir(root.join("nested")).unwrap();
        let policy = PathPolicy::new([root.clone()]).unwrap();
        let path = root.join("nested/file");

        policy.write_file(&path, b"initial content").unwrap();
        assert_eq!(policy.read_file(&path).unwrap(), b"initial content"[..]);
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);

        policy.write_file(&path, b"new").unwrap();
        assert_eq!(policy.read_file(&path).unwrap(), b"new"[..]);
        policy.write_file(&path, b"").unwrap();
        assert!(policy.read_file(&path).unwrap().is_empty());
        assert!(matches!(
            policy.read_file(&root.join("missing")),
            Err(SandboxError::Io(error)) if error.kind() == io::ErrorKind::NotFound
        ));
    }

    #[test]
    fn denies_paths_outside_roots_symlinks_and_special_files() {
        let (_temp, base) = fixture();
        let root = base.join("allowed");
        let outside = base.join("allowed-sibling");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&outside).unwrap();
        let secret = outside.join("secret");
        fs::write(&secret, b"original").unwrap();
        symlink(&secret, root.join("file-link")).unwrap();
        symlink(&outside, root.join("dir-link")).unwrap();
        let fifo = root.join("pipe");
        let fifo_name = component_name(fifo.as_os_str());
        // SAFETY: the C string is a valid path in the temporary fixture.
        assert_eq!(unsafe { libc::mkfifo(fifo_name.as_ptr(), 0o600) }, 0);

        let policy = PathPolicy::new([root.clone()]).unwrap();
        for path in [
            secret.clone(),
            root.join("../allowed-sibling/secret"),
            root.join("file-link"),
            root.join("dir-link/secret"),
            root.clone(),
            fifo,
            PathBuf::from("file-link"),
        ] {
            assert!(matches!(policy.read_file(&path), Err(SandboxError::Denied(p)) if p == path));
            assert!(
                matches!(policy.write_file(&path, b"new"), Err(SandboxError::Denied(p)) if p == path)
            );
        }
        assert_eq!(fs::read(&secret).unwrap(), b"original");
        assert!(matches!(
            PathPolicy::new([root.join("dir-link")]),
            Err(SandboxError::Denied(_))
        ));
        assert!(matches!(
            PathPolicy::new([root.join("dir-link/subdir")]),
            Err(SandboxError::Denied(_))
        ));
        assert!(matches!(
            policy.grep(&root.join("dir-link"), b"original"),
            Err(SandboxError::Denied(_))
        ));
        assert!(matches!(
            policy.read_file(&root.join("invalid\0name")),
            Err(SandboxError::Invalid(_))
        ));
        assert!(policy.glob(&root, "**/*").unwrap().is_empty());
        assert!(policy.grep(&root, b"original").unwrap().is_empty());

        let dev = Path::new("/dev").canonicalize().unwrap();
        let devices = PathPolicy::new([dev.clone()]).unwrap();
        assert!(matches!(
            devices.read_file(&dev.join("null")),
            Err(SandboxError::Denied(_))
        ));
    }

    #[test]
    fn holds_root_identity_across_renames() {
        let (_temp, base) = fixture();
        let root = base.join("allowed");
        let moved = base.join("moved");
        fs::create_dir_all(root.join("subdir")).unwrap();
        fs::write(root.join("subdir/data"), b"anchored").unwrap();
        let policy = PathPolicy::new([root.clone()]).unwrap();

        fs::rename(&root, &moved).unwrap();
        fs::create_dir_all(root.join("subdir")).unwrap();
        fs::write(root.join("subdir/data"), b"replacement").unwrap();

        let data = root.join("subdir/data");
        assert_eq!(policy.read_file(&data).unwrap(), b"anchored"[..]);
        assert_eq!(policy.grep(&root, b"anchored").unwrap()[0].path, data);
        assert_eq!(
            policy.glob(&root, "**/data").unwrap(),
            std::slice::from_ref(&data)
        );
        policy.write_file(&data, b"new").unwrap();
        assert_eq!(fs::read(moved.join("subdir/data")).unwrap(), b"new");
        assert_eq!(fs::read(&data).unwrap(), b"replacement");
    }

    #[test]
    fn glob_matches_components_in_sorted_order() {
        let (_temp, root) = fixture();
        fs::create_dir_all(root.join("src/deep")).unwrap();
        for path in [
            "src/t1a.rs",
            "src/deep/t2b.rs",
            "src/t3c.rs",
            ".hidden",
            "literal*",
        ] {
            fs::write(root.join(path), b"").unwrap();
        }
        let policy = PathPolicy::new([root.clone()]).unwrap();
        assert_eq!(
            policy.glob(&root, "src/**/**/t[12]?.rs").unwrap(),
            [root.join("src/deep/t2b.rs"), root.join("src/t1a.rs")]
        );
        assert_eq!(policy.glob(&root, "*/").unwrap(), [root.join("src")]);
        assert_eq!(
            policy.glob(&root, "*").unwrap(),
            [root.join("literal*"), root.join("src")]
        );
        assert_eq!(
            policy.glob(&root, r"literal\*").unwrap(),
            [root.join("literal*")]
        );
        assert_eq!(policy.glob(&root, ".*").unwrap(), [root.join(".hidden")]);
        for pattern in ["", "../*", "/**", "name\0suffix"] {
            assert!(matches!(
                policy.glob(&root, pattern),
                Err(SandboxError::Invalid(_))
            ));
        }
    }

    #[test]
    fn grep_handles_binary_lines_and_unix_path_names() {
        let (_temp, root) = fixture();
        let first = root.join(".hidden");
        #[cfg(target_os = "linux")]
        let last = root.join(OsStr::from_bytes(b"z\xff"));
        #[cfg(not(target_os = "linux"))]
        let last = root.join("z文件");
        fs::write(&last, b"last\0\xff").unwrap();
        fs::write(&first, b"skip\nfirst\0\xff\r\n\nsecond\0\xff\n").unwrap();
        fs::write(root.join("empty"), b"").unwrap();
        let policy = PathPolicy::new([root.clone()]).unwrap();
        let matches = policy.grep(&root, b"\0\xff").unwrap();
        assert_eq!(matches.len(), 3);
        assert_eq!(
            matches[0],
            GrepMatch {
                path: first.clone(),
                line: 2,
                bytes: Bytes::from_static(b"first\0\xff\r")
            }
        );
        assert_eq!(
            matches[1],
            GrepMatch {
                path: first,
                line: 4,
                bytes: Bytes::from_static(b"second\0\xff")
            }
        );
        assert_eq!(
            matches[2],
            GrepMatch {
                path: last,
                line: 1,
                bytes: Bytes::from_static(b"last\0\xff")
            }
        );
        assert_eq!(policy.grep(&root, b"").unwrap().len(), 5);
    }

    #[test]
    fn rejects_files_over_the_read_limit() {
        let (_temp, root) = fixture();
        let path = root.join("too-large");
        File::create(&path)
            .unwrap()
            .set_len(MAX_FILE_BYTES as u64 + 1)
            .unwrap();
        let policy = PathPolicy::new([root.clone()]).unwrap();
        assert!(matches!(
            policy.read_file(&path),
            Err(SandboxError::Overflow)
        ));
        assert!(matches!(
            policy.grep(&root, b"x"),
            Err(SandboxError::Overflow)
        ));
    }
}
