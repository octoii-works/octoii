//! The resident store's thread-affine owner and bounded command channel.

use std::{
    io,
    path::PathBuf,
    sync::Arc,
    thread::{self, ThreadId},
};

use octoii_core::{HostId, SessionId};
use octoii_e2ee::XWingPublicKey;
use octoii_runtime::{HostClock, profile::CredentialStore};
use octoii_storage::{LocalFuture, StoreError, VolumeId};
use tokio::sync::{mpsc, oneshot, watch};

use crate::{LocalProfile, error::DaemonError};

use super::{
    ExecReplicas, HubRoute, HubTransport, PROFILE_DIR, Result, SessionStore, StateStore, host_error,
};

mod operations;

const MAILBOX_CAPACITY: usize = 64;
const STORE_STACK_BYTES: usize = 12 * 1024 * 1024;

type StoreFuture<'a, T> = LocalFuture<'a, Result<T>>;
type ActorHubRoute = dyn Fn(VolumeId) -> io::Result<Option<HubTransport>> + Send;

/// Only the closure and its typed reply travel through the mailbox. The
/// closure's future is created and polled exclusively on the owner thread.
trait Operation: Send {
    fn execute<'a>(self: Box<Self>, store: &'a mut StateStore) -> LocalFuture<'a, ()>;
}

enum Message {
    Call(Box<dyn Operation>),
    Shutdown,
}

struct Call<F, T> {
    operation: F,
    reply: oneshot::Sender<Result<T>>,
}

impl<F, T> Operation for Call<F, T>
where
    F: for<'a> FnOnce(&'a mut StateStore) -> StoreFuture<'a, T> + Send + 'static,
    T: Send + 'static,
{
    fn execute<'a>(self: Box<Self>, store: &'a mut StateStore) -> LocalFuture<'a, ()> {
        let Self { operation, reply } = *self;
        Box::pin(async move {
            let result = operation(store).await;
            let _ = reply.send(result);
        })
    }
}

struct Bootstrap {
    directory: PathBuf,
    credentials: Arc<dyn CredentialStore>,
    clock: HostClock,
    host: HostId,
    authority: [u8; 32],
    recipient: XWingPublicKey,
    route: Option<Box<ActorHubRoute>>,
}

impl Bootstrap {
    fn new(profile: &LocalProfile, route: Option<Box<ActorHubRoute>>) -> Self {
        Self {
            directory: profile.directory().to_owned(),
            credentials: profile.credential_store(),
            clock: profile.clock(),
            host: profile.host_id(),
            authority: profile.authority_id().to_ed25519_bytes(),
            recipient: profile.agreement_key(),
            route,
        }
    }

    async fn open(self) -> Result<StateStore> {
        let profile = LocalProfile::open(&self.directory, self.credentials)
            .await
            .map_err(host_error)?;
        if profile.directory() != self.directory
            || profile.host_id() != self.host
            || profile.device_id().to_ed25519_bytes() != self.host.0
            || profile.authority_id().to_ed25519_bytes() != self.authority
            || profile.agreement_key() != self.recipient
        {
            return Err(DaemonError::Unauthorized);
        }
        let route = self.route.map(|route| -> Box<HubRoute> { route });
        StateStore::open_on_owner(&profile, self.clock, route).await
    }
}

/// Send-capable handle to the sole resident storage owner. The final handle
/// closes the mailbox and the owner drains accepted operations before exit.
#[derive(Clone)]
pub(crate) struct StoreActor {
    sender: mpsc::Sender<Message>,
    stopped: watch::Receiver<()>,
    owner: ThreadId,
    bindings: Arc<PathBuf>,
}

impl StoreActor {
    pub(crate) async fn open(profile: &LocalProfile) -> Result<Self> {
        Self::launch(Bootstrap::new(profile, None)).await
    }

    #[cfg(test)]
    pub(crate) async fn open_with_hub_route(
        profile: &LocalProfile,
        route: Box<ActorHubRoute>,
    ) -> Result<Self> {
        Self::launch(Bootstrap::new(profile, Some(route))).await
    }

