use std::{collections::BTreeMap, ffi::OsString, io, path::PathBuf};

use bytes::Bytes;
use ed25519_dalek::{Signature, Signer as _, SigningKey, VerifyingKey};
use octoii_core::permissions::Mode;
use serde::{Deserialize, Serialize};
use siphon_sandbox::{
    CommandSpec, GrepMatch, ProcessExit, ProcessIdentity, PtySize, Result, SandboxError,
    remote::{MAX_REMOTE_FRAME_LEN, RemoteError},
};
use siphon_store::{DeviceId, ScopeId};

pub const MAX_PTY_DATA: usize = 64 * 1024;
pub const MAX_WORKSPACE_ID_LEN: usize = 128;
const MAX_THREAD_ID_LEN: usize = 128;
pub const MAX_TARGET_LEN: usize = 1 + 16 + 2 + MAX_WORKSPACE_ID_LEN + 2 + MAX_THREAD_ID_LEN + 1;
const VERSION: u8 = 4;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ExecTarget {
    scope: [u8; 16],
    thread: String,
    workspace: String,
    mode: Mode,
}

impl ExecTarget {
    pub fn new(scope: ScopeId, thread: String, workspace: String, mode: Mode) -> Result<Self> {
        if thread.is_empty() || workspace.is_empty() {
            return Err(SandboxError::Invalid("empty exec thread or workspace ID"));
        }
        if thread.len() > MAX_THREAD_ID_LEN || workspace.len() > MAX_WORKSPACE_ID_LEN {
            return Err(SandboxError::Overflow);
        }
        Ok(Self {
            scope: scope.0,
            thread,
            workspace,
            mode,
        })
    }

    pub fn scope(&self) -> ScopeId {
        ScopeId(self.scope)
    }

    pub fn workspace(&self) -> &str {
        &self.workspace
    }

