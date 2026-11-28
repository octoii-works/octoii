use std::{future::Future, path::Path, time::Duration};

use clap::Parser;
use octoii_client::{Error, RuntimeHandle};
use octoii_daemon::{Daemon, TunnelServeConfig};
use tokio::sync::oneshot;

use crate::Cli;

pub(crate) fn args(directory: &Path, command: &[&str]) -> Cli {
    Cli::try_parse_from(
        ["octoii", "--data-dir", directory.to_str().unwrap()]
            .into_iter()
            .chain(command.iter().copied()),
    )
    .unwrap()
}

pub(crate) async fn with_daemon<T>(daemon: &Daemon, exercise: impl Future<Output = T>) -> T {
    let (finish, stopping) = oneshot::channel();
    let serve = async {
        let tunnel = TunnelServeConfig {
            relays: vec![],
            stun: vec![],
        };
        daemon
            .run_until(tunnel, None, async {
                let _ = stopping.await;
            })
            .await
            .expect("serve the CLI test profile");
    };
    let exercise = async {
        loop {
            match RuntimeHandle::connect_daemon(daemon.profile().directory()).await {
                Ok(_) => break,
                Err(Error::DaemonUnavailable(_)) => {
                    tokio::time::sleep(Duration::from_millis(10)).await
                }
                Err(error) => panic!("connect to the CLI test daemon: {error}"),
            }
        }
        let result = exercise.await;
        let _ = finish.send(());
        result
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(Box::pin(serve), Box::pin(exercise)).1
    })
    .await
    .expect("complete the CLI test with its daemon")
}
