//! Direct authenticated access to Sessions, Procs, and their artifacts.

use std::future::Future;

use octoii_client::client::OctoiiClient;
use octoii_core::{
    AccessMode, ArtifactPointer, DispatchId, ProcHost, ProcInstance, ProcRecord, SendReceipt,
    SessionId, SessionRecord, WorkMode,
};
use octoii_protocol::{
    attachments::ComposerAttachment,
    config_rpc::{ConfigRequest, ConfigSnapshot},
    settings::{ModelInfo, ModelSelection},
    syscall::{Syscall, SyscallReply},
};
use tokio::{runtime::Handle, sync::watch};

use crate::{HostError, Result, runtime::on_runtime};

/// Owns the lifetime of subscriptions and controls created from its access handle.
pub struct SessionHost {
    access: SessionAccess,
    _lifetime: watch::Sender<()>,
}

impl SessionHost {
    pub fn new(handle: Handle, client: OctoiiClient) -> Self {
        let (owner, lifetime) = watch::channel(());
        Self {
            access: SessionAccess {
                handle,
                client,
                lifetime,
            },
            _lifetime: owner,
        }
    }

    pub fn access(&self) -> SessionAccess {
        self.access.clone()
    }
}

#[derive(Clone)]
pub struct SessionAccess {
    pub(crate) handle: Handle,
    pub(crate) client: OctoiiClient,
    pub(crate) lifetime: watch::Receiver<()>,
}

impl SessionAccess {
    pub async fn tool(
        &self,
        request: octoii_protocol::tools::ToolRequest,
    ) -> Result<octoii_protocol::tools::ToolResponse> {
        self.call(move |client| async move { Ok(client.tool(request).await?) })
            .await
    }
    pub async fn config(&self, request: ConfigRequest) -> Result<ConfigSnapshot> {
        self.call(move |client| async move { Ok(client.config(request).await?) })
            .await
    }

    pub async fn sessions(&self) -> Result<Vec<SessionRecord>> {
        self.call(|client| async move {
            match client.call_syscall(Syscall::SessionList).await? {
                SyscallReply::Sessions(sessions) => Ok(sessions),
                _ => Err(HostError::InvalidReply),
            }
        })
        .await
    }

    pub async fn processes(&self, session: SessionId) -> Result<Vec<ProcRecord>> {
        self.call(move |client| async move {
            match client
                .call_syscall(Syscall::List {
                    session: Some(session),
                })
                .await?
            {
                SyscallReply::Processes(procs)
                    if procs.iter().all(|proc| proc.session_id == session) =>
                {
                    Ok(procs)
                }
                _ => Err(HostError::InvalidReply),
            }
        })
        .await
    }

    pub async fn send(
        &self,
        target: ProcInstance,
        text: String,
        attachments: Vec<ComposerAttachment>,
    ) -> Result<SendReceipt> {
        self.call(move |client| async move {
            Ok(client
                .send_with_attachments(target, text, attachments)
                .await?)
        })
        .await
    }

    pub async fn cancel_turn(&self, target: ProcInstance, dispatch: DispatchId) -> Result<()> {
        self.call(move |client| async move { Ok(client.cancel_turn(target, dispatch).await?) })
            .await
    }

    pub async fn configure(
        &self,
        target: ProcInstance,
        work: WorkMode,
        access: AccessMode,
    ) -> Result<()> {
        self.call(move |client| async move { Ok(client.configure(target, work, access).await?) })
            .await
    }

    pub async fn model(
        &self,
        target: ProcInstance,
        selection: Option<ModelSelection>,
    ) -> Result<Option<ModelInfo>> {
        self.call(move |client| async move { Ok(client.model(target, selection).await?) })
            .await
    }

    pub async fn read_artifact(
        &self,
        session: SessionId,
        pointer: ArtifactPointer,
    ) -> Result<Vec<u8>> {
        self.call(move |client| async move {
            let request = Syscall::ReadArtifact {
                session: Some(session),
                host: Some(ProcHost::Id(pointer.origin)),
                digest: pointer.digest,
            };
            match client.call_syscall(request).await? {
                SyscallReply::ArtifactData(bytes) if pointer.matches_bytes(&bytes) => Ok(bytes),
                _ => Err(HostError::InvalidReply),
            }
        })
        .await
    }

    pub(crate) async fn call<T, F>(
        &self,
        work: impl FnOnce(OctoiiClient) -> F + Send + 'static,
    ) -> Result<T>
    where
        T: Send + 'static,
        F: Future<Output = Result<T>> + Send + 'static,
    {
        let client = self.client.clone();
        let mut lifetime = self.lifetime.clone();
        on_runtime(&self.handle, async move {
            tokio::select! {
                biased;
                _ = lifetime.changed() => Err(HostError::Disconnected),
                result = work(client) => result,
            }
        })
        .await
    }
}
