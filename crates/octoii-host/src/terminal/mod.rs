//! Portable VT presentation and authenticated terminal streams.

#[cfg(unix)]
mod connection;
#[cfg(unix)]
pub use connection::{ActivityRows, TerminalActivity, TerminalControlSession, TerminalObserver};

use std::{num::NonZeroU16, sync::Arc};

use octoii_core::{PtySize, TerminalAttachment, TerminalFrame, TerminalMetadata};
pub use vt100::{Cell, Color, CursorStyle, MouseProtocolEncoding, MouseProtocolMode};

const MAX_HISTORY_ROWS: usize = 512;
const MAX_HISTORY_CELLS: usize = 131_072;

#[derive(Clone, Debug)]
pub struct TerminalFence(Arc<()>);

impl PartialEq for TerminalFence {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for TerminalFence {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameOutcome {
    Applied,
    Stale,
    NeedsRejoin,
}

#[derive(Debug, thiserror::Error)]
pub enum TerminalStartError {
    #[error("invalid terminal dimensions")]
    InvalidSize,
    #[error("terminal checkpoint is incomplete")]
    IncompleteCheckpoint,
    #[error("a presentation requires an observer attachment")]
    NotObserver,
}

/// A row-major terminal grid and the input modes reported by the resident.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalGrid {
    pub size: PtySize,
    pub cells: Vec<Option<Cell>>,
    pub wrapped_rows: Vec<bool>,
    pub cursor: (u16, u16),
    pub cursor_style: CursorStyle,
    pub hide_cursor: bool,
    pub alternate_screen: bool,
    pub application_keypad: bool,
    pub application_cursor: bool,
    pub bracketed_paste: bool,
    pub mouse_mode: MouseProtocolMode,
    pub mouse_encoding: MouseProtocolEncoding,
}

impl TerminalGrid {
    fn capture(screen: &vt100::Screen) -> Self {
        let (rows, cols) = screen.size();
        let rows = rows.get();
        let cols = cols.get();
        Self {
            size: PtySize { cols, rows },
            cells: (0..rows)
                .flat_map(|row| (0..cols).map(move |col| screen.cell(row, col).cloned()))
                .collect(),
            wrapped_rows: (0..rows).map(|row| screen.row_wrapped(row)).collect(),
            cursor: screen.cursor_position(),
            cursor_style: screen.cursor_style(),
            hide_cursor: screen.hide_cursor(),
            alternate_screen: screen.alternate_screen(),
            application_keypad: screen.application_keypad(),
            application_cursor: screen.application_cursor(),
            bracketed_paste: screen.bracketed_paste(),
            mouse_mode: screen.mouse_protocol_mode(),
            mouse_encoding: screen.mouse_protocol_encoding(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScrollbackPage {
    pub lines: Vec<String>,
    /// Offset from the newest history row, within the current local presentation.
    pub next_offset: Option<usize>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TerminalSnapshot {
    Live {
        screen: Arc<TerminalGrid>,
        metadata: Arc<TerminalMetadata>,
    },
    NeedsRejoin,
}

pub struct TerminalPresentation {
    fence: TerminalFence,
    live: Option<LiveTerminal>,
}

struct LiveTerminal {
    parser: vt100::Parser,
    screen: Arc<TerminalGrid>,
    metadata: Arc<TerminalMetadata>,
    next_offset: u64,
}

impl TerminalPresentation {
    pub fn start(attachment: &TerminalAttachment) -> Result<Self, TerminalStartError> {
        if attachment.owner_epoch.is_some() {
            return Err(TerminalStartError::NotObserver);
        }
        if !attachment.size.is_valid() {
            return Err(TerminalStartError::InvalidSize);
        }
        if !complete_redraw(&attachment.ansi) {
            return Err(TerminalStartError::IncompleteCheckpoint);
        }
        let rows = NonZeroU16::new(attachment.size.rows).ok_or(TerminalStartError::InvalidSize)?;
        let cols = NonZeroU16::new(attachment.size.cols).ok_or(TerminalStartError::InvalidSize)?;
        let history = (MAX_HISTORY_CELLS / usize::from(cols.get())).min(MAX_HISTORY_ROWS);
        let mut parser = vt100::Parser::new(rows, cols, history);
        parser.process(&attachment.ansi);
        let screen = Arc::new(TerminalGrid::capture(parser.screen()));
        Ok(Self {
            fence: TerminalFence(Arc::new(())),
            live: Some(LiveTerminal {
                parser,
                screen,
                metadata: Arc::default(),
                next_offset: attachment.stream_offset,
            }),
        })
    }

    pub fn fence(&self) -> TerminalFence {
        self.fence.clone()
    }

    pub fn apply(&mut self, fence: &TerminalFence, frame: &TerminalFrame) -> FrameOutcome {
        if *fence != self.fence {
            return FrameOutcome::Stale;
        }
        if let Some(live) = &mut self.live
            && live.apply(frame)
        {
            FrameOutcome::Applied
        } else {
            self.disconnect(fence)
        }
    }

    pub fn disconnect(&mut self, fence: &TerminalFence) -> FrameOutcome {
        if *fence != self.fence {
            return FrameOutcome::Stale;
        }
        self.live = None;
        FrameOutcome::NeedsRejoin
    }

    pub fn snapshot(&self) -> TerminalSnapshot {
        self.live
            .as_ref()
            .map_or(TerminalSnapshot::NeedsRejoin, |live| {
                TerminalSnapshot::Live {
                    screen: live.screen.clone(),
                    metadata: live.metadata.clone(),
                }
            })
    }

    /// The local, bounded history since attachment. Start at offset zero for
    /// the newest page. Use the resident's history RPC for durable pagination.
    pub fn scrollback(&self, offset: usize, limit: usize) -> Option<ScrollbackPage> {
        let mut screen = self.live.as_ref()?.parser.screen().clone();
        let (rows, cols) = screen.size();
        let available = screen.scrollback_len();
        let count = available.saturating_sub(offset).min(limit);
        let start = offset + count;
        let mut lines = Vec::with_capacity(count);
        let mut cursor = start;
        while cursor > offset {
            let count = (cursor - offset).min(usize::from(rows.get()));
            screen.set_scrollback(cursor);
            lines.extend(screen.rows(0, cols.get()).take(count));
            cursor -= count;
        }
        Some(ScrollbackPage {
            lines,
            next_offset: (count > 0 && start < available).then_some(start),
        })
    }
}

impl LiveTerminal {
    fn apply(&mut self, frame: &TerminalFrame) -> bool {
        match frame {
            TerminalFrame::Metadata(metadata) => {
                if self.metadata.as_ref() != metadata {
                    self.metadata = Arc::new(metadata.clone());
                }
            }
            TerminalFrame::Data {
                stream_offset,
                bytes,
            } => {
                if *stream_offset != self.next_offset {
                    return false;
                }
                let Some(next_offset) = stream_offset.checked_add(bytes.len() as u64) else {
                    return false;
                };
                // This parser is an observer. No terminal replies or host input
                // are synthesized from bytes in the untrusted program stream.
                self.parser.process(bytes);
                let screen = TerminalGrid::capture(self.parser.screen());
                if *self.screen != screen {
                    self.screen = Arc::new(screen);
                }
                self.next_offset = next_offset;
            }
            TerminalFrame::ResyncRequired => return false,
        }
        true
    }
}

/// The resident's redraw must stop at a complete VT transaction. The same
/// lexer used by the grid must print a one-byte probe on an isolated pass.
fn complete_redraw(bytes: &[u8]) -> bool {
    #[derive(Default)]
    struct Probe {
        count: usize,
        printed: Option<char>,
    }

    impl vte::Perform for Probe {
        fn print(&mut self, c: char) {
            self.count += 1;
            self.printed = Some(c);
        }
    }

    let mut lexer = vte::Parser::new();
    lexer.advance(&mut Probe::default(), bytes);
    let mut probe = Probe::default();
    lexer.advance(&mut probe, b"~");
    probe.count == 1 && probe.printed == Some('~')
}

#[cfg(test)]
mod tests {
    use super::*;
    use octoii_core::{ProcId, ProcInstance, SessionId, TerminalAttachmentId};

    fn attachment() -> TerminalAttachment {
        TerminalAttachment {
            target: ProcInstance {
                proc_id: ProcId([1; 16]),
                instance_gen: 2,
            },
            session: SessionId([4; 16]),
            attachment_id: TerminalAttachmentId(3),
            attachment_gen: 4,
            owner_epoch: None,
            size: PtySize { cols: 80, rows: 24 },
            stream_offset: 3,
            ansi: b"abc".to_vec(),
        }
    }

    #[test]
    fn terminal_stream_offsets_and_attachment_fences_are_exact() {
        let first = TerminalPresentation::start(&attachment()).unwrap();
        let mut next = TerminalPresentation::start(&attachment()).unwrap();
        let active = next.fence();
        let frame = TerminalFrame::Data {
            stream_offset: 3,
            bytes: b"d".to_vec(),
        };
        assert_eq!(next.apply(&first.fence(), &frame), FrameOutcome::Stale);
        assert_eq!(next.apply(&active, &frame), FrameOutcome::Applied);
        assert_eq!(next.apply(&active, &frame), FrameOutcome::NeedsRejoin);
        assert_eq!(next.snapshot(), TerminalSnapshot::NeedsRejoin);
    }

    #[test]
    fn a_writer_lease_cannot_initialize_a_read_only_presentation() {
        let mut binding = attachment();
        binding.owner_epoch = Some(1);
        assert!(matches!(
            TerminalPresentation::start(&binding),
            Err(TerminalStartError::NotObserver)
        ));
    }

    #[test]
    fn incomplete_redraws_are_rejected_and_complete_redraws_keep_grid_modes() {
        let mut checkpoint = attachment();
        checkpoint.ansi = b"abc\x1b[".to_vec();
        assert!(matches!(
            TerminalPresentation::start(&checkpoint),
            Err(TerminalStartError::IncompleteCheckpoint)
        ));
        checkpoint.ansi = b"\x1b[?2004h\x1b[31mX".to_vec();
        let TerminalSnapshot::Live { screen, .. } =
            TerminalPresentation::start(&checkpoint).unwrap().snapshot()
        else {
            panic!("expected complete VT grid");
        };
        assert!(screen.bracketed_paste);
        let cell = screen.cells[0].as_ref().unwrap();
        assert_eq!(cell.contents(), "X");
        assert_eq!(cell.fgcolor(), Color::Idx(1));
    }
}
