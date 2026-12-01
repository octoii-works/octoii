//! Device-local workspace roots. Catalog entries advertise these registrations to peers.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::Path;

use crate::{Error, Result};

const FILE: &str = "local-workspaces.json";

pub(crate) fn register(
    directory: &Path,
    root: &str,
    next_id: impl FnOnce() -> String,
) -> Result<String> {
    let mut roots = read(directory)?;
    if let Some((id, _)) = roots.iter().find(|(_, path)| *path == root) {
        return Ok(id.clone());
    }
    let id = next_id();
    if roots.contains_key(&id) {
        return Err(siphon_store::StoreError::IntegrityMismatch.into());
    }
    roots.insert(id.clone(), root.to_owned());

    write(directory, &roots)?;
    Ok(id)
}

pub(crate) fn relocate(directory: &Path, id: &str, from: &str, to: &str) -> Result<()> {
    let mut roots = read(directory)?;
    if roots.get(id).is_none_or(|root| root != from)
        || roots.iter().any(|(other, root)| other != id && root == to)
    {
        return Err(Error::UnknownWorkspace(id.to_owned()));
    }
    roots.insert(id.to_owned(), to.to_owned());
    write(directory, &roots)
}

fn write(directory: &Path, roots: &BTreeMap<String, String>) -> Result<()> {
    let mut file = tempfile::NamedTempFile::new_in(directory)?;
    serde_json::to_writer(&mut file, roots)?;
    file.as_file().sync_all()?;
    file.persist(directory.join(FILE))
        .map_err(|error| error.error)?;
    File::open(directory)?.sync_all()?;
    Ok(())
}

pub(crate) fn verify(directory: &Path, id: &str, root: &str) -> Result<()> {
    if read(directory)?.get(id).is_none_or(|path| path != root) {
        return Err(Error::UnknownWorkspace(id.to_owned()));
    }
    Ok(())
}

fn read(directory: &Path) -> Result<BTreeMap<String, String>> {
    let wire = match fs::read(directory.join(FILE)) {
        Ok(wire) => wire,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error.into()),
    };
    Ok(serde_json::from_slice(&wire)?)
}

#[cfg(test)]
mod tests {
    use octoii_core::catalog::{
        CheckoutState, HostCheckout, WorkspaceColor, WorkspaceMarker, WorkspaceSpec, workspace_key,
    };

    use super::*;
    use crate::LocalProfile;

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
