use std::{
    collections::{BTreeMap, BTreeSet, btree_map},
    ops::Bound::{Excluded, Unbounded},
    sync::Arc,
};

use octara::prelude::*;
use octoii_core::{
    agent::{AgentPhase, ThreadEvent, WatchRecord},
    catalog::{ThreadStatus, ThreadSummary, WorkspaceSpec},
    schema::WatchId,
};

#[derive(Clone)]
pub struct SharedWatches(pub Arc<BTreeMap<WatchId, WatchRecord>>);

impl PartialEq for SharedWatches {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
use octoii_client::{
    RuntimeHandle,
    ipc::DaemonStatus,
    reactive::{CatalogProjection, Projection, ThreadProjection},
};

pub type Events = Arc<BTreeMap<u64, Arc<ThreadEvent>>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Attention {
    Running,
    NeedsYou,
    Settled,
}

impl Attention {
    pub fn derive(status: Option<ThreadStatus>, projected: Option<&ThreadProjection>) -> Self {
        if status == Some(ThreadStatus::WaitingApproval)
            || projected.is_some_and(|thread| {
                thread.pending_approval.is_some() || thread.phase == AgentPhase::WaitingApproval
            })
        {
            Self::NeedsYou
        } else if status == Some(ThreadStatus::Running)
            || projected.is_some_and(|thread| {
                matches!(
                    thread.phase,
                    AgentPhase::RunningLlm | AgentPhase::RunningTools
                ) || !thread.queued_messages.is_empty()
                    || !thread.pending_inbox_messages.is_empty()
            })
        {
            Self::Running
        } else {
            Self::Settled
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "Running",
            Self::NeedsYou => "Needs You",
            Self::Settled => "Settled",
        }
    }
}

impl std::fmt::Display for Attention {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.label())
    }
}

#[derive(Clone)]
pub struct SharedThread(pub Option<Arc<ThreadProjection>>);

impl PartialEq for SharedThread {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        }
    }
}

#[derive(Clone)]
pub struct SharedEvents {
    pub events: Events,
    pub revision: u64,
}

pub enum EventChanges<'a> {
    Append(btree_map::Range<'a, u64, Arc<ThreadEvent>>),
    Reset(btree_map::Range<'a, u64, Arc<ThreadEvent>>),
}

impl SharedEvents {
    pub fn changes_since(&self, previous: Option<&Self>) -> Option<EventChanges<'_>> {
        let Some(previous) = previous.filter(|previous| self.revision == previous.revision) else {
            return Some(EventChanges::Reset(self.events.range(..)));
        };
        if self == previous {
            return None;
        }
        if self.events.len() < previous.events.len() {
            return Some(EventChanges::Reset(self.events.range(..)));
        }
        match previous.events.last_key_value() {
            Some((seq, event))
                if self
                    .events
                    .get(seq)
                    .is_some_and(|next| Arc::ptr_eq(event, next)) =>
            {
                Some(EventChanges::Append(
                    self.events.range((Excluded(*seq), Unbounded)),
                ))
            }
            Some(_) => Some(EventChanges::Reset(self.events.range(..))),
            None => Some(EventChanges::Append(self.events.range(..))),
        }
    }
}

impl From<&ThreadProjection> for SharedEvents {
    fn from(thread: &ThreadProjection) -> Self {
        Self {
            events: thread.events.clone(),
            revision: thread.history_revision,
        }
    }
}

impl PartialEq for SharedEvents {
    fn eq(&self, other: &Self) -> bool {
        self.revision == other.revision && Arc::ptr_eq(&self.events, &other.events)
    }
}

