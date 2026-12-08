use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Bound::{Excluded, Unbounded},
    rc::Rc,
    sync::RwLock,
};

use {
    octoii_core::{EntryBody, MessageRole, ProcInstance, SessionId},
    octoii_protocol::syscall::{EntryMatch, EntryPage, SessionSearchMatch},
};

const MAX_QUERY_BYTES: usize = 1024;

/// A local, disposable projection of committed transcript messages.
#[derive(Clone, Default)]
pub(crate) struct EntryIndex(Rc<RwLock<IndexState>>);

#[derive(Default)]
struct IndexState {
    streams: BTreeMap<ProcInstance, RegisteredStream>,
    last_scan: Option<ProcInstance>,
}

#[derive(Default)]
struct RegisteredStream {
    identity: Rc<()>,
    indexed: Rc<StreamIndex>,
}

#[derive(Clone, Default)]
struct StreamIndex {
    after: Option<u64>,
    messages: BTreeMap<u64, IndexedMessage>,
    trigrams: BTreeMap<[u8; 3], Vec<u64>>,
}

#[derive(Clone)]
struct IndexedMessage {
    markdown: String,
    folded: String,
    role: MessageRole,
    timestamp_ms: Option<u64>,
}

impl IndexedMessage {
    fn snippet(&self, match_start: usize) -> String {
        // Unicode lowercasing can change the number of bytes before a match.
        let mut folded = 0;
        let original = self
            .markdown
            .char_indices()
            .find_map(|(offset, ch)| {
                folded += ch.to_lowercase().map(char::len_utf8).sum::<usize>();
                (folded > match_start).then_some(offset)
            })
            .unwrap_or(0);
        let start = self
            .markdown
            .ceil_char_boundary(original.saturating_sub(64));
        let end = self
            .markdown
            .floor_char_boundary((start + 240).min(self.markdown.len()));
        let before = if start > 0 { "…" } else { "" };
        let after = if end < self.markdown.len() { "…" } else { "" };
        format!("{before}{}{after}", &self.markdown[start..end])
    }
}

pub(crate) struct IndexScan {
    pub(crate) target: ProcInstance,
    pub(crate) after: Option<u64>,
    identity: Rc<()>,
}

impl IndexScan {
    fn matches(&self, stream: &RegisteredStream) -> bool {
        Rc::ptr_eq(&self.identity, &stream.identity) && self.after == stream.indexed.after
    }
}

impl EntryIndex {
    pub(crate) fn next_stream(&self) -> Option<IndexScan> {
        let mut state = self.0.write().expect("entry index write");
        let (&target, stream) = state
            .last_scan
            .and_then(|last| state.streams.range((Excluded(last), Unbounded)).next())
            .or_else(|| state.streams.first_key_value())?;
        let scan = IndexScan {
            target,
            after: stream.indexed.after,
            identity: stream.identity.clone(),
        };
        state.last_scan = Some(target);
        Some(scan)
    }

    pub(crate) fn register(&self, proc: ProcInstance) {
        self.0
            .write()
            .expect("entry index write")
            .streams
            .entry(proc)
            .or_default();
    }

    pub(crate) fn discard(&self, scan: &IndexScan) {
        let mut state = self.0.write().expect("entry index write");
        if state
            .streams
            .get(&scan.target)
            .is_some_and(|stream| scan.matches(stream))
        {
            state.streams.remove(&scan.target);
        }
    }

    pub(crate) fn apply(&self, scan: &IndexScan, page: EntryPage) {
        let Some((last, _)) = page.entries.last() else {
            return;
        };
        let after = Some(*last);
        let messages = page
            .entries
            .into_iter()
            .filter_map(|(seq, item)| {
                let EntryBody::Message { role, markdown } = item.body else {
                    return None;
                };
                let folded = markdown.to_lowercase();
                let mut trigrams: Vec<[u8; 3]> = folded
                    .as_bytes()
                    .windows(3)
                    .map(|gram| [gram[0], gram[1], gram[2]])
                    .collect();
                trigrams.sort_unstable();
                trigrams.dedup();
                Some((
                    seq,
                    IndexedMessage {
                        markdown,
                        folded,
                        role,
                        timestamp_ms: item.timestamp_ms,
                    },
                    trigrams,
                ))
            })
            .collect::<Vec<_>>();
        let mut state = self.0.write().expect("entry index write");
        let Some(stream) = state
            .streams
            .get_mut(&scan.target)
            .filter(|stream| scan.matches(stream))
        else {
            return;
        };
        let stream = Rc::make_mut(&mut stream.indexed);
        for (seq, text, trigrams) in messages {
            for gram in trigrams {
                stream.trigrams.entry(gram).or_default().push(seq);
            }
            stream.messages.insert(seq, text);
        }
        stream.after = after;
    }

