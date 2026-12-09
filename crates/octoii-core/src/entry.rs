//! Provider-neutral Proc entries and the per-Proc live/durable fold.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::ids::id_type;

use super::{HostId, ProcInstance, SessionId};

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct RunId(pub String);

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct EntryId(pub String);

id_type!(DispatchId, 16);

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
pub struct EntryKey {
    pub run_id: RunId,
    pub entry_id: EntryId,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ProcEntry {
    pub key: EntryKey,
    pub dispatch_id: Option<DispatchId>,
    pub revision: u64,
    pub body: EntryBody,
    pub timestamp_ms: Option<u64>,
}

pub struct FinishedRun {
    pub entries: Vec<ProcEntry>,
    pub status: NoticeKind,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryBody {
    Message {
        role: MessageRole,
        markdown: String,
        #[serde(default)]
        attachments: Vec<ArtifactLink>,
    },
    Reasoning {
        summary: Option<String>,
        detail: String,
    },
    Action(ProcAction),
    Plan(Vec<PlanStep>),
    Interaction(InteractionPrompt),
    Artifact(ArtifactLink),
    Status(StatusEntry),
    Checkpoint {
        summary: String,
        covers_up_to_seq: u64,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    User,
    Assistant,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcAction {
    Explore {
        operations: Vec<InspectOp>,
        state: ExecState,
    },
    Command {
        label: String,
        command: Option<String>,
        state: ExecState,
        exit_code: Option<i32>,
        #[serde(default)]
        output_tail: Option<String>,
        #[serde(default)]
        output_artifact: Option<ArtifactLink>,
    },
    FileEdit {
        files: Vec<FileEdit>,
        state: ExecState,
        unified_patch: Option<String>,
    },
    ToolCall {
        name: String,
        state: ExecState,
        summary: Option<String>,
    },
}

/// Keep the latest 40 lines and at most 4 KiB of UTF-8, including the final newline.
pub fn command_output_tail(output: &str) -> &str {
    let start = output.ceil_char_boundary(output.len().saturating_sub(4096));
    let suffix = &output[start..];
    let lines = suffix.strip_suffix('\n').unwrap_or(suffix);
    lines
        .rmatch_indices('\n')
        .nth(39)
        .map_or(suffix, |(i, _)| &suffix[i + 1..])
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FileEdit {
    pub path: String,
    pub previous_path: Option<String>,
    pub patch: Option<FilePatch>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FilePatch {
    pub before: Option<String>,
    pub after: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InspectOp {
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
pub enum ExecState {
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
    pub state: ExecState,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct InteractionPrompt {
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
#[serde(deny_unknown_fields)]
pub struct ArtifactLink {
    pub session_id: SessionId,
    pub title: String,
    pub content: ArtifactPointer,
}

impl ArtifactLink {
    pub fn is_valid_for(&self, session: SessionId) -> bool {
        self.session_id == session && self.content.is_valid()
    }
}

/// The synchronized address of an artifact whose bytes remain on its origin.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactPointer {
    pub origin: HostId,
    pub digest: [u8; 32],
    pub size: u32,
}

impl ArtifactPointer {
    pub const MAX_BYTES: usize = 8 * 1024 * 1024;

    pub fn is_valid(self) -> bool {
        self.size != 0 && self.size as usize <= Self::MAX_BYTES
    }

    pub fn matches_bytes(self, bytes: &[u8]) -> bool {
        self.is_valid()
            && self.size as usize == bytes.len()
            && self.digest == *blake3::hash(bytes).as_bytes()
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusEntry {
    SubProc {
        instance: ProcInstance,
        label: String,
    },
    Notice {
        kind: NoticeKind,
        summary: String,
    },
    Schedule(crate::schedule::ScheduleNotice),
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
pub struct EntryDelta {
    pub key: EntryKey,
    pub dispatch_id: Option<DispatchId>,
    pub revision: u64,
    pub update: EntryPatch,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryPatch {
    Append {
        kind: TextKind,
        offset: u64,
        text: String,
    },
    Replace(EntryBody),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextKind {
    Message(MessageRole),
    Reasoning,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryApply {
    Updated,
    Unchanged,
    Gap,
}

/// Order assigned by the committed Proc log, independent of live arrival order.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct EntryPosition {
    pub source_seq: u64,
    pub entry_offset: usize,
}

struct Entry {
    item: ProcEntry,
    position: Option<EntryPosition>,
}

/// Fold one Proc generation's stream. The authoritative item replaces any
/// provisional body for the same key and seals it against late live deltas.
#[derive(Default)]
pub struct EntryProjection {
    entries: Vec<Entry>,
    indices: BTreeMap<EntryKey, usize>,
    committed: BTreeMap<(EntryPosition, EntryKey), usize>,
}

impl EntryProjection {
    /// Drop provisional entries before applying a resynchronized live stream.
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

    pub fn entries(&self) -> impl Iterator<Item = &ProcEntry> {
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

    pub fn provisional_entries(&self) -> impl Iterator<Item = &ProcEntry> {
        self.entries
            .iter()
            .filter(|entry| entry.position.is_none())
            .map(|entry| &entry.item)
    }

    pub fn into_entries(mut self) -> impl Iterator<Item = ProcEntry> {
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

    pub fn apply_live(&mut self, delta: EntryDelta) -> EntryApply {
        if let Some(&index) = self.indices.get(&delta.key) {
            let entry = &mut self.entries[index];
            if entry.position.is_some() || delta.revision <= entry.item.revision {
                return EntryApply::Unchanged;
            }
            match delta.update {
                EntryPatch::Append { kind, offset, text } => {
                    let Some(target) = text_mut(&mut entry.item.body, kind) else {
                        return EntryApply::Gap;
                    };
                    if target.len() as u64 != offset {
                        return EntryApply::Gap;
                    }
                    target.push_str(&text);
                }
                EntryPatch::Replace(body) => entry.item.body = body,
            }
            entry.item.revision = delta.revision;
            entry.item.dispatch_id = delta.dispatch_id.or(entry.item.dispatch_id);
        } else {
            let body = match delta.update {
                EntryPatch::Append {
                    kind,
                    offset: 0,
                    text,
                } => kind.body(text),
                EntryPatch::Append { .. } => return EntryApply::Gap,
                EntryPatch::Replace(body) => body,
            };
            self.insert(
                ProcEntry {
                    key: delta.key,
                    dispatch_id: delta.dispatch_id,
                    revision: delta.revision,
                    timestamp_ms: None,
                    body,
                },
                None,
            );
        }
        EntryApply::Updated
    }

    pub fn apply_committed(&mut self, position: EntryPosition, item: ProcEntry) -> EntryApply {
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
                        EntryApply::Unchanged
                    } else {
                        EntryApply::Updated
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
        EntryApply::Updated
    }

    fn insert(&mut self, item: ProcEntry, position: Option<EntryPosition>) {
        let index = self.entries.len();
        self.indices.insert(item.key.clone(), index);
        if let Some(position) = position {
            self.committed.insert((position, item.key.clone()), index);
        }
        self.entries.push(Entry { item, position });
    }

    pub fn get(&self, key: &EntryKey) -> Option<&ProcEntry> {
        self.indices
            .get(key)
            .map(|index| &self.entries[*index].item)
    }
}

/// Driver-local accumulation. IDs passed here must be stable within the run.
pub struct RunBuffer {
    pub id: RunId,
    pub dispatch_id: Option<DispatchId>,
    projection: EntryProjection,
}

impl RunBuffer {
    pub fn new(id: RunId, dispatch_id: Option<DispatchId>) -> Self {
        Self {
            id,
            dispatch_id,
            projection: EntryProjection::default(),
        }
    }

    pub fn append(&mut self, id: EntryId, kind: TextKind, text: String) -> Option<EntryDelta> {
        if text.is_empty() {
            return None;
        }
        let key = EntryKey {
            run_id: self.id.clone(),
            entry_id: id,
        };
        let offset = match self.projection.get(&key) {
            Some(item) => text_ref(&item.body, kind)?.len() as u64,
            None => 0,
        };
        self.emit(key, EntryPatch::Append { kind, offset, text })
    }

    pub fn replace(&mut self, id: EntryId, body: EntryBody) -> Option<EntryDelta> {
        let key = EntryKey {
            run_id: self.id.clone(),
            entry_id: id,
        };
        if self
            .projection
            .get(&key)
            .is_some_and(|item| item.body == body)
        {
            return None;
        }
        self.emit(key, EntryPatch::Replace(body))
    }

    pub fn entries(&self) -> impl Iterator<Item = &ProcEntry> {
        self.projection.entries()
    }

    /// Discard entries from a provider round that did not complete.
    pub fn truncate(&mut self, len: usize) {
        self.projection.entries.truncate(len);
        self.projection.indices.retain(|_, index| *index < len);
    }

    pub fn finish(self) -> Vec<ProcEntry> {
        self.projection
            .entries
            .into_iter()
            .map(|entry| entry.item)
            .collect()
    }

    fn emit(&mut self, key: EntryKey, update: EntryPatch) -> Option<EntryDelta> {
        let revision = self
            .projection
            .get(&key)
            .map_or(0, |item| item.revision)
            .checked_add(1)?;
        let delta = EntryDelta {
            key,
            dispatch_id: self.dispatch_id,
            revision,
            update,
        };
        (self.projection.apply_live(delta.clone()) == EntryApply::Updated).then_some(delta)
    }
}

impl TextKind {
    fn body(self, text: String) -> EntryBody {
        match self {
            Self::Message(role) => EntryBody::Message {
                role,
                markdown: text,
                attachments: Vec::new(),
            },
            Self::Reasoning => EntryBody::Reasoning {
                summary: None,
                detail: text,
            },
        }
    }
}

fn text_ref(body: &EntryBody, kind: TextKind) -> Option<&str> {
    match (body, kind) {
        (EntryBody::Message { role, markdown, .. }, TextKind::Message(requested))
            if *role == requested =>
        {
            Some(markdown)
        }
        (EntryBody::Reasoning { detail, .. }, TextKind::Reasoning) => Some(detail),
        _ => None,
    }
}

fn text_mut(body: &mut EntryBody, kind: TextKind) -> Option<&mut String> {
    match (body, kind) {
        (EntryBody::Message { role, markdown, .. }, TextKind::Message(requested))
            if *role == requested =>
        {
            Some(markdown)
        }
        (EntryBody::Reasoning { detail, .. }, TextKind::Reasoning) => Some(detail),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn command_output_keeps_the_latest_forty_lines() {
        let output = (0..=40)
            .map(|line| format!("line {line}\r\n"))
            .collect::<String>();
        let tail = command_output_tail(&output);
        assert_eq!(tail.lines().count(), 40);
        assert!(tail.starts_with("line 1\r\n"));
        assert!(tail.ends_with("line 40\r\n"));
        assert_eq!(command_output_tail("last line"), "last line");
        assert_eq!(command_output_tail(""), "");
    }

    #[test]
    fn command_output_byte_limit_preserves_utf8_boundaries() {
        let ascii = "a".repeat(4097);
        assert_eq!(command_output_tail(&ascii).len(), 4096);
        let utf8 = "🙂".repeat(1024) + "x";
        let tail = command_output_tail(&utf8);
        assert_eq!(tail.len(), 4093);
        assert_eq!(tail, &utf8[4..]);
    }

    #[test]
    fn message_and_command_accept_omitted_json_fields() {
        assert_eq!(
            serde_json::from_str::<EntryBody>(r#"{"message":{"role":"user","markdown":"hello"}}"#)
                .unwrap(),
            EntryBody::Message {
                role: MessageRole::User,
                markdown: "hello".into(),
                attachments: vec![]
            },
        );
        assert!(matches!(
            serde_json::from_str::<ProcAction>(
                r#"{"command":{"label":"Run","command":null,"state":"completed","exit_code":0}}"#
            )
            .unwrap(),
            ProcAction::Command {
                output_tail: None,
                output_artifact: None,
                ..
            }
        ));
    }
    use super::*;

    #[test]
    fn artifact_identity_binds_its_session_size_and_digest() {
        let session = SessionId([1; 16]);
        let bytes = b"fixture";
        let link = ArtifactLink {
            session_id: session,
            title: "Tool output".into(),
            content: ArtifactPointer {
                origin: HostId([2; 32]),
                digest: *blake3::hash(bytes).as_bytes(),
                size: bytes.len().try_into().unwrap(),
            },
        };
        assert!(link.is_valid_for(session));
        assert!(!link.is_valid_for(SessionId([3; 16])));
        assert!(link.content.matches_bytes(bytes));
        assert!(!link.content.matches_bytes(b"changed"));
        assert!(!link.content.matches_bytes(b""));
    }

    #[test]
    fn committed_item_repairs_live_gap_and_late_chunks_cannot_duplicate_it() {
        let mut writer = RunBuffer::new(RunId("run".into()), Some(DispatchId([2; 16])));
        let kind = TextKind::Message(MessageRole::Assistant);
        let id = EntryId("message".into());
        let first = writer.append(id.clone(), kind, "你好".into()).unwrap();
        let second = writer.append(id, kind, "**世界**".into()).unwrap();
        let [committed]: [ProcEntry; 1] = writer.finish().try_into().unwrap();
        let position = EntryPosition {
            source_seq: 100,
            entry_offset: 0,
        };
        let mut reader = EntryProjection::default();
        assert_eq!(reader.apply_live(second.clone()), EntryApply::Gap);
        assert_eq!(reader.apply_live(first.clone()), EntryApply::Updated);
        assert_eq!(reader.apply_live(first), EntryApply::Unchanged);
        assert_eq!(
            reader.apply_committed(position, committed.clone()),
            EntryApply::Updated
        );
        assert_eq!(reader.apply_live(second), EntryApply::Unchanged);
        assert_eq!(
            reader.apply_committed(position, committed.clone()),
            EntryApply::Unchanged
        );
        assert_eq!(reader.entries().collect::<Vec<_>>(), [&committed]);
        assert_eq!(
            serde_json::from_slice::<ProcEntry>(&serde_json::to_vec(&committed).unwrap()).unwrap(),
            committed,
        );
    }

    #[test]
    fn committed_order_wins_over_reordered_live_items_and_cold_replays() {
        let run_id = RunId("run".into());
        let mut writer = RunBuffer::new(run_id, None);
        let kind = TextKind::Message(MessageRole::Assistant);
        let a = writer
            .append(EntryId("a".into()), kind, "first".into())
            .unwrap();
        let b = writer
            .append(EntryId("b".into()), kind, "second".into())
            .unwrap();
        let cold = writer.finish();
        let [first, second] = cold.as_slice() else {
            panic!("two entries")
        };
        let mut reader = EntryProjection::default();
        reader.apply_live(b);
        reader.apply_live(a);
        reader.apply_committed(
            EntryPosition {
                source_seq: 2,
                entry_offset: 0,
            },
            second.clone(),
        );
        reader.apply_committed(
            EntryPosition {
                source_seq: 1,
                entry_offset: 0,
            },
            first.clone(),
        );
        let mut revised = first.clone();
        revised.revision += 1;
        reader.apply_committed(
            EntryPosition {
                source_seq: 3,
                entry_offset: 0,
            },
            revised.clone(),
        );
        assert_eq!(reader.entries().collect::<Vec<_>>(), [&revised, second]);
        assert_eq!(
            reader.into_entries().collect::<Vec<_>>(),
            [revised, second.clone()]
        );
    }
}
