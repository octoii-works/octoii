use std::{
    collections::BTreeSet,
    path::{Component, Path, PathBuf},
    rc::Rc,
};

use octoii_core::{
    catalog::{DeviceCapability, WorkspaceSpec, workspace_key},
    driver::DriverBinding,
    permissions::Writes,
    schema::{decode, encode},
};
use octoii_ext_std::{
    GitExtension, WorkspaceHost, WorkspacePatch, WorkspaceRequest, WorktreeAction,
};
use serde_json::{Value, json};
use siphon_store::Durability;

use crate::{Error, LocalProfile, Result};

pub(crate) struct ProfileWorkspaces {
    profile: Rc<LocalProfile>,
    current: Option<String>,
}

impl ProfileWorkspaces {
    pub(crate) fn new(profile: Rc<LocalProfile>, current: Option<String>) -> Self {
        Self { profile, current }
    }

    fn authorized(&self, id: &str, writes: Writes) -> Result<()> {
        if self.current.as_deref() == Some(id) || writes == Writes::Anywhere {
            Ok(())
        } else {
            Err(Error::UnknownWorkspace(id.into()))
        }
    }

    async fn root(&self, id: &str, writes: Writes) -> Result<PathBuf> {
        self.authorized(id, writes)?;
        self.profile.workspace_root(id).await
    }

    async fn destination(&self, path: PathBuf, writes: Writes) -> Result<PathBuf> {
        let current = match &self.current {
            Some(id) => Some(self.profile.workspace_root(id).await?),
            None => None,
        };
        let path = if path.is_absolute() {
            path
        } else {
            current.as_ref().ok_or(Error::InvalidWorkspace)?.join(path)
        };
        self.validate_path(path, current.as_deref(), writes)
    }

