//! The sidecar's out-of-band protocol. This module is independent of MCP JSON-RPC.

use std::{
    io,
    os::unix::fs::{FileTypeExt, MetadataExt},
    path::Path,
    time::Duration,
};

use octoii_protocol::rpc::SidecarOperation;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    sync::watch,
    time::timeout,
};
use zeroize::Zeroizing;

use super::{McpError, Result};

pub(super) const SOCKET_NAME: &str = "control.sock";
const MAX_FRAME: usize = 4 * 1024 * 1024;
const DEADLINE: Duration = Duration::from_secs(5);

pub(crate) struct ControlEvents {
    stream: UnixStream,
    cancelled: watch::Receiver<bool>,
}

impl ControlEvents {
    pub(crate) async fn next(&mut self) -> Result<Option<String>> {
        tokio::select! {
            biased;
            _ = self.cancelled.wait_for(|closed| *closed) => Ok(None),
            event = read_frame(&mut self.stream) => {
                let Some(event) = event? else { return Ok(None) };
                let value: Value = serde_json::from_slice(&event).map_err(|_| McpError::Protocol)?;
                if value["event"] != "screencast_frame" {
                    return Err(McpError::Protocol);
                }
                Ok(Some(value.to_string()))
            }
        }
    }
}

pub(super) async fn human_request(
    socket: &Path,
    mut cancelled: watch::Receiver<bool>,
    operation: SidecarOperation,
    params: &str,
) -> Result<(String, Option<ControlEvents>)> {
    let method = match operation {
        SidecarOperation::SecretFill => "secret_fill",
        SidecarOperation::ScreencastStart => "screencast_start",
        SidecarOperation::ScreencastInput => "screencast_input",
        SidecarOperation::ScreencastStop => "screencast_stop",
        SidecarOperation::PasskeyList => "passkey_list",
        SidecarOperation::PasskeyRevoke => "passkey_revoke",
    };
    let params = if operation == SidecarOperation::PasskeyList {
        if !params.is_empty() {
            return Err(McpError::InvalidTool);
        }
        None
    } else {
        Some(params)
    };
    let (value, stream) = tokio::select! {
        biased;
        _ = cancelled.wait_for(|closed| *closed) => return Err(McpError::Invalidated),
        result = request(socket, method, params) => result?,
    };
    let events = if operation == SidecarOperation::ScreencastStart {
        if value["subscribed"] != true {
            return Err(McpError::Protocol);
        }
        Some(ControlEvents { stream, cancelled })
    } else {
        None
    };
    Ok((value.to_string(), events))
}

pub(super) async fn close_session_tabs(socket: &Path, owner: &str) -> Result<()> {
    let params = json!({"owner_session": owner}).to_string();
    let (value, _) = request(socket, "close_session_tabs", Some(&params)).await?;
    value["closed"].as_u64().ok_or(McpError::Protocol)?;
    Ok(())
}

async fn request(socket: &Path, method: &str, params: Option<&str>) -> Result<(Value, UnixStream)> {
    // Validate without deserializing secret strings into separately owned buffers.
    let mut frame = Zeroizing::new(
        format!(r#"{{"type":"control","id":1,"request":{{"method":"{method}""#).into_bytes(),
    );
    if let Some(params) = params {
        if params.len() > MAX_FRAME - frame.len() - 12
            || !params.trim_start().starts_with('{')
            || serde_json::from_str::<serde::de::IgnoredAny>(params).is_err()
        {
            return Err(McpError::InvalidTool);
        }
        frame.extend_from_slice(b",\"params\":");
        frame.extend_from_slice(params.as_bytes());
    }
    frame.extend_from_slice(b"}}");
    timeout(DEADLINE, async {
        let mut stream = connect(socket).await?;
        stream
            .write_all(&(frame.len() as u32).to_le_bytes())
            .await
            .map_err(|_| McpError::Transport)?;
        stream
            .write_all(&frame)
            .await
            .map_err(|_| McpError::Transport)?;
        drop(frame);
        let response = read_frame(&mut stream).await?.ok_or(McpError::Transport)?;
        #[derive(Deserialize)]
        struct Reply {
            #[serde(rename = "type")]
            kind: String,
            id: u64,
            ok: bool,
            #[serde(default)]
            result: Value,
        }
        let reply: Reply = serde_json::from_slice(&response).map_err(|_| McpError::Protocol)?;
        if reply.kind != "control_reply" || reply.id != 1 {
            return Err(McpError::Protocol);
        }
        if !reply.ok {
            return Err(McpError::Rejected);
        }
        Ok((reply.result, stream))
    })
    .await
    .map_err(|_| McpError::Timeout)?
}

async fn connect(path: &Path) -> Result<UnixStream> {
    let parent = path.parent().ok_or(McpError::Transport)?;
    let directory = parent.symlink_metadata().map_err(|_| McpError::Transport)?;
    let socket = path.symlink_metadata().map_err(|_| McpError::Transport)?;
    let uid = nix::unistd::geteuid().as_raw();
    if !directory.is_dir()
        || directory.uid() != uid
        || directory.mode() & 0o777 != 0o700
        || !socket.file_type().is_socket()
        || socket.uid() != uid
        || socket.mode() & 0o777 != 0o600
    {
        return Err(McpError::Transport);
    }
    let stream = UnixStream::connect(path)
        .await
        .map_err(|_| McpError::Transport)?;
    if stream.peer_cred().map_err(|_| McpError::Transport)?.uid() != uid {
        return Err(McpError::Transport);
    }
    Ok(stream)
}

async fn read_frame(stream: &mut UnixStream) -> Result<Option<Zeroizing<Vec<u8>>>> {
    let first = match stream.read_u8().await {
        Ok(byte) => byte,
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(_) => return Err(McpError::Transport),
    };
    let mut header = [first, 0, 0, 0];
    stream
        .read_exact(&mut header[1..])
        .await
        .map_err(|_| McpError::Transport)?;
    let size = u32::from_le_bytes(header) as usize;
    if size == 0 || size > MAX_FRAME {
        return Err(McpError::Limit);
    }
    let mut body = Zeroizing::new(vec![0; size]);
    stream
        .read_exact(&mut body)
        .await
        .map_err(|_| McpError::Transport)?;
    Ok(Some(body))
}
