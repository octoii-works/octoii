//! Native presentation and input for an authorized terminal.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    error::Error,
    fmt,
    rc::Rc,
    sync::Arc,
};

use octara::{
    model::{ask::ServiceRequest, theme::over},
    prelude::{
        Align, BuildCx, Canvas, ClipboardItem, Color as UiColor, ColorScheme, ColorToken,
        Distribute, El, Family, Fill, Key, KeyEvent, LineHeight, Modifiers, Overflow, ReadCx,
        ReadSignal, Rect, Signal, Styled, Theme, WriteCx, bind, canvas, hstack, keyed, show, text,
        vstack,
    },
    runtime::WindowId,
};
use octoii_core::{BlockRef, TerminalAttachment, TerminalFrame, TerminalKey, TerminalMetadata};
use octoii_term::{
    PtySize,
    vt::{
        Color, CursorStyle, DisplayMetrics, InputModes, ScreenCell, ScreenCursor, ScrollbackPage,
        Vt, VtBackendError, VtBackendKind, VtRenderRow, VtRenderUpdate,
    },
};
use octoii_ui::design::{
    appearance::{TerminalAppearanceKey, TerminalCursorPref},
    theme::TerminalPalette,
};

const MAX_SCROLLBACK: usize = 10_000;
const MONO_ADVANCE: f32 = 0.602;

/// Local connection identity. A new observer stream always receives a new fence,
/// even when the authority reuses IDs after a restart.
#[derive(Clone, Debug)]
pub(super) struct TerminalFence(Arc<()>);

impl PartialEq for TerminalFence {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for TerminalFence {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum FrameOutcome {
    Applied,
    Stale,
    NeedsRejoin,
}

#[derive(Debug)]
pub(super) enum TerminalStartError {
    Backend(VtBackendError),
    IncompleteCheckpoint,
}

impl fmt::Display for TerminalStartError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Backend(error) => write!(formatter, "cannot initialize terminal: {error}"),
            Self::IncompleteCheckpoint => formatter.write_str("terminal checkpoint is incomplete"),
        }
    }
}

impl Error for TerminalStartError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Backend(error) => Some(error),
            Self::IncompleteCheckpoint => None,
        }
    }
}

pub(super) struct TerminalPresentation {
    fence: TerminalFence,
    live: Option<LiveTerminal>,
}

struct LiveTerminal {
    vt: Vt,
    screen: TerminalScreen,
    next_offset: u64,
}

impl TerminalPresentation {
    /// Seed an authorized observer from its ground-state ANSI redraw. Call again
    /// with a fresh attachment to rejoin after a gap or a geometry change.
    pub(super) fn start(attachment: &TerminalAttachment) -> Result<Self, TerminalStartError> {
        let size = PtySize {
            cols: attachment.size.cols,
            rows: attachment.size.rows,
        };
        let mut vt =
            Vt::with_backend(size, VtBackendKind::Ghostty).map_err(TerminalStartError::Backend)?;
        vt.feed(&attachment.ansi);
        let update = vt
            .render_update()
            .map_err(TerminalStartError::Backend)?
            .ok_or(TerminalStartError::IncompleteCheckpoint)?;
        let screen = TerminalScreen::new(update);
        Ok(Self {
            fence: TerminalFence(Arc::new(())),
            live: Some(LiveTerminal {
                vt,
                screen,
                next_offset: attachment.stream_offset,
            }),
        })
    }

    /// Tag messages with this identity at the source of the attachment stream.
    pub(super) fn fence(&self) -> TerminalFence {
        self.fence.clone()
    }

    pub(super) fn apply(&mut self, fence: &TerminalFence, frame: &TerminalFrame) -> FrameOutcome {
        if *fence != self.fence {
            return FrameOutcome::Stale;
        }
        if let Some(live) = &mut self.live
            && live.apply(frame)
        {
            return FrameOutcome::Applied;
        }
        self.disconnect(fence)
    }

    pub(super) fn disconnect(&mut self, fence: &TerminalFence) -> FrameOutcome {
        if *fence != self.fence {
            return FrameOutcome::Stale;
        }
        self.live = None;
        FrameOutcome::NeedsRejoin
    }

    pub(super) fn snapshot(&self) -> TerminalSnapshot {
        match &self.live {
            Some(live) => TerminalSnapshot::Live(live.screen.clone()),
            None => TerminalSnapshot::NeedsRejoin,
        }
    }

    /// The local history since attachment, as of the last complete update. Start
    /// at `u64::MAX` and use `next_before` for earlier pages on the same fence.
    pub(super) fn scrollback(&self, before_line: u64, limit: usize) -> Option<ScrollbackPage> {
        let live = self.live.as_ref().filter(|live| live.vt.at_ground())?;
        Some(live.vt.fetch_scrollback(before_line, limit))
    }
}

