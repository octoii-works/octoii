//! Native sandbox and optional desktop capabilities supplied to the runtime.
use crate::workspace_executor::HostWorkspace;
use octoii_core::{
    catalog::{PREFS, Preferences},
    extension::{LocalFuture, Registrar},
    permissions::Sandbox,
    schema::ThreadMeta,
};
use octoii_ext_host::browser::{ArtifactLoader, BrowserExtension, CdpBrowserDriver};
use octoii_runtime::ExecutorHandle;
use octoii_runtime::{ExecutionHost, LocalProfile, WorkspaceTools};
use std::{path::Path, rc::Rc};

#[derive(Default)]
pub struct HostExecution {
    #[cfg(all(feature = "harnesses", any(target_os = "macos", target_os = "linux")))]
    harness_tokens: Option<Rc<crate::codemode::CodemodeTokens>>,
}

#[cfg(all(feature = "harnesses", any(target_os = "macos", target_os = "linux")))]
impl HostExecution {
    pub(crate) fn with_harness_tokens(tokens: Rc<crate::codemode::CodemodeTokens>) -> Self {
        Self {
            harness_tokens: Some(tokens),
        }
    }
}

impl ExecutionHost for HostExecution {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn workspace_copier(&self) -> Option<octoii_runtime::WorkspaceCopier> {
        Some(copy_workspace)
    }

    fn supports_external_harnesses(&self) -> bool {
        cfg!(all(
            feature = "harnesses",
            any(target_os = "macos", target_os = "linux")
        ))
    }

    #[cfg(all(feature = "harnesses", any(target_os = "macos", target_os = "linux")))]
    fn harness<'a>(
        &'a self,
        profile: &'a LocalProfile,
        metadata: &'a ThreadMeta,
        descriptor: &'a octoii_core::catalog::HarnessInstanceDescriptor,
    ) -> LocalFuture<'a, Rc<dyn octoii_runtime::harness::HarnessHost>> {
        Box::pin(async move {
            let host = crate::harness::ProviderHost::load(
                profile,
                metadata,
                descriptor,
                self.harness_tokens.clone(),
            )
            .await
            .map_err(|error| error.to_string())?;
            Ok(Rc::new(host) as Rc<dyn octoii_runtime::harness::HarnessHost>)
        })
    }

    fn workspace<'a>(
        &'a self,
        profile: &'a LocalProfile,
        metadata: &'a ThreadMeta,
        prepared: Option<&'a Path>,
    ) -> LocalFuture<'a, WorkspaceTools> {
        Box::pin(async move {
            let scope = profile
                .thread(&metadata.thread_id)
                .await
                .map_err(|e| e.to_string())?
                .scope_id;
            let workspace =
                HostWorkspace::resolve(profile, scope, metadata.workspace_id.as_deref(), prepared)
                    .await
                    .map_err(|e| e.to_string())?;
            let unrestricted_executor = if workspace.host == profile.device_id() {
                Some(ExecutorHandle::new(
                    crate::sandbox::unrestricted().map_err(|e| e.to_string())?,
                ))
            } else {
                None
            };
            Ok(WorkspaceTools {
                executor: ExecutorHandle::new(workspace.executor),
                unrestricted_executor,
                directory: workspace.directory,
                host: workspace.host,
                remote_host: workspace.remote_host,
                sandbox: Sandbox::Confined,
            })
        })
    }
    fn register<'a>(
        &'a self,
        profile: Rc<LocalProfile>,
        metadata: &'a ThreadMeta,
        registrar: &'a mut Registrar,
    ) -> LocalFuture<'a, ()> {
        Box::pin(async move {
            let preferences: Preferences = profile
                .catalog_value(PREFS.into())
                .await
                .map_err(|e| e.to_string())?
                .unwrap_or_default();
            if let Some(endpoint) = preferences.browser_cdp_endpoint {
                let driver = CdpBrowserDriver::new(
                    endpoint
                        .parse()
                        .map_err(|e: url::ParseError| e.to_string())?,
                )
                .map_err(|e| e.to_string())?;
                let pages = profile
                    .views(&metadata.thread_id)
                    .await
                    .map_err(|e| e.to_string())?
                    .into_iter()
                    .filter_map(|view| match view.content {
                        octoii_core::view::ViewPayload::Target(
                            octoii_core::view::ViewTarget::Browser { page },
                        ) => Some(page),
                        _ => None,
                    });
                registrar.extension(Box::new(
                    BrowserExtension::new(Rc::new(driver))
                        .with_artifacts(Rc::new(ProfileArtifacts {
                            profile: Rc::clone(&profile),
                            thread: metadata.thread_id.clone(),
                        }))
                        .with_pages(pages),
                ))?;
            }
            if let Some(workspace) = &metadata.workspace_id {
                if profile
                    .workspace(workspace)
                    .await
                    .map_err(|e| e.to_string())?
                    .checkout(profile.device_id())
                    .is_none()
                {
                    return Ok(());
                }
                let root = profile
                    .workspace_root(workspace)
                    .await
                    .map_err(|e| e.to_string())?;
                if root.join(".git").exists() {
                    registrar.extension(Box::new(octoii_ext_std::GitExtension::new(root)))?;
                }
            }
            Ok(())
        })
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn copy_workspace(source: &Path, target: &Path) -> octoii_runtime::Result<()> {
    use octoii_runtime::Error;
    use std::{
        io,
        process::{Command, Stdio},
    };

    // PAX archives carry hard links, symlinks, timestamps, ACLs and xattrs.
    let mut archive = Command::new("/usr/bin/tar")
        .env_clear()
        .args(["--format=pax", "--acls", "--xattrs", "-cpf", "-", "-C"])
        .arg(source)
        .arg(".")
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                Error::InvalidService("cross-filesystem relocation requires /usr/bin/tar")
            } else {
                error.into()
            }
        })?;
    let extract = Command::new("/usr/bin/tar")
        .env_clear()
        .args(["--acls", "--xattrs", "-xpf", "-", "-C"])
        .arg(target)
        .stdin(archive.stdout.take().expect("archive stdout is piped"))
        .status();
    let archived = archive.wait()?;
    if !extract?.success() || !archived.success() {
        return Err(Error::InvalidService(
            "copying checkout to destination filesystem failed",
        ));
    }
    Ok(())
}

