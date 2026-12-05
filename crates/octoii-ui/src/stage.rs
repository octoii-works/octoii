//! Window-local Stage and citation state. The display host handles transport and captures.

use std::{cell::Cell, rc::Rc, sync::Arc};

use octara::{App as OctaraApp, AppError, prelude::*, tree::NodeId};
use octara_kit::{ControlSize, button, text_field};
use octoii_client::ui_os::{
    AnchoredDraft, BlockPlacement, CiteRange, ControlledBlock, DisplayCommand, DisplayMode,
    DisplayReply, DisplayStatus, PaneRef, SessionId, UiError,
};
use octoii_core::proc_kernel::{BlockKind, BlockRef};

const PANE: &str = "stage-artifact-pane";
const REGION: &str = "stage-artifact-region";
const CONTENT: &str = "stage-artifact-text";

#[derive(Clone, PartialEq)]
struct State {
    mode: DisplayMode,
    follow: bool,
    follow_scope: Option<SessionId>,
    blocks: [Option<Arc<ControlledBlock>>; 4],
    focused: Option<BlockRef>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            mode: DisplayMode::Full,
            follow: false,
            follow_scope: None,
            blocks: Default::default(),
            focused: None,
        }
    }
}

impl State {
    fn visible(&self) -> impl Iterator<Item = &Arc<ControlledBlock>> {
        self.blocks
            .iter()
            .flatten()
            .filter(|_| self.mode == DisplayMode::Stage)
    }

    fn check_scope(&self, scope: Option<SessionId>) -> Result<(), UiError> {
        if let Some(scope) = scope
            && self
                .blocks
                .iter()
                .flatten()
                .any(|block| block.pane.block.session_id != scope)
        {
            return Err(UiError::Unauthorized);
        }
        Ok(())
    }

    fn put(&mut self, block: ControlledBlock, place: BlockPlacement, focus: bool) {
        let index = slot(place);
        let id = block.pane.block;
        let terminal = matches!(block.pane.kind, BlockKind::Terminal(_));
        if self.blocks[index].as_deref() != Some(&block) {
            for mounted in &mut self.blocks {
                if mounted.as_ref().is_some_and(|current| {
                    current.pane.block == id
                        || (terminal && matches!(current.pane.kind, BlockKind::Terminal(_)))
                }) {
                    *mounted = None;
                }
            }
            self.blocks[index] = Some(Arc::new(block));
        }
        if focus
            || !self
                .blocks
                .iter()
                .flatten()
                .any(|block| Some(block.pane.block) == self.focused)
        {
            self.focused = Some(id);
        }
    }

    fn status(&self) -> DisplayStatus {
        let panes: Vec<_> = self.visible().map(|block| block.pane.clone()).collect();
        let pane = panes
            .iter()
            .find(|pane| Some(pane.block) == self.focused)
            .or_else(|| panes.first())
            .cloned();
        DisplayStatus {
            mode: self.mode,
            follow: self.follow,
            pane,
            panes,
        }
    }
}

const fn slot(place: BlockPlacement) -> usize {
    match place {
        BlockPlacement::Replace => 0,
        BlockPlacement::Right => 1,
        BlockPlacement::Down => 2,
        BlockPlacement::Peek => 3,
    }
}

fn pane_test_id(prefix: &str, pane: &PaneRef) -> String {
    format!("{prefix}-{}", pane.block)
}

#[derive(Clone, PartialEq)]
struct Selection {
    pane: PaneRef,
    range: CiteRange,
    position: Point,
}

#[derive(Clone, Copy)]
struct Stage {
    state: Signal<State>,
    selection: Signal<Option<Selection>>,
    draft: Signal<Option<Arc<AnchoredDraft>>>,
    comment: Signal<String>,
    submission: Signal<Submission>,
}

#[derive(Clone, Default, PartialEq)]
enum Submission {
    #[default]
    Idle,
    Queued,
    Sending,
    Failed(String),
}

impl Submission {
    fn busy(&self) -> bool {
        matches!(self, Self::Queued | Self::Sending)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct StageView(Stage);

/// Main-thread binding shared by the native host and the mounted Stage root.
#[derive(Clone, Default)]
pub struct DisplayMount {
    stage: Rc<Cell<Option<(WindowId, Stage)>>>,
    pub(crate) workbench: crate::workbench::WorkbenchMount,
    terminal: Option<Rc<TerminalRenderer>>,
}

type TerminalRenderer = dyn for<'a> Fn(&mut BuildCx<'a>, &PaneRef) -> El;

impl DisplayMount {
    pub fn with_terminal(
        mut self,
        renderer: impl for<'a> Fn(&mut BuildCx<'a>, &PaneRef) -> El + 'static,
    ) -> Self {
        self.terminal = Some(Rc::new(renderer));
        self
    }
    fn stage(&self, window: WindowId) -> Option<Stage> {
        self.stage
            .get()
            .filter(|(mounted, _)| *mounted == window)
            .map(|(_, stage)| stage)
    }
}

