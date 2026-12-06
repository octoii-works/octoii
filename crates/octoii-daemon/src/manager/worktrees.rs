//! Host-owned linked checkouts for exact Proc instances.

use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    fs, io,
    os::unix::{ffi::OsStringExt, fs::MetadataExt},
    path::{Path, PathBuf},
    process::{Output, Stdio},
    time::Duration,
};

use octoii_core::{
    DriverKind, GateError, Kernel, ProcInstance, ProcIsolation, ProcState, WorkspaceIdentity,
    WorkspaceRegistration,
};
use serde::{Deserialize, Serialize};
use tokio::{process::Command, time::timeout};

use super::{Result, State, drivers::pty, host_error};
use crate::state::files;

mod patch;
pub(in crate::manager) use patch::RemoteWorktree;

const GIT_TIMEOUT: Duration = Duration::from_secs(15);
const CHECK_INTERVAL_MS: u64 = 5_000;
const RECORD_LIMIT: usize = 64 * 1024;

pub(super) struct Worktrees {
    directory: PathBuf,
    entries: BTreeMap<ProcInstance, Checkout>,
    next_check: u64,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Checkout {
    instance: ProcInstance,
    source: WorkspaceRegistration,
    git_identity: WorkspaceIdentity,
    base: String,
    identity: Option<WorkspaceIdentity>,
    remote: Option<RemoteCheckout>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
struct RemoteCheckout {
    effect_id: [u8; 16],
    action_digest: [u8; 32],
    ready: bool,
}

impl Worktrees {
    pub(super) fn open(profile: &Path) -> io::Result<Self> {
        let directory = profile.join("proc.v1/worktrees");
        files::private_directory(&directory)?;
        let directory = directory.canonicalize()?;
        let mut entries = BTreeMap::new();
        for item in fs::read_dir(&directory)? {
            let path = item?.path();
            if path.extension() != Some(OsStr::new("json")) {
                continue;
            }
            let Some(bytes) = files::read(&path, RECORD_LIMIT)? else {
                continue;
            };
            let checkout: Checkout = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
            if path != directory.join(format!("{}.json", key(checkout.instance)))
                || !commit_id(&checkout.base)
            {
                return Err(io::Error::other("invalid owned Worktree record"));
            }
            entries.insert(checkout.instance, checkout);
        }
        Ok(Self {
            directory,
            entries,
            next_check: 0,
        })
    }

    pub(super) async fn create(
        &mut self,
        instance: ProcInstance,
        source: &WorkspaceRegistration,
        base_ref: Option<&str>,
    ) -> io::Result<WorkspaceRegistration> {
        self.create_checkout(instance, source, base_ref, None).await
    }

    async fn create_checkout(
        &mut self,
        instance: ProcInstance,
        source: &WorkspaceRegistration,
        base_ref: Option<&str>,
        remote: Option<RemoteCheckout>,
    ) -> io::Result<WorkspaceRegistration> {
        let reference = base_ref.unwrap_or("HEAD");
        if !valid_ref(reference) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid Worktree base ref",
            ));
        }
        let git_identity = verify_source(source).await?;
        let revision = format!("{reference}^{{commit}}");
        let base = git_text(
            &source.root,
            &["rev-parse", "--verify", "--end-of-options", &revision],
        )
        .await?;
        if !commit_id(&base) {
            return Err(io::Error::other("Git did not resolve a commit"));
        }
        let path = self.directory.join(key(instance));
        let record = path.with_extension("json");
        if self.entries.contains_key(&instance)
            || fs::symlink_metadata(&path).is_ok()
            || fs::symlink_metadata(&record).is_ok()
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Worktree path is already reserved",
            ));
        }
        let mut checkout = Checkout {
            instance,
            source: source.clone(),
            git_identity,
            base,
            identity: None,
            remote,
        };
        save(&record, &checkout)?;
        self.entries.insert(instance, checkout.clone());

        checked(
            git(
                &source.root,
                &["worktree", "add", "--detach", "--no-checkout", "--"],
            )
            .arg(&path)
            .arg(&checkout.base),
        )
        .await?;
        let identity = pty::workspace_identity(&path)?;
        checkout.identity = Some(identity);
        checkout.verify(&path).await?;
        save(&record, &checkout)?;
        self.entries.insert(instance, checkout.clone());
        // The checkout is recorded before files are written, including when
        // checkout fails or daemon recovery interrupts the launch.
        checked(&mut git(
            &path,
            &["reset", "--hard", "--no-recurse-submodules", &checkout.base],
        ))
        .await?;
        Ok(WorkspaceRegistration {
            root: path,
            identity,
            ..source.clone()
        })
    }

    fn due(&mut self, now_ms: u64) -> bool {
        if now_ms < self.next_check || self.entries.is_empty() {
            return false;
        }
        self.next_check = now_ms.saturating_add(CHECK_INTERVAL_MS);
        true
    }

    pub(super) fn completed(&mut self, instance: ProcInstance) {
        self.entries.remove(&instance);
    }

    #[cfg(test)]
    async fn reap(&mut self, instance: ProcInstance) -> io::Result<()> {
        let Some(checkout) = self.entries.get(&instance) else {
            return Ok(());
        };
        let cleanup = Cleanup {
            directory: self.directory.clone(),
            checkout: checkout.clone(),
        };
        if cleanup.reap().await? {
            self.completed(instance);
        }
        Ok(())
    }
}

