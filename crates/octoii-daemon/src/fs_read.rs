//! Bounded `FsScope`-confined file slice reader (`session.fs_read` for `OSC 8` hover preview).

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use octoii_core::{FsScope, KernelError};
use octoii_protocol::FileSlice;

const MAX_FS_READ_BYTES: usize = 64 * 1024;
const MAX_FS_READ_LINES: usize = 500;
const DEFAULT_FS_READ_LINES: usize = 10;
const MAX_LINE_COUNT_SCAN_BYTES: u64 = 8 * 1024 * 1024;

/// Resolves symlinks, enforces `FsScope::check_path(..., false)`, and reads a bounded slice.
pub fn read_scoped_file_slice(
    scope: &FsScope,
    requested_path: &Path,
    start_line: u32,
    max_lines: u16,
) -> Result<FileSlice, KernelError> {
    let base_dir = if !scope.cwd.as_os_str().is_empty() {
        scope.cwd.clone()
    } else if let Some(first) = scope.mounts.first() {
        first.path.clone()
    } else {
        return Err(KernelError::eperm("session FsScope has no mounted directories"));
    };

    let candidate = if requested_path.is_absolute() {
        requested_path.to_path_buf()
    } else {
        base_dir.join(requested_path)
    };

    let canonical_target = std::fs::canonicalize(&candidate).map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => KernelError::enoent("file not found"),
        std::io::ErrorKind::PermissionDenied => KernelError::eperm("permission denied"),
        _ => KernelError::einternal(err.to_string()),
    })?;

    // Verify canonicalized path against every mounted root in FsScope (blocks symlink escapes).
    scope.check_path(&canonical_target, false)?;

    let file = File::open(&canonical_target).map_err(|e| KernelError::einternal(e.to_string()))?;
    let meta = file
        .metadata()
        .map_err(|e| KernelError::einternal(e.to_string()))?;
    if !meta.is_file() {
        return Err(KernelError::eperm("target path is not a regular file"));
    }

    let first_line = start_line.max(1) as usize;
    let limit = if max_lines == 0 {
        DEFAULT_FS_READ_LINES
    } else {
        usize::from(max_lines).min(MAX_FS_READ_LINES)
    };
    let last_line_inclusive = first_line.saturating_add(limit).saturating_sub(1);
    let scan_rest_for_total = meta.len() <= MAX_LINE_COUNT_SCAN_BYTES;

    let mut reader = BufReader::new(file);
    let mut raw_line = Vec::new();
    let mut current_line: usize = 0;
    let mut content = String::new();
    let mut truncated = false;

    loop {
        raw_line.clear();
        let read = reader
            .read_until(b'\n', &mut raw_line)
            .map_err(|e| KernelError::einternal(e.to_string()))?;
        if read == 0 {
            break;
        }
        current_line += 1;

        if current_line >= first_line && current_line <= last_line_inclusive {
            let line_text = String::from_utf8_lossy(&raw_line);
            let remaining = MAX_FS_READ_BYTES.saturating_sub(content.len());
            if remaining == 0 {
                truncated = true;
            } else if line_text.len() <= remaining {
                content.push_str(&line_text);
            } else {
                let mut end = remaining;
                while end > 0 && !line_text.is_char_boundary(end) {
                    end -= 1;
                }
                content.push_str(&line_text[..end]);
                truncated = true;
            }
        } else if current_line > last_line_inclusive {
            truncated = true;
            if !scan_rest_for_total {
                break;
            }
        }
    }

    let display_path: PathBuf = canonical_target
        .strip_prefix(&base_dir)
        .unwrap_or(&canonical_target)
        .to_path_buf();

    Ok(FileSlice {
        path: display_path,
        content,
        start_line: first_line as u32,
        total_lines: current_line.min(u32::MAX as usize) as u32,
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::{KernelErrorCode, MountMode, VerifiedMount};
    use std::os::unix::fs::symlink;

    #[test]
    fn fs_read_enforces_scope_symlink_isolation_and_64k_cap() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap().join("ws");
        let outside = std::fs::canonicalize(dir.path()).unwrap().join("secret.txt");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(&outside, "SECRET\n").unwrap();
        let body: String = (1..=20).map(|i| format!("line {i}\n")).collect();
        std::fs::write(root.join("src/app.rs"), &body).unwrap();
        symlink(&outside, root.join("src/link.txt")).unwrap();

        let mount = VerifiedMount::new(root.clone(), 1, 1, MountMode::ReadOnly).unwrap();
        let scope = FsScope::new(root.clone(), vec![mount]).unwrap();

        let slice = read_scoped_file_slice(&scope, Path::new("src/app.rs"), 5, 10).unwrap();
        assert_eq!(slice.start_line, 5);
        assert_eq!(slice.total_lines, 20);
        assert!(slice.truncated);
        assert!(slice.content.starts_with("line 5\n"));
        assert!(slice.content.ends_with("line 14\n"));

        assert_eq!(
            read_scoped_file_slice(&scope, Path::new("../secret.txt"), 1, 10)
                .unwrap_err()
                .code,
            KernelErrorCode::Eperm
        );
        assert_eq!(
            read_scoped_file_slice(&scope, Path::new("src/link.txt"), 1, 10)
                .unwrap_err()
                .code,
            KernelErrorCode::Eperm
        );
    }
}