impl StageView {
    pub(crate) fn bind(b: &mut BuildCx<'_>, display: DisplayMount) -> Self {
        let stage = Stage {
            state: b.signal(State::default()),
            selection: b.signal(None),
            draft: b.signal(None),
            comment: b.signal(String::new()),
            submission: b.signal(Submission::Idle),
        };
        let window = b.window();
        display.stage.set(Some((window, stage)));
        b.on_cleanup(move |_| {
            if display
                .stage(window)
                .is_some_and(|active| active.state == stage.state)
            {
                display.stage.set(None);
            }
        });
        Self(stage)
    }

    pub(crate) fn open(self, w: &mut WriteCx<'_>) {
        let mut state = w.get(self.0.state);
        state.mode = DisplayMode::Stage;
        w.set_if_changed(self.0.state, state);
    }

    pub(crate) fn visible(self, r: &mut ReadCx<'_>) -> bool {
        r.with(self.0.state, |state| state.mode == DisplayMode::Stage)
    }

    pub(crate) fn view(
        self,
        display: DisplayMount,
        workbench: crate::workbench::Workbench,
    ) -> View {
        let stage = self.0;
        show(
            move |r| self.visible(r),
            move |_| {
                vstack()
                    .test_id("stage-workspace")
                    .relative()
                    .fill()
                    .min_height(0)
                    .min_width(0)
                    .background(ColorToken::Canvas)
                    .child(
                        hstack()
                            .height(40.0)
                            .padding(Edges::horizontal(16))
                            .spacing(8)
                            .align(Align::Center)
                            .child(
                                button("Workbench")
                                    .control_size(ControlSize::Small)
                                    .ghost()
                                    .test_id("stage-exit")
                                    .on_tap(move |w| {
                                        let mut state = w.get(stage.state);
                                        state.mode = DisplayMode::Full;
                                        w.set_if_changed(stage.state, state);
                                        w.set_if_changed(stage.selection, None);
                                    }),
                            )
                            .child(spacer())
                            .child(show(
                                move |r| r.with(stage.state, |state| state.follow),
                                |_| {
                                    text("Following terminal")
                                        .font(Font::Caption)
                                        .foreground(ColorToken::LabelTertiary)
                                },
                            )),
                    )
                    .child(
                        vstack()
                            .relative()
                            .grow(1.)
                            .min_height(0)
                            .min_width(0)
                            .child(
                                hstack()
                                    .grow(1.)
                                    .basis(0)
                                    .min_height(0)
                                    .min_width(0)
                                    .child(block_view(
                                        stage,
                                        BlockPlacement::Replace,
                                        display.terminal.clone(),
                                        workbench,
                                    ))
                                    .child(block_view(
                                        stage,
                                        BlockPlacement::Right,
                                        display.terminal.clone(),
                                        workbench,
                                    )),
                            )
                            .child(block_view(
                                stage,
                                BlockPlacement::Down,
                                display.terminal.clone(),
                                workbench,
                            ))
                            .child(block_view(
                                stage,
                                BlockPlacement::Peek,
                                display.terminal.clone(),
                                workbench,
                            )),
                    )
                    .child(stage.toolbar())
                    .child(stage.draft_view())
            },
        )
    }
}

fn block_view(
    stage: Stage,
    place: BlockPlacement,
    terminal: Option<Rc<TerminalRenderer>>,
    workbench: crate::workbench::Workbench,
) -> View {
    let index = slot(place);
    keyed(
        move |r| ArtifactView(r.with(stage.state, |state| state.blocks[index].clone())),
        move |b, entry| -> View {
            let Some(block) = &entry.0 else {
                return if index == 0 {
                    vstack()
                        .grow(1.)
                        .distribute(Distribute::Center)
                        .align(Align::Center)
                        .child(text("Open a Session block").foreground(ColorToken::LabelTertiary))
                        .into()
                } else {
                    vstack().height(0.).width(0.).into()
                };
            };
            let pane = block.pane.clone();
            let mut frame = vstack()
                .test_id(pane_test_id("stage-block", &pane))
                .clipped()
                .grow(1.)
                .basis(0)
                .min_height(0)
                .min_width(0)
                .background(ColorToken::Canvas);
            if place == BlockPlacement::Peek {
                frame = frame
                    .absolute()
                    .style_with(|_, style| style.left(fraction(0.4)).top(12.))
                    .width(fraction(0.58))
                    .height(fraction(0.68))
                    .background(ColorToken::Elevated);
            }
            frame
                .child(
                    hstack()
                        .height(36.)
                        .padding(Edges::horizontal(16))
                        .align(Align::Center)
                        .child(text(block.title.clone()).font(Font::Headline))
                        .child(spacer())
                        .child(
                            button("Close")
                                .ghost()
                                .control_size(ControlSize::Small)
                                .test_id(pane_test_id("stage-close", &pane))
                                .on_tap(move |w| {
                                    let mut state = w.get(stage.state);
                                    if state.blocks[index]
                                        .as_ref()
                                        .is_some_and(|block| block.pane == pane)
                                    {
                                        state.blocks[index] = None;
                                        w.set(stage.state, state);
                                        w.set_if_changed(stage.selection, None);
                                    }
                                }),
                        ),
                )
                .child(block_content(b, block, terminal.as_ref(), workbench))
                .into()
        },
    )
}

