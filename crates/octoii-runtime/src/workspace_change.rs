//! Recoverable device-local workspace changes. The intent fences authorization until
//! files, the Catalog binding and the device registration agree.

use std::{
    fs::{self, File},
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    sync::Arc,
};

use octoii_core::{
    catalog::{HostCheckout, WorkspaceSpec, workspace_key},
    schema::{decode, encode},
};
use serde::{Deserialize, Serialize};
use siphon_store::Durability;

use crate::{
    Error, LocalProfile, Result, WorkspaceCopier, workspace_registration as registry,
    workspace_tools::git_common_id,
};

mod files;

const INTENTS: &str = "pending-workspace-changes";

pub(super) struct ChangeLock(Arc<File>);

impl ChangeLock {
    async fn filesystem<T: Send + 'static>(
        &self,
        work: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let lock = Arc::clone(&self.0);
        tokio::task::spawn_blocking(move || {
            let result = work();
            drop(lock);
            result
        })
        .await
        .map_err(io::Error::other)?
    }
}

#[derive(Serialize, Deserialize)]
struct Change {
    id: String,
    from: HostCheckout,
    generation: u64,
    operation: Operation,
}

#[derive(Serialize, Deserialize)]
enum Operation {
    Delete,
    Relocate { target: PathBuf, files: files::Move },
}

pub(super) fn pending_for(directory: &Path, id: &str) -> Result<bool> {
    Ok(intent_path(directory, id).try_exists()?)
}

fn intent_name(id: &str) -> String {
    record_name(id, "json")
}

fn record_name(id: &str, extension: &str) -> String {
    format!("{}.{extension}", blake3::hash(id.as_bytes()).to_hex())
}

fn intent_path(directory: &Path, id: &str) -> PathBuf {
    directory.join(INTENTS).join(intent_name(id))
}

pub(super) async fn recover_on_open(profile: &LocalProfile) -> Result<()> {
    let directory = profile.directory();
    let lock = begin_change(profile).await?;
    registry::migrate(directory)?;
    for path in record_paths(directory, "json")? {
        let result = async {
            let change: Change = registry::read_json(&path)?.ok_or(Error::InvalidWorkspace)?;
            if path != intent_path(directory, &change.id) {
                return Err(Error::InvalidWorkspace);
            }
            change.complete(profile, &lock).await
        }
        .await;
        if let Err(error) = result {
            tracing::warn!(intent = ?path.file_name(), %error, "workspace change needs recovery");
        }
    }
    for path in record_paths(directory, "stage")? {
        if !path.with_extension("json").try_exists()? {
            let name = path.file_name().map(|name| name.to_owned());
            if let Err(error) = lock.filesystem(move || discard_stage(&path)).await {
                tracing::warn!(stage = ?name, %error, "workspace staging needs cleanup");
            }
        }
    }
    Ok(())
}

pub(super) async fn begin_change(profile: &LocalProfile) -> Result<ChangeLock> {
    Ok(ChangeLock(Arc::new(
        registry::lock(profile.directory(), registry::Access::Change).await?,
    )))
}

pub(super) async fn resume(profile: &LocalProfile, lock: &ChangeLock, id: &str) -> Result<()> {
    if let Some(change) = registry::read_json::<Change>(&intent_path(profile.directory(), id))? {
        if change.id != id {
            return Err(Error::InvalidWorkspace);
        }
        change.complete(profile, lock).await?;
    }
    let stage = profile
        .directory()
        .join(INTENTS)
        .join(record_name(id, "stage"));
    if stage.try_exists()? {
        lock.filesystem(move || discard_stage(&stage)).await?;
    }
    Ok(())
}

fn record_paths(directory: &Path, extension: &str) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(directory.join(INTENTS)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let path = entry?.path();
        if path.extension().is_some_and(|found| found == extension) {
            paths.push(path);
        }
    }
    Ok(paths)
}

fn records_directory(profile: &Path) -> Result<PathBuf> {
    let directory = profile.join(INTENTS);
    fs::create_dir_all(&directory)?;
    File::open(profile)?.sync_all()?;
    Ok(directory)
}

fn discard_stage(path: &Path) -> Result<()> {
    if let Some(stage) = registry::read_json::<files::Stage>(path)? {
        stage.discard()?;
        fs::remove_file(path)?;
        File::open(path.parent().ok_or(Error::InvalidWorkspace)?)?.sync_all()?;
    }
    Ok(())
}

pub(super) fn check_paths(directory: &Path, paths: &[&Path]) -> Result<()> {
    let overlaps = |pending: &Path| {
        paths
            .iter()
            .any(|path| path.starts_with(pending) || pending.starts_with(path))
    };
    for path in record_paths(directory, "json")? {
        let change: Change = registry::read_json(&path)?.ok_or(Error::InvalidWorkspace)?;
        if overlaps(Path::new(&change.from.root_path))
            || matches!(&change.operation, Operation::Relocate { target, .. } if overlaps(target))
        {
            return Err(Error::WorkspaceBindingChanged(change.id));
        }
    }
    Ok(())
}

