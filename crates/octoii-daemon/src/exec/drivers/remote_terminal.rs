//! An exact terminal attachment backed by one signed peer connection.

use std::{cell::Cell, rc::Rc, time::Duration};

use bytes::Bytes;
use octoii_exec_proto::frame::{OutputChunk, OutputStream, RemoteRequest, RemoteResponse};
use octoii_sandbox::validate_terminal_line;
use octoii_term::vt::Vt;
use tokio::sync::Mutex;
use {
    octoii_core::{
        CallerPrincipal, DriverKind, GateError, HostId, Operation, ProcInstance, PtyRead, PtySize,
        SendReceipt, SessionId, TerminalAttachment, TerminalAttachmentId, TerminalFrame,
        TerminalKey, TerminalLine, TerminalMetadata, TerminalRole,
    },
    octoii_protocol::syscall::SyscallReply,
};

use super::{remote_origin::exchange_reply, terminal};
use crate::exec::ExecContext;

use crate::{
    exec::{ProcManager, Result, host_error},
    peer_mesh::protocol::OriginFence,
    peer_mesh::transport::{ExecConnection, ExecEndpoint},
};

const READ_CHUNK: u32 = 8 * 1024;
const INPUT_CHUNK: usize = 8 * 1024;
const REPLAY_LIMIT: u64 = 64 * 1024;
const OUTPUT_CHECK: Duration = Duration::from_millis(100);

pub(crate) struct RemoteAttached {
    pub(crate) reply: TerminalAttachment,
    link: Rc<RemoteTerminal>,
    vt: Vt,
    metadata: TerminalMetadata,
}

pub(crate) struct RemoteTerminal {
    principal: CallerPrincipal,
    operation: Operation,
    identity: AttachmentIdentity,
    resync: Cell<bool>,
    endpoint: ExecEndpoint,
    peer: Mutex<Option<Peer>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct AttachmentIdentity {
    target: ProcInstance,
    session: SessionId,
    executor: HostId,
    attachment_id: TerminalAttachmentId,
    attachment_gen: u64,
    owner_epoch: Option<u64>,
}

struct Peer {
    connection: ExecConnection,
    fence: OriginFence,
    next_request: u64,
}

impl Peer {
    async fn exchange(
        &mut self,
        endpoint: &ExecEndpoint,
        request: RemoteRequest,
    ) -> Result<RemoteResponse> {
        let id = self.next_request;
        self.next_request = id.checked_add(1).ok_or(GateError::StaleInstance)?;
        exchange_reply(endpoint, &mut self.connection, self.fence, id, request).await
    }

    async fn output(
        &mut self,
        endpoint: &ExecEndpoint,
        offset: u64,
        max_bytes: u32,
    ) -> Result<OutputChunk> {
        let key = self
            .fence
            .target
            .effect_key(self.fence.authority.lease_epoch);
        match self
            .exchange(
                endpoint,
                RemoteRequest::ReadOutput {
                    key,
                    stream: OutputStream::Terminal,
                    offset,
                    max_bytes,
                },
            )
            .await?
        {
            RemoteResponse::Output(chunk) if chunk.stream == OutputStream::Terminal => Ok(chunk),
            _ => Err(host_error("invalid peer terminal output")),
        }
    }

    async fn replay(&mut self, endpoint: &ExecEndpoint) -> Result<Vec<u8>> {
        // A VT projection requires the complete raw prefix. The bounded spool
        // cannot reconstruct any bytes evicted before the attachment_id connected.
        let first = self.output(endpoint, 0, READ_CHUNK).await?;
        let end = first.total_bytes;
        if !contiguous(&first, 0) || end > REPLAY_LIMIT {
            return Err(history_gap());
        }
        let mut bytes = first.data.to_vec();
        while (bytes.len() as u64) < end {
            let offset = bytes.len() as u64;
            let left = u32::try_from(end - offset).map_err(host_error)?;
            let chunk = self.output(endpoint, offset, READ_CHUNK.min(left)).await?;
            if !contiguous(&chunk, offset) || chunk.data.is_empty() {
                return Err(history_gap());
            }
            bytes.extend_from_slice(&chunk.data);
        }
        Ok(bytes)
    }

