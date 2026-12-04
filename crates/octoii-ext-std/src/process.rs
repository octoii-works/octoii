use std::{
    cell::Cell,
    collections::BTreeMap,
    future::poll_fn,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use bytes::Bytes;
use octoii_core::proc_kernel::DispatchId;
use octoii_core::{
    permissions::Writes,
    stream::{LiveEvent, LiveEventBus},
};
use serde::Deserialize;
use serde_json::{Value, json};
use siphon_sandbox::{
    CommandSpec, Executor, GrepMatch, ProcessIdentity, PtyProcess, PtySize,
    remote::{
        AuthenticatedExecSession, LocalManagedExecutor, ManagedExecConfig, ManagedExecError,
        ManagedExecServer, ManagedExecutor, ManagedLaunch, ManagedResult, ManagedState,
        ManagedStatus, OutputChunk, OutputStream, ProcessOutput, RemoteEffectKey, RemoteError,
        RemoteExecConnection, RemoteFrame, RemoteOutputEvent, RemoteRequest, RemoteResponse,
        StartAuthorization, VolatileExecJournal,
    },
};
use siphon_store::ScopeId;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tokio::time::{Instant, MissedTickBehavior};

use crate::{Error, Result, args, effect_resource_id, workspace::Workspace};

const POLL_INTERVAL: Duration = Duration::from_millis(50);
const MAX_RECORDS: NonZeroUsize = NonZeroUsize::new(4096).unwrap();
const OUTPUT_CAPACITY: NonZeroUsize = NonZeroUsize::new(256 * 1024).unwrap();
pub const OUTPUT_CREDIT: u32 = 64 * 1024;
const SHELL_RESULT_BYTES: u32 = 8 * 1024;

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum ShellArgs {
    Run {
        command: String,
        cwd: Option<PathBuf>,
        timeout_ms: Option<u64>,
    },
    Status {
        id: String,
        stdout_offset: Option<u64>,
        stderr_offset: Option<u64>,
    },
    Cancel {
        id: String,
        stdout_offset: Option<u64>,
        stderr_offset: Option<u64>,
    },
}

/// Build the same shell command used by the native executor for signing.
pub fn managed_shell_launch(
    root: &Path,
    arguments: &Value,
) -> Result<Option<(ManagedLaunch, Duration)>> {
    let ShellArgs::Run {
        command,
        cwd,
        timeout_ms,
    } = args(arguments.clone())?
    else {
        return Ok(None);
    };
    Ok(Some((
        ManagedLaunch::pipes(command_spec(root, cwd, Some(command))),
        shell_wait(timeout_ms),
    )))
}

fn shell_wait(timeout_ms: Option<u64>) -> Duration {
    Duration::from_millis(timeout_ms.unwrap_or(10_000).min(60_000))
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum TerminalArgs {
    Open {
        command: Option<String>,
        cwd: Option<PathBuf>,
        rows: Option<u16>,
        cols: Option<u16>,
        title: Option<String>,
    },
    Status {
        id: String,
    },
    Write {
        id: String,
        data: String,
    },
    Resize {
        id: String,
        rows: u16,
        cols: u16,
    },
    Close {
        id: String,
    },
}

/// Build the exact PTY launch that the host will authorize and execute.
pub fn managed_terminal_launch(
    root: &Path,
    arguments: &Value,
) -> Result<Option<(ManagedLaunch, Option<String>)>> {
    let TerminalArgs::Open {
        command,
        cwd,
        rows,
        cols,
        title,
    } = args(arguments.clone())?
    else {
        return Ok(None);
    };
    let size = checked_size(PtySize {
        rows: rows.unwrap_or(24),
        cols: cols.unwrap_or(80),
    })?;
    Ok(Some((
        ManagedLaunch::pty(command_spec(root, cwd, command), size),
        title,
    )))
}

/// Follow-up operations on a process previously admitted by a managed executor.
pub enum ManagedProcessControl {
    ShellStatus { stdout: u64, stderr: u64 },
    ShellCancel { stdout: u64, stderr: u64 },
    TerminalStatus,
    TerminalWrite(String),
    TerminalResize(PtySize),
    TerminalClose,
}

pub fn managed_process_control(
    tool: &str,
    arguments: &Value,
) -> Result<Option<(String, ManagedProcessControl)>> {
    use ManagedProcessControl::*;
    let control = match tool {
        "shell.process" => match args(arguments.clone())? {
            ShellArgs::Run { .. } => return Ok(None),
            ShellArgs::Status {
                id,
                stdout_offset,
                stderr_offset,
            } => (
                id,
                ShellStatus {
                    stdout: stdout_offset.unwrap_or(0),
                    stderr: stderr_offset.unwrap_or(0),
                },
            ),
            ShellArgs::Cancel {
                id,
                stdout_offset,
                stderr_offset,
            } => (
                id,
                ShellCancel {
                    stdout: stdout_offset.unwrap_or(0),
                    stderr: stderr_offset.unwrap_or(0),
                },
            ),
        },
        "shell.terminal" => match args(arguments.clone())? {
            TerminalArgs::Open { .. } => return Ok(None),
            TerminalArgs::Status { id } => (id, TerminalStatus),
            TerminalArgs::Write { id, data } if data.len() <= 4096 => (id, TerminalWrite(data)),
            TerminalArgs::Write { .. } => {
                return Err(Error::invalid("terminal input exceeds 4 KiB"));
            }
            TerminalArgs::Resize { id, rows, cols } => {
                (id, TerminalResize(checked_size(PtySize { rows, cols })?))
            }
            TerminalArgs::Close { id } => (id, TerminalClose),
        },
        _ => return Ok(None),
    };
    Ok(Some(control))
}

/// Report the retained output and its independent cursor, preserving non-UTF-8 data.
fn managed_output_json(chunk: &OutputChunk, requested: u64) -> Value {
    let text = String::from_utf8_lossy(&chunk.data);
    let mut output = json!({
        "text": text,
        "offset": chunk.offset,
        "next_offset": chunk.next_offset,
        "dropped_bytes": chunk.base_offset.saturating_sub(requested),
    });
    if matches!(text, std::borrow::Cow::Owned(_)) {
        output["base64"] = json!(STANDARD.encode(&chunk.data));
    }
    output
}

type Server<E> = ManagedExecServer<LocalProcessExecutor<E>, LocalAdmission, VolatileExecJournal>;

/// The local durable runner already applies ToolAccess before calling a tool.
/// This server is private to that trusted dispatch path.
struct LocalAdmission;

impl StartAuthorization for LocalAdmission {
    fn authorize(
        &mut self,
        _: &RemoteEffectKey,
        _: [u8; 32],
        _: &[u8],
        _: u64,
    ) -> std::result::Result<(), RemoteError> {
        Ok(())
    }
}

/// Selects the execution capability only when launching under the server lock.
struct LocalProcessExecutor<E> {
    workspace: Rc<Workspace<E>>,
    writes: Rc<Cell<Writes>>,
}

impl<E: Executor> Executor for LocalProcessExecutor<E> {
    type Process = E::Process;
    type PtyReader = E::PtyReader;
    type PtyControl = E::PtyControl;

    async fn spawn_managed(
        &self,
        launch: ManagedLaunch,
        output: ProcessOutput,
    ) -> siphon_sandbox::Result<Self::Process> {
        self.workspace
            .executor(self.writes.get())
            .map_err(std::io::Error::other)?
            .spawn_managed(launch, output)
            .await
    }

    async fn spawn_cmd(&self, command: CommandSpec) -> siphon_sandbox::Result<Self::Process> {
        self.workspace.confined.executor.spawn_cmd(command).await
    }

    async fn open_pty(
        &self,
        command: CommandSpec,
        size: PtySize,
    ) -> siphon_sandbox::Result<PtyProcess<Self::PtyReader, Self::PtyControl>> {
        self.workspace
            .confined
            .executor
            .open_pty(command, size)
            .await
    }

    async fn read_file(&self, path: &Path) -> siphon_sandbox::Result<Bytes> {
        self.workspace.confined.executor.read_file(path).await
    }

    async fn write_file(&self, path: &Path, bytes: &[u8]) -> siphon_sandbox::Result<()> {
        self.workspace
            .confined
            .executor
            .write_file(path, bytes)
            .await
    }

    async fn glob(&self, root: &Path, pattern: &str) -> siphon_sandbox::Result<Vec<PathBuf>> {
        self.workspace.confined.executor.glob(root, pattern).await
    }

    async fn grep(&self, root: &Path, needle: &[u8]) -> siphon_sandbox::Result<Vec<GrepMatch>> {
        self.workspace.confined.executor.grep(root, needle).await
    }
}

struct LocalProcess {
    key: RemoteEffectKey,
    output: Option<JoinHandle<()>>,
}

impl Drop for LocalProcess {
    fn drop(&mut self) {
        if let Some(task) = &self.output {
            task.abort();
        }
    }
}

struct LocalState<E: Executor> {
    server: Server<E>,
    processes: BTreeMap<String, LocalProcess>,
}

pub(crate) struct Processes<E: Executor> {
    session: AuthenticatedExecSession,
    state: Rc<Mutex<LocalState<E>>>,
    writes: Rc<Cell<Writes>>,
    clock: Rc<dyn Fn() -> u64>,
    live: LiveEventBus,
}

impl<E: Executor + 'static> Processes<E> {
    pub(crate) fn new(
        scope: ScopeId,
        workspace: Rc<Workspace<E>>,
        clock: Rc<dyn Fn() -> u64>,
        live: LiveEventBus,
    ) -> Self {
        // This epoch is private to one supervisor session. The runtime fences
        // durable effect dispatch under the verified scope lease before entry.
        let session = AuthenticatedExecSession {
            scope_id: scope.0,
            fencing_epoch: 1,
        };
        let writes = Rc::new(Cell::new(Writes::Workspace));
        let server = ManagedExecServer::new(
            ManagedExecConfig {
                scope_id: session.scope_id,
                fencing_epoch: session.fencing_epoch,
                max_records: MAX_RECORDS,
                output_capacity: OUTPUT_CAPACITY,
            },
            LocalProcessExecutor {
                workspace,
                writes: writes.clone(),
            },
            LocalAdmission,
            VolatileExecJournal,
        );
        Self {
            session,
            state: Rc::new(Mutex::new(LocalState {
                server,
                processes: BTreeMap::new(),
            })),
            writes,
            clock,
            live,
        }
    }

    fn client<'a>(
        &self,
        server: &'a mut Server<E>,
    ) -> LocalManagedExecutor<
        'a,
        LocalProcessExecutor<E>,
        LocalAdmission,
        VolatileExecJournal,
        impl Fn() -> u64 + use<E>,
    > {
        let clock = self.clock.clone();
        LocalManagedExecutor::new(server, self.session, move || clock())
    }

    fn key(&self, id: DispatchId) -> RemoteEffectKey {
        RemoteEffectKey {
            scope_id: self.session.scope_id,
            effect_id: id.0,
            idempotency_key: id.0,
            fencing_epoch: self.session.fencing_epoch,
        }
    }

    async fn start(
        &self,
        id: &str,
        key: RemoteEffectKey,
        launch: ManagedLaunch,
        writes: Writes,
    ) -> Result<ManagedStatus> {
        let mut state = self.state.lock().await;
        self.writes.set(writes);
        let status = self
            .client(&mut state.server)
            .start(key, launch, Bytes::new())
            .await
            .map_err(Error::external)?;
        state
            .processes
            .entry(id.into())
            .or_insert(LocalProcess { key, output: None });
        Ok(status)
    }

    pub(crate) async fn shell(
        &self,
        root: &Path,
        id: DispatchId,
        call_id: &str,
        writes: Writes,
        arguments: Value,
    ) -> Result<Value> {
        if let Some((launch, wait)) = managed_shell_launch(root, &arguments)? {
            let id_string = effect_resource_id("shell", id);
            let key = self.key(id);
            let status = self.start(&id_string, key, launch, writes).await?;
            let status = self.wait_for_shell(key, status, wait, call_id).await?;
            return self.shell_result(&id_string, key, status, 0, 0).await;
        }

        let Some((id, operation)) = managed_process_control("shell.process", &arguments)? else {
            return Err(Error::invalid("invalid shell operation"));
        };
        let key = self.lookup(&id, "shell-").await?;
        match operation {
            ManagedProcessControl::ShellStatus { stdout, stderr } => {
                let status = self.poll(key).await?;
                self.shell_result(&id, key, status, stdout, stderr).await
            }
            ManagedProcessControl::ShellCancel { stdout, stderr } => {
                let status = self.reap(key).await?;
                let mut result = self.shell_result(&id, key, status, stdout, stderr).await?;
                result["status"] = json!("closed");
                Ok(result)
            }
            _ => Err(Error::invalid("invalid shell operation")),
        }
    }

    async fn lookup(&self, id: &str, prefix: &str) -> Result<RemoteEffectKey> {
        if !id.starts_with(prefix) {
            return Err(Error::Missing("managed process"));
        }
        self.state
            .lock()
            .await
            .processes
            .get(id)
            .map(|process| process.key)
            .ok_or(Error::Missing("managed process"))
    }

    async fn poll(&self, key: RemoteEffectKey) -> Result<ManagedStatus> {
        let mut state = self.state.lock().await;
        self.client(&mut state.server)
            .poll(key)
            .await
            .map_err(Error::external)
    }

    async fn reap(&self, key: RemoteEffectKey) -> Result<ManagedStatus> {
        let mut state = self.state.lock().await;
        let mut client = self.client(&mut state.server);
        let status = client.attach(key).await.map_err(Error::external)?;
        if let ManagedState::Running(process) | ManagedState::Orphaned(process) = status.state {
            return client.reap(key, process).await.map_err(Error::external);
        }
        Ok(status)
    }

    async fn shell_result(
        &self,
        id: &str,
        key: RemoteEffectKey,
        status: ManagedStatus,
        stdout: u64,
        stderr: u64,
    ) -> Result<Value> {
        let mut state = self.state.lock().await;
        let mut client = self.client(&mut state.server);
        managed_shell_output(&mut client, key, id, status, (stdout, stderr))
            .await
            .map_err(Error::external)
    }

    async fn wait_for_shell(
        &self,
        key: RemoteEffectKey,
        mut status: ManagedStatus,
        wait: Duration,
        call_id: &str,
    ) -> Result<ManagedStatus> {
        if wait.is_zero() || !matches!(status.state, ManagedState::Running(_)) {
            return Ok(status);
        }
        let mut connection = RemoteExecConnection::new(self.session);
        for (subscription, stream) in [(1, OutputStream::Stdout), (2, OutputStream::Stderr)] {
            self.subscribe(&mut connection, key, stream, subscription)
                .await?;
        }
        let deadline = Instant::now() + wait;
        let mut interval = tokio::time::interval_at(Instant::now() + POLL_INTERVAL, POLL_INTERVAL);
        interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline) => return Ok(status),
                _ = interval.tick() => {
                    status = self.poll(key).await?;
                    if !matches!(status.state, ManagedState::Running(_)) {
                        return Ok(status);
                    }
                }
                output = poll_fn(|cx| connection.poll_output(cx)) => {
                    let (subscription, chunk) = output_chunk(output)?;
                    if !chunk.data.is_empty() {
                        self.live.publish(LiveEvent::ToolProgress {
                            call_id: call_id.into(),
                            message: String::from_utf8_lossy(&chunk.data).into_owned(),
                        });
                    }
                    top_up(&self.state, &mut connection, subscription, &chunk).await?;
                }
            }
        }
    }

    pub(crate) async fn open_terminal(
        &self,
        launch: ManagedLaunch,
        writes: Writes,
        effect: DispatchId,
    ) -> Result<Value> {
        let id = effect_resource_id("terminal", effect);
        let key = self.key(effect);
        let status = self.start(&id, key, launch, writes).await?;
        let process = match status.state {
            ManagedState::Running(process) | ManagedState::Exited { process, .. } => process,
            _ => return Err(Error::external("managed terminal did not start")),
        };
        let mut state = self.state.lock().await;
        if state
            .processes
            .get(&id)
            .is_some_and(|process| process.output.is_none())
        {
            let mut connection = RemoteExecConnection::new(self.session);
            request(
                &mut state.server,
                &mut connection,
                RemoteRequest::SubscribeOutput {
                    key,
                    stream: OutputStream::Terminal,
                    offset: 0,
                    subscription: 1,
                    credit: OUTPUT_CREDIT,
                },
            )
            .await?;
            let server = Rc::downgrade(&self.state);
            let terminal = id.clone();
            let live = self.live.clone();
            let task = tokio::task::spawn_local(async move {
                let result: Result<()> = async {
                    loop {
                        let frame = poll_fn(|cx| connection.poll_output(cx)).await;
                        let (subscription, chunk) = output_chunk(frame)?;
                        if !chunk.data.is_empty() {
                            live.publish(LiveEvent::TerminalChunk {
                                terminal: terminal.clone(),
                                offset: chunk.offset,
                                data: chunk.data.to_vec(),
                            });
                        }
                        if chunk.eof {
                            return Ok(());
                        }
                        let Some(server) = server.upgrade() else {
                            return Ok(());
                        };
                        top_up(&server, &mut connection, subscription, &chunk).await?;
                    }
                }
                .await;
                if let Err(error) = result {
                    live.publish(LiveEvent::ToolProgress {
                        call_id: terminal,
                        message: error.to_string(),
                    });
                }
            });
            state
                .processes
                .get_mut(&id)
                .expect("terminal was admitted")
                .output = Some(task);
        }
        let mut result = managed_status_json(&id, status);
        result["pid"] = json!(process.pid);
        Ok(result)
    }

    async fn subscribe(
        &self,
        connection: &mut RemoteExecConnection,
        key: RemoteEffectKey,
        stream: OutputStream,
        subscription: u64,
    ) -> Result<()> {
        let mut state = self.state.lock().await;
        request(
            &mut state.server,
            connection,
            RemoteRequest::SubscribeOutput {
                key,
                stream,
                offset: 0,
                subscription,
                credit: OUTPUT_CREDIT,
            },
        )
        .await
    }

    pub(crate) async fn terminal_status(&self, id: &str) -> Result<Value> {
        Ok(managed_status_json(
            id,
            self.poll(self.lookup(id, "terminal-").await?).await?,
        ))
    }

    pub(crate) async fn terminal_write(&self, id: &str, data: String) -> Result<Value> {
        if data.len() > 4096 {
            return Err(Error::invalid("terminal input exceeds 4 KiB"));
        }
        let key = self.lookup(id, "terminal-").await?;
        let mut state = self.state.lock().await;
        let mut client = self.client(&mut state.server);
        let written = write_terminal_input(&mut client, key, data.into())
            .await
            .map_err(Error::external)?;
        Ok(json!({ "id": id, "bytes": written }))
    }

    pub(crate) async fn terminal_resize(&self, id: &str, size: PtySize) -> Result<Value> {
        let size = checked_size(size)?;
        let key = self.lookup(id, "terminal-").await?;
        let mut state = self.state.lock().await;
        self.client(&mut state.server)
            .resize(key, size)
            .await
            .map_err(Error::external)?;
        Ok(json!({ "id": id, "rows": size.rows, "cols": size.cols }))
    }

    pub(crate) async fn terminal_close(&self, id: &str) -> Result<Value> {
        let key = self.lookup(id, "terminal-").await?;
        let status = self.reap(key).await?;
        self.state.lock().await.processes.remove(id);
        let mut result = managed_status_json(id, status);
        result["status"] = json!("closed");
        Ok(result)
    }

    pub(crate) async fn close_all(&self) -> Result<()> {
        let mut result = Ok(());
        let processes = std::mem::take(&mut self.state.lock().await.processes);
        for process in processes.into_values() {
            result = result.and(self.reap(process.key).await.map(|_| ()));
        }
        result
    }
}