    pub fn thread(&self) -> &str {
        &self.thread
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    pub fn encode(&self) -> Result<Bytes> {
        encode(self)
    }

    pub fn decode(bytes: Bytes) -> Result<Self> {
        if bytes.len() > MAX_TARGET_LEN {
            return Err(SandboxError::Overflow);
        }
        let target: Self = decode(bytes)?;
        Self::new(target.scope(), target.thread, target.workspace, target.mode)
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExecFrame {
    Request {
        id: u64,
        request: WorkspaceRequest,
        origin_fence: Option<Bytes>,
    },
    Response {
        id: u64,
        response: WorkspaceResponse,
    },
    ManagedOutput(Bytes),
}

impl ExecFrame {
    pub fn call(
        id: u64,
        target: &ExecTarget,
        challenge: [u8; 32],
        request: WorkspaceRequest,
        signer: &SigningKey,
    ) -> Result<Self> {
        let origin_fence = if target.mode == Mode::FullAccess
            && !matches!(request, WorkspaceRequest::Managed(_))
        {
            None
        } else {
            let digest = operation_digest(target, challenge, id, &request)?;
            Some(Bytes::copy_from_slice(&signer.sign(&digest).to_bytes()))
        };
        Ok(Self::Request {
            id,
            request,
            origin_fence,
        })
    }

    pub fn authenticate(
        &self,
        peer: DeviceId,
        target: &ExecTarget,
        challenge: [u8; 32],
    ) -> Result<bool> {
        let Self::Request {
            id,
            request,
            origin_fence,
        } = self
        else {
            return Ok(false);
        };
        let Some(signature) = origin_fence else {
            return Ok(
                target.mode == Mode::FullAccess && !matches!(request, WorkspaceRequest::Managed(_))
            );
        };
        let Ok(signature) = Signature::from_slice(signature) else {
            return Ok(false);
        };
        let Ok(device) = VerifyingKey::from_bytes(&peer.0) else {
            return Ok(false);
        };
        let digest = operation_digest(target, challenge, *id, request)?;
        Ok(device.verify_strict(&digest, &signature).is_ok())
    }

    pub fn encode(&self) -> Result<Bytes> {
        encode(self)
    }

    pub fn decode(bytes: Bytes) -> Result<Self> {
        decode(bytes)
    }
}

fn operation_digest(
    target: &ExecTarget,
    challenge: [u8; 32],
    id: u64,
    request: &WorkspaceRequest,
) -> Result<[u8; 32]> {
    let mut digest = blake3::Hasher::new_derive_key("octoii/exec/v1/origin-fence");
    digest.update(&challenge);
    digest.update(&id.to_be_bytes());
    digest.update(&target.encode()?);
    digest.update(&encode(request)?);
    Ok(*digest.finalize().as_bytes())
}

fn encode(value: &impl Serialize) -> Result<Bytes> {
    let wire = postcard::to_stdvec(&(VERSION, value)).map_err(io::Error::other)?;
    if wire.len() > MAX_REMOTE_FRAME_LEN {
        return Err(SandboxError::Overflow);
    }
    Ok(wire.into())
}

fn decode<T: serde::de::DeserializeOwned>(wire: Bytes) -> Result<T> {
    let ((version, value), rest): ((u8, T), _) = postcard::take_from_bytes(&wire)
        .map_err(|_| SandboxError::Invalid("invalid exec frame"))?;
    if version != VERSION || !rest.is_empty() {
        return Err(SandboxError::Invalid(
            "invalid exec frame version or length",
        ));
    }
    Ok(value)
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkspaceRequest {
    ReadFile(#[serde(with = "path")] PathBuf),
    WriteFile {
        #[serde(with = "path")]
        path: PathBuf,
        bytes: Bytes,
    },
    Glob {
        #[serde(with = "path")]
        root: PathBuf,
        pattern: String,
    },
    Grep {
        #[serde(with = "path")]
        root: PathBuf,
        needle: Bytes,
    },
    OpenPty {
        #[serde(with = "Command")]
        command: CommandSpec,
        #[serde(with = "TerminalSize")]
        size: PtySize,
    },
    ReadOutput {
        #[serde(with = "Process")]
        process: ProcessIdentity,
        max_bytes: u32,
    },
    WriteInput {
        #[serde(with = "Process")]
        process: ProcessIdentity,
        bytes: Bytes,
    },
    FlushInput(#[serde(with = "Process")] ProcessIdentity),
    Resize {
        #[serde(with = "Process")]
        process: ProcessIdentity,
        #[serde(with = "TerminalSize")]
        size: PtySize,
    },
    TryWait(#[serde(with = "Process")] ProcessIdentity),
    Terminate(#[serde(with = "Process")] ProcessIdentity),
    Managed(Bytes),
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkspaceResponse {
    Ready {
        challenge: [u8; 32],
        generation: [u8; 32],
    },
    Ack,
    File(Bytes),
    Paths(#[serde(with = "paths")] Vec<PathBuf>),
    Matches(#[serde(with = "matches")] Vec<GrepMatch>),
    Started(#[serde(with = "Process")] ProcessIdentity),
    Output(Bytes),
    InputWritten(u32),
    Running,
    Exit(#[serde(with = "Exit")] ProcessExit),
    Managed(Bytes),
    Error(#[serde(with = "WireError")] RemoteError),
    FileMissing,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "CommandSpec")]
struct Command {
    #[serde(with = "path")]
    program: PathBuf,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    #[serde(with = "optional_path")]
    cwd: Option<PathBuf>,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "PtySize")]
struct TerminalSize {
    rows: u16,
    cols: u16,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "ProcessIdentity")]
struct Process {
    pid: u32,
    start_time: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "ProcessExit")]
struct Exit {
    code: Option<i32>,
    signal: Option<i32>,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "RemoteError")]
enum WireError {
    Io {
        raw_os_error: Option<i32>,
        message: String,
    },
    Denied(#[serde(with = "path")] PathBuf),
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

#[derive(Serialize, Deserialize)]
struct OsPath(#[serde(with = "path")] PathBuf);

mod optional_path {
    use super::*;

    pub fn serialize<S: serde::Serializer>(
        value: &Option<PathBuf>,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        value.clone().map(OsPath).serialize(serializer)
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Option<PathBuf>, D::Error> {
        Ok(Option::<OsPath>::deserialize(deserializer)?.map(|path| path.0))
    }
}

mod paths {
    use super::*;

    pub fn serialize<S: serde::Serializer>(
        value: &[PathBuf],
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        value
            .iter()
            .cloned()
            .map(OsPath)
            .collect::<Vec<_>>()
            .serialize(serializer)
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Vec<PathBuf>, D::Error> {
        Ok(Vec::<OsPath>::deserialize(deserializer)?
            .into_iter()
            .map(|path| path.0)
            .collect())
    }
}

mod matches {
    use super::*;

    #[derive(Serialize, Deserialize)]
    #[serde(remote = "GrepMatch")]
    struct Match {
        #[serde(with = "path")]
        path: PathBuf,
        line: u64,
        bytes: Bytes,
    }

    #[derive(Serialize)]
    struct MatchRef<'a>(#[serde(with = "Match")] &'a GrepMatch);

    #[derive(Deserialize)]
    struct MatchValue(#[serde(with = "Match")] GrepMatch);

    pub fn serialize<S: serde::Serializer>(
        value: &[GrepMatch],
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.collect_seq(value.iter().map(MatchRef))
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Vec<GrepMatch>, D::Error> {
        Ok(Vec::<MatchValue>::deserialize(deserializer)?
            .into_iter()
            .map(|item| item.0)
            .collect())
    }
}

mod path {
    use super::*;
    use std::path::Path;

    pub fn serialize<S: serde::Serializer>(
        value: &Path,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        #[cfg(unix)]
        let bytes = {
            use std::os::unix::ffi::OsStrExt as _;
            value.as_os_str().as_bytes()
        };
        #[cfg(not(unix))]
        let bytes = value
            .to_str()
            .ok_or_else(|| serde::ser::Error::custom("invalid path encoding"))?
            .as_bytes();
        serializer.serialize_bytes(bytes)
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<PathBuf, D::Error> {
        let bytes = Bytes::deserialize(deserializer)?;
        #[cfg(unix)]
        let path = {
            use std::os::unix::ffi::OsStringExt as _;
            OsString::from_vec(bytes.to_vec())
        };
        #[cfg(not(unix))]
        let path = OsString::from(std::str::from_utf8(&bytes).map_err(serde::de::Error::custom)?);
        Ok(path.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn origin_fence_binds_thread_scope_challenge_call_and_authority_ceiling() {
        let owner = SigningKey::from_bytes(&[1; 32]);
        let peer = DeviceId(owner.verifying_key().to_bytes());
        let scope = ScopeId([3; 16]);
        let target =
            ExecTarget::new(scope, "thread".into(), "workspace".into(), Mode::Default).unwrap();
        let challenge = [4; 32];
        let mut call = ExecFrame::call(
            1,
            &target,
            challenge,
            WorkspaceRequest::ReadFile("source".into()),
            &owner,
        )
        .unwrap();
        call = ExecFrame::decode(call.encode().unwrap()).unwrap();
        assert!(call.authenticate(peer, &target, challenge).unwrap());
        assert!(!call.authenticate(peer, &target, [5; 32]).unwrap());
        let different_peer = DeviceId(SigningKey::from_bytes(&[2; 32]).verifying_key().to_bytes());
        assert!(
            !call
                .authenticate(different_peer, &target, challenge)
                .unwrap()
        );
        let forged =
            ExecTarget::new(scope, "thread".into(), "workspace".into(), Mode::FullAccess).unwrap();
        assert!(!call.authenticate(peer, &forged, challenge).unwrap());
        let forged = ExecTarget::new(
            scope,
            "other-thread".into(),
            "workspace".into(),
            Mode::Default,
        )
        .unwrap();
        assert!(!call.authenticate(peer, &forged, challenge).unwrap());
        let forged = ExecTarget::new(
            ScopeId([9; 16]),
            "thread".into(),
            "workspace".into(),
            Mode::Default,
        )
        .unwrap();
        assert!(!call.authenticate(peer, &forged, challenge).unwrap());

        if let ExecFrame::Request { request, .. } = &mut call {
            *request = WorkspaceRequest::ReadFile("alternate".into());
        }
        assert!(!call.authenticate(peer, &target, challenge).unwrap());
        if let ExecFrame::Request { origin_fence, .. } = &mut call {
            *origin_fence = None;
        }
        assert!(!call.authenticate(peer, &target, challenge).unwrap());
    }
}
