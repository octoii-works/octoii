use std::{
    io,
    net::SocketAddr,
    path::{Path, PathBuf},
};

use clap::{Args, Subcommand};
#[cfg(any(target_os = "macos", all(test, unix)))]
use octoii_client::ReadProfile;
use octoii_client::RuntimeHandle;
use octoii_daemon::{Daemon, TunnelServeConfig};
use octoii_runtime::LocalProfile;

use crate::Result;

#[derive(Args)]
pub(crate) struct DaemonArgs {
    #[arg(long, value_name = "URL")]
    sync: Option<String>,
    #[arg(long = "relay", value_name = "URL")]
    relays: Vec<String>,
    #[arg(long, value_name = "LOOPBACK:PORT")]
    webhook_listen: Option<SocketAddr>,
    /// Serve the signed thread projection and MCP on a loopback address.
    #[cfg(feature = "control-plane")]
    #[arg(long, value_name = "LOOPBACK:PORT")]
    control_plane_listen: Option<SocketAddr>,
    #[command(subcommand)]
    command: Option<DaemonCommand>,
}

#[derive(Debug, Eq, PartialEq, Subcommand)]
enum DaemonCommand {
    /// Show the local daemon and macOS LaunchAgent status.
    Status,
    /// Install and start the macOS LaunchAgent. OCTOII_DAEMON can select its launcher.
    Install,
    /// Stop and remove the macOS LaunchAgent.
    Uninstall,
}

impl DaemonArgs {
    pub(crate) async fn run(self, directory: &Path) -> Result<()> {
        let Self {
            sync,
            relays,
            webhook_listen,
            #[cfg(feature = "control-plane")]
            control_plane_listen,
            command,
        } = self;
        if let Some(command) = command {
            #[cfg(feature = "control-plane")]
            if control_plane_listen.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "--control-plane-listen is a foreground daemon option",
                )
                .into());
            }
            if sync.is_some() || !relays.is_empty() || webhook_listen.is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "--sync, --relay, and --webhook-listen are foreground daemon options",
                )
                .into());
            }
            return daemon_command(directory, command).await;
        }
        let tunnel = TunnelServeConfig {
            relays,
            ..TunnelServeConfig::default()
        };
        let profile = LocalProfile::open(directory).await?;
        Box::pin(daemon(
            profile,
            sync,
            tunnel,
            webhook_listen,
            #[cfg(feature = "control-plane")]
            control_plane_listen,
        ))
        .await
    }
}

pub(crate) fn launcher() -> io::Result<PathBuf> {
    std::env::var_os("OCTOII_DAEMON")
        .map(PathBuf::from)
        .map_or_else(std::env::current_exe, Ok)
}

#[cfg(unix)]
async fn connect_daemon(directory: &Path) -> Result<Option<RuntimeHandle>> {
    match RuntimeHandle::connect_daemon(directory).await {
        Ok(runtime) => Ok(Some(runtime)),
        Err(octoii_client::Error::DaemonUnavailable(_)) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[cfg(not(unix))]
async fn connect_daemon(_: &Path) -> Result<Option<RuntimeHandle>> {
    Ok(None)
}

async fn daemon_command(directory: &Path, command: DaemonCommand) -> Result<()> {
    match command {
        DaemonCommand::Status => {
            if let Some(runtime) = connect_daemon(directory).await? {
                let status = runtime.daemon_status().await?;
                println!(
                    "Daemon running (PID {}, device {}, IPC {}, {})",
                    status.pid,
                    hex::encode(status.device.0),
                    status.protocol_version,
                    status.build
                );
            } else {
                println!("Daemon stopped");
            }
            #[cfg(target_os = "macos")]
            {
                let status = octoii_client::launchd::status()?;
                let state = match (status.installed, status.loaded) {
                    (true, true) => "installed and loaded",
                    (true, false) => "installed",
                    (false, true) => "loaded",
                    (false, false) => "absent",
                };
                println!("LaunchAgent {state} ({})", status.plist.display());
            }
        }
        #[cfg(target_os = "macos")]
        DaemonCommand::Install => {
            ReadProfile::open(directory).await?;
            if !octoii_client::launchd::status()?.loaded
                && connect_daemon(directory).await?.is_some()
            {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "stop the running daemon for this profile before installing the LaunchAgent",
                )
                .into());
            }
            octoii_client::launchd::install(directory, &launcher()?)?;
            println!("LaunchAgent installed");
        }
        #[cfg(target_os = "macos")]
        DaemonCommand::Uninstall => {
            octoii_client::launchd::uninstall()?;
            println!("LaunchAgent removed");
        }
        #[cfg(not(target_os = "macos"))]
        DaemonCommand::Install | DaemonCommand::Uninstall => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "daemon install and uninstall require macOS. Use octoii daemon to run in the foreground.",
            )
            .into());
        }
    }
    Ok(())
}

