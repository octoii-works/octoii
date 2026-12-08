use std::{
    io::{self, Read},
    path::Path,
};

use clap::{Args, Subcommand, ValueEnum};
use {
    octoii_client::client::{OctoiiClient, RpcClientError},
    octoii_protocol::rpc::RpcError,
};
use {
    octoii_core::browser::{
        BrowserColorScheme, BrowserError, BrowserHandle, BrowserLocation, BrowserModifier,
        BrowserOp, BrowserProfile, BrowserReply, BrowserRequest, BrowserTarget, BrowserViewport,
        ObserveOptions, normalize_http_url,
    },
    octoii_core::{BlockRef, GateError, HostId, ProcHost, SessionId},
    octoii_protocol::peer::{PeerReply, PeerRequest},
    octoii_protocol::syscall::{Syscall, SyscallReply},
};

#[derive(Args)]
pub(crate) struct BrowserArgs {
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Open a page on a Host or in the attached Client window.
    Open(OpenArgs),
    /// Open verified Host browser evidence in this device's temporary browser profile.
    Handoff { block: BlockRef },
    /// Inspect the page, element refs, and incremental diagnostics.
    Observe {
        handle: BrowserHandle,
        #[arg(long)]
        screenshot: bool,
        #[arg(long)]
        after: Option<u64>,
    },
    /// Apply one typed operation to a controlled browser.
    Act {
        handle: BrowserHandle,
        #[command(subcommand)]
        operation: Operation,
    },
    /// Release a browser and its resources.
    Close { handle: BrowserHandle },
    /// List the browser handles visible to this caller.
    List {
        #[arg(long)]
        session: Option<SessionId>,
    },
    /// Take human control of the browser.
    TakeControl { handle: BrowserHandle },
    /// Return control to the originating Proc when allowed.
    Release { handle: BrowserHandle },
    /// Switch the Client browser profile as a human.
    SetProfile {
        handle: BrowserHandle,
        /// Name of an explicitly created persistent profile.
        #[arg(
            long,
            conflicts_with = "ephemeral",
            required_unless_present = "ephemeral"
        )]
        persistent: Option<String>,
        #[arg(long)]
        ephemeral: bool,
    },
    /// Authorize one reviewed expression against the sanitized page projection.
    ApproveEval {
        handle: BrowserHandle,
        #[arg(value_parser = parse_digest)]
        digest: [u8; 32],
    },
}

#[derive(Args)]
struct OpenArgs {
    #[command(flatten)]
    target: TargetArgs,
    #[arg(long)]
    session: Option<SessionId>,
    /// Open in the attached native window.
    #[arg(long, conflicts_with = "host")]
    client: bool,
    /// Run on this Host (default is the local daemon's Host).
    #[arg(long)]
    host: Option<ProcHost>,
    /// Name of an explicitly created persistent Client profile.
    #[arg(long, requires = "client")]
    persistent: Option<String>,
    #[command(flatten)]
    viewport: ViewportArgs,
}

#[derive(Args)]
struct TargetArgs {
    /// An explicit HTTP(S) URL.
    #[arg(required_unless_present = "port", conflicts_with = "port")]
    url: Option<String>,
    /// Open an authorized loopback port through its Host.
    #[arg(long)]
    port: Option<u16>,
    #[arg(long, requires = "port")]
    target_host: Option<ProcHost>,
    #[arg(long, requires = "port")]
    path: Option<String>,
}

#[derive(Args)]
struct ViewportArgs {
    #[arg(long, conflicts_with_all = ["width", "height"])]
    preset: Option<Preset>,
    #[arg(long, requires = "height")]
    width: Option<u16>,
    #[arg(long, requires = "width")]
    height: Option<u16>,
    #[arg(long)]
    color_scheme: Option<ColorScheme>,
}

#[derive(Clone, Copy, ValueEnum)]
enum Preset {
    Desktop,
    Tablet,
    Mobile,
}

#[derive(Clone, Copy, ValueEnum)]
enum ColorScheme {
    Light,
    Dark,
}

