//! Managed execution clients over local dispatch or an authenticated transport.

use std::task::{Context, Poll};

use bytes::Bytes;
use octoii_sandbox::{ProcessIdentity, PtySize, Result, SandboxError};

use crate::{
    frame::{
        ManagedLaunch, ManagedStatus, OutputChunk, OutputStream, RemoteEffectKey, RemoteError,
        RemoteFrame, RemoteOutputEvent, RemoteRequest, RemoteResponse,
    },
    managed::{
        AuthenticatedExecSession, ManagedExecJournal, ManagedExecServer, ManagedProcessExecutor,
        RemoteExecConnection, StartAuthorization, remote_error,
    },
};

/// An output notification from a subscribed managed connection.
#[derive(Debug, PartialEq, Eq)]
pub struct ManagedOutput {
    pub subscription: u64,
    pub event: RemoteOutputEvent,
}

pub type ManagedResult<T> = std::result::Result<T, ManagedExecError>;

#[derive(Debug, thiserror::Error)]
pub enum ManagedExecError {
    #[error(transparent)]
    CodecOrTransport(#[from] SandboxError),
    #[error("managed executor rejected the request: {0:?}")]
    Remote(RemoteError),
    #[error("unexpected managed execution response")]
    UnexpectedResponse,
}

/// An authenticated managed session with bounded output and fenced process I/O.
///
/// Preserve the effect key to attach after reconnect. A transport failure on
/// terminal input leaves its outcome uncertain. Reuse the key to reconcile
/// lifecycle state before writing further input.
#[allow(async_fn_in_trait)]
pub trait ManagedExecutor {
    async fn start(
        &mut self,
        key: RemoteEffectKey,
        launch: ManagedLaunch,
        approval: Bytes,
    ) -> ManagedResult<ManagedStatus>;

    async fn attach(&mut self, key: RemoteEffectKey) -> ManagedResult<ManagedStatus>;
    async fn poll(&mut self, key: RemoteEffectKey) -> ManagedResult<ManagedStatus>;
    async fn reap(
        &mut self,
        key: RemoteEffectKey,
        process: ProcessIdentity,
    ) -> ManagedResult<ManagedStatus>;

    async fn read_output(
        &mut self,
        key: RemoteEffectKey,
        stream: OutputStream,
        offset: u64,
        max_bytes: u32,
    ) -> ManagedResult<OutputChunk>;

    async fn subscribe_output(
        &mut self,
        key: RemoteEffectKey,
        stream: OutputStream,
        offset: u64,
        subscription: u64,
        credit: u32,
    ) -> ManagedResult<()>;

    async fn grant_output(&mut self, subscription: u64, credit: u64) -> ManagedResult<()>;
    async fn unsubscribe_output(&mut self, subscription: u64) -> ManagedResult<()>;
    fn poll_output(&mut self, cx: &mut Context<'_>) -> Poll<ManagedResult<ManagedOutput>>;

    /// Read terminal geometry and optionally claim exclusive input on this connection.
    async fn attach_terminal(
        &mut self,
        key: RemoteEffectKey,
        control: bool,
    ) -> ManagedResult<PtySize>;
    async fn release_terminal(&mut self, key: RemoteEffectKey) -> ManagedResult<()>;

    /// Write to a live PTY. Returns the prefix accepted by the terminal.
    async fn write_stdin(&mut self, key: RemoteEffectKey, data: Bytes) -> ManagedResult<u32>;
    async fn resize(&mut self, key: RemoteEffectKey, size: PtySize) -> ManagedResult<()>;
}

trait ManagedEndpoint {
    async fn exchange(&mut self, request: RemoteRequest) -> ManagedResult<RemoteResponse>;
    fn poll_push(&mut self, cx: &mut Context<'_>) -> Poll<ManagedResult<ManagedOutput>>;

    async fn managed(&mut self, request: RemoteRequest) -> ManagedResult<ManagedStatus> {
        match self.exchange(request).await? {
            RemoteResponse::Managed(status) => Ok(status),
            _ => Err(ManagedExecError::UnexpectedResponse),
        }
    }

    async fn ack(&mut self, request: RemoteRequest) -> ManagedResult<()> {
        match self.exchange(request).await? {
            RemoteResponse::Ack => Ok(()),
            _ => Err(ManagedExecError::UnexpectedResponse),
        }
    }
}

impl<T: ManagedEndpoint> ManagedExecutor for T {
    async fn start(
        &mut self,
        key: RemoteEffectKey,
        launch: ManagedLaunch,
        approval: Bytes,
    ) -> ManagedResult<ManagedStatus> {
        self.managed(RemoteRequest::StartManaged {
            key,
            launch,
            approval,
        })
        .await
    }

