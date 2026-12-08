use std::{
    io::{self, Read, Write},
    path::Path,
};

use clap::{Args, Subcommand};
use octoii_client::client::OctoiiClient;
use octoii_core::{
    Cascade, DriverKind, GateError, HostId, ProcInstance, ProcRef, ProcState, ProcTarget,
    SendReceipt, SessionId, WaitMode,
};
use octoii_protocol::{
    syscall::{Syscall, SyscallReply},
    window::{BlockPlacement, BlockTarget, WindowAction},
};

use super::{approval::decide, client, invalid_reply, print_json};
use crate::Result;

mod spawn;
mod terminal;
use spawn::SpawnArgs;
use terminal::attach;

#[derive(Args)]
pub(crate) struct ProcArgs {
    #[command(subcommand)]
    command: ProcCommand,
}

#[derive(Args)]
struct WatchArgs {
    target: ProcRef,
    #[arg(long)]
    since: Option<u64>,
    /// Emit newline-delimited JSON even on a terminal.
    #[arg(long)]
    json: bool,
}

impl WatchArgs {
    async fn follow(self, client: &OctoiiClient) -> Result<()> {
        crate::proc_watch::run(client, self.target, self.since, self.json).await
    }
}

#[derive(Subcommand)]
enum ProcCommand {
    /// Start a command or agent in a Session.
    Spawn(Box<SpawnArgs>),
    /// Deliver text to a Proc or request approval for an exact input.
    Send {
        target: ProcRef,
        #[arg(required_unless_present = "stdin", conflicts_with = "stdin")]
        text: Option<String>,
        #[arg(long)]
        stdin: bool,
        #[arg(long = "artifact", conflicts_with = "approval_for")]
        artifacts: Vec<String>,
        #[arg(long)]
        fresh: bool,
        #[arg(long)]
        wait: bool,
        #[arg(long)]
        json: bool,
        #[arg(long, conflicts_with_all = ["fresh", "wait"])]
        approval_for: Option<HostId>,
    },
    /// Wait for any or all targets to settle.
    Wait {
        #[arg(required = true, num_args = 1..)]
        targets: Vec<ProcRef>,
        #[arg(long, conflicts_with = "all")]
        any: bool,
        #[arg(long)]
        all: bool,
        #[arg(long, value_name = "MILLISECONDS")]
        timeout: Option<u64>,
        #[arg(long)]
        json: bool,
    },
    /// Read structured entries or a terminal snapshot and metadata.
    Read {
        target: ProcRef,
        #[arg(long)]
        since: Option<u64>,
        #[arg(long, default_value_t = 0)]
        history: usize,
        #[arg(long)]
        json: bool,
        /// Read committed settled PTY snapshots.
        #[arg(long)]
        snapshots: bool,
        /// Request a settled PTY snapshot now.
        #[arg(long, conflicts_with = "snapshots")]
        capture: bool,
        /// Read the finished remote Worktree diff without applying it.
        #[arg(long, conflicts_with_all = ["since", "history", "snapshots", "capture"])]
        diff: bool,
    },
    /// Stop the target and optionally its entire descendant tree.
    Stop {
        target: ProcRef,
        #[arg(long)]
        cascade: bool,
        #[arg(long)]
        json: bool,
    },
    /// Follow structured entries and open the Inline companion on a terminal.
    Watch(WatchArgs),
    /// Follow a live terminal. Press Ctrl+] to detach.
    Attach {
        target: ProcRef,
        #[arg(long)]
        observe: bool,
        #[arg(long)]
        json: bool,
    },
    /// Review and sign approval for one Session ticket.
    Approve { ticket: String },
    /// Review and sign denial for one Session ticket.
    Deny { ticket: String },
    /// List processes visible to the caller.
    List {
        #[arg(long)]
        session: Option<SessionId>,
        #[arg(long)]
        json: bool,
    },
}

impl ProcArgs {
    pub(crate) async fn run(self, directory: &Path) -> Result<()> {
        let client = client(directory).await?;
        let json = match &self.command {
            ProcCommand::Send { json, .. }
            | ProcCommand::Wait { json, .. }
            | ProcCommand::Read { json, .. }
            | ProcCommand::Stop { json, .. }
            | ProcCommand::List { json, .. } => *json,
            ProcCommand::Spawn(args) => args.json,
            _ => false,
        };
        let result = self.execute(&client).await;
        if let Err(error) = &result
            && let Some(gate) = remote_gate(error.as_ref())
            && (json
                || matches!(
                    gate,
                    GateError::ProcBlocked { .. } | GateError::ChildQuotaExceeded { .. }
                ))
        {
            eprintln!("{}", serde_json::to_string(gate)?);
            return Err(Box::new(crate::CommandExit(
                if matches!(gate, GateError::ProcBlocked { .. }) {
                    2
                } else {
                    1
                },
            )));
        }
        result
    }

