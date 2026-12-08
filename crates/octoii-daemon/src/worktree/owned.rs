//! Native effects for Session-owned worktrees. Remote receipts use their own executor fence.

use std::num::NonZeroU64;

use bytes::Bytes;
use octoii_core::{ProcId, ProcIsolation, ProcRecord, WorkspaceId, WorktreeDelivery};
use octoii_storage::{HostId, WorktreeIdentity, WorktreeLease, WorktreeLeaseState};

use super::*;

pub(crate) struct CollectedWorktree {
    pub(crate) lease: WorktreeLease,
    pub(crate) delivery: WorktreeDelivery,
    pub(crate) patch: Option<Bytes>,
}

impl Worktrees {
    pub(super) async fn plan_owned(
        &self,
        record: &ProcRecord,
        source: &WorkspaceRegistration,
        parent: Option<&WorktreeLease>,
        now: u64,
    ) -> io::Result<WorktreeLease> {
        let ProcIsolation::Worktree { base_ref } = &record.isolation else {
            return Err(invalid("Proc has no Worktree isolation"));
        };
        let reference = base_ref.as_deref().unwrap_or("HEAD");
        if !valid_ref(reference) {
            return Err(invalid("invalid Worktree base ref"));
        }
        let git_identity = verify_source(source).await?;
        let from = if let Some(parent) = parent {
            if parent.host.0 != record.host.0
                || workspace(parent) != *source
                || record.spawned_by != Some(ProcId(parent.proc))
                || !matches!(parent.state, WorktreeLeaseState::Active)
            {
                return Err(invalid("parent Worktree scope changed"));
            }
            self.verify_owned_checkout(parent).await?;
            &parent.path
        } else {
            &source.root
        };
        let base_commit = git_text(
            from,
            &[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{reference}^{{commit}}"),
            ],
        )
        .await?;
        if !commit_id(&base_commit) {
            return Err(invalid("Git did not resolve a Worktree base commit"));
        }
        let instance = record.instance();
        let lease = WorktreeLease {
            session: record.session_id.0,
            proc: record.id.0,
            instance_gen: NonZeroU64::new(instance.instance_gen)
                .ok_or_else(|| invalid("missing Proc generation"))?,
            host: HostId(record.host.0),
            workspace: source.id.0,
            workspace_root: source.root.clone(),
            workspace_generation: NonZeroU64::new(source.generation)
                .ok_or_else(|| invalid("missing Workspace generation"))?,
            workspace_identity: stored_identity(source.identity),
            git_identity: stored_identity(git_identity),
            checkout_identity: None,
            path: self.directory.join(key(instance)),
            branch: branch(instance),
            base_commit,
            created_ms: now,
            state: WorktreeLeaseState::Reserved,
        };
        self.verify_owned_coordinate(&lease)?;
        Ok(lease)
    }

    pub(super) async fn pin_owned(&self, lease: &WorktreeLease) -> io::Result<WorktreeIdentity> {
        self.verify_owned_coordinate(lease)?;
        verify_owned_source(lease).await?;
        if lease.state != WorktreeLeaseState::Reserved || lease.checkout_identity.is_some() {
            return Err(invalid("Worktree directory is already pinned"));
        }
        fs::create_dir(&lease.path)?;
        match crate::platform::workspace::workspace_identity(&lease.path) {
            Ok(identity) => Ok(stored_identity(identity)),
            Err(error) => {
                let _ = fs::remove_dir(&lease.path);
                Err(error)
            }
        }
    }

    pub(super) async fn populate_owned(
        &mut self,
        lease: &WorktreeLease,
    ) -> io::Result<WorkspaceRegistration> {
        #[cfg(test)]
        if let Some((started, duration)) = self.slow_create.take() {
            let _ = started.send(());
            tokio::time::sleep(duration).await;
        }
        self.verify_owned_coordinate(lease)?;
        if lease.state != WorktreeLeaseState::Reserved {
            return Err(invalid("Worktree is not reserved for creation"));
        }
        verify_pinned_path(lease)?;
        verify_owned_source(lease).await?;
        if fs::read_dir(&lease.path)?.next().is_some() {
            return Err(invalid("reserved Worktree directory is not empty"));
        }
        checked(
            git(
                &lease.workspace_root,
                &[
                    "worktree",
                    "add",
                    "--no-checkout",
                    "-b",
                    &lease.branch,
                    "--",
                ],
            )
            .arg(&lease.path)
            .arg(&lease.base_commit),
        )
        .await?;
        self.verify_owned_checkout(lease).await?;
        verify_branch(lease).await?;
        checked(&mut git(
            &lease.path,
            &[
                "reset",
                "--hard",
                "--no-recurse-submodules",
                &lease.base_commit,
            ],
        ))
        .await?;
        verify_pinned_path(lease)?;
        Ok(WorkspaceRegistration {
            root: lease.path.clone(),
            identity: identity(lease.checkout_identity.expect("verified directory pin")),
            ..workspace(lease)
        })
    }

