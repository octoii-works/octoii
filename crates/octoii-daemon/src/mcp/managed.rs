use std::{
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use octoii_core::SessionId;
use octoii_protocol::{
    config::{McpSandbox, McpServer},
    rpc::SidecarTarget,
};

use super::{McpError, Result, control::SOCKET_NAME};

const EXECUTABLE: &str = "octoii-browser";

pub(crate) fn declaration(
    daemon: Option<&Path>,
    override_path: Option<&Path>,
) -> Option<McpServer> {
    let program = match override_path {
        Some(path) => executable(path),
        None => executable(&daemon?.parent()?.join(EXECUTABLE)),
    }?;
    if !cfg!(target_os = "macos") {
        tracing::warn!(
            "managed MCP sidecar unavailable: Linux sandbox does not confine its control socket operations"
        );
        return None;
    }
    let spec = McpServer::Stdio {
        command: program.to_str()?.to_owned(),
        args: vec![
            "mcp".into(),
            "--backend".into(),
            "auto".into(),
            "--max-response-bytes".into(),
            "131072".into(),
        ],
        env: Default::default(),
        sandbox: McpSandbox {
            network: true,
            ..McpSandbox::default()
        },
        enabled: true,
    };
    spec.validate().ok()?;
    Some(spec)
}

fn executable(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let path = path.canonicalize().ok()?;
    let metadata = path.metadata().ok()?;
    if metadata.is_file()
        && (metadata.uid() == 0 || metadata.uid() == nix::unistd::geteuid().as_raw())
        && metadata.mode() & 0o111 != 0
        && metadata.mode() & 0o022 == 0
    {
        return Some(path);
    }
    None
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) struct Scope {
    pub(crate) session: Option<SessionId>,
    pub(crate) target: SidecarTarget,
}

impl Scope {
    pub(super) fn owner(self) -> String {
        self.session
            .map_or_else(|| "operator".to_owned(), |id| id.to_string())
    }

    pub(super) fn arguments(self, args: &mut Vec<String>, scratch: &Path) -> Result<()> {
        args.extend([
            "--owner-session".to_owned(),
            self.owner(),
            "--screenshot-policy".into(),
            "file-only".into(),
        ]);
        for (flag, name) in [
            ("--artifact-dir", "artifacts"),
            ("--idempotency-store", "idempotency.json"),
            ("--control-socket", SOCKET_NAME),
        ] {
            let path = scratch.join(name);
            args.push(flag.into());
            args.push(path.to_str().ok_or(McpError::Sandbox)?.to_owned());
        }
        Ok(())
    }
}