    async fn launch(bootstrap: Bootstrap) -> Result<Self> {
        let (sender, requests) = mpsc::channel(MAILBOX_CAPACITY);
        let (started, ready) = oneshot::channel();
        let (stopped, completion) = watch::channel(());
        let bindings = Arc::new(bootstrap.directory.join(PROFILE_DIR).join("pty"));
        let worker = thread::Builder::new()
            .name("octoii-store".into())
            .stack_size(STORE_STACK_BYTES)
            .spawn(move || {
                run_owner(bootstrap, requests, started);
                drop(stopped);
            })
            .map_err(host_error)?;
        let owner = worker.thread().id();
        ready.await.map_err(|_| StoreError::EngineClosed)??;
        Ok(Self {
            sender,
            owner,
            stopped: completion,
            bindings,
        })
    }

    /// Enqueue an owned operation. Once accepted, it runs through completion
    /// even if the caller drops its reply future during durable publication.
    pub(crate) async fn call<F, T>(&self, operation: F) -> Result<T>
    where
        F: for<'a> FnOnce(&'a mut StateStore) -> StoreFuture<'a, T> + Send + 'static,
        T: Send + 'static,
    {
        self.reject_reentry()?;
        let (reply, result) = oneshot::channel();
        self.sender
            .send(Message::Call(Box::new(Call { operation, reply })))
            .await
            .map_err(|_| StoreError::EngineClosed)?;
        result.await.map_err(|_| StoreError::EngineClosed)?
    }

    /// Stop admission, drain accepted work, and wait for the owner to release
    /// the native writer. Call before reopening this profile in this process.
    pub(crate) async fn shutdown(&self) -> Result<()> {
        self.reject_reentry()?;
        let _ = self.sender.send(Message::Shutdown).await;
        // A concurrent shutdown can close the mailbox first. Every shutdown
        // caller still waits for the same owner-thread completion.
        let _ = self.stopped.clone().changed().await;
        Ok(())
    }

    fn reject_reentry(&self) -> Result<()> {
        if thread::current().id() == self.owner {
            return Err(StoreError::InvalidOperation {
                reason: "a StoreActor operation cannot call its own mailbox".into(),
            }
            .into());
        }
        Ok(())
    }

    pub(crate) fn session(&self, id: SessionId) -> SessionStoreHandle {
        SessionStoreHandle {
            actor: self.clone(),
            id,
        }
    }

    pub(crate) fn exec_replicas(&self) -> ExecReplicasHandle {
        ExecReplicasHandle {
            actor: self.clone(),
        }
    }
}

fn run_owner(
    bootstrap: Bootstrap,
    mut requests: mpsc::Receiver<Message>,
    started: oneshot::Sender<Result<()>>,
) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let _ = started.send(Err(host_error(error)));
            return;
        }
    };
    // The native store and its non-Send futures never leave this OS thread.
    runtime.block_on(async move {
        let mut store = match bootstrap.open().await {
            Ok(store) => store,
            Err(error) => {
                let _ = started.send(Err(error));
                return;
            }
        };
        if started.send(Ok(())).is_err() {
            return;
        }
        while let Some(message) = requests.recv().await {
            match message {
                Message::Call(operation) => operation.execute(&mut store).await,
                Message::Shutdown => requests.close(),
            }
        }
    });
}

/// An owned Session coordinate that resolves against the current enrollment
/// on the same store owner. It holds no native writer or snapshot.
#[derive(Clone)]
pub(crate) struct SessionStoreHandle {
    actor: StoreActor,
    id: SessionId,
}

impl SessionStoreHandle {
    pub(crate) async fn call<F, T>(&self, operation: F) -> Result<T>
    where
        F: for<'a> FnOnce(&'a SessionStore) -> StoreFuture<'a, T> + Send + 'static,
        T: Send + 'static,
    {
        let id = self.id;
        self.actor
            .call(move |store| {
                Box::pin(async move {
                    let scope = store.prepare_session_store(id)?;
                    operation(&scope).await
                })
            })
            .await
    }
}

/// Access to the current optional exec replica enrollment on the store owner.
#[derive(Clone)]
pub(crate) struct ExecReplicasHandle {
    actor: StoreActor,
}

