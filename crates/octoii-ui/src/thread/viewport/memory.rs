//! Per-thread transcript viewport memory, scroll bookmarks, and zero-jump anchor mode.

use std::{collections::BTreeMap, sync::Arc};

use octara::prelude::*;

use super::{BlockKey, Entries, Entry, TimelineRow};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ViewportAnchor {
    FollowScroll,
    HoldRow,
}

#[derive(Clone, Copy)]
pub(super) struct AnchorMode(pub(super) Signal<ViewportAnchor>);

pub(in crate::thread) fn anchored_disclosure(b: &mut BuildCx<'_>) -> Binding<bool> {
    let open = b.signal(false);
    let anchor = b.context::<AnchorMode>();
    b.binding(
        move |r| r.get(open),
        move |w, expanded| {
            if let Some(AnchorMode(anchor)) = anchor {
                w.set_if_changed(anchor, ViewportAnchor::HoldRow);
            }
            w.set_if_changed(open, expanded);
        },
    )
}

#[derive(Clone)]
struct Bookmark {
    position: ExtentPosition<BlockKey>,
    sequence: Option<u64>,
}

pub(super) fn sequence(
    r: &mut ReadCx<'_>,
    entries: Entries,
    position: &ExtentPosition<BlockKey>,
) -> Option<u64> {
    let AnchorState::Row { key: (key, _), .. } = position.anchor.as_ref()? else {
        return None;
    };
    match key.entry {
        Entry::History(seq) => Some(seq),
        Entry::Assistant(id) => r.with_row(entries, key, |row| match row {
            Some(TimelineRow::Assistant { sequence, .. }) => Some(*sequence),
            _ => Some(id.0),
        }),
        _ => None,
    }
}

/// Extents are keyed by thread as well as block. Alternating cache handles let the outgoing
/// list save its last anchor at cleanup without overwriting the incoming list's restore point.
#[derive(Clone, Copy)]
pub(crate) struct ViewportMemory {
    caches: [ExtentCache<BlockKey>; 2],
    next: ScopedState<usize>,
    anchors: ScopedState<BTreeMap<Arc<str>, Bookmark>>,
}

impl ViewportMemory {
    pub(crate) fn new(b: &mut BuildCx<'_>) -> Self {
        Self {
            caches: [ExtentCache::new(b), ExtentCache::new(b)],
            next: b.alloc_scoped_state(0),
            anchors: b.alloc_scoped_state(BTreeMap::new()),
        }
    }

    pub(in crate::thread) fn bookmark(self, r: &mut ReadCx<'_>, thread: &str) -> Option<u64> {
        r.scoped_state(self.anchors)?.get(thread)?.sequence
    }

    pub(super) fn mount(
        self,
        b: &mut BuildCx<'_>,
        thread: Arc<str>,
        entries: Entries,
    ) -> ExtentCache<BlockKey> {
        let cache = b.read(|r| {
            let next = r.scoped_state_mut(self.next).expect("viewport cache owner");
            let cache = self.caches[*next];
            *next = 1 - *next;
            let saved = r
                .scoped_state(self.anchors)
                .expect("viewport bookmarks")
                .get(&thread)
                .map(|bookmark| bookmark.position.clone());
            cache.save_position(
                r,
                saved.unwrap_or(ExtentPosition {
                    anchor: Some(AnchorState::End),
                    offset: Vec2::new(0.0, f32::MAX),
                }),
            );
            cache
        });
        b.on_cleanup(move |cx| {
            cx.read(|r| {
                let Some(position) = cache.position(r) else {
                    return;
                };
                let sequence = sequence(r, entries, &position);
                let anchors = r
                    .scoped_state_mut(self.anchors)
                    .expect("viewport bookmarks");
                if matches!(position.anchor, Some(AnchorState::End)) {
                    anchors.remove(&thread);
                } else {
                    anchors.insert(thread, Bookmark { position, sequence });
                }
            })
        });
        cache
    }
}