    fn validate_path(
        &self,
        path: PathBuf,
        current: Option<&Path>,
        writes: Writes,
    ) -> Result<PathBuf> {
        let path = match path.symlink_metadata() {
            Ok(_) => path.canonicalize()?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let parent = path
                    .parent()
                    .ok_or(Error::InvalidWorkspace)?
                    .canonicalize()?;
                parent.join(path.file_name().ok_or(Error::InvalidWorkspace)?)
            }
            Err(error) => return Err(error.into()),
        };
        if path.starts_with(self.profile.directory())
            || self.profile.directory().starts_with(&path)
            || writes == Writes::Workspace && current.is_none_or(|root| !path.starts_with(root))
        {
            return Err(Error::InvalidWorkspace);
        }
        Ok(path)
    }

    async fn apply(&self, request: WorkspaceRequest, writes: Writes) -> Result<Value> {
        let profile = &self.profile;
        Ok(match request {
            WorkspaceRequest::List => {
                let mut workspaces = profile.workspaces().await?;
                workspaces.retain(|workspace| self.authorized(&workspace.id, writes).is_ok());
                json!(workspaces)
            }
            WorkspaceRequest::Read { id } => {
                self.authorized(&id, writes)?;
                json!(profile.workspace(&id).await?)
            }
            WorkspaceRequest::Create { path } => {
                let path = self.destination(path, writes).await?;
                json!(profile.register_workspace(path).await?)
            }
            WorkspaceRequest::Update { id, config } => {
                let root = self.root(&id, writes).await?;
                let key = workspace_key(&id);
                let catalog = profile.catalog();
                loop {
                    let mut tx = catalog.begin().await?;
                    let record = catalog
                        .get_in(&tx, &key)
                        .await?
                        .ok_or_else(|| Error::UnknownWorkspace(id.clone()))?;
                    let mut workspace: WorkspaceSpec = decode(record.as_ref())?;
                    let checkout = workspace
                        .checkout(profile.device_id())
                        .ok_or(Error::InvalidWorkspace)?;
                    if Path::new(&checkout.root_path) != root {
                        return Err(Error::WorkspaceBindingChanged(id));
                    }
                    update_config(&mut workspace, &root, &config)?;
                    let at = profile.commit_time(tx.snapshot())?;
                    tx.put(key.clone(), encode(&workspace)?)?;
                    match catalog.commit(tx, at, Durability::FullSync).await {
                        Ok(_) => return Ok(json!(workspace)),
                        Err(siphon_db::DbError::Conflict(_)) => continue,
                        Err(error) => return Err(error.into()),
                    }
                }
            }
            WorkspaceRequest::Delete { id } => {
                self.root(&id, writes).await?;
                profile.remove_catalog(workspace_key(&id)).await?;
                json!({"id":id,"status":"unregistered"})
            }
            WorkspaceRequest::Clone { id, path } => {
                let source = self.root(&id, writes).await?;
                let target = self.destination(path, writes).await?;
                if target.starts_with(&source) {
                    return Err(Error::InvalidService(
                        "clone destination must be outside the source",
                    ));
                }
                clone_checkout(&source, &target).await?;
                json!(profile.register_workspace(target).await?)
            }
            WorkspaceRequest::Hosts => {
                let mut devices = profile.devices().await?;
                devices.retain(|device| {
                    device.id == profile.device_id()
                        || device.capabilities.contains(&DeviceCapability::Sandbox)
                        || device
                            .capabilities
                            .contains(&DeviceCapability::LinuxSandbox)
                });
                json!(devices)
            }
            WorkspaceRequest::Relocate {
                id,
                new_path,
                move_files,
            } => self.relocate(id, new_path, move_files, writes).await?,
            WorkspaceRequest::Worktree { id, action } => {
                let git = self.git(&id, writes).await?;
                git_worktree(&git, &id, action).await?
            }
            WorkspaceRequest::Diff { id } => {
                let git = self.git(&id, writes).await?;
                json!(git.diff_view(id).await.map_err(Error::Extension)?)
            }
            WorkspaceRequest::Checkpoint { id, name } => {
                if !valid_identifier(&name) {
                    return Err(Error::InvalidService(
                        "checkpoint name must use letters, digits, hyphens or underscores",
                    ));
                }
                let git = self.git(&id, writes).await?;
                let tree = git.snapshot_tree().await.map_err(Error::Extension)?;
                let reference = format!("refs/octoii/checkpoints/{name}");
                git.command(&["update-ref", &reference, &tree])
                    .await
                    .map_err(Error::Extension)?;
                json!({"id":id,"ref":reference,"revision":tree})
            }
        })
    }

    async fn git(&self, id: &str, writes: Writes) -> Result<GitExtension> {
        let root = self.root(id, writes).await?;
        if git_common_id(&root).await?.is_none() {
            return Err(Error::InvalidService(
                "this operation requires a Git-backed project",
            ));
        }
        Ok(GitExtension::new(root))
    }

    async fn relocate(
        &self,
        id: String,
        new_path: PathBuf,
        move_files: bool,
        writes: Writes,
    ) -> Result<Value> {
        self.authorized(&id, writes)?;
        let device = self.profile.device_id();
        let workspace = self.profile.workspace(&id).await?;
        let from = workspace
            .checkout(device)
            .ok_or(Error::InvalidWorkspace)?
            .clone();
        crate::workspace_registration::verify(self.profile.directory(), &id, &from.root_path)?;
        let source = Path::new(&from.root_path);
        let target = if new_path.is_absolute() {
            new_path
        } else {
            source.join(new_path)
        };
        let target = self.validate_path(
            target,
            self.current
                .as_deref()
                .filter(|current| *current == id)
                .map(|_| source),
            writes,
        )?;
        if target == source {
            return Ok(json!(workspace));
        }
        if target.starts_with(source) || source.starts_with(&target) {
            return Err(Error::InvalidService(
                "relocation requires separate checkout directories",
            ));
        }
        for thread in self
            .profile
            .threads()
            .await?
            .into_iter()
            .filter(|thread| thread.workspace_id.as_deref() == Some(&id))
        {
            let meta = self.profile.thread_metadata(thread.scope_id).await?;
            if matches!(meta.driver_binding, DriverBinding::External { .. }) {
                return Err(Error::InvalidService(
                    "external session relocation requires a coordinated handoff",
                ));
            }
        }
        let target_path = target.to_str().ok_or(Error::InvalidWorkspace)?;
        let folder_identity = if move_files {
            if target.exists() || !source.is_dir() || source.canonicalize()? != source {
                return Err(Error::InvalidWorkspace);
            }
            let folder_identity = if from.git_common_id.is_some() {
                let status = GitExtension::new(source.to_owned())
                    .command(&["status", "--porcelain", "--untracked-files=all"])
                    .await
                    .map_err(Error::Extension)?;
                if !status.is_empty() {
                    return Ok(json!({
                        "needs_choice":"dirty_worktree",
                        "summary":status,
                        "options":["keep_files_at_source"],
                    }));
                }
                None
            } else {
                Some(directory_identity(&source.metadata()?)?)
            };
            tokio::fs::create_dir(&target).await?;
            if let Err(error) = tokio::fs::rename(source, &target).await {
                let _ = tokio::fs::remove_dir(&target).await;
                return Err(error.into());
            }
            folder_identity
        } else {
            None
        };
        let result = self
            .publish_relocation(&id, target_path, &from, folder_identity.as_deref())
            .await;
        if result.is_err() && move_files {
            tokio::fs::rename(&target, source).await?;
        }
        Ok(json!(result?))
    }

    async fn publish_relocation(
        &self,
        id: &str,
        target: &str,
        from: &octoii_core::catalog::HostCheckout,
        folder_identity: Option<&str>,
    ) -> Result<WorkspaceSpec> {
        let profile = &self.profile;
        let device = profile.device_id();
        let source = &from.root_path;
        let target_dir = Path::new(target);
        let correct_identity = if let Some(identity) = &from.git_common_id {
            git_common_id(target_dir).await?.as_ref() == Some(identity)
        } else if let Some(identity) = folder_identity {
            target_dir.is_dir() && directory_identity(&target_dir.metadata()?)? == identity
        } else {
            false
        };
        if !correct_identity {
            return Err(Error::InvalidService(
                "destination does not contain the registered checkout",
            ));
        }
        let key = workspace_key(id);
        let catalog = profile.catalog();
        loop {
            let mut tx = catalog.begin().await?;
            let record = catalog
                .get_in(&tx, &key)
                .await?
                .ok_or_else(|| Error::UnknownWorkspace(id.into()))?;
            let mut workspace: WorkspaceSpec = decode(record.as_ref())?;
            let checkout = workspace
                .host_bindings
                .get_mut(&device)
                .ok_or(Error::InvalidWorkspace)?;
            if checkout != from {
                return Err(Error::WorkspaceBindingChanged(id.into()));
            }
            checkout.root_path = target.into();
            let at = profile.commit_time(tx.snapshot())?;
            tx.put(key.clone(), encode(&workspace)?)?;
            crate::workspace_registration::relocate(profile.directory(), id, source, target)?;
            let status = catalog.commit(tx, at, Durability::FullSync).await;
            match status {
                Ok(_) => return Ok(workspace),
                Err(error) => {
                    crate::workspace_registration::relocate(
                        profile.directory(),
                        id,
                        target,
                        source,
                    )?;
                    if !matches!(error, siphon_db::DbError::Conflict(_)) {
                        return Err(error.into());
                    }
                }
            }
        }
    }
}

