//! Keep bounded committed entries and provisional updates for one Proc instance.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
};

use octoii_core::{
    DispatchId, EntryApply, EntryPosition, EntryProjection, ProcEntry, ProcInstance,
};
use octoii_protocol::{projection::ProcEntries, rpc::EntryFrame, window::WindowSnapshot};

const CAPACITY: usize = 128;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryConnection {
    Live,
    Resyncing,
    ColdGap,
    Ended,
    Disconnected,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LiveEntrySnapshot {
    pub target: ProcInstance,
    pub after: Option<u64>,
    pub committed: VecDeque<(u64, ProcEntry)>,
    pub provisional: Vec<ProcEntry>,
    pub active_turn: Option<DispatchId>,
    pub connection: EntryConnection,
}

impl LiveEntrySnapshot {
    pub fn merge(&self, snapshot: &mut WindowSnapshot) {
        let Some(base) = snapshot
            .proc_entries
            .get(&self.target)
            .filter(|base| base.instance == self.target)
        else {
            return;
        };

        let mut fold = EntryProjection::default();
        let mut seqs = BTreeMap::new();
        for (seq, item) in base.entries.iter().chain(&self.committed) {
            seqs.entry(item.key.clone()).or_insert(*seq);
            fold.apply_committed(position(*seq), item.clone());
        }
        let entries = fold
            .into_entries()
            .map(|item| (seqs[&item.key], item))
            .collect();
        let provisional = self
            .provisional
            .iter()
            .filter(|item| !seqs.contains_key(&item.key))
            .cloned()
            .collect();
        snapshot.proc_entries.insert(
            self.target,
            Arc::new(ProcEntries {
                instance: self.target,
                entries,
                provisional,
                cold_gap: base.cold_gap.clone(),
                has_older_items: base.has_older_items,
            }),
        );
        if snapshot
            .active_turn
            .is_none_or(|(target, _)| target == self.target)
        {
            snapshot.active_turn = self.active_turn.map(|id| (self.target, id));
        }
    }
}

pub struct EntryTimeline {
    state: LiveEntrySnapshot,
    projection: EntryProjection,
}

impl EntryTimeline {
    pub fn new(target: ProcInstance, after: Option<u64>) -> Self {
        Self {
            state: LiveEntrySnapshot {
                target,
                after,
                committed: VecDeque::new(),
                provisional: Vec::new(),
                active_turn: None,
                connection: EntryConnection::Live,
            },
            projection: EntryProjection::default(),
        }
    }

    pub fn latest(&self) -> &LiveEntrySnapshot {
        &self.state
    }

    pub fn apply(&mut self, frame: EntryFrame) -> EntryConnection {
        if !matches!(
            self.state.connection,
            EntryConnection::Live | EntryConnection::Resyncing
        ) {
            return self.state.connection;
        }
        self.state.connection = EntryConnection::Live;
        match frame {
            EntryFrame::ActiveTurn(dispatch) => self.state.active_turn = dispatch,
            EntryFrame::Live(delta) => {
                if self.projection.apply_live(delta) == EntryApply::Gap
                    || self.projection.provisional_entries().count() > CAPACITY
                {
                    return self.finish(EntryConnection::Resyncing);
                }
            }
            EntryFrame::Committed { seq, item } => {
                if self.state.after.is_some_and(|after| seq <= after) {
                    return self.finish(EntryConnection::Resyncing);
                }
                self.state.after = Some(seq);
                self.projection.apply_committed(position(seq), item.clone());
                if self.state.committed.len() == CAPACITY {
                    self.state.committed.pop_front();
                }
                self.state.committed.push_back((seq, item));
            }
            EntryFrame::ResyncRequired => return self.finish(EntryConnection::Resyncing),
            EntryFrame::ColdGap => return self.finish(EntryConnection::ColdGap),
            EntryFrame::Ended => return self.finish(EntryConnection::Ended),
        }
        self.state.provisional = self.projection.provisional_entries().cloned().collect();
        if self.projection.entries().count() > 2 * CAPACITY {
            self.rebuild();
        }
        EntryConnection::Live
    }

    fn finish(&mut self, connection: EntryConnection) -> EntryConnection {
        self.state.connection = connection;
        self.state.active_turn = None;
        self.state.provisional.clear();
        self.rebuild();
        connection
    }

    fn rebuild(&mut self) {
        self.projection = EntryProjection::default();
        for (seq, item) in &self.state.committed {
            self.projection
                .apply_committed(position(*seq), item.clone());
        }
        for item in &self.state.provisional {
            self.projection.apply_live(octoii_core::EntryDelta {
                key: item.key.clone(),
                dispatch_id: item.dispatch_id,
                revision: item.revision,
                update: octoii_core::EntryPatch::Replace(item.body.clone()),
            });
        }
    }
}

fn position(seq: u64) -> EntryPosition {
    EntryPosition {
        source_seq: seq,
        entry_offset: 0,
    }
}

#[cfg(unix)]
mod connection {
    use super::*;
    use crate::{
        HostError, Result,
        runtime::{AbortOnDrop, on_runtime},
        session_host::WindowAccess,
    };
    use tokio::sync::watch;

    pub struct LiveEntries {
        state: watch::Receiver<LiveEntrySnapshot>,
        _task: AbortOnDrop,
    }

    impl LiveEntries {
        pub async fn connect(
            window: &WindowAccess,
            target: ProcInstance,
            after: Option<u64>,
        ) -> Result<Self> {
            let handle = window.handle.clone();
            let client = window.client.clone();
            let mut lifetime = window.lifetime.clone();
            on_runtime(&handle.clone(), async move {
                let mut feed = tokio::select! {
                    biased;
                    _ = lifetime.changed() => return Err(HostError::Disconnected),
                    feed = client.observe_window_entries(target, after) => feed?,
                };
                let mut timeline = EntryTimeline::new(target, after);
                let (publish, state) = watch::channel(timeline.latest().clone());
                let publish = StreamState(publish);
                let task = handle.spawn(async move {
                    let mut retried = None;
                    loop {
                        let frame = tokio::select! {
                            biased;
                            _ = lifetime.changed() => break,
                            frame = feed.next_frame() => frame,
                        };
                        let Ok(Some(frame)) = frame else {
                            break;
                        };
                        let connection = timeline.apply(frame);
                        let snapshot = timeline.latest().clone();
                        let after = snapshot.after;
                        publish.0.send_replace(snapshot);
                        match connection {
                            EntryConnection::Live => {}
                            EntryConnection::Resyncing if retried != Some(after) => {
                                retried = Some(after);
                                feed = tokio::select! {
                                    biased;
                                    _ = lifetime.changed() => break,
                                    feed = client.observe_window_entries(target, after) => {
                                        let Ok(feed) = feed else { break; };
                                        feed
                                    },
                                };
                            }
                            _ => break,
                        }
                    }
                });
                Ok(Self {
                    state,
                    _task: AbortOnDrop(task.abort_handle()),
                })
            })
            .await
        }

        pub fn subscribe(&self) -> watch::Receiver<LiveEntrySnapshot> {
            self.state.clone()
        }

        pub fn latest(&self) -> LiveEntrySnapshot {
            self.state.borrow().clone()
        }
    }

    struct StreamState(watch::Sender<LiveEntrySnapshot>);

    impl Drop for StreamState {
        fn drop(&mut self) {
            self.0.send_if_modified(|state| {
                if matches!(
                    state.connection,
                    EntryConnection::Ended | EntryConnection::ColdGap
                ) {
                    return false;
                }
                state.active_turn = None;
                state.provisional.clear();
                state.connection = EntryConnection::Disconnected;
                true
            });
        }
    }
}

#[cfg(unix)]
pub use connection::LiveEntries;

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::{
        EntryBody, EntryDelta, EntryId, EntryKey, EntryPatch, MessageRole, ProcId, RunId,
    };

    fn entry(id: &str, markdown: &str) -> ProcEntry {
        ProcEntry {
            key: EntryKey {
                run_id: RunId("run".into()),
                entry_id: EntryId(id.into()),
            },
            dispatch_id: Some(DispatchId([6; 16])),
            revision: 1,
            body: EntryBody::Message {
                role: MessageRole::Assistant,
                markdown: markdown.into(),
            },
        }
    }

    #[test]
    fn resync_discards_provisional_rows_and_preserves_the_authenticated_cursor() {
        let target = ProcInstance {
            proc_id: ProcId([3; 16]),
            instance_gen: 7,
        };
        let committed = entry("durable", "committed");
        let live = entry("speculative", "buffered");
        let mut timeline = EntryTimeline::new(target, Some(5));
        timeline.apply(EntryFrame::Committed {
            seq: 9,
            item: committed.clone(),
        });
        timeline.apply(EntryFrame::Live(EntryDelta {
            key: live.key.clone(),
            dispatch_id: live.dispatch_id,
            revision: live.revision,
            update: EntryPatch::Replace(live.body.clone()),
        }));
        timeline.apply(EntryFrame::ActiveTurn(live.dispatch_id));
        assert_eq!(timeline.latest().provisional, vec![live]);
        assert_eq!(
            timeline.apply(EntryFrame::ResyncRequired),
            EntryConnection::Resyncing
        );
        assert!(timeline.latest().provisional.is_empty());
        assert_eq!(timeline.latest().active_turn, None);
        assert_eq!(timeline.latest().after, Some(9));
        assert_eq!(
            timeline.latest().committed,
            VecDeque::from([(9, committed)])
        );
        assert_eq!(
            timeline.apply(EntryFrame::ColdGap),
            EntryConnection::ColdGap
        );
    }
}