    async fn attach(
        &mut self,
        endpoint: &ExecEndpoint,
        control: bool,
    ) -> Result<(PtySize, Vt, Vec<u8>)> {
        let key = self
            .fence
            .target
            .effect_key(self.fence.authority.lease_epoch);
        let size = match self
            .exchange(endpoint, RemoteRequest::AttachTerminal { key, control })
            .await?
        {
            RemoteResponse::TerminalAttached(size) => PtySize {
                rows: size.rows,
                cols: size.cols,
            },
            _ => return Err(host_error("invalid peer terminal attach reply")),
        };
        let raw = self.replay(endpoint).await?;
        let (vt, ansi) = project(&raw, size)?;
        Ok((size, vt, ansi))
    }
}

fn project(raw: &[u8], size: PtySize) -> Result<(Vt, Vec<u8>)> {
    let mut vt = Vt::try_new(octoii_term::PtySize {
        rows: size.rows,
        cols: size.cols,
    })
    .map_err(host_error)?;
    let update = vt.feed(raw);
    if !vt.is_continuous() {
        return Err(history_gap());
    }
    let ansi = vt
        .try_snapshot()
        .map_err(host_error)?
        .map_or(update.filtered, |snapshot| snapshot.ansi);
    Ok((vt, ansi))
}

fn contiguous(chunk: &OutputChunk, expected: u64) -> bool {
    chunk.base_offset <= expected && chunk.offset == expected
}

fn history_gap() -> crate::error::DaemonError {
    GateError::Unsupported("remote terminal history is incomplete".into()).into()
}

impl RemoteTerminal {
    fn authorize(&self, runtime: &ProcManager) -> Result<()> {
        let state = runtime.state.clone();
        let id = self.identity;
        state
            .kernel
            .authorize(&self.principal, self.operation, runtime.now())?;
        let record = state.kernel.proc(id.target)?;
        if record.session_id != id.session
            || record.host != id.executor
            || record.driver != DriverKind::RemoteTerminal
            || !state
                .remote_terminals
                .get(&(id.target, id.attachment_id.0))
                .and_then(|link| link.upgrade())
                .is_some_and(|link| std::ptr::eq(self, link.as_ref()))
        {
            return Err(GateError::StaleInstance.into());
        }
        Ok(())
    }

    async fn with_peer<T>(
        &self,
        runtime: &ProcManager,
        request: impl AsyncFnOnce(&mut Peer) -> Result<T>,
    ) -> Result<T> {
        let mut guard = self.peer.lock().await;
        let result = async {
            if self.resync.get() {
                return Err(GateError::StaleInstance.into());
            }
            let peer = guard.as_mut().ok_or(GateError::StaleInstance)?;
            self.authorize(runtime)?;
            let now = runtime.now();
            if now.saturating_add(2_000) >= peer.fence.expires_ms {
                let mut state = ExecContext::clone(&runtime.state);
                let renewed = state.remote_fence(self.identity.target, now).await?;
                if renewed.authority != peer.fence.authority || renewed.target != peer.fence.target
                {
                    return Err(GateError::StaleInstance.into());
                }
                peer.fence = renewed;
                self.authorize(runtime)?;
            }
            let reply = request(peer).await?;
            self.authorize(runtime)?;
            Ok(reply)
        }
        .await;
        if result.is_err() {
            drop(guard.take());
        }
        result
    }

    async fn close(&self) {
        self.resync.set(true);
        let Some(mut peer) = self.peer.lock().await.take() else {
            return;
        };
        if self.identity.owner_epoch.is_some() {
            let key = peer
                .fence
                .target
                .effect_key(peer.fence.authority.lease_epoch);
            let _ = tokio::time::timeout(
                Duration::from_millis(250),
                peer.exchange(&self.endpoint, RemoteRequest::ReleaseTerminal { key }),
            )
            .await;
        }
        // Dropping the authenticated peer stream releases ownership even if the
        // release reply was lost. It never reaps the managed child.
    }

