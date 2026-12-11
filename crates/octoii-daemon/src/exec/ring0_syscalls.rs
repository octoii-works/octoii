//! Ring 0 live syscall handlers (`proc.pause/resume`, `proc.claim_size/release_size`,
//! `session.fs_read`, and `node.metrics`).

use std::{
    fs::File,
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    sync::atomic::Ordering,
};

use octoii_core::{
    CallerPrincipal, GateError, Operation, ProcInstance, PtySize, SessionId, TerminalAttachmentId,
    WorkspaceIdentity,
    ring0::{
        FsScope, HostPressureLevel, KernelError, KernelErrorCode, MountMode, SizeClaimMode,
        SizeOwnerSnapshot, VerifiedMount,
    },
};
use octoii_protocol::syscall::{FileSlice, NodeMetrics, SyscallReply};
use octoii_term::TermHandle;

use crate::{
    error::DaemonError,
    ring0::{pressure, process_control},
    store::host_error,
};

use super::{ProcManager, Result, drivers::pty, drivers::terminal};

/// Hard cap on returned slice payload bytes for `Syscall::SessionFsRead`.
const MAX_FS_READ_BYTES: usize = 64 * 1024;
/// Hard cap on returned line count per `Syscall::SessionFsRead` call.
const MAX_FS_READ_LINES: usize = 500;
/// Default line window (e.g. `OSC 8` 10-line hover preview).
const DEFAULT_FS_READ_LINES: usize = 10;
/// Files larger than this skip full line counting after the requested slice to avoid DoS.
const MAX_LINE_COUNT_SCAN_BYTES: u64 = 8 * 1024 * 1024;

fn map_kernel_error(err: KernelError) -> DaemonError {
    match err.code {
        KernelErrorCode::Eperm => GateError::Unauthorized.into(),
        KernelErrorCode::Enoent => GateError::UnknownProc.into(),
        KernelErrorCode::Eexist
        | KernelErrorCode::Ebusy
        | KernelErrorCode::Edeadlk
        | KernelErrorCode::Enospc
        | KernelErrorCode::ErevConflict => GateError::InvalidRequest(err.to_string()).into(),
        KernelErrorCode::Etimedout | KernelErrorCode::Einternal => {
            GateError::Driver(err.to_string()).into()
        }
    }
}

impl ProcManager {
    pub(super) fn proc_pause(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
    ) -> Result<SyscallReply> {
        self.signal_proc_group(principal, target, true)
    }

    pub(super) fn proc_resume(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
    ) -> Result<SyscallReply> {
        self.signal_proc_group(principal, target, false)
    }

    fn signal_proc_group(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        pause: bool,
    ) -> Result<SyscallReply> {
        let state = self.state.clone();
        state
            .kernel
            .authorize(principal, Operation::ControlProc(target), self.now())?;
        let record = state.kernel.proc(target)?;
        state.ensure_session_writer(record.session_id)?;
        let held = state
            .executions
            .terminal(target)
            .ok_or_else(|| GateError::Driver("this Proc has no live terminal binding".into()))?;
        let pgid = u32::try_from(held.pgid)
            .map_err(|_| GateError::Driver("process group id is invalid".into()))?;
        let res = if pause {
            process_control::pause_process_group(pgid)
        } else {
            process_control::resume_process_group(pgid)
        };
        res.map_err(map_kernel_error)?;
        Ok(SyscallReply::Ack)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) async fn proc_claim_size(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        session: SessionId,
        attachment_id: TerminalAttachmentId,
        attachment_gen: u64,
        mode: SizeClaimMode,
        size: PtySize,
    ) -> Result<SyscallReply> {
        let state = self.state.clone();
        let (handle, writable) = state.terminal_attachment_grant(
            principal,
            target,
            session,
            attachment_id,
            attachment_gen,
        )?;
        if writable {
            state
                .kernel
                .authorize(principal, Operation::ControlProc(target), self.now())?;
            state.ensure_session_writer(session)?;
        }
        let (snapshot, resized) = state
            .ring0
            .claim_size(target.proc_id, attachment_id, writable, mode, size)
            .map_err(map_kernel_error)?;
        if resized && let Some(owner) = snapshot.owner {
            self.apply_owner_size(target, owner, snapshot.size, &handle)
                .await?;
        }
        Ok(SyscallReply::SizeOwner(snapshot))
    }

