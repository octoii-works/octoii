//! Typed operator settings over the resident connection and host service hooks.

use std::{
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::Duration,
};

use octoii_client::{client::OctoiiClient, daemon_launch::ensure_daemon};
use octoii_core::WorkspaceRegistration;
use octoii_protocol::{
    config::PublishedConfig,
    peer::PeerChange,
    rpc::{RpcCredential, SOCKET_NAME},
    settings::{OperatorReview, SettingsReply, SettingsRequest, SettingsStatus},
    syscall::{Syscall, SyscallReply},
};
use octoii_runtime::profile::{CredentialKey, CredentialStore};
use tokio::{runtime::Handle, time::timeout};

use crate::{HostError, Result, runtime::on_runtime};

const OPERATOR_TIMEOUT: Duration = Duration::from_secs(180);
const PROJECTION_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct OperatorSlot {
    directory: PathBuf,
    name: String,
    store: Arc<dyn CredentialStore>,
}

impl OperatorSlot {
    /// The application supplies its own RPC bearer slot. An authority identity
    /// or the resident's stored credential digest is not an RPC bearer.
    pub fn new(directory: PathBuf, name: String, store: Arc<dyn CredentialStore>) -> Result<Self> {
        CredentialKey::named(&directory, &name)?;
        Ok(Self {
            directory,
            name,
            store,
        })
    }

    fn load(&self) -> std::io::Result<RpcCredential> {
        CredentialKey::named(&self.directory, &self.name)?
            .load_32(self.store.as_ref())
            .map(RpcCredential::Host)
    }

    /// Read the already provisioned operator credential and start the local
    /// daemon executable if its listener is absent.
    pub async fn ensure_resident(
        &self,
        handle: &Handle,
        executable: PathBuf,
        unlock_socket: Option<PathBuf>,
    ) -> Result<OctoiiClient> {
        let slot = self.clone();
        on_runtime(handle, async move {
            let directory = slot.directory.clone();
            let credential = tokio::task::spawn_blocking(move || slot.load()).await??;
            let credential =
                ensure_daemon(&directory, &executable, unlock_socket.as_deref(), |_| {
                    Ok(credential.clone())
                })
                .await?;
            Ok(OctoiiClient::new(directory.join(SOCKET_NAME), credential))
        })
        .await
    }
}

#[derive(Clone)]
enum Operator {
    Injected(OctoiiClient),
    Slot(OperatorSlot),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ServiceAction {
    Start,
    Stop,
    Restart,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServiceStatus {
    pub installed: bool,
    pub running: bool,
    pub detail: Option<String>,
}

pub type ServiceFuture<T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'static>>;

pub trait ServiceControl: Send + Sync + 'static {
    fn status(&self) -> ServiceFuture<ServiceStatus>;
    fn control(&self, action: ServiceAction) -> ServiceFuture<()>;
}

#[derive(Clone)]
pub struct SettingsBackend {
    handle: Handle,
    operator: Operator,
    service: Option<Arc<dyn ServiceControl>>,
}

impl SettingsBackend {
    pub fn new(handle: Handle, operator: OctoiiClient) -> Self {
        Self {
            handle,
            operator: Operator::Injected(operator),
            service: None,
        }
    }

    pub fn with_credentials(handle: Handle, operator: OperatorSlot) -> Self {
        Self {
            handle,
            operator: Operator::Slot(operator),
            service: None,
        }
    }

    pub fn with_service(mut self, service: Arc<dyn ServiceControl>) -> Self {
        self.service = Some(service);
        self
    }

    async fn call(&self, call: Syscall, deadline: Duration) -> Result<SyscallReply> {
        let operator = self.operator.clone();
        on_runtime(&self.handle, async move {
            timeout(deadline, async {
                let client = match operator {
                    Operator::Injected(client) => client,
                    Operator::Slot(slot) => {
                        let socket = slot.directory.join(SOCKET_NAME);
                        let credential = tokio::task::spawn_blocking(move || slot.load()).await??;
                        OctoiiClient::new(socket, credential)
                    }
                };
                Ok(client.call_syscall(call).await?)
            })
            .await
            .map_err(|_| HostError::Timeout)?
        })
        .await
    }

    pub async fn request(&self, request: SettingsRequest) -> Result<SettingsReply> {
        let deadline = if request.is_projection() {
            PROJECTION_TIMEOUT
        } else {
            OPERATOR_TIMEOUT
        };
        match self.call(Syscall::Settings { request }, deadline).await? {
            SyscallReply::Settings(reply) => Ok(*reply),
            _ => Err(HostError::InvalidReply),
        }
    }

    pub async fn status(&self) -> Result<SettingsStatus> {
        match self.request(SettingsRequest::Status).await? {
            SettingsReply::Status(status) => Ok(status),
            _ => Err(HostError::InvalidReply),
        }
    }

    pub async fn review_peer(&self, change: PeerChange) -> Result<OperatorReview> {
        match self.request(SettingsRequest::ReviewPeer(change)).await? {
            SettingsReply::Review(review) => Ok(review),
            _ => Err(HostError::InvalidReply),
        }
    }

    pub async fn decide_peer(
        &self,
        review: OperatorReview,
        approved: bool,
    ) -> Result<SettingsReply> {
        self.request(SettingsRequest::DecidePeer {
            id: review.id,
            digest: review.digest,
            approved,
        })
        .await
    }

    pub async fn check_config(&self) -> Result<PublishedConfig> {
        match self
            .call(
                Syscall::CheckConfig {
                    write_declarations: false,
                },
                OPERATOR_TIMEOUT,
            )
            .await?
        {
            SyscallReply::CheckedConfig(config) => Ok(PublishedConfig::from(config.as_ref())),
            _ => Err(HostError::InvalidReply),
        }
    }

    pub async fn approve_config(&self, reviewed_digest: [u8; 32]) -> Result<()> {
        match self
            .call(
                Syscall::ApproveConfig {
                    digest: reviewed_digest,
                },
                OPERATOR_TIMEOUT,
            )
            .await?
        {
            SyscallReply::Ack => Ok(()),
            _ => Err(HostError::InvalidReply),
        }
    }

    pub async fn register_workspace(&self, path: &Path) -> Result<WorkspaceRegistration> {
        match self
            .call(
                Syscall::WorkspaceRegister {
                    path: path.to_owned(),
                    id: None,
                },
                OPERATOR_TIMEOUT,
            )
            .await?
        {
            SyscallReply::Workspace(workspace) => Ok(workspace),
            _ => Err(HostError::InvalidReply),
        }
    }

    pub async fn service_status(&self) -> Result<ServiceStatus> {
        let service = self.service.clone().ok_or(HostError::Unsupported)?;
        on_runtime(&self.handle, async move {
            timeout(PROJECTION_TIMEOUT, service.status())
                .await
                .map_err(|_| HostError::Timeout)?
        })
        .await
    }

    pub async fn control_service(&self, action: ServiceAction) -> Result<()> {
        let service = self.service.clone().ok_or(HostError::Unsupported)?;
        on_runtime(&self.handle, async move {
            timeout(Duration::from_secs(120), service.control(action))
                .await
                .map_err(|_| HostError::Timeout)?
        })
        .await
    }
}
