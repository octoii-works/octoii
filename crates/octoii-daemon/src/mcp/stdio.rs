//! Bounded newline-delimited MCP over owned sandbox pipes.

use std::{
    io,
    os::{fd::OwnedFd, unix::fs::PermissionsExt},
    sync::Arc,
    time::Duration,
};

use octoii_protocol::config::{McpServer, WorkspaceAccess};
use octoii_runtime::HostClock;
use octoii_sandbox::{ChildProcess, LocalProcess, McpCommand, McpPipes, McpWorkspace};
use rustix::{
    fs::{OFlags, fcntl_getfl, fcntl_setfl},
    io::{read, write},
};
use tempfile::TempDir;
use tokio::{
    io::{Interest, unix::AsyncFd},
    runtime::Handle,
    time::{Instant, timeout_at},
};
use zeroize::{Zeroize, Zeroizing};

use super::{
    Admission, MAX_FRAME_BYTES, MAX_RESPONSE_BYTES, McpError, McpTarget, Result, control::Control,
    secrets::LoadedSecrets,
};

pub(super) struct Stdio {
    reader: AsyncFd<OwnedFd>,
    writer: AsyncFd<OwnedFd>,
    buffered: Zeroizing<Vec<u8>>,
    remaining: usize,
    control: Option<Arc<Control>>,
    _owner: ChildOwner,
}

struct ChildOwner {
    runtime: Handle,
    owned: Option<OwnedChild>,
}

struct OwnedChild {
    child: LocalProcess,
    managed: bool,
    clock: HostClock,
    _scratch: TempDir,
    _admission: Admission,
}

impl Stdio {
    pub(super) async fn open(
        target: McpTarget<'_>,
        secrets: &LoadedSecrets,
        admission: Admission,
        clock: HostClock,
        deadline: Instant,
    ) -> Result<Self> {
        let McpServer::Stdio {
            command,
            args,
            sandbox,
            ..
        } = target.spec
        else {
            return Err(McpError::InvalidServer);
        };
        let sandbox = *sandbox;
        let workspace = target.workspace;
        let workspace = match sandbox.workspace_access {
            WorkspaceAccess::None => None,
            _ => Some(workspace.ok_or(McpError::Workspace)?.clone()),
        };
        let command = command.clone();
        let mut args = args.clone();
        let managed = target.managed;
        let credentials = secrets
            .fields()
            .map(|(key, value)| {
                (
                    key.to_owned(),
                    value.with(|bytes| Zeroizing::new(bytes.clone())),
                )
            })
            .collect();
        let task = tokio::task::spawn_blocking(move || {
            let workspace = workspace
                .map(|workspace| {
                    let file = crate::platform::workspace::open_workspace(&workspace.root)
                        .map_err(|_| McpError::Workspace)?;
                    let actual = crate::platform::workspace::identity(&file)
                        .map_err(|_| McpError::Workspace)?;
                    if workspace.identity != actual {
                        return Err(McpError::Workspace);
                    }
                    Ok(McpWorkspace {
                        root: workspace.root,
                        directory: file,
                        writable: sandbox.workspace_access == WorkspaceAccess::ReadWrite,
                    })
                })
                .transpose()?;
            let mut temp = tempfile::Builder::new();
            temp.prefix("octoii-mcp-")
                .permissions(std::fs::Permissions::from_mode(0o700));
            // Chromium's own profile paths stay short even on systems with long temp paths.
            let directory = if managed.is_some() {
                temp.tempdir_in("/tmp")
            } else {
                temp.tempdir()
            }
            .map_err(|_| McpError::Sandbox)?;
            let scratch = directory
                .path()
                .canonicalize()
                .map_err(|_| McpError::Sandbox)?;
            let scratch_directory = crate::platform::workspace::open_workspace(&scratch)
                .map_err(|_| McpError::Sandbox)?;
            let program = McpCommand::resolve_program(&command).map_err(|_| McpError::Sandbox)?;
            if clock.monotonic_now() >= deadline {
                return Err(McpError::Timeout);
            }
            let browser = managed
                .map(|scope| scope.arguments(&mut args, &scratch))
                .transpose()?
                .flatten();
            let command = McpCommand {
                program,
                args,
                credentials,
                scratch,
                scratch_directory,
                workspace,
                network: sandbox.network,
            };
            let (pipes, control) = if managed.is_some() {
                let (pipes, control) =
                    command.spawn_managed(browser.as_deref()).map_err(|error| {
                        tracing::debug!(%error, "managed MCP sandbox launch rejected");
                        McpError::Sandbox
                    })?;
                (pipes, Some(control))
            } else {
                (command.spawn().map_err(|_| McpError::Sandbox)?, None)
            };
            let McpPipes {
                child,
                stdout,
                stdin,
            } = pipes;
            let child = OwnedChild {
                child,
                managed: managed.is_some(),
                clock,
                _scratch: directory,
                _admission: admission,
            };
            Ok((child, OwnedFd::from(stdout), OwnedFd::from(stdin), control))
        });
        let (child, stdout, stdin, control) = timeout_at(deadline, task)
            .await
            .map_err(|_| McpError::Timeout)?
            .map_err(|_| McpError::Sandbox)??;
        let owner = ChildOwner {
            runtime: Handle::current(),
            owned: Some(child),
        };
        Ok(Self {
            reader: nonblocking(stdout, Interest::READABLE)?,
            writer: nonblocking(stdin, Interest::WRITABLE)?,
            buffered: Zeroizing::new(Vec::new()),
            remaining: MAX_RESPONSE_BYTES,
            control: control.map(Control::new).transpose()?,
            _owner: owner,
        })
    }