async fn daemon(
    profile: LocalProfile,
    endpoint: Option<String>,
    tunnel: TunnelServeConfig,
    webhook_listen: Option<SocketAddr>,
    #[cfg(feature = "control-plane")] control_plane_listen: Option<SocketAddr>,
) -> Result<()> {
    let client = endpoint
        .as_deref()
        .map(octoii_runtime::sync_client)
        .transpose()?;
    let (webhook, inbox) = match webhook_listen {
        Some(address) => {
            let (service, inbox) = octoii_daemon::WebhookService::bind(address, &profile).await?;
            (Some(service), Some(inbox))
        }
        None => (None, None),
    };
    #[cfg(feature = "control-plane")]
    let control_plane = match control_plane_listen {
        Some(address) => Some(octoii_daemon::ControlPlaneService::bind(address, &profile).await?),
        None => None,
    };
    let daemon = Daemon::new(profile, client);
    let ingest = async {
        match webhook {
            Some(service) => service.serve().await,
            None => std::future::pending().await,
        }
    };
    #[cfg(feature = "control-plane")]
    let ingest = async {
        let projection = async {
            match control_plane {
                Some(service) => service.serve().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            result = ingest => result,
            result = projection => result,
        }
    };
    tokio::select! {
        result = Box::pin(daemon.run(tunnel, inbox)) => result?,
        result = ingest => result?,
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use std::time::Duration;

    use clap::Parser;
    use octoii_client::{NewThread, ipc::SOCKET_NAME};
    use octoii_core::{agent::ThreadEvent, catalog::ThreadSummary, llm::ReasoningEffort};

    use super::*;
    use crate::{
        Cli, Command, run,
        test_support::{args, with_daemon},
    };

    #[tokio::test]
    async fn daemon_accepts_lifecycle_commands_and_separates_foreground_options() {
        let path = Path::new("/tmp");
        for (subcommand, expected) in [
            ("status", DaemonCommand::Status),
            ("install", DaemonCommand::Install),
            ("uninstall", DaemonCommand::Uninstall),
        ] {
            let cli = args(path, &["daemon", subcommand]);
            assert!(matches!(
                cli.command,
                Command::Daemon(DaemonArgs { command: Some(command), .. }) if command == expected
            ));
        }
        assert!(Cli::try_parse_from(["octoii", "daemon", "--data-dir", "/tmp", "status"]).is_ok());
        let invalid = args(path, &["daemon", "--relay", "https://x.invalid", "status"]);
        assert!(
            run(invalid)
                .await
                .unwrap_err()
                .to_string()
                .contains("foreground")
        );
    }

    #[test]
    fn parses_foreground_tunnel_relays() {
        let relay = "https://relay.example.invalid";
        let cli = args(Path::new("/tmp"), &["daemon", "--relay", relay]);
        assert!(matches!(
            cli.command,
            Command::Daemon(DaemonArgs { relays, command: None, .. }) if relays == [relay]
        ));
    }

    #[test]
    fn daemon_listener_requires_the_control_plane_feature() {
        let cli = Cli::try_parse_from([
            "octoii",
            "daemon",
            "--control-plane-listen",
            "127.0.0.1:7171",
        ]);
        #[cfg(feature = "control-plane")]
        assert!(matches!(
            cli.unwrap().command,
            Command::Daemon(DaemonArgs { control_plane_listen: Some(address), command: None, .. })
                if address == "127.0.0.1:7171".parse::<SocketAddr>().unwrap()
        ));
        #[cfg(not(feature = "control-plane"))]
        assert!(
            matches!(cli, Err(error) if error.kind() == clap::error::ErrorKind::UnknownArgument)
        );
    }

    #[tokio::test]
    async fn cli_reads_and_writes_through_a_running_daemon() {
        use std::sync::Arc;

        use octoii_ai::{
            drivers,
            models::{Host, Models, Provider},
        };
        use octoii_core::llm::{
            Credential, CredentialStore, Credentials, MockTransport, catalogue,
        };
        let model = "openrouter/deepseek/deepseek-v4.1-flash-1017";

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        let profile = LocalProfile::init(path).await.unwrap();
        let device = profile.device_id();
        let credentials = Arc::new(CredentialStore::default());
        credentials
            .keep(
                "openrouter",
                &Credential::ApiKey {
                    api_key: "cli-test".into(),
                },
            )
            .unwrap();
        let transport = Arc::new(MockTransport::default());
        transport.responses.lock().unwrap().push_back(vec![
            concat!(
                "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"message\",\"id\":\"m\",\"role\":\"assistant\",\"content\":[]}}\n\n",
                "data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"daemon answer\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"r\",\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"id\":\"m\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"daemon answer\"}]}],\"usage\":{\"input_tokens\":2,\"output_tokens\":2}}}\n\n",
            )
            .into(),
        ]);
        let models = Arc::new(Models::new(
            Host {
                credentials,
                transport: transport.clone(),
                new_id: Arc::new(|| "cli-test".into()),
                clock: Arc::new(|| 0),
            },
            vec![Provider::of(Arc::new(drivers::OPENROUTER))],
            catalogue::bundled(),
        ));
        let daemon = Daemon::new(profile, None).with_models(models);
        let reader = ReadProfile::open(path).await.unwrap();
        with_daemon(&daemon, async {
            let runtime = connect_daemon(path).await.unwrap().expect("daemon running");
            let status = runtime.daemon_status().await.unwrap();
            assert_eq!(status.device, device);
            assert!(LocalProfile::open(path).await.is_err());

            run(args(
                path,
                &["config", "model", model, "--reasoning", "low"],
            ))
            .await
            .unwrap();
            let preferences = reader.preferences().await.unwrap();
            assert_eq!(preferences.model(), model);
            assert_eq!(preferences.reasoning_for(model), Some(ReasoningEffort::Low));
            assert_eq!(preferences.reasoning_for("openai/gpt-6.1-sol"), None);
            run(args(path, &["new", "--title", "Created in the daemon"]))
                .await
                .unwrap();
            let thread = reader.threads().await.unwrap().pop().unwrap();
            run(args(path, &["chat", &thread.id, "Say hello"]))
                .await
                .unwrap();
            assert!(reader.history(&thread.id).await.unwrap().iter().any(
                |(_, event)| matches!(event, ThreadEvent::AssistantTurn(answer) if answer.text == "daemon answer")
            ));
            let body: serde_json::Value =
                serde_json::from_slice(transport.requests.lock().unwrap()[0].body()).unwrap();
            assert_eq!(body["model"], "deepseek/deepseek-v4.1-flash-1017");
            assert_eq!(body["reasoning"]["effort"], "low");

            let Command::Secrets(secrets) = args(path, &["secrets", "set", "mcp-test"]).command else {
                panic!("expected secrets command");
            };
            secrets.run_with_reader(path, || Ok("test credential".into())).await.unwrap();
            run(args(path, &["secrets", "list"])).await.unwrap();
            assert_eq!(reader.secret_names().await.unwrap(), ["mcp-test"]);

            run(args(
                path,
                &[
                    "mcp",
                    "add",
                    "http",
                    "test-server",
                    "https://mcp.example.invalid",
                    "--bearer-secret",
                    "mcp-test",
                ],
            ))
            .await
            .unwrap();
            run(args(path, &["mcp", "list"])).await.unwrap();
            assert!(
                reader
                    .mcp_servers()
                    .await
                    .unwrap()
                    .contains_key("test-server")
            );
            run(args(path, &["mcp", "remove", "test-server"]))
                .await
                .unwrap();
            assert!(reader.mcp_servers().await.unwrap().is_empty());

            let view = commit_test_view(daemon.profile(), &thread).await;
            run(args(path, &["threads"])).await.unwrap();
            run(args(path, &["views", &thread.id])).await.unwrap();
            assert_eq!(reader.views(&thread.id).await.unwrap(), [view]);
        }).await;
        assert!(!path.join(SOCKET_NAME).exists());
    }

    #[tokio::test]
    async fn cli_does_not_fall_back_after_daemon_protocol_failure() {
        use tokio::{io::AsyncWriteExt, net::UnixListener};

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        drop(LocalProfile::init(path).await.unwrap());
        let listener = UnixListener::bind(path.join(SOCKET_NAME)).unwrap();
        let fake_daemon = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket.write_u32(0).await.unwrap();
        };
        let ((), result) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(fake_daemon, run(args(path, &["new"])))
        })
        .await
        .unwrap();
        assert!(result.is_err());
        assert!(
            ReadProfile::open(path)
                .await
                .unwrap()
                .threads()
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn read_commands_observe_new_commits_while_a_live_daemon_holds_the_writer_lock() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        let profile = LocalProfile::init(path).await.unwrap();
        let _first = profile
            .create_thread(NewThread {
                title: "first".into(),
                model: "unconfigured/model".into(),
                workspace: None,
                mode: octoii_core::permissions::Mode::Default,
            })
            .await
            .unwrap();
        let reader = ReadProfile::open(path).await.unwrap();
        let daemon = Daemon::new(profile, None);
        with_daemon(&daemon, async {
            assert!(LocalProfile::open(path).await.is_err());
            let thread = daemon
                .profile()
                .create_thread(NewThread {
                    title: "new concurrent result".into(),
                    model: "unconfigured/model".into(),
                    workspace: None,
                    mode: octoii_core::permissions::Mode::Default,
                })
                .await
                .unwrap();
            let scope = daemon.profile().scope(thread.scope_id).unwrap();
            assert!(std::sync::Arc::ptr_eq(
                scope.reader().cache(),
                daemon.profile().cache()
            ));
            let view = commit_test_view(daemon.profile(), &thread).await;
            assert_eq!(reader.threads().await.unwrap().len(), 2);
            assert_eq!(reader.search("concurrent").await.unwrap()[0].id, thread.id);
            assert_eq!(reader.views(&thread.id).await.unwrap()[0], view);
            let scope = reader.scope(thread.scope_id).unwrap();
            assert!(std::sync::Arc::ptr_eq(scope.cache(), reader.cache()));
            run(args(path, &["threads"])).await.unwrap();
            run(args(path, &["views", &thread.id])).await.unwrap();
            run(args(path, &["search", "concurrent"])).await.unwrap();
            run(args(path, &["devices"])).await.unwrap();
        })
        .await;
    }

    async fn commit_test_view(
        profile: &LocalProfile,
        thread: &ThreadSummary,
    ) -> octoii_core::view::DurableView {
        use octoii_core::view::{DurableView, SurfaceContent, ViewPayload};

        let view = DurableView {
            id: "live".into(),
            title: "new view".into(),
            revision: 1,
            open: true,
            content: ViewPayload::Surface(SurfaceContent::Detail {
                summary: None,
                markdown: "committed while daemon runs".into(),
                metadata: vec![],
            }),
        };
        let scope = profile.scope(thread.scope_id).unwrap();
        let mut tx = scope.begin().await.unwrap();
        tx.put(
            octoii_core::schema::view_key(&view.id),
            octoii_core::schema::encode(&view).unwrap(),
        )
        .unwrap();
        let at = profile.commit_time(tx.snapshot()).unwrap();
        scope
            .commit(tx, at, siphon_store::Durability::FullSync)
            .await
            .unwrap();
        view
    }
}