fn block_content(
    b: &mut BuildCx<'_>,
    block: &ControlledBlock,
    terminal: Option<&Rc<TerminalRenderer>>,
    workbench: crate::workbench::Workbench,
) -> View {
    match block.pane.kind {
        BlockKind::Terminal(_) => terminal
            .map_or_else(
                || vstack().child(text("Terminal display is unavailable")),
                |render| render(b, &block.pane),
            )
            .into(),
        BlockKind::Transcript(_) => workbench.transcript_block(b, &block.pane).into(),
        BlockKind::Scene(_) => crate::display_scene::render(block),
        BlockKind::Browser(_) => vstack()
            .grow(1.)
            .basis(0)
            .min_height(0)
            .clipped()
            .overflow_y(Overflow::Scroll)
            .padding(Edges::xy(16, 12))
            .child(text(block.text.clone().unwrap_or_default()).text_wrap(TextWrap::Words))
            .into(),
        _ => vstack()
            .test_id(pane_test_id(PANE, &block.pane))
            .grow(1.)
            .basis(0)
            .min_height(0)
            .min_width(0)
            .background(ColorToken::Canvas)
            .child(
                vstack()
                    .test_id(pane_test_id(REGION, &block.pane))
                    .grow(1.)
                    .basis(0)
                    .min_height(0)
                    .min_width(0)
                    .overflow_y(Overflow::Scroll)
                    .selectable(true)
                    .child(
                        text(block.text.clone().unwrap_or_default())
                            .test_id(pane_test_id(CONTENT, &block.pane))
                            .text_wrap(TextWrap::Words)
                            .width(fraction(1.0))
                            .padding(Edges::horizontal(16))
                            .padding(Edges::bottom(16)),
                    ),
            )
            .into(),
    }
}

struct ArtifactView(Option<Arc<ControlledBlock>>);

impl PartialEq for ArtifactView {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        }
    }
}

impl std::fmt::Display for ArtifactView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Some(artifact) => write!(f, "{}", artifact.pane.block),
            None => f.write_str("no artifact"),
        }
    }
}

impl Stage {
    fn toolbar(self) -> View {
        show(
            move |r| r.with(self.selection, Option::is_some),
            move |_| {
                vstack()
                    .absolute()
                    .shape(Shape::Capsule)
                    .material(Material::GlassRegular)
                    .test_id("stage-selection-toolbar")
                    .style_with(move |r, style| {
                        let position = r
                            .with(self.selection, |selection| {
                                selection.as_ref().map(|value| value.position)
                            })
                            .unwrap_or_default();
                        style.left(position.x).top(position.y)
                    })
                    .child(
                        hstack()
                            .height(28.)
                            .padding(Edges::horizontal(4))
                            .spacing(4)
                            .align(Align::Center)
                            .child(
                                button("Cite")
                                    .control_size(ControlSize::Small)
                                    .ghost()
                                    .test_id("stage-cite-selection")
                                    .on_tap(move |w| {
                                        if w.with(self.submission, Submission::busy) {
                                            return;
                                        }
                                        if let Some(draft) = self.selected_draft(w) {
                                            w.set(self.draft, Some(Arc::new(draft)));
                                            w.set(self.comment, String::new());
                                            w.set(self.submission, Submission::Idle);
                                            w.set(self.selection, None);
                                        }
                                    })
                                    .padding(Edges::horizontal(8))
                                    .font(Font::Caption)
                                    .preserve_focus_on_press(),
                            )
                            .child(
                                button("Copy")
                                    .control_size(ControlSize::Small)
                                    .ghost()
                                    .test_id("stage-copy-selection")
                                    .on_tap(move |w| {
                                        if let Some(draft) = self.selected_draft(w) {
                                            w.request_service(
                                                ServiceRequest::WriteClipboard {
                                                    items: vec![ClipboardItem::Text(draft.excerpt)],
                                                },
                                                |_, _| {},
                                            );
                                            w.set(self.selection, None);
                                        }
                                    })
                                    .padding(Edges::horizontal(8))
                                    .font(Font::Caption)
                                    .preserve_focus_on_press(),
                            ),
                    )
            },
        )
    }

    fn selected_draft(self, w: &mut WriteCx<'_>) -> Option<AnchoredDraft> {
        let selection = w.get(self.selection)?;
        w.with(self.state, |state| {
            let artifact = state
                .visible()
                .find(|artifact| artifact.pane == selection.pane)?;
            AnchoredDraft::cite(artifact, selection.range)
        })
    }

