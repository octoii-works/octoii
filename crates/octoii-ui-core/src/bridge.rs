use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Bound::{Excluded, Unbounded},
    path::PathBuf,
    sync::Arc,
};

use octara::prelude::*;
use octoii_client::{
    RuntimeHandle,
    ipc::DaemonStatus,
    reactive::{CatalogProjection, EventHistory, EventRange, Projection, ThreadProjection},
    workspace::WorkspaceDiff,
};
use octoii_core::{
    agent::{AgentPhase, ThreadEvent, WatchRecord},
    catalog::{ThreadStatus, ThreadSummary, WorkspaceSpec},
    llm::Usage,
    schema::WatchId,
};

use crate::App;

#[derive(Clone)]
pub struct SharedWatches(pub Arc<BTreeMap<WatchId, WatchRecord>>);

impl PartialEq for SharedWatches {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

pub type Events = Arc<EventHistory>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Attention {
    Running,
    NeedsYou,
    Failed,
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
        } else if status == Some(ThreadStatus::Failed)
            || projected.is_some_and(|thread| {
                matches!(
                    thread
                        .events
                        .values()
                        .next_back()
                        .map(|event| event.as_ref()),
                    Some(octoii_core::agent::ThreadEvent::TurnFailed { .. })
                )
            })
        {
            Self::Failed
        } else {
            Self::Settled
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "Running",
            Self::NeedsYou => "Needs You",
            Self::Failed => "Failed",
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
    /// The shared tail supports append deltas. Historical ranges reconcile by snapshot.
    pub revision: Option<u64>,
}

pub enum EventChanges<'a> {
    Append(EventRange<'a>),
    Reset(EventRange<'a>),
}

impl SharedEvents {
    pub fn changes_since(&self, previous: Option<&Self>) -> Option<EventChanges<'_>> {
        if previous == Some(self) {
            return None;
        }
        let Some(previous) = previous
            .filter(|previous| self.revision.is_some() && self.revision == previous.revision)
        else {
            return Some(EventChanges::Reset(self.events.range(..)));
        };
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
            revision: Some(thread.history_revision),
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
    window: octoii_client::reactive::WindowId,
    pub catalog: Signal<Arc<CatalogProjection>>,
    pub summaries: StateList<String, ThreadSummary>,
    pub child_counts: StateList<String, usize>,
    pub threads: StateList<String, Arc<ThreadProjection>>,
    pub daemon: Signal<Option<DaemonStatus>>,
    pub focused_thread: Signal<Option<String>>,
    pub focused_views: Signal<BTreeMap<String, String>>,
    approvals: Signal<Vec<WaitingApproval>>,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct WaitingApproval {
    pub thread: String,
    pub request: Option<String>,
}

impl Bridge {
    pub fn window_id(self) -> octoii_client::reactive::WindowId {
        self.window
    }

    pub fn bind(b: &mut BuildCx<'_>, runtime: RuntimeHandle) -> Self {
        let mut updates = runtime.reactive().subscribe();
        let initial = updates.borrow_and_update().clone();
        let bridge = Self::new(
            b,
            &initial,
            runtime.daemon_status().ok(),
            runtime.reactive().window_id(),
        );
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

    fn new(
        b: &mut BuildCx<'_>,
        initial: &Projection,
        daemon: Option<DaemonStatus>,
        window: octoii_client::reactive::WindowId,
    ) -> Self {
        let mut child_counts = BTreeMap::new();
        for parent in initial.catalog.threads.values().filter_map(counted_parent) {
            *child_counts.entry(parent.clone()).or_insert(0) += 1;
        }
        Self {
            window,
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
            daemon: b.signal(daemon),
            focused_thread: b.signal(initial.window(window).thread.clone()),
            focused_views: b.signal(initial.window(window).focused_views.clone()),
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
        let old_focus = old.window(self.window);
        let next_focus = next.window(self.window);
        if old_focus.thread != next_focus.thread {
            w.set(self.focused_thread, next_focus.thread.clone());
        }
        if old_focus.focused_views != next_focus.focused_views {
            w.set(self.focused_views, next_focus.focused_views.clone());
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
        match &summary.lineage {
            octoii_core::schema::ThreadLineage::Subagent { parent, .. } => Some(parent),
            _ => None,
        }
    }
}

pub fn change_counts(diff: &WorkspaceDiff) -> (usize, u64, u64) {
    let (added, removed) = diff
        .files
        .iter()
        .fold((0u64, 0u64), |(added, removed), file| {
            (
                added.saturating_add(file.added),
                removed.saturating_add(file.removed),
            )
        });
    (diff.files.len(), added, removed)
}

pub fn changed_files(files: usize) -> String {
    if files == 1 {
        "1 changed file".to_owned()
    } else {
        format!("{files} changed files")
    }
}

pub fn host_name(r: &mut ReadCx<'_>, app: App, workspace: &WorkspaceSpec) -> String {
    let local = app.local_device(r);
    let Some((host, _)) = workspace.select_checkout(local) else {
        return "No ready checkout".into();
    };
    if host == local {
        return "This device".into();
    }
    r.with(app.data.catalog, |catalog| {
        catalog
            .devices
            .values()
            .find(|device| device.id == host)
            .map(|device| device.name.clone())
            .unwrap_or_else(|| "Remote device".into())
    })
}

pub fn workspace_root(r: &mut ReadCx<'_>, app: App, thread: &str) -> Option<String> {
    r.with(app.workspace_info, |workspaces| {
        workspaces.get(thread)?.root.clone()
    })
}

pub fn local_workspace_path(r: &mut ReadCx<'_>, app: App, thread: &str) -> Option<PathBuf> {
    let workspace = app.data.workspace(r, thread)?;
    let checkout = workspace.checkout(app.local_device(r))?;
    let root = workspace_root(r, app, thread).unwrap_or_else(|| checkout.root_path.clone());
    Some(PathBuf::from(root))
}

#[derive(Clone, PartialEq)]
pub struct Spending {
    pub context: Option<u64>,
    pub usage: Usage,
    pub partial: bool,
}

#[derive(Default)]
pub struct SpendingCache {
    source: Option<SharedEvents>,
    total: Option<Usage>,
    latest_context: Option<(u64, u64)>,
}

impl SpendingCache {
    pub fn update(&mut self, thread: &ThreadProjection) -> Option<Spending> {
        let events = SharedEvents::from(thread);
        if let Some(changes) = events.changes_since(self.source.as_ref()) {
            let range = match changes {
                EventChanges::Append(range) => range,
                EventChanges::Reset(range) => {
                    self.total = None;
                    self.latest_context = None;
                    range
                }
            };
            for (&seq, event) in range {
                let ThreadEvent::AssistantTurn(reply) = event.as_ref() else {
                    continue;
                };
                let usage = reply.usage;
                self.latest_context =
                    Some((seq, reply.context_tokens.unwrap_or(usage.input_tokens)));
                let total = self.total.get_or_insert(Usage {
                    cost_nanodollars: Some(0),
                    ..Usage::default()
                });
                total.input_tokens = total.input_tokens.saturating_add(usage.input_tokens);
                total.output_tokens = total.output_tokens.saturating_add(usage.output_tokens);
                total.cached_tokens = total.cached_tokens.saturating_add(usage.cached_tokens);
                total.cost_nanodollars = total
                    .cost_nanodollars
                    .zip(usage.cost_nanodollars)
                    .map(|(left, right)| left.saturating_add(right));
            }
        }
        self.source = Some(events);
        Some(Spending {
            context: self
                .latest_context
                .and_then(|(seq, context)| (seq >= thread.active_window_start).then_some(context)),
            usage: self.total?,
            partial: thread.history_before.is_some(),
        })
    }
}

pub fn token_count(tokens: u64) -> String {
    let (scale, suffix, precision) = match tokens {
        0..=999 => return tokens.to_string(),
        1_000..=999_999 => (1_000.0, 'K', 1),
        _ => (1_000_000.0, 'M', 2),
    };
    let scaled = format!("{:.*}", precision, tokens as f64 / scale);
    format!(
        "{}{suffix}",
        scaled.trim_end_matches('0').trim_end_matches('.')
    )
}