    async fn attach(&mut self, key: RemoteEffectKey) -> ManagedResult<ManagedStatus> {
        self.managed(RemoteRequest::Attach { key }).await
    }

    async fn poll(&mut self, key: RemoteEffectKey) -> ManagedResult<ManagedStatus> {
        self.managed(RemoteRequest::Poll { key }).await
    }

    async fn reap(
        &mut self,
        key: RemoteEffectKey,
        process: ProcessIdentity,
    ) -> ManagedResult<ManagedStatus> {
        self.managed(RemoteRequest::Reap { key, process }).await
    }

    async fn read_output(
        &mut self,
        key: RemoteEffectKey,
        stream: OutputStream,
        offset: u64,
        max_bytes: u32,
    ) -> ManagedResult<OutputChunk> {
        match self
            .exchange(RemoteRequest::ReadOutput {
                key,
                stream,
                offset,
                max_bytes,
            })
            .await?
        {
            RemoteResponse::Output(chunk)
                if chunk.stream == stream
                    && chunk.offset == offset.max(chunk.base_offset)
                    && chunk.data.len() <= max_bytes as usize =>
            {
                Ok(chunk)
            }
            _ => Err(ManagedExecError::UnexpectedResponse),
        }
    }

    async fn subscribe_output(
        &mut self,
        key: RemoteEffectKey,
        stream: OutputStream,
        offset: u64,
        subscription: u64,
        credit: u32,
    ) -> ManagedResult<()> {
        self.ack(RemoteRequest::SubscribeOutput {
            key,
            stream,
            offset,
            subscription,
            credit,
        })
        .await
    }

    async fn grant_output(&mut self, subscription: u64, credit: u64) -> ManagedResult<()> {
        self.ack(RemoteRequest::GrantOutput {
            subscription,
            credit,
        })
        .await
    }

    async fn unsubscribe_output(&mut self, subscription: u64) -> ManagedResult<()> {
        self.ack(RemoteRequest::UnsubscribeOutput { subscription })
            .await
    }

    async fn attach_terminal(
        &mut self,
        key: RemoteEffectKey,
        control: bool,
    ) -> ManagedResult<PtySize> {
        match self
            .exchange(RemoteRequest::AttachTerminal { key, control })
            .await?
        {
            RemoteResponse::TerminalAttached(size) => Ok(size),
            _ => Err(SandboxError::Invalid("expected remote terminal geometry").into()),
        }
    }

    async fn release_terminal(&mut self, key: RemoteEffectKey) -> ManagedResult<()> {
        self.ack(RemoteRequest::ReleaseTerminal { key }).await
    }

    fn poll_output(&mut self, cx: &mut Context<'_>) -> Poll<ManagedResult<ManagedOutput>> {
        self.poll_push(cx)
    }

    async fn write_stdin(&mut self, key: RemoteEffectKey, data: Bytes) -> ManagedResult<u32> {
        let len = data.len();
        match self
            .exchange(RemoteRequest::WriteStdin { key, data })
            .await?
        {
            RemoteResponse::InputWritten(written) if written as usize <= len => Ok(written),
            _ => Err(ManagedExecError::UnexpectedResponse),
        }
    }