    pub(super) fn control(&self) -> Option<&Arc<Control>> {
        self.control.as_ref()
    }

    pub(super) fn reset_budget(&mut self) {
        self.remaining = MAX_RESPONSE_BYTES - self.buffered.len();
    }

    pub(super) async fn write(&self, message: &[u8]) -> Result<()> {
        self.write_bytes(message).await?;
        self.write_bytes(b"\n").await
    }

    async fn write_bytes(&self, mut bytes: &[u8]) -> Result<()> {
        while !bytes.is_empty() {
            let sent = self
                .writer
                .async_io(Interest::WRITABLE, |fd| Ok(write(fd, bytes)?))
                .await
                .map_err(|_| McpError::Transport)?;
            if sent == 0 {
                return Err(McpError::Transport);
            }
            bytes = &bytes[sent..];
        }
        Ok(())
    }

    pub(super) async fn read(&mut self) -> Result<Zeroizing<Vec<u8>>> {
        let mut searched = 0;
        let mut chunk = Zeroizing::new([0; 4096]);
        loop {
            if let Some(newline) = self.buffered[searched..]
                .iter()
                .position(|&byte| byte == b'\n')
            {
                let end = searched + newline;
                if end > MAX_FRAME_BYTES {
                    return Err(McpError::Limit);
                }
                let line = Zeroizing::new(self.buffered[..end].to_vec());
                let trailing = self.buffered.len() - end - 1;
                self.buffered.copy_within(end + 1.., 0);
                self.buffered[trailing..].zeroize();
                self.buffered.truncate(trailing);
                return Ok(line);
            }
            if self.buffered.len() > MAX_FRAME_BYTES || self.remaining == 0 {
                return Err(McpError::Limit);
            }
            searched = self.buffered.len();
            let size = self.remaining.min(chunk.len());
            let read = self
                .reader
                .async_io(Interest::READABLE, |fd| Ok(read(fd, &mut chunk[..size])?))
                .await
                .map_err(|_| McpError::Transport)?;
            if read == 0 {
                return Err(McpError::Transport);
            }
            self.remaining -= read;
            self.buffered.extend_from_slice(&chunk[..read]);
        }
    }
}

impl Drop for Stdio {
    fn drop(&mut self) {
        if let Some(control) = &self.control {
            control.close();
        }
    }
}

impl Drop for ChildOwner {
    fn drop(&mut self) {
        if let Some(mut owned) = self.owned.take() {
            self.runtime.spawn_blocking(move || {
                // Stdio is already closed. Give the sidecar time to shut down its
                // backend, which can own a separate process group.
                if owned.managed {
                    let deadline = owned.clock.monotonic_now() + Duration::from_secs(4);
                    while owned.clock.monotonic_now() < deadline {
                        match owned.child.try_wait() {
                            Ok(Some(_)) => return,
                            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
                            Err(_) => break,
                        }
                    }
                }
                let _ = owned.child.terminate();
            });
        }
    }
}

fn nonblocking(fd: OwnedFd, interest: Interest) -> Result<AsyncFd<OwnedFd>> {
    let setup = || -> io::Result<_> {
        let flags = fcntl_getfl(&fd)?;
        fcntl_setfl(&fd, flags | OFlags::NONBLOCK)?;
        // SAFETY: AsyncFd takes sole ownership of the stable, nonblocking OwnedFd.
        unsafe { AsyncFd::register_with_interest(fd, interest) }.map_err(Into::into)
    };
    setup().map_err(|_| McpError::Transport)
}
