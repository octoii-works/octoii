use std::path::Path;

use clap::{Args, Subcommand};
use octoii_client::ReadProfile;
use octoii_core::catalog::{McpConfig, McpTransport};

use crate::{Result, connect};

#[derive(Args)]
pub(crate) struct Mcp {
    #[command(subcommand)]
    command: McpCommand,
}

#[derive(Subcommand)]
enum McpCommand {
    /// Save an MCP server configuration.
    Add {
        #[command(subcommand)]
        transport: McpAdd,
    },
    /// List configured MCP servers.
    List,
    /// Remove an MCP server configuration.
    Remove { name: String },
}

#[derive(Subcommand)]
enum McpAdd {
    /// Launch a local stdio server from an absolute program path.
    Stdio {
        name: String,
        program: String,
        #[arg(long, value_name = "KEY=VALUE", value_parser = parse_mcp_env)]
        env: Vec<(String, String)>,
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// Connect to a Streamable HTTP server.
    Http {
        name: String,
        endpoint: String,
        /// Name of a stored secret used as the bearer credential.
        #[arg(long)]
        bearer_secret: Option<String>,
    },
}

fn parse_mcp_env(value: &str) -> std::result::Result<(String, String), String> {
    let (name, value) = value
        .split_once('=')
        .filter(|(name, _)| !name.is_empty())
        .ok_or("expected an environment assignment in KEY=VALUE form")?;
    Ok((name.into(), value.into()))
}

impl Mcp {
    pub(crate) async fn run(self, directory: &Path) -> Result<()> {
        match self.command {
            McpCommand::Add { transport } => {
                let (name, transport) = transport.into_config();
                connect(directory)
                    .await?
                    .set_mcp(&name, &McpConfig { transport })
                    .await?;
            }
            McpCommand::List => {
                for (name, config) in ReadProfile::open(directory).await?.mcp_servers().await? {
                    let transport = match config.transport {
                        McpTransport::Stdio { .. } => "stdio",
                        McpTransport::Http { .. } => "http",
                    };
                    println!("{name}\t{transport}");
                }
            }
            McpCommand::Remove { name } => {
                connect(directory).await?.remove_mcp(&name).await?;
            }
        }
        Ok(())
    }
}

impl McpAdd {
    fn into_config(self) -> (String, McpTransport) {
        match self {
            Self::Stdio {
                name,
                program,
                env,
                args,
            } => (
                name,
                McpTransport::Stdio {
                    program,
                    args,
                    env: env.into_iter().collect(),
                },
            ),
            Self::Http {
                name,
                endpoint,
                bearer_secret,
            } => (
                name,
                McpTransport::Http {
                    endpoint,
                    bearer_secret,
                },
            ),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use octoii_daemon::Daemon;
    use octoii_runtime::LocalProfile;

    use super::*;
    use crate::{
        run,
        test_support::{args, with_daemon},
    };

    #[tokio::test]
    async fn mcp_commands_round_trip_stdio_and_http_and_list_during_daemon_execution() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        let profile = LocalProfile::init(path).await.unwrap();
        let daemon = Daemon::new(profile, None);
        let reader = ReadProfile::open(path).await.unwrap();
        with_daemon(&daemon, async {
            let program = path.join("fixture-mcp");
            let program = program.to_str().unwrap();
            run(args(
                path,
                &[
                    "mcp",
                    "add",
                    "stdio",
                    "local",
                    program,
                    "--env",
                    "EMPTY=",
                    "--env",
                    "FORMAT=a=b",
                    "--",
                    "--mode",
                    "stdio",
                    "--env",
                ],
            ))
            .await
            .unwrap();
            let endpoint = "https://service.example.invalid/mcp";
            run(args(
                path,
                &[
                    "mcp",
                    "add",
                    "http",
                    "remote",
                    endpoint,
                    "--bearer-secret",
                    "mcp-token",
                ],
            ))
            .await
            .unwrap();
            let configured = [
                (
                    "local".into(),
                    McpConfig {
                        transport: McpTransport::Stdio {
                            program: program.into(),
                            args: ["--mode", "stdio", "--env"].map(str::to_owned).into(),
                            env: [
                                ("EMPTY".into(), String::new()),
                                ("FORMAT".into(), "a=b".into()),
                            ]
                            .into(),
                        },
                    },
                ),
                (
                    "remote".into(),
                    McpConfig {
                        transport: McpTransport::Http {
                            endpoint: endpoint.into(),
                            bearer_secret: Some("mcp-token".into()),
                        },
                    },
                ),
            ]
            .into();
            assert!(LocalProfile::open(path).await.is_err());
            run(args(path, &["mcp", "list"])).await.unwrap();
            assert_eq!(reader.mcp_servers().await.unwrap(), configured);
            run(args(path, &["mcp", "remove", "remote"])).await.unwrap();
            assert_eq!(
                reader
                    .mcp_servers()
                    .await
                    .unwrap()
                    .keys()
                    .collect::<Vec<_>>(),
                ["local"]
            );
            run(args(path, &["mcp", "remove", "local"])).await.unwrap();
            run(args(path, &["mcp", "list"])).await.unwrap();
            assert!(reader.mcp_servers().await.unwrap().is_empty());
        })
        .await;
    }

    #[test]
    fn mcp_env_parser_rejects_missing_assignment_or_empty_name() {
        assert!(parse_mcp_env("MISSING").is_err());
        assert!(parse_mcp_env("=value").is_err());
        assert_eq!(
            parse_mcp_env("A=one=two").unwrap(),
            ("A".into(), "one=two".into())
        );
    }
}
