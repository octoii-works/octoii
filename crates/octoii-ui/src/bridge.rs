//! Scope-owned subscriptions to headless application snapshots.

use octara::prelude::{BuildCx, ReadSignal};
use octoii_host::app::backend::watch;

/// The watch future wakes Octara's task scheduler on publication. Retiring
/// the scope drops the task and its receiver.
pub fn watch_signal<T: Clone + 'static>(
    build: &mut BuildCx<'_>,
    mut receiver: watch::Receiver<T>,
) -> ReadSignal<T> {
    let value = build.signal(receiver.borrow_and_update().clone());
    build.spawn("watch host state", move |task| async move {
        while receiver.changed().await.is_ok() {
            let latest = receiver.borrow_and_update().clone();
            if task.write(|write| write.set(value, latest)).is_none() {
                break;
            }
        }
    });
    value.into()
}
