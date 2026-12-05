//! Native presentation and input for an authorized Stage terminal.

use std::{cell::Cell, error::Error, fmt, rc::Rc, sync::Arc};

use octara::prelude::{
    Align, BuildCx, Canvas, ClipboardItem, Color as UiColor, ColorToken, Distribute, El, Family,
    Key, KeyEvent, LineHeight, Modifiers, Overflow, Rect, Signal, Styled, WriteCx, bind, canvas,
    hstack, keyed, text, vstack,
};
use octoii_core::proc_kernel::{TerminalAttachment, TerminalFrame, TerminalKey};
use octoii_term::{
    PtySize,
    vt::{
        Color, CursorStyle, DisplayMetrics, InputModes, ScreenCell, ScreenCursor, ScrollbackPage,
        Vt, VtBackendError, VtBackendKind, VtRenderRow, VtRenderUpdate,
    },
};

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
            Vt::with_backend(size, VtBackendKind::Rust).map_err(TerminalStartError::Backend)?;
        vt.feed(&attachment.ansi);
        let update = vt
            .render_update()
            .map_err(TerminalStartError::Backend)?
            .ok_or(TerminalStartError::IncompleteCheckpoint)?;
        Ok(Self {
            fence: TerminalFence(Arc::new(())),
            live: Some(LiveTerminal {
                vt,
                screen: TerminalScreen::new(update),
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
    pub(super) fn view(&self) -> El {
        let pane = vstack().grow(1.0).basis(0).min_width(0).min_height(0);
        match self {
            Self::Live(screen) => {
                let size = screen.bounds();
                let background = ui_color(screen.metrics.background);
                let cell_width = f32::from(screen.metrics.cell_width_px);
                let cell_height = f32::from(screen.metrics.cell_height_px);
                let screen = screen.clone();
                pane.background(background)
                    .overflow_x(Overflow::Auto)
                    .overflow_y(Overflow::Auto)
                    .child(
                        canvas(move |_, canvas| screen.draw(canvas))
                            .width(size.w)
                            .height(size.h)
                            .shrink(0.0)
                            .font_family(Family::Mono)
                            // The macOS monospace faces advance approximately 0.60em.
                            .font_size(cell_width / 0.602)
                            .line_height(LineHeight::Len(cell_height.into())),
                    )
            }
            Self::NeedsRejoin => pane
                .align(Align::Center)
                .distribute(Distribute::Center)
                .child(text("Terminal needs to reconnect").foreground(ColorToken::LabelSecondary)),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct TerminalScreen {
    size: PtySize,
    rows: Arc<[Arc<VtRenderRow>]>,
    cursor: ScreenCursor,
    metrics: DisplayMetrics,
    input_modes: InputModes,
}

impl TerminalScreen {
    fn new(update: VtRenderUpdate) -> Self {
        Self {
            size: update.size,
            rows: update.rows.into_iter().map(Arc::new).collect(),
            cursor: update.cursor,
            metrics: update.display_metrics,
            input_modes: update.input_modes,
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
    }

    fn cell_rect(&self, row: u16, col: usize, columns: usize) -> Rect {
        let width = f32::from(self.metrics.cell_width_px);
        let height = f32::from(self.metrics.cell_height_px);
        Rect::new(
            width * col as f32,
            height * f32::from(row),
            width * columns as f32,
            height,
        )
    }

    fn bounds(&self) -> Rect {
        let mut bounds = self.cell_rect(0, 0, usize::from(self.size.cols));
        bounds.h *= f32::from(self.size.rows);
        bounds
    }

    fn draw(&self, canvas: &mut Canvas) {
        for row in self.rows.iter() {
            self.draw_row(canvas, row);
        }
        if self.cursor.visible {
            self.draw_cursor(canvas);
        }
    }

    fn draw_row(&self, canvas: &mut Canvas, row: &VtRenderRow) {
        let background = |cell: &ScreenCell| cell_colors(cell, self.metrics).1;
        let mut column = 0;
        for cells in row
            .cells
            .chunk_by(|left, right| background(left) == background(right))
        {
            let color = background(&cells[0]);
            if color != self.metrics.background {
                canvas.rect(
                    self.cell_rect(row.row, column, cells.len()),
                    ui_color(color),
                );
            }
            column += cells.len();
        }

        // ANSI cells own the grid. Shape ASCII runs together, and anchor each
        // other grapheme to its cell so fallback fonts cannot shift following text.
        let mut column = 0;
        for cells in row.cells.chunk_by(|left, right| {
            ascii_cell(left)
                && ascii_cell(right)
                && TextStyle::new(left, self.metrics) == TextStyle::new(right, self.metrics)
        }) {
            let first = &cells[0];
            if !first.wide_continuation {
                let columns = if first.wide { 2 } else { cells.len() };
                let rect = self.cell_rect(row.row, column, columns);
                draw_text(canvas, cells, rect, TextStyle::new(first, self.metrics));
            }
            column += cells.len();
        }
    }

    fn draw_cursor(&self, canvas: &mut Canvas) {
        let mut rect = self.cell_rect(self.cursor.row, usize::from(self.cursor.col), 1);
        let mut color = ui_color(self.metrics.cursor);
        match self.cursor.style {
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

#[derive(Clone, Copy, Eq, PartialEq)]
struct TextStyle {
    color: [u8; 3],
    bold: bool,
    underline: bool,
}

impl TextStyle {
    fn new(cell: &ScreenCell, metrics: DisplayMetrics) -> Self {
        let (mut color, background) = cell_colors(cell, metrics);
        if cell.dim {
            for (component, background) in color.iter_mut().zip(background) {
                *component = ((2 * u16::from(*component) + u16::from(background)) / 3) as u8;
            }
        }
        Self {
            color,
            bold: cell.bold,
            underline: cell.underline,
        }
    }
}

fn draw_text(canvas: &mut Canvas, cells: &[ScreenCell], rect: Rect, style: TextStyle) {
    let color = ui_color(style.color);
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
                .color(color)
                .weight(if style.bold { 700 } else { 400 });
        });
    }
    if style.underline {
        canvas.rect(Rect::new(rect.x, rect.bottom() - 2.0, rect.w, 1.0), color);
    }
}

fn cell_colors(cell: &ScreenCell, metrics: DisplayMetrics) -> ([u8; 3], [u8; 3]) {
    let foreground = resolve_color(cell.foreground, metrics.foreground);
    let background = resolve_color(cell.background, metrics.background);
    if cell.inverse {
        (background, foreground)
    } else {
        (foreground, background)
    }
}

fn resolve_color(color: Color, default: [u8; 3]) -> [u8; 3] {
    const ANSI: [u32; 16] = [
        0x000000, 0x800000, 0x008000, 0x808000, 0x000080, 0x800080, 0x008080, 0xc0c0c0, 0x808080,
        0xff0000, 0x00ff00, 0xffff00, 0x0000ff, 0xff00ff, 0x00ffff, 0xffffff,
    ];
    const CUBE: [u8; 6] = [0, 95, 135, 175, 215, 255];
    match color {
        Color::Default => default,
        Color::Rgb(red, green, blue) => [red, green, blue],
        Color::Idx(index @ 0..=15) => {
            let [_, red, green, blue] = ANSI[usize::from(index)].to_be_bytes();
            [red, green, blue]
        }
        Color::Idx(index @ 16..=231) => {
            let index = usize::from(index - 16);
            [CUBE[index / 36], CUBE[index / 6 % 6], CUBE[index % 6]]
        }
        Color::Idx(index) => [8 + (index - 232) * 10; 3],
    }
}

fn ui_color([red, green, blue]: [u8; 3]) -> UiColor {
    UiColor::from_rgb8(red, green, blue)
}

#[cfg(test)]
mod tests {
    use octara::prelude::CanvasOp;
    use octoii_core::proc_kernel::{ProcId, ProcInstance, PtySize as ProcessSize, ViewerId};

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

    fn screen(terminal: &TerminalPresentation) -> TerminalScreen {
        let TerminalSnapshot::Live(screen) = terminal.snapshot() else {
            panic!("expected live screen")
        };
        screen
    }

    #[test]
    fn seeds_checkpoint_and_applies_only_contiguous_filtered_frames() {
        let mut authority =
            Vt::with_backend(PtySize { cols: 12, rows: 2 }, VtBackendKind::Rust).unwrap();
        authority.feed(b"seed\x1b[2;3H\x1b[31m\x1b[4 qX");
        let checkpoint = authority.snapshot().unwrap();
        let mut terminal = TerminalPresentation::start(&attachment(checkpoint.ansi, 910)).unwrap();
        let initial = screen(&terminal);
        assert_eq!(initial.rows[0].cells[0].text, "s");
        assert_eq!(initial.rows[1].cells[2].text, "X");
        assert_eq!(initial.rows[1].cells[2].foreground, Color::Idx(1));
        assert_eq!(initial.cursor.style, CursorStyle::SteadyUnderline);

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
        let _ = terminal.snapshot().view();
    }

    #[test]
    fn holds_synchronized_updates_and_restores_primary_after_alternate_screen() {
        let mut terminal =
            TerminalPresentation::start(&attachment(b"primary".to_vec(), 0)).unwrap();
        let fence = terminal.fence();
        let initial = screen(&terminal);
        let begin = b"\x1b[?2026h\x1b[?1049hALT";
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
        let mut canvas = Canvas::new(96.0, 32.0);
        screen.draw(&mut canvas);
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
        let color = Some(ui_color([10, 20, 30]).into());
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
            matches!(canvas.ops().last(), Some(CanvasOp::Path { fill, .. }) if *fill == ui_color(screen.metrics.cursor).into())
        );
    }

    #[test]
    fn input_requires_explicit_control_and_focused_terminal() {
        use octara::Input;
        use octara::model::input::{HostReply, InteractionEvent, PasteEvent};
        use octara::prelude::{AppDefinition, SemanticAction, WindowDefinition, WindowOptions};
        use octara_inspect::{AgentAction, AgentCommand, AgentRequest, HeadlessDriver};

        let pane: octoii_client::ui_os::PaneRef = serde_json::from_value(serde_json::json!({
            "block": {"session_id": vec![1; 16], "id": vec![2; 16]},
            "kind": {"terminal": vec![1; 16]},
            "owner": {"proc_id": vec![1; 16], "instance_gen": 1},
            "source_cursor": {"volume": vec![1; 16], "epoch": 1, "seq": 1, "key_epoch": 0, "head_hash": vec![0; 32]},
            "recorded": null,
        })).unwrap();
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
        let presentation =
            TerminalPresentation::start(&attachment(b"\x1b[?1h\x1b[?2004hready".to_vec(), 0))
                .unwrap();
        mount
            .update(
                driver.app_mut(),
                window,
                &pane,
                presentation.snapshot(),
                Arc::from([]),
                None,
            )
            .unwrap();
        let focus = |driver: &mut HeadlessDriver, id| {
            driver
                .app_mut()
                .update_window(window, |w| w.focus(id))
                .unwrap();
        };
        let key = |driver: &mut HeadlessDriver, key| {
            driver
                .dispatch(
                    window,
                    Input::Interaction(InteractionEvent::Key(KeyEvent::new(
                        key,
                        Modifiers::empty(),
                    ))),
                )
                .unwrap()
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

        focus(&mut driver, "native-terminal-input");
        assert!(!key(&mut driver, Key::Char('x')).handled);
        assert!(take(&mut driver).is_none());
        focus(&mut driver, "outside");
        press(&mut driver, "terminal-take-control");
        assert!(matches!(take(&mut driver), Some(ControlAction::Acquire)));
        assert!(!key(&mut driver, Key::Char('x')).handled);
        mount
            .control_state(driver.app_mut(), window, id, ControlState::Active)
            .unwrap();
        assert!(key(&mut driver, Key::Up).handled);
        assert!(matches!(take(&mut driver), Some(ControlAction::Input(keys))
            if keys == vec![TerminalKey::Bytes(b"\x1bOA".to_vec())]));
        assert!(paste(&mut driver).handled);
        assert!(matches!(take(&mut driver), Some(ControlAction::Input(keys))
            if keys == vec![TerminalKey::Bytes("\x1b[200~α\rβ\x1b[201~".as_bytes().to_vec())]));
        focus(&mut driver, "outside");
        assert!(!key(&mut driver, Key::Char('x')).handled);
        assert!(!paste(&mut driver).handled);
        assert!(take(&mut driver).is_none());
        press(&mut driver, "terminal-stop-control");
        assert!(matches!(take(&mut driver), Some(ControlAction::Stop)));
        focus(&mut driver, "native-terminal-input");
        assert!(!key(&mut driver, Key::Char('x')).handled);
        assert!(take(&mut driver).is_none());
    }
}

#[derive(Clone, Default)]
pub(super) struct TerminalMount {
    mounted: Rc<Cell<Option<Mounted>>>,
    next_id: Rc<Cell<u64>>,
}

#[derive(Clone, Copy)]
struct Mounted {
    id: u64,
    window: octara::runtime::WindowId,
    block: octoii_core::proc_kernel::BlockRef,
    owner: octoii_core::proc_kernel::ProcInstance,
    frame: Signal<Presented>,
    earlier: Signal<Option<u64>>,
    control: Signal<ControlState>,
    action: Signal<Option<ControlAction>>,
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

impl Mounted {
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
                                    w.focus("native-terminal-input");
                                }
                            }),
                    )
                    .child(text(state.to_string()).foreground(ColorToken::LabelSecondary))
            },
        )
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

impl TerminalMount {
    pub(super) fn mount(&self, b: &mut BuildCx<'_>, pane: &octoii_client::ui_os::PaneRef) -> El {
        let id = self.next_id.get().wrapping_add(1);
        self.next_id.set(id);
        let mounted = Mounted {
            id,
            window: b.window(),
            block: pane.block,
            owner: pane.owner,
            frame: b.signal(Presented::default()),
            earlier: b.signal(None),
            control: b.signal(ControlState::Observer),
            action: b.signal(None),
        };
        self.mounted.set(Some(mounted));
        b.on_cleanup({
            let mount = self.clone();
            move |_| {
                if mount
                    .mounted
                    .get()
                    .is_some_and(|current| current.frame == mounted.frame)
                {
                    mount.mounted.set(None);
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
            .child(keyed(
                move |r| r.get(mounted.frame),
                move |_, view| {
                    view.snapshot.as_ref().map_or_else(
                        || vstack().child(text("Connecting to terminal…")),
                        |_| {
                            let mut panel = vstack().min_height(0.).min_width(0.);
                            if let Some(before) = view.next_before {
                                panel = panel.child(
                                    octara_kit::button("Earlier output")
                                        .control_size(octara_kit::ControlSize::Small)
                                        .test_id("terminal-earlier-output")
                                        .on_tap(move |w| w.set(mounted.earlier, Some(before))),
                                );
                            }
                            if !view.history.is_empty() || !view.backfill.is_empty() {
                                let history = view
                                    .backfill
                                    .iter()
                                    .chain(view.history.iter())
                                    .map(String::as_str)
                                    .collect::<Vec<_>>()
                                    .join("\n");
                                panel = panel.child(
                                    vstack()
                                        .max_height(160)
                                        .overflow_y(Overflow::Auto)
                                        .selectable(true)
                                        .child(text(history).font_family(Family::Mono)),
                                );
                            }
                            panel
                        },
                    )
                },
            ))
            .child(
                vstack()
                    .test_id("native-terminal-input")
                    .label("Terminal input")
                    .focusable()
                    .grow(1.)
                    .basis(0)
                    .min_height(0)
                    .min_width(0)
                    .on_key(move |w, event| mounted.input(w, |modes| terminal_key(event, modes)))
                    .on_paste(move |w, event| {
                        let text = event.items.iter().find_map(|item| match item {
                            ClipboardItem::Text(text) => Some(text.as_str()),
                            _ => None,
                        });
                        mounted.input(w, |modes| paste_key(text?, modes))
                    })
                    .child(keyed(
                        move |r| r.get(mounted.frame),
                        |_, view| {
                            view.snapshot
                                .as_ref()
                                .map_or_else(vstack, TerminalSnapshot::view)
                        },
                    )),
            )
    }

    pub(super) fn id(
        &self,
        window: octara::runtime::WindowId,
        pane: &octoii_client::ui_os::PaneRef,
    ) -> Option<u64> {
        self.mounted
            .get()
            .filter(|mounted| {
                mounted.window == window
                    && mounted.block == pane.block
                    && mounted.owner == pane.owner
            })
            .map(|mounted| mounted.id)
    }

    pub(super) fn take_control_action(
        &self,
        app: &mut octara::App,
        window: octara::runtime::WindowId,
        id: u64,
    ) -> Result<Option<ControlAction>, octara::AppError> {
        let Some(mounted) = self
            .mounted
            .get()
            .filter(|mounted| mounted.window == window && mounted.id == id)
        else {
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
        window: octara::runtime::WindowId,
        id: u64,
        state: ControlState,
    ) -> Result<(), octara::AppError> {
        let Some(mounted) = self
            .mounted
            .get()
            .filter(|mounted| mounted.window == window && mounted.id == id)
        else {
            return Ok(());
        };
        app.update_window(window, |w| {
            w.set_if_changed(mounted.control, state);
        })
    }

    pub(super) fn take_earlier(
        &self,
        app: &mut octara::App,
        window: octara::runtime::WindowId,
        pane: &octoii_client::ui_os::PaneRef,
    ) -> Result<Option<u64>, octara::AppError> {
        let Some(mounted) = self.mounted.get().filter(|mounted| {
            mounted.window == window && mounted.block == pane.block && mounted.owner == pane.owner
        }) else {
            return Ok(None);
        };
        app.update_window(window, |w| {
            let before = w.get(mounted.earlier);
            if before.is_some() {
                w.set(mounted.earlier, None);
            }
            before
        })
    }

    pub(super) fn earlier_page(
        &self,
        app: &mut octara::App,
        window: octara::runtime::WindowId,
        pane: &octoii_client::ui_os::PaneRef,
        before: u64,
        mut page: octoii_client::ui_os::TerminalHistory,
    ) -> Result<(), octara::AppError> {
        let Some(mounted) = self.mounted.get().filter(|mounted| {
            mounted.window == window && mounted.block == pane.block && mounted.owner == pane.owner
        }) else {
            return Ok(());
        };
        app.update_window(window, |w| {
            let mut frame = w.get(mounted.frame);
            if frame.next_before != Some(before) {
                return;
            }
            page.lines.append(&mut frame.backfill);
            let offset = page.lines.len().saturating_sub(4096);
            frame.backfill = page.lines.split_off(offset);
            frame.next_before = if offset == 0 { page.next_before } else { None };
            frame.revision = frame.revision.wrapping_add(1);
            w.set(mounted.frame, frame);
        })
    }

    pub(super) fn update(
        &self,
        app: &mut octara::App,
        window: octara::runtime::WindowId,
        pane: &octoii_client::ui_os::PaneRef,
        snapshot: TerminalSnapshot,
        history: Arc<[String]>,
        next_before: Option<u64>,
    ) -> Result<(), octara::AppError> {
        let Some(mounted) = self.mounted.get().filter(|mounted| {
            mounted.window == window && mounted.block == pane.block && mounted.owner == pane.owner
        }) else {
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
