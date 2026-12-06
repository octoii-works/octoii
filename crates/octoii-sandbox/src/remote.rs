//! Sans-I/O frames for approved, fenced remote execution.
//!
//! # Version 3 wire format
//!
//! All integers are little-endian. The eight-byte header is `"RE" | version:u8
//! (3) | kind:u8 | body_len:u32`. The body is `request_id:u64 | opcode:u8 |
//! fields`. Kind `1` is a request and kind `2` is a response. A response echoes
//! the request ID. The session using this codec authenticates peers and matches
//! responses to requests. Kind `3` pushes output using a subscription ID in
//! place of the request ID.
//!
//! Byte strings have a `u32` byte length followed by their contents. Text uses
//! UTF-8. Paths preserve raw OS string bytes on Unix. Other platforms require
//! UTF-8 paths. Lists have a `u32` entry count followed by their entries. An
//! option has a `u8` tag of `0` for absent or `1` for present, followed by the
//! value when present. Frames including their header are at most
//! [`MAX_REMOTE_FRAME_LEN`] bytes. Each list, including the environment, has at
//! most [`MAX_REMOTE_ITEMS`] entries.
//!
//! | Record | Fields in order |
//! | --- | --- |
//! | Command | program path, list of argument strings, list of environment entries (key text, value text), optional working directory path |
//! | Launch | mode tag (`u8`), PTY rows and columns (each `u16`, PTY mode only), command |
//! | Process | pid (`u32`), start time (`u64`) |
//! | Exit | optional code (`i32`), optional signal (`i32`) |
//!
//! Environment keys must be in strictly increasing UTF-8 byte order. Other
//! lists retain their given order.
//!
//! | Request opcode | Fields in order | Successful response |
//! | --- | --- | --- |
//! | 15 StartManaged | effect key, launch, approval byte string | Managed |
//! | 16 Attach | effect key | Managed |
//! | 17 Poll | effect key | Managed |
//! | 18 Reap | effect key, process | Managed |
//! | 19 ReadOutput | effect key, stream, offset (`u64`), max bytes (`u32`) | Output |
//! | 20 SubscribeOutput | effect key, stream, offset (`u64`), subscription ID (`u64`), initial credit (`u32`) | Ack |
//! | 21 GrantOutput | subscription ID (`u64`), cumulative credit (`u64`) | Ack |
//! | 22 UnsubscribeOutput | subscription ID (`u64`) | Ack |
//! | 23 WriteStdin | effect key, input byte string | InputWritten |
//! | 24 Resize | effect key, PTY rows and columns (each `u16`) | Ack |
//!
//! | Response opcode | Fields in order |
//! | --- | --- |
//! | 9 Error | error tag (`u8`), error fields |
//! | 11 Managed | managed state, stdout, stderr, and terminal watermarks (each `u64`) |
//! | 12 Output | output chunk |
//! | 13 Ack | empty |
//! | 14 InputWritten | accepted bytes (`u32`) |
//!
//! Launch mode is `0` for pipes or `1` for PTY. Dimensions are positive.
//! Input is bounded by [`MAX_STDIN_CHUNK_BYTES`]. A stdin write may accept
//! only a prefix. The output stream tag is `0` for stdout, `1` for stderr,
//! or `2` for the combined terminal stream. An output chunk
//! contains stream, offset, next offset, base offset, total bytes (each offset
//! and total is a `u64`), EOF (`u8`, 0 or 1), then a byte string. A requested
//! offset below base is advanced to base. Eof means this chunk reaches the end
//! of a closed producer. Push opcode `1` carries an output chunk and opcode
//! `2` carries a terminal error. Each subscription consumes credit by bytes
//! delivered. Granting credit names the cumulative allowance for that
//! subscription. Window expiry does not consume credit. A completion with
//! no data can be delivered at zero credit.
//!
//! An effect key is the scope, effect ID, and idempotency key (16 bytes each),
//! followed by a fencing epoch (`u64`). Managed state is tagged `0` for an
//! interrupted start with no recovered process, `1` for running (process),
//! `2` for exited (process, exit), `3` for reaped (process), `4` for a
//! trusted recovered orphan (process), and `5` for an abandoned launch
//! confirmed stopped by the host. A managed server receives the authenticated
//! session scope and current epoch from its host. Execution starts require
//! approval bound to the full launch and effect key.
//!
//! Error tags are `1` for I/O (optional `i32` OS code, message text), `2` for
//! denied (path), `3` for invalid (message text), `4` for unsupported (message
//! text), `5` for process changed, and `6` for overflow. An I/O code is a
//! diagnostic from the sender's OS. Managed tags are `7` unauthorized, `8`
//! fenced (current epoch as `u64`), `9` identity conflict, `10` unknown
//! effect, and `11` capacity.
//! Unknown tags, invalid lengths, and trailing body bytes are errors.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use bytes::{Buf, Bytes};

use crate::{CommandSpec, ProcessExit, ProcessIdentity, PtySize, Result, SandboxError};

mod dispatch_log;
pub use dispatch_log::DispatchLog;
mod managed;
mod output;
pub use managed::{
    AuthenticatedExecSession, LocalManagedExecutor, ManagedExecConfig, ManagedExecError,
    ManagedExecJournal, ManagedExecRecord, ManagedExecServer, ManagedExecutor, ManagedOutput,
    ManagedResult, RemoteExecClient, RemoteExecConnection, RemoteExecTransport, StartAuthorization,
    VolatileExecJournal,
};
pub use output::ProcessOutput;

const MAGIC: [u8; 2] = *b"RE";
const VERSION: u8 = 3;
const REQUEST: u8 = 1;
const RESPONSE: u8 = 2;
const PUSH: u8 = 3;
const HEADER_LEN: usize = 8;
const MIN_BODY_LEN: usize = 9;

/// Maximum encoded frame size, including the header.
pub const MAX_REMOTE_FRAME_LEN: usize = 16 * 1024 * 1024;
/// Maximum number of entries in one encoded list.
pub const MAX_REMOTE_ITEMS: usize = 16_384;

/// Maximum size of a managed-start authorization envelope.
pub const MAX_APPROVAL_LEN: usize = 1024;
pub const MAX_EXEC_CONTEXT_BYTES: usize = 1024 * 1024;
/// Maximum data bytes in one output frame.
pub const MAX_OUTPUT_CHUNK_BYTES: u32 = 64 * 1024;
/// Maximum input data bytes in one PTY write.
pub const MAX_STDIN_CHUNK_BYTES: u32 = 64 * 1024;
/// Maximum outstanding output data bytes granted to a subscription.
pub const MAX_OUTPUT_CREDIT: u32 = 4 * 1024 * 1024;

/// Stable identity of a managed effect within one authenticated scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct RemoteEffectKey {
    pub scope_id: [u8; 16],
    pub effect_id: [u8; 16],
    pub idempotency_key: [u8; 16],
    pub fencing_epoch: u64,
}

/// Output and input contract for a managed command.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchMode {
    Pipes,
    Pty(PtySize),
}

/// The complete operation bound into a managed launch approval.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedLaunch {
    pub command: CommandSpec,
    pub mode: LaunchMode,
    pub context: Bytes,
}

