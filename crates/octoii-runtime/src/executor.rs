//! An embedder's executor with movable process controls for blocking-pool I/O.
use bytes::Bytes;
use siphon_sandbox::remote::{ManagedLaunch, ProcessOutput};
use siphon_sandbox::{
    ChildProcess, CommandSpec, Executor, GrepMatch, PtyControl, PtyProcess, PtyReader, PtySize,
    Result,
};
use std::path::{Path, PathBuf};
#[async_trait::async_trait(?Send)]
trait Backend {
    async fn spawn(&self, command: CommandSpec) -> Result<Box<dyn ChildProcess + Send>>;
    async fn managed(
        &self,
        launch: ManagedLaunch,
        output: ProcessOutput,
    ) -> Result<Box<dyn ChildProcess + Send>>;
    async fn terminal(
        &self,
        command: CommandSpec,
        size: PtySize,
    ) -> Result<PtyProcess<Box<dyn PtyReader>, Box<dyn PtyControl>>>;
    async fn read(&self, path: &Path) -> Result<Bytes>;
    async fn write(&self, path: &Path, bytes: &[u8]) -> Result<()>;
    async fn glob(&self, root: &Path, pattern: &str) -> Result<Vec<PathBuf>>;
    async fn grep(&self, root: &Path, needle: &[u8]) -> Result<Vec<GrepMatch>>;
}
#[async_trait::async_trait(?Send)]
impl<E: Executor<Process: Send> + 'static> Backend for E {
    async fn spawn(&self, command: CommandSpec) -> Result<Box<dyn ChildProcess + Send>> {
        Ok(Box::new(self.spawn_cmd(command).await?))
    }
    async fn managed(
        &self,
        launch: ManagedLaunch,
        output: ProcessOutput,
    ) -> Result<Box<dyn ChildProcess + Send>> {
        Ok(Box::new(self.spawn_managed(launch, output).await?))
    }
    async fn terminal(
        &self,
        command: CommandSpec,
        size: PtySize,
    ) -> Result<PtyProcess<Box<dyn PtyReader>, Box<dyn PtyControl>>> {
        let (r, c) = self.open_pty(command, size).await?.into_parts();
        Ok(PtyProcess::new(
            Box::new(r) as Box<dyn PtyReader>,
            Box::new(c) as Box<dyn PtyControl>,
        ))
    }
    async fn read(&self, path: &Path) -> Result<Bytes> {
        self.read_file(path).await
    }
    async fn write(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        self.write_file(path, bytes).await
    }
    async fn glob(&self, root: &Path, pattern: &str) -> Result<Vec<PathBuf>> {
        Executor::glob(self, root, pattern).await
    }
    async fn grep(&self, root: &Path, needle: &[u8]) -> Result<Vec<GrepMatch>> {
        Executor::grep(self, root, needle).await
    }
}
pub struct ExecutorHandle(Box<dyn Backend>);
impl ExecutorHandle {
    pub fn new(executor: impl Executor<Process: Send> + 'static) -> Self {
        Self(Box::new(executor))
    }
}
impl Executor for ExecutorHandle {
    type Process = Box<dyn ChildProcess + Send>;
    type PtyReader = Box<dyn PtyReader>;
    type PtyControl = Box<dyn PtyControl>;
    async fn spawn_cmd(&self, command: CommandSpec) -> Result<Self::Process> {
        self.0.spawn(command).await
    }
    async fn spawn_managed(
        &self,
        launch: ManagedLaunch,
        output: ProcessOutput,
    ) -> Result<Self::Process> {
        self.0.managed(launch, output).await
    }
    async fn open_pty(
        &self,
        command: CommandSpec,
        size: PtySize,
    ) -> Result<PtyProcess<Self::PtyReader, Self::PtyControl>> {
        self.0.terminal(command, size).await
    }
    async fn read_file(&self, path: &Path) -> Result<Bytes> {
        self.0.read(path).await
    }
    async fn write_file(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        self.0.write(path, bytes).await
    }
    async fn glob(&self, root: &Path, pattern: &str) -> Result<Vec<PathBuf>> {
        self.0.glob(root, pattern).await
    }
    async fn grep(&self, root: &Path, needle: &[u8]) -> Result<Vec<GrepMatch>> {
        self.0.grep(root, needle).await
    }
}
