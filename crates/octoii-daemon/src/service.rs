//! Resident owner of the Proc and display sockets.
use std::future::Future;
use tokio::{sync::watch, task::LocalSet};

use crate::{LocalProfile, Result, proc_os::ProcServer};

pub struct Daemon {
    profile: LocalProfile,
}

impl Daemon {
    pub fn new(profile: LocalProfile) -> Self {
        Self { profile }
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
                let server = ProcServer::open(&self.profile).await?;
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