    fn draft_view(self) -> View {
        show(
            move |r| r.with(self.draft, Option::is_some),
            move |_| {
                vstack()
                    .test_id("stage-draft")
                    .padding(Edges::horizontal(16))
                    .padding(Edges::vertical(12))
                    .spacing(8)
                    .background(ColorToken::Elevated)
                    .child(
                        hstack()
                            .spacing(12)
                            .align(Align::Center)
                            .child(
                                vstack()
                                    .grow(1.)
                                    .min_width(0)
                                    .spacing(4)
                                    .child(
                                        text(move |r: &mut ReadCx<'_>| {
                                            r.with(self.draft, |draft| {
                                                draft
                                                    .as_ref()
                                                    .map(|draft| {
                                                        format!("Citation for {}", draft.pane.block)
                                                    })
                                                    .unwrap_or_default()
                                            })
                                        })
                                        .font(Font::Caption)
                                        .foreground(ColorToken::LabelTertiary),
                                    )
                                    .child(
                                        text(move |r: &mut ReadCx<'_>| {
                                            r.with(self.draft, |draft| {
                                                draft
                                                    .as_ref()
                                                    .map(|draft| draft.excerpt.clone())
                                                    .unwrap_or_default()
                                            })
                                        })
                                        .text_overflow(TextOverflow::Ellipsis),
                                    ),
                            )
                            .child(
                                button("Dismiss")
                                    .control_size(ControlSize::Small)
                                    .ghost()
                                    .test_id("stage-dismiss-draft")
                                    .disabled(move |r: &mut ReadCx<'_>| {
                                        r.with(self.submission, Submission::busy)
                                    })
                                    .on_tap(move |w| {
                                        w.set(self.draft, None);
                                        w.set(self.submission, Submission::Idle);
                                    }),
                            )
                            .child(
                                button("Send")
                                    .control_size(ControlSize::Small)
                                    .test_id("stage-send-draft")
                                    .disabled(move |r: &mut ReadCx<'_>| {
                                        r.with(self.submission, Submission::busy)
                                    })
                                    .on_tap(move |w| {
                                        if !w.with(self.submission, Submission::busy) {
                                            if let Some(draft) = w.get(self.draft) {
                                                let mut submitted = draft.as_ref().clone();
                                                submitted.comment = w.get(self.comment);
                                                w.set(self.draft, Some(Arc::new(submitted)));
                                            }
                                            w.set(self.submission, Submission::Queued);
                                        }
                                    }),
                            ),
                    )
                    .child(
                        text_field(self.comment.into())
                            .label("Comment")
                            .placeholder("Add a comment")
                            .test_id("stage-draft-comment")
                            .disabled(move |r: &mut ReadCx<'_>| {
                                r.with(self.submission, Submission::busy)
                            }),
                    )
                    .child(show(
                        move |r| {
                            r.with(self.submission, |state| {
                                matches!(state, Submission::Failed(_))
                            })
                        },
                        move |_| {
                            text(move |r: &mut ReadCx<'_>| {
                                r.with(self.submission, |state| match state {
                                    Submission::Failed(error) => error.clone(),
                                    _ => String::new(),
                                })
                            })
                            .test_id("stage-draft-error")
                            .font(Font::Caption)
                            .text_wrap(TextWrap::Words)
                            .foreground(ColorToken::Label)
                        },
                    ))
            },
        )
    }
}

fn host_error(error: AppError) -> UiError {
    UiError::Host {
        message: error.to_string(),
    }
}

/// The local layout changes available to approved native shortcuts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LayoutShortcut {
    ClosePeek,
    ShowWorkbench,
}

pub fn apply_layout_shortcut(
    display: &DisplayMount,
    w: &mut WriteCx<'_>,
    window: WindowId,
    action: LayoutShortcut,
) {
    if display
        .workbench
        .get(window)
        .is_some_and(|workbench| workbench.has_security_surface(w))
    {
        return;
    }
    let Some(stage) = display.stage(window) else {
        return;
    };
    let mut state = w.get(stage.state);
    match action {
        LayoutShortcut::ClosePeek => state.blocks[slot(BlockPlacement::Peek)] = None,
        LayoutShortcut::ShowWorkbench => state.mode = DisplayMode::Full,
    }
    w.set_if_changed(stage.state, state);
    w.set_if_changed(stage.selection, None);
}