    pub(super) async fn collect_owned(
        &self,
        lease: WorktreeLease,
    ) -> io::Result<Option<CollectedWorktree>> {
        self.verify_owned_checkout(&lease).await?;
        let head = verify_branch(&lease).await?;
        let status = patch::run_bounded(
            &mut git(
                &lease.path,
                &[
                    "status",
                    "--porcelain=v1",
                    "-z",
                    "--untracked-files=all",
                    "--ignored",
                    "--ignore-submodules=none",
                ],
            ),
            None,
        )
        .await?;
        if status.is_empty() && head == lease.base_commit {
            return Ok(None);
        }
        let (diff_stat, patch) = match patch::read_owned_patch(&lease.path, &lease.base_commit).await {
            Ok((stat, patch)) if !patch.is_empty() => (stat, Some(patch.into())),
            Ok(_) => ("Branch contains local output without an exportable file diff.".into(), None),
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                ("Local changes are retained. The patch exceeds export limits or contains unsupported content.".into(), None)
            }
            Err(error) => return Err(error),
        };
        self.verify_owned_checkout(&lease).await?;
        if verify_branch(&lease).await? != head {
            return Err(invalid("Worktree HEAD moved during output collection"));
        }
        let delivery = WorktreeDelivery {
            branch: lease.branch.clone(),
            worktree_path: lease.path.clone(),
            base_commit: lease.base_commit.clone(),
            head_commit: head,
            diff_stat,
            patch_artifact: None,
        };
        delivery.validate().map_err(io::Error::other)?;
        Ok(Some(CollectedWorktree {
            lease,
            delivery,
            patch,
        }))
    }

    pub(super) async fn reap_owned(&self, lease: &WorktreeLease) -> io::Result<()> {
        self.verify_owned_coordinate(lease)?;
        verify_owned_source(lease).await?;
        match fs::symlink_metadata(&lease.path) {
            Ok(_) => verify_pinned_path(lease)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if lease.checkout_identity.is_none() {
                    return Ok(());
                }
                let listing = worktree_listing(lease).await?;
                if let Some(entry) = worktree_registration(&listing, &lease.path) {
                    let branch = format!("branch refs/heads/{}", lease.branch);
                    if !entry
                        .split(|&byte| byte == 0)
                        .any(|field| field == branch.as_bytes())
                    {
                        return Err(invalid("missing Worktree has a different Git registration"));
                    }
                    checked(
                        git(
                            &lease.workspace_root,
                            &["worktree", "remove", "--force", "--"],
                        )
                        .arg(&lease.path),
                    )
                    .await?;
                }
                return Ok(());
            }
            Err(error) => return Err(error),
        }
        match fs::symlink_metadata(lease.path.join(".git")) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return fs::remove_dir(&lease.path);
            }
            Err(error) => return Err(error),
            Ok(_) => self.verify_owned_checkout(lease).await?,
        }
        let checked_out = git_text(&lease.path, &["rev-parse", "--abbrev-ref", "HEAD"]).await?;
        let head = git_text(&lease.path, &["rev-parse", "--verify", "HEAD"]).await?;
        if !commit_id(&head) {
            return Err(invalid("invalid Worktree HEAD"));
        }
        let reference = format!("refs/heads/{}", lease.branch);
        if checked_out == lease.branch {
            // Detach only this verified linked checkout. If cleanup is
            // interrupted, its pinned checkout still proves the final HEAD.
            checked(&mut git(
                &lease.path,
                &["update-ref", "--no-deref", "HEAD", &head],
            ))
            .await?;
        } else if checked_out != "HEAD" {
            return Err(invalid("owned Worktree now holds a different branch"));
        }
        let listing = worktree_listing(lease).await?;
        let attached = format!("branch {reference}");
        if listing
            .split(|&byte| byte == 0)
            .any(|field| field == attached.as_bytes())
        {
            return Err(invalid("owned Worktree branch is checked out elsewhere"));
        }
        self.verify_owned_checkout(lease).await?;
        if let Some(tip) = branch_tip(lease, &reference).await? {
            if tip != head {
                return Err(invalid("owned Worktree branch changed before cleanup"));
            }
            checked(&mut git(
                &lease.workspace_root,
                &["update-ref", "-d", &reference, &head],
            ))
            .await?;
        }
        self.verify_owned_checkout(lease).await?;
        checked(
            git(
                &lease.workspace_root,
                &["worktree", "remove", "--force", "--"],
            )
            .arg(&lease.path),
        )
        .await?;
        Ok(())
    }

    async fn registered_path(&self, lease: &WorktreeLease) -> io::Result<bool> {
        let listing = worktree_listing(lease).await?;
        Ok(worktree_registration(&listing, &lease.path).is_some())
    }

    fn verify_owned_coordinate(&self, lease: &WorktreeLease) -> io::Result<()> {
        lease.validate().map_err(io::Error::other)?;
        let instance = lease_instance(lease);
        if lease.path != self.directory.join(key(instance))
            || lease.branch != branch(instance)
            || self.entries.contains_key(&instance)
        {
            return Err(invalid("Worktree does not match the owned coordinate"));
        }
        Ok(())
    }

    async fn verify_owned_checkout(&self, lease: &WorktreeLease) -> io::Result<()> {
        self.verify_owned_coordinate(lease)?;
        verify_owned_source(lease).await?;
        verify_pinned_path(lease)?;
        if git_path(
            &lease.path,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .await?
            != lease.workspace_root.join(".git")
            || git_path(&lease.path, &["rev-parse", "--show-toplevel"]).await? != lease.path
            || !self.registered_path(lease).await?
        {
            return Err(invalid(
                "Worktree checkout no longer matches its Session lease",
            ));
        }
        Ok(())
    }
}

