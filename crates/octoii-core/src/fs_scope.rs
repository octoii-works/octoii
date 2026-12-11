//! RFC-0002 §1.2 & §1.3: Multi-mount `FsScope` with monotonic attenuation.

use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::AccessMode;

use super::error::KernelError;

/// Monotonic mount permission (`ReadOnly < ReadWrite`).
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MountMode {
    ReadOnly,
    ReadWrite,
}

/// Host-verified directory mount bound to canonical path and `(device, inode)` identity.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VerifiedMount {
    pub path: PathBuf,
    pub device: u64,
    pub inode: u64,
    pub mode: MountMode,
}

impl VerifiedMount {
    pub fn new(
        path: PathBuf,
        device: u64,
        inode: u64,
        mode: MountMode,
    ) -> Result<Self, KernelError> {
        let normalized = normalize_absolute(&path)?;
        Ok(Self {
            path: normalized,
            device,
            inode,
            mode,
        })
    }
}

/// Multi-directory filesystem boundary shared by `Session` and attenuated per `Proc`.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct FsScope {
    pub cwd: PathBuf,
    pub mounts: Vec<VerifiedMount>,
}

impl FsScope {
    /// Creates an empty zero-mount scope (useful for non-filesystem or remote-only sessions).
    pub fn empty(cwd: PathBuf) -> Result<Self, KernelError> {
        let normalized = if cwd.as_os_str().is_empty() {
            PathBuf::new()
        } else {
            normalize_absolute(&cwd)?
        };
        Ok(Self {
            cwd: normalized,
            mounts: Vec::new(),
        })
    }

    pub fn new(cwd: PathBuf, mounts: Vec<VerifiedMount>) -> Result<Self, KernelError> {
        let cwd = if cwd.as_os_str().is_empty() {
            PathBuf::new()
        } else {
            normalize_absolute(&cwd)?
        };
        let mut normalized_mounts = Vec::with_capacity(mounts.len());
        for m in mounts {
            normalized_mounts.push(VerifiedMount::new(m.path, m.device, m.inode, m.mode)?);
        }
        Ok(Self {
            cwd,
            mounts: normalized_mounts,
        })
    }

    /// Monotonically attenuates `requested` against `self` and `access_mode`:
    /// - Every requested mount MUST lie under an existing parent mount.
    /// - Mode may only stay equal or narrow (`ReadWrite -> ReadOnly`); escalation returns `EPERM`.
    /// - `AccessMode::ReadOnly` forces every resulting mount to `ReadOnly`.
    /// - `requested.cwd` (when non-empty) must be covered by at least one resulting mount if `self` has mounts.
    pub fn attenuate(
        &self,
        requested: &FsScope,
        access_mode: AccessMode,
    ) -> Result<FsScope, KernelError> {
        let mut out_mounts = Vec::with_capacity(requested.mounts.len());
        for child in &requested.mounts {
            let child_path = normalize_absolute(&child.path)?;
            let parent = self
                .best_covering_mount(&child_path)
                .ok_or_else(|| {
                    KernelError::eperm(format!(
                        "mount '{}' escapes parent FsScope",
                        child_path.display()
                    ))
                })?;
            if child.mode > parent.mode {
                return Err(KernelError::eperm(format!(
                    "mount '{}' escalates ReadOnly parent to ReadWrite",
                    child_path.display()
                )));
            }
            let effective_mode = if access_mode == AccessMode::ReadOnly {
                MountMode::ReadOnly
            } else {
                child.mode.min(parent.mode)
            };
            out_mounts.push(VerifiedMount {
                path: child_path,
                device: child.device,
                inode: child.inode,
                mode: effective_mode,
            });
        }

        let cwd = if requested.cwd.as_os_str().is_empty() {
            self.cwd.clone()
        } else {
            let norm_cwd = normalize_absolute(&requested.cwd)?;
            if !out_mounts.is_empty() && !out_mounts.iter().any(|m| norm_cwd.starts_with(&m.path)) {
                return Err(KernelError::eperm(format!(
                    "cwd '{}' is outside attenuated FsScope mounts",
                    norm_cwd.display()
                )));
            }
            norm_cwd
        };

        Ok(FsScope {
            cwd,
            mounts: out_mounts,
        })
    }

    /// Applies `AccessMode` ceiling directly to a copy of `self`.
    pub fn clamp_access_mode(&self, access_mode: AccessMode) -> Self {
        let mut cloned = self.clone();
        if access_mode == AccessMode::ReadOnly {
            for m in &mut cloned.mounts {
                m.mode = MountMode::ReadOnly;
            }
        }
        cloned
    }

    /// Verifies that `target_path` lies within `self`'s mounted directories and satisfies
    /// the requested read/write permission (used by `fs.read` and sandbox policy checks).
    pub fn check_path(&self, target_path: &Path, write: bool) -> Result<&VerifiedMount, KernelError> {
        let normalized = normalize_absolute(target_path)?;
        let mount = self.best_covering_mount(&normalized).ok_or_else(|| {
            KernelError::eperm(format!(
                "path '{}' is outside Session FsScope",
                normalized.display()
            ))
        })?;
        if write && mount.mode != MountMode::ReadWrite {
            return Err(KernelError::eperm(format!(
                "write to '{}' denied on ReadOnly mount '{}'",
                normalized.display(),
                mount.path.display()
            )));
        }
        Ok(mount)
    }

    /// Picks the most specific (longest-prefix) mount covering `normalized_path`.
    fn best_covering_mount(&self, normalized_path: &Path) -> Option<&VerifiedMount> {
        self.mounts
            .iter()
            .filter(|m| normalized_path.starts_with(&m.path))
            .max_by_key(|m| m.path.as_os_str().len())
    }
}

/// Lexically validates and normalizes an absolute path, rejecting `..` traversal components.
pub fn normalize_absolute(path: &Path) -> Result<PathBuf, KernelError> {
    if !path.is_absolute() {
        return Err(KernelError::eperm(format!(
            "FsScope path '{}' must be absolute",
            path.display()
        )));
    }
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::Normal(seg) => out.push(seg),
            Component::ParentDir => {
                return Err(KernelError::eperm(format!(
                    "FsScope path '{}' must not contain '..' traversal",
                    path.display()
                )));
            }
            Component::Prefix(p) => out.push(p.as_os_str()),
        }
    }
    Ok(out)
}