pub(super) struct Cleanup {
    directory: PathBuf,
    checkout: Checkout,
}

impl Cleanup {
    pub(super) fn instance(&self) -> ProcInstance {
        self.checkout.instance
    }

    pub(super) async fn reap(self) -> io::Result<bool> {
        let path = self.directory.join(key(self.instance()));
        match fs::symlink_metadata(&path) {
            Ok(_) => {
                if self.checkout.identity.is_none() {
                    return Ok(false);
                }
                self.checkout.verify(&path).await?;
                // Detached commits are local work even if the index is clean.
                if git_text(&path, &["rev-parse", "--verify", "HEAD"]).await? != self.checkout.base
                    || git_text(&path, &["rev-parse", "--abbrev-ref", "HEAD"]).await? != "HEAD"
                    || checked(&mut git(&path, &["ls-files", "--stage", "-v", "-z"]))
                        .await?
                        .stdout
                        .split(|&byte| byte == 0)
                        .any(|field| {
                            field
                                .first()
                                .is_some_and(|byte| *byte == b'S' || byte.is_ascii_lowercase())
                                || field
                                    .get(2..)
                                    .is_some_and(|entry| entry.starts_with(b"160000 "))
                        })
                    || !checked(&mut git(
                        &path,
                        &[
                            "status",
                            "--porcelain=v1",
                            "-z",
                            "--untracked-files=all",
                            "--ignored",
                            "--ignore-submodules=all",
                        ],
                    ))
                    .await?
                    .stdout
                    .is_empty()
                {
                    return Ok(false);
                }
                checked(git(&self.checkout.source.root, &["worktree", "remove", "--"]).arg(&path))
                    .await?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // There is no checkout to delete. If Git still registers the
                // path, remove that registration before forgetting ownership.
                self.checkout.verify_source().await?;
                let listing = checked(&mut git(
                    &self.checkout.source.root,
                    &["worktree", "list", "--porcelain", "-z"],
                ))
                .await?;
                if listing.stdout.split(|&byte| byte == 0).any(|field| {
                    field.strip_prefix(b"worktree ") == Some(path.as_os_str().as_encoded_bytes())
                }) {
                    checked(
                        git(&self.checkout.source.root, &["worktree", "remove", "--"]).arg(&path),
                    )
                    .await?;
                }
            }
            Err(error) => return Err(error),
        }
        fs::remove_file(path.with_extension("json"))?;
        Ok(true)
    }
}

impl Checkout {
    async fn verify_source(&self) -> io::Result<()> {
        if verify_source(&self.source).await? != self.git_identity {
            return Err(io::Error::other("Worktree repository identity changed"));
        }
        Ok(())
    }