impl LiveTerminal {
    fn apply(&mut self, frame: &TerminalFrame) -> bool {
        if let TerminalFrame::Metadata(metadata) = frame {
            if *self.screen.metadata != *metadata {
                self.screen.metadata = Arc::new(metadata.clone());
            }
            return true;
        }
        let TerminalFrame::Data {
            stream_offset,
            bytes,
        } = frame
        else {
            return false;
        };
        if *stream_offset != self.next_offset {
            return false;
        }
        let Some(next_offset) = stream_offset.checked_add(bytes.len() as u64) else {
            return false;
        };
        // The incoming offset counts the authority's filtered bytes. The local
        // engine also saw the redraw and may buffer partial VT transactions.
        // Observer output only affects this local grid. Discard terminal replies.
        let _ = self.vt.feed(bytes);
        if !self.vt.is_continuous() {
            return false;
        }
        match self.vt.render_update() {
            Ok(Some(update)) => self.screen.update(update),
            Ok(None) => {}
            Err(_) => return false,
        }
        self.next_offset = next_offset;
        true
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum TerminalSnapshot {
    Live(TerminalScreen),
    NeedsRejoin,
}

impl TerminalSnapshot {
    #[cfg(test)]
    pub(super) fn view(&self, b: &mut BuildCx<'_>) -> El {
        self.render(TerminalStyle::read(b), None)
    }

    fn render(&self, style: ReadSignal<TerminalStyle>, selected: Option<Signal<bool>>) -> El {
        let pane = vstack().grow(1.0).basis(0).min_width(0).min_height(0);
        match self {
            Self::Live(screen) => {
                let metrics = screen.metrics;
                let size = screen.size;
                let screen = screen.clone();
                pane.style_with(move |r, patch| {
                    patch.background(r.with(style, |style| style.colors.background))
                })
                .overflow_x(Overflow::Auto)
                .overflow_y(Overflow::Auto)
                .child(
                    canvas(move |r, canvas| {
                        let selected = selected.is_some_and(|selected| r.get(selected));
                        r.with(style, |style| {
                            screen.draw(canvas, style, selected);
                        });
                    })
                    .shrink(0.0)
                    .font_family(Family::Mono)
                    .style_with(move |r, patch| {
                        r.with(style, |style| {
                            let grid = style.grid(metrics);
                            patch
                                .width(grid.width * f32::from(size.cols))
                                .height(grid.height * f32::from(size.rows))
                                .font_family(style.font_family)
                                .font_size(grid.width / MONO_ADVANCE)
                                .line_height(LineHeight::Len(grid.height.into()))
                        })
                    }),
                )
            }
            Self::NeedsRejoin => pane
                .align(Align::Center)
                .distribute(Distribute::Center)
                .child(text("Terminal needs to reconnect").foreground(ColorToken::LabelSecondary)),
        }
    }
}

#[derive(Clone, PartialEq)]
struct TerminalStyle {
    colors: TerminalColors,
    font_size: Option<u8>,
    font_family: Family,
    line_height: u16,
    cursor: Option<CursorStyle>,
    scrollback: usize,
}

impl TerminalStyle {
    fn from_theme(theme: &Theme) -> Self {
        Self {
            colors: TerminalColors::from_theme(theme),
            font_size: None,
            font_family: Family::Mono,
            line_height: 100,
            cursor: None,
            scrollback: 4096,
        }
    }

    fn read(b: &mut BuildCx<'_>) -> ReadSignal<Self> {
        let theme = b.env().theme;
        let prefs = b.env_key::<TerminalAppearanceKey>();
        b.memo(move |r| match prefs {
            Some(prefs) => {
                let scheme = r.with(theme, |theme| theme.scheme);
                r.with(prefs, |prefs| Self {
                    colors: TerminalColors::from_palette(&prefs.terminal_palette(scheme)),
                    font_size: Some(prefs.terminal_font_size),
                    font_family: prefs
                        .terminal_font_name()
                        .map_or(Family::Mono, Family::Named),
                    line_height: prefs.terminal_line_height,
                    cursor: Some(match prefs.terminal_cursor {
                        TerminalCursorPref::Block => CursorStyle::SteadyBlock,
                        TerminalCursorPref::Bar => CursorStyle::SteadyVerticalBar,
                        TerminalCursorPref::Underline => CursorStyle::SteadyUnderline,
                    }),
                    scrollback: prefs.terminal_scrollback as usize,
                })
            }
            None => r.with(theme, Self::from_theme),
        })
    }

    fn grid(&self, metrics: DisplayMetrics) -> CellGrid {
        let width = f32::from(metrics.cell_width_px.max(1));
        let height = f32::from(metrics.cell_height_px.max(1));
        let scaled_width = self
            .font_size
            .map_or(width, |size| f32::from(size) * MONO_ADVANCE);
        CellGrid {
            width: scaled_width,
            height: height * scaled_width / width * f32::from(self.line_height) / 100.0,
        }
    }
}

#[derive(Clone, Copy)]
struct CellGrid {
    width: f32,
    height: f32,
}

impl CellGrid {
    fn rect(self, row: u16, col: usize, columns: usize) -> Rect {
        Rect::new(
            self.width * col as f32,
            self.height * f32::from(row),
            self.width * columns as f32,
            self.height,
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct TerminalScreen {
    size: PtySize,
    rows: Arc<[Arc<VtRenderRow>]>,
    cursor: ScreenCursor,
    metrics: DisplayMetrics,
    input_modes: InputModes,
    alt_screen: bool,
    metadata: Arc<TerminalMetadata>,
}

impl TerminalScreen {
    fn new(update: VtRenderUpdate) -> Self {
        Self {
            size: update.size,
            rows: update.rows.into_iter().map(Arc::new).collect(),
            cursor: update.cursor,
            metrics: update.display_metrics,
            input_modes: update.input_modes,
            alt_screen: update.alt_screen,
            metadata: Arc::new(TerminalMetadata::default()),
        }
    }

    fn update(&mut self, update: VtRenderUpdate) {
        // Geometry is fixed by the attachment. The daemon ends the stream with
        // ResyncRequired on resize so a new checkpoint can supply the new grid.
        debug_assert_eq!(self.size, update.size);
        if !update.rows.is_empty() {
            let rows = Arc::make_mut(&mut self.rows);
            for row in update.rows {
                let index = usize::from(row.row);
                rows[index] = Arc::new(row);
            }
        }
        self.cursor = update.cursor;
        self.metrics = update.display_metrics;
        self.input_modes = update.input_modes;
        self.alt_screen = update.alt_screen;
    }

    fn draw(&self, canvas: &mut Canvas, style: &TerminalStyle, selected: bool) {
        let grid = style.grid(self.metrics);
        for row in self.rows.iter() {
            self.draw_row(canvas, row, grid, &style.colors, selected);
        }
        if self.cursor.visible {
            self.draw_cursor(
                canvas,
                grid,
                style.cursor.unwrap_or(self.cursor.style),
                style.colors.foreground,
            );
        }
    }

    fn draw_row(
        &self,
        canvas: &mut Canvas,
        row: &VtRenderRow,
        grid: CellGrid,
        colors: &TerminalColors,
        selected: bool,
    ) {
        let background = |cell: &ScreenCell| colors.cell(cell).1;
        let mut column = 0;
        for cells in row
            .cells
            .chunk_by(|left, right| background(left) == background(right))
        {
            let color = background(&cells[0]);
            if color != colors.background {
                canvas.rect(grid.rect(row.row, column, cells.len()), color);
            }
            column += cells.len();
        }
        if selected {
            canvas.rect(grid.rect(row.row, 0, row.cells.len()), colors.selection);
        }

        // ANSI cells own the grid. Shape ASCII runs together, and anchor each
        // other grapheme to its cell so fallback fonts cannot shift following text.
        let mut column = 0;
        for cells in row.cells.chunk_by(|left, right| {
            ascii_cell(left)
                && ascii_cell(right)
                && TextStyle::new(left, colors) == TextStyle::new(right, colors)
        }) {
            let first = &cells[0];
            if !first.wide_continuation {
                let columns = if first.wide { 2 } else { cells.len() };
                let rect = grid.rect(row.row, column, columns);
                draw_text(canvas, cells, rect, TextStyle::new(first, colors));
            }
            column += cells.len();
        }
    }

    fn draw_cursor(
        &self,
        canvas: &mut Canvas,
        grid: CellGrid,
        cursor: CursorStyle,
        mut color: UiColor,
    ) {
        let mut rect = grid.rect(self.cursor.row, usize::from(self.cursor.col), 1);
        match cursor {
            CursorStyle::BlinkUnderline | CursorStyle::SteadyUnderline => {
                rect.y += rect.h - 2.0;
                rect.h = 2.0;
            }
            CursorStyle::BlinkVerticalBar | CursorStyle::SteadyVerticalBar => rect.w = 2.0,
            _ => color = color.with_alpha(0.5),
        }
        canvas.rect(rect, color);
    }
}

fn ascii_cell(cell: &ScreenCell) -> bool {
    !cell.wide && !cell.wide_continuation && cell.text.is_ascii()
}

#[derive(Clone, Copy, PartialEq)]
struct TextStyle {
    color: UiColor,
    bold: bool,
    underline: bool,
}

impl TextStyle {
    fn new(cell: &ScreenCell, colors: &TerminalColors) -> Self {
        let (mut color, background) = colors.cell(cell);
        if cell.dim {
            color = color.lerp_rect(background, 1.0 / 3.0);
        }
        Self {
            color,
            bold: cell.bold,
            underline: cell.underline,
        }
    }
}

fn draw_text(canvas: &mut Canvas, cells: &[ScreenCell], rect: Rect, style: TextStyle) {
    if let Some(last) = cells
        .iter()
        .rposition(|cell| !cell.text.is_empty() && cell.text != " ")
    {
        let mut text = String::with_capacity(last + 1);
        for cell in &cells[..=last] {
            text.push_str(if cell.text.is_empty() {
                " "
            } else {
                &cell.text
            });
        }
        canvas.clip(rect, 0.0, |canvas| {
            canvas
                .text(text, (rect.x, rect.y))
                .color(style.color)
                .weight(if style.bold { 700 } else { 400 });
        });
    }
    if style.underline {
        canvas.rect(
            Rect::new(rect.x, rect.bottom() - 2.0, rect.w, 1.0),
            style.color,
        );
    }
}

#[derive(Clone, PartialEq)]
struct TerminalColors {
    foreground: UiColor,
    background: UiColor,
    ansi: [UiColor; 16],
    selection: Fill,
}

impl TerminalColors {
    fn from_palette(palette: &TerminalPalette) -> Self {
        Self {
            foreground: palette.foreground,
            background: palette.background,
            ansi: palette.ansi,
            selection: palette.selection.into(),
        }
    }

    fn from_theme(theme: &Theme) -> Self {
        let background = theme.get(ColorToken::Canvas);
        let color = |token| over(theme.get(token), background);
        let foreground = color(ColorToken::Label);
        let (black, white) = match theme.scheme {
            ColorScheme::Light => (foreground, color(ColorToken::Elevated)),
            ColorScheme::Dark => (color(ColorToken::Recessed), foreground),
        };
        let red = color(ColorToken::Danger);
        let green = color(ColorToken::Success);
        let yellow = color(ColorToken::Warning);
        let blue = color(ColorToken::Info);
        let magenta = blue.lerp_rect(red, 0.5);
        let cyan = blue.lerp_rect(green, 0.5);
        let bright = |color: UiColor| color.lerp_rect(foreground, 0.25);
        Self {
            foreground,
            background,
            selection: ColorToken::Selection.into(),
            ansi: [
                black,
                red,
                green,
                yellow,
                blue,
                magenta,
                cyan,
                white.lerp_rect(black, 0.2),
                color(ColorToken::LabelTertiary),
                bright(red),
                bright(green),
                bright(yellow),
                bright(blue),
                bright(magenta),
                bright(cyan),
                white,
            ],
        }
    }

    fn cell(&self, cell: &ScreenCell) -> (UiColor, UiColor) {
        let foreground = self.resolve(cell.foreground, self.foreground);
        let background = self.resolve(cell.background, self.background);
        if cell.inverse {
            (background, foreground)
        } else {
            (foreground, background)
        }
    }

    fn resolve(&self, color: Color, default: UiColor) -> UiColor {
        const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];
        match color {
            Color::Default => default,
            Color::Rgb(red, green, blue) => UiColor::from_rgb8(red, green, blue),
            Color::Idx(index @ 0..=15) => self.ansi[usize::from(index)],
            Color::Idx(index @ 16..=231) => {
                let index = usize::from(index - 16);
                UiColor::from_rgb8(CUBE[index / 36], CUBE[index / 6 % 6], CUBE[index % 6])
            }
            Color::Idx(index) => {
                let gray = 8 + (index - 232) * 10;
                UiColor::from_rgb8(gray, gray, gray)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use octara::prelude::CanvasOp;
    use octoii_core::{ProcId, ProcInstance, PtySize as ProcessSize, ViewerId};

    use super::*;

    fn attachment(ansi: Vec<u8>, stream_offset: u64) -> TerminalAttachment {
        TerminalAttachment {
            target: ProcInstance {
                proc_id: ProcId([1; 16]),
                instance_gen: 1,
            },
            viewer: ViewerId(2),
            attachment_gen: 3,
            owner_epoch: None,
            size: ProcessSize { cols: 12, rows: 2 },
            stream_offset,
            ansi,
        }
    }

    fn data(stream_offset: u64, bytes: &[u8]) -> TerminalFrame {
        TerminalFrame::Data {
            stream_offset,
            bytes: bytes.to_vec(),
        }
    }

    fn pane(id: u8) -> octoii_client::rpc::PaneRef {
        serde_json::from_value(serde_json::json!({
            "block": {"session_id": octoii_core::SessionId([1; 16]), "id": octoii_core::BlockId([id; 16])},
            "kind": {"terminal": octoii_core::ProcId([id; 16])},
            "owner": {"proc_id": octoii_core::ProcId([id; 16]), "instance_gen": 1},
            "source_cursor": {"volume": vec![1; 16], "epoch": 1, "seq": 1, "key_epoch": 0, "head_hash": vec![0; 32]},
            "recorded": null,
        })).unwrap()
    }

    fn screen(terminal: &TerminalPresentation) -> TerminalScreen {
        let TerminalSnapshot::Live(screen) = terminal.snapshot() else {
            panic!("expected live screen")
        };
        screen
    }

    #[test]
    fn seeds_checkpoint_and_applies_only_contiguous_filtered_frames() {
        let mut authority =
            Vt::with_backend(PtySize { cols: 12, rows: 2 }, VtBackendKind::Ghostty).unwrap();
        authority.feed(b"seed\x1b[2;3H\x1b[31m\x1b[4 qX");
        let checkpoint = authority.snapshot().unwrap();
        let mut terminal = TerminalPresentation::start(&attachment(checkpoint.ansi, 910)).unwrap();
        let initial = screen(&terminal);
        assert_eq!(initial.rows[0].cells[0].text, "s");
        assert_eq!(initial.rows[1].cells[2].text, "X");
        assert_eq!(initial.rows[1].cells[2].foreground, Color::Idx(1));
        // Ghostty's ANSI formatter restores the position, but omits DECSCUSR.
        // The canvas test exercises cursor shape on live input.
        assert_eq!((initial.cursor.row, initial.cursor.col), (1, 3));
        assert!(initial.cursor.visible);

        let fence = terminal.fence();
        assert_eq!(
            terminal.apply(&fence, &data(910, b"\xe7\x95")),
            FrameOutcome::Applied
        );
        assert_eq!(screen(&terminal), initial);
        assert_eq!(
            terminal.apply(&fence, &data(912, b"\x8c\x1b[")),
            FrameOutcome::Applied
        );
        assert_eq!(screen(&terminal), initial);
        assert_eq!(
            terminal.apply(&fence, &data(915, b"2K")),
            FrameOutcome::Applied
        );
        let current = screen(&terminal);
        assert!(Arc::ptr_eq(&initial.rows[0], &current.rows[0]));
        assert!(
            current.rows[1]
                .cells
                .iter()
                .all(|cell| cell.text.is_empty())
        );
        assert_eq!(current.cursor.col, 5);
        assert_eq!(initial.rows[1].cells[2].text, "X");
    }

    #[test]
    fn replays_the_authoritys_default_backend_redraw() {
        let mut authority = Vt::try_new(PtySize { cols: 12, rows: 2 }).unwrap();
        authority.feed(b"first\r\n\x1b[38;2;23;34;45msecond\x1b[?25l");
        let checkpoint = authority.snapshot().unwrap();
        let offset = checkpoint.stream_offset;
        let mut terminal =
            TerminalPresentation::start(&attachment(checkpoint.ansi, offset)).unwrap();
        let seeded = screen(&terminal);
        assert_eq!(seeded.rows[0].cells[0].text, "f");
        assert_eq!(seeded.rows[1].cells[0].text, "s");
        assert_eq!(seeded.rows[1].cells[0].foreground, Color::Rgb(23, 34, 45));
        assert!(!seeded.cursor.visible);
        let next = authority.feed(b"!\x1b[?25h");
        assert_eq!(
            terminal.apply(&terminal.fence(), &data(next.stream_offset, &next.filtered)),
            FrameOutcome::Applied
        );
        let updated = screen(&terminal);
        assert_eq!(updated.rows[1].cells[6].text, "!");
        assert!(updated.cursor.visible);
        assert!(terminal.scrollback(u64::MAX, 1).unwrap().lines.is_empty());
    }

    #[test]
    fn authoritative_metadata_keeps_the_grid_and_byte_fence() {
        use octoii_core::{
            TerminalProgramState, TerminalProgramStatus, TerminalProgress, TerminalProgressState,
        };

        let mut terminal =
            TerminalPresentation::start(&attachment(b"blocked".to_vec(), 7)).unwrap();
        let fence = terminal.fence();
        let before = screen(&terminal);
        assert_eq!(*before.metadata, TerminalMetadata::default());
        let metadata = TerminalMetadata {
            cwd: Some("file:///tmp/project".into()),
            status: Some(TerminalProgramStatus {
                state: TerminalProgramState::Blocked,
                summary: "Needs approval".into(),
            }),
            progress: Some(TerminalProgress {
                state: TerminalProgressState::Paused,
                percent: Some(40),
            }),
        };
        let hint = TerminalFrame::Metadata(metadata.clone());
        assert_eq!(terminal.apply(&fence, &hint), FrameOutcome::Applied);
        let blocked = screen(&terminal);
        assert_eq!(*blocked.metadata, metadata);
        assert!(Arc::ptr_eq(&before.rows, &blocked.rows));
        assert_eq!(
            terminal.apply(&fence, &data(7, b"!")),
            FrameOutcome::Applied
        );
        assert_eq!(
            terminal.apply(&fence, &TerminalFrame::ResyncRequired),
            FrameOutcome::NeedsRejoin
        );
        assert_eq!(terminal.snapshot(), TerminalSnapshot::NeedsRejoin);
        assert_eq!(terminal.apply(&fence, &hint), FrameOutcome::NeedsRejoin);
    }

    #[test]
    fn holds_synchronized_updates_and_restores_primary_after_alternate_screen() {
        let mut terminal =
            TerminalPresentation::start(&attachment(b"primary".to_vec(), 0)).unwrap();
        let fence = terminal.fence();
        let initial = screen(&terminal);
        let begin = b"\x1b[?2026h\x1b[?1049h\x1b[HALT";
        assert_eq!(
            terminal.apply(&fence, &data(0, begin)),
            FrameOutcome::Applied
        );
        assert_eq!(screen(&terminal), initial);
        assert!(terminal.scrollback(u64::MAX, 1).is_none());

        let end = b"\x1b[?2026l";
        let offset = begin.len() as u64;
        assert_eq!(
            terminal.apply(&fence, &data(offset, end)),
            FrameOutcome::Applied
        );
        assert_eq!(screen(&terminal).rows[0].cells[0].text, "A");
        let leave = b"\x1b[?1049l";
        assert_eq!(
            terminal.apply(&fence, &data(offset + end.len() as u64, leave)),
            FrameOutcome::Applied
        );
        assert_eq!(screen(&terminal), initial);
    }

    #[test]
    fn invalidates_a_gap_and_ignores_old_fences_after_rejoin() {
        let mut terminal = TerminalPresentation::start(&attachment(b"old".to_vec(), 5)).unwrap();
        let old_fence = terminal.fence();
        assert_eq!(
            terminal.apply(&old_fence, &data(6, b"gap")),
            FrameOutcome::NeedsRejoin
        );
        assert_eq!(terminal.snapshot(), TerminalSnapshot::NeedsRejoin);
        assert!(terminal.scrollback(u64::MAX, 5).is_none());
        assert_eq!(
            terminal.apply(&old_fence, &data(5, b"late")),
            FrameOutcome::NeedsRejoin
        );

        let mut terminal = TerminalPresentation::start(&attachment(b"new".to_vec(), 5)).unwrap();
        let fence = terminal.fence();
        assert_eq!(
            terminal.apply(&old_fence, &data(5, b"wrong")),
            FrameOutcome::Stale
        );
        assert_eq!(terminal.disconnect(&old_fence), FrameOutcome::Stale);
        assert_eq!(
            terminal.apply(&fence, &data(5, b"!")),
            FrameOutcome::Applied
        );
        assert_eq!(screen(&terminal).rows[0].cells[3].text, "!");
        assert_eq!(
            terminal.apply(&fence, &TerminalFrame::ResyncRequired),
            FrameOutcome::NeedsRejoin
        );
        assert_eq!(terminal.snapshot(), TerminalSnapshot::NeedsRejoin);
    }

    #[test]
    fn rejects_a_partial_redraw_and_offset_overflow() {
        assert!(matches!(
            TerminalPresentation::start(&attachment(b"\x1b[".to_vec(), 0)),
            Err(TerminalStartError::IncompleteCheckpoint),
        ));
        let mut terminal = TerminalPresentation::start(&attachment(vec![], u64::MAX)).unwrap();
        assert_eq!(
            terminal.apply(&terminal.fence(), &data(u64::MAX, b"!")),
            FrameOutcome::NeedsRejoin
        );
    }

    #[test]
    fn pages_scrollback_from_this_attachment() {
        let mut terminal = TerminalPresentation::start(&attachment(vec![], 13)).unwrap();
        let fence = terminal.fence();
        assert_eq!(
            terminal.apply(&fence, &data(13, b"first\r\nsecond\r\nthird\r\nfourth")),
            FrameOutcome::Applied
        );
        let newest = terminal.scrollback(u64::MAX, 1).unwrap();
        assert_eq!(newest.lines[0].text, "second");
        let older = terminal.scrollback(newest.next_before.unwrap(), 1).unwrap();
        assert_eq!(older.lines[0].text, "first");
        assert!(older.next_before.is_none());

        let replacement = TerminalPresentation::start(&attachment(b"rejoin".to_vec(), 42)).unwrap();
        assert!(
            replacement
                .scrollback(u64::MAX, 10)
                .unwrap()
                .lines
                .is_empty()
        );
    }

    #[test]
    fn canvas_uses_vt_colors_cell_columns_and_cursor_style() {
        let ansi = "\x1b[1;38;2;10;20;30;44mA界B\x1b[4 q";
        let terminal =
            TerminalPresentation::start(&attachment(ansi.as_bytes().to_vec(), 0)).unwrap();
        let screen = screen(&terminal);
        let theme = Theme::system(ColorScheme::Dark);
        let style = TerminalStyle::from_theme(&theme);
        let mut canvas = Canvas::new(96.0, 32.0);
        screen.draw(&mut canvas, &style, false);
        assert!(
            matches!(canvas.ops().first(), Some(CanvasOp::Path { fill, .. })
            if *fill == over(theme.get(ColorToken::Info), theme.get(ColorToken::Canvas)).into())
        );
        let text: Vec<_> = canvas
            .ops()
            .iter()
            .filter_map(|op| match op {
                CanvasOp::Text(text) => {
                    Some((text.text.as_str(), text.at.x, text.color, text.weight))
                }
                _ => None,
            })
            .collect();
        let color = Some(UiColor::from_rgb8(10, 20, 30).into());
        assert_eq!(
            text,
            [
                ("A", 0.0, color, Some(700)),
                ("界", 8.0, color, Some(700)),
                ("B", 24.0, color, Some(700))
            ]
        );
        assert_eq!(screen.cursor.style, CursorStyle::SteadyUnderline);
        assert!(
            matches!(canvas.ops().last(), Some(CanvasOp::Path { fill, .. }) if *fill == style.colors.foreground.into())
        );
    }

    #[test]
    fn terminal_defaults_and_ansi_follow_theme_with_extended_colors_preserved() {
        let light = TerminalColors::from_theme(&Theme::system(ColorScheme::Light));
        let theme = Theme::system(ColorScheme::Dark)
            .color(ColorToken::Danger, UiColor::from_rgb8(210, 60, 70));
        let dark = TerminalColors::from_theme(&theme);
        assert_ne!(light.background, dark.background);
        assert_ne!(light.foreground, dark.foreground);
        assert_ne!(light.ansi, dark.ansi);
        assert_eq!(dark.background, theme.get(ColorToken::Canvas));
        assert_eq!(
            dark.ansi[1],
            over(theme.get(ColorToken::Danger), dark.background)
        );
        assert_eq!(
            dark.resolve(Color::Idx(16), dark.foreground),
            UiColor::from_rgb8(0, 0, 0)
        );
        assert_eq!(
            dark.resolve(Color::Idx(255), dark.foreground),
            UiColor::from_rgb8(238, 238, 238)
        );

        let design = octoii_ui::design::theme::DesignTheme::default();
        let mut palette = design.pack().terminal_palette(design.scheme);
        palette.background = UiColor::from_rgb8(14, 18, 22);
        palette.ansi[1] = UiColor::from_rgb8(230, 90, 80);
        palette.selection = UiColor::from_rgb8(52, 54, 110);
        let colors = TerminalColors::from_palette(&palette);
        assert_eq!(colors.background, palette.background);
        assert_eq!(
            colors.resolve(Color::Idx(1), colors.foreground),
            palette.ansi[1]
        );
        assert_eq!(colors.selection, palette.selection.into());
        assert_eq!(
            colors.resolve(Color::Rgb(255, 1, 2), colors.foreground),
            UiColor::from_rgb8(255, 1, 2)
        );
    }

    #[test]
    fn terminal_appearance_updates_paint_and_scrollback_on_the_same_mount() {
        use octara::prelude::{AppDefinition, WindowDefinition, WindowOptions};
        use octara_inspect::HeadlessDriver;
        use octoii_ui::design::appearance::{
            ClientAppearancePrefs, ColorSchemePref, ImportedTheme,
        };

        let pane = pane(2);
        let mount = TerminalMount::default();
        let preferences = Rc::new(Cell::new(None));
        let mut driver = HeadlessDriver::default();
        let window = driver
            .launch(
                AppDefinition::new().window(WindowDefinition::new(WindowOptions::default(), {
                    let (mount, pane, preferences) =
                        (mount.clone(), pane.clone(), preferences.clone());
                    move |b| {
                        let prefs = b.signal(ClientAppearancePrefs::default());
                        preferences.set(Some(prefs));
                        b.provide_env::<TerminalAppearanceKey>(prefs.read_only());
                        mount.mount(b, &pane)
                    }
                })),
            )
            .unwrap()[0];
        let id = mount.id(window, &pane).unwrap();
        let presentation =
            TerminalPresentation::start(&attachment(b"\x1b[31mcolored".to_vec(), 0)).unwrap();
        let lines = (0..105)
            .map(|index| format!("line-{index:03}"))
            .collect::<Vec<_>>();
        mount
            .update(
                driver.app_mut(),
                window,
                &pane,
                presentation.snapshot(),
                lines.into(),
                Some(1),
            )
            .unwrap();
        let render = |driver: &HeadlessDriver| {
            let runtime = driver.app().runtime().window(window).unwrap();
            let tree = runtime.tree();
            let (node, ops) = tree
                .nodes()
                .find_map(|(node, _)| tree.canvas(node).map(|ops| (node, ops)))
                .unwrap();
            let color = ops
                .iter()
                .find_map(|op| match op {
                    CanvasOp::Text(text) if text.text.starts_with("colored") => text.color,
                    _ => None,
                })
                .unwrap();
            let cursor = match ops.last() {
                Some(CanvasOp::Path { path, .. }) => path.bounds().unwrap(),
                _ => panic!("expected a visible cursor"),
            };
            (
                node,
                runtime.devtools_node_bounds(node).unwrap(),
                color,
                cursor,
            )
        };
        let (canvas, before, _, _) = render(&driver);
        let prefs = preferences.get().unwrap();
        let mounted = mount.for_pane(window, &pane).unwrap();
        driver
            .app_mut()
            .update_window(window, |w| {
                w.set(mounted.earlier, Some(1));
                w.set(
                    prefs,
                    ClientAppearancePrefs {
                        color_scheme: ColorSchemePref::Light,
                        light_theme_id: "imported-light".into(),
                        imported_light: Some(ImportedTheme {
                            name: "Fixture".into(),
                            background: 0x121212,
                            foreground: 0xf8f8f8,
                            selection: None,
                            palette: [0x884422; 16],
                        }),
                        terminal_font_size: 20,
                        terminal_line_height: 140,
                        terminal_cursor: TerminalCursorPref::Bar,
                        terminal_scrollback: 100,
                        ..Default::default()
                    },
                );
            })
            .unwrap();
        let (updated, after, color, cursor) = render(&driver);
        assert_eq!(mount.id(window, &pane), Some(id));
        assert_eq!(updated, canvas);
        assert!(after.w > before.w && after.h > before.h * 1.4);
        assert_eq!(color, UiColor::from_rgb8(0x88, 0x44, 0x22).into());
        assert_eq!(cursor.w, 2.0);
        assert!(
            mount
                .take_earlier(driver.app_mut(), window, &pane)
                .unwrap()
                .is_none()
        );
        let copied = driver
            .app_mut()
            .update_window(window, |w| {
                let limit = w.with(mounted.style, |style| style.scrollback);
                w.with(mounted.frame, |frame| frame.copy_text(limit))
                    .unwrap()
            })
            .unwrap();
        assert!(copied.starts_with("line-005\n"));
        assert!(copied.ends_with("colored"));
        let tree = driver.app().runtime().window(window).unwrap().tree();
        assert!(
            tree.nodes()
                .filter_map(|(node, _)| tree.text(node))
                .any(|text| text.text.starts_with("line-005\n"))
        );
    }

    #[test]
    fn focused_terminal_controls_input_and_copies_only_on_request() {
        use octara::model::input::{HostReply, InteractionEvent, PasteEvent};
        use octara::prelude::{AppDefinition, SemanticAction, WindowDefinition, WindowOptions};
        use octara::{HostCommand, Input};
        use octara_inspect::{AgentAction, AgentCommand, AgentRequest, HeadlessDriver};

        let pane = pane(2);
        let mount = TerminalMount::default();
        let mut driver = HeadlessDriver::default();
        let window = driver
            .launch(
                AppDefinition::new().window(WindowDefinition::new(WindowOptions::default(), {
                    let (mount, pane) = (mount.clone(), pane.clone());
                    move |b| {
                        vstack()
                            .child(octara_kit::button("Outside").test_id("outside"))
                            .child(mount.mount(b, &pane))
                    }
                })),
            )
            .unwrap()[0];
        let id = mount.id(window, &pane).unwrap();
        let input_id = terminal_input_id(id);
        let mut presentation =
            TerminalPresentation::start(&attachment(b"\x1b[?1h\x1b[?2004hready".to_vec(), 0))
                .unwrap();
        let history = Arc::<[String]>::from(["recent".into()]);
        mount
            .update(
                driver.app_mut(),
                window,
                &pane,
                presentation.snapshot(),
                history.clone(),
                Some(1),
            )
            .unwrap();
        mount
            .earlier_page(
                driver.app_mut(),
                window,
                &pane,
                1,
                octoii_client::rpc::TerminalHistory {
                    lines: vec!["earlier".into()],
                    next_before: None,
                    truncated: false,
                },
            )
            .unwrap();
        let focus = |driver: &mut HeadlessDriver, id: &str| {
            driver
                .app_mut()
                .update_window(window, |w| w.focus(id))
                .unwrap();
        };
        let dispatch = |driver: &mut HeadlessDriver, key, modifiers| {
            driver
                .dispatch(
                    window,
                    Input::Interaction(InteractionEvent::Key(KeyEvent::new(key, modifiers))),
                )
                .unwrap()
        };
        let key = |driver: &mut HeadlessDriver, key| dispatch(driver, key, Modifiers::empty());
        let command =
            |driver: &mut HeadlessDriver, key| dispatch(driver, Key::Char(key), Modifiers::META);
        let clipboard = |driver: &mut HeadlessDriver| {
            driver
                .take_host_commands()
                .into_iter()
                .filter_map(|command| match command {
                    HostCommand::Service {
                        request: ServiceRequest::WriteClipboard { items },
                        ..
                    } => Some(items),
                    _ => None,
                })
                .flatten()
                .collect::<Vec<_>>()
        };
        let selected_rows = |driver: &HeadlessDriver| {
            let tree = driver.app().runtime().window(window).unwrap().tree();
            let root = tree.test_ids(&input_id)[0];
            tree.subtree(root)
                .filter_map(|node| tree.canvas(node))
                .flatten()
                .filter(|op| {
                    matches!(op, CanvasOp::Path { fill, .. }
                    if *fill == ColorToken::Selection.into())
                })
                .count()
        };
        let paste = |driver: &mut HeadlessDriver| {
            driver
                .dispatch(
                    window,
                    Input::Host(HostReply::Paste(PasteEvent {
                        items: vec![ClipboardItem::Text("α\nβ".into())],
                    })),
                )
                .unwrap()
        };
        let press = |driver: &mut HeadlessDriver, id| {
            let tree = driver.app().runtime().window(window).unwrap().tree();
            let target = tree.guard(tree.test_ids(id)[0]);
            assert!(
                driver
                    .execute(AgentRequest::new(
                        Some(window),
                        AgentCommand::Act {
                            target,
                            action: AgentAction::Semantic {
                                action: SemanticAction::Activate
                            },
                        },
                    ))
                    .ok
            );
        };
        let take = |driver: &mut HeadlessDriver| {
            mount
                .take_control_action(driver.app_mut(), window, id)
                .unwrap()
        };

        focus(&mut driver, &input_id);
        assert!(!key(&mut driver, Key::Char('x')).handled);
        assert!(take(&mut driver).is_none());
        assert!(!command(&mut driver, 'c').handled);
        assert_eq!(selected_rows(&driver), 0);
        assert!(command(&mut driver, 'a').handled);
        assert_eq!(selected_rows(&driver), 2);
        assert!(clipboard(&mut driver).is_empty());
        assert!(take(&mut driver).is_none());
        press(&mut driver, "terminal-copy-selection");
        assert_eq!(
            clipboard(&mut driver),
            [ClipboardItem::Text("earlier\nrecent\nready".into())]
        );
        focus(&mut driver, "outside");
        assert!(!command(&mut driver, 'a').handled);
        assert!(!command(&mut driver, 'c').handled);
        press(&mut driver, "terminal-take-control");
        assert!(matches!(take(&mut driver), Some(ControlAction::Acquire)));
        assert!(!key(&mut driver, Key::Char('x')).handled);
        mount
            .control_state(driver.app_mut(), window, id, ControlState::Active)
            .unwrap();
        assert!(key(&mut driver, Key::Up).handled);
        assert!(matches!(take(&mut driver), Some(ControlAction::Input(keys))
            if keys == vec![TerminalKey::Bytes(b"\x1bOA".to_vec())]));
        assert!(!command(&mut driver, 'c').handled);
        assert!(paste(&mut driver).handled);
        assert!(matches!(take(&mut driver), Some(ControlAction::Input(keys))
            if keys == vec![TerminalKey::Bytes("\x1b[200~α\rβ\x1b[201~".as_bytes().to_vec())]));
        focus(&mut driver, "outside");
        assert!(!key(&mut driver, Key::Char('x')).handled);
        assert!(!paste(&mut driver).handled);
        assert!(take(&mut driver).is_none());
        press(&mut driver, "terminal-stop-control");
        assert!(matches!(take(&mut driver), Some(ControlAction::Stop)));
        focus(&mut driver, &input_id);
        assert!(!key(&mut driver, Key::Char('x')).handled);
        assert!(take(&mut driver).is_none());
        assert!(command(&mut driver, 'a').handled);
        let alt = "\x1b[?1049h\x1b[H1234567890界Z".as_bytes();
        assert_eq!(
            presentation.apply(&presentation.fence(), &data(0, alt)),
            FrameOutcome::Applied
        );
        mount
            .update(
                driver.app_mut(),
                window,
                &pane,
                presentation.snapshot(),
                history,
                None,
            )
            .unwrap();
        assert!(!command(&mut driver, 'c').handled);
        assert_eq!(selected_rows(&driver), 0);
        assert!(command(&mut driver, 'a').handled);
        assert_eq!(selected_rows(&driver), 2);
        assert!(clipboard(&mut driver).is_empty());
        assert!(command(&mut driver, 'c').handled);
        assert_eq!(
            clipboard(&mut driver),
            [ClipboardItem::Text("1234567890界Z".into())]
        );
        assert!(take(&mut driver).is_none());
    }

    #[test]
    fn split_terminals_keep_independent_mounts_and_ignore_late_cleanup() {
        use octara::prelude::{AppDefinition, WindowDefinition, WindowOptions};
        use octara::{Input, InteractionEvent};
        use octara_inspect::HeadlessDriver;

        let mount = TerminalMount::default();
        let first = pane(1);
        let second = pane(2);
        let mut replacement = first.clone();
        replacement.owner.instance_gen += 1;
        let scopes = Rc::new(Cell::new(None));
        let mut driver = HeadlessDriver::default();
        let window = driver
            .launch(
                AppDefinition::new().window(WindowDefinition::new(WindowOptions::default(), {
                    let (mount, scopes) = (mount.clone(), scopes.clone());
                    let (first, second, replacement) =
                        (first.clone(), second.clone(), replacement.clone());
                    move |b| {
                        let original_visible = b.signal(true);
                        let replacement_visible = b.signal(false);
                        scopes.set(Some((original_visible, replacement_visible)));
                        let (original_mount, replacement_mount) = (mount.clone(), mount.clone());
                        let (first, replacement) = (first.clone(), replacement.clone());
                        hstack()
                            .child(show(
                                move |r| r.get(original_visible),
                                move |b| original_mount.mount(b, &first),
                            ))
                            .child(mount.mount(b, &second))
                            .child(show(
                                move |r| r.get(replacement_visible),
                                move |b| replacement_mount.mount(b, &replacement),
                            ))
                    }
                })),
            )
            .unwrap()[0];
        let first_id = mount.id(window, &first).unwrap();
        let second_id = mount.id(window, &second).unwrap();
        assert_ne!(first_id, second_id);
        assert_eq!(mount.id(window, &replacement), None);

        let snapshot = TerminalPresentation::start(&attachment(b"ready".to_vec(), 0))
            .unwrap()
            .snapshot();
        for pane in [&first, &second] {
            mount
                .update(
                    driver.app_mut(),
                    window,
                    pane,
                    snapshot.clone(),
                    Arc::from([]),
                    None,
                )
                .unwrap();
        }
        let key_at = |driver: &mut HeadlessDriver, id| {
            driver
                .app_mut()
                .update_window(window, |w| w.focus(&terminal_input_id(id)))
                .unwrap();
            driver
                .dispatch(
                    window,
                    Input::Interaction(InteractionEvent::Key(KeyEvent::new(
                        Key::Char('x'),
                        Modifiers::empty(),
                    ))),
                )
                .unwrap()
                .handled
        };
        mount
            .control_state(driver.app_mut(), window, first_id, ControlState::Active)
            .unwrap();
        assert!(!key_at(&mut driver, second_id));
        assert!(key_at(&mut driver, first_id));
        assert!(
            matches!(mount.take_control_action(driver.app_mut(), window, first_id).unwrap(), Some(ControlAction::Input(keys)) if keys == vec![TerminalKey::Bytes(b"x".to_vec())])
        );
        assert!(key_at(&mut driver, first_id));
        mount
            .control_state(driver.app_mut(), window, first_id, ControlState::Observer)
            .unwrap();
        assert!(
            mount
                .take_control_action(driver.app_mut(), window, first_id)
                .unwrap()
                .is_none()
        );
        mount
            .control_state(driver.app_mut(), window, second_id, ControlState::Active)
            .unwrap();
        assert!(key_at(&mut driver, second_id));
        assert!(!key_at(&mut driver, first_id));

        let (original_visible, replacement_visible) = scopes.get().unwrap();
        driver
            .app_mut()
            .update_window(window, |w| w.set(replacement_visible, true))
            .unwrap();
        let replacement_id = mount.id(window, &replacement).unwrap();
        assert_ne!(replacement_id, first_id);
        assert_eq!(mount.id(window, &first), None);
        assert!(mount.for_id(window, first_id).is_none());
        driver
            .app_mut()
            .update_window(window, |w| w.set(original_visible, false))
            .unwrap();
        assert_eq!(mount.id(window, &replacement), Some(replacement_id));
        assert_eq!(mount.id(window, &second), Some(second_id));
        driver
            .app_mut()
            .update_window(window, |w| w.set(replacement_visible, false))
            .unwrap();
        assert_eq!(mount.id(window, &replacement), None);
    }
}

#[derive(Clone, Default)]
pub(super) struct TerminalMount {
    mounted: Rc<RefCell<HashMap<(WindowId, BlockRef), Mounted>>>,
    next_id: Rc<Cell<u64>>,
}

#[derive(Clone, Copy)]
struct Mounted {
    id: u64,
    owner: octoii_core::ProcInstance,
    frame: Signal<Presented>,
    selected: Signal<bool>,
    earlier: Signal<Option<u64>>,
    control: Signal<ControlState>,
    action: Signal<Option<ControlAction>>,
    style: ReadSignal<TerminalStyle>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) enum ControlState {
    #[default]
    Observer,
    Connecting,
    Active,
    Failed(String),
}

impl fmt::Display for ControlState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Observer => f.write_str("Read only"),
            Self::Connecting => f.write_str("Requesting terminal control…"),
            Self::Active => f.write_str("Controlling terminal"),
            Self::Failed(error) => f.write_str(error),
        }
    }
}

#[derive(Clone)]
pub(super) enum ControlAction {
    Acquire,
    Stop,
    Input(Vec<TerminalKey>),
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct Presented {
    revision: u64,
    snapshot: Option<TerminalSnapshot>,
    history: Arc<[String]>,
    next_before: Option<u64>,
    backfill: Vec<String>,
}

impl Presented {
    fn screen(&self) -> Option<&TerminalScreen> {
        match self.snapshot.as_ref()? {
            TerminalSnapshot::Live(screen) => Some(screen),
            TerminalSnapshot::NeedsRejoin => None,
        }
    }

    fn history_len(&self) -> usize {
        self.backfill.len() + self.history.len()
    }

    fn next_page(&self, limit: usize) -> Option<u64> {
        self.next_before.filter(|_| self.history_len() < limit)
    }

    fn history_lines(&self, limit: usize) -> impl Iterator<Item = &str> {
        self.backfill
            .iter()
            .chain(self.history.iter())
            .skip(self.history_len().saturating_sub(limit))
            .map(String::as_str)
    }

    fn copy_text(&self, limit: usize) -> Option<String> {
        let screen = self.screen()?;
        let mut contents = String::new();
        if !screen.alt_screen {
            for line in self.history_lines(limit) {
                contents.push_str(line);
                contents.push('\n');
            }
        }
        for row in screen.rows.iter() {
            let start = contents.len();
            if let Some(last) = row.cells.iter().rposition(|cell| !cell.text.is_empty()) {
                for cell in row.cells[..=last]
                    .iter()
                    .filter(|cell| !cell.wide_continuation)
                {
                    contents.push_str(if cell.text.is_empty() {
                        " "
                    } else {
                        &cell.text
                    });
                }
            }
            if !row.wrapped {
                contents.truncate(start + contents[start..].trim_end_matches(' ').len());
                contents.push('\n');
            }
        }
        contents.truncate(contents.trim_end_matches('\n').len());
        (!contents.is_empty()).then_some(contents)
    }
}

impl Mounted {
    fn scrollback(self, b: &mut BuildCx<'_>) -> El {
        let limit = b.memo(move |r| r.with(self.style, |style| style.scrollback));
        let earlier = b.memo(move |r| {
            let limit = r.get(limit);
            r.with(self.frame, |frame| frame.next_page(limit))
        });
        let history = b.memo(move |r| {
            let limit = r.get(limit);
            r.with(self.frame, |frame| {
                frame.history_lines(limit).collect::<Vec<_>>().join("\n")
            })
        });
        b.watch(
            move |r| r.get(limit),
            move |w, _, _| {
                w.set_if_changed(self.selected, false);
            },
        );
        vstack()
            .min_width(0)
            .min_height(0)
            .child(
                text("Connecting to terminal…").visible_when(move |r: &mut ReadCx<'_>| {
                    r.with(self.frame, |frame| frame.snapshot.is_none())
                }),
            )
            .child(show(
                move |r| r.get(earlier).is_some(),
                move |_| {
                    octara_kit::button("Earlier output")
                        .control_size(octara_kit::ControlSize::Small)
                        .test_id("terminal-earlier-output")
                        .on_tap(move |w| {
                            if let Some(before) = w.get(earlier) {
                                w.set(self.earlier, Some(before));
                            }
                        })
                },
            ))
            .child(
                vstack()
                    .max_height(160)
                    .overflow_y(Overflow::Auto)
                    .style_with(move |r, patch| {
                        patch.background(r.with(self.style, |style| style.colors.background))
                    })
                    .selectable(true)
                    .visible_when(move |r: &mut ReadCx<'_>| !r.with(history, String::is_empty))
                    .child(
                        text(history)
                            .font_family(Family::Mono)
                            .style_with(move |r, patch| {
                                r.with(self.style, |style| {
                                    let grid = style.grid(DisplayMetrics::default());
                                    patch
                                        .foreground(style.colors.foreground)
                                        .font_family(style.font_family)
                                        .font_size(grid.width / MONO_ADVANCE)
                                        .line_height(LineHeight::Len(grid.height.into()))
                                })
                            })
                            .background(bind(move |r| {
                                if r.get(self.selected)
                                    && r.with(self.frame, |frame| {
                                        frame.screen().is_some_and(|screen| !screen.alt_screen)
                                    })
                                {
                                    r.with(self.style, |style| style.colors.selection)
                                } else {
                                    Fill::from(UiColor::TRANSPARENT)
                                }
                            })),
                    ),
            )
    }

    fn controls(self) -> octara::View {
        keyed(
            move |r| r.get(self.control),
            move |_, state| {
                let controlling = matches!(state, ControlState::Active | ControlState::Connecting);
                let (label, id) = if controlling {
                    ("Stop controlling", "terminal-stop-control")
                } else {
                    ("Take control", "terminal-take-control")
                };
                hstack()
                    .align(Align::Center)
                    .spacing(8)
                    .child(
                        octara_kit::button(label)
                            .control_size(octara_kit::ControlSize::Small)
                            .disabled(bind(move |r| {
                                !controlling
                                    && r.with(self.frame, |frame| {
                                        !matches!(frame.snapshot, Some(TerminalSnapshot::Live(_)))
                                    })
                            }))
                            .test_id(id)
                            .on_tap(move |w| {
                                if controlling {
                                    w.set(self.control, ControlState::Observer);
                                    w.set(self.action, Some(ControlAction::Stop));
                                } else if w.with(self.frame, |frame| {
                                    matches!(frame.snapshot, Some(TerminalSnapshot::Live(_)))
                                }) {
                                    w.set(self.control, ControlState::Connecting);
                                    w.set(self.action, Some(ControlAction::Acquire));
                                    w.focus(&terminal_input_id(self.id));
                                }
                            }),
                    )
                    .child(text(state.to_string()).foreground(ColorToken::LabelSecondary))
                    .child(show(
                        move |r| r.get(self.selected),
                        move |_| {
                            octara_kit::button("Copy")
                                .control_size(octara_kit::ControlSize::Small)
                                .test_id("terminal-copy-selection")
                                .on_tap(move |w| {
                                    self.copy(w);
                                })
                        },
                    ))
            },
        )
    }

    fn key(self, w: &mut WriteCx<'_>, event: &KeyEvent) -> bool {
        if event.modifiers == Modifiers::META {
            match event.key {
                Key::Char('a' | 'A') if w.with(self.frame, |frame| frame.screen().is_some()) => {
                    w.set_if_changed(self.selected, true);
                    return true;
                }
                Key::Char('c' | 'C') => return self.copy(w),
                _ => {}
            }
        }
        self.input(w, |modes| terminal_key(event, modes))
    }

    fn copy(self, w: &mut WriteCx<'_>) -> bool {
        if !w.get(self.selected) {
            return false;
        }
        let limit = w.with(self.style, |style| style.scrollback);
        if let Some(contents) = w.with(self.frame, |frame| frame.copy_text(limit)) {
            w.request_service(
                ServiceRequest::WriteClipboard {
                    items: vec![ClipboardItem::Text(contents)],
                },
                |_, _| {},
            );
        }
        true
    }

    fn input(
        self,
        w: &mut WriteCx<'_>,
        key: impl FnOnce(InputModes) -> Option<TerminalKey>,
    ) -> bool {
        if w.get(self.control) != ControlState::Active {
            return false;
        }
        let key = w.with(self.frame, |frame| match frame.snapshot.as_ref() {
            Some(TerminalSnapshot::Live(screen)) => key(screen.input_modes),
            _ => None,
        });
        let Some(key) = key else {
            return false;
        };
        let mut keys = match w.get(self.action) {
            Some(ControlAction::Input(keys)) => keys,
            None => Vec::new(),
            _ => return true,
        };
        keys.push(key);
        w.set_if_changed(self.selected, false);
        w.set(self.action, Some(ControlAction::Input(keys)));
        true
    }
}

fn terminal_key(event: &KeyEvent, modes: InputModes) -> Option<TerminalKey> {
    let modifiers = event.modifiers;
    if modifiers.contains(Modifiers::META) {
        return None;
    }
    let shift = modifiers.contains(Modifiers::SHIFT);
    let alt = modifiers.contains(Modifiers::ALT);
    let ctrl = modifiers.contains(Modifiers::CTRL);
    let modifier = 1 + u8::from(shift) + 2 * u8::from(alt) + 4 * u8::from(ctrl);
    let sequence = match event.key {
        Key::Enter if !alt => return Some(TerminalKey::Enter),
        Key::Escape if !alt => return Some(TerminalKey::Escape),
        Key::Backspace if !alt && !ctrl => return Some(TerminalKey::Backspace),
        Key::Enter => "\x1b\r".into(),
        Key::Escape => "\x1b\x1b".into(),
        Key::Backspace if alt && ctrl => "\x1b\x08".into(),
        Key::Backspace if ctrl => "\x08".into(),
        Key::Backspace => "\x1b\x7f".into(),
        Key::Tab if shift => "\x1b[Z".into(),
        Key::Tab if alt => "\x1b\t".into(),
        Key::Tab => "\t".into(),
        Key::Char(_) | Key::Space if ctrl => {
            let character = match event.key {
                Key::Char(character) => character,
                _ => ' ',
            };
            let control = match character.to_ascii_uppercase() {
                ' ' => 0,
                '?' => 127,
                c @ '@'..='_' => c as u8 & 0x1f,
                _ => return None,
            };
            if alt {
                format!("\x1b{}", char::from(control))
            } else {
                char::from(control).to_string()
            }
        }
        Key::Char(character) if !character.is_control() => character.to_string(),
        Key::Space => " ".into(),
        key => {
            let cursor = match key {
                Key::Up => 'A',
                Key::Down => 'B',
                Key::Right => 'C',
                Key::Left => 'D',
                Key::Home => 'H',
                Key::End => 'F',
                Key::F(number @ 1..=4) => char::from(b'P' + number - 1),
                _ => {
                    let code = match key {
                        Key::Delete => 3,
                        Key::PageUp => 5,
                        Key::PageDown => 6,
                        Key::F(number @ 5..=12) => {
                            [15, 17, 18, 19, 20, 21, 23, 24][usize::from(number - 5)]
                        }
                        _ => return None,
                    };
                    return Some(TerminalKey::Bytes(if modifier == 1 {
                        format!("\x1b[{code}~").into_bytes()
                    } else {
                        format!("\x1b[{code};{modifier}~").into_bytes()
                    }));
                }
            };
            if modifier != 1 {
                format!("\x1b[1;{modifier}{cursor}")
            } else if modes.application_cursor || matches!(key, Key::F(_)) {
                format!("\x1bO{cursor}")
            } else {
                format!("\x1b[{cursor}")
            }
        }
    };
    Some(TerminalKey::Bytes(sequence.into_bytes()))
}

fn paste_key(text: &str, modes: InputModes) -> Option<TerminalKey> {
    let text: String = text
        .replace("\r\n", "\n")
        .chars()
        .filter(|&character| !character.is_control() || matches!(character, '\t' | '\n' | '\r'))
        .map(|character| {
            if matches!(character, '\r' | '\n') {
                '\r'
            } else {
                character
            }
        })
        .collect();
    if text.is_empty() {
        return None;
    }
    Some(TerminalKey::Bytes(if modes.bracketed_paste {
        format!("\x1b[200~{text}\x1b[201~").into_bytes()
    } else {
        text.into_bytes()
    }))
}

impl std::fmt::Display for Presented {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.revision)
    }
}

fn terminal_input_id(id: u64) -> String {
    format!("native-terminal-input-{id}")
}

impl TerminalMount {
    pub(super) fn mount(&self, b: &mut BuildCx<'_>, pane: &octoii_client::rpc::PaneRef) -> El {
        let style = TerminalStyle::read(b);
        let id = self
            .next_id
            .get()
            .checked_add(1)
            .expect("terminal mount ID exhausted");
        self.next_id.set(id);
        let key = (b.window(), pane.block);
        let mounted = Mounted {
            id,
            owner: pane.owner,
            frame: b.signal(Presented::default()),
            selected: b.signal(false),
            earlier: b.signal(None),
            control: b.signal(ControlState::Observer),
            action: b.signal(None),
            style,
        };
        self.mounted.borrow_mut().insert(key, mounted);
        b.on_cleanup({
            let mounts = self.mounted.clone();
            move |_| {
                let mut mounts = mounts.borrow_mut();
                if mounts.get(&key).is_some_and(|current| current.id == id) {
                    mounts.remove(&key);
                }
            }
        });
        vstack()
            .test_id("native-terminal-block")
            .grow(1.)
            .basis(0)
            .min_height(0)
            .min_width(0)
            .child(mounted.controls())
            .child(mounted.scrollback(b))
            .child(
                vstack()
                    .test_id(terminal_input_id(id))
                    .label("Terminal input")
                    .focusable()
                    .grow(1.)
                    .basis(0)
                    .min_height(0)
                    .min_width(0)
                    .on_key(move |w, event| mounted.key(w, event))
                    .on_paste(move |w, event| {
                        let text = event.items.iter().find_map(|item| match item {
                            ClipboardItem::Text(text) => Some(text.as_str()),
                            _ => None,
                        });
                        mounted.input(w, |modes| paste_key(text?, modes))
                    })
                    .child(keyed(
                        move |r| r.get(mounted.frame),
                        move |_, view| {
                            view.snapshot.as_ref().map_or_else(vstack, |snapshot| {
                                snapshot.render(style, Some(mounted.selected))
                            })
                        },
                    )),
            )
    }

    pub(super) fn id(&self, window: WindowId, pane: &octoii_client::rpc::PaneRef) -> Option<u64> {
        self.for_pane(window, pane).map(|mounted| mounted.id)
    }

    fn for_pane(&self, window: WindowId, pane: &octoii_client::rpc::PaneRef) -> Option<Mounted> {
        self.mounted
            .borrow()
            .get(&(window, pane.block))
            .copied()
            .filter(|mounted| mounted.owner == pane.owner)
    }

    fn for_id(&self, window: WindowId, id: u64) -> Option<Mounted> {
        self.mounted
            .borrow()
            .iter()
            .find_map(|(&(owner_window, _), &mounted)| {
                (owner_window == window && mounted.id == id).then_some(mounted)
            })
    }

    pub(super) fn take_control_action(
        &self,
        app: &mut octara::App,
        window: WindowId,
        id: u64,
    ) -> Result<Option<ControlAction>, octara::AppError> {
        let Some(mounted) = self.for_id(window, id) else {
            return Ok(None);
        };
        app.update_window(window, |w| {
            let action = w.get(mounted.action);
            if action.is_some() {
                w.set(mounted.action, None);
            }
            action
        })
    }

    pub(super) fn control_state(
        &self,
        app: &mut octara::App,
        window: WindowId,
        id: u64,
        state: ControlState,
    ) -> Result<(), octara::AppError> {
        let Some(mounted) = self.for_id(window, id) else {
            return Ok(());
        };
        app.update_window(window, |w| {
            if matches!(state, ControlState::Observer | ControlState::Failed(_)) {
                w.set(mounted.action, None);
            }
            w.set_if_changed(mounted.control, state);
        })
    }

    pub(super) fn take_earlier(
        &self,
        app: &mut octara::App,
        window: WindowId,
        pane: &octoii_client::rpc::PaneRef,
    ) -> Result<Option<u64>, octara::AppError> {
        let Some(mounted) = self.for_pane(window, pane) else {
            return Ok(None);
        };
        app.update_window(window, |w| {
            let before = w.get(mounted.earlier);
            if before.is_some() {
                w.set(mounted.earlier, None);
            }
            let limit = w.with(mounted.style, |style| style.scrollback);
            before.filter(|&before| {
                w.with(mounted.frame, |frame| {
                    frame.next_page(limit) == Some(before)
                })
            })
        })
    }

    pub(super) fn earlier_page(
        &self,
        app: &mut octara::App,
        window: WindowId,
        pane: &octoii_client::rpc::PaneRef,
        before: u64,
        mut page: octoii_client::rpc::TerminalHistory,
    ) -> Result<(), octara::AppError> {
        let Some(mounted) = self.for_pane(window, pane) else {
            return Ok(());
        };
        app.update_window(window, |w| {
            let mut frame = w.get(mounted.frame);
            let limit = w.with(mounted.style, |style| style.scrollback);
            if frame.next_page(limit) != Some(before) {
                return;
            }
            if !page.lines.is_empty() && frame.screen().is_some_and(|screen| !screen.alt_screen) {
                w.set_if_changed(mounted.selected, false);
            }
            page.lines.append(&mut frame.backfill);
            let offset = page.lines.len().saturating_sub(MAX_SCROLLBACK);
            frame.backfill = page.lines.split_off(offset);
            frame.next_before = if offset == 0 { page.next_before } else { None };
            frame.revision = frame.revision.wrapping_add(1);
            w.set(mounted.frame, frame);
        })
    }

    pub(super) fn update(
        &self,
        app: &mut octara::App,
        window: WindowId,
        pane: &octoii_client::rpc::PaneRef,
        snapshot: TerminalSnapshot,
        history: Arc<[String]>,
        next_before: Option<u64>,
    ) -> Result<(), octara::AppError> {
        let Some(mounted) = self.for_pane(window, pane) else {
            return Ok(());
        };
        app.update_window(window, |w| {
            let old = w.get(mounted.frame);
            let next_before = if old.backfill.is_empty() {
                next_before
            } else {
                old.next_before
            };
            if old.snapshot.as_ref() != Some(&snapshot)
                || old.history != history
                || old.next_before != next_before
            {
                // Copy must refer to the rows the user selected. Cursor-only
                // updates can keep the selection because they leave those rows intact.
                if w.get(mounted.selected)
                    && !matches!((old.screen(), &snapshot), (Some(previous), TerminalSnapshot::Live(next))
                        if previous.alt_screen == next.alt_screen && previous.rows == next.rows
                            && (next.alt_screen || old.history == history))
                {
                    w.set(mounted.selected, false);
                }
                w.set(
                    mounted.frame,
                    Presented {
                        revision: old.revision.wrapping_add(1),
                        snapshot: Some(snapshot),
                        history,
                        next_before,
                        backfill: old.backfill,
                    },
                );
            }
        })
    }
}
