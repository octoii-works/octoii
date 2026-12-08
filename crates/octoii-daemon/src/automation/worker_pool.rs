//! Bounded QuickJS jobs and pinned script sessions on dedicated OS workers.

use std::{
    collections::HashMap,
    io,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

use octoii_script::{Progress, Script, Settlement, SettlementOutcome};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};

const WORKERS: usize = 2;
const MAX_SCRIPTS: usize = 64;
// Each script can queue one step and one drop. Admission is held until its
// drop is processed. One-shot jobs are independently bounded by WORKERS.
const QUEUE_CAPACITY: usize = 2 * MAX_SCRIPTS + WORKERS;

type Scripts = HashMap<u64, Script<'static>>;
type Job = Box<dyn FnOnce(&mut Scripts) + Send>;

#[derive(Clone)]
pub(crate) struct WorkerPool(Arc<Pool>);

struct Pool {
    workers: Vec<Worker>,
    next_worker: AtomicUsize,
    next_script: AtomicU64,
    jobs: Arc<Semaphore>,
    scripts: Arc<Semaphore>,
}

#[derive(Clone)]
struct Worker {
    queue: mpsc::Sender<Job>,
    load: Arc<AtomicUsize>,
}

struct Outstanding(Arc<AtomicUsize>);

impl Drop for Outstanding {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Worker {
    fn enqueue(&self, job: impl FnOnce(&mut Scripts) + Send + 'static) -> io::Result<()> {
        self.load.fetch_add(1, Ordering::Relaxed);
        let outstanding = Outstanding(self.load.clone());
        self.queue
            .try_send(Box::new(move |scripts| {
                let _outstanding = outstanding;
                job(scripts);
            }))
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => {
                    io::Error::new(io::ErrorKind::WouldBlock, "QuickJS worker queue is full")
                }
                mpsc::error::TrySendError::Closed(_) => stopped(),
            })
    }
}

pub(crate) struct WorkerSlot {
    pool: WorkerPool,
    permit: OwnedSemaphorePermit,
}

pub(crate) struct ScriptSession {
    worker: Worker,
    id: u64,
    permit: Option<OwnedSemaphorePermit>,
}

pub(crate) struct ScriptUpdate {
    pub(crate) progress: Progress,
    pub(crate) console: Vec<String>,
}

pub(crate) struct ScriptSettlement {
    pub(crate) id: u32,
    pub(crate) result: Result<String, String>,
}

impl WorkerPool {
    pub(crate) fn start() -> io::Result<Self> {
        let mut workers = Vec::with_capacity(WORKERS);
        for index in 0..WORKERS {
            let (queue, mut jobs) = mpsc::channel::<Job>(QUEUE_CAPACITY);
            std::thread::Builder::new()
                .name(format!("octoii-quickjs-{index}"))
                .spawn(move || {
                    let mut scripts = Scripts::new();
                    while let Some(job) = jobs.blocking_recv() {
                        if catch_unwind(AssertUnwindSafe(|| job(&mut scripts))).is_err() {
                            tracing::error!("QuickJS worker job panicked");
                        }
                    }
                })?;
            workers.push(Worker {
                queue,
                load: Arc::new(AtomicUsize::new(0)),
            });
        }
        Ok(Self(Arc::new(Pool {
            workers,
            next_worker: AtomicUsize::new(0),
            next_script: AtomicU64::new(0),
            jobs: Arc::new(Semaphore::new(WORKERS)),
            scripts: Arc::new(Semaphore::new(MAX_SCRIPTS)),
        })))
    }

    fn worker(&self) -> &Worker {
        let first = self.0.next_worker.fetch_add(1, Ordering::Relaxed) % WORKERS;
        self.0.workers[first..]
            .iter()
            .chain(&self.0.workers[..first])
            .min_by_key(|worker| worker.load.load(Ordering::Relaxed))
            .expect("the pool has dedicated workers")
    }