async fn request<E: Executor>(
    server: &mut Server<E>,
    connection: &mut RemoteExecConnection,
    request: RemoteRequest,
) -> Result<()> {
    let reply = server
        .handle(connection, RemoteFrame::Request { id: 0, request }, 0)
        .await?;
    match reply {
        RemoteFrame::Response {
            response: RemoteResponse::Ack,
            ..
        } => Ok(()),
        RemoteFrame::Response {
            response: RemoteResponse::Error(error),
            ..
        } => Err(Error::external(ManagedExecError::Remote(error))),
        _ => Err(Error::external(ManagedExecError::UnexpectedResponse)),
    }
}

async fn top_up<E: Executor>(
    server: &Mutex<LocalState<E>>,
    connection: &mut RemoteExecConnection,
    subscription: u64,
    chunk: &OutputChunk,
) -> Result<()> {
    if chunk.eof || chunk.data.is_empty() {
        return Ok(());
    }
    let mut state = server.lock().await;
    request(
        &mut state.server,
        connection,
        RemoteRequest::GrantOutput {
            subscription,
            credit: chunk.data.len() as u64,
        },
    )
    .await
}

fn output_chunk(frame: RemoteFrame) -> Result<(u64, OutputChunk)> {
    match frame {
        RemoteFrame::Push {
            subscription,
            event: RemoteOutputEvent::Chunk(chunk),
        } => Ok((subscription, chunk)),
        RemoteFrame::Push {
            event: RemoteOutputEvent::Error(error),
            ..
        } => Err(Error::external(ManagedExecError::Remote(error))),
        _ => Err(Error::external(ManagedExecError::UnexpectedResponse)),
    }
}

