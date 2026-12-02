//! Ordered copy-on-write event pages shared between immutable client snapshots.

use octoii_core::agent::ThreadEvent;
use std::{
    collections::BTreeMap,
    ops::{Bound, Index, RangeBounds},
    sync::Arc,
};

type Page = BTreeMap<u64, Arc<ThreadEvent>>;
const PAGE_SIZE: u64 = 64;

pub type EventRange<'a> = Box<dyn DoubleEndedIterator<Item = (&'a u64, &'a Arc<ThreadEvent>)> + 'a>;

#[derive(Clone, Default)]
pub struct EventHistory {
    pages: BTreeMap<u64, Arc<Page>>,
    count: usize,
}

impl EventHistory {
    pub fn len(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn get(&self, seq: &u64) -> Option<&Arc<ThreadEvent>> {
        self.pages.get(&(seq / PAGE_SIZE))?.get(seq)
    }

    pub fn contains_key(&self, seq: &u64) -> bool {
        self.get(seq).is_some()
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = (&u64, &Arc<ThreadEvent>)> {
        self.pages.values().flat_map(|page| page.iter())
    }

    pub fn keys(&self) -> impl DoubleEndedIterator<Item = &u64> {
        self.iter().map(|(key, _)| key)
    }

    pub fn values(&self) -> impl DoubleEndedIterator<Item = &Arc<ThreadEvent>> {
        self.iter().map(|(_, event)| event)
    }

    pub fn first_key_value(&self) -> Option<(&u64, &Arc<ThreadEvent>)> {
        self.iter().next()
    }

    pub fn last_key_value(&self) -> Option<(&u64, &Arc<ThreadEvent>)> {
        self.iter().next_back()
    }

    pub fn range(&self, range: impl RangeBounds<u64>) -> EventRange<'_> {
        let first = match range.start_bound() {
            Bound::Included(&seq) => Some(seq),
            Bound::Excluded(&seq) => seq.checked_add(1),
            Bound::Unbounded => Some(0),
        };
        let last = match range.end_bound() {
            Bound::Included(&seq) => Some(seq),
            Bound::Excluded(&seq) => seq.checked_sub(1),
            Bound::Unbounded => Some(u64::MAX),
        };
        match (first, last) {
            (Some(first), Some(last)) if first <= last => Box::new(
                self.pages
                    .range(first / PAGE_SIZE..=last / PAGE_SIZE)
                    .flat_map(move |(_, page)| page.range(first..=last)),
            ),
            _ => Box::new(std::iter::empty()),
        }
    }

    pub fn insert(&mut self, seq: u64, event: Arc<ThreadEvent>) {
        let page = self.pages.entry(seq / PAGE_SIZE).or_default();
        if Arc::make_mut(page).insert(seq, event).is_none() {
            self.count += 1;
        }
    }

    pub(super) fn retain_from(&mut self, first: u64) {
        self.pages = self.pages.split_off(&(first / PAGE_SIZE));
        if let Some(page) = self.pages.get_mut(&(first / PAGE_SIZE)) {
            if page.first_key_value().is_some_and(|(&seq, _)| seq < first) {
                *page = Arc::new(
                    page.range(first..)
                        .map(|(&seq, event)| (seq, event.clone()))
                        .collect(),
                );
            }
            if page.is_empty() {
                self.pages.remove(&(first / PAGE_SIZE));
            }
        }
        self.count = self.pages.values().map(|page| page.len()).sum();
    }

    pub(super) fn remove(&mut self, seq: &u64) {
        let key = seq / PAGE_SIZE;
        if let Some(page) = self.pages.get_mut(&key) {
            if Arc::make_mut(page).remove(seq).is_some() {
                self.count -= 1;
            }
            if page.is_empty() {
                self.pages.remove(&key);
            }
        }
    }
}

impl Index<&u64> for EventHistory {
    type Output = Arc<ThreadEvent>;

    fn index(&self, seq: &u64) -> &Self::Output {
        self.get(seq).expect("projected event sequence")
    }
}

impl Extend<(u64, Arc<ThreadEvent>)> for EventHistory {
    fn extend<I: IntoIterator<Item = (u64, Arc<ThreadEvent>)>>(&mut self, events: I) {
        for (seq, event) in events {
            self.insert(seq, event);
        }
    }
}

impl FromIterator<(u64, Arc<ThreadEvent>)> for EventHistory {
    fn from_iter<T: IntoIterator<Item = (u64, Arc<ThreadEvent>)>>(events: T) -> Self {
        let mut history = Self::default();
        history.extend(events);
        history
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trimming_a_shared_prefix_only_copies_the_boundary_page() {
        let event = Arc::new(ThreadEvent::TurnCancelled);
        let previous: EventHistory = (0..1000).map(|seq| (seq, event.clone())).collect();
        let mut next = previous.clone();
        next.retain_from(173);
        assert_eq!(next.len(), 827);
        assert_eq!(next.first_key_value().unwrap().0, &173);
        for (&key, page) in &next.pages {
            assert_eq!(
                Arc::ptr_eq(page, &previous.pages[&key]),
                key != 173 / PAGE_SIZE
            );
        }
        next.retain_from(1000);
        assert!(next.is_empty());
        assert_eq!(previous.len(), 1000);
    }

    #[test]
    fn append_in_a_shared_snapshot_only_copies_the_written_page() {
        let event = Arc::new(ThreadEvent::TurnCancelled);
        let previous: EventHistory = (0..1000).map(|seq| (seq, event.clone())).collect();
        let mut next = previous.clone();
        next.insert(1000, event);
        assert_eq!(previous.len(), 1000);
        assert_eq!(next.len(), 1001);
        for (&key, page) in &previous.pages {
            assert_eq!(
                Arc::ptr_eq(page, &next.pages[&key]),
                key != 1000 / PAGE_SIZE
            );
        }
        assert_eq!(
            next.range(60..=65).map(|(seq, _)| *seq).collect::<Vec<_>>(),
            (60..=65).collect::<Vec<_>>()
        );
        assert_eq!(
            next.range((Bound::Excluded(u64::MAX), Bound::Unbounded))
                .count(),
            0
        );
    }
}