    async fn resize(&mut self, key: RemoteEffectKey, size: PtySize) -> ManagedResult<()> {
        self.ack(RemoteRequest::Resize { key, size }).await
    }
}

/// A local session bound by the host to a trusted clock and lease.
pub struct LocalExecClient<'a, E: ManagedProcessExecutor, A, J, C> {
    server: &'a mut ManagedExecServer<E, A, J>,
    connection: RemoteExecConnection,
    clock: C,
}

impl<'a, E: ManagedProcessExecutor, A, J, C> LocalExecClient<'a, E, A, J, C> {
    pub fn new(
        server: &'a mut ManagedExecServer<E, A, J>,
        session: AuthenticatedExecSession,
        clock: C,
    ) -> Self {
        Self {
            server,
            connection: RemoteExecConnection::new(session),
            clock,
        }
    }
}

impl<E, A, J, C> ManagedEndpoint for LocalExecClient<'_, E, A, J, C>
where
    E: ManagedProcessExecutor,
    A: StartAuthorization,
    J: ManagedExecJournal,
    C: Fn() -> u64,
{
    async fn exchange(&mut self, request: RemoteRequest) -> ManagedResult<RemoteResponse> {
        self.server
            .dispatch(&mut self.connection, request, (self.clock)())
            .await
            .map_err(ManagedExecError::Remote)
    }

    fn poll_push(&mut self, cx: &mut Context<'_>) -> Poll<ManagedResult<ManagedOutput>> {
        self.connection.poll_event(cx).map(Ok)
    }
}

/// An authenticated request/reply and push transport. Exchange receives the
/// matching response and demultiplexes intervening pushes. Polling consumes a
/// single push frame when the caller is ready to buffer it.
#[allow(async_fn_in_trait)]
pub trait RemoteExecTransport {
    async fn exchange(&mut self, request: Bytes) -> Result<Bytes>;
    fn poll_output(&mut self, cx: &mut Context<'_>) -> Poll<Result<Bytes>>;
}

/// Remote managed session. A replacement connection attaches with the
/// original effect key even after losing the response to StartManaged.
pub struct RemoteExecClient<T> {
    transport: T,
    last_request: u64,
}

impl<T> RemoteExecClient<T> {
    pub fn new(transport: T) -> Self {
        Self {
            transport,
            last_request: 0,
        }
    }

    #[cfg(all(test, feature = "local", any(target_os = "linux", target_os = "macos")))]
    pub(crate) fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }

    pub fn into_transport(self) -> T {
        self.transport
    }
}

impl<T: RemoteExecTransport> ManagedEndpoint for RemoteExecClient<T> {
    async fn exchange(&mut self, request: RemoteRequest) -> ManagedResult<RemoteResponse> {
        let id = self
            .last_request
            .checked_add(1)
            .ok_or(SandboxError::Overflow)?;
        self.last_request = id;
        let frame = RemoteFrame::Request { id, request }
            .encode()
            .map_err(|error| ManagedExecError::Remote(remote_error(error)))?;
        let reply = self.transport.exchange(frame).await?;
        match RemoteFrame::decode(reply)? {
            RemoteFrame::Response {
                id: received,
                response,
            } if received == id => match response {
                RemoteResponse::Error(error) => Err(ManagedExecError::Remote(error)),
                response => Ok(response),
            },
            _ => Err(ManagedExecError::UnexpectedResponse),
        }
    }

    fn poll_push(&mut self, cx: &mut Context<'_>) -> Poll<ManagedResult<ManagedOutput>> {
        self.transport
            .poll_output(cx)
            .map(|bytes| match RemoteFrame::decode(bytes?)? {
                RemoteFrame::Push {
                    subscription,
                    event,
                } => Ok(ManagedOutput {
                    subscription,
                    event,
                }),
                _ => Err(ManagedExecError::UnexpectedResponse),
            })
    }
}
