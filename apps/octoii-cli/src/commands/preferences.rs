use std::{
    io::{self, Read},
    path::Path,
};

use clap::{Args, Subcommand};
use {
    octoii_core::Preferences,
    octoii_protocol::syscall::{Syscall, SyscallReply},
};

#[derive(Args)]
pub(crate) struct PreferencesArgs {
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
enum Action {
    /// Read the current encrypted profile preferences.
    Get,
    /// Replace preferences with a JSON document supplied on standard input.
    Set {
        #[arg(long, required = true)]
        stdin: bool,
    },
}

impl PreferencesArgs {
    pub(crate) async fn run(self, directory: &Path) -> crate::Result<()> {
        let syscall = match self.action {
            Action::Get => Syscall::Preferences,
            Action::Set { .. } => {
                let mut bytes = Vec::new();
                io::stdin().take(16 * 1024 + 1).read_to_end(&mut bytes)?;
                if bytes.len() > 16 * 1024 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "preferences exceed 16 KiB",
                    )
                    .into());
                }
                let preferences: Preferences = serde_json::from_slice(&bytes)?;
                preferences.validate()?;
                Syscall::SetPreferences(preferences)
            }
        };
        let client = crate::commands::client(directory).await?;
        let SyscallReply::Preferences(preferences) = client.call_syscall(syscall).await? else {
            return Err(io::Error::other("unexpected profile preferences reply").into());
        };
        println!("{}", serde_json::to_string_pretty(&preferences)?);
        Ok(())
    }
}