pub async fn managed_shell_output(
    client: &mut impl ManagedExecutor,
    key: RemoteEffectKey,
    id: &str,
    status: ManagedStatus,
    (stdout, stderr): (u64, u64),
) -> ManagedResult<Value> {
    let mut result = managed_status_json(id, status);
    for (name, stream, requested) in [
        ("stdout", OutputStream::Stdout, stdout),
        ("stderr", OutputStream::Stderr, stderr),
    ] {
        let chunk = client
            .read_output(key, stream, requested, SHELL_RESULT_BYTES)
            .await?;
        result[name] = managed_output_json(&chunk, requested);
    }
    Ok(result)
}

/// Advance the cursor after each acknowledged write. Return an ambiguous
/// transport error to the caller before attempting further input.
pub async fn write_terminal_input(
    client: &mut impl ManagedExecutor,
    key: RemoteEffectKey,
    mut data: Bytes,
) -> ManagedResult<usize> {
    let total = data.len();
    while !data.is_empty() {
        let written = client.write_stdin(key, data.clone()).await? as usize;
        if written == 0 || written > data.len() {
            return Err(ManagedExecError::UnexpectedResponse);
        }
        data = data.slice(written..);
    }
    Ok(total)
}

pub fn managed_status_json(id: &str, status: ManagedStatus) -> Value {
    let (label, exit_code, signal, process): (_, _, _, Option<ProcessIdentity>) = match status.state
    {
        ManagedState::Exited { process, exit } => ("exited", exit.code, exit.signal, Some(process)),
        ManagedState::Reaped(process) => ("cancelled", None, None, Some(process)),
        ManagedState::Running(process) => ("running", None, None, Some(process)),
        ManagedState::Abandoned => ("abandoned", None, None, None),
        ManagedState::Interrupted | ManagedState::Orphaned(_) => ("unknown", None, None, None),
    };
    let mut result = json!({
        "id": id, "status": label, "exit_code": exit_code, "code": exit_code, "signal": signal
    });
    if let Some(process) = process {
        result["pid"] = json!(process.pid);
    }
    result
}