fn worktree_registration<'a>(mut listing: &'a [u8], path: &Path) -> Option<&'a [u8]> {
    let target = path.as_os_str().as_encoded_bytes();
    while !listing.is_empty() {
        let end = listing
            .windows(2)
            .position(|separator| separator == b"\0\0")
            .unwrap_or(listing.len());
        let entry = &listing[..end];
        if entry
            .split(|&byte| byte == 0)
            .next()
            .and_then(|field| field.strip_prefix(b"worktree "))
            == Some(target)
        {
            return Some(entry);
        }
        listing = listing.get(end + 2..).unwrap_or_default();
    }
    None
}

async fn branch_tip(lease: &WorktreeLease, reference: &str) -> io::Result<Option<String>> {
    let output = timeout(
        GIT_TIMEOUT,
        git(
            &lease.workspace_root,
            &["rev-parse", "--verify", "--quiet", reference],
        )
        .output(),
    )
    .await
    .map_err(io::Error::other)??;
    if output.status.code() == Some(1) && output.stdout.is_empty() {
        return Ok(None);
    }
    if !output.status.success() {
        return Err(invalid("could not verify owned Worktree branch"));
    }
    let bytes = output.stdout.strip_suffix(b"\n").unwrap_or(&output.stdout);
    let tip = std::str::from_utf8(bytes).map_err(io::Error::other)?;
    if !commit_id(tip) {
        return Err(invalid("invalid Worktree branch tip"));
    }
    Ok(Some(tip.to_owned()))
}

async fn worktree_listing(lease: &WorktreeLease) -> io::Result<Vec<u8>> {
    patch::run_bounded(
        &mut git(
            &lease.workspace_root,
            &["worktree", "list", "--porcelain", "-z"],
        ),
        None,
    )
    .await
}

async fn verify_branch(lease: &WorktreeLease) -> io::Result<String> {
    if git_text(&lease.path, &["rev-parse", "--abbrev-ref", "HEAD"]).await? != lease.branch {
        return Err(invalid("owned Worktree branch changed"));
    }
    let head = git_text(&lease.path, &["rev-parse", "--verify", "HEAD"]).await?;
    if !commit_id(&head) {
        return Err(invalid("invalid Worktree HEAD"));
    }
    Ok(head)
}

async fn verify_owned_source(lease: &WorktreeLease) -> io::Result<()> {
    if stored_identity(verify_source(&workspace(lease)).await?) != lease.git_identity {
        return Err(invalid("owned Worktree repository identity changed"));
    }
    Ok(())
}

fn verify_pinned_path(lease: &WorktreeLease) -> io::Result<()> {
    let current = crate::platform::workspace::workspace_identity(&lease.path)?;
    if lease.checkout_identity != Some(stored_identity(current)) {
        return Err(invalid("owned Worktree directory identity changed"));
    }
    Ok(())
}

pub(super) fn lease_instance(lease: &WorktreeLease) -> ProcInstance {
    ProcInstance {
        proc_id: ProcId(lease.proc),
        instance_gen: lease.instance_gen.get(),
    }
}

pub(super) fn workspace(lease: &WorktreeLease) -> WorkspaceRegistration {
    WorkspaceRegistration {
        id: WorkspaceId(lease.workspace),
        generation: lease.workspace_generation.get(),
        root: lease.workspace_root.clone(),
        identity: identity(lease.workspace_identity),
    }
}

fn stored_identity(id: WorkspaceIdentity) -> WorktreeIdentity {
    WorktreeIdentity {
        device: id.device,
        inode: id.inode,
    }
}

fn identity(id: WorktreeIdentity) -> WorkspaceIdentity {
    WorkspaceIdentity {
        device: id.device,
        inode: id.inode,
    }
}

pub(crate) fn branch(instance: ProcInstance) -> String {
    format!(
        "octoii/wt/{}-{}",
        &instance.proc_id.to_string()[..16],
        instance.instance_gen
    )
}

fn invalid(detail: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, detail)
}
