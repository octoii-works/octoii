use std::{
    env, io,
    path::{Path, PathBuf},
};

use clap::{Args, Subcommand, ValueEnum};
use octoii_client::client::OctoiiClient;
use octoii_core::{GateError, SessionId};
use octoii_protocol::{
    rpc::{RpcCredential, SOCKET_NAME},
    window::{BlockPlacement, BlockTarget, RecordedFile, WindowAction},
};
use tokio::io::AsyncWriteExt;

use super::{managed_origin, print_json};
use crate::Result;

#[derive(Args)]
pub(crate) struct UiArgs {
    /// Print the Display Server command guide.
    #[arg(long)]
    skill: bool,
    #[command(subcommand)]
    command: Option<UiVerb>,
}

#[derive(Subcommand)]
enum UiVerb {
    /// List visible controlled panes.
    Ls,
    /// Show the current mode and Follow state.
    Status,
    /// Issue a one-use display registration ticket for the running daemon.
    Ticket,
    /// Open a controlled Block.
    Open {
        #[arg(value_enum)]
        kind: UiKind,
        #[arg(long)]
        session: SessionId,
        #[arg(long)]
        target: String,
        #[arg(long)]
        focus: Option<bool>,
        #[arg(long, value_enum, default_value = "replace")]
        place: UiPlacement,
        /// Committed entry sequence for a recorded diff.
        #[arg(long)]
        seq: Option<u64>,
        /// Recorded file path within the file-edit item.
        #[arg(long)]
        path: Option<String>,
    },
    /// Focus the pane containing this Block.
    Focus { block: octoii_core::BlockRef },
    /// Execute a registered action supported by the Display Server.
    Action {
        #[arg(value_name = "ID")]
        id: String,
        enabled: Option<bool>,
    },
    /// Export the authorized panes in the current window.
    Shot {
        path: Option<PathBuf>,
        /// Request terminal pixels, subject to separate capture authorization.
        #[arg(long)]
        include_terminal: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum UiKind {
    Terminal,
    Agent,
    Diff,
    File,
    Artifact,
    Scene,
}

#[derive(Clone, Copy, ValueEnum)]
enum UiPlacement {
    Replace,
    Right,
    Down,
    Peek,
}

impl UiArgs {
    pub(crate) fn wants_skill(&self) -> bool {
        self.skill
    }

    pub(crate) async fn run(self, directory: &Path) -> Result<()> {
        self.execute(directory).await.map_err(structured_ui_error)
    }

    async fn execute(self, directory: &Path) -> Result<()> {
        if self.skill {
            if self.command.is_some() {
                return Err(ui_argument("--skill expects no display command"));
            }
            println!(
                "Octoii {} Display Server guide

Connect a Display Server to this profile. Use octoii ui ls or status to inspect its window.
Open a Proc's host-generated report with ui open artifact --session ID --target PROC_ID.
Use ui open terminal or ui open agent with the same session and target options.
Use ui open diff or ui open file with --seq SEQUENCE and --path PATH for a recorded edit.
Use ui open scene with the view_id returned by tools.view.open. A managed terminal agent
needs --grant-artifact-write at launch to publish Scenes.
Use ui focus SESSION/BLOCK, ui action chrome.focus, or ui action chrome.follow true.
Use ui shot [PATH] to export the active authorized Artifact pane.
Use ui ticket to issue a one-use registration ticket for a running daemon.",
                env!("CARGO_PKG_VERSION")
            );
            return Ok(());
        }
        let command = match self
            .command
            .ok_or_else(|| ui_argument("supply a display command or --skill"))?
        {
            UiVerb::Ticket => return issue_window_ticket(directory).await,
            UiVerb::Ls => WindowAction::List,
            UiVerb::Status => WindowAction::Status,
            UiVerb::Open {
                kind,
                session,
                target,
                focus,
                place,
                seq,
                path,
            } => {
                let target = match kind {
                    UiKind::Terminal => BlockTarget::Terminal(target.parse()?),
                    UiKind::Agent => BlockTarget::Agent(target.parse()?),
                    UiKind::Diff | UiKind::File => {
                        let file = RecordedFile {
                            proc: target.parse()?,
                            seq: seq
                                .ok_or_else(|| ui_argument("a recorded file requires --seq"))?,
                            path: path
                                .ok_or_else(|| ui_argument("a recorded file requires --path"))?,
                        };
                        match kind {
                            UiKind::Diff => BlockTarget::Diff(file),
                            _ => BlockTarget::File(file),
                        }
                    }
                    UiKind::Artifact => BlockTarget::Artifact(target),
                    UiKind::Scene => BlockTarget::Scene(target),
                };
                let place = match place {
                    UiPlacement::Replace => BlockPlacement::Replace,
                    UiPlacement::Right => BlockPlacement::Right,
                    UiPlacement::Down => BlockPlacement::Down,
                    UiPlacement::Peek => BlockPlacement::Peek,
                };
                WindowAction::Open {
                    session,
                    target,
                    place,
                    focus,
                }
            }
            UiVerb::Focus { block } => WindowAction::Focus { block },
            UiVerb::Action { id, enabled } => match (id.as_str(), enabled) {
                ("chrome.focus", None) => WindowAction::ToggleFocus,
                ("chrome.follow", enabled) => WindowAction::FocusFollow {
                    enabled: enabled.unwrap_or(true),
                },
                ("chrome.focus", Some(_)) => {
                    return Err(ui_argument("chrome.focus takes no argument"));
                }
                _ => {
                    return Err(ui_argument(
                        "ui action supports chrome.focus and chrome.follow [true|false]",
                    ));
                }
            },
            UiVerb::Shot {
                path,
                include_terminal,
            } => WindowAction::Shot {
                path,
                include_terminal,
            },
        };
        let (directory, credential) = display_origin(directory)?;
        let reply = OctoiiClient::new(directory.join(SOCKET_NAME), credential)
            .window_action(command)
            .await?;
        print_json(&reply)
    }
}

async fn issue_window_ticket(directory: &Path) -> Result<()> {
    let (directory, credential) = display_origin(directory)?;
    let ticket = OctoiiClient::new(directory.join(SOCKET_NAME), credential)
        .issue_window_ticket()
        .await?;
    let mut output = tokio::io::stdout();
    output.write_all(ticket.bytes()).await?;
    output.flush().await?;
    Ok(())
}

fn display_origin(directory: &Path) -> Result<(PathBuf, RpcCredential)> {
    if let Some((socket, credential)) = managed_origin(
        env::var_os("OCTOII_SOCK"),
        env::var_os("OCTOII_TOKEN"),
        env::var_os("OCTOII_PROC_ID").is_some() || env::var_os("OCTOII_SESSION_ID").is_some(),
    )? {
        if socket.file_name() != Some(std::ffi::OsStr::new(SOCKET_NAME)) {
            return Err(GateError::Unauthorized.into());
        }
        let directory = socket.parent().ok_or(GateError::Unauthorized)?.to_owned();
        Ok((directory, credential))
    } else {
        Ok((
            directory.to_owned(),
            RpcCredential::Host(crate::credentials::load_host(directory)?),
        ))
    }
}

fn ui_argument(message: &'static str) -> Box<dyn std::error::Error> {
    io::Error::new(io::ErrorKind::InvalidInput, message).into()
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct StructuredUiError(String);

fn structured_ui_error(error: Box<dyn std::error::Error>) -> Box<dyn std::error::Error> {
    use {octoii_client::client::RpcClientError, octoii_protocol::rpc::RpcError};
    let details = match error.downcast_ref::<RpcClientError>() {
        Some(RpcClientError::Remote(error)) => match error.as_ref() {
            RpcError::Window(error) => serde_json::to_value(error).unwrap_or_default(),
            error => serde_json::to_value(error).unwrap_or_default(),
        },
        _ => serde_json::Value::Null,
    };
    let output =
        serde_json::json!({"error": "display", "message": error.to_string(), "detail": details});
    Box::new(StructuredUiError(output.to_string()))
}
