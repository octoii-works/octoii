//! Local Octoii profile and always-on execution node.

mod coordination;
mod execute;
pub(crate) mod membership;
mod observer;
mod profile;
mod remote;
mod sandbox;
mod services;
mod sync;
mod threads;
mod webhook;
mod workspace_executor;

pub use execute::{ChatOutcome, ChatSession, ChatThread, Node, NodeConfig};
pub use profile::{
    DeviceGrant, DeviceRequest, LocalProfile, LocalScope, NewThread, ScopeAuthority, ScopeVerifier,
};
pub use remote::{RemoteClientConfig, RemoteExecConfig};
pub use sync::sync_client;
pub use webhook::{WebhookInbox, WebhookService};

#[derive(Debug, thiserror::Error)]
pub enum Error {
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
    #[error("no live execution service is configured for {0}")]
    MissingProvider(String),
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
    Tools(#[from] octoii_tools::Error),
    #[error("use an HTTP(S), WebSocket, or tcp://IP:PORT sync endpoint")]
    InvalidSyncEndpoint,
    #[error(transparent)]
    Sync(#[from] octoii_edge::EdgeError),
}

pub type Result<T> = std::result::Result<T, Error>;
