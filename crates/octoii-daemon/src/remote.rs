use crate::{Result, sandbox};
use octoii_edge::{
    RemoteExecServer,
    rustls::{ServerConfig, crypto, server::WebPkiClientVerifier, version},
};
use octoii_runtime::{
    LocalProfile,
    remote_tls::{certificates, private_key, roots},
};
use std::{io, net::SocketAddr, path::PathBuf, sync::Arc};
use tokio::net::TcpListener;
pub struct RemoteExecConfig {
    pub listen: SocketAddr,
    pub workspace_id: String,
    pub server_certificate: PathBuf,
    pub server_key: PathBuf,
    pub client_ca: PathBuf,
}

impl RemoteExecConfig {
    pub async fn serve(&self, profile: &LocalProfile) -> Result<()> {
        let workspace = profile.workspace_root(&self.workspace_id).await?;
        let server = RemoteExecServer::new(sandbox::executor(Some(&workspace))?, self.tls()?);
        let listener = TcpListener::bind(self.listen).await?;
        server.serve(listener).await?;
        Ok(())
    }

    fn tls(&self) -> Result<ServerConfig> {
        let provider = Arc::new(crypto::ring::default_provider());
        let clients = WebPkiClientVerifier::builder_with_provider(
            Arc::new(roots(&self.client_ca)?),
            Arc::clone(&provider),
        )
        .build()
        .map_err(io::Error::other)?;
        let config = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&version::TLS13])
            .map_err(io::Error::other)?
            .with_client_cert_verifier(clients)
            .with_single_cert(
                certificates(&self.server_certificate)?,
                private_key(&self.server_key)?,
            )
            .map_err(io::Error::other)?;
        Ok(config)
    }
}
