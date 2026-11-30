//! Streaming PTY terminal output view with ANSI stripping, lock, and clear.

use std::{collections::VecDeque, ops::Range, sync::Arc};

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{button, icon_button, separator};
use octoii_core::view::{ViewAnchor, ViewKind};
use octoii_ui_core::{
    App,
    live::{TerminalStreamState, ThreadLiveHub},
};

use super::{
    ViewOwner, code, index_view, source_row_text, source_slice, status, toolbar, viewport,
};
use crate::panel::{self, PanelState, TabKey};

pub(super) fn terminal_index(b: &mut BuildCx<'_>, app: App, thread: &str) -> El {
    let panel = PanelState::from_context(b);
    let thread = Arc::<str>::from(thread);
    let owner = thread.clone();
    let live = b.context::<ThreadLiveHub>().expect("thread live hub");
    let rows = b.derive_list(move |r| {
        if !live.owns(r, &owner) {
            return Vec::new();
        }
        let mut ids = r.keys(live.terminals);
        ids.sort_unstable();
        ids.into_iter().map(|id| (id.clone(), id)).collect()
    });
    index_view(
        rows,
        "panel-terminals",
        "No terminal output in this thread",
        thread,
        move |w, thread, id| {
            panel::open_tab(w, app, panel, thread, TabKey::Terminal(id.into()));
        },
    )
}

fn retained(source: &TerminalStreamState, clear_at: u64) -> Range<u64> {
    let first = source.offset.saturating_sub(source.bytes.len() as u64);
    clear_at.clamp(first, source.offset)..source.offset
}

fn decode_range(
    source: &TerminalStreamState,
    range: Range<u64>,
    parser: &mut Decoder,
    output: &mut Decoded,
) {
    let first = retained(source, 0).start;
    let start = (range.start - first) as usize;
    let end = (range.end - first) as usize;
    #[cfg(test)]
    DECODED_BYTES.with(|count| count.set(count.get() + end - start));
    let (head, tail) = source.bytes.as_slices();
    if end <= head.len() {
        parser.decode(&head[start..end], range.start, output);
    } else if start >= head.len() {
        parser.decode(
            &tail[start - head.len()..end - head.len()],
            range.start,
            output,
        );
    } else {
        let bytes = [&head[start..], &tail[..end - head.len()]].concat();
        parser.decode(&bytes, range.start, output);
    }
}

fn snapshot_text(source: Option<&TerminalStreamState>, clear_at: u64) -> String {
    let Some(source) = source else {
        return String::new();
    };
    let start = (retained(source, clear_at).start - retained(source, 0).start) as usize;
    let bytes: Vec<_> = source.bytes.range(start..).copied().collect();
    let mut escape = Escape::default();
    String::from_utf8_lossy(&bytes)
        .chars()
        .filter(|&ch| escape.accept(ch))
        .collect()
}

