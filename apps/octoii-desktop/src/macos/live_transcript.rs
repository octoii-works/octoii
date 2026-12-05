use std::{
    collections::{BTreeMap, VecDeque},
    path::Path,
    sync::Arc,
    time::Duration,
};

use octoii_client::{
    proc_os::TranscriptFrame,
    projection::ProcTranscript,
    ui_os::{DisplayCredential, UiError, WorkbenchSnapshot, observe_transcript},
};
use octoii_core::proc_kernel::{
    ProcInstance, TranscriptApply, TranscriptItem, TranscriptPosition, TranscriptProjection,
};
use tokio::sync::watch;

pub(super) type Selection = Option<(ProcInstance, Option<u64>)>;
const CAPACITY: usize = 128;

#[derive(Clone)]
pub(super) struct HotRows {
    target: ProcInstance,
    committed: VecDeque<(u64, TranscriptItem)>,
    waiting: Vec<TranscriptItem>,
}

impl HotRows {
    pub(super) fn merge(&self, snapshot: &mut WorkbenchSnapshot) {
        let Some(base) = snapshot.transcripts.get(&self.target) else {
            return;
        };
        let mut fold = TranscriptProjection::default();
        let mut seqs = BTreeMap::new();
        for (seq, item) in base.items.iter().chain(&self.committed) {
            seqs.entry(item.key.clone()).or_insert(*seq);
            fold.apply_committed(
                TranscriptPosition {
                    source_seq: *seq,
                    item_offset: 0,
                },
                item.clone(),
            );
        }
        let items = fold
            .into_items()
            .map(|item| (seqs[&item.key], item))
            .collect();
        let provisional = self
            .waiting
            .iter()
            .filter(|item| !seqs.contains_key(&item.key))
            .cloned()
            .collect();
        snapshot.transcripts.insert(
            self.target,
            Arc::new(ProcTranscript {
                instance: self.target,
                items,
                provisional,
                cold_gap: base.cold_gap.clone(),
                has_older_items: base.has_older_items,
            }),
        );
    }
}

pub(super) async fn follow(
    directory: &Path,
    credential: &DisplayCredential,
    selection: &mut watch::Receiver<Selection>,
    overlay: &watch::Sender<Option<HotRows>>,
) -> Result<(), UiError> {
    loop {
        overlay.send_replace(None);
        let Some((target, after)) = *selection.borrow_and_update() else {
            selection
                .changed()
                .await
                .map_err(|_| UiError::DisplayUnavailable)?;
            continue;
        };
        tokio::select! {
            biased;
            changed = selection.changed() => changed.map_err(|_| UiError::DisplayUnavailable)?,
            _ = follow_proc(directory, credential, target, after, overlay) => {
                selection.changed().await.map_err(|_| UiError::DisplayUnavailable)?;
            }
        }
    }
}

async fn follow_proc(
    directory: &Path,
    credential: &DisplayCredential,
    target: ProcInstance,
    mut after: Option<u64>,
    overlay: &watch::Sender<Option<HotRows>>,
) {
    let mut committed: VecDeque<(u64, TranscriptItem)> = VecDeque::new();
    loop {
        let mut projection = TranscriptProjection::default();
        let Ok(mut feed) = observe_transcript(directory, credential, target, after).await else {
            return;
        };
        for (seq, item) in &committed {
            projection.apply_committed(
                TranscriptPosition {
                    source_seq: *seq,
                    item_offset: 0,
                },
                item.clone(),
            );
        }
        loop {
            let Ok(Some(frame)) = feed.next_frame().await else {
                publish(overlay, target, &committed, Vec::new());
                return;
            };
            match frame {
                TranscriptFrame::Live(delta) => {
                    if projection.apply_live(delta) == TranscriptApply::Gap
                        || projection.items().count() > 2 * CAPACITY
                    {
                        break;
                    }
                }
                TranscriptFrame::Committed { seq, item } => {
                    if after.is_some_and(|previous| seq <= previous) {
                        break;
                    }
                    after = Some(seq);
                    projection.apply_committed(
                        TranscriptPosition {
                            source_seq: seq,
                            item_offset: 0,
                        },
                        item.clone(),
                    );
                    if committed.len() == CAPACITY {
                        committed.pop_front();
                    }
                    committed.push_back((seq, item));
                }
                TranscriptFrame::ResyncRequired => break,
                TranscriptFrame::Ended | TranscriptFrame::ColdGap => {
                    publish(overlay, target, &committed, Vec::new());
                    return;
                }
            }
            let waiting: Vec<_> = projection.provisional_items().cloned().collect();
            if projection.items().count() > 2 * CAPACITY {
                projection = TranscriptProjection::default();
                for (seq, item) in &committed {
                    projection.apply_committed(
                        TranscriptPosition {
                            source_seq: *seq,
                            item_offset: 0,
                        },
                        item.clone(),
                    );
                }
                for item in &waiting {
                    projection.apply_live(octoii_core::proc_kernel::LiveDelta {
                        key: item.key.clone(),
                        dispatch_id: item.dispatch_id,
                        revision: item.revision,
                        update: octoii_core::proc_kernel::TranscriptDelta::Replace(
                            item.content.clone(),
                        ),
                    });
                }
            }
            publish(overlay, target, &committed, waiting);
        }
        publish(overlay, target, &committed, Vec::new());
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn publish(
    overlay: &watch::Sender<Option<HotRows>>,
    target: ProcInstance,
    committed: &VecDeque<(u64, TranscriptItem)>,
    waiting: Vec<TranscriptItem>,
) {
    overlay.send_replace(Some(HotRows {
        target,
        committed: committed.clone(),
        waiting,
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::proc_kernel::{
        ItemId, MessageRole, ProcId, RunId, TranscriptContent, TranscriptKey,
    };

    fn message(id: &str, text: &str) -> TranscriptItem {
        TranscriptItem {
            key: TranscriptKey {
                run_id: RunId("turn".into()),
                item_id: ItemId(id.into()),
            },
            dispatch_id: None,
            revision: 1,
            content: TranscriptContent::Message {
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
        };
        let mut snapshot = WorkbenchSnapshot::default();
        hot.merge(&mut snapshot);
        assert!(snapshot.transcripts.is_empty());
        snapshot.transcripts.insert(
            target,
            Arc::new(ProcTranscript {
                instance: target,
                items: vec![(1, cold.clone())],
                provisional: Vec::new(),
                cold_gap: None,
                has_older_items: false,
            }),
        );
        hot.merge(&mut snapshot);
        let tail = &snapshot.transcripts[&target];
        assert_eq!(tail.items, [(1, cold)]);
        assert_eq!(tail.provisional, [next]);
    }
}
