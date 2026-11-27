//! Embeddable local node: no host services or desktop capability dependencies.
mod coordination;
mod executor;
mod facade;
mod history;
pub mod ipc;
pub use executor::ExecutorHandle;
mod membership;
mod memory;
mod node;
mod peer_sync;
mod profile;
mod reader;
pub use reader::{LocalReader, ReadProfile};
pub mod reactive;
mod remote;
mod runner;
mod services;
mod session;
mod sync;
mod threads;
pub mod workspace;
pub(crate) use coordination::ExecutionScope;
pub use facade::{RuntimeConfig, RuntimeHandle};
pub(crate) use node::Node;
pub use node::{ExecutionHost, NodeConfig, WorkspaceTools};
pub use siphon_store::DeviceId;
pub use workspace::ModelInfo;
pub mod hosting {
    //! Local execution controls for the headless host.
    pub use crate::node::{Node, ThreadWork};
}
pub use profile::{
    DeviceGrant, DeviceRequest, LocalProfile, LocalScope, NewThread, ScopeAuthority, ScopeVerifier,
};
pub use remote::{PeerTunnelConfig, RemoteWorkspace, remote_workspace_root};
pub use session::TurnOutcome;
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
    Sandbox(#[from] siphon_sandbox::SandboxError),
    #[error(transparent)]
    Agent(#[from] octoii_core::agent::AgentError),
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
    #[error("workspace {0} changed hosts; configure its RemoteExec binding again")]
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
    #[error("invalid configured tool service: {0}")]
    InvalidService(&'static str),
    #[error(transparent)]
    Tools(#[from] octoii_ext_std::Error),
    #[error("use an HTTP(S), WebSocket, or tcp://IP:PORT sync endpoint")]
    InvalidSyncEndpoint,
    #[error("the local runtime worker has stopped")]
    RuntimeStopped,
    #[error("the daemon is unavailable at {0}")]
    DaemonUnavailable(std::path::PathBuf),
    #[error("the daemon rejected the request: {0}")]
    Daemon(String),
    #[error("invalid local daemon response: {0}")]
    DaemonProtocol(&'static str),
    #[error(
        "daemon protocol {actual} ({build}) differs from client protocol {expected}. Restart the daemon with the matching build"
    )]
    DaemonProtocolVersion {
        expected: u32,
        actual: u32,
        build: String,
    },
    #[error("this runtime is embedded in the current process")]
    NotDaemonRuntime,
    #[error("no synchronization endpoint is configured")]
    MissingSyncEndpoint,
    #[error(transparent)]
    Sync(#[from] octoii_edge::EdgeError),
}

pub type Result<T> = std::result::Result<T, Error>;
