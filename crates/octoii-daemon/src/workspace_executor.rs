use std::path::{Path, PathBuf};

use bytes::Bytes;
use octoii_ext_std::ShellCapture;
use siphon_sandbox::{
    ChildProcess, CommandSpec, Executor, GrepMatch, LocalExecutor, PtyControl, PtyProcess,
    PtyReader, PtySize,
};
use siphon_store::{DeviceId, ScopeId};

use crate::{LocalProfile, Result, sandbox};
use octoii_runtime::{RemoteWorkspace, remote_workspace_root};

pub(crate) enum WorkspaceExecutor {
    Local(LocalExecutor),
    Remote(Box<RemoteWorkspace>),
}

pub(crate) struct HostWorkspace {
    pub executor: WorkspaceExecutor,
    pub directory: Option<PathBuf>,
    pub host: DeviceId,
    pub remote_host: Option<DeviceId>,
    pub shell_capture: Option<ShellCapture>,
}

impl HostWorkspace {
    pub(crate) async fn resolve(
        profile: &LocalProfile,
        scope: ScopeId,
        workspace: Option<&str>,
        prepared: Option<&Path>,
    ) -> Result<Self> {
        let local = profile.device_id();
        let Some(id) = workspace else {
            return Ok(Self {
                executor: WorkspaceExecutor::Local(sandbox::executor(None)?),
                directory: None,
                host: local,
                remote_host: None,
                shell_capture: None,
            });
        };
        let workspace = profile.workspace(id).await?;
        let (host, checkout) = workspace
            .select_checkout(local)
            .ok_or(crate::Error::InvalidWorkspace)?;
        if host == local {
            let directory = match prepared {
                Some(path) => path.to_path_buf(),
                None => profile.workspace_root(id).await?,
            };
            let capture = ShellCapture::new()?;
            Ok(Self {
                executor: WorkspaceExecutor::Local(sandbox::executor_with_capture(
                    &directory,
                    capture.root(),
                )?),
                directory: Some(directory),
                host: local,
                remote_host: None,
                shell_capture: Some(capture),
            })
        } else {
            let directory = remote_workspace_root(checkout)?;
            let transport = profile.remote_workspace(scope, &workspace).await?;
            let remote_host = transport.configured().then_some(host);
            Ok(Self {
                executor: WorkspaceExecutor::Remote(Box::new(transport)),
                directory: Some(directory),
                host,
                remote_host,
                shell_capture: None,
            })
        }
    }
}

impl Executor for WorkspaceExecutor {
    type Process = Box<dyn ChildProcess + Send>;
    type PtyReader = Box<dyn PtyReader>;
    type PtyControl = Box<dyn PtyControl>;

    async fn spawn_cmd(&self, command: CommandSpec) -> siphon_sandbox::Result<Self::Process> {
        match self {
            Self::Local(executor) => Ok(Box::new(executor.spawn_cmd(command).await?)),
            Self::Remote(workspace) => Ok(Box::new(
                workspace.connect().await?.spawn_cmd(command).await?,
            )),
        }
    }

    async fn open_pty(
        &self,
        command: CommandSpec,
        size: PtySize,
    ) -> siphon_sandbox::Result<PtyProcess<Self::PtyReader, Self::PtyControl>> {
        let (reader, control): (Box<dyn PtyReader>, Box<dyn PtyControl>) = match self {
            Self::Local(executor) => {
                let (r, c) = executor.open_pty(command, size).await?.into_parts();
                (Box::new(r), Box::new(c))
            }
            Self::Remote(workspace) => {
                let (r, c) = workspace
                    .connect()
                    .await?
                    .open_pty(command, size)
                    .await?
                    .into_parts();
                (Box::new(r), Box::new(c))
            }
        };
        Ok(PtyProcess::new(reader, control))
    }

