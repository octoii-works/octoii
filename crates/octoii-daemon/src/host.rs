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