    pub(crate) async fn reserve(&self) -> io::Result<WorkerSlot> {
        let permit = self
            .0
            .jobs
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| stopped())?;
        Ok(WorkerSlot {
            pool: self.clone(),
            permit,
        })
    }

    #[cfg(test)]
    pub(crate) async fn submit(&self, job: impl FnOnce() + Send + 'static) -> io::Result<()> {
        self.reserve().await?.submit(job)
    }

    pub(crate) async fn run<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> T + Send + 'static,
    ) -> io::Result<T> {
        self.reserve().await?.run(job).await
    }

    pub(crate) async fn start_script(
        &self,
        start: impl FnOnce() -> (Script<'static>, Progress) + Send + 'static,
    ) -> io::Result<(ScriptSession, ScriptUpdate)> {
        let permit = self.0.scripts.clone().try_acquire_owned().map_err(|_| {
            io::Error::new(io::ErrorKind::WouldBlock, "QuickJS session limit reached")
        })?;
        let id = self
            .0
            .next_script
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| io::Error::other("QuickJS session sequence exhausted"))?;
        let worker = self.worker().clone();
        let (send, reply) = oneshot::channel();
        worker.enqueue(move |scripts| {
            if send.is_closed() {
                return;
            }
            let (script, progress) = start();
            let update = finish_step(scripts, id, script, progress);
            let _ = send.send(update);
        })?;
        let session = ScriptSession {
            worker,
            id,
            permit: Some(permit),
        };
        Ok((session, reply.await.map_err(|_| stopped())?))
    }
}

impl WorkerSlot {
    fn submit(self, job: impl FnOnce() + Send + 'static) -> io::Result<()> {
        let Self { pool, permit } = self;
        pool.worker().enqueue(move |_| {
            let _permit = permit;
            job();
        })
    }

    pub(crate) async fn run<T: Send + 'static>(
        self,
        job: impl FnOnce() -> T + Send + 'static,
    ) -> io::Result<T> {
        let (send, result) = oneshot::channel();
        self.submit(move || {
            if !send.is_closed() {
                let _ = send.send(job());
            }
        })?;
        result.await.map_err(|_| stopped())
    }
}

impl ScriptSession {
    pub(crate) async fn settle(
        self,
        outcomes: Vec<ScriptSettlement>,
        time_ms: i64,
    ) -> io::Result<(Self, ScriptUpdate)> {
        let id = self.id;
        let (send, reply) = oneshot::channel();
        self.worker.enqueue(move |scripts| {
            if send.is_closed() {
                return;
            }
            let result: io::Result<_> = (|| {
                let mut script = scripts.remove(&id).ok_or_else(stopped)?;
                let settlements: Vec<_> = outcomes
                    .iter()
                    .map(|outcome| Settlement {
                        id: outcome.id,
                        outcome: match &outcome.result {
                            Ok(value) => SettlementOutcome::Fulfilled(value),
                            Err(value) => SettlementOutcome::Rejected(value),
                        },
                    })
                    .collect();
                let progress = script
                    .settle(&settlements, time_ms)
                    .map_err(io::Error::other)?;
                Ok(finish_step(scripts, id, script, progress))
            })();
            let _ = send.send(result);
        })?;
        let update = reply.await.map_err(|_| stopped())??;
        Ok((self, update))
    }
}

impl Drop for ScriptSession {
    fn drop(&mut self) {
        let permit = self.permit.take().expect("the session owns admission");
        let id = self.id;
        if let Err(error) = self.worker.enqueue(move |scripts| {
            scripts.remove(&id);
            drop(permit);
        }) {
            tracing::debug!(%error, "QuickJS session cleanup queue is unavailable");
        }
    }
}

fn finish_step(
    scripts: &mut Scripts,
    id: u64,
    mut script: Script<'static>,
    progress: Progress,
) -> ScriptUpdate {
    let mut console = Vec::new();
    match &progress {
        Progress::Waiting(calls) if !calls.is_empty() => {
            scripts.insert(id, script);
        }
        Progress::Returned(_) => console = script.output(),
        _ => {}
    }
    ScriptUpdate { progress, console }
}