    pub(super) async fn proc_release_size(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        session: SessionId,
        attachment_id: TerminalAttachmentId,
        attachment_gen: u64,
    ) -> Result<SyscallReply> {
        let state = self.state.clone();
        let (handle, _writable) = state.terminal_attachment_grant(
            principal,
            target,
            session,
            attachment_id,
            attachment_gen,
        )?;
        let snapshot = match state.ring0.release_size(target.proc_id, attachment_id) {
            Some((snapshot, resized)) => {
                if resized && let Some(next_owner) = snapshot.owner {
                    self.apply_owner_size(target, next_owner, snapshot.size, &handle)
                        .await?;
                }
                snapshot
            }
            None => SizeOwnerSnapshot {
                owner: None,
                size_epoch: 0,
                size: PtySize::default(),
            },
        };
        Ok(SyscallReply::SizeOwner(snapshot))
    }

    pub(super) async fn release_ring0_size_and_sync(
        &self,
        target: ProcInstance,
        attachment_id: TerminalAttachmentId,
        handle: &TermHandle,
    ) {
        if let Some((snapshot, true)) = self.state.ring0.release_size(target.proc_id, attachment_id)
            && let Some(next_owner) = snapshot.owner
        {
            let _ = self
                .apply_owner_size(target, next_owner, snapshot.size, handle)
                .await;
        }
    }

    async fn apply_owner_size(
        &self,
        target: ProcInstance,
        owner: TerminalAttachmentId,
        size: PtySize,
        handle: &TermHandle,
    ) -> Result<()> {
        let Some(grant) = self.state.terminal_attachments.get(&(target, owner.0)) else {
            return Ok(());
        };
        let viewer = terminal::viewer_id(owner);
        let epoch = handle
            .set_owner(viewer, grant.generation)
            .await
            .map_err(host_error)?;
        handle
            .resize(viewer, grant.generation, epoch, pty::term_size(size))
            .await
            .map_err(host_error)?;
        Ok(())
    }

    pub(super) async fn session_fs_read(
        &self,
        principal: &CallerPrincipal,
        session: SessionId,
        path: PathBuf,
        start_line: u32,
        max_lines: u16,
    ) -> Result<SyscallReply> {
        let workspace = {
            let state = self.state.clone();
            state
                .kernel
                .authorize(principal, Operation::ReadSession(session), self.now())?;
            state.policy_workspace(session)?
        };
        let root = workspace.root.clone();
        let identity = workspace.identity;
        let slice = tokio::task::spawn_blocking(move || {
            read_scoped_file_slice(&root, identity, &path, start_line, max_lines)
        })
        .await
        .map_err(host_error)??;
        Ok(SyscallReply::FileSlice(slice))
    }

    pub(super) fn node_metrics(&self, principal: &CallerPrincipal) -> Result<SyscallReply> {
        let state = self.state.clone();
        state
            .kernel
            .authorize(principal, Operation::ReadPeers, self.now())?;
        let uptime_ms = self.now().saturating_sub(self.started_ms);
        let active_local_procs = self.active_local_procs.load(Ordering::Acquire) as u32;
        let disk_available_percent = pressure::disk_available_percent(&state.profile_root);
        let disk_pressure = disk_available_percent
            .map(pressure::classify_disk_available_percent)
            .unwrap_or(HostPressureLevel::Normal);
        let (memory_pressure, cpu_io_pressure) = sample_compute_pressure();
        Ok(SyscallReply::NodeMetrics(NodeMetrics {
            uptime_ms,
            active_local_procs,
            disk_available_percent,
            disk_pressure,
            memory_pressure,
            cpu_io_pressure,
        }))
    }
}

#[cfg(target_os = "linux")]
fn sample_compute_pressure() -> (HostPressureLevel, HostPressureLevel) {
    pressure::probe_linux_pressure()
}

#[cfg(not(target_os = "linux"))]
fn sample_compute_pressure() -> (HostPressureLevel, HostPressureLevel) {
    (HostPressureLevel::Normal, HostPressureLevel::Normal)
}