pub(super) fn terminal(b: &mut BuildCx<'_>, owner: ViewOwner, id: &str) -> El {
    let panel = owner.panel;
    let source = terminal_source(b, &owner.thread, id);
    let terminal = owner.clone();
    let state = b.memo(move |r| {
        let state = panel.terminal(r, &terminal.thread, &terminal.key);
        (state.offset, state.locked)
    });
    let rows = terminal_rows(b, move |r| {
        let (clear_at, locked) = r.get(state);
        (locked.or_else(|| r.get(source)), clear_at)
    });
    let lock = owner.clone();
    let clear = owner.clone();
    let attach = owner.clone();
    col()
        .test_id("panel-terminal")
        .min_h(0)
        .min_w(0)
        .size(rel(1.0))
        .child(
            toolbar()
                .child(
                    text(id.to_owned())
                        .text_size(FontSizeToken::Sm)
                        .min_w(0)
                        .grow(1.)
                        .text_overflow(TextOverflow::Ellipsis),
                )
                .child(
                    button(bind(move |r| {
                        if r.with(state, |(_, locked)| locked.is_some()) {
                            "Unlock"
                        } else {
                            "Lock"
                        }
                    }))
                    .sm()
                    .ghost()
                    .test_id("panel-terminal-lock")
                    .on_press(move |w| {
                        let snapshot = if w.with(state, |(_, locked)| locked.is_some()) {
                            None
                        } else {
                            Some(w.get(source).unwrap_or_default())
                        };
                        panel.update_terminal(w, &lock.thread, &lock.key, |state| {
                            state.locked = snapshot
                        });
                    }),
                )
                .child(
                    button("Clear")
                        .sm()
                        .ghost()
                        .test_id("panel-terminal-clear")
                        .disabled(bind(move |r| r.len(rows) == 0))
                        .on_press(move |w| {
                            let end = w.with(source, |source| {
                                source.as_ref().map_or(0, |source| source.offset)
                            });
                            panel.update_terminal(w, &clear.thread, &clear.key, |state| {
                                state.offset = end;
                                if state.locked.is_some() {
                                    state.locked = Some(TerminalStreamState {
                                        offset: end,
                                        ..Default::default()
                                    });
                                }
                            });
                        }),
                )
                .child(
                    icon_button(icons::PAPERCLIP)
                        .label("Add terminal reference")
                        .test_id("panel-terminal-reference")
                        .disabled(bind(move |r| r.len(rows) == 0))
                        .on_press(move |w| {
                            let (clear_at, locked) = w.get(state);
                            let snapshot = locked.or_else(|| w.get(source));
                            let output = snapshot_text(snapshot.as_ref(), clear_at);
                            let mut start = output.len().saturating_sub(12 * 1024);
                            while !output.is_char_boundary(start) {
                                start += 1;
                            }
                            attach.stage_text(
                                w,
                                ViewKind::Terminal,
                                ViewAnchor::Whole,
                                source_slice(&output, start..output.len()),
                                None,
                            );
                        }),
                ),
        )
        .child(separator())
        .child(terminal_output(b, viewport(), rows, "panel-terminal"))
}

pub(super) fn terminal_inline(b: &mut BuildCx<'_>, thread: &str, id: &str) -> El {
    let source = terminal_source(b, thread, id);
    let rows = terminal_rows(b, move |r| (r.get(source), 0));
    let body = col()
        .min_w(0)
        .style_with(move |r, style| style.h((r.len(rows) as f32 * 17.).clamp(42., 260.)));
    terminal_output(b, body, rows, "inline-terminal")
}

fn terminal_source(
    b: &mut BuildCx<'_>,
    thread: &str,
    id: &str,
) -> Memo<Option<TerminalStreamState>> {
    let live = b.context::<ThreadLiveHub>().expect("thread live hub");
    let live_row = b.row_signal(live.terminals, id.to_owned());
    let thread = thread.to_owned();
    b.memo(move |r| {
        if live.owns(r, &thread) {
            r.try_get(live_row)
        } else {
            None
        }
    })
}

fn terminal_output(
    b: &mut BuildCx<'_>,
    body: El,
    rows: ReadList<u64, String>,
    id: &'static str,
) -> El {
    let cache = ExtentCache::new(b);
    body.test_id(format!("{id}-output"))
        .material(MaterialToken::Surface)
        .contain_strict()
        .scroll_policy(ScrollPolicy {
            axes: ScrollAxes::Y,
            anchor: ScrollAnchorPolicy::FollowTail { threshold_px: 1.0 },
            ..ScrollPolicy::default()
        })
        .selectable(true)
        .child(show(
            move |r| r.len(rows) == 0,
            move |_| status("No terminal output"),
        ))
        .child(virtual_each_with_copy(
            rows,
            VirtualOptions {
                estimated_row_height: 17.0,
                ..VirtualOptions::default()
            }
            .extent_cache(cache),
            move |_, index, row| {
                code(bind(move |r| {
                    r.try_with(row, |line| terminal_line(line).to_owned())
                        .unwrap_or_default()
                }))
                .px(12)
                .min_h(17)
                .test_id(format!("{id}-line-{index}"))
                .text_wrap(TextWrap::Words)
            },
            |_, line| source_row_text(terminal_line(line)),
        ))
}

fn terminal_line(line: &str) -> &str {
    source_slice(line, 0..line.len())
}

type TerminalInput = (Option<TerminalStreamState>, u64);