impl ManagedLaunch {
    pub fn pipes(command: CommandSpec) -> Self {
        Self {
            command,
            mode: LaunchMode::Pipes,
            context: Bytes::new(),
        }
    }

    pub fn pty(command: CommandSpec, size: PtySize) -> Self {
        Self {
            command,
            mode: LaunchMode::Pty(size),
            context: Bytes::new(),
        }
    }
}

/// Last verified state of a managed effect. Terminal states are retained for retries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ManagedStatus {
    pub state: ManagedState,
    pub output: OutputWatermarks,
}

/// Process lifecycle state persisted independently of the transport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManagedState {
    /// The durable launch reservation exists but its process is unknown.
    Interrupted,
    Running(ProcessIdentity),
    Exited {
        process: ProcessIdentity,
        exit: ProcessExit,
    },
    Reaped(ProcessIdentity),
    Orphaned(ProcessIdentity),
    /// The trusted host confirmed that the interrupted launch left no process.
    Abandoned,
}

impl ManagedState {
    fn process(self) -> Option<ProcessIdentity> {
        match self {
            Self::Running(process)
            | Self::Exited { process, .. }
            | Self::Reaped(process)
            | Self::Orphaned(process) => Some(process),
            Self::Interrupted | Self::Abandoned => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OutputWatermarks {
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub terminal_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputStream {
    Stdout,
    Stderr,
    Terminal,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputChunk {
    pub stream: OutputStream,
    /// Actual start of data, at least `base_offset`.
    pub offset: u64,
    pub next_offset: u64,
    pub base_offset: u64,
    pub total_bytes: u64,
    pub eof: bool,
    pub data: Bytes,
}

impl OutputChunk {
    fn validate(&self) -> Result<()> {
        if self.data.len() > MAX_OUTPUT_CHUNK_BYTES as usize {
            return Err(SandboxError::Overflow);
        }
        if self.offset < self.base_offset
            || self.next_offset > self.total_bytes
            || self.next_offset.checked_sub(self.offset) != Some(self.data.len() as u64)
            || (self.eof && self.next_offset != self.total_bytes)
        {
            return Err(SandboxError::Invalid("incoherent output chunk"));
        }
        Ok(())
    }
}

/// Canonical digest for signing the effect key and the complete managed launch.
pub fn managed_action_digest(key: &RemoteEffectKey, launch: &ManagedLaunch) -> Result<[u8; 32]> {
    start_action_digest(key, launch, 0)
}

// Validate the frame size when dispatching a typed start directly.
pub(crate) fn start_action_digest(
    key: &RemoteEffectKey,
    launch: &ManagedLaunch,
    approval_len: usize,
) -> Result<[u8; 32]> {
    if let LaunchMode::Pty(size) = launch.mode {
        validate_pty_size(size)?;
    }
    let mut out = Encoder(Vec::new());
    out.effect_key(key)?;
    out.launch(launch)?;
    let frame_overhead = HEADER_LEN + MIN_BODY_LEN + size_of::<u32>();
    if approval_len > MAX_APPROVAL_LEN
        || out.0.len() + frame_overhead + approval_len > MAX_REMOTE_FRAME_LEN
    {
        return Err(SandboxError::Overflow);
    }
    Ok(blake3::derive_key(
        "siphon/v2/remote-exec/managed-start",
        &out.0,
    ))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteFrame {
    Request {
        id: u64,
        request: RemoteRequest,
    },
    Response {
        id: u64,
        response: RemoteResponse,
    },
    Push {
        subscription: u64,
        event: RemoteOutputEvent,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteOutputEvent {
    Chunk(OutputChunk),
    Error(RemoteError),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteRequest {
    StartManaged {
        key: RemoteEffectKey,
        launch: ManagedLaunch,
        approval: Bytes,
    },
    Attach {
        key: RemoteEffectKey,
    },
    Poll {
        key: RemoteEffectKey,
    },
    Reap {
        key: RemoteEffectKey,
        process: ProcessIdentity,
    },
    ReadOutput {
        key: RemoteEffectKey,
        stream: OutputStream,
        offset: u64,
        max_bytes: u32,
    },
    SubscribeOutput {
        key: RemoteEffectKey,
        stream: OutputStream,
        offset: u64,
        subscription: u64,
        credit: u32,
    },
    GrantOutput {
        subscription: u64,
        credit: u64,
    },
    UnsubscribeOutput {
        subscription: u64,
    },
    WriteStdin {
        key: RemoteEffectKey,
        data: Bytes,
    },
    Resize {
        key: RemoteEffectKey,
        size: PtySize,
    },
    AttachTerminal {
        key: RemoteEffectKey,
        control: bool,
    },
    ReleaseTerminal {
        key: RemoteEffectKey,
    },
    InjectTerminalLine {
        key: RemoteEffectKey,
        line: Bytes,
    },
    Stop {
        key: RemoteEffectKey,
        action_digest: [u8; 32],
    },
    ReadWorktreeDiff {
        key: RemoteEffectKey,
        action_digest: [u8; 32],
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteResponse {
    Error(RemoteError),
    Managed(ManagedStatus),
    Output(OutputChunk),
    Ack,
    InputWritten(u32),
    TerminalAttached(PtySize),
    WorktreeDiff(Bytes),
}

/// A failure reported by the remote executor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteError {
    Io {
        raw_os_error: Option<i32>,
        message: String,
    },
    Denied(PathBuf),
    Invalid(String),
    Unsupported(String),
    ProcessChanged,
    Overflow,
    Unauthorized,
    Fenced {
        current_epoch: u64,
    },
    IdentityConflict,
    UnknownEffect,
    Capacity,
}

impl From<&SandboxError> for RemoteError {
    fn from(error: &SandboxError) -> Self {
        match error {
            SandboxError::Io(error) => Self::Io {
                raw_os_error: error.raw_os_error(),
                message: error.to_string(),
            },
            SandboxError::Denied(path) => Self::Denied(path.clone()),
            SandboxError::Invalid(message) => Self::Invalid((*message).into()),
            SandboxError::Unsupported(message) => Self::Unsupported((*message).into()),
            SandboxError::ProcessChanged => Self::ProcessChanged,
            SandboxError::Overflow => Self::Overflow,
        }
    }
}

impl RemoteFrame {
    /// Encode one complete frame, including its versioned header.
    pub fn encode(&self) -> Result<Bytes> {
        let (kind, id) = match self {
            Self::Request { id, .. } => (REQUEST, id),
            Self::Response { id, .. } => (RESPONSE, id),
            Self::Push { subscription, .. } => (PUSH, subscription),
        };
        let mut out = Encoder(vec![MAGIC[0], MAGIC[1], VERSION, kind, 0, 0, 0, 0]);
        out.fixed(&id.to_le_bytes())?;
        let opcode_offset = out.0.len();
        out.byte(0)?;
        let opcode = match self {
            Self::Request { request, .. } => request.encode(&mut out)?,
            Self::Response { response, .. } => response.encode(&mut out)?,
            Self::Push {
                event: RemoteOutputEvent::Chunk(chunk),
                ..
            } => {
                out.output_chunk(chunk)?;
                1
            }
            Self::Push {
                event: RemoteOutputEvent::Error(error),
                ..
            } => {
                error.encode(&mut out)?;
                2
            }
        };
        let len = (out.0.len() - HEADER_LEN) as u32;
        out.0[4..HEADER_LEN].copy_from_slice(&len.to_le_bytes());
        out.0[opcode_offset] = opcode;
        Ok(out.0.into())
    }

    /// Decode exactly one complete frame.
    pub fn decode(mut bytes: Bytes) -> Result<Self> {
        let frame = Self::decode_prefix(&mut bytes)?
            .ok_or(SandboxError::Invalid("truncated remote frame"))?;
        if !bytes.is_empty() {
            return Err(SandboxError::Invalid("trailing remote frame bytes"));
        }
        Ok(frame)
    }

    /// Consume one complete frame from a byte stream. Incomplete and malformed
    /// input leave the buffer untouched.
    pub fn decode_prefix(bytes: &mut Bytes) -> Result<Option<Self>> {
        let Some(&[magic_a, magic_b, version, kind, len @ ..]) = bytes.first_chunk::<HEADER_LEN>()
        else {
            return Ok(None);
        };
        if [magic_a, magic_b] != MAGIC || version != VERSION {
            return Err(SandboxError::Invalid(
                "unknown remote frame magic or version",
            ));
        }
        if !matches!(kind, REQUEST | RESPONSE | PUSH) {
            return Err(SandboxError::Invalid("unknown remote frame kind"));
        }
        let len = u32::from_le_bytes(len) as usize;
        if len > MAX_REMOTE_FRAME_LEN - HEADER_LEN {
            return Err(SandboxError::Overflow);
        }
        if len < MIN_BODY_LEN {
            return Err(SandboxError::Invalid("short remote frame body"));
        }
        let end = HEADER_LEN + len;
        if bytes.len() < end {
            return Ok(None);
        }
        let mut body = Decoder(bytes.slice(HEADER_LEN..end));
        let id = u64::from_le_bytes(body.array()?);
        let frame = match kind {
            REQUEST => Self::Request {
                id,
                request: RemoteRequest::decode(&mut body)?,
            },
            RESPONSE => Self::Response {
                id,
                response: RemoteResponse::decode(&mut body)?,
            },
            PUSH => Self::Push {
                subscription: id,
                event: match body.byte()? {
                    1 => RemoteOutputEvent::Chunk(body.output_chunk()?),
                    2 => RemoteOutputEvent::Error(RemoteError::decode(&mut body)?),
                    _ => return Err(SandboxError::Invalid("unknown output push opcode")),
                },
            },
            _ => unreachable!("checked frame kind"),
        };
        if !body.0.is_empty() {
            return Err(SandboxError::Invalid("trailing remote frame body bytes"));
        }
        bytes.advance(end);
        Ok(Some(frame))
    }
}

impl RemoteRequest {
    pub(crate) fn validate(&self) -> Result<()> {
        match self {
            Self::StartManaged {
                launch, approval, ..
            } => {
                if approval.len() > MAX_APPROVAL_LEN {
                    return Err(SandboxError::Overflow);
                }
                if let LaunchMode::Pty(size) = launch.mode {
                    validate_pty_size(size)?;
                }
                Ok(())
            }
            Self::ReadOutput { max_bytes, .. } => output_read_limit(*max_bytes),
            Self::SubscribeOutput { credit, .. } if *credit > MAX_OUTPUT_CREDIT => {
                Err(SandboxError::Overflow)
            }
            Self::WriteStdin { data, .. } => stdin_write_limit(data.len()),
            Self::InjectTerminalLine { line, .. } => validate_terminal_line(line),
            Self::Resize { size, .. } => validate_pty_size(*size),
            _ => Ok(()),
        }
    }

    fn encode(&self, out: &mut Encoder) -> Result<u8> {
        self.validate()?;
        Ok(match self {
            Self::StartManaged {
                key,
                launch,
                approval,
            } => {
                out.effect_key(key)?;
                out.launch(launch)?;
                out.bytes(approval)?;
                15
            }
            Self::Attach { key } => {
                out.effect_key(key)?;
                16
            }
            Self::Poll { key } => {
                out.effect_key(key)?;
                17
            }
            Self::Reap { key, process } => {
                out.effect_key(key)?;
                out.process(process)?;
                18
            }
            Self::ReadOutput {
                key,
                stream,
                offset,
                max_bytes,
            } => {
                out.effect_key(key)?;
                out.output_stream(*stream)?;
                out.fixed(&offset.to_le_bytes())?;
                out.fixed(&max_bytes.to_le_bytes())?;
                19
            }
            Self::SubscribeOutput {
                key,
                stream,
                offset,
                subscription,
                credit,
            } => {
                out.effect_key(key)?;
                out.output_stream(*stream)?;
                out.fixed(&offset.to_le_bytes())?;
                out.fixed(&subscription.to_le_bytes())?;
                out.fixed(&credit.to_le_bytes())?;
                20
            }
            Self::GrantOutput {
                subscription,
                credit,
            } => {
                out.fixed(&subscription.to_le_bytes())?;
                out.fixed(&credit.to_le_bytes())?;
                21
            }
            Self::UnsubscribeOutput { subscription } => {
                out.fixed(&subscription.to_le_bytes())?;
                22
            }
            Self::WriteStdin { key, data } => {
                out.effect_key(key)?;
                out.bytes(data)?;
                23
            }
            Self::Resize { key, size } => {
                out.effect_key(key)?;
                out.pty_size(*size)?;
                24
            }
            Self::AttachTerminal { key, control } => {
                out.effect_key(key)?;
                out.fixed(&[u8::from(*control)])?;
                25
            }
            Self::ReleaseTerminal { key } => {
                out.effect_key(key)?;
                26
            }
            Self::InjectTerminalLine { key, line } => {
                out.effect_key(key)?;
                out.bytes(line)?;
                29
            }
            Self::Stop { key, action_digest } => {
                out.effect_key(key)?;
                out.fixed(action_digest)?;
                28
            }
            Self::ReadWorktreeDiff { key, action_digest } => {
                out.effect_key(key)?;
                out.fixed(action_digest)?;
                30
            }
        })
    }

    fn decode(body: &mut Decoder) -> Result<Self> {
        let request = match body.byte()? {
            15 => Self::StartManaged {
                key: body.effect_key()?,
                launch: body.launch()?,
                approval: body.bytes()?,
            },
            16 => Self::Attach {
                key: body.effect_key()?,
            },
            17 => Self::Poll {
                key: body.effect_key()?,
            },
            18 => Self::Reap {
                key: body.effect_key()?,
                process: body.process()?,
            },
            19 => Self::ReadOutput {
                key: body.effect_key()?,
                stream: body.output_stream()?,
                offset: u64::from_le_bytes(body.array()?),
                max_bytes: u32::from_le_bytes(body.array()?),
            },
            20 => Self::SubscribeOutput {
                key: body.effect_key()?,
                stream: body.output_stream()?,
                offset: u64::from_le_bytes(body.array()?),
                subscription: u64::from_le_bytes(body.array()?),
                credit: u32::from_le_bytes(body.array()?),
            },
            21 => Self::GrantOutput {
                subscription: u64::from_le_bytes(body.array()?),
                credit: u64::from_le_bytes(body.array()?),
            },
            22 => Self::UnsubscribeOutput {
                subscription: u64::from_le_bytes(body.array()?),
            },
            23 => Self::WriteStdin {
                key: body.effect_key()?,
                data: body.bytes()?,
            },
            24 => Self::Resize {
                key: body.effect_key()?,
                size: body.pty_size()?,
            },
            25 => Self::AttachTerminal {
                key: body.effect_key()?,
                control: match body.byte()? {
                    0 => false,
                    1 => true,
                    _ => return Err(SandboxError::Invalid("invalid terminal control flag")),
                },
            },
            26 => Self::ReleaseTerminal {
                key: body.effect_key()?,
            },
            29 => Self::InjectTerminalLine {
                key: body.effect_key()?,
                line: body.bytes()?,
            },
            28 => Self::Stop {
                key: body.effect_key()?,
                action_digest: body.array()?,
            },
            30 => Self::ReadWorktreeDiff {
                key: body.effect_key()?,
                action_digest: body.array()?,
            },
            _ => return Err(SandboxError::Invalid("unknown remote request opcode")),
        };
        request.validate()?;
        Ok(request)
    }
}

impl RemoteResponse {
    fn encode(&self, out: &mut Encoder) -> Result<u8> {
        Ok(match self {
            Self::Error(error) => {
                error.encode(out)?;
                9
            }
            Self::Managed(status) => {
                out.managed_state(status.state)?;
                out.fixed(&status.output.stdout_bytes.to_le_bytes())?;
                out.fixed(&status.output.stderr_bytes.to_le_bytes())?;
                out.fixed(&status.output.terminal_bytes.to_le_bytes())?;
                11
            }
            Self::Output(chunk) => {
                out.output_chunk(chunk)?;
                12
            }
            Self::Ack => 13,
            Self::InputWritten(bytes) => {
                stdin_write_limit(*bytes as usize)?;
                out.fixed(&bytes.to_le_bytes())?;
                14
            }
            Self::TerminalAttached(size) => {
                validate_pty_size(*size)?;
                out.pty_size(*size)?;
                27
            }
            Self::WorktreeDiff(bytes) => {
                if bytes.len() > MAX_EXEC_CONTEXT_BYTES {
                    return Err(SandboxError::Overflow);
                }
                out.bytes(bytes)?;
                31
            }
        })
    }

    fn decode(body: &mut Decoder) -> Result<Self> {
        Ok(match body.byte()? {
            9 => Self::Error(RemoteError::decode(body)?),
            11 => Self::Managed(ManagedStatus {
                state: body.managed_state()?,
                output: OutputWatermarks {
                    stdout_bytes: u64::from_le_bytes(body.array()?),
                    stderr_bytes: u64::from_le_bytes(body.array()?),
                    terminal_bytes: u64::from_le_bytes(body.array()?),
                },
            }),
            12 => Self::Output(body.output_chunk()?),
            13 => Self::Ack,
            14 => {
                let bytes = u32::from_le_bytes(body.array()?);
                stdin_write_limit(bytes as usize)?;
                Self::InputWritten(bytes)
            }
            27 => {
                let size = body.pty_size()?;
                validate_pty_size(size)?;
                Self::TerminalAttached(size)
            }
            31 => {
                let bytes = body.bytes()?;
                if bytes.len() > MAX_EXEC_CONTEXT_BYTES {
                    return Err(SandboxError::Overflow);
                }
                Self::WorktreeDiff(bytes)
            }
            _ => return Err(SandboxError::Invalid("unknown remote response opcode")),
        })
    }
}

impl RemoteError {
    fn encode(&self, out: &mut Encoder) -> Result<()> {
        match self {
            Self::Io {
                raw_os_error,
                message,
            } => {
                out.byte(1)?;
                out.optional(*raw_os_error, Encoder::signed)?;
                out.text(message)
            }
            Self::Denied(path) => {
                out.byte(2)?;
                out.path(path)
            }
            Self::Invalid(message) => {
                out.byte(3)?;
                out.text(message)
            }
            Self::Unsupported(message) => {
                out.byte(4)?;
                out.text(message)
            }
            Self::ProcessChanged => out.byte(5),
            Self::Overflow => out.byte(6),
            Self::Unauthorized => out.byte(7),
            Self::Fenced { current_epoch } => {
                out.byte(8)?;
                out.fixed(&current_epoch.to_le_bytes())
            }
            Self::IdentityConflict => out.byte(9),
            Self::UnknownEffect => out.byte(10),
            Self::Capacity => out.byte(11),
        }
    }

    fn decode(body: &mut Decoder) -> Result<Self> {
        Ok(match body.byte()? {
            1 => Self::Io {
                raw_os_error: body.optional(Decoder::signed)?,
                message: body.text()?,
            },
            2 => Self::Denied(body.path()?),
            3 => Self::Invalid(body.text()?),
            4 => Self::Unsupported(body.text()?),
            5 => Self::ProcessChanged,
            6 => Self::Overflow,
            7 => Self::Unauthorized,
            8 => Self::Fenced {
                current_epoch: u64::from_le_bytes(body.array()?),
            },
            9 => Self::IdentityConflict,
            10 => Self::UnknownEffect,
            11 => Self::Capacity,
            _ => return Err(SandboxError::Invalid("unknown remote error tag")),
        })
    }
}

fn output_read_limit(max_bytes: u32) -> Result<()> {
    if max_bytes == 0 {
        return Err(SandboxError::Invalid("empty output read"));
    }
    if max_bytes > MAX_OUTPUT_CHUNK_BYTES {
        return Err(SandboxError::Overflow);
    }
    Ok(())
}

pub(crate) fn stdin_write_limit(len: usize) -> Result<()> {
    if len > MAX_STDIN_CHUNK_BYTES as usize {
        return Err(SandboxError::Overflow);
    }
    Ok(())
}

/// Maximum bytes in a bare UTF-8 line, below the portable canonical PTY limit
/// even with the terminating newline supplied by the executor.
pub const MAX_TERMINAL_LINE_BYTES: usize = 240;

pub fn validate_terminal_line(line: &[u8]) -> Result<()> {
    if line.len() > MAX_TERMINAL_LINE_BYTES {
        return Err(SandboxError::Overflow);
    }
    let text = std::str::from_utf8(line)
        .map_err(|_| SandboxError::Invalid("terminal line must be UTF-8"))?;
    if text.is_empty() || text.chars().any(char::is_control) {
        return Err(SandboxError::Invalid(
            "expected one nonempty, control-free terminal line",
        ));
    }
    Ok(())
}

pub(crate) fn validate_pty_size(size: PtySize) -> Result<()> {
    if size.rows == 0 || size.cols == 0 {
        return Err(SandboxError::Invalid("empty PTY dimensions"));
    }
    Ok(())
}

struct Encoder(Vec<u8>);

impl Encoder {
    fn fixed(&mut self, bytes: &[u8]) -> Result<()> {
        if bytes.len() > MAX_REMOTE_FRAME_LEN - self.0.len() {
            return Err(SandboxError::Overflow);
        }
        self.0.extend_from_slice(bytes);
        Ok(())
    }

    fn byte(&mut self, value: u8) -> Result<()> {
        self.fixed(&[value])
    }

    fn signed(&mut self, value: i32) -> Result<()> {
        self.fixed(&value.to_le_bytes())
    }

    fn bytes(&mut self, value: &[u8]) -> Result<()> {
        let len = u32::try_from(value.len()).map_err(|_| SandboxError::Overflow)?;
        self.fixed(&len.to_le_bytes())?;
        self.fixed(value)
    }

    fn text(&mut self, value: &str) -> Result<()> {
        self.bytes(value.as_bytes())
    }

    fn path(&mut self, path: &Path) -> Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;

            self.bytes(path.as_os_str().as_bytes())
        }
        #[cfg(not(unix))]
        {
            self.text(
                path.to_str()
                    .ok_or(SandboxError::Invalid("non-UTF-8 remote path"))?,
            )
        }
    }

    fn count(&mut self, count: usize) -> Result<()> {
        if count > MAX_REMOTE_ITEMS {
            return Err(SandboxError::Overflow);
        }
        self.fixed(&(count as u32).to_le_bytes())
    }

    fn list<T>(
        &mut self,
        values: &[T],
        mut encode: impl FnMut(&mut Self, &T) -> Result<()>,
    ) -> Result<()> {
        self.count(values.len())?;
        for value in values {
            encode(self, value)?;
        }
        Ok(())
    }

    fn optional<T>(
        &mut self,
        value: Option<T>,
        encode: impl FnOnce(&mut Self, T) -> Result<()>,
    ) -> Result<()> {
        self.byte(u8::from(value.is_some()))?;
        if let Some(value) = value {
            encode(self, value)?;
        }
        Ok(())
    }

    fn command(&mut self, command: &CommandSpec) -> Result<()> {
        self.path(&command.program)?;
        self.list(&command.args, |out, arg| out.text(arg))?;
        self.count(command.env.len())?;
        for (key, value) in &command.env {
            self.text(key)?;
            self.text(value)?;
        }
        self.optional(command.cwd.as_deref(), Self::path)
    }

    fn pty_size(&mut self, size: PtySize) -> Result<()> {
        self.fixed(&size.rows.to_le_bytes())?;
        self.fixed(&size.cols.to_le_bytes())
    }

    fn launch(&mut self, launch: &ManagedLaunch) -> Result<()> {
        match launch.mode {
            LaunchMode::Pipes => self.byte(0)?,
            LaunchMode::Pty(size) => {
                self.byte(1)?;
                self.pty_size(size)?;
            }
        }
        if launch.context.len() > MAX_EXEC_CONTEXT_BYTES {
            return Err(SandboxError::Overflow);
        }
        self.command(&launch.command)?;
        self.bytes(&launch.context)
    }

    fn process(&mut self, process: &ProcessIdentity) -> Result<()> {
        self.fixed(&process.pid.to_le_bytes())?;
        self.fixed(&process.start_time.to_le_bytes())
    }

    fn effect_key(&mut self, key: &RemoteEffectKey) -> Result<()> {
        self.fixed(&key.scope_id)?;
        self.fixed(&key.effect_id)?;
        self.fixed(&key.idempotency_key)?;
        self.fixed(&key.fencing_epoch.to_le_bytes())
    }

    fn output_stream(&mut self, stream: OutputStream) -> Result<()> {
        self.byte(match stream {
            OutputStream::Stdout => 0,
            OutputStream::Stderr => 1,
            OutputStream::Terminal => 2,
        })
    }

    fn output_chunk(&mut self, chunk: &OutputChunk) -> Result<()> {
        chunk.validate()?;
        self.output_stream(chunk.stream)?;
        for field in [
            chunk.offset,
            chunk.next_offset,
            chunk.base_offset,
            chunk.total_bytes,
        ] {
            self.fixed(&field.to_le_bytes())?;
        }
        self.byte(u8::from(chunk.eof))?;
        self.bytes(&chunk.data)
    }

    fn managed_state(&mut self, status: ManagedState) -> Result<()> {
        match status {
            ManagedState::Interrupted => self.byte(0),
            ManagedState::Running(process) => {
                self.byte(1)?;
                self.process(&process)
            }
            ManagedState::Exited { process, exit } => {
                self.byte(2)?;
                self.process(&process)?;
                self.optional(exit.code, Self::signed)?;
                self.optional(exit.signal, Self::signed)
            }
            ManagedState::Reaped(process) => {
                self.byte(3)?;
                self.process(&process)
            }
            ManagedState::Orphaned(process) => {
                self.byte(4)?;
                self.process(&process)
            }
            ManagedState::Abandoned => self.byte(5),
        }
    }
}

struct Decoder(Bytes);

impl Decoder {
    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        let array = self
            .0
            .first_chunk()
            .copied()
            .ok_or(SandboxError::Invalid("truncated remote frame field"))?;
        self.0.advance(N);
        Ok(array)
    }

    fn byte(&mut self) -> Result<u8> {
        Ok(self.array::<1>()?[0])
    }

    fn signed(&mut self) -> Result<i32> {
        Ok(i32::from_le_bytes(self.array()?))
    }

    fn bytes(&mut self) -> Result<Bytes> {
        let len = u32::from_le_bytes(self.array()?) as usize;
        if len > self.0.len() {
            return Err(SandboxError::Invalid("truncated remote byte string"));
        }
        Ok(self.0.split_to(len))
    }

    fn text(&mut self) -> Result<String> {
        let bytes = self.bytes()?;
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| SandboxError::Invalid("invalid UTF-8 remote text"))?;
        Ok(text.to_owned())
    }

    fn path(&mut self) -> Result<PathBuf> {
        #[cfg(unix)]
        {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;

            Ok(PathBuf::from(OsStr::from_bytes(&self.bytes()?)))
        }
        #[cfg(not(unix))]
        {
            Ok(PathBuf::from(self.text()?))
        }
    }

    fn count(&mut self, min_width: usize) -> Result<usize> {
        let count = u32::from_le_bytes(self.array()?) as usize;
        if count > MAX_REMOTE_ITEMS {
            return Err(SandboxError::Overflow);
        }
        if count > self.0.len() / min_width {
            return Err(SandboxError::Invalid("truncated remote list"));
        }
        Ok(count)
    }

    fn list<T>(
        &mut self,
        min_width: usize,
        mut decode: impl FnMut(&mut Self) -> Result<T>,
    ) -> Result<Vec<T>> {
        (0..self.count(min_width)?).map(|_| decode(self)).collect()
    }

    fn optional<T>(&mut self, decode: impl FnOnce(&mut Self) -> Result<T>) -> Result<Option<T>> {
        match self.byte()? {
            0 => Ok(None),
            1 => Ok(Some(decode(self)?)),
            _ => Err(SandboxError::Invalid("invalid remote option tag")),
        }
    }

    fn command(&mut self) -> Result<CommandSpec> {
        let program = self.path()?;
        let args = self.list(4, Self::text)?;
        let mut env = BTreeMap::new();
        for _ in 0..self.count(8)? {
            let key = self.text()?;
            if env.last_key_value().is_some_and(|(last, _)| last >= &key) {
                return Err(SandboxError::Invalid(
                    "noncanonical remote environment order",
                ));
            }
            env.insert(key, self.text()?);
        }
        let cwd = self.optional(Self::path)?;
        Ok(CommandSpec {
            program,
            args,
            env,
            cwd,
        })
    }

    fn pty_size(&mut self) -> Result<PtySize> {
        Ok(PtySize {
            rows: u16::from_le_bytes(self.array()?),
            cols: u16::from_le_bytes(self.array()?),
        })
    }

    fn launch(&mut self) -> Result<ManagedLaunch> {
        let mode = match self.byte()? {
            0 => LaunchMode::Pipes,
            1 => LaunchMode::Pty(self.pty_size()?),
            _ => return Err(SandboxError::Invalid("unknown managed launch mode")),
        };
        let command = self.command()?;
        let context = self.bytes()?;
        if context.len() > MAX_EXEC_CONTEXT_BYTES {
            return Err(SandboxError::Overflow);
        }
        Ok(ManagedLaunch {
            command,
            mode,
            context,
        })
    }

    fn process(&mut self) -> Result<ProcessIdentity> {
        Ok(ProcessIdentity {
            pid: u32::from_le_bytes(self.array()?),
            start_time: u64::from_le_bytes(self.array()?),
        })
    }

    fn effect_key(&mut self) -> Result<RemoteEffectKey> {
        Ok(RemoteEffectKey {
            scope_id: self.array()?,
            effect_id: self.array()?,
            idempotency_key: self.array()?,
            fencing_epoch: u64::from_le_bytes(self.array()?),
        })
    }

    fn output_stream(&mut self) -> Result<OutputStream> {
        match self.byte()? {
            0 => Ok(OutputStream::Stdout),
            1 => Ok(OutputStream::Stderr),
            2 => Ok(OutputStream::Terminal),
            _ => Err(SandboxError::Invalid("unknown output stream")),
        }
    }

    fn output_chunk(&mut self) -> Result<OutputChunk> {
        let chunk = OutputChunk {
            stream: self.output_stream()?,
            offset: u64::from_le_bytes(self.array()?),
            next_offset: u64::from_le_bytes(self.array()?),
            base_offset: u64::from_le_bytes(self.array()?),
            total_bytes: u64::from_le_bytes(self.array()?),
            eof: match self.byte()? {
                0 => false,
                1 => true,
                _ => return Err(SandboxError::Invalid("invalid output EOF tag")),
            },
            data: self.bytes()?,
        };
        chunk.validate()?;
        Ok(chunk)
    }

    fn managed_state(&mut self) -> Result<ManagedState> {
        match self.byte()? {
            0 => Ok(ManagedState::Interrupted),
            1 => Ok(ManagedState::Running(self.process()?)),
            2 => Ok(ManagedState::Exited {
                process: self.process()?,
                exit: ProcessExit {
                    code: self.optional(Self::signed)?,
                    signal: self.optional(Self::signed)?,
                },
            }),
            3 => Ok(ManagedState::Reaped(self.process()?)),
            4 => Ok(ManagedState::Orphaned(self.process()?)),
            5 => Ok(ManagedState::Abandoned),
            _ => Err(SandboxError::Invalid("unknown managed status tag")),
        }
    }
}

#[cfg(test)]
mod tests {
    use bytes::BufMut;

    use super::*;

    const ID: u64 = 0x0807_0605_0403_0201;
    const PROCESS: ProcessIdentity = ProcessIdentity {
        pid: 0x0c0b_0a09,
        start_time: 0x1413_1211_100f_0e0d,
    };
    const KEY: RemoteEffectKey = RemoteEffectKey {
        scope_id: [1; 16],
        effect_id: [2; 16],
        idempotency_key: [3; 16],
        fencing_epoch: 0x0a09_0807_0605_0403,
    };
    const FIELDS_OFFSET: usize = HEADER_LEN + MIN_BODY_LEN;

    fn request(request: RemoteRequest) -> RemoteFrame {
        RemoteFrame::Request { id: ID, request }
    }

    #[test]
    fn terminal_line_frames_require_bounded_control_free_utf8() {
        assert_roundtrip(request(RemoteRequest::InjectTerminalLine {
            key: KEY,
            line: Bytes::from_static("hello 世界".as_bytes()),
        }));
        assert!(validate_terminal_line(&[b'x'; MAX_TERMINAL_LINE_BYTES]).is_ok());
        assert!(validate_terminal_line(&[b'x'; MAX_TERMINAL_LINE_BYTES + 1]).is_err());
        for line in [
            &b""[..],
            &b"a\nb"[..],
            &b"\x1b[A"[..],
            &b"\xff"[..],
            "\u{009b}ignored".as_bytes(),
        ] {
            assert!(
                request(RemoteRequest::InjectTerminalLine {
                    key: KEY,
                    line: Bytes::copy_from_slice(line)
                })
                .encode()
                .is_err()
            );
        }
    }

    fn response(response: RemoteResponse) -> RemoteFrame {
        RemoteFrame::Response { id: ID, response }
    }

    fn assert_roundtrip(frame: RemoteFrame) {
        let wire = frame.encode().unwrap();
        let decoded = RemoteFrame::decode(wire.clone()).unwrap();
        assert_eq!(decoded, frame);
        assert_eq!(decoded.encode().unwrap(), wire);

        for end in 0..wire.len() {
            let truncated = wire.slice(..end);
            let mut input = truncated.clone();
            assert!(RemoteFrame::decode_prefix(&mut input).unwrap().is_none());
            assert_eq!(input, truncated);
            assert!(RemoteFrame::decode(truncated).is_err());
        }
    }

    #[test]
    fn managed_frames_preserve_fixed_key_order_and_terminal_status() {
        let key = KEY;
        let command = CommandSpec {
            program: "bin/utility".into(),
            args: vec!["".into(), "café".into()],
            env: BTreeMap::from([("Z".into(), "last".into()), ("A".into(), "first".into())]),
            cwd: Some("work".into()),
        };
        let key_wire = [
            key.scope_id.as_slice(),
            key.effect_id.as_slice(),
            key.idempotency_key.as_slice(),
            &key.fencing_epoch.to_le_bytes(),
        ]
        .concat();
        for (opcode, value) in [
            (
                15,
                RemoteRequest::StartManaged {
                    key,
                    launch: ManagedLaunch::pipes(command.clone()),
                    approval: Bytes::from_static(b"proof"),
                },
            ),
            (16, RemoteRequest::Attach { key }),
            (17, RemoteRequest::Poll { key }),
            (
                18,
                RemoteRequest::Reap {
                    key,
                    process: PROCESS,
                },
            ),
        ] {
            let frame = request(value);
            let wire = frame.encode().unwrap();
            assert_eq!(wire[FIELDS_OFFSET - 1], opcode);
            assert_eq!(
                &wire[FIELDS_OFFSET..FIELDS_OFFSET + key_wire.len()],
                key_wire
            );
            assert_roundtrip(frame);
        }

        for (tag, state) in [
            (0, ManagedState::Interrupted),
            (1, ManagedState::Running(PROCESS)),
            (
                2,
                ManagedState::Exited {
                    process: PROCESS,
                    exit: ProcessExit {
                        code: Some(1),
                        signal: None,
                    },
                },
            ),
            (3, ManagedState::Reaped(PROCESS)),
            (4, ManagedState::Orphaned(PROCESS)),
            (5, ManagedState::Abandoned),
        ] {
            let frame = response(RemoteResponse::Managed(ManagedStatus {
                state,
                output: OutputWatermarks {
                    stdout_bytes: 10,
                    stderr_bytes: 20,
                    terminal_bytes: 30,
                },
            }));
            let wire = frame.encode().unwrap();
            assert_eq!(&wire[FIELDS_OFFSET - 1..=FIELDS_OFFSET], &[11, tag]);
            assert_roundtrip(frame);
        }
        for error in [
            RemoteError::Unauthorized,
            RemoteError::Fenced {
                current_epoch: KEY.fencing_epoch + 1,
            },
            RemoteError::IdentityConflict,
            RemoteError::UnknownEffect,
            RemoteError::Capacity,
        ] {
            assert_roundtrip(response(RemoteResponse::Error(error)));
        }
    }

    #[test]
    fn roundtrips_sandbox_errors() {
        for error in [
            SandboxError::Io(std::io::Error::from_raw_os_error(2)),
            SandboxError::Io(std::io::Error::other("filesystem unavailable")),
            SandboxError::Denied("denied".into()),
            SandboxError::Invalid("bad input"),
            SandboxError::Unsupported("unsupported feature"),
            SandboxError::ProcessChanged,
            SandboxError::Overflow,
        ] {
            assert_roundtrip(response(RemoteResponse::Error(RemoteError::from(&error))));
        }
    }

    #[test]
    fn output_frames_roundtrip_and_validate_credit_and_ranges() {
        let chunk = OutputChunk {
            stream: OutputStream::Stderr,
            offset: 10,
            next_offset: 14,
            base_offset: 9,
            total_bytes: 14,
            eof: true,
            data: Bytes::from_static(b"tail"),
        };
        for frame in [
            request(RemoteRequest::ReadOutput {
                key: KEY,
                stream: OutputStream::Stdout,
                offset: 120,
                max_bytes: MAX_OUTPUT_CHUNK_BYTES,
            }),
            request(RemoteRequest::SubscribeOutput {
                key: KEY,
                stream: OutputStream::Stderr,
                offset: 10,
                subscription: ID,
                credit: MAX_OUTPUT_CREDIT,
            }),
            request(RemoteRequest::GrantOutput {
                subscription: ID,
                credit: u64::from(u32::MAX) + 100,
            }),
            request(RemoteRequest::UnsubscribeOutput { subscription: ID }),
            response(RemoteResponse::Ack),
            response(RemoteResponse::Output(chunk.clone())),
            RemoteFrame::Push {
                subscription: ID,
                event: RemoteOutputEvent::Chunk(chunk.clone()),
            },
            RemoteFrame::Push {
                subscription: ID,
                event: RemoteOutputEvent::Error(RemoteError::Fenced {
                    current_epoch: KEY.fencing_epoch + 1,
                }),
            },
        ] {
            assert_roundtrip(frame);
        }
        for invalid in [
            OutputChunk {
                offset: 8,
                next_offset: 12,
                ..chunk.clone()
            },
            OutputChunk {
                next_offset: 13,
                ..chunk.clone()
            },
            OutputChunk {
                total_bytes: 15,
                ..chunk.clone()
            },
            OutputChunk {
                total_bytes: 13,
                ..chunk.clone()
            },
        ] {
            assert!(response(RemoteResponse::Output(invalid)).encode().is_err());
        }
        let mut wire = response(RemoteResponse::Output(chunk))
            .encode()
            .unwrap()
            .to_vec();
        wire[FIELDS_OFFSET + 1 + 4 * 8] = 2;
        assert!(matches!(
            unchanged_after_error(wire),
            SandboxError::Invalid("invalid output EOF tag")
        ));
        let mut previous_version = response(RemoteResponse::Ack).encode().unwrap().to_vec();
        previous_version[2] = 2;
        assert!(matches!(
            unchanged_after_error(previous_version),
            SandboxError::Invalid("unknown remote frame magic or version")
        ));
    }

    #[cfg(unix)]
    #[test]
    fn preserves_unix_path_bytes() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;

        let path = PathBuf::from(OsStr::from_bytes(b"work//\xff"));
        assert_roundtrip(response(RemoteResponse::Error(RemoteError::Denied(path))));
    }

    #[test]
    fn wire_layout_and_concatenated_frames() {
        let first = request(RemoteRequest::Attach { key: KEY });
        let second = response(RemoteResponse::Managed(ManagedStatus {
            state: ManagedState::Abandoned,
            output: OutputWatermarks::default(),
        }));
        let first_wire = first.encode().unwrap();
        let second_wire = second.encode().unwrap();
        assert_eq!(
            &first_wire[..FIELDS_OFFSET],
            b"RE\x03\x01\x41\0\0\0\x01\x02\x03\x04\x05\x06\x07\x08\x10"
        );
        let mut stream = Bytes::from([first_wire.as_ref(), second_wire.as_ref()].concat());
        assert!(RemoteFrame::decode(stream.clone()).is_err());
        assert_eq!(
            RemoteFrame::decode_prefix(&mut stream).unwrap(),
            Some(first)
        );
        assert_eq!(stream, second_wire);
        assert_eq!(
            RemoteFrame::decode_prefix(&mut stream).unwrap(),
            Some(second)
        );
        assert!(stream.is_empty());
    }

    fn frame_with_fields(kind: u8, opcode: u8, fields: &[u8]) -> Vec<u8> {
        let mut wire = vec![b'R', b'E', VERSION, kind];
        wire.put_u32_le((MIN_BODY_LEN + fields.len()) as u32);
        wire.put_u64_le(ID);
        wire.put_u8(opcode);
        wire.extend_from_slice(fields);
        wire
    }

    fn unchanged_after_error(wire: Vec<u8>) -> SandboxError {
        let expected = Bytes::from(wire);
        let mut input = expected.clone();
        let error = RemoteFrame::decode_prefix(&mut input).unwrap_err();
        assert_eq!(input, expected);
        error
    }

    #[test]
    fn rejects_bad_headers_and_fields_without_consuming() {
        let frame = frame_with_fields(RESPONSE, 11, &[5]);
        for (offset, value) in [(0, b'Q'), (2, 0), (3, 4), (4, 8), (FIELDS_OFFSET - 1, 0xff)] {
            let mut wire = frame.clone();
            wire[offset] = value;
            assert!(matches!(
                unchanged_after_error(wire),
                SandboxError::Invalid(_)
            ));
        }
        for wire in [
            frame_with_fields(REQUEST, 0xff, b""),
            frame_with_fields(REQUEST, 16, &[0; 55]), // truncated effect key
            frame_with_fields(RESPONSE, 11, &[5, 0]), // trailing status data
            frame_with_fields(RESPONSE, 9, b"\xff"),  // unknown error tag
            frame_with_fields(RESPONSE, 11, b"\xff"), // unknown status tag
            frame_with_fields(RESPONSE, 9, b"\x01\x02"), // noncanonical option tag
            frame_with_fields(RESPONSE, 9, b"\x01\x01\0"), // truncated OS code
            frame_with_fields(RESPONSE, 9, b"\x03\xff\xff\xff\xff"), // impossible byte length
            frame_with_fields(RESPONSE, 9, b"\x03\x01\0\0\0\xff"), // invalid UTF-8
        ] {
            assert!(matches!(
                unchanged_after_error(wire),
                SandboxError::Invalid(_)
            ));
        }
    }

    #[test]
    fn rejects_retired_opcodes_without_consuming() {
        for opcode in 1..=14 {
            assert!(matches!(
                unchanged_after_error(frame_with_fields(REQUEST, opcode, b"")),
                SandboxError::Invalid("unknown remote request opcode")
            ));
        }
        for opcode in (1..=8).chain([10]) {
            assert!(matches!(
                unchanged_after_error(frame_with_fields(RESPONSE, opcode, b"")),
                SandboxError::Invalid("unknown remote response opcode")
            ));
        }
    }

    #[test]
    fn rejects_unsorted_and_duplicate_environment_keys() {
        for keys in [*b"BA", *b"AA"] {
            let mut command = encoded_key();
            command.put_u8(0); // pipes
            command.put_u32_le(0); // program
            command.put_u32_le(0); // args
            command.put_u32_le(2); // env
            for key in keys {
                command.put_u32_le(1);
                command.put_u8(key);
                command.put_u32_le(0);
            }
            command.put_u8(0); // cwd
            let wire = frame_with_fields(REQUEST, 15, &command);
            assert!(matches!(
                unchanged_after_error(wire),
                SandboxError::Invalid("noncanonical remote environment order")
            ));
        }
    }

    fn encoded_key() -> Vec<u8> {
        let mut encoder = Encoder(Vec::new());
        encoder.effect_key(&KEY).unwrap();
        encoder.0
    }

    #[test]
    fn enforces_frame_list_and_approval_limits() {
        let mut oversized_header = frame_with_fields(RESPONSE, 11, b"");
        oversized_header.truncate(HEADER_LEN);
        oversized_header[4..].copy_from_slice(&u32::MAX.to_le_bytes());
        let too_many = MAX_REMOTE_ITEMS + 1;
        let mut oversized_list = encoded_key();
        oversized_list.put_u8(0); // pipes
        oversized_list.put_u32_le(0); // program
        oversized_list.put_u32_le(too_many as u32);
        let command = CommandSpec {
            program: "bin/utility".into(),
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
        };
        let mut encoder = Encoder(encoded_key());
        encoder
            .launch(&ManagedLaunch::pipes(command.clone()))
            .unwrap();
        encoder.bytes(&[0; MAX_APPROVAL_LEN + 1]).unwrap();
        for wire in [
            oversized_header,
            frame_with_fields(REQUEST, 15, &oversized_list),
            frame_with_fields(REQUEST, 15, &encoder.0),
        ] {
            assert!(matches!(
                unchanged_after_error(wire),
                SandboxError::Overflow
            ));
        }

        let largest_message = MAX_REMOTE_FRAME_LEN - FIELDS_OFFSET - 1 - 4;
        let at_limit = response(RemoteResponse::Error(RemoteError::Invalid(
            "a".repeat(largest_message),
        )));
        let wire = at_limit.encode().unwrap();
        assert_eq!(wire.len(), MAX_REMOTE_FRAME_LEN);
        assert_eq!(RemoteFrame::decode(wire).unwrap(), at_limit);
        for frame in [
            response(RemoteResponse::Error(RemoteError::Invalid(
                "a".repeat(largest_message + 1),
            ))),
            request(RemoteRequest::StartManaged {
                key: KEY,
                launch: ManagedLaunch::pipes(CommandSpec {
                    args: vec![String::new(); too_many],
                    ..command.clone()
                }),
                approval: Bytes::new(),
            }),
            request(RemoteRequest::StartManaged {
                key: KEY,
                launch: ManagedLaunch::pipes(command),
                approval: Bytes::from(vec![0; MAX_APPROVAL_LEN + 1]),
            }),
        ] {
            assert!(matches!(frame.encode(), Err(SandboxError::Overflow)));
        }
    }

    #[test]
    fn pty_records_pin_mode_dimensions_and_fencing_epoch() {
        let size = PtySize { rows: 24, cols: 87 };
        let launch = ManagedLaunch::pty(
            CommandSpec {
                program: "bin/utility".into(),
                args: Vec::new(),
                env: BTreeMap::new(),
                cwd: None,
            },
            size,
        );
        let start = request(RemoteRequest::StartManaged {
            key: KEY,
            launch,
            approval: Bytes::from_static(b"approval"),
        });
        let start_wire = start.encode().unwrap();
        let mode_offset = FIELDS_OFFSET + encoded_key().len();
        assert_eq!(
            &start_wire[mode_offset..mode_offset + 5],
            &[1, 24, 0, 87, 0]
        );
        assert_roundtrip(start);
        assert_roundtrip(request(RemoteRequest::ReadOutput {
            key: KEY,
            stream: OutputStream::Terminal,
            offset: 12,
            max_bytes: 128,
        }));
        assert_roundtrip(request(RemoteRequest::WriteStdin {
            key: KEY,
            data: Bytes::from_static(b"hello"),
        }));
        assert_roundtrip(request(RemoteRequest::Resize { key: KEY, size }));
        assert_roundtrip(response(RemoteResponse::InputWritten(3)));
        assert_roundtrip(response(RemoteResponse::InputWritten(0)));
        let fenced = response(RemoteResponse::Error(RemoteError::Fenced {
            current_epoch: KEY.fencing_epoch,
        }))
        .encode()
        .unwrap();
        assert_eq!(fenced[FIELDS_OFFSET], 8);
        assert_eq!(
            &fenced[FIELDS_OFFSET + 1..],
            &KEY.fencing_epoch.to_le_bytes()
        );

        let mut invalid = start_wire.to_vec();
        invalid[mode_offset] = 2;
        assert!(matches!(
            unchanged_after_error(invalid),
            SandboxError::Invalid("unknown managed launch mode")
        ));
        let mut invalid = encoded_key();
        invalid.extend_from_slice(&[0, 0, 87, 0]);
        assert!(matches!(
            unchanged_after_error(frame_with_fields(REQUEST, 24, &invalid)),
            SandboxError::Invalid("empty PTY dimensions")
        ));
        let oversized_input = Bytes::from(vec![0; MAX_STDIN_CHUNK_BYTES as usize + 1]);
        assert!(matches!(
            request(RemoteRequest::WriteStdin {
                key: KEY,
                data: oversized_input.clone()
            })
            .encode(),
            Err(SandboxError::Overflow)
        ));
        let mut invalid = Encoder(encoded_key());
        invalid.bytes(&oversized_input).unwrap();
        assert!(matches!(
            unchanged_after_error(frame_with_fields(REQUEST, 23, &invalid.0)),
            SandboxError::Overflow
        ));
        assert!(matches!(
            unchanged_after_error(frame_with_fields(RESPONSE, 9, &[8, 1])),
            SandboxError::Invalid("truncated remote frame field")
        ));
    }
}