/// Validates `requested_path` against a single-root Ring 0 `FsScope` (resolving symlinks and
/// rejecting escapes) and reads a bounded line slice (max 64 KiB / 500 lines).
pub(crate) fn read_scoped_file_slice(
    workspace_root: &Path,
    identity: WorkspaceIdentity,
    requested_path: &Path,
    start_line: u32,
    max_lines: u16,
) -> Result<FileSlice> {
    let canonical_root = std::fs::canonicalize(workspace_root).map_err(host_error)?;
    let candidate = if requested_path.is_absolute() {
        requested_path.to_path_buf()
    } else {
        canonical_root.join(requested_path)
    };
    let canonical_target = std::fs::canonicalize(&candidate).map_err(|err| match err.kind() {
        std::io::ErrorKind::NotFound => {
            DaemonError::from(GateError::InvalidRequest("file not found".into()))
        }
        std::io::ErrorKind::PermissionDenied => DaemonError::from(GateError::Unauthorized),
        _ => host_error(err),
    })?;

    let mount = VerifiedMount::new(
        canonical_root.clone(),
        identity.device,
        identity.inode,
        MountMode::ReadOnly,
    )
    .map_err(map_kernel_error)?;
    let scope = FsScope::new(canonical_root.clone(), vec![mount]).map_err(map_kernel_error)?;
    scope
        .check_path(&canonical_target, false)
        .map_err(map_kernel_error)?;

    let file = File::open(&canonical_target).map_err(host_error)?;
    let meta = file.metadata().map_err(host_error)?;
    if !meta.is_file() {
        return Err(GateError::InvalidRequest("target path is not a regular file".into()).into());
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
        let read = reader.read_until(b'\n', &mut raw_line).map_err(host_error)?;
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
                // Truncate on a valid UTF-8 boundary.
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

    let rel_path = canonical_target
        .strip_prefix(&canonical_root)
        .unwrap_or(&canonical_target)
        .to_path_buf();

    Ok(FileSlice {
        path: rel_path,
        content,
        start_line: first_line as u32,
        total_lines: current_line.min(u32::MAX as usize) as u32,
        truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn scoped_file_slice_reads_lines_and_blocks_escapes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("workspace");
        let outside = dir.path().join("secret.txt");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(&outside, "TOP_SECRET\n").unwrap();

        let target = root.join("src/main.rs");
        let body: String = (1..=25).map(|i| format!("line {i}\n")).collect();
        std::fs::write(&target, &body).unwrap();

        // Symlink inside workspace pointing outside must be rejected by FsScope.
        let escape_link = root.join("src/escape.txt");
        symlink(&outside, &escape_link).unwrap();

        let id = WorkspaceIdentity {
            device: 1,
            inode: 2,
        };

        // 1. Valid 10-line slice starting at line 5.
        let slice = read_scoped_file_slice(&root, id, Path::new("src/main.rs"), 5, 10).unwrap();
        assert_eq!(slice.path, PathBuf::from("src/main.rs"));
        assert_eq!(slice.start_line, 5);
        assert_eq!(slice.total_lines, 25);
        assert!(slice.truncated);
        assert!(slice.content.starts_with("line 5\n"));
        assert!(slice.content.ends_with("line 14\n"));

        // 2. Reading to EOF sets truncated=false.
        let tail = read_scoped_file_slice(&root, id, Path::new("src/main.rs"), 20, 20).unwrap();
        assert!(!tail.truncated);
        assert_eq!(tail.total_lines, 25);
        assert!(tail.content.ends_with("line 25\n"));

        // 3. Relative `..` traversal outside workspace is rejected.
        let err = read_scoped_file_slice(&root, id, Path::new("../secret.txt"), 1, 10).unwrap_err();
        assert!(
            matches!(err, DaemonError::Gate(GateError::Unauthorized)),
            "expected Unauthorized, got {err:?}"
        );

        // 4. Symlink escape outside workspace is rejected.
        let err =
            read_scoped_file_slice(&root, id, Path::new("src/escape.txt"), 1, 10).unwrap_err();
        assert!(
            matches!(err, DaemonError::Gate(GateError::Unauthorized)),
            "expected Unauthorized, got {err:?}"
        );
    }

    #[test]
    fn scoped_file_slice_enforces_64k_byte_cap() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let big = root.join("big.txt");
        let line = format!("{}\n", "a".repeat(2000));
        std::fs::write(&big, line.repeat(60)).unwrap();

        let id = WorkspaceIdentity {
            device: 1,
            inode: 2,
        };
        let slice = read_scoped_file_slice(root, id, Path::new("big.txt"), 1, 500).unwrap();
        assert!(slice.content.len() <= MAX_FS_READ_BYTES);
        assert!(slice.truncated);
        assert_eq!(slice.total_lines, 60);
    }

    #[test]
    fn process_control_pauses_and_resumes_real_process_group() {
        use std::os::unix::process::CommandExt;
        use std::process::Command;

        let mut child = Command::new("/bin/sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .expect("spawn sleep in own process group");
        let pgid = child.id();

        process_control::pause_process_group(pgid).expect("SIGSTOP");
        process_control::resume_process_group(pgid).expect("SIGCONT");

        let _ = child.kill();
        let _ = child.wait();
    }
}
