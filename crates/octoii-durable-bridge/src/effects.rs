#[cfg(any(feature = "native", target_arch = "wasm32"))]
use bytes::Bytes;
use octoii_durable_object::EffectOutcome;

#[cfg(any(feature = "native", target_arch = "wasm32"))]
use octoii_durable_object::EffectRequest;
#[cfg(any(feature = "native", target_arch = "wasm32"))]
use octoii_e2ee::ScopeId;

#[cfg(any(feature = "native", target_arch = "wasm32"))]
fn effect_id(scope: ScopeId, request: &EffectRequest) -> siphon_durable::EffectId {
    let digest = blake3::Hasher::new_derive_key("siphon/v1/octoii-effect")
        .update(&scope.0)
        .update(request.id.as_str().as_bytes())
        .finalize();
    let mut id = [0; 16];
    id.copy_from_slice(&digest.as_bytes()[..16]);
    siphon_durable::EffectId(id)
}

/// Project the Siphon outcome to the upstream API. Upstream Interrupted is a
/// unit variant. Keep the started epoch in the persisted effect record.
pub fn project_effect_outcome(outcome: siphon_durable::EffectOutcome) -> EffectOutcome {
    match outcome {
        siphon_durable::EffectOutcome::Completed(bytes) => EffectOutcome::Completed(bytes.to_vec()),
        siphon_durable::EffectOutcome::Failed(bytes) => {
            EffectOutcome::Failed(String::from_utf8_lossy(&bytes).into_owned())
        }
        siphon_durable::EffectOutcome::Interrupted { .. } => EffectOutcome::Interrupted,
    }
}

/// Restore the Siphon outcome using the epoch from the durable Started record.
pub fn restore_effect_outcome(
    outcome: EffectOutcome,
    started_epoch: u64,
) -> siphon_durable::EffectOutcome {
    match outcome {
        EffectOutcome::Completed(bytes) => siphon_durable::EffectOutcome::Completed(bytes.into()),
        EffectOutcome::Failed(message) => siphon_durable::EffectOutcome::Failed(message.into()),
        EffectOutcome::Interrupted => siphon_durable::EffectOutcome::Interrupted { started_epoch },
    }
}

#[cfg(any(feature = "native", target_arch = "wasm32"))]
async fn run<R: siphon_durable::EffectRunner>(
    runner: &R,
    scope: ScopeId,
    request: EffectRequest,
) -> Result<Vec<u8>, String> {
    let id = effect_id(scope, &request);
    runner
        .run(
            scope,
            id,
            Bytes::from(request.kind),
            Bytes::from(request.payload),
        )
        .await
        .map(|bytes| bytes.to_vec())
        .map_err(|error| String::from_utf8_lossy(&error).into_owned())
}

#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
mod native {
    use std::{io, num::NonZeroUsize, rc::Rc, sync::Arc};

    use octoii_durable_object::{BoxFuture, EffectRunner};
    use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
    use tokio::task::{JoinSet, LocalSet};

    use super::*;

    type Outcome = Result<Vec<u8>, String>;
    type Route = dyn Fn(&EffectRequest) -> Result<ScopeId, String> + Send + Sync;

    struct Job {
        request: EffectRequest,
        scope: ScopeId,
        reply: oneshot::Sender<Outcome>,
        _slot: OwnedSemaphorePermit,
    }

    /// Runs Siphon effects on a bounded local executor. Dropping the upstream
    /// future cancels queued or in-flight work at the same coarse boundary.
    pub struct SiphonEffectRunner {
        route: Box<Route>,
        queue: mpsc::Sender<Job>,
        slots: Arc<Semaphore>,
    }

    impl SiphonEffectRunner {
        /// Fixed-scope runner for an object host dedicated to one Scope.
        pub fn spawn<R, F>(scope: ScopeId, capacity: NonZeroUsize, factory: F) -> io::Result<Self>
        where
            R: siphon_durable::EffectRunner + 'static,
            F: FnOnce() -> R + Send + 'static,
        {
            Self::spawn_routed(capacity, move |_| Ok(scope), factory)
        }

