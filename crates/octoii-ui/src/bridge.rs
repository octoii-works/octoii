use std::{collections::BTreeMap, sync::Arc};

use octara::prelude::*;
use octoii_core::{
    agent::ApprovalRequest,
    catalog::{ThreadStatus, ThreadSummary},
};
use octoii_runtime::{
    RuntimeHandle,
    ipc::DaemonStatus,
    reactive::{CatalogProjection, Projection, ThreadProjection},
};

/// Stable rows let listeners subscribe to one thread without invalidating other rows.
#[derive(Clone, Copy)]
pub(crate) struct Bridge {
    pub catalog: Signal<Arc<CatalogProjection>>,
    pub summaries: StateList<String, ThreadSummary>,
    pub threads: StateList<String, Arc<ThreadProjection>>,
    pub daemon: Signal<Option<DaemonStatus>>,
    pub focused_views: Signal<BTreeMap<String, String>>,
    approvals: Signal<Vec<(String, ApprovalRequest)>>,
}

impl Bridge {
    pub fn bind(b: &mut BuildCx<'_>, runtime: RuntimeHandle) -> Self {
        let mut updates = runtime.reactive().subscribe();
        let initial = updates.borrow_and_update().clone();
        let bridge = Self {
            catalog: b.signal(initial.catalog.clone()),
            summaries: b.list_from(summaries(&initial.catalog)),
            threads: b.list_from(
                initial
                    .threads
                    .iter()
                    .map(|(id, thread)| (id.clone(), thread.clone())),
            ),
            daemon: b.signal(None),
            focused_views: b.signal(initial.focused_views.clone()),
            approvals: b.signal(approvals(&initial)),
        };
        let daemon = runtime.clone();
        b.spawn("Daemon status", move |task| async move {
            let status = daemon.daemon_status().await.ok();
            task.write(|w| w.set(bridge.daemon, status));
        });
        b.spawn("Runtime projection", move |task| async move {
            let mut previous = initial;
            while updates.changed().await.is_ok() {
                let next = updates.borrow_and_update().clone();
                if task.write(|w| bridge.apply(w, &previous, &next)).is_none() {
                    return;
                }
                previous = next;
            }
        });
        b.watch(
            move |r| {
                r.get(bridge.catalog)
                    .threads
                    .values()
                    .filter(|summary| {
                        summary.active_watch_count > 0
                            || matches!(
                                summary.status,
                                ThreadStatus::Running
                                    | ThreadStatus::WaitingApproval
                                    | ThreadStatus::Dormant
                            )
                    })
                    .map(|summary| summary.id.clone())
                    .collect::<Vec<_>>()
            },
            move |w, active, previous| {
                for thread in active
                    .iter()
                    .filter(|thread| previous.is_none_or(|ids| !ids.contains(thread)))
                {
                    let runtime = runtime.clone();
                    let thread = thread.clone();
                    w.spawn_in(w.scope(), "Observe active thread", move |_| async move {
                        let _ = runtime.open_thread(&thread).await;
                    });
                }
            },
        );
        bridge
    }

    fn apply(&self, w: &mut WriteCx<'_>, old: &Projection, next: &Projection) {
        if !Arc::ptr_eq(&old.catalog, &next.catalog) {
            if old.catalog.threads != next.catalog.threads {
                w.reconcile_list(self.summaries, summaries(&next.catalog));
            }
            w.set(self.catalog, next.catalog.clone());
        }
        for id in old
            .threads
            .keys()
            .filter(|id| !next.threads.contains_key(*id))
        {
            w.remove_row(self.threads, id);
        }
        for (id, thread) in &next.threads {
            match old.threads.get(id) {
                Some(previous) if !Arc::ptr_eq(previous, thread) => {
                    w.update_row(self.threads, id, |row| *row = thread.clone());
                }
                None => w.push_row(self.threads, id.clone(), thread.clone()),
                _ => {}
            }
        }
        if old.focused_views != next.focused_views {
            w.set(self.focused_views, next.focused_views.clone());
        }
        let approval_id = |projection: &Arc<ThreadProjection>| {
            projection
                .pending_approval
                .as_ref()
                .map(|request| request.id.clone())
        };
        if next.threads.iter().any(|(id, thread)| {
            let previous = old.threads.get(id);
            previous.is_none_or(|p| !Arc::ptr_eq(p, thread))
                && previous.and_then(approval_id) != approval_id(thread)
        }) || old
            .threads
            .iter()
            .any(|(id, thread)| thread.pending_approval.is_some() && !next.threads.contains_key(id))
        {
            w.set(self.approvals, approvals(next));
        }
    }

    pub fn thread(&self, r: &mut ReadCx<'_>, id: &str) -> Option<Arc<ThreadProjection>> {
        r.get_row(self.threads, &id.to_owned())
    }

    pub fn approvals(&self, r: &mut ReadCx<'_>) -> Vec<(String, ApprovalRequest)> {
        r.get(self.approvals)
    }
}

fn approvals(projection: &Projection) -> Vec<(String, ApprovalRequest)> {
    projection
        .threads
        .iter()
        .filter_map(|(id, thread)| {
            thread
                .pending_approval
                .clone()
                .map(|request| (id.clone(), request))
        })
        .collect()
}

fn summaries(catalog: &CatalogProjection) -> Vec<(String, ThreadSummary)> {
    catalog
        .threads
        .iter()
        .map(|(id, thread)| (id.clone(), thread.clone()))
        .collect()
}
