//! Embeddable local node: no host services or desktop capability dependencies.
mod approval;
mod clock;
pub use clock::HostClock;
mod coordination;
mod embedding;
mod executor;
pub mod harness;
mod history;
pub mod hub;
mod operations;
mod remote_paths;
pub use executor::ExecutorHandle;
mod managed_tools;
mod membership;
mod memory;
mod node;
#[doc(hidden)]
pub mod peer_sync;
mod profile;
mod remote;
#[doc(hidden)]
pub mod remote_exec;
mod runner;
pub use runner::BuiltinModel;
mod secret_service;
mod services;
mod session;
mod spi;
mod storage_gc;
mod sync;
mod threads;
mod tool_storage;
pub mod workspace;
mod workspace_change;
mod workspace_registration;
mod workspace_tools;
pub(crate) use coordination::ExecutionScope;
pub use embedding::{RuntimeConfig, start};
pub(crate) use node::Node;
pub use node::{ExecutionHost, NodeConfig, WorkspaceCopier, WorkspaceTools};
pub use octoii_core::agent::ContextReadMode;
pub use siphon_store::DeviceId;
pub use spi::{ProcessSupervisor, RuntimeObserver};
pub mod hosting {
    //! Local execution controls for the headless host.
    pub use crate::approval::ResidentApproval;
    pub use crate::node::{NearTimer, Node, ScheduleChanges, ThreadInspection, ThreadWork};
    pub use crate::operations::{execute_op, execute_resident_op, execute_resident_vault};
}
pub use hub::HubClient;
pub use managed_tools::managed_idempotency_key;
pub use profile::{ExecutionCheckout, LocalProfile, LocalScope, ProcVolumeCredentials};
pub use remote::{RemoteWorkspace, remote_workspace_root};
pub use remote_exec::EXEC_ALPN;
pub use sync::sync_client;
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("extension failed: {0}")]
    Extension(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Store(#[from] siphon_store::StoreError),
    #[error(transparent)]
    Db(#[from] siphon_db::DbError),
    #[error(transparent)]
    Durable(#[from] siphon_durable::DurableError),
    #[error(transparent)]
    ScopeHost(#[from] siphon_node::HostError),
    #[error(transparent)]
    ScopeScheduler(#[from] siphon_node::SchedulerError),
    #[error(transparent)]
    Membership(#[from] siphon_store::AuthError),
    #[error(transparent)]
    ScopeKey(#[from] siphon_store::KeyError),
    #[error("invalid device enrollment: {0}")]
    InvalidEnrollment(&'static str),
    #[error("only the authority profile can change or issue device grants")]
    MembershipAuthorityRequired,
    #[error("no signed roster is available for the scope")]
    MissingScopeRoster,
    #[error("the device is not authorized by the current scope roster")]
    DeviceNotAuthorized,
    #[error(transparent)]
    Sandbox(#[from] octoii_sandbox::SandboxError),
    #[error(transparent)]
    Agent(#[from] octoii_core::agent::AgentError),
    #[error(transparent)]
    Approval(#[from] octoii_core::agent::ApprovalError),
    #[error(transparent)]
    ApprovalPresence(#[from] octoii_client::ipc::ApprovalPresenceError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("initialize a local profile with octoii init")]
    Uninitialized,
    #[error("the local identity file has an invalid format")]
    InvalidIdentity,
    #[error("thread {0} does not exist")]
    UnknownThread(String),
    #[error("artifact {0} does not exist")]
    UnknownArtifact(String),
    #[error("artifact file {0} does not exist")]
    UnknownArtifactFile(String),
    #[error("workspace {0} does not exist")]
    UnknownWorkspace(String),
    #[error("the requested workspace is registered to device {0}")]
    RemoteWorkspace(String),
    #[error("workspace {0} is already local")]
    LocalWorkspace(String),
    #[error("workspace {0} has no unambiguous ready checkout")]
    WorkspaceCheckoutUnavailable(String),
    #[error("workspace {0} changed its execution binding")]
    WorkspaceBindingChanged(String),
    #[error("workspace host {0} is not an authorized member")]
    UnauthorizedWorkspaceHost(String),
    #[error("device {0} does not exist in the catalog")]
    UnknownDevice(String),
    #[error("peer {0} has no tunnel addresses")]
    MissingPeerAddress(String),
    #[error(transparent)]
    Tunnel(#[from] octoii_tunnel::TunnelError),
    #[error("no live execution service is configured for {0}")]
    MissingProvider(String),
    #[error("model {0} is not in its provider's catalogue")]
    UnknownModel(String),
    #[error("OpenRouter model directory request failed: {0}")]
    ModelCatalogue(#[from] reqwest::Error),
    #[error("a workspace must be a directory outside the local profile")]
    InvalidWorkspace,
    #[error("a scope with multiple lease-capable devices requires a shared sync hub for execution")]
    HubRequired,
    #[error("the active tool runtime does not support this target")]
    UnsupportedTarget,
    #[error(transparent)]
    Provider(#[from] octoii_core::llm::LlmError),
    #[error(transparent)]
    Route(#[from] octoii_core::routing::RoutingError),
    #[error("This vault label is already in use.")]
    SecretLabelTaken,
    #[error("invalid configured tool service: {0}")]
    InvalidService(&'static str),
    #[error(transparent)]
    Tools(#[from] octoii_ext_std::Error),
    #[error("use an HTTP(S), WebSocket, or tcp://IP:PORT sync endpoint")]
    InvalidSyncEndpoint,
    #[error("the local runtime worker has stopped")]
    RuntimeStopped,
    #[error(transparent)]
    Client(octoii_client::Error),
    #[error("no synchronization endpoint is configured")]
    MissingSyncEndpoint,
    #[error(transparent)]
    Hub(#[from] siphon_hub::HubError),
}

impl From<siphon_store::E2eeError> for Error {
    fn from(error: siphon_store::E2eeError) -> Self {
        Self::Store(error.into())
    }
}

impl From<octoii_client::Error> for Error {
    fn from(error: octoii_client::Error) -> Self {
        use octoii_client::Error as ReadError;

        match error {
            ReadError::Io(error) => Self::Io(error),
            ReadError::Store(error) => Self::Store(error),
            ReadError::Db(error) => Self::Db(error),
            ReadError::Membership(error) => Self::Membership(error),
            ReadError::ScopeKey(error) => Self::ScopeKey(error),
            ReadError::Agent(error) => Self::Agent(error),
            ReadError::Json(error) => Self::Json(error),
            ReadError::Uninitialized => Self::Uninitialized,
            ReadError::InvalidIdentity => Self::InvalidIdentity,
            ReadError::InvalidEnrollment(message) => Self::InvalidEnrollment(message),
            ReadError::MissingScopeRoster => Self::MissingScopeRoster,
            ReadError::DeviceNotAuthorized => Self::DeviceNotAuthorized,
            ReadError::UnknownThread(thread) => Self::UnknownThread(thread),
            ReadError::UnknownArtifact(artifact) => Self::UnknownArtifact(artifact),
            ReadError::UnknownArtifactFile(path) => Self::UnknownArtifactFile(path),
            ReadError::UnknownWorkspace(workspace) => Self::UnknownWorkspace(workspace),
            ReadError::InvalidService(message) => Self::InvalidService(message),
            ReadError::RuntimeStopped => Self::RuntimeStopped,
            ReadError::InvalidSyncEndpoint => Self::InvalidSyncEndpoint,
            other => Self::Client(other),
        }
    }
}

pub type Result<T> = std::result::Result<T, Error>;
