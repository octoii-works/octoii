//! Load just the configured document below an exact directory descriptor.

use std::{io, os::fd::AsFd, os::unix::fs::MetadataExt, path::Path};

use octoii_core::WorkspaceIdentity;
use octoii_protocol::{config::MAX_CONFIG_BYTES, config_rpc::ConfigDiagnostic};
use octoii_sandbox::fs::read_regular_bounded_checked;
use zeroize::Zeroizing;

use crate::platform::workspace::{identity, open_workspace, workspace_identity};

pub(super) fn read(
    root: &Path,
    expected: WorkspaceIdentity,
    relative: &Path,
) -> Result<Option<Zeroizing<Vec<u8>>>, ConfigDiagnostic> {
    let run = || {
        let directory = open_workspace(root)?;
        if identity(&directory)? != expected {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let result =
            read_regular_bounded_checked(directory.as_fd(), relative, MAX_CONFIG_BYTES, |meta| {
                if meta.uid() != nix::unistd::geteuid().as_raw()
                    || meta.mode() & 0o022 != 0
                    || meta.nlink() != 1
                {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                Ok(())
            });
        if workspace_identity(root)? != expected {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        match result {
            Ok(bytes) => Ok(Some(Zeroizing::new(bytes))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    };
    run().map_err(|error| {
        let message = match error.kind() {
            io::ErrorKind::InvalidData => "configuration exceeds its byte limit",
            io::ErrorKind::PermissionDenied => {
                "configuration path, ownership, or workspace identity is unsafe"
            }
            _ => "could not read the configuration",
        };
        super::diagnostic(message)
    })
}