        /// The pinned upstream request carries no ObjectId. A multi-scope host
        /// must resolve each persisted request using its own scoped convention.
        pub fn spawn_routed<R, F>(
            capacity: NonZeroUsize,
            route: impl Fn(&EffectRequest) -> Result<ScopeId, String> + Send + Sync + 'static,
            factory: F,
        ) -> io::Result<Self>
        where
            R: siphon_durable::EffectRunner + 'static,
            F: FnOnce() -> R + Send + 'static,
        {
            if capacity.get() > Semaphore::MAX_PERMITS {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "effect capacity exceeds executor limit",
                ));
            }
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let (queue, receiver) = mpsc::channel(capacity.get());
            std::thread::Builder::new()
                .name("siphon-effects".into())
                .spawn(move || LocalSet::new().block_on(&runtime, drive(receiver, factory())))?;
            Ok(Self {
                route: Box::new(route),
                queue,
                slots: Arc::new(Semaphore::new(capacity.get())),
            })
        }
    }

    impl EffectRunner for SiphonEffectRunner {
        fn run<'a>(&'a self, request: EffectRequest) -> BoxFuture<'a, Outcome> {
            Box::pin(async move {
                let scope = (self.route)(&request)?;
                let slot = Arc::clone(&self.slots)
                    .acquire_owned()
                    .await
                    .map_err(|_| "effect worker has stopped".to_owned())?;
                let (reply, result) = oneshot::channel();
                self.queue
                    .send(Job {
                        request,
                        scope,
                        reply,
                        _slot: slot,
                    })
                    .await
                    .map_err(|_| "effect worker has stopped".to_owned())?;
                result
                    .await
                    .map_err(|_| "effect worker dropped its result".to_owned())?
            })
        }
    }

    async fn drive(
        mut queue: mpsc::Receiver<Job>,
        runner: impl siphon_durable::EffectRunner + 'static,
    ) {
        let runner = Rc::new(runner);
        let mut active = JoinSet::new();
        loop {
            tokio::select! {
                message = queue.recv() => {
                    let Some(job) = message else { break };
                    let runner = Rc::clone(&runner);
                    active.spawn_local(execute(runner, job));
                }
                _ = active.join_next(), if !active.is_empty() => {}
            }
        }
    }

    async fn execute<R: siphon_durable::EffectRunner>(runner: Rc<R>, job: Job) {
        let Job {
            request,
            scope,
            mut reply,
            _slot,
        } = job;
        tokio::select! {
            biased;
            _ = reply.closed() => {}
            result = super::run(runner.as_ref(), scope, request) => {
                let _ = reply.send(result);
            }
        }
    }
}

#[cfg(all(feature = "native", not(target_arch = "wasm32")))]
pub use native::SiphonEffectRunner;

/// Single-threaded effect bridge for Wasm hosts.
#[cfg(target_arch = "wasm32")]
pub struct LocalEffectRunner<R> {
    runner: R,
    scope: ScopeId,
}

#[cfg(target_arch = "wasm32")]
impl<R> LocalEffectRunner<R> {
    pub fn new(scope: ScopeId, runner: R) -> Self {
        Self { runner, scope }
    }
}

#[cfg(target_arch = "wasm32")]
impl<R: siphon_durable::EffectRunner + 'static> octoii_durable_object::EffectRunner
    for LocalEffectRunner<R>
{
    fn run<'a>(
        &'a self,
        request: EffectRequest,
    ) -> octoii_durable_object::BoxFuture<'a, Result<Vec<u8>, String>> {
        Box::pin(run(&self.runner, self.scope, request))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_recovers_the_epoch_from_the_started_record() {
        let interrupted = siphon_durable::EffectOutcome::Interrupted { started_epoch: 42 };
        let upstream = project_effect_outcome(interrupted.clone());
        assert_eq!(upstream, EffectOutcome::Interrupted);
        assert_eq!(restore_effect_outcome(upstream, 42), interrupted);
    }
}