/// Stable rows let listeners subscribe to one thread without invalidating other rows.
#[derive(Clone, Copy)]
pub struct Bridge {
    pub catalog: Signal<Arc<CatalogProjection>>,
    pub summaries: StateList<String, ThreadSummary>,
    pub child_counts: StateList<String, usize>,
    pub threads: StateList<String, Arc<ThreadProjection>>,
    pub daemon: Signal<Option<DaemonStatus>>,
    pub focused_views: Signal<BTreeMap<String, String>>,
    approvals: Signal<Vec<WaitingApproval>>,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct WaitingApproval {
    pub thread: String,
    pub request: Option<String>,
}

impl Bridge {
    pub fn bind(b: &mut BuildCx<'_>, runtime: RuntimeHandle) -> Self {
        let mut updates = runtime.reactive().subscribe();
        let initial = updates.borrow_and_update().clone();
        let bridge = Self::new(b, &initial);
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
        let active = bridge.summaries.read_only().filter(b, |summary| {
            matches!(
                summary.status,
                ThreadStatus::Running | ThreadStatus::WaitingApproval
            )
        });
        b.watch(
            move |r| r.keys(active).into_iter().collect::<BTreeSet<_>>(),
            move |w, active, previous| {
                for thread in active
                    .iter()
                    .filter(|thread| previous.is_none_or(|ids| !ids.contains(*thread)))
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

    pub fn new(b: &mut BuildCx<'_>, initial: &Projection) -> Self {
        let mut child_counts = BTreeMap::new();
        for parent in initial.catalog.threads.values().filter_map(counted_parent) {
            *child_counts.entry(parent.clone()).or_insert(0) += 1;
        }
        Self {
            catalog: b.signal(initial.catalog.clone()),
            summaries: b.list_from(
                initial
                    .catalog
                    .threads
                    .iter()
                    .map(|(id, thread)| (id.clone(), thread.clone())),
            ),
            child_counts: b.list_from(child_counts),
            threads: b.list_from(
                initial
                    .threads
                    .iter()
                    .map(|(id, thread)| (id.clone(), thread.clone())),
            ),
            daemon: b.signal(None),
            focused_views: b.signal(initial.focused_views.clone()),
            approvals: b.signal(approvals(initial)),
        }
    }

    pub fn apply(&self, w: &mut WriteCx<'_>, old: &Projection, next: &Projection) {
        if !Arc::ptr_eq(&old.catalog, &next.catalog) {
            self.apply_summaries(w, &old.catalog.threads, &next.catalog.threads);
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
                Some(previous) => {
                    if !Arc::ptr_eq(previous, thread) {
                        w.update_row(self.threads, id, |row| *row = thread.clone());
                    }
                }
                None => {
                    w.push_row(self.threads, id.clone(), thread.clone());
                }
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
        if !Arc::ptr_eq(&old.catalog, &next.catalog)
            || next.threads.iter().any(|(id, thread)| {
                let previous = old.threads.get(id);
                previous.is_none_or(|p| !Arc::ptr_eq(p, thread))
                    && previous.and_then(approval_id) != approval_id(thread)
            })
            || old.threads.iter().any(|(id, thread)| {
                thread.pending_approval.is_some() && !next.threads.contains_key(id)
            })
        {
            w.set_if_changed(self.approvals, approvals(next));
        }
    }

    fn apply_summaries(
        &self,
        w: &mut WriteCx<'_>,
        old: &BTreeMap<String, ThreadSummary>,
        next: &BTreeMap<String, ThreadSummary>,
    ) {
        let mut previous = old.iter().peekable();
        let mut parent_deltas = BTreeMap::<&String, isize>::new();
        for (id, summary) in next {
            while let Some((removed, before)) = previous.next_if(|(key, _)| *key < id) {
                w.remove_row(self.summaries, removed);
                if let Some(parent) = counted_parent(before) {
                    *parent_deltas.entry(parent).or_default() -= 1;
                }
            }
            let before = previous.next_if(|(key, _)| *key == id).map(|(_, row)| row);
            match before {
                Some(before) if before == summary => continue,
                Some(_) => w.update_row(self.summaries, id, |row| *row = summary.clone()),
                None => w.push_row(self.summaries, id.clone(), summary.clone()),
            }
            let old_parent = before.and_then(counted_parent);
            let new_parent = counted_parent(summary);
            if old_parent != new_parent {
                if let Some(parent) = old_parent {
                    *parent_deltas.entry(parent).or_default() -= 1;
                }
                if let Some(parent) = new_parent {
                    *parent_deltas.entry(parent).or_default() += 1;
                }
            }
        }
        for (id, before) in previous {
            w.remove_row(self.summaries, id);
            if let Some(parent) = counted_parent(before) {
                *parent_deltas.entry(parent).or_default() -= 1;
            }
        }
        for (parent, delta) in parent_deltas.into_iter().filter(|(_, delta)| *delta != 0) {
            let previous = w.get_row(self.child_counts, parent);
            let count = previous
                .unwrap_or_default()
                .checked_add_signed(delta)
                .expect("child counts match the previous catalog");
            match (previous, count) {
                (_, 0) => {
                    w.remove_row(self.child_counts, parent);
                }
                (Some(_), _) => w.update_row(self.child_counts, parent, |row| *row = count),
                (None, _) => w.push_row(self.child_counts, parent.clone(), count),
            }
        }
    }

    pub fn thread(&self, r: &mut ReadCx<'_>, id: &str) -> Option<Arc<ThreadProjection>> {
        r.get_row(self.threads, &id.to_owned())
    }

    pub fn attention(&self, r: &mut ReadCx<'_>, id: &str) -> Attention {
        let projected = self.thread(r, id);
        let status = r.with_row(self.summaries, &id.to_owned(), |row| {
            row.map(|summary| summary.status)
        });
        Attention::derive(status, projected.as_deref())
    }

    pub fn workspace(&self, r: &mut ReadCx<'_>, id: &str) -> Option<WorkspaceSpec> {
        let workspace = r.with_row(self.summaries, &id.to_owned(), |row| {
            row.and_then(|summary| summary.workspace_id.clone())
        })?;
        r.with(self.catalog, |catalog| {
            catalog.workspaces.get(&workspace).cloned()
        })
    }

    pub fn pending_approvals(&self, r: &mut ReadCx<'_>) -> Vec<String> {
        r.with(self.approvals, |rows| {
            rows.iter().map(|row| row.thread.clone()).collect()
        })
    }

    pub fn pending_approval_count(&self, r: &mut ReadCx<'_>) -> usize {
        r.with(self.approvals, Vec::len)
    }

    pub(crate) fn waiting_approvals(&self, r: &mut ReadCx<'_>) -> Vec<WaitingApproval> {
        r.get(self.approvals)
    }
}

pub fn thread_title_text(thread: Option<&ThreadSummary>) -> &str {
    thread
        .map(|thread| thread.title.trim())
        .filter(|title| !title.is_empty())
        .unwrap_or("Untitled thread")
}

fn approvals(projection: &Projection) -> Vec<WaitingApproval> {
    projection
        .catalog
        .threads
        .iter()
        .filter(|(id, summary)| {
            !summary.archived
                && projection
                    .threads
                    .get(*id)
                    .map_or(summary.status == ThreadStatus::WaitingApproval, |thread| {
                        thread.pending_approval.is_some()
                    })
        })
        .map(|(id, _)| WaitingApproval {
            thread: id.clone(),
            request: projection.threads.get(id).and_then(|thread| {
                thread
                    .pending_approval
                    .as_ref()
                    .map(|request| request.id.clone())
            }),
        })
        .collect()
}

fn counted_parent(summary: &ThreadSummary) -> Option<&String> {
    if summary.archived {
        None
    } else {
        summary.parent_thread_id.as_ref()
    }
}