impl ExecReplicasHandle {
    pub(crate) async fn call<F, T>(&self, operation: F) -> Result<T>
    where
        F: for<'a> FnOnce(Option<&'a ExecReplicas>) -> StoreFuture<'a, T> + Send + 'static,
        T: Send + 'static,
    {
        self.actor
            .call(move |store| operation(store.exec_replicas.as_deref()))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::{SessionRecord, WorkspaceId, WorkspaceIdentity, WorkspaceRegistration};
    use octoii_protocol::settings::PreferenceChange;
    use std::time::Duration;

    #[tokio::test]
    async fn owner_reopens_the_profile_and_runs_scopes_on_its_thread() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<StoreActor>();
        assert_send_sync::<SessionStoreHandle>();
        assert_send_sync::<ExecReplicasHandle>();

        let directory = tempfile::tempdir().unwrap();
        let profile = crate::test_profile::init(directory.path()).await.unwrap();
        let caller = thread::current().id();
        let actor = StoreActor::open(&profile).await.unwrap();
        assert_eq!(actor.sender.capacity(), MAILBOX_CAPACITY);
        let (owner, now) = actor
            .call(|store| {
                Box::pin(async move { Ok((thread::current().id(), store.clock.now_ms())) })
            })
            .await
            .unwrap();
        assert_ne!(owner, caller);
        profile.clock().account_for_suspend(Duration::from_secs(10));
        let later = actor
            .call(|store| Box::pin(async move { Ok(store.clock.now_ms()) }))
            .await
            .unwrap();
        assert!(later >= now + 10_000);

        let workspace = WorkspaceRegistration {
            id: WorkspaceId([81; 16]),
            root: directory.path().to_owned(),
            generation: 1,
            identity: WorkspaceIdentity {
                device: 1,
                inode: 1,
            },
        };
        let session = SessionRecord {
            id: SessionId([82; 16]),
            workspace: workspace.id,
            title: "Actor Session".into(),
            created_ms: later,
        };
        let write = session.clone();
        actor
            .call(move |store| {
                Box::pin(async move {
                    store.write_workspaces(&[workspace])?;
                    store.write_session(&write).await
                })
            })
            .await
            .unwrap();
        let (row, procs, _) = actor
            .session(session.id)
            .call(move |store| {
                Box::pin(async move {
                    assert_eq!(thread::current().id(), owner);
                    store.recover_procs().await
                })
            })
            .await
            .unwrap();
        assert_eq!(row, session);
        assert!(procs.processes.is_empty());
        assert!(
            actor
                .exec_replicas()
                .call(|replicas| Box::pin(async move { Ok(replicas.is_none()) }))
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn accepted_write_survives_caller_cancellation_and_reentrant_calls_fail() {
        let directory = tempfile::tempdir().unwrap();
        let profile = crate::test_profile::init(directory.path()).await.unwrap();
        let actor = StoreActor::open(&profile).await.unwrap();

        let recurse = actor.clone();
        let failure = tokio::time::timeout(
            Duration::from_secs(1),
            actor.call(move |_| {
                Box::pin(async move { recurse.call(|_| Box::pin(async { Ok(()) })).await })
            }),
        )
        .await
        .expect("re-entering the mailbox deadlocked");
        assert!(matches!(
            failure,
            Err(DaemonError::Store(StoreError::InvalidOperation { .. }))
        ));

        let (started, accepted) = oneshot::channel();
        let (resume, proceed) = oneshot::channel();
        let writer = actor.clone();
        let caller = tokio::spawn(async move {
            writer
                .call(move |store| {
                    Box::pin(async move {
                        started.send(()).unwrap();
                        proceed.await.unwrap();
                        store
                            .change_preference(PreferenceChange::DefaultModel(Some(
                                "actor/test-model".into(),
                            )))
                            .await?;
                        Ok(())
                    })
                })
                .await
        });
        accepted.await.unwrap();
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());
        resume.send(()).unwrap();

        let policy = actor
            .call(|store| Box::pin(async move { store.preferences().await }))
            .await
            .unwrap();
        assert_eq!(policy.default_model.as_deref(), Some("actor/test-model"));

        actor.shutdown().await.unwrap();
        assert!(matches!(
            actor.call(|_| Box::pin(async { Ok(()) })).await,
            Err(DaemonError::Store(StoreError::EngineClosed))
        ));
        let reopened = StoreActor::open(&profile).await.unwrap();
        let durable = reopened.preferences().await.unwrap();
        assert_eq!(durable.default_model.as_deref(), Some("actor/test-model"));
        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn bootstrap_rejects_a_changed_profile_identity_before_opening_store() {
        let directory = tempfile::tempdir().unwrap();
        let profile = crate::test_profile::init(directory.path()).await.unwrap();
        let mut bootstrap = Bootstrap::new(&profile, None);
        bootstrap.host.0[0] ^= 1;
        assert!(matches!(
            StoreActor::launch(bootstrap).await,
            Err(DaemonError::Unauthorized)
        ));
        assert!(!profile.directory().join(super::super::PROFILE_DIR).exists());
    }
}