fn stopped() -> io::Error {
    io::Error::new(io::ErrorKind::BrokenPipe, "QuickJS worker pool stopped")
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_script::{Host, Limits};
    use std::time::Duration;

    fn awaiting_tool() -> (Script<'static>, Progress) {
        Script::start(
            "const value = await tools.proc.wait({}); console.log(value); return value;",
            &Host {
                namespace: "tools",
                functions: &["proc.wait"],
                limits: Limits {
                    memory_max: 4 << 20,
                    steps_max: 100_000,
                },
                seed: 0,
                search: None,
            },
            0,
        )
    }

    fn settlement(progress: Progress, value: i32) -> Vec<ScriptSettlement> {
        let Progress::Waiting(calls) = progress else {
            panic!("script did not suspend at its tool call");
        };
        assert_eq!(calls.len(), 1);
        vec![ScriptSettlement {
            id: calls[0].id,
            result: Ok(value.to_string()),
        }]
    }

    #[tokio::test]
    async fn worker_panic_releases_capacity_for_the_next_jobs() {
        let pool = WorkerPool::start().unwrap();
        let failed = pool
            .run(|| panic!("fixture worker failed"))
            .await
            .unwrap_err();
        assert_eq!(failed.kind(), io::ErrorKind::BrokenPipe);
        let (first, second) = tokio::join!(pool.run(|| 1), pool.run(|| 2));
        assert_eq!(first.unwrap(), 1);
        assert_eq!(second.unwrap(), 2);
    }

    #[tokio::test]
    async fn suspended_scripts_leave_workers_available_and_resume_on_their_own_vm() {
        let pool = WorkerPool::start().unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            let (first, second) = tokio::join!(
                pool.start_script(awaiting_tool),
                pool.start_script(awaiting_tool),
            );
            let (first, first_update) = first.unwrap();
            let (second, second_update) = second.unwrap();
            assert_eq!(pool.run(|| 99).await.unwrap(), 99);
            let (nested, nested_update) = pool.start_script(awaiting_tool).await.unwrap();
            let (_, nested_done) = nested
                .settle(settlement(nested_update.progress, 3), 0)
                .await
                .unwrap();
            assert_eq!(nested_done.progress, Progress::Returned(Some("3".into())));
            let (first, second) = tokio::join!(
                first.settle(settlement(first_update.progress, 1), 0),
                second.settle(settlement(second_update.progress, 2), 0),
            );
            for ((_, update), value) in [(first.unwrap(), "1"), (second.unwrap(), "2")] {
                assert_eq!(update.progress, Progress::Returned(Some(value.into())));
                assert_eq!(update.console, vec![value]);
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn dropping_a_queued_settlement_removes_the_script_and_releases_admission() {
        let pool = WorkerPool::start().unwrap();
        let (script, update) = pool.start_script(awaiting_tool).await.unwrap();
        let worker = script.worker.clone();
        let id = script.id;
        let (release, blocked) = oneshot::channel::<()>();
        worker
            .enqueue(move |_| {
                let _ = blocked.blocking_recv();
            })
            .unwrap();
        let mut advance = Box::pin(script.settle(settlement(update.progress, 1), 0));
        tokio::select! {
            biased;
            _ = &mut advance => panic!("settlement completed while the worker was blocked"),
            _ = tokio::task::yield_now() => {}
        }
        drop(advance);
        let (done, removed) = oneshot::channel();
        worker
            .enqueue(move |scripts| {
                let _ = done.send(!scripts.contains_key(&id));
            })
            .unwrap();
        release.send(()).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(3), removed)
                .await
                .unwrap()
                .unwrap()
        );
        assert_eq!(pool.0.scripts.available_permits(), MAX_SCRIPTS);
    }
}