/// Applies an authorized display command and returns whether it requests native focus.
pub fn display_command(
    display: &DisplayMount,
    app: &mut OctaraApp,
    window: WindowId,
    command: DisplayCommand,
) -> Result<(DisplayReply, bool), UiError> {
    let stage = display.stage(window).ok_or(UiError::DisplayUnavailable)?;
    app.update_window(window, |w| {
        let mut state = w.get(stage.state);
        let activate = match command {
            DisplayCommand::Status => {
                return Ok((DisplayReply::Status(Box::new(state.status())), false));
            }
            DisplayCommand::Open {
                block,
                place,
                focus,
                scope,
            } => {
                let pane = block.pane.clone();
                state.put(block, place, focus);
                if state.mode == DisplayMode::Full {
                    state.check_scope(scope)?;
                }
                if matches!(pane.kind, BlockKind::Transcript(_))
                    && let Some(workbench) = display.workbench.get(window)
                {
                    workbench.select_block(w, &pane);
                }
                state.mode = DisplayMode::Stage;
                focus
            }
            DisplayCommand::Focus { pane } => {
                if !state.visible().any(|block| block.pane == pane) {
                    return Err(UiError::PaneChanged);
                }
                state.focused = Some(pane.block);
                if matches!(pane.kind, BlockKind::Transcript(_))
                    && let Some(workbench) = display.workbench.get(window)
                {
                    workbench.select_block(w, &pane);
                }
                true
            }
            DisplayCommand::ToggleStage { scope, focus } => {
                state.check_scope(scope)?;
                if state.follow
                    && let Some(session) = scope
                {
                    state.follow_scope = Some(session);
                }
                state.mode = if state.mode == DisplayMode::Stage {
                    DisplayMode::Full
                } else {
                    DisplayMode::Stage
                };
                focus
            }
            DisplayCommand::StageFollow {
                enabled,
                scope,
                focus,
            } => {
                state.check_scope(scope)?;
                state.follow = enabled;
                state.follow_scope = if enabled { scope } else { None };
                focus
            }
            DisplayCommand::FollowBlock(artifact) => {
                if !state.follow
                    || state
                        .follow_scope
                        .is_some_and(|scope| scope != artifact.pane.block.session_id)
                    || state.visible().any(|block| {
                        block.pane.block == artifact.pane.block
                            && block.pane.owner == artifact.pane.owner
                    })
                {
                    return Ok((DisplayReply::Ack, false));
                }
                state.put(artifact, BlockPlacement::Replace, false);
                false
            }
            DisplayCommand::Capture { .. } => {
                return Err(UiError::CaptureUnavailable);
            }
        };
        w.set_if_changed(stage.state, state);
        w.set_if_changed(stage.selection, None);
        if activate {
            w.focus_window(window);
        }
        Ok((DisplayReply::Ack, activate))
    })
    .map_err(host_error)?
}

pub fn transcript_sessions(
    display: &DisplayMount,
    app: &mut OctaraApp,
    window: WindowId,
) -> Result<std::collections::BTreeSet<SessionId>, AppError> {
    let Some(stage) = display.stage(window) else {
        return Ok(Default::default());
    };
    app.update_window(window, |w| {
        w.with(stage.state, |state| {
            state
                .visible()
                .filter(|block| matches!(block.pane.kind, BlockKind::Transcript(_)))
                .map(|block| block.pane.block.session_id)
                .collect()
        })
    })
}

pub fn active_terminal_pane(
    display: &DisplayMount,
    app: &mut OctaraApp,
    window: WindowId,
) -> Result<Option<PaneRef>, AppError> {
    let Some(stage) = display.stage(window) else {
        return Ok(None);
    };
    app.update_window(window, |w| {
        w.with(stage.state, |state| {
            state
                .visible()
                .find(|block| matches!(block.pane.kind, BlockKind::Terminal(_)))
                .map(|block| block.pane.clone())
        })
    })
}

/// Returns the live, typed Stage subtree for this capture grant.
pub fn capture_pane(
    display: &DisplayMount,
    app: &mut OctaraApp,
    window_id: WindowId,
    pane: &PaneRef,
) -> Result<NodeId, UiError> {
    let stage = display
        .stage(window_id)
        .ok_or(UiError::DisplayUnavailable)?;
    let (artifact, security_active) = app
        .update_window(window_id, |w| {
            let artifact = w.with(stage.state, |state| {
                state.visible().find(|block| &block.pane == pane).cloned()
            });
            let security_active = display
                .workbench
                .get(window_id)
                .is_some_and(|workbench| workbench.has_security_surface(w));
            (artifact, security_active)
        })
        .map_err(host_error)?;
    let artifact = artifact.ok_or(UiError::PaneChanged)?;
    let runtime = app.runtime();
    let window = runtime
        .window(window_id)
        .ok_or(UiError::DisplayUnavailable)?;
    let tree = window.tree();
    let modal = match (security_active, tree.front_modal()) {
        (false, None) => None,
        (true, Some(modal)) if tree.modal_layers().count() == 1 => {
            let [security] = tree.test_ids("host-security-surface") else {
                return Err(UiError::CaptureUnavailable);
            };
            if !tree.subtree(modal).any(|node| node == *security) {
                return Err(UiError::CaptureUnavailable);
            }
            Some(modal)
        }
        _ => return Err(UiError::CaptureUnavailable),
    };
    let safe = |node| {
        tree.is_shown(node)
            && modal.is_none_or(|modal| {
                !tree.subtree(modal).any(|descendant| descendant == node)
                    && !tree.subtree(node).any(|descendant| descendant == modal)
            })
    };
    if matches!(
        pane.kind,
        BlockKind::Terminal(_)
            | BlockKind::Scene(_)
            | BlockKind::Transcript(_)
            | BlockKind::Browser(_)
    ) {
        let [node] = tree.test_ids(&pane_test_id("stage-block", pane)) else {
            return Err(UiError::CaptureUnavailable);
        };
        return safe(*node).then_some(*node).ok_or(UiError::PaneChanged);
    }
    let [node] = tree.test_ids(&pane_test_id(PANE, pane)) else {
        return Err(UiError::CaptureUnavailable);
    };
    let [text] = tree.test_ids(&pane_test_id(CONTENT, pane)) else {
        return Err(UiError::CaptureUnavailable);
    };
    if !safe(*node)
        || !tree.subtree(*node).any(|id| id == *text)
        || tree
            .text(*text)
            .is_none_or(|rendered| Some(rendered.text.as_ref()) != artifact.text.as_deref())
    {
        return Err(UiError::PaneChanged);
    }
    Ok(*node)
}

