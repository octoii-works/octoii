//! Device-local workspace registrations and checkout generations.

use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::ErrorKind,
    path::Path,
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{Error, Result};

const FILE: &str = "local-workspaces-v4.json";

#[derive(Serialize, Deserialize)]
struct Registration {
    root: String,
    generation: u64,
}

// Convert location-only registrations once under the profile's change lock.
pub(super) fn migrate(directory: &Path) -> Result<()> {
    let legacy = directory.join("local-workspaces.json");
    if !directory.join(FILE).try_exists()?
        && let Some(roots) = read_json::<BTreeMap<String, String>>(&legacy)?
    {
        let entries: BTreeMap<_, _> = roots
            .into_iter()
            .map(|(id, root)| {
                (
                    id,
                    Registration {
                        root,
                        generation: 0,
                    },
                )
            })
            .collect();
        write_json(directory, FILE, &entries)?;
    }
    match fs::remove_file(legacy) {
        Ok(()) => File::open(directory)?.sync_all()?,
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn read(directory: &Path) -> Result<BTreeMap<String, Registration>> {
    Ok(read_json(&directory.join(FILE))?.unwrap_or_default())
}

pub(super) fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn write_json(directory: &Path, name: &str, value: &impl Serialize) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer(&mut file, value)?;
    file.as_file().sync_all()?;
    file.persist(directory.join(name))
        .map_err(|error| error.error)?;
    File::open(directory)?.sync_all()?;
    Ok(())
}

pub(super) enum Access {
    Read,
    Change,
}

// An execution request holds a read lock through its effect boundary. Local changes
// serialize with each other and with that boundary, including across profile opens.
pub(super) async fn lock(directory: &Path, access: Access) -> Result<File> {
    let path = directory.join("workspace-registrations.lock");
    Ok(
        tokio::task::spawn_blocking(move || -> std::io::Result<File> {
            let file = File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(path)?;
            match access {
                Access::Read => file.lock_shared()?,
                Access::Change => file.lock()?,
            }
            Ok(file)
        })
        .await
        .map_err(std::io::Error::other)??,
    )
}

pub(crate) fn register(
    directory: &Path,
    root: &str,
    next_id: impl FnOnce() -> String,
) -> Result<String> {
    let mut roots = read(directory)?;
    if let Some((id, _)) = roots.iter().find(|(_, entry)| entry.root == root) {
        return Ok(id.clone());
    }
    let id = next_id();
    if roots.contains_key(&id) {
        return Err(siphon_store::StoreError::IntegrityMismatch.into());
    }
    roots.insert(
        id.clone(),
        Registration {
            root: root.into(),
            generation: 0,
        },
    );
    write_json(directory, FILE, &roots)?;
    Ok(id)
}

pub(super) fn check_destination(directory: &Path, id: &str, target: &str) -> Result<()> {
    if read(directory)?
        .iter()
        .any(|(other, entry)| other != id && entry.root == target)
    {
        return Err(Error::InvalidWorkspace);
    }
    Ok(())
}

pub(super) fn finish(
    directory: &Path,
    id: &str,
    source: &str,
    generation: u64,
    target: Option<&str>,
) -> Result<()> {
    let mut roots = read(directory)?;
    match target {
        Some(root) => {
            let next = generation.checked_add(1).ok_or(Error::InvalidWorkspace)?;
            match roots.get(id) {
                Some(entry) if entry.root == root && entry.generation == next => {
                    File::open(directory)?.sync_all()?;
                    return Ok(());
                }
                Some(entry) if entry.root == source && entry.generation == generation => {}
                _ => return Err(Error::WorkspaceBindingChanged(id.into())),
            }
            roots.insert(
                id.into(),
                Registration {
                    root: root.into(),
                    generation: next,
                },
            );
        }
        None => {
            match roots.get(id) {
                None => {
                    File::open(directory)?.sync_all()?;
                    return Ok(());
                }
                Some(entry) if entry.root == source && entry.generation == generation => {}
                _ => return Err(Error::WorkspaceBindingChanged(id.into())),
            }
            roots.remove(id);
        }
    }
    write_json(directory, FILE, &roots)
}

pub(crate) fn verify(directory: &Path, id: &str, root: &str) -> Result<u64> {
    read(directory)?
        .get(id)
        .filter(|entry| entry.root == root)
        .map(|entry| entry.generation)
        .ok_or_else(|| Error::UnknownWorkspace(id.to_owned()))
}

#[cfg(test)]
mod tests {
    use octoii_core::catalog::{
        CheckoutState, HostCheckout, WorkspaceColor, WorkspaceMarker, WorkspaceSpec, workspace_key,
    };

    use super::*;
    use crate::LocalProfile;

    #[test]
    fn path_only_registry_migrates_once_and_preserves_workspace_ids() {
        let directory = tempfile::tempdir().unwrap();
        let original = BTreeMap::from([("workspace", "/registered-checkout")]);
        write_json(directory.path(), "local-workspaces.json", &original).unwrap();
        migrate(directory.path()).unwrap();
        migrate(directory.path()).unwrap();
        assert_eq!(
            verify(directory.path(), "workspace", "/registered-checkout").unwrap(),
            0
        );
        assert!(!directory.path().join("local-workspaces.json").exists());
    }

    #[tokio::test]
    async fn only_local_registrations_authorize_workspace_roots() {
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("project");
        let other = base.path().join("other");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&other).unwrap();
        let profile_path = base.path().join("profile");
        let profile = LocalProfile::init(&profile_path).await.unwrap();

        let forged = WorkspaceSpec {
            id: "forged".into(),
            name: "forged".into(),
            marker: Default::default(),
            tracked_folders: Vec::new(),
            default_profile: None,
            scripts: BTreeMap::new(),
            host_bindings: BTreeMap::from([(
                profile.device_id(),
                HostCheckout {
                    root_path: root.canonicalize().unwrap().to_str().unwrap().into(),
                    git_common_id: None,
                    state: CheckoutState::Ready,
                },
            )]),
        };
        profile
            .set_catalog(workspace_key(&forged.id), &forged)
            .await
            .unwrap();
        assert!(matches!(
            profile.workspace_root(&forged.id).await,
            Err(Error::UnknownWorkspace(_))
        ));

        let workspace = profile.register_workspace(root.clone()).await.unwrap();
        assert_ne!(workspace.id, forged.id);
        assert!(workspace.marker.is_empty());
        assert_eq!(
            profile.register_workspace(root.clone()).await.unwrap(),
            workspace
        );
        let marker = WorkspaceMarker::new("🚀", Some(WorkspaceColor::Blue)).unwrap();
        assert!(matches!(
            profile
                .set_workspace_marker("missing", marker.clone())
                .await,
            Err(Error::UnknownWorkspace(_))
        ));
        profile
            .set_workspace_marker(&workspace.id, marker.clone())
            .await
            .unwrap();
        let registered_again = profile.register_workspace(root.clone()).await.unwrap();
        assert_eq!(registered_again.marker, marker);
        assert_eq!(registered_again.host_bindings, workspace.host_bindings);
        drop(profile);

        let profile = LocalProfile::open(&profile_path).await.unwrap();
        assert_eq!(
            profile.workspace(&workspace.id).await.unwrap().marker,
            marker
        );
        assert_eq!(
            profile.workspace_root(&workspace.id).await.unwrap(),
            root.canonicalize().unwrap()
        );
        let mut modified = workspace;
        modified
            .host_bindings
            .get_mut(&profile.device_id())
            .unwrap()
            .root_path = other.canonicalize().unwrap().to_str().unwrap().into();
        profile
            .set_catalog(workspace_key(&modified.id), &modified)
            .await
            .unwrap();
        assert!(matches!(
            profile.workspace_root(&modified.id).await,
            Err(Error::UnknownWorkspace(_))
        ));
    }
}