    pub(crate) async fn keys(
        &self,
        runtime: &ProcManager,
        keys: Vec<TerminalKey>,
    ) -> Result<SendReceipt> {
        self.with_peer(runtime, async |peer| {
            let key = peer
                .fence
                .target
                .effect_key(peer.fence.authority.lease_epoch);
            for input in keys {
                let bytes = match input {
                    TerminalKey::Bytes(bytes) => Bytes::from(bytes),
                    TerminalKey::Enter => Bytes::from_static(b"\r"),
                    TerminalKey::Escape => Bytes::from_static(b"\x1b"),
                    TerminalKey::Backspace => Bytes::from_static(b"\x7f"),
                };
                let mut offset = 0;
                while offset < bytes.len() {
                    if self.resync.get() {
                        return Err(GateError::StaleInstance.into());
                    }
                    let end = bytes.len().min(offset + INPUT_CHUNK);
                    match peer
                        .exchange(
                            &self.endpoint,
                            RemoteRequest::WriteStdin {
                                key,
                                data: bytes.slice(offset..end),
                            },
                        )
                        .await?
                    {
                        RemoteResponse::InputWritten(count)
                            if count > 0 && (count as usize) <= end - offset =>
                        {
                            offset += count as usize;
                        }
                        _ => return Err(host_error("remote terminal did not accept input")),
                    }
                }
            }
            Ok(SendReceipt::Written)
        })
        .await
    }

    pub(crate) async fn resize(&self, runtime: &ProcManager, size: PtySize) -> Result<()> {
        if !size.is_valid() {
            return Err(GateError::InvalidRequest("invalid terminal dimensions".into()).into());
        }
        self.with_peer(runtime, async |peer| {
            let key = peer
                .fence
                .target
                .effect_key(peer.fence.authority.lease_epoch);
            let size = octoii_sandbox::PtySize {
                rows: size.rows,
                cols: size.cols,
            };
            match peer
                .exchange(&self.endpoint, RemoteRequest::Resize { key, size })
                .await?
            {
                RemoteResponse::Ack => {
                    self.resync.set(true);
                    Ok(())
                }
                _ => Err(host_error("invalid peer terminal resize reply")),
            }
        })
        .await
    }
}

impl RemoteAttached {
    pub(crate) async fn next(&mut self, runtime: &ProcManager) -> Result<Option<TerminalFrame>> {
        loop {
            if self.link.resync.get() {
                return Ok(Some(TerminalFrame::ResyncRequired));
            }
            self.link.authorize(runtime)?;
            let metadata = terminal::parsed_metadata(self.vt.meta().clone());
            if metadata != self.metadata {
                self.metadata = metadata.clone();
                return Ok(Some(TerminalFrame::Metadata(metadata)));
            }
            let offset = self.vt.raw_offset();
            let chunk = self
                .link
                .with_peer(runtime, async |peer| {
                    peer.output(&self.link.endpoint, offset, READ_CHUNK).await
                })
                .await;
            if self.link.resync.get() {
                return Ok(Some(TerminalFrame::ResyncRequired));
            }
            let chunk = chunk?;
            if !contiguous(&chunk, offset) {
                self.link.resync.set(true);
                return Ok(Some(TerminalFrame::ResyncRequired));
            }
            if !chunk.data.is_empty() {
                let update = self.vt.feed(&chunk.data);
                if !self.vt.is_continuous() {
                    self.link.resync.set(true);
                    return Ok(Some(TerminalFrame::ResyncRequired));
                }
                if !update.filtered.is_empty() {
                    return Ok(Some(TerminalFrame::Data {
                        stream_offset: update.stream_offset,
                        bytes: update.filtered,
                    }));
                }
                continue;
            }
            if chunk.eof {
                return Ok(None);
            }
            tokio::time::sleep(OUTPUT_CHECK).await;
        }
    }

    pub(crate) async fn detach(&self, runtime: &ProcManager) {
        self.link.resync.set(true);
        let id = self.link.identity;
        runtime
            .state
            .clone()
            .remote_terminals
            .remove(&(id.target, id.attachment_id.0));
        self.link.close().await;
    }
}

impl ProcManager {
    pub(crate) async fn send_remote_terminal_line(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        text: &str,
    ) -> Result<SendReceipt> {
        let line = terminal_line(text);
        let fence = {
            let mut state = ExecContext::clone(&self.state);
            state
                .kernel
                .authorize(principal, Operation::SendProc(target), self.now())?;
            if state.kernel.proc(target)?.driver != DriverKind::RemoteTerminal {
                return Err(GateError::Unsupported(
                    "remote stdin requires a managed terminal".into(),
                )
                .into());
            }
            validate_terminal_line(line.as_bytes())
                .map_err(|error| GateError::InvalidRequest(error.to_string()))?;
            state.remote_fence(target, self.now()).await?
        };
        let line = Bytes::copy_from_slice(line.as_bytes());
        let endpoint = self
            .exec_endpoint()
            .ok_or_else(|| host_error("remote exec endpoint is unavailable"))?;
        let connection = endpoint
            .dial(fence.target.executor)
            .await
            .map_err(host_error)?;
        self.state
            .clone()
            .kernel
            .authorize(principal, Operation::SendProc(target), self.now())?;
        let mut peer = Peer {
            connection,
            fence,
            next_request: 1,
        };
        let key = fence.target.effect_key(fence.authority.lease_epoch);
        match peer
            .exchange(endpoint, RemoteRequest::InjectTerminalLine { key, line })
            .await?
        {
            RemoteResponse::Ack => Ok(SendReceipt::Written),
            _ => Err(host_error("invalid remote terminal line reply")),
        }
    }

