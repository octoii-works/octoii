use std::collections::BTreeSet;

use bytes::Bytes;
use siphon_db::{
    DerivedIndex, FlatStateIndex, GcsFilterIndex, GcsParams, KeyDiff, KeyRange, ScopeReader,
    TrigramIndex,
};
use siphon_store::{AuthVerifier, ChunkStore, RefStore, ScopeKeyResolver};

use crate::{
    agent::{MessagePart, ThreadEvent},
    catalog::{THREADS, ThreadSummary},
    memory::{MEMORY_ENTRIES, MemoryEntry},
    schema::{EVENTS, decode},
    view::ViewEvidence,
};

#[derive(Clone, Copy)]
pub enum SearchScope {
    Catalog,
    Thread,
    Memory,
}

impl SearchScope {
    pub fn prefix(self) -> &'static [u8] {
        match self {
            Self::Catalog => THREADS,
            Self::Thread => EVENTS,
            Self::Memory => MEMORY_ENTRIES,
        }
    }

    pub fn range(self) -> KeyRange {
        KeyRange::prefix(self.prefix())
    }

    fn project(self, value: &[u8]) -> Option<String> {
        match self {
            Self::Catalog => Some(decode::<ThreadSummary>(value).ok()?.title),
            Self::Memory => {
                let memory = decode::<MemoryEntry>(value).ok()?;
                Some(format!("{}\n{}", memory.title, memory.body))
            }
            Self::Thread => thread_text(decode(value).ok()?),
        }
    }
}

pub struct SearchIndex {
    source: SearchScope,
    values: FlatStateIndex,
    terms: TrigramIndex,
    filters: GcsFilterIndex,
}

impl SearchIndex {
    pub fn new(source: SearchScope, params: GcsParams) -> Self {
        Self {
            source,
            values: FlatStateIndex::default(),
            terms: TrigramIndex::default(),
            filters: GcsFilterIndex::new(params),
        }
    }

    pub async fn load<C, R, A, K>(
        scope: &ScopeReader<C, R, A, K>,
        source: SearchScope,
        params: GcsParams,
    ) -> siphon_db::Result<Self>
    where
        C: ChunkStore,
        R: RefStore,
        A: AuthVerifier,
        K: ScopeKeyResolver,
    {
        let snapshot = scope.snapshot().await?;
        let mut index = Self::new(source, params);
        index.apply_range(scope.range(&snapshot, source.range()).await?);
        Ok(index)
    }

    pub fn get(&self, key: &[u8]) -> Option<&Bytes> {
        self.values.get(key)
    }

    pub fn search(&self, query: &str) -> Vec<&Bytes> {
        let mut keys = self.terms.search(query.to_lowercase().as_bytes());
        keys.sort_unstable();
        keys
    }

    pub fn filter(&self) -> siphon_db::Result<Vec<u8>> {
        self.filters.export()
    }
}

impl DerivedIndex for SearchIndex {
    fn apply(&mut self, diff: &KeyDiff) {
        if !diff.key().starts_with(self.source.prefix()) {
            return;
        }
        let key = diff.key();
        if let Some(previous) = self
            .values
            .get(key)
            .and_then(|value| self.source.project(value))
        {
            for token in words(&previous.to_lowercase()) {
                self.filters.apply(&KeyDiff::Delete {
                    key: token_key(key, token),
                });
            }
        }
        self.values.apply(diff);
        if let Some(text) = self
            .values
            .get(key)
            .and_then(|value| self.source.project(value))
        {
            let normalized = text.to_lowercase();
            for token in words(&normalized) {
                self.filters.apply(&KeyDiff::Put {
                    key: token_key(key, token),
                    value: Bytes::copy_from_slice(token.as_bytes()),
                });
            }
            self.terms.apply(&KeyDiff::Put {
                key: Bytes::copy_from_slice(key),
                value: Bytes::from(normalized),
            });
        } else {
            self.terms.apply(&KeyDiff::Delete {
                key: Bytes::copy_from_slice(key),
            });
        }
    }
}

fn words(text: &str) -> BTreeSet<&str> {
    text.split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect()
}

fn token_key(key: &[u8], token: &str) -> Bytes {
    Bytes::from([key, b"\0", token.as_bytes()].concat())
}

fn thread_text(event: ThreadEvent) -> Option<String> {
    match event {
        ThreadEvent::UserMessage { parts, .. } => Some(
            parts
                .iter()
                .filter_map(|part| match part {
                    MessagePart::Content(crate::llm::InputContent::InputText { text }) => {
                        Some(text.as_str())
                    }
                    MessagePart::Content(_) => None,
                    MessagePart::ViewRef(reference) => match &reference.evidence {
                        ViewEvidence::Text { snippet } => Some(snippet.as_str()),
                        ViewEvidence::Snapshot { .. } => reference.note.as_deref(),
                    },
                    MessagePart::Quote { excerpt, .. } => Some(excerpt.as_str()),
                })
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        ThreadEvent::AssistantTurn(turn) => Some(turn.text),
        ThreadEvent::ViewUpdated { title, .. } => Some(title),
        ThreadEvent::WatchTriggered { reason, .. } => Some(reason),
        ThreadEvent::CompactionRecap { summary, .. }
        | ThreadEvent::InterruptNotice { summary, .. }
        | ThreadEvent::TurnFailed { summary } => Some(summary),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use siphon_db::GcsFilter;
    use siphon_store::ScopeId;

    use crate::{catalog::ThreadStatus, schema::encode};

    #[test]
    fn catalog_projection_excludes_secrets_and_applies_deletions() {
        let params = GcsParams::basic([1; 16]);
        let mut index = SearchIndex::new(SearchScope::Catalog, params);
        let summary = ThreadSummary {
            id: "id".into(),
            scope_id: ScopeId([0; 16]),
            title: "Plan Project".into(),
            pinned: false,
            archived: false,
            status: ThreadStatus::Idle,
            workspace_id: None,
            lineage: crate::schema::ThreadLineage::Root,
            latest_excerpt: None,
            context_label: None,
            active_watch_count: 0,
            completed_turn: None,
            active_view_id: None,
            updated_hlc: Default::default(),
        };
        index.apply_range([
            (
                Bytes::from_static(b"secret/token"),
                Bytes::from_static(b"secret value"),
            ),
            (Bytes::from_static(b"t/id"), encode(&summary).unwrap()),
        ]);
        assert!(index.search("secret").is_empty());
        assert_eq!(index.search("project").len(), 1);
        assert!(
            GcsFilter::decode(params, &index.filter().unwrap())
                .unwrap()
                .contains(b"project")
        );
        index.apply(&KeyDiff::Delete {
            key: Bytes::from_static(b"t/id"),
        });
        assert!(index.search("project").is_empty());
        assert!(index.get(b"t/id").is_none());
        assert_eq!(index.filter().unwrap(), [0]);
    }
}
