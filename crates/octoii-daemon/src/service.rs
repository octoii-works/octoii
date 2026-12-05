//! Resident owner of the Proc and display sockets.
use octoii_tunnel::RelayEndpoint;
use std::future::Future;
use tokio::{sync::watch, task::LocalSet};

use crate::{LocalProfile, Result, proc_os::ProcServer};

pub struct Daemon {
    profile: LocalProfile,
    exec_relays: Vec<RelayEndpoint>,
}

impl Daemon {
    pub fn new(profile: LocalProfile) -> Self {
        Self {
            profile,
            exec_relays: Vec::new(),
        }
    }

    pub fn with_exec_relays(mut self, relays: Vec<RelayEndpoint>) -> Self {
        self.exec_relays = relays;
        self
    }

    pub async fn run(&self) -> Result<()> {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        self.run_until(async {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {},
                _ = terminate.recv() => {},
            }
        })
        .await
    }

    pub async fn run_until(&self, shutdown: impl Future<Output = ()>) -> Result<()> {
        LocalSet::new()
            .run_until(async {
                let server = ProcServer::open(&self.profile, self.exec_relays.clone()).await?;
                let (stop, stopping) = watch::channel(());
                let service = server.serve(stopping);
                tokio::pin!(service);
                tokio::select! {
                    result = &mut service => result,
                    _ = shutdown => {
                        let _ = stop.send(());
                        service.await
                    }
                }
            })
            .await
    }
}