    pub(crate) async fn attach_remote_terminal(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        role: TerminalRole,
    ) -> Result<Option<RemoteAttached>> {
        let (identity, operation, fence) = {
            let mut state = ExecContext::clone(&self.state);
            let record = state.kernel.proc(target)?;
            if record.driver != DriverKind::RemoteTerminal {
                return Ok(None);
            }
            let control = role == TerminalRole::Controller;
            let operation = if control {
                Operation::ControlProc(target)
            } else {
                Operation::ReadProc(target)
            };
            state.kernel.authorize(principal, operation, self.now())?;
            let fence = state.remote_fence(target, self.now()).await?;
            let identity = AttachmentIdentity {
                target,
                session: record.session_id,
                executor: record.host,
                attachment_id: state.allocate_attachment()?,
                attachment_gen: rand::random::<u64>() | 1,
                owner_epoch: control.then(|| rand::random::<u64>() | 1),
            };
            (identity, operation, fence)
        };
        let endpoint = self
            .exec_endpoint()
            .cloned()
            .ok_or_else(|| host_error("remote exec endpoint is unavailable"))?;
        let connection = endpoint
            .dial(fence.target.executor)
            .await
            .map_err(host_error)?;
        let mut peer = Peer {
            connection,
            fence,
            next_request: 1,
        };
        let (size, vt, ansi) = peer
            .attach(&endpoint, identity.owner_epoch.is_some())
            .await?;
        let link = Rc::new(RemoteTerminal {
            principal: principal.clone(),
            operation,
            identity,
            resync: Cell::new(false),
            endpoint,
            peer: Mutex::new(Some(peer)),
        });
        let state = self.state.clone();
        state.kernel.authorize(principal, operation, self.now())?;
        let record = state.kernel.proc(target)?;
        if record.session_id != identity.session
            || record.host != identity.executor
            || record.driver != DriverKind::RemoteTerminal
        {
            return Err(GateError::StaleInstance.into());
        }
        state.remote_terminals.insert(
            (identity.target, identity.attachment_id.0),
            Rc::downgrade(&link),
        );
        Ok(Some(RemoteAttached {
            reply: TerminalAttachment {
                target: identity.target,
                session: identity.session,
                attachment_id: identity.attachment_id,
                attachment_gen: identity.attachment_gen,
                owner_epoch: identity.owner_epoch,
                size,
                stream_offset: vt.stream_offset(),
                ansi,
            },
            link,
            vt,
            metadata: TerminalMetadata::default(),
        }))
    }

    pub(crate) async fn read_remote_terminal(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        since: Option<u64>,
        history_lines: usize,
    ) -> Result<SyscallReply> {
        let fence = {
            let mut state = ExecContext::clone(&self.state);
            state
                .kernel
                .authorize(principal, Operation::ReadProc(target), self.now())?;
            if state.kernel.proc(target)?.driver != DriverKind::RemoteTerminal {
                return Err(GateError::Unauthorized.into());
            }
            state.remote_fence(target, self.now()).await?
        };
        let endpoint = self
            .exec_endpoint()
            .ok_or_else(|| host_error("remote exec endpoint is unavailable"))?;
        let connection = endpoint
            .dial(fence.target.executor)
            .await
            .map_err(host_error)?;
        let mut peer = Peer {
            connection,
            fence,
            next_request: 1,
        };
        let (_, vt, _) = peer.attach(endpoint, false).await?;
        self.state
            .clone()
            .kernel
            .authorize(principal, Operation::ReadProc(target), self.now())?;
        let screen = terminal::screen(vt.read_screen(history_lines.min(512)));
        let history = vt.fetch_scrollback(u64::MAX, 512);
        let scrollback_gap = history
            .lines
            .first()
            .is_some_and(|first| since.is_some_and(|seq| first.line > seq));
        let fragments = history
            .lines
            .into_iter()
            .filter_map(|line| {
                let seq = line.line.saturating_add(1);
                since
                    .is_some_and(|cursor| seq > cursor)
                    .then_some(TerminalLine {
                        seq,
                        text: line.text,
                    })
            })
            .collect();
        Ok(SyscallReply::Terminal(PtyRead {
            screen,
            metadata: terminal::parsed_metadata(vt.meta().clone()),
            fragments,
            scrollback_gap,
        }))
    }