pub(super) async fn delete(profile: &LocalProfile, lock: &ChangeLock, id: &str) -> Result<()> {
    let from = profile
        .workspace(id)
        .await?
        .checkout(profile.device_id())
        .cloned()
        .ok_or(Error::InvalidWorkspace)?;
    Change::begin(profile, lock, id, from, Operation::Delete).await
}

pub(super) async fn relocate(
    profile: &LocalProfile,
    lock: &ChangeLock,
    id: &str,
    from: HostCheckout,
    target: PathBuf,
    move_files: bool,
    copier: Option<WorkspaceCopier>,
) -> Result<()> {
    registry::check_destination(
        profile.directory(),
        id,
        target.to_str().ok_or(Error::InvalidWorkspace)?,
    )?;
    let files = if move_files {
        let source = Path::new(&from.root_path);
        check_paths(profile.directory(), &[source, &target])?;
        if git_common_id(source).await? != from.git_common_id {
            return Err(Error::WorkspaceBindingChanged(id.into()));
        }
        let source = source.to_owned();
        let target = target.clone();
        let directory = profile.directory().to_owned();
        let stage = record_name(id, "stage");
        lock.filesystem(move || {
            let preparation = files::Move::prepare(&source, &target, copier, |record| {
                registry::write_json(&records_directory(&directory)?, &stage, record)
            });
            if preparation.is_err()
                && let Err(error) = discard_stage(&directory.join(INTENTS).join(stage))
            {
                tracing::warn!(%error, "workspace staging needs cleanup");
            }
            preparation
        })
        .await?
    } else {
        check_paths(profile.directory(), &[&target])?;
        if from.git_common_id.is_none() || git_common_id(&target).await? != from.git_common_id {
            return Err(Error::InvalidService(
                "destination does not contain the registered checkout",
            ));
        }
        files::Move::Bind {
            identity: files::identity(&target)?,
        }
    };
    Change::begin(
        profile,
        lock,
        id,
        from,
        Operation::Relocate { target, files },
    )
    .await
}

impl Change {
    async fn begin(
        profile: &LocalProfile,
        lock: &ChangeLock,
        id: &str,
        from: HostCheckout,
        operation: Operation,
    ) -> Result<()> {
        let generation = registry::verify(profile.directory(), id, &from.root_path)?;
        let change = Self {
            id: id.into(),
            from,
            generation,
            operation,
        };
        change.persist(profile.directory())?;
        change.complete(profile, lock).await
    }

    fn persist(&self, directory: &Path) -> Result<()> {
        registry::write_json(&records_directory(directory)?, &intent_name(&self.id), self)
    }

    async fn complete(&self, profile: &LocalProfile, lock: &ChangeLock) -> Result<()> {
        let next = match &self.operation {
            Operation::Delete => None,
            Operation::Relocate { target, files } => {
                let source = PathBuf::from(&self.from.root_path);
                let operation = files.clone();
                let destination = target.clone();
                lock.filesystem(move || operation.publish(&source, &destination))
                    .await?;
                let git = git_common_id(target).await?;
                if !files.matches_git(&self.from.git_common_id, &git) {
                    return Err(Error::WorkspaceBindingChanged(self.id.clone()));
                }
                Some(HostCheckout {
                    root_path: target.to_str().ok_or(Error::InvalidWorkspace)?.into(),
                    git_common_id: git,
                    state: self.from.state,
                })
            }
        };
        self.publish_catalog(profile, next.as_ref()).await?;
        registry::finish(
            profile.directory(),
            &self.id,
            &self.from.root_path,
            self.generation,
            next.as_ref().map(|checkout| checkout.root_path.as_str()),
        )?;
        if let Operation::Relocate { target, files } = &self.operation {
            let operation = files.clone();
            let target = target.clone();
            let stage = profile
                .directory()
                .join(INTENTS)
                .join(record_name(&self.id, "stage"));
            lock.filesystem(move || {
                operation.finish(&target)?;
                discard_stage(&stage)
            })
            .await?;
        }
        fs::remove_file(intent_path(profile.directory(), &self.id))?;
        File::open(profile.directory().join(INTENTS))?.sync_all()?;
        Ok(())
    }