    async fn verify(&self, path: &Path) -> io::Result<()> {
        self.verify_source().await?;
        if self.identity != Some(pty::workspace_identity(path)?)
            || git_path(
                path,
                &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            )
            .await?
                != self.source.root.join(".git")
            || git_path(path, &["rev-parse", "--show-toplevel"]).await? != path
        {
            return Err(io::Error::other(
                "Worktree checkout no longer matches its ownership record",
            ));
        }
        Ok(())
    }
}

impl State {
    pub(super) async fn prepare_isolated_workspace(
        &mut self,
        next: Kernel,
        instance: ProcInstance,
        registered: WorkspaceRegistration,
        isolation: &ProcIsolation,
    ) -> Result<(Kernel, WorkspaceRegistration)> {
        let ProcIsolation::Worktree { base_ref } = isolation else {
            return Ok((next, registered));
        };
        let checkout = self
            .worktrees
            .create(instance, &registered, base_ref.as_deref())
            .await
            .map_err(host_error)?;
        let mut snapshot = next.snapshot();
        let record = snapshot
            .processes
            .iter_mut()
            .find(|row| row.instance() == instance && row.state == ProcState::Starting)
            .ok_or(GateError::InvalidTransition)?;
        record.cwd_hint = checkout.root.to_string_lossy().into_owned();
        Ok((Kernel::rehydrate(snapshot)?, checkout))
    }

    pub(super) fn worktree_cleanup(&mut self, now_ms: u64) -> Vec<Cleanup> {
        if self.read_only || !self.worktrees.due(now_ms) {
            return Vec::new();
        }
        self.worktrees
            .entries
            .iter()
            .filter(|&(&instance, checkout)| {
                if checkout.remote.is_some() {
                    return false;
                }
                if let Ok(record) = self.kernel.proc(instance) {
                    // Lost and Unknown do not prove that a native process stopped.
                    // An external structured driver has no confirmed reap receipt.
                    let finished = matches!(record.state, ProcState::Exited { .. })
                        || matches!(record.state, ProcState::Failed { .. })
                            && matches!(record.driver, DriverKind::Pty { .. });
                    record.host == self.kernel.host()
                        && matches!(record.isolation, ProcIsolation::Worktree { .. })
                        && record.cwd_hint
                            == self
                                .worktrees
                                .directory
                                .join(key(instance))
                                .to_string_lossy()
                        && finished
                        && matches!(record.driver, DriverKind::Builtin | DriverKind::Pty { .. })
                        && !self.structured.contains_key(&instance)
                        && self.terms.get(&instance).is_none_or(|term| {
                            matches!(term.handle.info().state, octoii_term::TermState::Exited(_))
                        })
                } else {
                    !self
                        .kernel
                        .processes()
                        .any(|record| record.id == instance.proc_id)
                }
            })
            .map(|(_, checkout)| Cleanup {
                directory: self.worktrees.directory.clone(),
                checkout: checkout.clone(),
            })
            .collect()
    }
}

fn key(instance: ProcInstance) -> String {
    format!("{}-{}", instance.proc_id, instance.instance_gen)
}

fn save(path: &Path, checkout: &Checkout) -> io::Result<()> {
    files::publish(
        path,
        &serde_json::to_vec(checkout).map_err(io::Error::other)?,
    )
}

fn valid_ref(reference: &str) -> bool {
    (1..=255).contains(&reference.len())
        && !reference.starts_with(['-', '/', '.'])
        && !reference.contains("..")
        && !reference.contains("//")
        && reference
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"/_.-".contains(&byte))
}

