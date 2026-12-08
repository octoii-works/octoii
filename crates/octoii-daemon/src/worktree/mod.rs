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

use octoii_core::{ProcInstance, WorkspaceIdentity, WorkspaceRegistration};
use serde::{Deserialize, Serialize};
use tokio::{process::Command, time::timeout};

use crate::store::files;

mod patch;
pub(crate) use patch::RemoteWorktree;
mod owned;
pub(crate) use owned::CollectedWorktree;
pub(crate) use owned::branch as owned_branch;
mod resident;
pub(crate) use resident::retained_lease;
mod service;
pub(crate) use service::WorktreeService;

const GIT_TIMEOUT: Duration = Duration::from_secs(15);
const CHECK_INTERVAL_MS: u64 = 5_000;
const RECORD_LIMIT: usize = 64 * 1024;

pub(super) struct Worktrees {
    directory: PathBuf,
    entries: BTreeMap<ProcInstance, Checkout>,
    next_check: u64,
    #[cfg(test)]
    pub(super) slow_create: Option<(tokio::sync::oneshot::Sender<()>, Duration)>,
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
            #[cfg(test)]
            slow_create: None,
        })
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
        let identity = crate::platform::workspace::workspace_identity(&path)?;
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
        if now_ms < self.next_check {
            return false;
        }
        self.next_check = now_ms.saturating_add(CHECK_INTERVAL_MS);
        true
    }

    pub(crate) fn contains(&self, instance: ProcInstance) -> bool {
        self.entries.contains_key(&instance)
    }

    pub(super) fn completed(&mut self, instance: ProcInstance) {
        self.entries.remove(&instance);
    }

    pub(super) async fn reap(&mut self, instance: ProcInstance) -> io::Result<()> {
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

struct Cleanup {
    directory: PathBuf,
    checkout: Checkout,
}

impl Cleanup {
    fn instance(&self) -> ProcInstance {
        self.checkout.instance
    }

    async fn reap(self) -> io::Result<bool> {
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
        if self.identity != Some(crate::platform::workspace::workspace_identity(path)?)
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
    if crate::platform::workspace::workspace_identity(root)? != source.identity {
        return Err(io::Error::other(
            "registered Worktree source identity changed",
        ));
    }
    let git_dir = root.join(".git");
    let identity = crate::platform::workspace::workspace_identity(&git_dir)?;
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

pub(crate) fn git(directory: &Path, args: &[&str]) -> Command {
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
            identity: crate::platform::workspace::workspace_identity(&root).unwrap(),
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

    fn proc_for_checkout(
        id: u8,
        source: &WorkspaceRegistration,
        base: Option<&str>,
    ) -> octoii_core::ProcRecord {
        use octoii_core::{HostId, ProcIsolation, ProcKind, ProcState, SessionId};
        let proc = instance(id);
        octoii_core::ProcRecord {
            id: proc.proc_id,
            instance_gen: proc.instance_gen,
            display_ref: "p1".into(),
            name: None,
            depth: 0,
            budget: Default::default(),
            isolation: ProcIsolation::Worktree {
                base_ref: base.map(str::to_owned),
            },
            kind: ProcKind::Agent,
            session_id: SessionId([2; 16]),
            spawned_by: None,
            host: HostId([3; 32]),
            driver: octoii_core::DriverKind::Builtin,
            provider_binding: None,
            account_source: Default::default(),
            access_mode: Default::default(),
            work_mode: Default::default(),
            state: ProcState::Starting,
            cwd_hint: source.root.to_string_lossy().into_owned(),
            created_ms: 1,
            exited_ms: None,
        }
    }

    async fn create_owned(
        worktrees: &mut Worktrees,
        source: &WorkspaceRegistration,
        id: u8,
        base: Option<&str>,
    ) -> (octoii_storage::WorktreeLease, WorkspaceRegistration) {
        let record = proc_for_checkout(id, source, base);
        let mut lease = worktrees
            .plan_owned(&record, source, None, 1)
            .await
            .unwrap();
        lease.checkout_identity = Some(worktrees.pin_owned(&lease).await.unwrap());
        let checkout = worktrees.populate_owned(&lease).await.unwrap();
        lease.state = octoii_storage::WorktreeLeaseState::Active;
        (lease, checkout)
    }

    #[tokio::test]
    async fn creates_owned_branch_and_reclaims_exact_checkout_after_reopening() {
        let (_temporary, profile, source) = fixture().await;
        let mut worktrees = Worktrees::open(&profile).unwrap();
        fs::write(source.root.join("content"), "uncommitted original\n").unwrap();
        let (lease, checkout) =
            create_owned(&mut worktrees, &source, 1, Some("refs/heads/main")).await;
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
            lease.branch
        );
        assert!(lease.branch.starts_with("octoii/wt/"));
        drop(worktrees);
        let restored = Worktrees::open(&profile).unwrap();
        let target = checkout.root.clone();
        assert!(
            restored
                .collect_owned(lease.clone())
                .await
                .unwrap()
                .is_none()
        );
        restored.reap_owned(&lease).await.unwrap();
        assert!(!target.exists());
        assert!(
            !git(
                &source.root,
                &[
                    "show-ref",
                    "--verify",
                    "--quiet",
                    &format!("refs/heads/{}", lease.branch)
                ]
            )
            .status()
            .await
            .unwrap()
            .success()
        );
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
    async fn owned_output_retains_ignored_files_and_exports_committed_and_untracked_changes() {
        let (_temporary, profile, source) = fixture().await;
        let mut worktrees = Worktrees::open(&profile).unwrap();
        let (dirty_lease, dirty) = create_owned(&mut worktrees, &source, 2, None).await;
        fs::write(dirty.root.join("ignored"), "preserve generated output").unwrap();
        let ignored = worktrees.collect_owned(dirty_lease).await.unwrap().unwrap();
        assert!(ignored.patch.is_none());
        assert!(dirty.root.join("ignored").exists());

        let (committed_lease, committed) = create_owned(&mut worktrees, &source, 3, None).await;
        fs::write(committed.root.join("content"), "local result\n").unwrap();
        checked(&mut git(&committed.root, &["add", "--", "content"]))
            .await
            .unwrap();
        commit(&committed.root).await;
        fs::write(committed.root.join("new-note"), "untracked result\n").unwrap();
        let collected = worktrees
            .collect_owned(committed_lease)
            .await
            .unwrap()
            .unwrap();
        let patch = String::from_utf8(collected.patch.unwrap().to_vec()).unwrap();
        assert!(patch.contains("-base\n+local result\n"));
        assert!(patch.contains("+untracked result\n"));
        assert!(collected.delivery.diff_stat.contains("new-note"));
        assert_ne!(
            collected.delivery.head_commit,
            collected.delivery.base_commit
        );
        assert!(
            git_text(&committed.root, &["ls-files", "--", "new-note"])
                .await
                .unwrap()
                .is_empty()
        );
        assert!(committed.root.exists());
    }

    #[tokio::test]
    async fn nested_checkout_uses_the_verified_parent_head() {
        let (_temporary, profile, source) = fixture().await;
        let mut worktrees = Worktrees::open(&profile).unwrap();
        let (parent, root) = create_owned(&mut worktrees, &source, 10, None).await;
        fs::write(root.root.join("content"), "parent commit\n").unwrap();
        checked(&mut git(&root.root, &["add", "--", "content"]))
            .await
            .unwrap();
        commit(&root.root).await;
        fs::write(root.root.join("content"), "uncommitted parent change\n").unwrap();
        let mut child = proc_for_checkout(11, &source, None);
        child.spawned_by = Some(ProcId(parent.proc));
        let mut lease = worktrees
            .plan_owned(&child, &source, Some(&parent), 2)
            .await
            .unwrap();
        lease.checkout_identity = Some(worktrees.pin_owned(&lease).await.unwrap());
        let child = worktrees.populate_owned(&lease).await.unwrap();
        assert_ne!(lease.base_commit, parent.base_commit);
        assert_eq!(
            fs::read_to_string(child.root.join("content")).unwrap(),
            "parent commit\n"
        );
    }

    #[tokio::test]
    async fn rollback_never_deletes_a_preexisting_branch() {
        let (_temporary, profile, source) = fixture().await;
        let mut worktrees = Worktrees::open(&profile).unwrap();
        let record = proc_for_checkout(12, &source, None);
        let mut lease = worktrees
            .plan_owned(&record, &source, None, 1)
            .await
            .unwrap();
        checked(&mut git(
            &source.root,
            &["branch", "--", &lease.branch, &lease.base_commit],
        ))
        .await
        .unwrap();
        lease.checkout_identity = Some(worktrees.pin_owned(&lease).await.unwrap());
        assert!(worktrees.populate_owned(&lease).await.is_err());
        worktrees.reap_owned(&lease).await.unwrap();
        assert!(!lease.path.exists());
        assert_eq!(
            git_text(&source.root, &["rev-parse", "--verify", &lease.branch])
                .await
                .unwrap(),
            lease.base_commit
        );
    }

    #[tokio::test]
    async fn missing_path_does_not_authorize_reclaiming_a_foreign_git_registration() {
        use octoii_storage::WorktreeIdentity;

        let (_temporary, profile, source) = fixture().await;
        let worktrees = Worktrees::open(&profile).unwrap();
        let record = proc_for_checkout(14, &source, None);
        let mut lease = worktrees
            .plan_owned(&record, &source, None, 1)
            .await
            .unwrap();
        checked(
            git(&source.root, &["worktree", "add", "--detach", "--"])
                .arg(&lease.path)
                .arg(&lease.base_commit),
        )
        .await
        .unwrap();
        let identity = crate::platform::workspace::workspace_identity(&lease.path).unwrap();
        let moved = lease.path.with_extension("moved");
        fs::rename(&lease.path, &moved).unwrap();

        worktrees.reap_owned(&lease).await.unwrap();
        lease.checkout_identity = Some(WorktreeIdentity {
            device: identity.device,
            inode: identity.inode,
        });
        assert!(worktrees.reap_owned(&lease).await.is_err());
        let listing = git_text(&source.root, &["worktree", "list", "--porcelain"])
            .await
            .unwrap();
        assert!(listing.contains(&format!("worktree {}", lease.path.display())));
        assert_eq!(fs::read_to_string(moved.join("content")).unwrap(), "base\n");
    }

    #[test]
    fn retained_session_lease_survives_restart_and_reaps_on_explicit_stop() {
        assert_retained_session_lifecycle(None);
    }

    #[test]
    fn retained_session_lease_reaps_only_after_its_deadline() {
        assert_retained_session_lifecycle(Some(1));
    }

    fn assert_retained_session_lifecycle(ttl_secs: Option<u64>) {
        use octoii_core::{
            CallerPrincipal, Cascade, DriverAdmission, ProcBudget, ProcIsolation, ProcRef,
            ProcState, SpawnRequest,
        };
        use octoii_protocol::syscall::{Syscall, SyscallReply};
        use octoii_storage::WorktreeLeaseState;

        crate::test_support::hub::run_native_fixture(move || async move {
            let (_repository, _, source) = fixture().await;
            let directory = tempfile::tempdir().unwrap();
            let profile = crate::test_profile::init(directory.path()).await.unwrap();
            let socket = directory.path().join("fixture.sock");
            let runtime = crate::exec::ProcManager::open(&profile, socket.clone(), None)
                .await
                .unwrap();
            let human = CallerPrincipal::human_root();
            let SyscallReply::Workspace(workspace) = runtime
                .call(
                    &human,
                    Syscall::WorkspaceRegister {
                        path: source.root,
                        id: None,
                    },
                )
                .await
                .unwrap()
            else {
                panic!("expected Workspace")
            };
            let SyscallReply::Session(session) = runtime
                .call(
                    &human,
                    Syscall::SessionCreate {
                        workspace: workspace.id,
                        title: "Owned checkout".into(),
                    },
                )
                .await
                .unwrap()
            else {
                panic!("expected Session")
            };
            let mut state = runtime.state.clone();
            let instance = instance(13);
            let now = runtime.now();
            let (_, delta) = state
                .kernel
                .stage(|tx| {
                    tx.begin_spawn(
                        &human,
                        session.id,
                        SpawnRequest {
                            program: "/bin/true".into(),
                            isolation: ProcIsolation::Worktree { base_ref: None },
                            budget: Some(ProcBudget {
                                idle_ttl_secs: ttl_secs,
                                ..Default::default()
                            }),
                            ..Default::default()
                        },
                        DriverAdmission::native_pty(),
                        instance.proc_id,
                        now,
                    )
                })
                .unwrap();
            state.publish(delta).await.unwrap();
            let (checkout, active, creation) = state
                .create_owned_worktree(session.id, instance, None, &workspace)
                .await
                .unwrap();
            assert_eq!(active.state, WorktreeLeaseState::Active);
            assert_eq!(
                state
                    .store
                    .worktree_lease(session.id, instance)
                    .await
                    .unwrap(),
                Some(active.clone())
            );
            fs::write(checkout.root.join("content"), "reviewed output\n").unwrap();
            let (_, delta) = state
                .kernel
                .stage(|tx| {
                    tx.set_cwd_hint(instance, checkout.root.to_string_lossy().into_owned())?;
                    tx.complete_start(instance, DriverAdmission::native_pty(), now)?;
                    tx.transition(instance, ProcState::Exited { code: Some(0) }, now)
                })
                .unwrap();
            state.publish(delta).await.unwrap();
            drop(creation);
            state.maintain_worktrees(now).await.unwrap();
            let retained = state
                .store
                .worktree_lease(session.id, instance)
                .await
                .unwrap()
                .unwrap();
            let WorktreeLeaseState::Retained {
                published_ms,
                expires_ms,
            } = retained.state
            else {
                panic!("expected Retained Worktree")
            };
            assert_eq!(expires_ms, ttl_secs.map(|ttl| published_ms + ttl * 1_000));
            runtime.shutdown_store().await.unwrap();
            drop(state);
            drop(runtime);

            let reopened = crate::exec::ProcManager::open(&profile, socket, None)
                .await
                .unwrap();
            assert_eq!(
                reopened
                    .store
                    .worktree_lease(session.id, instance)
                    .await
                    .unwrap(),
                Some(retained)
            );
            assert_eq!(
                fs::read_to_string(checkout.root.join("content")).unwrap(),
                "reviewed output\n"
            );
            if let Some(expiry) = expires_ms {
                reopened.state.maintain_worktrees(expiry - 1).await.unwrap();
                assert!(checkout.root.exists());
                reopened
                    .state
                    .maintain_worktrees(expiry + CHECK_INTERVAL_MS)
                    .await
                    .unwrap();
            } else {
                reopened
                    .call(
                        &human,
                        Syscall::Stop {
                            target: ProcRef::local(instance.proc_id.to_string()),
                            cascade: Cascade::No,
                        },
                    )
                    .await
                    .unwrap();
            }
            assert!(!checkout.root.exists());
            assert!(
                reopened
                    .store
                    .worktree_lease(session.id, instance)
                    .await
                    .unwrap()
                    .is_none()
            );
        });
    }

    #[tokio::test]
    async fn rejects_option_refs_filters_and_replaced_checkout_paths() {
        let (_temporary, profile, source) = fixture().await;
        let mut worktrees = Worktrees::open(&profile).unwrap();
        let invalid = proc_for_checkout(4, &source, Some("--force"));
        assert!(
            worktrees
                .plan_owned(&invalid, &source, None, 1)
                .await
                .is_err()
        );
        checked(&mut git(
            &source.root,
            &["config", "filter.fixture.smudge", "/bin/false"],
        ))
        .await
        .unwrap();
        let record = proc_for_checkout(4, &source, None);
        assert!(
            worktrees
                .plan_owned(&record, &source, None, 1)
                .await
                .is_err()
        );
        assert!(worktrees.entries.is_empty());
        checked(&mut git(
            &source.root,
            &["config", "--unset", "filter.fixture.smudge"],
        ))
        .await
        .unwrap();

        let (lease, checkout) = create_owned(&mut worktrees, &source, 4, None).await;
        let original = checkout.root.with_extension("moved");
        fs::rename(&checkout.root, &original).unwrap();
        fs::create_dir(&checkout.root).unwrap();
        fs::write(checkout.root.join("unrelated"), "unrelated").unwrap();
        assert!(worktrees.reap_owned(&lease).await.is_err());
        assert!(checkout.root.join("unrelated").exists());
        assert!(original.join("content").exists());
    }
}