pub(crate) fn command_spec(
    root: &Path,
    cwd: Option<PathBuf>,
    command: Option<String>,
) -> CommandSpec {
    let cwd = cwd.map_or_else(|| root.to_owned(), |path| root.join(path));
    CommandSpec {
        program: PathBuf::from("/bin/sh"),
        args: command.map_or_else(Vec::new, |command| vec!["-c".to_owned(), command]),
        env: [
            ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
            ("TERM".to_owned(), "xterm-256color".to_owned()),
        ]
        .into(),
        cwd: Some(cwd),
    }
}

fn checked_size(size: PtySize) -> Result<PtySize> {
    if (1..=500).contains(&size.rows) && (1..=500).contains(&size.cols) {
        return Ok(size);
    }
    Err(Error::invalid(
        "terminal rows and columns must be between 1 and 500",
    ))
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use crate::workspace::ConfinedWorkspace;
    use siphon_sandbox::{LocalExecutor, PathPolicy, PlatformSandbox};
    use tempfile::TempDir;
    use tokio::time::{sleep, timeout};

    fn fixture() -> (TempDir, PathBuf, Processes<LocalExecutor>, LiveEventBus) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let workspace = Rc::new(Workspace {
            confined: Rc::new(ConfinedWorkspace {
                executor: LocalExecutor::new(
                    PathPolicy::new([root.clone()]).unwrap(),
                    PlatformSandbox::None,
                ),
                root: Some(root.clone()),
            }),
            unrestricted: None,
        });
        let live = LiveEventBus::new(NonZeroUsize::new(16).unwrap());
        let processes = Processes::new(ScopeId([1; 16]), workspace, Rc::new(|| 0), live.clone());
        (temp, root, processes, live)
    }

    #[tokio::test]
    async fn local_pipes_deliver_live_output_and_keep_independent_cursors() {
        let (_temp, root, processes, live) = fixture();
        let mut events = live.subscribe();
        let args = json!({
            "action": "run",
            "command": "printf before; printf err >&2; while ! test -e go; do /bin/sleep 0.05; done; printf after; printf second >&2; exit 7",
        });
        let effect = DispatchId([2; 16]);
        let (result, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(
                processes.shell(&root, effect, "shell-call", Writes::Workspace, args),
                async {
                    let mut early = Vec::new();
                    while early.len() < 2 {
                        let LiveEvent::ToolProgress { call_id, message } =
                            events.recv().await.unwrap()
                        else {
                            continue;
                        };
                        assert_eq!(call_id, "shell-call");
                        early.push(message);
                    }
                    early.sort();
                    assert_eq!(early, ["before", "err"]);
                    std::fs::write(root.join("go"), []).unwrap();
                }
            )
        })
        .await
        .unwrap();
        let result = result.unwrap();
        assert_eq!(result["status"], "exited");
        assert_eq!(result["code"], 7);
        assert_eq!(result["stdout"]["text"], "beforeafter");
        assert_eq!(result["stderr"]["text"], "errsecond");

        let query = json!({
            "action": "status", "id": result["id"], "stdout_offset": 6, "stderr_offset": 3,
        });
        let tail = processes
            .shell(&root, effect, "status-call", Writes::Workspace, query)
            .await
            .unwrap();
        assert_eq!(tail["stdout"]["text"], "after");
        assert_eq!(tail["stderr"]["text"], "second");
    }

    #[tokio::test]
    async fn local_pty_keeps_controls_responsive_and_reaps_on_cleanup() {
        tokio::task::LocalSet::new().run_until(async {
            let (_temp, root, processes, live) = fixture();
            let mut events = live.subscribe();
            let args = json!({
                "action": "open",
                "command": "/bin/stty -echo; printf ready; IFS= read -r line; /bin/stty size > size; printf '%s' \"$line\" > input; exec /bin/sleep 30",
            });
            let (launch, _) = managed_terminal_launch(&root, &args).unwrap().unwrap();
            let effect = DispatchId([3; 16]);
            let opened = processes.open_terminal(launch, Writes::Workspace, effect).await.unwrap();
            let terminal = opened["id"].as_str().unwrap();
            let ManagedState::Running(process) = processes.poll(processes.key(effect)).await.unwrap().state else {
                panic!("terminal did not start");
            };
            timeout(Duration::from_secs(5), async {
                let mut output = Vec::new();
                while !output.ends_with(b"ready") {
                    let LiveEvent::TerminalChunk { terminal: id, data, .. } = events.recv().await.unwrap() else {
                        continue;
                    };
                    assert_eq!(id, terminal);
                    output.extend(data);
                }
            }).await.unwrap();

            processes.terminal_resize(terminal, PtySize { rows: 37, cols: 114 }).await.unwrap();
            assert_eq!(processes.terminal_write(terminal, "test input\n".into()).await.unwrap()["bytes"], 11);
            timeout(Duration::from_secs(5), async {
                while !root.join("input").exists() {
                    sleep(POLL_INTERVAL).await;
                }
            }).await.unwrap();
            assert_eq!(std::fs::read_to_string(root.join("size")).unwrap(), "37 114\n");
            assert_eq!(std::fs::read_to_string(root.join("input")).unwrap(), "test input");
            processes.close_all().await.unwrap();
            assert!(siphon_sandbox::reap_orphan(process).is_err());
        }).await;
    }
}
