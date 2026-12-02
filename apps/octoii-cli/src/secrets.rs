use std::{
    io::{self, IsTerminal, Read},
    path::Path,
};

use crate::{Result, connect};
use clap::{Args, Subcommand};
use octoii_client::ReadProfile;

#[derive(Args)]
pub(crate) struct Secrets {
    #[command(subcommand)]
    command: SecretCommand,
}

#[derive(Subcommand)]
enum SecretCommand {
    /// Save a credential read from standard input.
    Set { name: String },
    /// List credential names.
    List,
}

impl Secrets {
    pub(crate) async fn run(self, directory: &Path) -> Result<()> {
        self.run_with_reader(directory, read_secret).await
    }

    pub(crate) async fn run_with_reader(
        self,
        directory: &Path,
        read: impl FnOnce() -> Result<String>,
    ) -> Result<()> {
        match self.command {
            SecretCommand::Set { name } => {
                let value = read()?;
                connect(directory)
                    .await?
                    .set_secret(&name, value.into())
                    .await?;
            }
            SecretCommand::List => {
                for name in ReadProfile::open(directory).await?.secret_names().await? {
                    println!("{name}");
                }
            }
        }
        Ok(())
    }
}

fn read_secret() -> Result<String> {
    let stdin = io::stdin();
    let mut value = if stdin.is_terminal() {
        rpassword::prompt_password("Secret: ")?
    } else {
        let mut buf = String::new();
        stdin.lock().read_to_string(&mut buf)?;
        buf
    };
    value.truncate(value.trim_end_matches(['\r', '\n']).len());
    if value.is_empty() {
        return Err(
            io::Error::new(io::ErrorKind::InvalidInput, "provide a non-empty secret").into(),
        );
    }
    Ok(value)
}