    pub(crate) fn query(query: &str) -> Option<String> {
        let query = query.trim();
        (!query.is_empty() && query.len() <= MAX_QUERY_BYTES).then(|| query.to_lowercase())
    }

    pub(crate) fn matching_sessions(
        &self,
        records: impl IntoIterator<Item = (ProcInstance, SessionId)>,
        query: &str,
    ) -> BTreeSet<SessionId> {
        let mut sessions = BTreeSet::new();
        for (_, session, stream) in self.snapshot(records) {
            if !sessions.contains(&session) && stream.matches(query).next().is_some() {
                sessions.insert(session);
            }
        }
        sessions
    }

    pub(crate) fn matches(
        &self,
        records: impl IntoIterator<Item = (ProcInstance, SessionId)>,
        query: &str,
        limit: usize,
    ) -> Vec<EntryMatch> {
        self.snapshot(records)
            .iter()
            .flat_map(|(proc, session, stream)| {
                stream.matches(query).map(|(seq, _, _)| EntryMatch {
                    proc: *proc,
                    session: *session,
                    seq,
                })
            })
            .take(limit)
            .collect()
    }

    pub(crate) fn transcript_matches(
        &self,
        records: impl IntoIterator<Item = (ProcInstance, SessionId)>,
        query: &str,
        limit: usize,
    ) -> Vec<SessionSearchMatch> {
        self.snapshot(records)
            .iter()
            .flat_map(|(proc, session, stream)| {
                stream
                    .matches(query)
                    .map(|(seq, message, at)| SessionSearchMatch {
                        session_id: *session,
                        proc_id: proc.proc_id,
                        seq,
                        role: message.role,
                        timestamp_ms: message.timestamp_ms,
                        snippet: message.snippet(at),
                    })
            })
            .take(limit)
            .collect()
    }

    fn snapshot(
        &self,
        records: impl IntoIterator<Item = (ProcInstance, SessionId)>,
    ) -> Vec<(ProcInstance, SessionId, Rc<StreamIndex>)> {
        let records: Vec<_> = records.into_iter().collect();
        let state = self.0.read().expect("entry index read");
        records
            .into_iter()
            .filter_map(|(proc, session)| {
                let stream = state.streams.get(&proc)?;
                Some((proc, session, stream.indexed.clone()))
            })
            .collect()
    }
}

impl StreamIndex {
    fn matches<'a>(
        &'a self,
        query: &'a str,
    ) -> impl Iterator<Item = (u64, &'a IndexedMessage, usize)> + 'a {
        let candidates: Box<dyn Iterator<Item = &u64>> = match query.as_bytes() {
            [a, b, c, ..] => Box::new(self.trigrams.get(&[*a, *b, *c]).into_iter().flatten().rev()),
            _ => Box::new(self.messages.keys().rev()),
        };
        candidates.filter_map(move |&seq| {
            let message = &self.messages[&seq];
            message.folded.find(query).map(|at| (seq, message, at))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::{EntryId, EntryKey, ProcEntry, ProcId, RunId};

    #[test]
    fn a_stale_scan_cannot_replace_or_remove_the_current_index() {
        let index = EntryIndex::default();
        let target = ProcInstance {
            proc_id: ProcId([1; 16]),
            instance_gen: 1,
        };
        let session = SessionId([2; 16]);
        let page = |seq, markdown: &str| EntryPage {
            entries: vec![(
                seq,
                ProcEntry {
                    key: EntryKey {
                        run_id: RunId("run".into()),
                        entry_id: EntryId("message".into()),
                    },
                    dispatch_id: None,
                    revision: 1,
                    timestamp_ms: None,
                    body: EntryBody::Message {
                        role: MessageRole::Assistant,
                        markdown: markdown.into(),
                    },
                },
            )],
            next_after: None,
            cold_gap: false,
        };

        index.register(target);
        let stale = index.next_stream().unwrap();
        index.discard(&stale);
        index.clone().register(target);
        let current = index.next_stream().unwrap();
        index.apply(&stale, page(1, "stale entry"));
        index.discard(&stale);
        index.apply(&current, page(2, "Current entry"));
        index.apply(&current, page(3, "stale cursor"));
        index.discard(&current);

        assert_eq!(index.next_stream().unwrap().after, Some(2));
        assert!(index.matches([(target, session)], "stale", 50).is_empty());
        assert_eq!(
            index.matching_sessions([(target, session)], "current"),
            BTreeSet::from([session])
        );
        assert_eq!(
            index.matches([(target, session)], "entry", 1),
            vec![EntryMatch {
                proc: target,
                session,
                seq: 2
            }]
        );
    }
}
