//! A bounded queue owns linked checkout operations independently of the RPC executor.

use std::{
    collections::BTreeSet,
    fs::File,
    future::Future,
    io,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex},
};

use octoii_core::{ProcInstance, ProcRecord, WorkspaceRegistration};
use octoii_protocol::syscall::WorktreeDiff;
use octoii_storage::{WorktreeIdentity, WorktreeLease};
use tokio::sync::{mpsc, oneshot};

use super::{CollectedWorktree, RemoteWorktree, Worktrees};

const CAPACITY: usize = 32;

type JobResult<'a, T> = Pin<Box<dyn Future<Output = io::Result<T>> + 'a>>;
type Job =
    Box<dyn for<'a> FnOnce(&'a mut Worktrees) -> Pin<Box<dyn Future<Output = ()> + 'a>> + Send>;

#[derive(Clone)]
pub(crate) struct WorktreeService {
    jobs: mpsc::Sender<Job>,
    creating: Arc<Mutex<BTreeSet<ProcInstance>>>,
}

pub(crate) struct WorktreeCreation {
    creating: Arc<Mutex<BTreeSet<ProcInstance>>>,
    instance: ProcInstance,
}

impl Drop for WorktreeCreation {
    fn drop(&mut self) {
        self.creating
            .lock()
            .expect("Worktree creation lock")
            .remove(&self.instance);
    }
}

impl WorktreeService {
    pub(crate) fn open(profile: &Path) -> io::Result<Self> {
        let profile = profile.to_owned();
        let (jobs, mut commands) = mpsc::channel::<Job>(CAPACITY);
        let (initialized, ready) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("octoii-worktree".into())
            .spawn(move || {
                let initialized_state = (|| {
                    let worktrees = Worktrees::open(&profile)?;
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?;
                    Ok::<_, io::Error>((worktrees, runtime))
                })();
                match initialized_state {
                    Ok((mut worktrees, runtime)) => {
                        if initialized.send(Ok(())).is_ok() {
                            runtime.block_on(async {
                                while let Some(job) = commands.recv().await {
                                    job(&mut worktrees).await;
                                }
                            });
                        }
                    }
                    Err(error) => {
                        let _ = initialized.send(Err(error));
                    }
                }
            })?;
        ready.recv().map_err(|_| stopped())??;
        Ok(Self {
            jobs,
            creating: Default::default(),
        })
    }

    pub(super) fn begin_creation(&self, instance: ProcInstance) -> io::Result<WorktreeCreation> {
        if !self
            .creating
            .lock()
            .expect("Worktree creation lock")
            .insert(instance)
        {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "Worktree creation is pending",
            ));
        }
        Ok(WorktreeCreation {
            creating: self.creating.clone(),
            instance,
        })
    }

    pub(super) fn creating(&self, instance: ProcInstance) -> bool {
        self.creating
            .lock()
            .expect("Worktree creation lock")
            .contains(&instance)
    }

    pub(super) async fn plan_owned(
        &self,
        record: ProcRecord,
        source: WorkspaceRegistration,
        parent: Option<WorktreeLease>,
        now: u64,
    ) -> io::Result<WorktreeLease> {
        self.request(move |tree| {
            Box::pin(async move {
                tree.plan_owned(&record, &source, parent.as_ref(), now)
                    .await
            })
        })
        .await
    }

    pub(super) async fn pin_owned(&self, lease: WorktreeLease) -> io::Result<WorktreeIdentity> {
        self.request(move |tree| Box::pin(async move { tree.pin_owned(&lease).await }))
            .await
    }

    pub(super) async fn populate_owned(
        &self,
        lease: WorktreeLease,
    ) -> io::Result<WorkspaceRegistration> {
        self.request(move |tree| Box::pin(async move { tree.populate_owned(&lease).await }))
            .await
    }

    pub(super) async fn collect_owned(
        &self,
        lease: WorktreeLease,
    ) -> io::Result<Option<CollectedWorktree>> {
        self.request(move |tree| Box::pin(tree.collect_owned(lease)))
            .await
    }

    pub(super) async fn reap_owned(&self, lease: WorktreeLease) -> io::Result<()> {
        self.request(move |tree| Box::pin(async move { tree.reap_owned(&lease).await }))
            .await
    }

    pub(crate) async fn prepare_remote(
        &self,
        instance: ProcInstance,
        workspace: WorkspaceRegistration,
        snapshot: RemoteWorktree,
        effect: [u8; 16],
        digest: [u8; 32],
    ) -> io::Result<(bool, PathBuf, File)> {
        self.request(move |tree| {
            Box::pin(async move {
                let created = !tree.contains(instance);
                let prepared = tree
                    .prepare_remote(instance, &workspace, &snapshot, effect, digest)
                    .await;
                match prepared {
                    Ok((root, directory)) => Ok((created, root, directory)),
                    Err(error) => {
                        if created && let Err(error) = tree.reap(instance).await {
                            tracing::debug!(%error, "receiver Worktree cleanup deferred");
                        }
                        Err(error)
                    }
                }
            })
        })
        .await
    }

    pub(crate) async fn reap(&self, instance: ProcInstance) -> io::Result<()> {
        self.request(move |tree| Box::pin(tree.reap(instance)))
            .await
    }

    pub(crate) async fn remote_diff(
        &self,
        instance: ProcInstance,
        effect: [u8; 16],
        digest: [u8; 32],
    ) -> io::Result<WorktreeDiff> {
        self.request(move |tree| Box::pin(tree.remote_diff(instance, effect, digest)))
            .await
    }

    pub(super) async fn cleanup_due(&self, now_ms: u64) -> io::Result<bool> {
        self.request(move |tree| Box::pin(async move { Ok(tree.due(now_ms)) }))
            .await
    }

    async fn request<T: Send + 'static>(
        &self,
        execute: impl for<'a> FnOnce(&'a mut Worktrees) -> JobResult<'a, T> + Send + 'static,
    ) -> io::Result<T> {
        let (reply, result) = oneshot::channel();
        self.jobs
            .send(Box::new(move |tree| {
                Box::pin(async move {
                    if !reply.is_closed() {
                        let _ = reply.send(execute(tree).await);
                    }
                })
            }))
            .await
            .map_err(|_| stopped())?;
        result.await.map_err(|_| stopped())?
    }

    #[cfg(test)]
    pub(crate) async fn inject_slow_create(
        &self,
        started: oneshot::Sender<()>,
        duration: std::time::Duration,
    ) -> io::Result<()> {
        self.request(move |tree| {
            Box::pin(async move {
                tree.slow_create = Some((started, duration));
                Ok(())
            })
        })
        .await
    }

    #[cfg(test)]
    pub(crate) async fn contains(&self, instance: ProcInstance) -> io::Result<bool> {
        self.request(move |tree| {
            Box::pin(async move {
                Ok(tree.contains(instance) || tree.directory.join(super::key(instance)).exists())
            })
        })
        .await
    }
}

fn stopped() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "Worktree service stopped")
}
