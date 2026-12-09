//! One application-owned runtime. Controllers take handles to this executor.

#[cfg(unix)]
use std::future::Future;
use tokio::runtime::{Builder, Handle, Runtime};
#[cfg(unix)]
use tokio::task::AbortHandle;

use crate::Result;

pub struct HostRuntime {
    runtime: Option<Runtime>,
}

impl HostRuntime {
    pub fn new() -> Result<Self> {
        let runtime = Builder::new_multi_thread()
            .enable_all()
            .thread_name("octoii-host")
            .build()?;
        Ok(Self {
            runtime: Some(runtime),
        })
    }

    pub fn handle(&self) -> Handle {
        self.runtime
            .as_ref()
            .expect("host runtime is owned")
            .handle()
            .clone()
    }
}

impl Drop for HostRuntime {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

#[cfg(unix)]
pub(crate) struct AbortOnDrop(pub AbortHandle);

#[cfg(unix)]
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[cfg(unix)]
pub(crate) async fn on_runtime<T>(
    handle: &Handle,
    operation: impl Future<Output = Result<T>> + Send + 'static,
) -> Result<T>
where
    T: Send + 'static,
{
    let task = handle.spawn(operation);
    let _abort = AbortOnDrop(task.abort_handle());
    task.await?
}
