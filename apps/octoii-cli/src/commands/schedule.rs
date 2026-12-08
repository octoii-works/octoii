use std::{
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
};

use clap::{Args, Subcommand};
use serde::de::DeserializeOwned;
use {
    octoii_core::SessionId,
    octoii_core::schedule::{ScheduleId, ScheduleReply, ScheduleRequest, ScheduleView},
    octoii_protocol::syscall::{Syscall, SyscallReply},
};

use crate::Result;

#[derive(Args)]
pub(crate) struct ScheduleArgs {
    /// Emit a structured JSON result.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List schedules, next occurrences, and recent outcomes.
    List {
        #[arg(long)]
        session: Option<SessionId>,
    },
    /// Create a schedule from JSON. Pass - to read standard input.
    Create { path: PathBuf },
    /// Pause future occurrences.
    Pause {
        #[arg(long)]
        session: SessionId,
        id: ScheduleId,
    },
    /// Resume future occurrences.
    Resume {
        #[arg(long)]
        session: SessionId,
        id: ScheduleId,
    },
    /// Request one run under the existing schedule policy.
    Run {
        #[arg(long)]
        session: SessionId,
        id: ScheduleId,
    },
    /// Show recent occurrences of one schedule.
    History {
        #[arg(long)]
        session: SessionId,
        id: ScheduleId,
    },
    /// Remove a schedule and its queued occurrence.
    Rm {
        #[arg(long)]
        session: SessionId,
        id: ScheduleId,
    },
    /// Submit a previously signed webhook envelope from JSON.
    Webhook { path: PathBuf },
}

impl ScheduleArgs {
    pub(crate) async fn run(self, directory: &Path) -> Result<()> {
        let history = match &self.command {
            Command::History { id, .. } => Some(*id),
            _ => None,
        };
        let request = match self.command {
            Command::List { session } => ScheduleRequest::List { session },
            Command::History { session, .. } => ScheduleRequest::List {
                session: Some(session),
            },
            Command::Create { path } => ScheduleRequest::Create {
                schedule: read_json(&path)?,
            },
            Command::Pause { session, id } => ScheduleRequest::SetEnabled {
                session,
                id,
                enabled: false,
            },
            Command::Resume { session, id } => ScheduleRequest::SetEnabled {
                session,
                id,
                enabled: true,
            },
            Command::Run { session, id } => ScheduleRequest::Run { session, id },
            Command::Rm { session, id } => ScheduleRequest::Remove { session, id },
            Command::Webhook { path } => ScheduleRequest::SubmitWebhook {
                webhook: read_json(&path)?,
            },
        };
        let client = crate::commands::client(directory).await?;
        let SyscallReply::Schedule(reply) =
            client.call_syscall(Syscall::Schedule { request }).await?
        else {
            return Err(
                io::Error::new(io::ErrorKind::InvalidData, "expected schedule reply").into(),
            );
        };
        if let Some(id) = history {
            let ScheduleReply::List(rows) = reply else {
                return Err(io::Error::other("unexpected schedule history reply").into());
            };
            let row = rows
                .into_iter()
                .find(|row| row.schedule.id == id)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "schedule not found"))?;
            if self.json {
                println!("{}", serde_json::to_string(&row.recent)?);
            } else {
                for run in row.recent {
                    println!("{}\t{:?}", run.observed_ms, run.status);
                }
            }
        } else if self.json {
            println!("{}", serde_json::to_string(&reply)?);
        } else {
            match reply {
                ScheduleReply::List(rows) => rows.iter().for_each(print_view),
                ScheduleReply::Item(row) => print_view(&row),
                ScheduleReply::Removed => println!("Removed schedule"),
            }
        }
        Ok(())
    }
}

fn print_view(view: &ScheduleView) {
    let schedule = &view.schedule;
    let title: String = schedule
        .title
        .chars()
        .filter(|ch| !ch.is_control())
        .collect();
    let state = if schedule.enabled {
        "enabled"
    } else {
        "paused"
    };
    let next = view
        .next_at_ms
        .map_or_else(|| "−".into(), |time| time.to_string());
    println!(
        "{}\t{}\t{state}\t{next}\t{title}",
        schedule.id, schedule.host
    );
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    const LIMIT: u64 = 128 * 1024;
    let input: Box<dyn Read> = if path.as_os_str() == "-" {
        Box::new(io::stdin())
    } else {
        Box::new(File::open(path)?)
    };
    let mut bytes = Vec::new();
    input.take(LIMIT + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "schedule JSON exceeds its input budget",
        )
        .into());
    }
    Ok(serde_json::from_slice(&bytes)?)
}