struct ProfileArtifacts {
    profile: Rc<LocalProfile>,
    thread: String,
}

impl ArtifactLoader for ProfileArtifacts {
    fn load<'a>(
        &'a self,
        artifact: &'a str,
        path: Option<&'a str>,
    ) -> LocalFuture<'a, (String, bytes::Bytes)> {
        Box::pin(async move {
            use octoii_core::{
                schema::{artifact_key, decode},
                view::ArtifactManifest,
            };
            let summary = self
                .profile
                .thread(&self.thread)
                .await
                .map_err(|e| e.to_string())?;
            let scope = self
                .profile
                .scope(summary.scope_id)
                .map_err(|e| e.to_string())?;
            let snapshot = scope.reader().snapshot().await.map_err(|e| e.to_string())?;
            let value = scope
                .reader()
                .get(&snapshot, &artifact_key(artifact))
                .await
                .map_err(|e| e.to_string())?
                .ok_or("artifact not found")?;
            let manifest: ArtifactManifest = decode(value.as_ref()).map_err(|e| e.to_string())?;
            let path = path
                .or_else(|| manifest.files.keys().next().map(String::as_str))
                .ok_or("artifact has no files")?;
            let file = manifest.files.get(path).ok_or("artifact file not found")?;
            let bytes = self
                .profile
                .read_artifact_file(&self.thread, artifact, path, (0, 32 * 1024 * 1024), None)
                .await
                .map_err(|e| e.to_string())?;
            Ok((file.media_type.clone(), bytes))
        })
    }
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use std::{
        fs::{self, File, FileTimes},
        os::unix::fs::{MetadataExt, PermissionsExt, symlink},
        time::{Duration, UNIX_EPOCH},
    };

    #[test]
    fn workspace_copier_preserves_links_permissions_and_mtime() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source");
        let stage = directory.path().join("stage");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&stage).unwrap();
        let original = source.join("file");
        fs::write(&original, "checkout data").unwrap();
        fs::set_permissions(&original, fs::Permissions::from_mode(0o640)).unwrap();
        File::open(&original)
            .unwrap()
            .set_times(FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(10_000)))
            .unwrap();
        fs::hard_link(&original, source.join("hardlink")).unwrap();
        symlink("file", source.join("symlink")).unwrap();

        let copy = HostExecution::default().workspace_copier().unwrap();
        copy(&source, &stage).unwrap();
        let original = original.metadata().unwrap();
        let copied = stage.join("file").metadata().unwrap();
        assert_eq!(
            copied.ino(),
            stage.join("hardlink").metadata().unwrap().ino()
        );
        assert_eq!(copied.mode(), original.mode());
        assert_eq!(copied.mtime(), original.mtime());
        assert_eq!(
            fs::read_link(stage.join("symlink")).unwrap(),
            Path::new("file")
        );
        assert_eq!(fs::read(stage.join("file")).unwrap(), b"checkout data");
    }
}
