//! Resident owner of the local control socket.
use octoii_tunnel::RelayEndpoint;
use std::future::Future;
use tokio::{sync::watch, task::LocalSet};

use crate::{LocalProfile, Result, rpc::RpcServer};

pub struct Daemon {
    profile: LocalProfile,
    exec_relays: Vec<RelayEndpoint>,
    publish_pin: Option<String>,
}

impl Daemon {
    pub fn new(profile: LocalProfile) -> Self {
        Self {
            profile,
            exec_relays: Vec::new(),
            publish_pin: None,
        }
    }

    pub fn with_exec_relays(mut self, relays: Vec<RelayEndpoint>) -> Self {
        self.exec_relays = relays;
        self
    }

    pub fn with_publish_pin(mut self, pin: Option<String>) -> Self {
        self.publish_pin = pin;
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
                let server = RpcServer::open(
                    &self.profile,
                    self.exec_relays.clone(),
                    self.publish_pin.clone(),
                )
                .await?;
                let (stop, stopping) = watch::channel(());
                let mut release_restart = server.release_restart();
                let service = server.serve(stopping);
                tokio::pin!(service);
                tokio::select! {
                    result = &mut service => result,
                    Ok(()) = release_restart.changed() => {
                        let _ = stop.send(());
                        service.await?;
                        Err(std::io::Error::other("verified upgrade installed; resident supervisor restarting the daemon"))
                    }
                    _ = shutdown => {
                        let _ = stop.send(());
                        service.await
                    }
                }
            })
            .await
    }
}