fn commit_id(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

async fn verify_source(source: &WorkspaceRegistration) -> io::Result<WorkspaceIdentity> {
    let root = &source.root;
    if pty::workspace_identity(root)? != source.identity {
        return Err(io::Error::other(
            "registered Worktree source identity changed",
        ));
    }
    let git_dir = root.join(".git");
    let identity = pty::workspace_identity(&git_dir)?;
    if fs::symlink_metadata(&git_dir)?.uid() != nix::unistd::geteuid().as_raw()
        || git_path(root, &["rev-parse", "--show-toplevel"]).await? != *root
        || git_path(
            root,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .await?
            != git_dir
    {
        return Err(io::Error::other(
            "Worktree isolation requires an owned Git repository root",
        ));
    }
    let config = checked(&mut git(
        root,
        &[
            "config",
            "--local",
            "--no-includes",
            "--name-only",
            "--null",
            "--list",
        ],
    ))
    .await?;
    if config.stdout.split(|&byte| byte == 0).any(|name| {
        name.starts_with(b"filter.")
            || name.starts_with(b"include.")
            || name.starts_with(b"includeif.")
            || name == b"extensions.worktreeconfig"
            || name == b"core.worktree"
    }) {
        return Err(io::Error::other(
            "Worktree isolation does not run repository filters or load external Git configuration",
        ));
    }
    Ok(identity)
}

pub(super) fn git(directory: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("git");
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_ALLOW_PROTOCOL", "")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.filemode=true",
            "-c",
            "core.attributesFile=/dev/null",
            "-c",
            "core.sparseCheckout=false",
            "-c",
            "submodule.recurse=false",
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
        ])
        .arg("-C")
        .arg(directory)
        .args(args);
    command
}

async fn checked(command: &mut Command) -> io::Result<Output> {
    let output = timeout(GIT_TIMEOUT, command.output()).await.map_err(|_| {
        io::Error::new(io::ErrorKind::TimedOut, "Git Worktree operation timed out")
    })??;
    if output.status.success() {
        Ok(output)
    } else {
        let detail = String::from_utf8_lossy(&output.stderr);
        let detail: String = detail
            .chars()
            .filter(|ch| !ch.is_control())
            .take(240)
            .collect();
        Err(io::Error::other(format!(
            "Git Worktree operation failed: {detail}"
        )))
    }
}

async fn git_text(directory: &Path, args: &[&str]) -> io::Result<String> {
    let output = checked(&mut git(directory, args)).await?;
    String::from_utf8(
        output
            .stdout
            .strip_suffix(b"\n")
            .unwrap_or(&output.stdout)
            .to_vec(),
    )
    .map_err(io::Error::other)
}

async fn git_path(directory: &Path, args: &[&str]) -> io::Result<PathBuf> {
    let output = checked(&mut git(directory, args)).await?;
    Ok(PathBuf::from(OsString::from_vec(
        output
            .stdout
            .strip_suffix(b"\n")
            .unwrap_or(&output.stdout)
            .to_vec(),
    )))
}

#[cfg(test)]
mod tests {
    use octoii_core::{ProcId, WorkspaceId};

    use super::*;

    fn instance(id: u8) -> ProcInstance {
        ProcInstance {
            proc_id: ProcId([id; 16]),
            instance_gen: 1,
        }
    }