    async fn publish_catalog(
        &self,
        profile: &LocalProfile,
        next: Option<&HostCheckout>,
    ) -> Result<()> {
        let key = workspace_key(&self.id);
        let catalog = profile.catalog();
        loop {
            let mut tx = catalog.begin().await?;
            let Some(record) = catalog.get_in(&tx, &key).await? else {
                return if next.is_none() {
                    Ok(())
                } else {
                    Err(Error::UnknownWorkspace(self.id.clone()))
                };
            };
            let mut workspace: WorkspaceSpec = decode(record.as_ref())?;
            let current = workspace.checkout(profile.device_id());
            if workspace.id != self.id {
                return Err(Error::WorkspaceBindingChanged(self.id.clone()));
            }
            if current == next {
                return Ok(());
            }
            if current != Some(&self.from) {
                return Err(Error::WorkspaceBindingChanged(self.id.clone()));
            }
            match next {
                Some(checkout) => {
                    workspace
                        .host_bindings
                        .insert(profile.device_id(), checkout.clone());
                    tx.put(key.clone(), encode(&workspace)?)?;
                }
                None => {
                    workspace.host_bindings.remove(&profile.device_id());
                    if workspace.host_bindings.is_empty() {
                        tx.delete(key.clone())?;
                    } else {
                        tx.put(key.clone(), encode(&workspace)?)?;
                    }
                }
            }
            let at = profile.commit_time(tx.snapshot())?;
            match catalog.commit(tx, at, Durability::FullSync).await {
                Ok(_) => return Ok(()),
                Err(siphon_db::DbError::Conflict(_)) => continue,
                Err(error) => return Err(error.into()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn copy_fixture(source: &Path, target: &Path) -> Result<()> {
        fs::copy(source.join("note"), target.join("note"))?;
        fs::hard_link(target.join("note"), target.join("hardlink"))?;
        for relative in ["note", ""] {
            let original = fs::metadata(source.join(relative))?;
            let copied = target.join(relative);
            fs::set_permissions(&copied, original.permissions())?;
            File::open(copied)?
                .set_times(fs::FileTimes::new().set_modified(original.modified()?))?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn reopening_finishes_interrupted_local_changes_at_each_publication_boundary() {
        for step in 0..=4 {
            for copy in [false, true] {
                let tmp = tempfile::tempdir().unwrap();
                let base = tmp.path().canonicalize().unwrap();
                let path = base.join("profile");
                let source = base.join("old");
                let target = base.join("new");
                fs::create_dir(&source).unwrap();
                fs::write(source.join("note"), "preserve").unwrap();
                fs::hard_link(source.join("note"), source.join("hardlink")).unwrap();
                let profile = LocalProfile::init(&path).await.unwrap();
                let workspace = profile.register_workspace(source.clone()).await.unwrap();
                let old_generation = profile
                    .execution_checkout(&workspace.id)
                    .await
                    .unwrap()
                    .generation;
                let from = workspace.checkout(profile.device_id()).unwrap().clone();
                let files = if copy {
                    // Exercise the cross-device copy, retirement and recovery path
                    // even on test hosts with a single writable filesystem.
                    files::Move::prepare_copy(
                        &source,
                        &target,
                        files::identity(&source).unwrap(),
                        copy_fixture,
                        |stage| {
                            registry::write_json(
                                &records_directory(&path)?,
                                &record_name(&workspace.id, "stage"),
                                stage,
                            )
                        },
                    )
                    .unwrap()
                } else {
                    files::Move::prepare(&source, &target, None, |_| Ok(())).unwrap()
                };
                let change = Change {
                    id: workspace.id.clone(),
                    generation: 0,
                    from: from.clone(),
                    operation: Operation::Relocate {
                        target: target.clone(),
                        files,
                    },
                };
                change.persist(&path).unwrap();
                assert!(profile.execution_checkout(&workspace.id).await.is_err());
                let Operation::Relocate { files, .. } = &change.operation else {
                    unreachable!()
                };
                if step == 1
                    && let files::Move::Copy { staging, .. } = files
                {
                    fs::rename(staging, &target).unwrap();
                } else if step >= 1 {
                    files.publish(&source, &target).unwrap();
                }
                if step >= 2 {
                    change
                        .publish_catalog(
                            &profile,
                            Some(&HostCheckout {
                                root_path: target.to_str().unwrap().into(),
                                ..from.clone()
                            }),
                        )
                        .await
                        .unwrap();
                }
                if step >= 3 {
                    registry::finish(&path, &workspace.id, &from.root_path, 0, target.to_str())
                        .unwrap();
                }
                if step >= 4 {
                    files.finish(&target).unwrap();
                }
                drop(profile);
                let profile = LocalProfile::open(&path).await.unwrap();
                let current = profile.execution_checkout(&workspace.id).await.unwrap();
                assert_eq!(current.root, target);
                assert_ne!(current.generation, old_generation);
                assert_eq!(
                    registry::verify(&path, &workspace.id, target.to_str().unwrap()).unwrap(),
                    1
                );
                assert_eq!(fs::read(target.join("note")).unwrap(), b"preserve");
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    assert_eq!(
                        fs::metadata(target.join("note")).unwrap().ino(),
                        fs::metadata(target.join("hardlink")).unwrap().ino(),
                    );
                }
                assert!(!source.exists());
                assert!(!intent_path(&path, &workspace.id).exists());
                assert!(
                    !path
                        .join(INTENTS)
                        .join(record_name(&workspace.id, "stage"))
                        .exists()
                );
            }
        }
    }

    #[test]
    fn a_failed_staging_copy_leaves_the_source_and_cleans_the_stage() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let source = base.join("source");
        let target = base.join("target");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("note"), "original").unwrap();
        let identity = files::identity(&source).unwrap();
        let result = files::Move::prepare_copy(
            &source,
            &target,
            identity,
            |_, staging| {
                fs::write(staging.join("partial"), "unfinished")?;
                Err(Error::InvalidService("fixture copy interrupted"))
            },
            |_| Ok(()),
        );
        assert!(result.is_err());
        assert!(!target.exists());
        assert_eq!(fs::read(source.join("note")).unwrap(), b"original");
        assert_eq!(fs::read_dir(base).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn opening_discards_interrupted_staging_without_a_publication_intent() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let source = base.join("source");
        let staging = base.join(".octoii-stage-interrupted");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&staging).unwrap();
        fs::write(staging.join("partial"), "unfinished").unwrap();
        let directory = base.join("profile");
        let profile = LocalProfile::init(&directory).await.unwrap();
        let workspace = profile.register_workspace(source.clone()).await.unwrap();
        let records = records_directory(&directory).unwrap();
        let name = record_name(&workspace.id, "stage");
        registry::write_json(&records, &name, &files::Stage::new(&staging).unwrap()).unwrap();
        assert!(!pending_for(&directory, &workspace.id).unwrap());
        drop(profile);

        let profile = LocalProfile::open(&directory).await.unwrap();
        assert_eq!(profile.workspace_root(&workspace.id).await.unwrap(), source);
        assert!(!staging.exists());
        assert!(!records.join(name).exists());
    }

    #[tokio::test]
    async fn blocked_recovery_fences_only_its_workspace_and_preserves_both_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let directory = base.join("profile");
        let source = base.join("source");
        let target = base.join("target");
        let other = base.join("other");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&other).unwrap();
        fs::write(source.join("note"), "original").unwrap();
        let profile = LocalProfile::init(&directory).await.unwrap();
        let workspace = profile.register_workspace(source.clone()).await.unwrap();
        let files = files::Move::prepare(&source, &target, None, |_| Ok(())).unwrap();
        let change = Change {
            id: workspace.id.clone(),
            from: workspace.checkout(profile.device_id()).unwrap().clone(),
            generation: 0,
            operation: Operation::Relocate {
                target: target.clone(),
                files,
            },
        };
        change.persist(&directory).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(target.join("note"), "unrelated").unwrap();
        drop(profile);

        let profile = LocalProfile::open(&directory).await.unwrap();
        assert!(profile.execution_checkout(&workspace.id).await.is_err());
        let other_id = profile.register_workspace(other.clone()).await.unwrap().id;
        assert_eq!(
            profile.execution_checkout(&other_id).await.unwrap().root,
            other
        );
        assert_eq!(fs::read(source.join("note")).unwrap(), b"original");
        assert_eq!(fs::read(target.join("note")).unwrap(), b"unrelated");
        assert!(profile.register_workspace(target.clone()).await.is_err());
        fs::remove_file(target.join("note")).unwrap();
        fs::remove_dir(&target).unwrap();
        drop(profile);

        let profile = LocalProfile::open(&directory).await.unwrap();
        assert_eq!(
            profile
                .execution_checkout(&workspace.id)
                .await
                .unwrap()
                .root,
            target
        );
        assert!(!source.exists());
    }

    #[tokio::test]
    async fn interrupted_delete_revokes_registration_and_replayed_catalog_cannot_restore_it() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap().join("project");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("note"), "keep").unwrap();
        let directory = tmp.path().join("profile");
        let profile = LocalProfile::init(&directory).await.unwrap();
        let workspace = profile.register_workspace(root.clone()).await.unwrap();
        let change = Change {
            id: workspace.id.clone(),
            from: workspace.checkout(profile.device_id()).unwrap().clone(),
            generation: 0,
            operation: Operation::Delete,
        };
        change.persist(&directory).unwrap();
        change.publish_catalog(&profile, None).await.unwrap();
        drop(profile);
        let profile = LocalProfile::open(&directory).await.unwrap();
        profile
            .set_catalog(workspace_key(&workspace.id), &workspace)
            .await
            .unwrap();
        assert!(profile.workspace_root(&workspace.id).await.is_err());
        let new = profile.register_workspace(root.clone()).await.unwrap();
        assert_ne!(workspace.id, new.id);
        assert_eq!(fs::read(root.join("note")).unwrap(), b"keep");
    }
}