    async fn execute(self, client: &OctoiiClient) -> Result<()> {
        let (call, json, show) = match self.command {
            ProcCommand::Spawn(args) => {
                let (json, show) = (args.json, args.show);
                let call = args.into_syscall()?;
                if show && matches!(call, Syscall::SpawnRemote(_)) {
                    return Err(GateError::Unsupported(
                        "remote pipe output has no window surface".into(),
                    )
                    .into());
                }
                (call, json, show)
            }
            ProcCommand::Watch(args) => return args.follow(client).await,
            ProcCommand::Send {
                target,
                text,
                stdin,
                artifacts,
                fresh,
                wait,
                json,
                approval_for,
            } => {
                let text = if stdin {
                    read_input()?
                } else {
                    text.ok_or_else(invalid_reply)?
                };
                let call = if let Some(approver) = approval_for {
                    Syscall::RequestApproval {
                        target,
                        approver,
                        text,
                    }
                } else {
                    Syscall::Send {
                        target: ProcTarget::Ref(target),
                        text,
                        artifacts,
                        fresh,
                        wait,
                    }
                };
                (call, json, false)
            }
            ProcCommand::Wait {
                targets,
                any,
                all: _,
                timeout,
                json,
            } => (
                Syscall::Wait {
                    targets,
                    mode: if any { WaitMode::Any } else { WaitMode::All },
                    timeout_ms: timeout,
                },
                json,
                false,
            ),
            ProcCommand::Read {
                target,
                since,
                history,
                json,
                snapshots,
                capture,
                diff,
            } => {
                let call = if let Some(hash) = target.handle.strip_prefix("artifact:") {
                    if since.is_some() || history != 0 || snapshots || capture || diff {
                        return Err(GateError::InvalidRequest(
                            "artifact reads do not accept terminal options".into(),
                        )
                        .into());
                    }
                    let mut digest = [0; 32];
                    hex::decode_to_slice(hash, &mut digest)?;
                    Syscall::ReadArtifact {
                        session: None,
                        host: target.host,
                        digest,
                    }
                } else if diff {
                    Syscall::ReadWorktreeDiff { target }
                } else if snapshots || capture {
                    let target = proc_instance(client, target).await?;
                    if snapshots {
                        Syscall::PtySnapshots {
                            target,
                            after: since,
                        }
                    } else {
                        Syscall::PublishPtySnapshot { target }
                    }
                } else {
                    Syscall::Read {
                        target,
                        since,
                        history_lines: history,
                    }
                };
                (call, json, false)
            }
            ProcCommand::Stop {
                target,
                cascade,
                json,
            } => (
                Syscall::Stop {
                    target,
                    cascade: if cascade { Cascade::All } else { Cascade::No },
                },
                json,
                false,
            ),
            ProcCommand::Attach {
                target,
                observe,
                json,
            } => {
                return attach(client, target, observe, json).await;
            }
            ProcCommand::Approve { ticket } => return decide(client, ticket, true).await,
            ProcCommand::Deny { ticket } => return decide(client, ticket, false).await,
            ProcCommand::List { session, json } => (Syscall::List { session }, json, false),
        };
        match client.call_syscall(call).await? {
            SyscallReply::Spawned(record) => {
                if json {
                    print_json(&record)?;
                } else if matches!(
                    record.driver,
                    DriverKind::RemoteCommand | DriverKind::RemoteTerminal
                ) {
                    println!(
                        "{}/{}",
                        record.host,
                        record.name.as_deref().unwrap_or(&record.display_ref)
                    );
                } else {
                    println!("{}", record.id);
                }
                if show {
                    let reference = ProcRef::local(record.id.to_string());
                    let target = if record.driver.has_entries() {
                        BlockTarget::Agent(reference)
                    } else {
                        BlockTarget::Terminal(reference)
                    };
                    client
                        .window_action(WindowAction::Open {
                            session: record.session_id,
                            target,
                            place: BlockPlacement::Right,
                            focus: Some(false),
                        })
                        .await?;
                }
                if record.state == ProcState::Unknown {
                    return Err(Box::new(crate::CommandExit(1)));
                }
            }
            SyscallReply::Processes(records) => print_json(&records)?,
            SyscallReply::Entries(page) => print_json(&page)?,
            SyscallReply::ArtifactData(bytes) => {
                if json {
                    print_json(&bytes)?;
                } else {
                    io::stdout().write_all(&bytes)?;
                }
            }

            SyscallReply::PtySnapshots(page) => print_json(&page)?,
            SyscallReply::PtySnapshotPublished(receipt) => print_json(&receipt)?,
            SyscallReply::Approval(ticket) => {
                print_json(&serde_json::json!({
                    "locator": format!("{}/{}", ticket.session, hex::encode(ticket.id.0)),
                    "ticket": ticket,
                }))?;
            }
            SyscallReply::Sent(receipt) => {
                print_json(&receipt)?;
                require_delivery(receipt)?;
            }
            SyscallReply::Waited(waited) => {
                print_json(&waited)?;
                let records = waited.processes;
                if records
                    .iter()
                    .any(|record| matches!(record.state, ProcState::Blocked { .. }))
                {
                    for record in &records {
                        if matches!(record.state, ProcState::Blocked { .. }) {
                            eprintln!(
                                "{}",
                                serde_json::to_string(&GateError::ProcBlocked {
                                    ticket_id: record.state.blocked_ticket().map(str::to_owned),
                                })?
                            );
                        }
                    }
                    return Err(Box::new(crate::CommandExit(2)));
                }
                if waited
                    .turn
                    .is_some_and(|turn| turn.outcome != octoii_core::NoticeKind::Completed)
                    || records.iter().any(|record| {
                        !matches!(
                            record.state,
                            ProcState::Idle | ProcState::Exited { code: Some(0) }
                        )
                    })
                {
                    return Err(Box::new(crate::CommandExit(1)));
                }
            }
            SyscallReply::Pipe(read) => print_json(&read)?,
            SyscallReply::WorktreeDiff(diff) if json => print_json(&diff)?,
            SyscallReply::WorktreeDiff(diff) => print!("{}", diff.patch),
            SyscallReply::Terminal(read) if json => print_json(&read)?,
            SyscallReply::Terminal(read) => {
                let screen = read.screen;
                if let Some(history) = screen.history_tail.filter(|history| !history.is_empty()) {
                    println!("{history}");
                }
                for fragment in read.fragments {
                    println!("{}", fragment.text);
                }
                println!("{}", screen.visible_text);
                if let Some(reason) = screen.incomplete_reason {
                    eprintln!("Partial terminal read ({reason:?})");
                }
                if read.scrollback_gap {
                    eprintln!("Some requested scrollback is unavailable");
                }
            }
            SyscallReply::Stopped(instances) => print_json(&instances)?,
            _ => return Err(invalid_reply()),
        }
        Ok(())
    }
}