pub fn sync_selection(
    display: &DisplayMount,
    app: &mut OctaraApp,
    window_id: WindowId,
) -> Result<(), AppError> {
    let Some(stage) = display.stage(window_id) else {
        return Ok(());
    };
    let blocks = app.update_window(window_id, |w| {
        w.with(stage.state, |state| {
            state.visible().cloned().collect::<Vec<_>>()
        })
    })?;
    let selection = app.runtime().window(window_id).and_then(|window| {
        let tree = window.tree();
        let mut matches = blocks.iter().filter_map(|block| {
            let [region] = tree.test_ids(&pane_test_id(REGION, &block.pane)) else {
                return None;
            };
            let [content] = tree.test_ids(&pane_test_id(CONTENT, &block.pane)) else {
                return None;
            };
            let document = tree.doc_selection(*region)?;
            let ranges = tree.selected_text_ranges(*region, document)?;
            let [(node, range)] = ranges.as_slice() else {
                return None;
            };
            let excerpt = tree.text(*content)?.text.get(range.clone())?.to_owned();
            if node != content
                || range.is_empty()
                || block.text.as_deref()?.get(range.clone())? != excerpt
            {
                return None;
            }
            let rect = window.selection_rect(*region)?;
            let viewport = window.window_geometry().size;
            let x = (rect.x + rect.w * 0.5 - 56.0).clamp(8.0, (viewport.width - 124.0).max(8.0));
            let y = if rect.y > 38.0 {
                rect.y - 34.0
            } else {
                rect.bottom() + 6.0
            };
            Some(Selection {
                pane: block.pane.clone(),
                range: CiteRange {
                    start: u32::try_from(range.start).ok()?,
                    end: u32::try_from(range.end).ok()?,
                },
                position: Point::new(x, y.min((viewport.height - 36.0).max(8.0))),
            })
        });
        let selection = matches.next()?;
        matches.next().is_none().then_some(selection)
    });
    app.update_window(window_id, |w| w.set_if_changed(stage.selection, selection))?;

    Ok(())
}

pub fn take_submission(
    display: &DisplayMount,
    app: &mut OctaraApp,
    window: WindowId,
) -> Result<Option<Arc<AnchoredDraft>>, AppError> {
    let Some(stage) = display.stage(window) else {
        return Ok(None);
    };
    app.update_window(window, |w| {
        if w.get(stage.submission) != Submission::Queued {
            return None;
        }
        let draft = w.get(stage.draft);
        w.set(
            stage.submission,
            if draft.is_some() {
                Submission::Sending
            } else {
                Submission::Idle
            },
        );
        draft
    })
}