    pub(crate) async fn remote_terminal_control(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        session: SessionId,
        attachment_id: TerminalAttachmentId,
        attachment_gen: u64,
        owner_epoch: u64,
    ) -> Result<Option<Rc<RemoteTerminal>>> {
        let state = self.state.clone();
        if !state
            .kernel
            .proc(target)
            .is_ok_and(|record| record.driver == DriverKind::RemoteTerminal)
        {
            return Ok(None);
        }
        state
            .kernel
            .authorize(principal, Operation::ControlProc(target), self.now())?;
        let terminal = state
            .remote_terminals
            .get(&(target, attachment_id.0))
            .and_then(|link| link.upgrade())
            .filter(|link| {
                &link.principal == principal
                    && link.identity.session == session
                    && link.identity.attachment_gen == attachment_gen
                    && link.identity.owner_epoch == Some(owner_epoch)
                    && !link.resync.get()
            })
            .ok_or(GateError::Unauthorized)?;
        Ok(Some(terminal))
    }

    pub(crate) async fn detach_remote_terminal(
        &self,
        principal: &CallerPrincipal,
        target: ProcInstance,
        session: SessionId,
        attachment_id: TerminalAttachmentId,
        attachment_gen: u64,
    ) -> Result<bool> {
        let terminal = {
            let state = self.state.clone();
            if !state
                .kernel
                .proc(target)
                .is_ok_and(|proc| proc.driver == DriverKind::RemoteTerminal)
            {
                return Ok(false);
            }
            let key = (target, attachment_id.0);
            let link = state
                .remote_terminals
                .get(&key)
                .and_then(|link| link.upgrade())
                .filter(|link| {
                    &link.principal == principal
                        && link.identity.session == session
                        && link.identity.attachment_gen == attachment_gen
                })
                .ok_or(GateError::Unauthorized)?;
            state.remote_terminals.remove(&key);
            link
        };
        terminal.close().await;
        Ok(true)
    }
}

fn terminal_line(text: &str) -> &str {
    text.strip_suffix("\r\n")
        .or_else(|| text.strip_suffix('\n'))
        .unwrap_or(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_projection_discards_clipboard_and_query_bytes() {
        let raw = b"ready\x1b]52;c;c2VjcmV0\x07\x1b[6n";
        let (mut vt, ansi) = project(raw, PtySize { rows: 24, cols: 80 }).unwrap();
        assert!(ansi.windows(5).any(|part| part == b"ready"));
        assert!(!ansi.windows(4).any(|part| part == b"\x1b]52"));
        assert!(!ansi.windows(4).any(|part| part == b"\x1b[6n"));
        assert_eq!(vt.raw_offset(), raw.len() as u64);
        assert_eq!(vt.stream_offset(), 5);
        assert!(vt.feed(b"\x1b]52;c;").filtered.is_empty());
        let update = vt.feed(b"bm90LWNsaXBib2FyZA==\x07next");
        assert_eq!(update.stream_offset, 5);
        assert_eq!(update.filtered, b"next");
        assert_eq!(vt.stream_offset(), 9);
        assert!(vt.raw_offset() > vt.stream_offset());
    }

    #[test]
    fn evicted_raw_output_is_never_projected_as_a_screen() {
        let chunk = OutputChunk {
            stream: OutputStream::Terminal,
            offset: 8,
            base_offset: 8,
            next_offset: 10,
            total_bytes: 10,
            eof: false,
            data: Bytes::from_static(b"ok"),
        };
        assert!(!contiguous(&chunk, 0));
        assert!(contiguous(&chunk, 8));
    }
}
