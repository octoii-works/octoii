//! Provider-neutral transcript records and the per-Proc live/durable fold.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::{BlockRef, DiffRef, ProcInstance};

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct RunId(pub String);

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct ItemId(pub String);

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct DispatchId(pub [u8; 16]);

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct TranscriptKey {
    pub run_id: RunId,
    pub item_id: ItemId,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TranscriptItem {
    pub key: TranscriptKey,
    pub dispatch_id: Option<DispatchId>,
    pub revision: u64,
    pub content: TranscriptContent,
}

pub struct FinishedTranscript {
    pub items: Vec<TranscriptItem>,
    pub status: NoticeKind,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptContent {
    Message {
        role: MessageRole,
        markdown: String,
    },
    Reasoning {
        summary: Option<String>,
        detail: String,
    },
    WorkStep(WorkStep),
    Plan(Vec<PlanStep>),
    Interaction(TranscriptInteraction),
    ArtifactRef(TranscriptArtifact),
    Status(TranscriptStatus),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    User,
    Assistant,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkStep {
    Explore {
        operations: Vec<Exploration>,
        state: StepState,
    },
    Command {
        label: String,
        command: Option<String>,
        state: StepState,
        exit_code: Option<i32>,
    },
    FileEdit {
        files: Vec<FileEdit>,
        state: StepState,
        unified_patch: Option<String>,
    },
    ToolCall {
        name: String,
        state: StepState,
        summary: Option<String>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileEdit {
    pub path: String,
    pub previous_path: Option<String>,
    pub diff: Option<DiffRef>,
    pub patch: Option<FilePatch>,
    pub lines: Vec<DiffLine>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FilePatch {
    pub before: Option<String>,
    pub after: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub line: u32,
    pub text: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffLineKind {
    Context,
    Added,
    Removed,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Exploration {
    Read {
        path: String,
    },
    Search {
        query: Option<String>,
        label: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepState {
    Pending,
    Running,
    Completed,
    Failed,
    Cancelled,
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PlanStep {
    pub label: String,
    pub state: StepState,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TranscriptInteraction {
    pub request_id: String,
    pub kind: InteractionKind,
    /// Public summary only. The request payload and submission are host-owned.
    pub summary: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionKind {
    Approval,
    Question,
    SecretRequest,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TranscriptArtifact {
    pub block: BlockRef,
    pub title: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptStatus {
    SubProc {
        instance: ProcInstance,
        label: String,
    },
    Notice {
        kind: NoticeKind,
        summary: String,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeKind {
    Information,
    Completed,
    Cancelled,
    Failed,
    Expired,
    NeedsHandoff,
    Quota,
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct LiveDelta {
    pub key: TranscriptKey,
    pub dispatch_id: Option<DispatchId>,
    pub revision: u64,
    pub update: TranscriptDelta,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptDelta {
    Append {
        kind: TextKind,
        offset: u64,
        text: String,
    },
    Replace(TranscriptContent),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextKind {
    Message(MessageRole),
    Reasoning,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TranscriptApply {
    Updated,
    Unchanged,
    Gap,
}

/// Order assigned by the committed Proc log, independent of live arrival order.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct TranscriptPosition {
    pub source_seq: u64,
    pub item_offset: usize,
}

struct Entry {
    item: TranscriptItem,
    position: Option<TranscriptPosition>,
}

/// Fold one Proc generation's stream. The authoritative item replaces any
/// provisional content for the same key and seals it against late live deltas.
#[derive(Default)]
pub struct TranscriptProjection {
    entries: Vec<Entry>,
    indices: BTreeMap<TranscriptKey, usize>,
    committed: BTreeMap<(TranscriptPosition, TranscriptKey), usize>,
}

impl TranscriptProjection {
    /// Drop provisional items before applying a resynchronized live stream.
    pub fn discard_live(&mut self) {
        let entries = std::mem::take(&mut self.entries);
        self.indices.clear();
        self.committed.clear();
        for entry in entries {
            if entry.position.is_some() {
                self.insert(entry.item, entry.position);
            }
        }
    }

    pub fn items(&self) -> impl Iterator<Item = &TranscriptItem> {
        self.committed
            .values()
            .map(|index| &self.entries[*index].item)
            .chain(
                self.entries
                    .iter()
                    .filter(|entry| entry.position.is_none())
                    .map(|entry| &entry.item),
            )
    }

    pub fn provisional_items(&self) -> impl Iterator<Item = &TranscriptItem> {
        self.entries
            .iter()
            .filter(|entry| entry.position.is_none())
            .map(|entry| &entry.item)
    }

    pub fn into_items(mut self) -> impl Iterator<Item = TranscriptItem> {
        self.entries
            .sort_by(|left, right| match (left.position, right.position) {
                (Some(left_pos), Some(right_pos)) => {
                    (left_pos, &left.item.key).cmp(&(right_pos, &right.item.key))
                }
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            });
        self.entries.into_iter().map(|entry| entry.item)
    }

    pub fn apply_live(&mut self, delta: LiveDelta) -> TranscriptApply {
        if let Some(&index) = self.indices.get(&delta.key) {
            let entry = &mut self.entries[index];
            if entry.position.is_some() || delta.revision <= entry.item.revision {
                return TranscriptApply::Unchanged;
            }
            match delta.update {
                TranscriptDelta::Append { kind, offset, text } => {
                    let Some(target) = text_mut(&mut entry.item.content, kind) else {
                        return TranscriptApply::Gap;
                    };
                    if target.len() as u64 != offset {
                        return TranscriptApply::Gap;
                    }
                    target.push_str(&text);
                }
                TranscriptDelta::Replace(content) => entry.item.content = content,
            }
            entry.item.revision = delta.revision;
            entry.item.dispatch_id = delta.dispatch_id.or(entry.item.dispatch_id);
        } else {
            let content = match delta.update {
                TranscriptDelta::Append {
                    kind,
                    offset: 0,
                    text,
                } => kind.content(text),
                TranscriptDelta::Append { .. } => return TranscriptApply::Gap,
                TranscriptDelta::Replace(content) => content,
            };
            self.insert(
                TranscriptItem {
                    key: delta.key,
                    dispatch_id: delta.dispatch_id,
                    revision: delta.revision,
                    content,
                },
                None,
            );
        }
        TranscriptApply::Updated
    }

    pub fn apply_committed(
        &mut self,
        position: TranscriptPosition,
        item: TranscriptItem,
    ) -> TranscriptApply {
        if let Some(&index) = self.indices.get(&item.key) {
            let entry = &mut self.entries[index];
            if let Some(previous) = entry.position {
                let position = previous.min(position);
                if position != previous {
                    self.committed.remove(&(previous, item.key.clone()));
                    self.committed.insert((position, item.key.clone()), index);
                    entry.position = Some(position);
                }
                if item.revision <= entry.item.revision {
                    return if position == previous {
                        TranscriptApply::Unchanged
                    } else {
                        TranscriptApply::Updated
                    };
                }
            } else {
                self.committed.insert((position, item.key.clone()), index);
                entry.position = Some(position);
            }
            entry.item = item;
        } else {
            self.insert(item, Some(position));
        }
        TranscriptApply::Updated
    }

    fn insert(&mut self, item: TranscriptItem, position: Option<TranscriptPosition>) {
        let index = self.entries.len();
        self.indices.insert(item.key.clone(), index);
        if let Some(position) = position {
            self.committed.insert((position, item.key.clone()), index);
        }
        self.entries.push(Entry { item, position });
    }

    pub fn get(&self, key: &TranscriptKey) -> Option<&TranscriptItem> {
        self.indices
            .get(key)
            .map(|index| &self.entries[*index].item)
    }
}

/// Driver-local accumulation. IDs passed here must be stable within the run.
pub struct TranscriptRun {
    pub id: RunId,
    pub dispatch_id: Option<DispatchId>,
    projection: TranscriptProjection,
}

impl TranscriptRun {
    pub fn new(id: RunId, dispatch_id: Option<DispatchId>) -> Self {
        Self {
            id,
            dispatch_id,
            projection: TranscriptProjection::default(),
        }
    }

    pub fn append(&mut self, id: ItemId, kind: TextKind, text: String) -> Option<LiveDelta> {
        if text.is_empty() {
            return None;
        }
        let key = TranscriptKey {
            run_id: self.id.clone(),
            item_id: id,
        };
        let offset = match self.projection.get(&key) {
            Some(item) => text_ref(&item.content, kind)?.len() as u64,
            None => 0,
        };
        self.emit(key, TranscriptDelta::Append { kind, offset, text })
    }

    pub fn replace(&mut self, id: ItemId, content: TranscriptContent) -> Option<LiveDelta> {
        let key = TranscriptKey {
            run_id: self.id.clone(),
            item_id: id,
        };
        if self
            .projection
            .get(&key)
            .is_some_and(|item| item.content == content)
        {
            return None;
        }
        self.emit(key, TranscriptDelta::Replace(content))
    }

    pub fn items(&self) -> impl Iterator<Item = &TranscriptItem> {
        self.projection.items()
    }

    pub fn finish(self) -> Vec<TranscriptItem> {
        self.projection
            .entries
            .into_iter()
            .map(|entry| entry.item)
            .collect()
    }

    fn emit(&mut self, key: TranscriptKey, update: TranscriptDelta) -> Option<LiveDelta> {
        let revision = self
            .projection
            .get(&key)
            .map_or(0, |item| item.revision)
            .checked_add(1)?;
        let delta = LiveDelta {
            key,
            dispatch_id: self.dispatch_id,
            revision,
            update,
        };
        (self.projection.apply_live(delta.clone()) == TranscriptApply::Updated).then_some(delta)
    }
}

impl TextKind {
    fn content(self, text: String) -> TranscriptContent {
        match self {
            Self::Message(role) => TranscriptContent::Message {
                role,
                markdown: text,
            },
            Self::Reasoning => TranscriptContent::Reasoning {
                summary: None,
                detail: text,
            },
        }
    }
}

/// The shared Direct/Builtin assistant text representation. Both the live
/// snapshot and its durable response use the generation of the driver attempt.
pub(crate) fn assistant_items(
    generation: u64,
    revision: u64,
    text: &str,
    reasoning: &str,
) -> Vec<TranscriptItem> {
    let run_id = RunId(format!("assistant/{generation}"));
    let mut items = Vec::with_capacity(2);
    for (id, kind, text) in [
        ("reasoning", TextKind::Reasoning, reasoning),
        ("message", TextKind::Message(MessageRole::Assistant), text),
    ] {
        if !text.is_empty() {
            items.push(TranscriptItem {
                key: TranscriptKey {
                    run_id: run_id.clone(),
                    item_id: ItemId(id.into()),
                },
                dispatch_id: None,
                revision,
                content: kind.content(text.into()),
            });
        }
    }
    items
}

fn text_ref(content: &TranscriptContent, kind: TextKind) -> Option<&str> {
    match (content, kind) {
        (TranscriptContent::Message { role, markdown }, TextKind::Message(requested))
            if *role == requested =>
        {
            Some(markdown)
        }
        (TranscriptContent::Reasoning { detail, .. }, TextKind::Reasoning) => Some(detail),
        _ => None,
    }
}

fn text_mut(content: &mut TranscriptContent, kind: TextKind) -> Option<&mut String> {
    match (content, kind) {
        (TranscriptContent::Message { role, markdown }, TextKind::Message(requested))
            if *role == requested =>
        {
            Some(markdown)
        }
        (TranscriptContent::Reasoning { detail, .. }, TextKind::Reasoning) => Some(detail),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn committed_item_repairs_live_gap_and_late_chunks_cannot_duplicate_it() {
        let mut writer = TranscriptRun::new(RunId("run".into()), Some(DispatchId([2; 16])));
        let kind = TextKind::Message(MessageRole::Assistant);
        let id = ItemId("message".into());
        let first = writer.append(id.clone(), kind, "你好".into()).unwrap();
        let second = writer.append(id, kind, "**世界**".into()).unwrap();
        let [committed]: [TranscriptItem; 1] = writer.finish().try_into().unwrap();
        let position = TranscriptPosition {
            source_seq: 100,
            item_offset: 0,
        };
        let mut reader = TranscriptProjection::default();
        assert_eq!(reader.apply_live(second.clone()), TranscriptApply::Gap);
        assert_eq!(reader.apply_live(first.clone()), TranscriptApply::Updated);
        assert_eq!(reader.apply_live(first), TranscriptApply::Unchanged);
        assert_eq!(
            reader.apply_committed(position, committed.clone()),
            TranscriptApply::Updated
        );
        assert_eq!(reader.apply_live(second), TranscriptApply::Unchanged);
        assert_eq!(
            reader.apply_committed(position, committed.clone()),
            TranscriptApply::Unchanged
        );
        assert_eq!(reader.items().collect::<Vec<_>>(), [&committed]);
        assert_eq!(
            serde_json::from_slice::<TranscriptItem>(&serde_json::to_vec(&committed).unwrap())
                .unwrap(),
            committed,
        );
    }

    #[test]
    fn committed_order_wins_over_reordered_live_items_and_cold_replays() {
        let run_id = RunId("run".into());
        let mut writer = TranscriptRun::new(run_id, None);
        let kind = TextKind::Message(MessageRole::Assistant);
        let a = writer
            .append(ItemId("a".into()), kind, "first".into())
            .unwrap();
        let b = writer
            .append(ItemId("b".into()), kind, "second".into())
            .unwrap();
        let cold = writer.finish();
        let [first, second] = cold.as_slice() else {
            panic!("two items")
        };
        let mut reader = TranscriptProjection::default();
        reader.apply_live(b);
        reader.apply_live(a);
        reader.apply_committed(
            TranscriptPosition {
                source_seq: 2,
                item_offset: 0,
            },
            second.clone(),
        );
        reader.apply_committed(
            TranscriptPosition {
                source_seq: 1,
                item_offset: 0,
            },
            first.clone(),
        );
        let mut revised = first.clone();
        revised.revision += 1;
        reader.apply_committed(
            TranscriptPosition {
                source_seq: 3,
                item_offset: 0,
            },
            revised.clone(),
        );
        assert_eq!(reader.items().collect::<Vec<_>>(), [&revised, second]);
        assert_eq!(
            reader.into_items().collect::<Vec<_>>(),
            [revised, second.clone()]
        );
    }
}
