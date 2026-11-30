use std::{
    ops::Range,
    sync::atomic::{AtomicU64, Ordering},
};

use octara::prelude::*;

pub(super) const MAX_LINE_PREVIEW_BYTES: usize = 8 * 1024;

pub(super) fn next_revision() -> u64 {
    static REVISION: AtomicU64 = AtomicU64::new(1);
    REVISION.fetch_add(1, Ordering::Relaxed)
}

pub(super) fn text_chunk(source: &(impl ExternalTextSource + ?Sized), range: Range<usize>) -> &str {
    let mut chunks = external_text_chunks(source, range);
    let text = chunks.next().transpose().expect("valid source chunk range");
    debug_assert!(chunks.next().is_none(), "the range is within one chunk");
    text.unwrap_or_default()
}

pub(super) fn row_height(source: &impl ExternalExtentSource, rank: usize) -> f32 {
    (source.offset(ExtentAxis::Row, rank + 1) - source.offset(ExtentAxis::Row, rank)) as f32
}

pub(super) struct LineExtents {
    pub revision: u64,
    pub rows: usize,
    pub height: f32,
}

impl ExternalExtentSource for LineExtents {
    fn revision(&self) -> u64 {
        self.revision
    }

    fn len(&self, axis: ExtentAxis) -> usize {
        match axis {
            ExtentAxis::Row => self.rows,
            ExtentAxis::Column => 0,
        }
    }

    fn offset(&self, axis: ExtentAxis, boundary: usize) -> f64 {
        match axis {
            ExtentAxis::Row => boundary as f64 * f64::from(self.height),
            ExtentAxis::Column => 0.0,
        }
    }
}