#[async_trait::async_trait(?Send)]
impl WorkspaceHost for ProfileWorkspaces {
    async fn apply(
        &self,
        operation: WorkspaceRequest,
        writes: Writes,
    ) -> octoii_ext_std::Result<Value> {
        ProfileWorkspaces::apply(self, operation, writes)
            .await
            .map_err(octoii_ext_std::Error::external)
    }
}

pub(crate) async fn git_common_id(root: &Path) -> Result<Option<String>> {
    if !root.join(".git").exists() {
        return Ok(None);
    }
    let path = GitExtension::new(root.to_owned())
        .command(&["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .await
        .map_err(Error::Extension)?;
    let metadata = Path::new(path.trim()).metadata()?;
    directory_identity(&metadata).map(Some)
}

#[cfg(unix)]
fn directory_identity(metadata: &std::fs::Metadata) -> Result<String> {
    use std::os::unix::fs::MetadataExt;
    Ok(format!("{}:{}", metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn directory_identity(_: &std::fs::Metadata) -> Result<String> {
    Err(Error::UnsupportedTarget)
}

fn update_config(
    workspace: &mut WorkspaceSpec,
    root: &Path,
    config: &WorkspacePatch,
) -> Result<()> {
    if let Some(name) = &config.name {
        workspace.name = valid_label(name)?.into();
    }
    if let Some(folders) = &config.tracked_folders {
        let mut tracked = BTreeSet::new();
        for folder in folders {
            if folder.as_os_str().is_empty()
                || !folder
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)))
            {
                return Err(Error::InvalidService(
                    "tracked folders require relative project paths",
                ));
            }
            let canonical = root.join(folder).canonicalize()?;
            if !canonical.starts_with(root) || !canonical.is_dir() {
                return Err(Error::InvalidWorkspace);
            }
            let path = canonical
                .strip_prefix(root)
                .ok()
                .and_then(Path::to_str)
                .ok_or(Error::InvalidWorkspace)?;
            if path.is_empty() {
                return Err(Error::InvalidWorkspace);
            }
            tracked.insert(path.into());
        }
        workspace.tracked_folders = tracked.into_iter().collect();
    }
    if let Some(profile) = &config.default_profile {
        workspace.default_profile = profile
            .as_deref()
            .map(valid_label)
            .transpose()?
            .map(str::to_owned);
    }
    if let Some(scripts) = &config.scripts {
        if scripts.len() > 64
            || scripts.iter().any(|(name, script)| {
                !valid_identifier(name)
                    || script.trim().is_empty()
                    || script.len() > 8 * 1024
                    || script.contains('\0')
            })
        {
            return Err(Error::InvalidService(
                "project scripts require valid names and nonempty commands up to 8 KiB",
            ));
        }
        workspace.scripts.clone_from(scripts);
    }
    Ok(())
}

fn valid_label(value: &str) -> Result<&str> {
    let value = value.trim();
    if value.is_empty() || value.len() > 256 || value.chars().any(char::is_control) {
        return Err(Error::InvalidService(
            "expected a nonempty name up to 256 bytes",
        ));
    }
    Ok(value)
}

fn valid_identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

async fn git_worktree(git: &GitExtension, id: &str, action: WorktreeAction) -> Result<Value> {
    let command = match action {
        WorktreeAction::Status => git.command(&["status", "--short", "--branch"]).await,
        WorktreeAction::List => git.command(&["worktree", "list", "--porcelain"]).await,
        WorktreeAction::Create { branch, base_ref } => {
            let branch = checked_branch(git, &branch).await?;
            let base = base_ref.as_deref().unwrap_or("HEAD");
            let commit = git
                .command(&[
                    "rev-parse",
                    "--verify",
                    "--end-of-options",
                    &format!("{base}^{{commit}}"),
                ])
                .await
                .map_err(Error::Extension)?;
            let key = format!("workspace:{id}:branch:{branch}");
            let path = git.worktree(&key);
            let parent = path.parent().ok_or(Error::InvalidWorkspace)?;
            match tokio::fs::create_dir(parent).await {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
            if !parent.symlink_metadata()?.file_type().is_dir() || parent.canonicalize()? != parent
            {
                return Err(Error::InvalidWorkspace);
            }
            let path = path.to_str().ok_or(Error::InvalidWorkspace)?;
            git.command(&["worktree", "add", "-b", &branch, "--", path, commit.trim()])
                .await
                .map_err(Error::Extension)?;
            return Ok(json!({"id":id,"branch":branch,"path":path,"revision":commit.trim()}));
        }
        WorktreeAction::Remove { branch } => {
            let branch = checked_branch(git, &branch).await?;
            let key = format!("workspace:{id}:branch:{branch}");
            let path = git
                .existing_worktree(&key)
                .await
                .map_err(Error::Extension)?
                .ok_or(Error::InvalidService("unknown managed worktree"))?;
            let actual = GitExtension::new(path.clone())
                .command(&["symbolic-ref", "HEAD"])
                .await
                .map_err(Error::Extension)?;
            if actual.trim() != format!("refs/heads/{branch}") {
                return Err(Error::InvalidService(
                    "worktree no longer matches its registered branch",
                ));
            }
            let path = path.to_str().ok_or(Error::InvalidWorkspace)?;
            git.command(&["worktree", "remove", "--", path])
                .await
                .map_err(Error::Extension)?;
            return Ok(json!({"id":id,"branch":branch,"status":"removed"}));
        }
    };
    Ok(json!({"id":id,"output":command.map_err(Error::Extension)?}))
}

async fn checked_branch(git: &GitExtension, branch: &str) -> Result<String> {
    let branch = valid_label(branch)?;
    if branch.starts_with('-') || branch.starts_with("refs/") {
        return Err(Error::InvalidService("expected a branch name"));
    }
    git.command(&["check-ref-format", &format!("refs/heads/{branch}")])
        .await
        .map_err(Error::Extension)?;
    Ok(branch.to_owned())
}

async fn clone_checkout(source: &Path, target: &Path) -> Result<()> {
    let parent = target.parent().ok_or(Error::InvalidWorkspace)?;
    let staging = tempfile::tempdir_in(parent)?;
    let git_staging = staging.path().to_str().ok_or(Error::InvalidWorkspace)?;
    let source_path = source.to_str().ok_or(Error::InvalidWorkspace)?;
    if git_common_id(source).await?.is_some() {
        GitExtension::new(parent.into())
            .command(&[
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "protocol.ext.allow=never",
                "clone",
                "--no-hardlinks",
                "--no-recurse-submodules",
                "--",
                source_path,
                git_staging,
            ])
            .await
            .map_err(Error::Extension)?;
    } else {
        let source = source.to_owned();
        let staging_path = staging.path().to_owned();
        tokio::task::spawn_blocking(move || copy_folder(&source, &staging_path))
            .await
            .map_err(std::io::Error::other)??;
    }
    // Reserve the destination without clobbering an existing folder or symlink.
    std::fs::create_dir(target)?;
    std::fs::rename(staging.path(), target).inspect_err(|_| {
        let _ = std::fs::remove_dir(target);
    })?;
    Ok(())
}

fn copy_folder(source: &Path, destination: &Path) -> Result<()> {
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let target = destination.join(entry.file_name());
        if file_type.is_dir() {
            std::fs::create_dir(&target)?;
            copy_folder(&entry.path(), &target)?;
        } else if file_type.is_file() {
            std::fs::copy(entry.path(), target)?;
        } else {
            return Err(Error::InvalidService(
                "folder copy requires regular files and directories",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn folder_clone_registers_the_copy_and_delete_only_unpublishes_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("source");
        std::fs::create_dir_all(root.join("notes")).unwrap();
        std::fs::write(root.join("notes").join("idea.txt"), "keep me").unwrap();
        let profile = Rc::new(
            LocalProfile::init(&tmp.path().join("profile"))
                .await
                .unwrap(),
        );
        let source = profile.register_workspace(root.clone()).await.unwrap();
        let host = ProfileWorkspaces::new(Rc::clone(&profile), Some(source.id.clone()));
        let changed = host
            .apply(
                WorkspaceRequest::Update {
                    id: source.id.clone(),
                    config: WorkspacePatch {
                        name: Some("Notes".into()),
                        tracked_folders: Some(vec!["notes".into()]),
                        default_profile: Some(Some("native".into())),
                        scripts: Some([("check".into(), "pwd".into())].into()),
                    },
                },
                Writes::Workspace,
            )
            .await
            .unwrap();
        assert_eq!(changed["name"], "Notes");
        assert_eq!(changed["tracked_folders"], json!(["notes"]));

        let destination = tmp.path().join("copied");
        assert!(
            host.apply(
                WorkspaceRequest::Clone {
                    id: source.id.clone(),
                    path: destination.clone()
                },
                Writes::Workspace
            )
            .await
            .is_err()
        );
        let cloned = host
            .apply(
                WorkspaceRequest::Clone {
                    id: source.id.clone(),
                    path: destination.clone(),
                },
                Writes::Anywhere,
            )
            .await
            .unwrap();
        let id = cloned["id"].as_str().unwrap().to_string();
        assert_eq!(
            profile.workspace_root(&id).await.unwrap(),
            destination.canonicalize().unwrap()
        );
        host.apply(
            WorkspaceRequest::Delete { id: id.clone() },
            Writes::Anywhere,
        )
        .await
        .unwrap();
        assert!(profile.workspace(&id).await.is_err());
        assert_eq!(
            std::fs::read_to_string(destination.join("notes/idea.txt")).unwrap(),
            "keep me"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("notes/idea.txt")).unwrap(),
            "keep me"
        );
        let moved = tmp.path().join("moved");
        host.apply(
            WorkspaceRequest::Relocate {
                id: source.id.clone(),
                new_path: moved.clone(),
                move_files: true,
            },
            Writes::Anywhere,
        )
        .await
        .unwrap();
        assert_eq!(
            profile.workspace_root(&source.id).await.unwrap(),
            moved.canonicalize().unwrap()
        );
        assert_eq!(
            std::fs::read_to_string(moved.join("notes/idea.txt")).unwrap(),
            "keep me"
        );
        assert!(!root.exists());
    }
    #[tokio::test]
    async fn managed_worktree_removal_preserves_dirty_content_and_the_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("repo");
        std::fs::create_dir(&root).unwrap();
        let git = GitExtension::new(root.clone());
        git.command(&["init"]).await.unwrap();
        std::fs::write(root.join("tracked.txt"), "original").unwrap();
        git.command(&["add", "--", "tracked.txt"]).await.unwrap();
        git.command(&[
            "-c",
            "user.name=Octoii test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-m",
            "Initial",
        ])
        .await
        .unwrap();
        let branch = "exploration";
        let remove = || WorktreeAction::Remove {
            branch: branch.into(),
        };
        let created = git_worktree(
            &git,
            "workspace-id",
            WorktreeAction::Create {
                branch: branch.into(),
                base_ref: None,
            },
        )
        .await
        .unwrap();
        let checkout = PathBuf::from(created["path"].as_str().unwrap());
        let edit = checkout.join("tracked.txt");
        std::fs::write(&edit, "keep this edit").unwrap();
        assert!(git_worktree(&git, "workspace-id", remove()).await.is_err());
        assert_eq!(std::fs::read_to_string(&edit).unwrap(), "keep this edit");
        std::fs::write(edit, "original").unwrap();
        git_worktree(&git, "workspace-id", remove()).await.unwrap();
        assert!(!checkout.exists());
        assert!(
            git.command(&["show-ref", "--verify", "refs/heads/exploration"])
                .await
                .is_ok()
        );
    }
}
