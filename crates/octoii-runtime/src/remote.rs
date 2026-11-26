use std::fs;
use std::io::{self, BufReader, ErrorKind};
use std::net::SocketAddr;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use octoii_core::catalog::WorkspaceSpec;
use octoii_edge::RemoteExecutor;
use octoii_edge::rustls::{
    ClientConfig, RootCertStore, crypto,
    pki_types::{CertificateDer, PrivateKeyDer, ServerName},
    version,
};
use serde::{Deserialize, Serialize};
use siphon_sandbox::SandboxError;
use siphon_store::DeviceId;
use tokio::sync::Mutex;

use crate::{Error, LocalProfile, Result};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteClientConfig {
    pub address: SocketAddr,
    pub server_name: String,
    pub server_ca: PathBuf,
    pub certificate: PathBuf,
    pub key: PathBuf,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceBinding {
    workspace: String,
    #[serde(with = "octoii_core::schema::device_id")]
    host: DeviceId,
    root: PathBuf,
    endpoint: RemoteClientConfig,
}

pub struct RemoteWorkspace {
    endpoint: Option<RemoteEndpoint>,
    connection: Mutex<Option<RemoteExecutor>>,
}

struct RemoteEndpoint {
    address: SocketAddr,
    name: ServerName<'static>,
    tls: Arc<ClientConfig>,
}

impl RemoteClientConfig {
    fn endpoint(&self) -> io::Result<RemoteEndpoint> {
        let name = ServerName::try_from(self.server_name.clone()).map_err(io::Error::other)?;
        let tls = ClientConfig::builder_with_provider(Arc::new(crypto::ring::default_provider()))
            .with_protocol_versions(&[&version::TLS13])
            .map_err(io::Error::other)?
            .with_root_certificates(roots(&self.server_ca)?)
            .with_client_auth_cert(certificates(&self.certificate)?, private_key(&self.key)?)
            .map_err(io::Error::other)?;
        Ok(RemoteEndpoint {
            address: self.address,
            name,
            tls: Arc::new(tls),
        })
    }
}

impl LocalProfile {
    /// Bind a workspace to credentials chosen for its registered host on this node.
    pub async fn set_remote_workspace(
        &self,
        workspace_id: &str,
        mut endpoint: RemoteClientConfig,
    ) -> Result<()> {
        let workspace = self.workspace(workspace_id).await?;
        if workspace.host_device_id == self.device_id() {
            return Err(Error::LocalWorkspace(workspace.id));
        }
        self.require_workspace_host(&workspace)?;
        let root = remote_workspace_root(&workspace)?;
        endpoint.server_ca = endpoint.server_ca.canonicalize()?;
        endpoint.certificate = endpoint.certificate.canonicalize()?;
        endpoint.key = endpoint.key.canonicalize()?;
        endpoint.endpoint()?;
        let directory = self.directory().join("remote");
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        builder.mode(0o700);
        builder.create(&directory)?;
        let binding = WorkspaceBinding {
            workspace: workspace.id,
            host: workspace.host_device_id,
            root,
            endpoint,
        };
        let mut file = tempfile::NamedTempFile::new_in(&directory)?;
        serde_json::to_writer(&mut file, &binding)?;
        file.as_file().sync_all()?;
        file.persist(binding_path(&directory, &binding.workspace))
            .map_err(|error| error.error)?;
        fs::File::open(directory)?.sync_all()?;
        Ok(())
    }

    pub fn remote_workspace(&self, workspace: &WorkspaceSpec) -> Result<RemoteWorkspace> {
        let file = binding_path(&self.directory().join("remote"), &workspace.id);
        let endpoint = match fs::File::open(file) {
            Ok(file) => {
                let binding: WorkspaceBinding = serde_json::from_reader(BufReader::new(file))?;
                if binding.workspace != workspace.id
                    || binding.host != workspace.host_device_id
                    || binding.root != Path::new(&workspace.root_path)
                {
                    return Err(Error::WorkspaceBindingChanged(workspace.id.clone()));
                }
                self.require_workspace_host(workspace)?;
                Some(binding.endpoint.endpoint()?)
            }
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        Ok(RemoteWorkspace {
            endpoint,
            connection: Mutex::new(None),
        })
    }

    pub fn require_workspace_host(&self, workspace: &WorkspaceSpec) -> Result<()> {
        if !self
            .roster(self.catalog().id())?
            .devices
            .contains_key(&workspace.host_device_id)
        {
            return Err(Error::UnauthorizedWorkspaceHost(hex::encode(
                workspace.host_device_id.0,
            )));
        }
        Ok(())
    }
}

impl RemoteWorkspace {
    pub fn configured(&self) -> bool {
        self.endpoint.is_some()
    }

    pub async fn connect(&self) -> siphon_sandbox::Result<RemoteExecutor> {
        let endpoint = self.endpoint.as_ref().ok_or(SandboxError::Unsupported(
            "workspace has no RemoteExec connection configured",
        ))?;
        let mut connection = self.connection.lock().await;
        if let Some(client) = &*connection
            && client.is_connected()
        {
            return Ok(client.clone());
        }
        let client = RemoteExecutor::connect(
            endpoint.address,
            endpoint.name.clone(),
            Arc::clone(&endpoint.tls),
        )
        .await?;
        *connection = Some(client.clone());
        Ok(client)
    }
}

fn binding_path(directory: &Path, workspace: &str) -> PathBuf {
    directory.join(blake3::hash(workspace.as_bytes()).to_hex().as_str())
}

pub fn remote_workspace_root(workspace: &WorkspaceSpec) -> Result<PathBuf> {
    let path = PathBuf::from(&workspace.root_path);
    if !path.is_absolute()
        || path == Path::new("/")
        || path
            .components()
            .any(|component| component == Component::ParentDir)
    {
        return Err(Error::InvalidWorkspace);
    }
    Ok(path)
}

pub fn roots(path: &Path) -> io::Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    for certificate in certificates(path)? {
        roots.add(certificate).map_err(io::Error::other)?;
    }
    if roots.is_empty() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "missing RemoteExec trust certificate",
        ));
    }
    Ok(roots)
}

pub fn certificates(path: &Path) -> io::Result<Vec<CertificateDer<'static>>> {
    rustls_pemfile::certs(&mut open(path)?).collect()
}

pub fn private_key(path: &Path) -> io::Result<PrivateKeyDer<'static>> {
    rustls_pemfile::private_key(&mut open(path)?)?
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "missing RemoteExec private key"))
}

fn open(path: &Path) -> io::Result<BufReader<std::fs::File>> {
    Ok(BufReader::new(std::fs::File::open(path)?))
}