fn terminal_rows(
    b: &mut BuildCx<'_>,
    input: impl Fn(&mut ReadCx<'_>) -> TerminalInput + 'static,
) -> ReadList<u64, String> {
    let rows = b.list_from([]);
    let live = b.alloc_scoped_state(None::<LiveRows>);
    b.watch(input, move |w, input, _| match input {
        (Some(source), clear_at) => {
            let state = w.scoped_state_mut(live).expect("terminal decoder scope");
            let reset = state.is_none();
            let state = state
                .get_or_insert_with(|| LiveRows::new(retained(source, *clear_at).start, *clear_at));
            let edits = state.advance(source, *clear_at);
            if reset {
                w.reconcile_list(rows, Vec::new());
            }
            for edit in edits {
                edit.apply(w, rows);
            }
        }
        (None, _) => {
            *w.scoped_state_mut(live).expect("terminal decoder scope") = None;
            w.reconcile_list(rows, Vec::new());
        }
    });
    rows.read_only()
}

#[derive(Clone, Copy, Default)]
enum Escape {
    #[default]
    Text,
    Start,
    Csi,
    Osc,
    OscEnd,
}

impl Escape {
    fn accept(&mut self, ch: char) -> bool {
        let visible = matches!(self, Self::Text) && (!ch.is_control() || matches!(ch, '\n' | '\t'));
        *self = match self {
            Self::Text if ch == '\x1b' => Self::Start,
            Self::Text => Self::Text,
            Self::Start if ch == '[' => Self::Csi,
            Self::Start if ch == ']' => Self::Osc,
            Self::Start => Self::Text,
            Self::Csi if ('@'..='~').contains(&ch) => Self::Text,
            Self::Csi => Self::Csi,
            Self::Osc if ch == '\x07' => Self::Text,
            Self::Osc if ch == '\x1b' => Self::OscEnd,
            Self::Osc => Self::Osc,
            Self::OscEnd if ch == '\\' => Self::Text,
            Self::OscEnd => Self::Osc,
        };
        visible
    }
}

#[derive(Clone, Copy, Default)]
struct Decoder {
    escape: Escape,
    pending: usize,
}

impl Decoder {
    fn decode(&mut self, mut bytes: &[u8], mut offset: u64, output: &mut Decoded) {
        self.pending = 0;
        while !bytes.is_empty() {
            match std::str::from_utf8(bytes) {
                Ok(text) => {
                    self.push(text, offset, output);
                    return;
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    let (prefix, invalid) = bytes.split_at(valid);
                    self.push(
                        std::str::from_utf8(prefix).expect("valid UTF-8 prefix"),
                        offset,
                        output,
                    );
                    offset += valid as u64;
                    let Some(width) = error.error_len() else {
                        self.pending = invalid.len();
                        return;
                    };
                    offset += width as u64;
                    self.character('�', offset, output);
                    bytes = &invalid[width..];
                }
            }
        }
    }

    fn push(&mut self, text: &str, offset: u64, output: &mut Decoded) {
        for (index, ch) in text.char_indices() {
            self.character(ch, offset + index as u64 + ch.len_utf8() as u64, output);
        }
    }

    fn preview(self) -> bool {
        self.pending > 0 && matches!(self.escape, Escape::Text)
    }

    fn character(&mut self, ch: char, end: u64, output: &mut Decoded) {
        if self.escape.accept(ch) {
            output.text.push(ch);
            if ch == '\n' {
                output.line_starts.push(end);
            }
        }
    }
}

#[derive(Default)]
struct Decoded {
    text: String,
    line_starts: Vec<u64>,
}

impl Decoded {
    fn finish(&mut self, decoder: Decoder) {
        if decoder.preview() {
            self.text.push('�');
        }
    }

    fn lines(&self, first: u64) -> impl Iterator<Item = (u64, &str, bool)> {
        std::iter::once(first)
            .chain(self.line_starts.iter().copied())
            .zip(self.text.split('\n'))
            .enumerate()
            .map(|(index, (key, text))| (key, text, index < self.line_starts.len()))
    }
}

#[derive(Debug)]
enum RowEdit {
    Insert(usize, u64, String),
    Extend(u64, usize, String),
    Remove(u64),
}

impl RowEdit {
    fn apply(self, w: &mut WriteCx<'_>, rows: StateList<u64, String>) {
        match self {
            Self::Insert(index, key, text) => w.insert_row(rows, index, key, text),
            Self::Extend(key, trim, text) => w.update_row(rows, &key, |line| {
                line.truncate(line.len() - trim);
                line.push_str(&text);
            }),
            Self::Remove(key) => {
                w.remove_row(rows, &key);
            }
        }
    }
}

struct LiveRows {
    range: Range<u64>,
    clear_at: u64,
    // Every emitted newline starts a row. An empty, unterminated tail is only a checkpoint.
    starts: VecDeque<u64>,
    tail_len: usize,
    decoder: Decoder,
}

impl LiveRows {
    fn new(start: u64, clear_at: u64) -> Self {
        Self {
            range: start..start,
            clear_at,
            starts: VecDeque::from([start]),
            tail_len: 0,
            decoder: Decoder::default(),
        }
    }

    fn advance(&mut self, source: &TerminalStreamState, clear_at: u64) -> Vec<RowEdit> {
        let range = retained(source, clear_at);
        let mut edits = Vec::new();
        if clear_at == self.clear_at && range == self.range {
            return edits;
        }
        if clear_at != self.clear_at || range.start < self.range.start || range.end < self.range.end
        {
            while self.remove_head(&mut edits).is_some() {}
            *self = Self::new(range.start, clear_at);
        } else if range.start > self.range.start
            && !self.repair_head(source, range.clone(), &mut edits)
        {
            return edits;
        }

        // Replay a partial code point from the previous tail with the newly retained bytes.
        let from = self.range.end - self.decoder.pending as u64;
        let before = self.decoder;
        let mut output = Decoded::default();
        decode_range(source, from..range.end, &mut self.decoder, &mut output);
        output.finish(self.decoder);
        self.append(&output, before, &mut edits);
        self.range = range;
        edits
    }

    /// Reuse rows as soon as both decodes emit the same newline. At that raw byte offset
    /// both UTF-8 decoding and ANSI stripping restart in their default state.
    fn repair_head(
        &mut self,
        source: &TerminalStreamState,
        range: Range<u64>,
        edits: &mut Vec<RowEdit>,
    ) -> bool {
        let mut decoder = Decoder::default();
        let mut output = Decoded::default();
        let mut from = range.start;
        while let Some(&key) = self.starts.front() {
            if key >= range.start {
                decode_range(source, from..key, &mut decoder, &mut output);
                from = key;
                if key == range.start || output.line_starts.last() == Some(&key) {
                    let mut head = Vec::new();
                    for (key, line, complete) in output.lines(range.start) {
                        if complete {
                            edits.push(RowEdit::Insert(head.len(), key, line.into()));
                            head.push(key);
                        }
                    }
                    for key in head.into_iter().rev() {
                        self.starts.push_front(key);
                    }
                    return true;
                }
            }
            self.remove_head(edits);
        }
        // The previous ring and the new parse have no shared checkpoint. Finish the new
        // head with the same decoder, without visiting already decoded bytes again.
        decode_range(source, from..range.end, &mut decoder, &mut output);
        output.finish(decoder);
        *self = Self::new(range.start, self.clear_at);
        self.append(&output, Decoder::default(), edits);
        self.decoder = decoder;
        self.range = range;
        false
    }

    fn remove_head(&mut self, edits: &mut Vec<RowEdit>) -> Option<u64> {
        let key = self.starts.pop_front()?;
        if !self.starts.is_empty() || self.tail_len > 0 {
            edits.push(RowEdit::Remove(key));
        }
        Some(key)
    }

    fn append(&mut self, output: &Decoded, before: Decoder, edits: &mut Vec<RowEdit>) {
        let original = *self.starts.back().expect("terminal tail checkpoint");
        for (key, text, complete) in output.lines(original) {
            let visible = complete || !text.is_empty();
            if key == original && self.tail_len > 0 {
                let trim = if before.preview() {
                    '�'.len_utf8()
                } else {
                    0
                };
                let len = self.tail_len - trim + text.len();
                if !complete && len == 0 {
                    // A partial code point may complete into a stripped control character.
                    edits.push(RowEdit::Remove(key));
                } else if trim > 0 || !text.is_empty() {
                    edits.push(RowEdit::Extend(key, trim, text.into()));
                }
                self.tail_len = len;
            } else {
                if key != original {
                    self.starts.push_back(key);
                }
                if visible {
                    edits.push(RowEdit::Insert(usize::MAX, key, text.into()));
                }
                self.tail_len = text.len();
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    static DECODED_BYTES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use super::*;

    use octara::runtime::graph::{delta::Changes, list::ListDelta};
    use octara_inspect::driver::HeadlessDriver;

    fn fixture(app: &mut octara::App) -> (Signal<TerminalInput>, ReadList<u64, String>) {
        app.build(|b| {
            let input = b.signal((None, 0));
            let rows = terminal_rows(b, move |r| r.get(input));
            (input, rows)
        })
        .unwrap()
    }

    fn update(
        app: &mut octara::App,
        input: Signal<TerminalInput>,
        rows: ReadList<u64, String>,
        bytes: &VecDeque<u8>,
        end: u64,
        clear_at: u64,
    ) {
        let source = TerminalStreamState {
            bytes: Arc::new(bytes.clone()),
            offset: end,
        };
        let expected = snapshot_text(Some(&source), clear_at);
        app.update(|w| w.set(input, (Some(source), clear_at)))
            .unwrap();
        assert_rows(app, rows, &expected);
    }

    fn assert_rows(app: &mut octara::App, rows: ReadList<u64, String>, expected: &str) {
        app.update(|w| {
            let keys = w.keys(rows);
            assert!(keys.windows(2).all(|pair| pair[0] < pair[1]));
            let actual: Vec<_> = keys.iter().filter_map(|key| w.get_row(rows, key)).collect();
            assert_eq!(actual, expected.lines().collect::<Vec<_>>());
        })
        .unwrap();
    }

    #[test]
    fn chunks_and_ring_wrap_match_a_fresh_lossy_decode() {
        let mut driver = HeadlessDriver::default();
        let app = driver.app_mut();
        let (input, rows) = fixture(app);

        // Include an incomplete replacement becoming a stripped control, escaped newlines,
        // a split OSC terminator, invalid UTF-8, tabs, blank rows, and an empty tail.
        let stream = b"a\xc2\x85\tz\r\n\n\x1b[38;5;32m\xf0\x9f\x8c\x99\x1b[0m\n\x1b]title\nother\x1b\\\n\xf0\x9f!\x80\n\x1b\nlast\n";
        for capacity in [1, 2, 3, 5, 8, 13, 21, 37, stream.len()] {
            let mut ring = VecDeque::with_capacity(capacity);
            let mut clear_at = 0;
            app.update(|w| w.set(input, (None, 0))).unwrap();
            for (index, &byte) in stream.iter().cycle().take(stream.len() * 2).enumerate() {
                if ring.len() == capacity {
                    ring.pop_front();
                }
                ring.push_back(byte);
                let end = index as u64 + 1;
                update(app, input, rows, &ring, end, clear_at);
                if index == stream.len() / 2 {
                    clear_at = end;
                    update(app, input, rows, &ring, end, clear_at);
                }
            }
        }
    }

    #[test]
    fn lock_keeps_byte_keys_and_output_until_clear_or_unlock() {
        let mut driver = HeadlessDriver::default();
        let app = driver.app_mut();
        let (live, locked, clear_at, rows) = app
            .build(|b| {
                let live = b.signal(None::<TerminalStreamState>);
                let locked = b.signal(None::<TerminalStreamState>);
                let clear_at = b.signal(0);
                let rows = terminal_rows(b, move |r| {
                    (r.get(locked).or_else(|| r.get(live)), r.get(clear_at))
                });
                (live, locked, clear_at, rows)
            })
            .unwrap();
        let mut ring: VecDeque<_> = b"first\nlast".iter().copied().collect();
        let state = |bytes: &VecDeque<u8>, offset| TerminalStreamState {
            bytes: Arc::new(bytes.clone()),
            offset,
        };
        app.update(|w| w.set(live, Some(state(&ring, 10)))).unwrap();

        let mut cursor = app.update(|w| w.read(|r| r.list_cursor(rows))).unwrap();
        app.update(|w| {
            let snapshot = w.get(live);
            w.set(locked, snapshot);
        })
        .unwrap();
        ring.extend(b"er\nmore\n");
        app.update(|w| w.set(live, Some(state(&ring, 18)))).unwrap();
        assert_rows(app, rows, "first\nlast");
        let changes = app
            .update(|w| w.read(|r| r.list_changes(rows, &mut cursor)))
            .unwrap();
        assert_eq!(changes, Changes::Delta(vec![]));

        app.update(|w| w.set(locked, None)).unwrap();
        assert_rows(app, rows, "first\nlaster\nmore\n");
        let changes = app
            .update(|w| w.read(|r| r.list_changes(rows, &mut cursor)))
            .unwrap();
        assert_eq!(
            changes,
            Changes::Delta(vec![ListDelta::Update(6), ListDelta::Insert(13)])
        );

        app.update(|w| {
            w.set(clear_at, 18);
            w.set(
                locked,
                Some(TerminalStreamState {
                    offset: 18,
                    ..Default::default()
                }),
            );
        })
        .unwrap();
        assert_rows(app, rows, "");
        ring.extend(b"new");
        app.update(|w| w.set(live, Some(state(&ring, 21)))).unwrap();
        assert_rows(app, rows, "");
        app.update(|w| w.set(locked, None)).unwrap();
        assert_rows(app, rows, "new");
    }

    #[test]
    fn terminal_appends_and_wraps_at_delta_scale() {
        let mut driver = HeadlessDriver::default();
        let app = driver.app_mut();
        let (input, rows) = fixture(app);
        let line = b"012345678901234567890123456789012345678901234567890\n";
        let mut ring: VecDeque<_> = line.repeat(5_000).into();
        ring.resize(256 * 1024 - 5, b'x');
        let tail_key = (line.len() * 5_000) as u64;
        let end = ring.len() as u64;
        update(app, input, rows, &ring, end, 0);
        let mut cursor = app.update(|w| w.read(|r| r.list_cursor(rows))).unwrap();
        let mut topology = app
            .update(|w| w.read(|r| r.list_topology_cursor(rows)))
            .unwrap();

        ring.push_back(b'!');
        DECODED_BYTES.with(|count| count.set(0));
        update(app, input, rows, &ring, end + 1, 0);
        assert_eq!(DECODED_BYTES.with(|count| count.get()), 1);
        let changes = app
            .update(|w| w.read(|r| r.list_changes(rows, &mut cursor)))
            .unwrap();
        assert_eq!(changes, Changes::Delta(vec![ListDelta::Update(tail_key)]));
        let changes = app
            .update(|w| w.read(|r| r.list_topology_changes(rows, &mut topology)))
            .unwrap();
        assert_eq!(changes, Changes::Delta(vec![]));

        ring.drain(..1);
        ring.extend(b"\nnext");
        DECODED_BYTES.with(|count| count.set(0));
        update(app, input, rows, &ring, end + 6, 0);
        assert_eq!(DECODED_BYTES.with(|count| count.get()), line.len() - 1 + 5);
        let changes = app
            .update(|w| w.read(|r| r.list_changes(rows, &mut cursor)))
            .unwrap();
        assert_eq!(
            changes,
            Changes::Delta(vec![
                ListDelta::Remove(0),
                ListDelta::Insert(1),
                ListDelta::Insert(end + 2),
            ])
        );
    }

    #[test]
    fn terminal_clear_excludes_buffered_output_after_ring_wrap() {
        let source = TerminalStreamState {
            bytes: Arc::new(VecDeque::from(b"0123456789".to_vec())),
            offset: 15,
        };
        assert_eq!(retained(&source, 11), 11..15);
        assert_eq!(retained(&source, 4), 5..15);
        assert_eq!(retained(&source, 15), 15..15);
        let bytes = b"\x1b[32mok\x1b[0m\r\n\x1b]0;title\x07done";
        let source = TerminalStreamState {
            bytes: Arc::new(VecDeque::from(bytes.to_vec())),
            offset: bytes.len() as u64,
        };
        assert_eq!(snapshot_text(Some(&source), 0), "ok\ndone");
    }
}