    async fn read_file(&self, path: &Path) -> siphon_sandbox::Result<Bytes> {
        match self {
            Self::Local(executor) => executor.read_file(path).await,
            Self::Remote(workspace) => workspace.connect().await?.read_file(path).await,
        }
    }

    async fn write_file(&self, path: &Path, bytes: &[u8]) -> siphon_sandbox::Result<()> {
        match self {
            Self::Local(executor) => executor.write_file(path, bytes).await,
            Self::Remote(workspace) => workspace.connect().await?.write_file(path, bytes).await,
        }
    }

    async fn glob(&self, root: &Path, pattern: &str) -> siphon_sandbox::Result<Vec<PathBuf>> {
        match self {
            Self::Local(executor) => executor.glob(root, pattern).await,
            Self::Remote(workspace) => workspace.connect().await?.glob(root, pattern).await,
        }
    }

    async fn grep(&self, root: &Path, needle: &[u8]) -> siphon_sandbox::Result<Vec<GrepMatch>> {
        match self {
            Self::Local(executor) => executor.grep(root, needle).await,
            Self::Remote(workspace) => workspace.connect().await?.grep(root, needle).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use octoii_core::agent::ToolEffectInput;
    use octoii_core::extension::Registrar;
    use octoii_core::llm::ToolCall;
    use octoii_core::routing::DeviceSelector;
    use octoii_core::schema::Audience;
    use octoii_ext_std::ToolServices;
    use serde_json::json;
    use siphon_durable::EffectId;
    use siphon_sandbox::SandboxError;

    use super::*;
    use octoii_client::NewThread;

    #[tokio::test]
    async fn local_workspace_captures_shell_output_inside_the_platform_policy() {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("workspace");
        std::fs::create_dir(&work).unwrap();
        let profile = LocalProfile::init(&root.path().join("profile"))
            .await
            .unwrap();
        let thread = profile
            .create_thread(NewThread {
                title: "local workspace".into(),
                model: "fixture".into(),
                mode: octoii_core::permissions::Mode::Default,
                workspace: Some(work),
            })
            .await
            .unwrap();
        let tools = HostWorkspace::resolve(
            &profile,
            thread.scope_id,
            thread.workspace_id.as_deref(),
            None,
        )
        .await
        .unwrap();
        assert!(matches!(tools.executor, WorkspaceExecutor::Local(_)));
        let capture = tools.shell_capture.unwrap();
        assert!(matches!(
            tools
                .executor
                .read_file(&capture.root().join("outside.txt"))
                .await,
            Err(SandboxError::Denied(_)),
        ));
        let scope = Rc::new(profile.scope(thread.scope_id).unwrap());
        let tools = ToolServices::new(tools.executor, tools.directory, scope, Rc::new(|| 0), None)
            .with_shell_capture(capture)
            .unwrap();
        let mut registrar = Registrar::default();
        tools.register_standard(&mut registrar).unwrap();
        let input = ToolEffectInput {
            call: ToolCall {
                id: "capture".into(),
                name: "shell.process".into(),
                arguments: json!({"action": "run", "command": "printf success; printf diagnostic >&2"}),
            },
            caller: octoii_core::declarations::ToolCaller::OctoiiNative,
            mode: octoii_core::permissions::Mode::Default,
            managed_approval: None,
            invocation: octoii_core::agent::Invocation::Direct,
            writes: octoii_core::permissions::Writes::Workspace,
            selector: DeviceSelector::WorkspaceHost(thread.workspace_id.clone().unwrap()),
            audience: Audience::Root,
            workspace_id: thread.workspace_id,
        };
        let tool = registrar.tool_for(&input).unwrap();
        let output = tool.exec(EffectId([1; 16]), input).await.unwrap();
        assert!(!output.is_error, "{output:?}");
        assert_eq!(output.result["code"], 0);
        assert_eq!(output.result["stdout"]["text"], "success");
        assert_eq!(output.result["stderr"]["text"], "diagnostic");
    }
}
