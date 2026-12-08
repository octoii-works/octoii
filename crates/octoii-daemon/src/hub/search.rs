use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Bound::{Excluded, Unbounded},
    rc::Rc,
    sync::RwLock,
};

use {
    octoii_core::{EntryBody, MessageRole, ProcInstance, SessionId},
    octoii_protocol::syscall::{EntryMatch, EntryPage},
};

const MAX_QUERY_BYTES: usize = 1024;

/// A local, disposable projection of committed assistant messages.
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
    messages: BTreeMap<u64, String>,
    trigrams: BTreeMap<[u8; 3], Vec<u64>>,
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
                let EntryBody::Message {
                    role: MessageRole::Assistant,
                    markdown,
                } = item.body
                else {
                    return None;
                };
                let text = markdown.to_lowercase();
                let mut trigrams: Vec<[u8; 3]> = text
                    .as_bytes()
                    .windows(3)
                    .map(|gram| [gram[0], gram[1], gram[2]])
                    .collect();
                trigrams.sort_unstable();
                trigrams.dedup();
                Some((seq, text, trigrams))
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
        for (proc, session, stream) in self.snapshot(records) {
            if !sessions.contains(&session) && stream.matches(proc, session, query).next().is_some()
            {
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
            .flat_map(|(proc, session, stream)| stream.matches(*proc, *session, query))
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
        proc: ProcInstance,
        session: SessionId,
        query: &'a str,
    ) -> Box<dyn Iterator<Item = EntryMatch> + 'a> {
        let candidates: Box<dyn Iterator<Item = &u64>> = match query.as_bytes() {
            [a, b, c, ..] => Box::new(self.trigrams.get(&[*a, *b, *c]).into_iter().flatten().rev()),
            _ => Box::new(self.messages.keys().rev()),
        };
        Box::new(candidates.filter_map(move |&seq| {
            self.messages[&seq]
                .contains(query)
                .then_some(EntryMatch { session, proc, seq })
        }))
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