impl ViewportArgs {
    fn viewport(self) -> Result<Option<BrowserViewport>, BrowserError> {
        let color_scheme = self.color_scheme.map(|scheme| match scheme {
            ColorScheme::Light => BrowserColorScheme::Light,
            ColorScheme::Dark => BrowserColorScheme::Dark,
        });
        let dimensions = match self.preset {
            Some(Preset::Desktop) => Some((1440, 900)),
            Some(Preset::Tablet) => Some((820, 1180)),
            Some(Preset::Mobile) => Some((390, 844)),
            None => self.width.zip(self.height),
        };
        match dimensions {
            Some((width, height)) => Ok(Some(BrowserViewport {
                width,
                height,
                color_scheme,
            })),
            None if color_scheme.is_some() => Err(invalid(
                "a color scheme requires viewport dimensions or a preset",
            )),
            None => Ok(None),
        }
    }
}

#[derive(Subcommand)]
enum Operation {
    Navigate(TargetArgs),
    Back,
    Forward,
    Reload,
    Click {
        target: String,
    },
    Type {
        target: String,
        #[arg(required_unless_present = "stdin", conflicts_with = "stdin")]
        text: Option<String>,
        #[arg(long)]
        stdin: bool,
        #[arg(long)]
        clear: bool,
    },
    Press {
        key: String,
        #[arg(long = "modifier", value_enum)]
        modifiers: Vec<Modifier>,
    },
    Select {
        target: String,
        values: Vec<String>,
    },
    Hover {
        target: String,
    },
    Scroll {
        #[arg(long)]
        target: Option<String>,
        #[arg(long, default_value_t = 0, allow_hyphen_values = true)]
        dx: i32,
        #[arg(long, default_value_t = 0, allow_hyphen_values = true)]
        dy: i32,
    },
    Upload {
        target: String,
        #[arg(required = true)]
        paths: Vec<String>,
    },
    Resize(ViewportArgs),
    Dialog {
        #[arg(long, conflicts_with = "dismiss", required_unless_present = "dismiss")]
        accept: bool,
        #[arg(long)]
        dismiss: bool,
        #[arg(long, requires = "accept")]
        prompt_text: Option<String>,
    },
    /// Evaluate a bounded expression against the sanitized page projection after human approval.
    Eval {
        expr: String,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Modifier {
    Shift,
    Control,
    Alt,
    Meta,
}

impl From<Modifier> for BrowserModifier {
    fn from(value: Modifier) -> Self {
        match value {
            Modifier::Shift => Self::Shift,
            Modifier::Control => Self::Control,
            Modifier::Alt => Self::Alt,
            Modifier::Meta => Self::Meta,
        }
    }
}

impl Operation {
    async fn into_wire(self, client: &OctoiiClient) -> crate::Result<BrowserOp> {
        Ok(match self {
            Self::Navigate(target) => BrowserOp::Navigate {
                target: target.resolve(client, None).await?,
            },
            Self::Back => BrowserOp::Back,
            Self::Forward => BrowserOp::Forward,
            Self::Reload => BrowserOp::Reload,
            Self::Click { target } => BrowserOp::Click { target },
            Self::Type {
                target,
                text,
                stdin,
                clear,
            } => {
                let text = if stdin {
                    read_text()?
                } else {
                    text.ok_or_else(|| invalid("type requires input"))?
                };
                BrowserOp::Type {
                    target,
                    text,
                    clear,
                }
            }
            Self::Press { key, modifiers } => BrowserOp::Press {
                key,
                modifiers: modifiers.into_iter().map(Into::into).collect(),
            },
            Self::Select { target, values } => BrowserOp::Select { target, values },
            Self::Hover { target } => BrowserOp::Hover { target },
            Self::Scroll { target, dx, dy } => BrowserOp::Scroll { target, dx, dy },
            Self::Upload { target, paths } => BrowserOp::Upload { target, paths },
            Self::Resize(args) => BrowserOp::Resize {
                viewport: args
                    .viewport()?
                    .ok_or_else(|| invalid("resize requires dimensions or a preset"))?,
            },
            Self::Dialog {
                accept,
                dismiss: _,
                prompt_text,
            } => BrowserOp::Dialog {
                accept,
                prompt_text,
            },
            Self::Eval { expr } => BrowserOp::Eval { expr },
        })
    }
}

impl TargetArgs {
    async fn resolve(
        self,
        client: &OctoiiClient,
        default_host: Option<HostId>,
    ) -> crate::Result<BrowserTarget> {
        if let Some(url) = self.url {
            return Ok(BrowserTarget::Url(normalize_http_url(&url)?));
        }
        let port = self.port.ok_or_else(|| invalid("supply a URL or --port"))?;
        let host = match (self.target_host, default_host) {
            (None, Some(host)) => host,
            (host, _) => resolve_host(client, host).await?,
        };
        let path = self.path.unwrap_or_else(|| "/".into());
        Ok(BrowserTarget::HostPort { host, port, path })
    }
}

impl BrowserArgs {
    pub(crate) async fn run(self, directory: &Path) -> crate::Result<()> {
        let client = crate::commands::client(directory).await?;
        let request = match self.command {
            Command::Open(args) => {
                let location = if args.client {
                    BrowserLocation::Client
                } else {
                    BrowserLocation::Host(resolve_host(&client, args.host).await?)
                };
                let default_host = match location {
                    BrowserLocation::Host(host) => Some(host),
                    BrowserLocation::Client => None,
                };
                BrowserRequest::Open {
                    session: args.session,
                    location,
                    target: args.target.resolve(&client, default_host).await?,
                    profile: profile(args.persistent),
                    viewport: args.viewport.viewport()?,
                }
            }
            Command::Handoff { block } => BrowserRequest::Handoff { block },
            Command::Observe {
                handle,
                screenshot,
                after,
            } => BrowserRequest::Observe {
                handle,
                opts: ObserveOptions { screenshot, after },
            },
            Command::Act { handle, operation } => BrowserRequest::Act {
                handle,
                op: operation.into_wire(&client).await?,
            },
            Command::Close { handle } => BrowserRequest::Close { handle },
            Command::List { session } => BrowserRequest::List { session },
            Command::TakeControl { handle } => BrowserRequest::TakeControl { handle },
            Command::Release { handle } => BrowserRequest::Release { handle },
            Command::SetProfile {
                handle,
                persistent,
                ephemeral: _,
            } => BrowserRequest::SetProfile {
                handle,
                profile: profile(persistent),
            },
            Command::ApproveEval { handle, digest } => {
                BrowserRequest::ApproveEval { handle, digest }
            }
        };
        let evaluation = match &request {
            BrowserRequest::Act {
                handle,
                op: BrowserOp::Eval { .. },
            } => Some(*handle),
            _ => None,
        };
        if let Err(error) = request.validate() {
            return report(error, self.json, evaluation);
        }
        match client.call_syscall(Syscall::Browser { request }).await {
            Ok(SyscallReply::Browser(BrowserReply::Opened(handle))) if !self.json => {
                println!("{handle}")
            }
            Ok(SyscallReply::Browser(BrowserReply::Ack)) if !self.json => {}
            Ok(SyscallReply::Browser(reply)) => println!("{}", serde_json::to_string(&reply)?),
            Ok(_) => return Err(io::Error::other("unexpected browser response").into()),
            Err(RpcClientError::Remote(error)) => match *error {
                RpcError::Gate(GateError::Browser(error)) => {
                    return report(error, self.json, evaluation);
                }
                error => return Err(error.into()),
            },
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }
}

fn report(error: BrowserError, json: bool, evaluation: Option<BrowserHandle>) -> crate::Result<()> {
    if let BrowserError::EvalApprovalRequired { digest } = &error {
        let digest = hex::encode(digest);
        if json {
            println!(
                "{}",
                serde_json::json!({
                    "state": "blocked",
                    "error": "eval_approval_required",
                    "digest": digest,
                    "handle": evaluation.map(|handle| handle.to_string()),
                })
            );
        } else if let Some(handle) = evaluation {
            eprintln!("{error}. After review, run octoii browser approve-eval {handle} {digest}.");
        } else {
            eprintln!("{error}. Approval digest {digest}.");
        }
        return Err(crate::CommandExit(2).into());
    }
    if json {
        println!("{}", serde_json::json!({ "error": error }));
        return Err(crate::CommandExit(1).into());
    }
    Err(error.into())
}

fn profile(persistent: Option<String>) -> BrowserProfile {
    persistent.map_or(BrowserProfile::Ephemeral, BrowserProfile::Persistent)
}

async fn resolve_host(client: &OctoiiClient, host: Option<ProcHost>) -> crate::Result<HostId> {
    if let Some(ProcHost::Id(host)) = host {
        return Ok(host);
    }
    let reply = client
        .call_syscall(Syscall::Peer {
            request: PeerRequest::Status { host },
        })
        .await?;
    match reply {
        SyscallReply::Peer(PeerReply::Hosts(hosts)) if hosts.len() == 1 => Ok(hosts[0].host_id),
        _ => Err(GateError::UnknownHost.into()),
    }
}

fn parse_digest(value: &str) -> Result<[u8; 32], hex::FromHexError> {
    let mut digest = [0; 32];
    hex::decode_to_slice(value, &mut digest)?;
    Ok(digest)
}

fn read_text() -> crate::Result<String> {
    const LIMIT: usize = 16 * 1024;
    let mut bytes = Vec::new();
    io::stdin()
        .lock()
        .take((LIMIT + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > LIMIT {
        return Err(invalid("browser stdin exceeds 16 KiB").into());
    }
    String::from_utf8(bytes).map_err(|_| invalid("browser stdin must be UTF-8").into())
}

fn invalid(message: &str) -> BrowserError {
    BrowserError::InvalidRequest(message.into())
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct BrowserCli {
        #[command(flatten)]
        args: BrowserArgs,
    }

    #[test]
    fn browser_handoff_requires_an_exact_artifact_coordinate() {
        let block = BlockRef::for_kind(
            SessionId([1; 16]),
            &octoii_core::BlockKind::Artifact("screenshot".into()),
        );
        let parsed =
            BrowserCli::try_parse_from(["browser", "handoff", &block.to_string(), "--json"])
                .unwrap();
        assert!(parsed.args.json);
        assert!(
            matches!(parsed.args.command, Command::Handoff { block: selected } if selected == block)
        );
        assert!(
            BrowserCli::try_parse_from(["browser", "handoff", "https://example.test"]).is_err()
        );
        assert!(
            BrowserCli::try_parse_from([
                "browser",
                "handoff",
                &block.to_string(),
                "--persistent",
                "personal"
            ])
            .is_err()
        );
    }

    #[test]
    fn browser_cli_keeps_targets_and_approval_explicit() {
        let parsed = BrowserCli::try_parse_from([
            "browser", "open", "--client", "--port", "4000", "--preset", "mobile", "--json",
        ])
        .unwrap();
        assert!(parsed.args.json);
        let Command::Open(open) = parsed.args.command else {
            panic!("expected browser open")
        };
        assert!(open.client);
        assert_eq!(open.target.port, Some(4000));
        assert_eq!(open.viewport.viewport().unwrap().unwrap().width, 390);
        assert!(
            BrowserCli::try_parse_from([
                "browser",
                "open",
                "https://example.test",
                "--persistent",
                "personal",
            ])
            .is_err()
        );

        let handle = BrowserHandle {
            session: SessionId([2; 16]),
            id: [3; 16],
        };
        let digest = hex::encode(handle.eval_digest("page.title"));
        let parsed =
            BrowserCli::try_parse_from(["browser", "approve-eval", &handle.to_string(), &digest])
                .unwrap();
        assert!(
            matches!(parsed.args.command, Command::ApproveEval { handle: target, digest } if target == handle && digest == handle.eval_digest("page.title"))
        );
        assert!(
            BrowserCli::try_parse_from(["browser", "approve-eval", &handle.to_string(), "short"])
                .is_err()
        );
    }
}
