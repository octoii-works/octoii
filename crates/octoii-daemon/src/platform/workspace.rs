//! Descriptor-relative identity checks for registered workspaces.

use std::{
    fs::{File, OpenOptions},
    io,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

use nix::libc;
use octoii_core::WorkspaceIdentity;

pub(crate) fn open_workspace(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

pub(crate) fn workspace_identity(path: &Path) -> io::Result<WorkspaceIdentity> {
    identity(&open_workspace(path)?)
}

pub(crate) fn identity(directory: &File) -> io::Result<WorkspaceIdentity> {
    let metadata = directory.metadata()?;
    Ok(WorkspaceIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}
