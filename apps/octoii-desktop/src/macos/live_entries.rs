use std::{
    collections::{BTreeMap, VecDeque},
    path::Path,
    sync::Arc,
    time::Duration,
};

use octoii_client::{
    projection::ProcEntries,
    rpc::EntryFrame,
    rpc::{OctoiiClient, WindowCredential, WindowError, WindowSnapshot},
};
use octoii_core::{
    DispatchId, EntryApply, EntryPosition, EntryProjection, ProcEntry, ProcInstance,
};
use tokio::sync::watch;

pub(super) type Selection = Option<(ProcInstance, Option<u64>)>;
const CAPACITY: usize = 128;

#[derive(Clone)]
pub(super) struct HotRows {
    target: ProcInstance,
    committed: VecDeque<(u64, ProcEntry)>,
    waiting: Vec<ProcEntry>,
    turn: Option<DispatchId>,
}

impl HotRows {
    pub(super) fn merge(&self, snapshot: &mut WindowSnapshot) {
        snapshot.active_turn = self.turn.map(|dispatch| (self.target, dispatch));
        let Some(base) = snapshot.proc_entries.get(&self.target) else {
            return;
        };
        let mut fold = EntryProjection::default();
        let mut seqs = BTreeMap::new();
        for (seq, item) in base.entries.iter().chain(&self.committed) {
            seqs.entry(item.key.clone()).or_insert(*seq);
            fold.apply_committed(
                EntryPosition {
                    source_seq: *seq,
                    entry_offset: 0,
                },
                item.clone(),
            );
        }
        let entries = fold
            .into_entries()
            .map(|item| (seqs[&item.key], item))
            .collect();
        let provisional = self
            .waiting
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
    }
}

pub(super) async fn follow(
    directory: &Path,
    credential: &WindowCredential,
    selection: &mut watch::Receiver<Selection>,
    overlay: &watch::Sender<Option<HotRows>>,
) -> Result<(), WindowError> {
    loop {
        overlay.send_replace(None);
        let Some((target, after)) = *selection.borrow_and_update() else {
            selection
                .changed()
                .await
                .map_err(|_| WindowError::WindowUnavailable)?;
            continue;
        };
        tokio::select! {
            biased;
            changed = selection.changed() => changed.map_err(|_| WindowError::WindowUnavailable)?,
            _ = follow_proc(directory, credential, target, after, overlay) => {
                selection.changed().await.map_err(|_| WindowError::WindowUnavailable)?;
            }
        }
    }
}

async fn follow_proc(
    directory: &Path,
    credential: &WindowCredential,
    target: ProcInstance,
    mut after: Option<u64>,
    overlay: &watch::Sender<Option<HotRows>>,
) {
    let mut committed: VecDeque<(u64, ProcEntry)> = VecDeque::new();
    loop {
        let mut projection = EntryProjection::default();
        let client = OctoiiClient::window(directory, credential);
        let mut feed = match client.observe_window_entries(target, after).await {
            Ok(feed) => feed,
            // Daemons predating the window-specific feed still stream entries.
            Err(_) => match client.observe_entries(target, after).await {
                Ok(feed) => feed,
                Err(_) => return,
            },
        };
        let mut turn = None;
        for (seq, item) in &committed {
            projection.apply_committed(
                EntryPosition {
                    source_seq: *seq,
                    entry_offset: 0,
                },
                item.clone(),
            );
        }
        loop {
            let Ok(Some(frame)) = feed.next_frame().await else {
                publish(overlay, target, &committed, Vec::new(), None);
                return;
            };
            match frame {
                EntryFrame::ActiveTurn(dispatch) => turn = dispatch,
                EntryFrame::Live(delta) => {
                    if projection.apply_live(delta) == EntryApply::Gap
                        || projection.entries().count() > 2 * CAPACITY
                    {
                        break;
                    }
                }
                EntryFrame::Committed { seq, item } => {
                    if after.is_some_and(|previous| seq <= previous) {
                        break;
                    }
                    after = Some(seq);
                    projection.apply_committed(
                        EntryPosition {
                            source_seq: seq,
                            entry_offset: 0,
                        },
                        item.clone(),
                    );
                    if committed.len() == CAPACITY {
                        committed.pop_front();
                    }
                    committed.push_back((seq, item));
                }
                EntryFrame::ResyncRequired => break,
                EntryFrame::Ended | EntryFrame::ColdGap => {
                    publish(overlay, target, &committed, Vec::new(), None);
                    return;
                }
            }
            let waiting: Vec<_> = projection.provisional_entries().cloned().collect();
            if projection.entries().count() > 2 * CAPACITY {
                projection = EntryProjection::default();
                for (seq, item) in &committed {
                    projection.apply_committed(
                        EntryPosition {
                            source_seq: *seq,
                            entry_offset: 0,
                        },
                        item.clone(),
                    );
                }
                for item in &waiting {
                    projection.apply_live(octoii_core::EntryDelta {
                        key: item.key.clone(),
                        dispatch_id: item.dispatch_id,
                        revision: item.revision,
                        update: octoii_core::EntryPatch::Replace(item.body.clone()),
                    });
                }
            }
            publish(overlay, target, &committed, waiting, turn);
        }
        publish(overlay, target, &committed, Vec::new(), None);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn publish(
    overlay: &watch::Sender<Option<HotRows>>,
    target: ProcInstance,
    committed: &VecDeque<(u64, ProcEntry)>,
    waiting: Vec<ProcEntry>,
    turn: Option<DispatchId>,
) {
    overlay.send_replace(Some(HotRows {
        target,
        committed: committed.clone(),
        waiting,
        turn,
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::{EntryBody, EntryId, EntryKey, MessageRole, ProcId, RunId};

    fn message(id: &str, text: &str) -> ProcEntry {
        ProcEntry {
            key: EntryKey {
                run_id: RunId("turn".into()),
                entry_id: EntryId(id.into()),
            },
            dispatch_id: None,
            revision: 1,
            body: EntryBody::Message {
                role: MessageRole::Assistant,
                markdown: text.into(),
            },
        }
    }

    #[test]
    fn scoped_hot_items_do_not_replace_cold_receipts() {
        let target = ProcInstance {
            proc_id: ProcId([2; 16]),
            instance_gen: 3,
        };
        let cold = message("one", "committed");
        let next = message("two", "provisional");
        let hot = HotRows {
            target,
            committed: VecDeque::from([(1, cold.clone())]),
            waiting: vec![message("one", "late duplicate"), next.clone()],
            turn: None,
        };
        let mut snapshot = WindowSnapshot::default();
        hot.merge(&mut snapshot);
        assert!(snapshot.proc_entries.is_empty());
        snapshot.proc_entries.insert(
            target,
            Arc::new(ProcEntries {
                instance: target,
                entries: vec![(1, cold.clone())],
                provisional: Vec::new(),
                cold_gap: None,
                has_older_items: false,
            }),
        );
        hot.merge(&mut snapshot);
        let tail = &snapshot.proc_entries[&target];
        assert_eq!(tail.entries, [(1, cold)]);
        assert_eq!(tail.provisional, [next]);
    }
}
