use std::io::{self, BufReader};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use octoii_edge::RemoteExecServer;
use octoii_edge::rustls::{
    RootCertStore, ServerConfig, crypto, server::WebPkiClientVerifier, version,
};
use tokio::net::TcpListener;

use crate::{LocalProfile, Result, sandbox};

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
        let mut roots = RootCertStore::empty();
        for certificate in rustls_pemfile::certs(&mut open(&self.client_ca)?) {
            roots.add(certificate?).map_err(io::Error::other)?;
        }
        let provider = Arc::new(crypto::ring::default_provider());
        let clients =
            WebPkiClientVerifier::builder_with_provider(Arc::new(roots), Arc::clone(&provider))
                .build()
                .map_err(io::Error::other)?;
        let key = rustls_pemfile::private_key(&mut open(&self.server_key)?)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "missing RemoteExec private key",
            )
        })?;
        let certificate = rustls_pemfile::certs(&mut open(&self.server_certificate)?)
            .collect::<io::Result<Vec<_>>>()?;
        let config = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&version::TLS13])
            .map_err(io::Error::other)?
            .with_client_cert_verifier(clients)
            .with_single_cert(certificate, key)
            .map_err(io::Error::other)?;
        Ok(config)
    }
}

fn open(path: &Path) -> io::Result<BufReader<std::fs::File>> {
    Ok(BufReader::new(std::fs::File::open(path)?))
}