fn remote_gate<'a>(error: &'a (dyn std::error::Error + 'static)) -> Option<&'a GateError> {
    use {octoii_client::client::RpcClientError, octoii_protocol::rpc::RpcError};
    match error.downcast_ref::<RpcClientError>() {
        Some(RpcClientError::Remote(error)) => match error.as_ref() {
            RpcError::Gate(gate) => Some(gate),
            _ => None,
        },
        _ => None,
    }
}

fn read_input() -> Result<String> {
    const MAX: u64 = 128 * 1024;
    let mut input = String::new();
    io::stdin().take(MAX + 1).read_to_string(&mut input)?;
    if input.len() as u64 > MAX {
        return Err(
            GateError::InvalidRequest("standard input exceeds the input budget".into()).into(),
        );
    }
    Ok(input)
}

async fn proc_instance(client: &OctoiiClient, target: ProcRef) -> Result<ProcInstance> {
    let SyscallReply::Process(record) = client.call_syscall(Syscall::Get { target }).await? else {
        return Err(invalid_reply());
    };
    Ok(record.instance())
}

fn require_delivery(receipt: SendReceipt) -> Result<()> {
    match receipt {
        SendReceipt::Written | SendReceipt::Queued => Ok(()),
        SendReceipt::Cancelled(reason) => {
            Err(io::Error::other(format!("input was cancelled ({reason:?})")).into())
        }
        SendReceipt::PendingTimeout => {
            Err(io::Error::new(io::ErrorKind::TimedOut, "input is still pending").into())
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::{Cli, Command};
    use octoii_core::{AccessMode, Capability, ProcIsolation, ProcKind, SkillPrompt, WorkMode};

    #[test]
    fn spawn_preserves_program_arguments_and_explicit_agent_grants() {
        let session = SessionId([9; 16]).to_string();
        let cli = Cli::try_parse_from([
            "octoii",
            "proc",
            "spawn",
            "--session",
            &session,
            "--kind",
            "agent",
            "--profile",
            "reviewer",
            "--grant-spawn",
            "--grant-artifact-write",
            "--no-skill-prompt",
            "--",
            "review",
            "--version",
        ])
        .unwrap();
        let Command::Proc(ProcArgs {
            command: ProcCommand::Spawn(args),
        }) = cli.command
        else {
            panic!("expected proc spawn");
        };
        let Syscall::Spawn { session, spec } = args.into_syscall().unwrap() else {
            panic!("expected spawn syscall");
        };
        assert_eq!(session, SessionId([9; 16]));
        assert_eq!(spec.kind, ProcKind::Agent);
        assert_eq!(spec.program, "review");
        assert_eq!(spec.args, ["--version"]);
        assert_eq!(spec.driver, DriverKind::Pty { agent: None });
        assert!(spec.granted_caps.contains(&Capability::Spawn));
        assert!(spec.granted_caps.contains(&Capability::WriteArtifact));
        assert_eq!(spec.skill_prompt, SkillPrompt::Disabled);
    }

    #[test]
    fn plan_launch_requests_read_only_builtin() {
        let session = SessionId([9; 16]).to_string();
        let cli = Cli::try_parse_from([
            "octoii",
            "proc",
            "spawn",
            "--session",
            &session,
            "--kind",
            "agent",
            "--builtin",
            "--plan",
        ])
        .unwrap();
        let Command::Proc(ProcArgs {
            command: ProcCommand::Spawn(args),
        }) = cli.command
        else {
            panic!("expected proc spawn");
        };
        let Syscall::Spawn { spec, .. } = args.into_syscall().unwrap() else {
            panic!("expected spawn syscall");
        };
        assert_eq!(spec.driver, DriverKind::Builtin);
        assert_eq!(
            (spec.work_mode, spec.access_mode),
            (WorkMode::Plan, AccessMode::ReadOnly)
        );
        assert!(
            Cli::try_parse_from([
                "octoii",
                "proc",
                "spawn",
                "--session",
                &session,
                "--kind",
                "agent",
                "--plan",
                "--",
                "/bin/sh",
            ])
            .is_err()
        );
    }

    #[test]
    fn remote_spawn_rejects_unsupported_access_and_grants() {
        let session = SessionId([3; 16]).to_string();
        for options in [
            &["--access", "read-only"][..],
            &["--grant-spawn"][..],
            &["--sync-dirty"][..],
        ] {
            let command = [
                "octoii",
                "proc",
                "spawn",
                "--session",
                &session,
                "--host",
                "vps",
                "--checkout",
                "/repo",
            ]
            .into_iter()
            .chain(options.iter().copied())
            .chain(["--", "/bin/sh"]);
            let cli = Cli::try_parse_from(command).unwrap();
            let Command::Proc(ProcArgs {
                command: ProcCommand::Spawn(args),
            }) = cli.command
            else {
                panic!("expected remote spawn");
            };
            assert!(args.into_syscall().is_err());
        }
    }

    #[test]
    fn remote_spawn_carries_explicit_worktree_and_dirty_transfer() {
        let session = SessionId([3; 16]).to_string();
        let cli = Cli::try_parse_from([
            "octoii",
            "proc",
            "spawn",
            "--session",
            &session,
            "--host",
            "vps",
            "--checkout",
            "/repo",
            "--isolation",
            "worktree",
            "--sync-dirty",
            "--base-ref",
            "main",
            "--",
            "/bin/sh",
        ])
        .unwrap();
        let Command::Proc(ProcArgs {
            command: ProcCommand::Spawn(args),
        }) = cli.command
        else {
            panic!("expected remote spawn");
        };
        let Syscall::SpawnRemote(request) = args.into_syscall().unwrap() else {
            panic!("expected remote request");
        };
        assert!(request.sync_dirty);
        assert_eq!(
            request.isolation,
            ProcIsolation::Worktree {
                base_ref: Some("main".into())
            }
        );
        assert!(
            Cli::try_parse_from([
                "octoii", "proc", "read", "vps/task", "--diff", "--since", "1"
            ])
            .is_err()
        );
    }

    #[test]
    fn parses_pipeline_and_recursive_stop() {
        let cli = Cli::try_parse_from([
            "octoii",
            "proc",
            "send",
            "vps/reviewer",
            "--stdin",
            "--fresh",
            "--wait",
            "--json",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Command::Proc(ProcArgs {
                command: ProcCommand::Send {
                    stdin: true,
                    fresh: true,
                    wait: true,
                    json: true,
                    ..
                },
            })
        ));
        let cli = Cli::try_parse_from(["octoii", "proc", "stop", "reviewer", "--cascade"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Proc(ProcArgs {
                command: ProcCommand::Stop { cascade: true, .. },
            })
        ));
        for legacy in ["get", "ls", "kill", "entries", "spawn-remote"] {
            assert!(Cli::try_parse_from(["octoii", "proc", legacy, "reviewer"]).is_err());
        }
    }
}