    async fn fixture() -> (tempfile::TempDir, PathBuf, WorkspaceRegistration) {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap().join("repo");
        let profile = directory.path().canonicalize().unwrap().join("profile");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&profile).unwrap();
        files::private_directory(&profile.join("proc.v1")).unwrap();
        checked(&mut git(&root, &["init", "--initial-branch=main"]))
            .await
            .unwrap();
        fs::write(root.join("content"), "base\n").unwrap();
        fs::write(root.join(".gitignore"), "ignored\n").unwrap();
        checked(&mut git(&root, &["add", "--", "content", ".gitignore"]))
            .await
            .unwrap();
        commit(&root).await;
        let registration = WorkspaceRegistration {
            id: WorkspaceId([1; 16]),
            identity: pty::workspace_identity(&root).unwrap(),
            generation: 1,
            root,
        };
        (directory, profile, registration)
    }

    async fn commit(root: &Path) {
        checked(&mut git(
            root,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "--no-gpg-sign",
                "-m",
                "fixture",
            ],
        ))
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn creates_detached_worktree_and_reclaims_it_after_reopening() {
        let (_temporary, profile, source) = fixture().await;
        let mut worktrees = Worktrees::open(&profile).unwrap();
        fs::write(source.root.join("content"), "uncommitted original\n").unwrap();
        let checkout = worktrees
            .create(instance(1), &source, Some("refs/heads/main"))
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(checkout.root.join("content")).unwrap(),
            "base\n"
        );
        assert_eq!(
            fs::read_to_string(source.root.join("content")).unwrap(),
            "uncommitted original\n"
        );
        assert_eq!(
            git_text(&checkout.root, &["rev-parse", "--abbrev-ref", "HEAD"])
                .await
                .unwrap(),
            "HEAD"
        );
        drop(worktrees);
        let mut restored = Worktrees::open(&profile).unwrap();
        restored.reap(instance(1)).await.unwrap();
        assert!(!checkout.root.exists());
        assert!(restored.entries.is_empty());
        assert!(source.root.join("content").exists());
    }

    #[tokio::test]
    async fn remote_worktree_patch_and_diff_stay_bound_to_the_reserved_effect() {
        let (_temporary, profile, source) = fixture().await;
        fs::write(source.root.join("content"), "origin dirty\n").unwrap();
        let snapshot = RemoteWorktree::capture(&source, None, true).await.unwrap();
        let snapshot = RemoteWorktree::decode(&snapshot).unwrap();
        let mut worktrees = Worktrees::open(&profile).unwrap();
        let proc = instance(7);
        let effect = [8; 16];
        let action = [9; 32];
        worktrees
            .prepare_remote(proc, &source, &snapshot, effect, action)
            .await
            .unwrap();
        let root = worktrees.directory.join(key(proc));
        assert_eq!(
            fs::read_to_string(root.join("content")).unwrap(),
            "origin dirty\n"
        );
        fs::write(root.join("content"), "remote edit\n").unwrap();
        assert!(worktrees.remote_diff(proc, [3; 16], action).await.is_err());
        assert!(worktrees.remote_diff(proc, effect, [3; 32]).await.is_err());
        let diff = worktrees.remote_diff(proc, effect, action).await.unwrap();
        assert_eq!(diff.base, snapshot.base);
        assert!(diff.patch.contains("-base\n+remote edit\n"));
        assert_eq!(
            fs::read_to_string(source.root.join("content")).unwrap(),
            "origin dirty\n"
        );
    }

    #[tokio::test]
    async fn preserves_ignored_output_and_new_detached_commits() {
        let (_temporary, profile, source) = fixture().await;
        let mut worktrees = Worktrees::open(&profile).unwrap();
        let dirty = worktrees.create(instance(2), &source, None).await.unwrap();
        fs::write(dirty.root.join("ignored"), "preserve generated output").unwrap();
        worktrees.reap(instance(2)).await.unwrap();
        assert!(dirty.root.join("ignored").exists());

        let committed = worktrees.create(instance(3), &source, None).await.unwrap();
        fs::write(committed.root.join("content"), "local result").unwrap();
        checked(&mut git(&committed.root, &["add", "--", "content"]))
            .await
            .unwrap();
        commit(&committed.root).await;
        worktrees.reap(instance(3)).await.unwrap();
        assert_eq!(
            fs::read_to_string(committed.root.join("content")).unwrap(),
            "local result"
        );
        assert_eq!(worktrees.entries.len(), 2);
    }

    #[tokio::test]
    async fn rejects_option_refs_filters_and_replaced_checkout_paths() {
        let (_temporary, profile, source) = fixture().await;
        let mut worktrees = Worktrees::open(&profile).unwrap();
        assert!(
            worktrees
                .create(instance(4), &source, Some("--force"))
                .await
                .is_err()
        );
        checked(&mut git(
            &source.root,
            &["config", "filter.fixture.smudge", "/bin/false"],
        ))
        .await
        .unwrap();
        assert!(worktrees.create(instance(4), &source, None).await.is_err());
        assert!(worktrees.entries.is_empty());
        checked(&mut git(
            &source.root,
            &["config", "--unset", "filter.fixture.smudge"],
        ))
        .await
        .unwrap();

        let checkout = worktrees.create(instance(4), &source, None).await.unwrap();
        let original = checkout.root.with_extension("moved");
        fs::rename(&checkout.root, &original).unwrap();
        fs::create_dir(&checkout.root).unwrap();
        fs::write(checkout.root.join("unrelated"), "unrelated").unwrap();
        assert!(worktrees.reap(instance(4)).await.is_err());
        assert!(checkout.root.join("unrelated").exists());
        assert!(original.join("content").exists());
    }
}