pub fn complete_submission(
    display: &DisplayMount,
    app: &mut OctaraApp,
    window: WindowId,
    outcome: Result<(), String>,
) -> Result<(), AppError> {
    let Some(stage) = display.stage(window) else {
        return Ok(());
    };
    app.update_window(window, |w| {
        if w.get(stage.submission) != Submission::Sending {
            return;
        }
        match outcome {
            Ok(()) => {
                w.set(stage.draft, None);
                w.set(stage.submission, Submission::Idle);
            }
            Err(error) => w.set(stage.submission, Submission::Failed(error)),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use octara::{model::input::HostReply, runtime::Input};
    use octara_inspect::{AgentAction, AgentCommand, AgentRequest, HeadlessDriver};

    fn artifact(id: u8, text: &str) -> ControlledBlock {
        serde_json::from_value(serde_json::json!({
            "pane": {
                "block": {"session_id": vec![id;16], "id": vec![id+1;16]},
                "kind": {"artifact": format!("report-{id}")},
                "recorded": null,
                "owner": {"proc_id": vec![id;16], "instance_gen": 8},
                "source_cursor": {"volume": vec![id;16], "epoch": 1, "seq": 1, "key_epoch": 0, "head_hash": vec![id;32]},
            },
            "title": format!("Report {id}"),
            "text": text,
        })).unwrap()
    }

    fn press(driver: &mut HeadlessDriver, window: WindowId, id: &str) {
        let tree = driver.app().runtime().window(window).unwrap().tree();
        let [node] = tree.test_ids(id) else {
            panic!("expected one {id} node")
        };
        let target = tree.guard(*node);
        let result = driver.execute(AgentRequest::new(
            Some(window),
            AgentCommand::Act {
                target,
                action: AgentAction::Accessibility {
                    action: A11yAction::Press,
                },
            },
        ));
        assert!(result.ok, "{result:?}");
    }

    #[test]
    fn leaving_stage_clears_terminal_observation() {
        let display = DisplayMount::default().with_terminal(|_, _| text("Terminal viewport"));
        let mut driver = HeadlessDriver::default();
        let window = driver
            .launch(crate::app_with_display(display.clone()))
            .unwrap()[0];
        let mut terminal = artifact(3, "");
        terminal.pane.kind = BlockKind::Terminal(terminal.pane.owner.proc_id);
        terminal.pane.block = octoii_core::proc_kernel::BlockRef::for_kind(
            terminal.pane.block.session_id,
            &terminal.pane.kind,
        );
        terminal.text = None;
        let pane = terminal.pane.clone();
        display_command(
            &display,
            driver.app_mut(),
            window,
            DisplayCommand::Open {
                block: terminal,
                place: BlockPlacement::Replace,
                focus: false,
                scope: None,
            },
        )
        .unwrap();
        assert_eq!(
            active_terminal_pane(&display, driver.app_mut(), window).unwrap(),
            Some(pane)
        );
        press(&mut driver, window, "stage-exit");
        assert_eq!(
            active_terminal_pane(&display, driver.app_mut(), window).unwrap(),
            None
        );
    }

    #[test]
    fn cited_utf8_range_keeps_its_exact_origin_after_follow_and_failed_send() {
        let display = DisplayMount::default();
        let mut driver = HeadlessDriver::default();
        let window = driver
            .launch(crate::app_with_display(display.clone()))
            .unwrap()[0];
        let origin = artifact(1, "one résumé 界面 three");
        let following = artifact(2, "display updated to another Session");
        let (_, focus) = display_command(
            &display,
            driver.app_mut(),
            window,
            DisplayCommand::Open {
                block: origin.clone(),
                place: BlockPlacement::Replace,
                focus: false,
                scope: None,
            },
        )
        .unwrap();
        assert!(!focus);
        assert!(capture_pane(&display, driver.app_mut(), window, &origin.pane).is_ok());
        let excerpt = "résumé 界面";
        let start = origin.text.as_deref().unwrap().find(excerpt).unwrap();
        let end = start + excerpt.len();
        let tree = driver.app().runtime().window(window).unwrap().tree();
        let [region] = tree.test_ids(&pane_test_id(REGION, &origin.pane)) else {
            panic!("missing selectable Artifact")
        };
        let [node] = tree.test_ids(&pane_test_id(CONTENT, &origin.pane)) else {
            panic!("missing Artifact content")
        };
        let selection = (
            tree.guard(*region),
            [
                TextPosition {
                    node: *node,
                    offset: start,
                },
                TextPosition {
                    node: *node,
                    offset: end,
                },
            ],
        );
        driver
            .dispatch(
                window,
                Input::Host(HostReply::DocumentSelection {
                    selection: Some(selection),
                }),
            )
            .unwrap();
        sync_selection(&display, driver.app_mut(), window).unwrap();
        press(&mut driver, window, "stage-cite-selection");
        display_command(
            &display,
            driver.app_mut(),
            window,
            DisplayCommand::StageFollow {
                enabled: true,
                scope: None,
                focus: false,
            },
        )
        .unwrap();
        let (_, focus) = display_command(
            &display,
            driver.app_mut(),
            window,
            DisplayCommand::FollowBlock(following.clone()),
        )
        .unwrap();
        assert!(!focus);
        assert!(matches!(
            capture_pane(&display, driver.app_mut(), window, &origin.pane),
            Err(UiError::PaneChanged)
        ));
        assert!(capture_pane(&display, driver.app_mut(), window, &following.pane).is_ok());
        press(&mut driver, window, "stage-send-draft");
        let draft = take_submission(&display, driver.app_mut(), window)
            .unwrap()
            .unwrap();
        assert_eq!(draft.owner(), origin.pane.owner);
        assert_eq!(draft.pane.block.session_id, origin.pane.block.session_id);
        assert_eq!(draft.pane.source_cursor, origin.pane.source_cursor);
        assert_eq!(draft.excerpt, excerpt);
        assert_eq!(
            draft.range,
            CiteRange {
                start: start as u32,
                end: end as u32
            }
        );
        complete_submission(
            &display,
            driver.app_mut(),
            window,
            Err("Original process has stopped".into()),
        )
        .unwrap();
        press(&mut driver, window, "stage-send-draft");
        assert_eq!(
            take_submission(&display, driver.app_mut(), window).unwrap(),
            Some(draft)
        );
    }

    #[test]
    fn stage_places_static_blocks_and_passive_opens_keep_the_focused_block() {
        let display = DisplayMount::default();
        let mut driver = HeadlessDriver::default();
        let window = driver
            .launch(crate::app_with_display(display.clone()))
            .unwrap()[0];
        let blocks = [
            (artifact(1, "Primary"), BlockPlacement::Replace),
            (artifact(2, "Right"), BlockPlacement::Right),
            (artifact(3, "Down"), BlockPlacement::Down),
            (artifact(4, "Peek"), BlockPlacement::Peek),
        ];
        for (block, place) in &blocks {
            let (_, focused) = display_command(
                &display,
                driver.app_mut(),
                window,
                DisplayCommand::Open {
                    block: block.clone(),
                    place: *place,
                    focus: false,
                    scope: None,
                },
            )
            .unwrap();
            assert!(!focused);
        }
        let (DisplayReply::Status(status), _) =
            display_command(&display, driver.app_mut(), window, DisplayCommand::Status).unwrap()
        else {
            panic!("missing status")
        };
        assert_eq!(status.pane.as_ref(), Some(&blocks[0].0.pane));
        assert_eq!(status.panes.len(), 4);
        for (block, _) in &blocks {
            assert!(capture_pane(&display, driver.app_mut(), window, &block.pane).is_ok());
        }
        let pane = &blocks[3].0.pane;
        assert!(
            display_command(
                &display,
                driver.app_mut(),
                window,
                DisplayCommand::Focus { pane: pane.clone() }
            )
            .unwrap()
            .1
        );
        press(&mut driver, window, &pane_test_id("stage-close", pane));
        assert!(matches!(
            capture_pane(&display, driver.app_mut(), window, pane),
            Err(UiError::PaneChanged)
        ));
    }

    #[test]
    fn scoped_controls_cannot_reveal_a_hidden_foreign_pane_or_follow_outside_scope() {
        let display = DisplayMount::default();
        let mut driver = HeadlessDriver::default();
        let window = driver
            .launch(crate::app_with_display(display.clone()))
            .unwrap()[0];
        let home = artifact(1, "Home Session");
        let foreign = artifact(2, "Foreign Session");
        let scope = Some(home.pane.block.session_id);
        display_command(
            &display,
            driver.app_mut(),
            window,
            DisplayCommand::Open {
                block: foreign.clone(),
                place: BlockPlacement::Replace,
                focus: false,
                scope: None,
            },
        )
        .unwrap();
        display_command(
            &display,
            driver.app_mut(),
            window,
            DisplayCommand::ToggleStage {
                scope: None,
                focus: false,
            },
        )
        .unwrap();
        let (DisplayReply::Status(status), _) =
            display_command(&display, driver.app_mut(), window, DisplayCommand::Status).unwrap()
        else {
            panic!("missing status")
        };
        assert_eq!(status.mode, DisplayMode::Full);
        assert!(status.pane.is_none());
        for command in [
            DisplayCommand::ToggleStage {
                scope,
                focus: false,
            },
            DisplayCommand::StageFollow {
                enabled: true,
                scope,
                focus: false,
            },
        ] {
            assert!(matches!(
                display_command(&display, driver.app_mut(), window, command),
                Err(UiError::Unauthorized)
            ));
        }
        assert!(matches!(
            display_command(
                &display,
                driver.app_mut(),
                window,
                DisplayCommand::Open {
                    block: home.clone(),
                    place: BlockPlacement::Right,
                    focus: false,
                    scope,
                }
            ),
            Err(UiError::Unauthorized)
        ));
        display_command(
            &display,
            driver.app_mut(),
            window,
            DisplayCommand::Open {
                block: home.clone(),
                place: BlockPlacement::Replace,
                focus: false,
                scope: None,
            },
        )
        .unwrap();
        display_command(
            &display,
            driver.app_mut(),
            window,
            DisplayCommand::StageFollow {
                enabled: true,
                scope,
                focus: false,
            },
        )
        .unwrap();
        display_command(
            &display,
            driver.app_mut(),
            window,
            DisplayCommand::FollowBlock(foreign.clone()),
        )
        .unwrap();
        assert!(capture_pane(&display, driver.app_mut(), window, &home.pane).is_ok());
        assert!(matches!(
            capture_pane(&display, driver.app_mut(), window, &foreign.pane),
            Err(UiError::PaneChanged)
        ));
    }
}
