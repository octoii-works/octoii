use std::path::{Path, PathBuf};

use clap::Args;
use octoii_client::{NewThread, ReadProfile};
use octoii_core::{catalog::ThreadSummary, permissions::Mode};

use crate::{Result, connect};

#[derive(Args)]
pub(crate) struct New {
    #[arg(long, conflicts_with = "workspace_id")]
    workspace: Option<PathBuf>,
    /// Attach an existing workspace by ID.
    #[arg(long)]
    workspace_id: Option<String>,
    /// Bind a host-local external account using its non-sensitive JSON descriptor.
    #[cfg(feature = "harnesses")]
    #[arg(long, requires = "workspace_id", conflicts_with = "workspace")]
    harness_descriptor: Option<PathBuf>,
    /// Model reference. Uses the profile default when omitted.
    #[arg(long)]
    model: Option<String>,
    #[arg(long, default_value = "New thread")]
    title: String,
    #[arg(long, default_value = "default")]
    mode: Mode,
}

impl New {
    pub(crate) async fn run(self, directory: &Path) -> Result<()> {
        let Self {
            workspace,
            workspace_id,
            model,
            title,
            mode,
            #[cfg(feature = "harnesses")]
            harness_descriptor,
        } = self;
        let runtime = connect(directory).await?;
        #[cfg(feature = "harnesses")]
        if let Some(path) = harness_descriptor {
            let descriptor = serde_json::from_slice(&std::fs::read(path)?)?;
            let request = octoii_client::ipc::NewHarnessThread {
                title,
                model: model.unwrap_or_default(),
                mode,
                descriptor,
                workspace: workspace_id.expect("Clap requires a workspace ID"),
            };
            let thread = runtime.create_harness_thread(request).await?;
            println!("{}", thread.id);
            return Ok(());
        }
        let workspace = workspace.map(std::path::absolute).transpose()?;
        let model = match model {
            Some(model) => model,
            None => ReadProfile::open(directory)
                .await?
                .preferences()
                .await?
                .model()
                .to_owned(),
        };
        let thread = match workspace_id {
            Some(workspace_id) => {
                runtime
                    .create_thread_in_workspace(title, model, workspace_id, mode)
                    .await?
            }
            None => {
                runtime
                    .create_thread(NewThread {
                        mode,
                        title,
                        model,
                        workspace,
                    })
                    .await?
            }
        };
        println!("{}", thread.id);
        Ok(())
    }
}

pub(crate) async fn list(directory: &Path) -> Result<()> {
    print_threads(ReadProfile::open(directory).await?.threads().await?);
    Ok(())
}

pub(crate) async fn checkpoints(directory: &Path, thread: &str) -> Result<()> {
    for turn in ReadProfile::open(directory)
        .await?
        .thread_checkpoints(thread)
        .await?
    {
        println!("{turn}");
    }
    Ok(())
}

pub(crate) async fn search(directory: &Path, query: &str) -> Result<()> {
    print_threads(ReadProfile::open(directory).await?.search(query).await?);
    Ok(())
}

fn print_threads(threads: Vec<ThreadSummary>) {
    for thread in threads {
        println!("{}\t{:?}\t{}", thread.id, thread.status, thread.title);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use octoii_client::ipc::SOCKET_NAME;
    use octoii_daemon::Daemon;
    use octoii_runtime::LocalProfile;

    use super::*;
    use crate::{
        run,
        test_support::{args, with_daemon},
    };

    #[tokio::test]
    async fn cli_reads_the_pack_store_after_daemon_stops() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        run(args(path, &["init"])).await.unwrap();
        let profile = LocalProfile::open(path).await.unwrap();
        profile
            .set_secret("test", "hidden-string".into())
            .await
            .unwrap();
        let parked = profile
            .create_thread(NewThread {
                title: "Parked thread".into(),
                model: "unconfigured/model".into(),
                workspace: None,
                mode: Mode::Default,
            })
            .await
            .unwrap();
        // An archived thread leaves the queued item available for inspection.
        profile.set_archived(&parked.id, true).await.unwrap();
        let daemon = Daemon::new(profile, None);
        let reader = ReadProfile::open(path).await.unwrap();
        with_daemon(&daemon, async {
            run(args(path, &["new", "--title", "PackStore smoke"]))
                .await
                .unwrap();
            run(args(
                path,
                &["chat", &parked.id, "offline message", "--queue"],
            ))
            .await
            .unwrap();
        })
        .await;
        drop(daemon);

        run(args(path, &["threads"])).await.unwrap();
        run(args(path, &["views", &parked.id])).await.unwrap();
        run(args(path, &["search", "smoke"])).await.unwrap();
        run(args(path, &["secrets", "list"])).await.unwrap();
        run(args(path, &["devices"])).await.unwrap();
        assert!(!path.join(SOCKET_NAME).exists());

        assert_eq!(reader.search("smoke").await.unwrap().len(), 1);
        assert_eq!(reader.secret_names().await.unwrap(), ["test"]);
        let scope = reader.scope(parked.scope_id).unwrap();
        let snapshot = scope.snapshot().await.unwrap();
        let queue = scope
            .range(
                &snapshot,
                siphon_db::KeyRange::prefix(octoii_core::schema::INBOX),
            )
            .await
            .unwrap();
        assert_eq!(queue.len(), 1);
    }
}
