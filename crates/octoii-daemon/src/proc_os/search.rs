use std::collections::BTreeMap;
use std::ops::Bound::{Excluded, Unbounded};

use octoii_core::proc_kernel::{
    MessageRole, ProcInstance, ProcRecord, SessionId, TranscriptContent, TranscriptMatch,
    TranscriptPage,
};

const MAX_QUERY_BYTES: usize = 1024;

/// A local, disposable projection of committed assistant messages.
#[derive(Default)]
pub(super) struct TranscriptIndex {
    streams: BTreeMap<ProcInstance, StreamIndex>,
    last_scan: Option<ProcInstance>,
}

#[derive(Default)]
struct StreamIndex {
    after: Option<u64>,
    messages: BTreeMap<u64, String>,
    trigrams: BTreeMap<[u8; 3], Vec<u64>>,
}

impl TranscriptIndex {
    pub(super) fn next_stream(&mut self) -> Option<(ProcInstance, Option<u64>)> {
        let next = self
            .last_scan
            .and_then(|last| self.streams.range((Excluded(last), Unbounded)).next())
            .or_else(|| self.streams.first_key_value())?;
        self.last_scan = Some(*next.0);
        Some((*next.0, next.1.after))
    }

    pub(super) fn register(&mut self, proc: ProcInstance) {
        self.streams.entry(proc).or_default();
    }

    pub(super) fn remove(&mut self, proc: ProcInstance) {
        self.streams.remove(&proc);
    }

    pub(super) fn apply(&mut self, proc: ProcInstance, page: TranscriptPage) {
        let stream = self.streams.entry(proc).or_default();
        for (seq, item) in page.items {
            stream.after = Some(seq);
            if let TranscriptContent::Message {
                role: MessageRole::Assistant,
                markdown,
            } = item.content
            {
                stream.insert(seq, markdown);
            }
        }
    }

    pub(super) fn query(query: &str) -> Option<String> {
        let query = query.trim();
        (!query.is_empty() && query.len() <= MAX_QUERY_BYTES).then(|| query.to_lowercase())
    }

    pub(super) fn matches<'a>(
        &'a self,
        records: impl Iterator<Item = &'a ProcRecord> + 'a,
        query: &'a str,
    ) -> impl Iterator<Item = TranscriptMatch> + 'a {
        records
            .filter_map(|record| {
                Some((
                    record.instance(),
                    record.session_id,
                    self.streams.get(&record.instance())?,
                ))
            })
            .flat_map(move |(proc, session, stream)| stream.matches(proc, session, query))
    }
}

impl StreamIndex {
    fn insert(&mut self, seq: u64, markdown: String) {
        let text = markdown.to_lowercase();
        let mut trigrams: Vec<[u8; 3]> = text
            .as_bytes()
            .windows(3)
            .map(|gram| [gram[0], gram[1], gram[2]])
            .collect();
        trigrams.sort_unstable();
        trigrams.dedup();
        for gram in trigrams {
            self.trigrams.entry(gram).or_default().push(seq);
        }
        self.messages.insert(seq, text);
    }

    fn matches<'a>(
        &'a self,
        proc: ProcInstance,
        session: SessionId,
        query: &'a str,
    ) -> Box<dyn Iterator<Item = TranscriptMatch> + 'a> {
        let candidates: Box<dyn Iterator<Item = &u64>> = match query.as_bytes() {
            [a, b, c, ..] => Box::new(self.trigrams.get(&[*a, *b, *c]).into_iter().flatten().rev()),
            _ => Box::new(self.messages.keys().rev()),
        };
        Box::new(candidates.filter_map(move |&seq| {
            self.messages[&seq]
                .contains(query)
                .then_some(TranscriptMatch { session, proc, seq })
        }))
    }
}
