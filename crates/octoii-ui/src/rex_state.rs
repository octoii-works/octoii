//! Platform-independent Workbench model. The host supplies authorized catalog records,
//! exact Proc instances, and event order. Effects describe UI work for the caller.

mod command;
mod radar;
mod split;
mod window;

#[cfg(test)]
mod tests;

pub use command::{COMMANDS, CommandId, CommandSpec, PeekTarget, UiCommand, search_commands};
pub use radar::{
    HostGroup, Navigation, NavigationItem, Observation, OscStatus, RadarCounts, RadarEdge,
    RadarFilter, RadarStatus, SessionGroup, TabGroup, TerminalObservation, WorkspaceGroup,
};
pub use split::{SplitAxis, SplitRatio, SplitTree};
pub use window::WindowState;

use std::collections::BTreeMap;

use octoii_core::proc_kernel::{
    BlockKind, BlockRef, HostId, ProcHost, ProcId, ProcInstance, ProcRef, SessionId, SessionRecord,
    WorkspaceId,
};

use radar::ObservedProc;

pub const CLOSED_HISTORY_LIMIT: usize = 16;

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct WindowId(pub u64);

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct TabId(u64);

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PaneId(u64);

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct SessionKey {
    pub host: HostId,
    pub session: SessionId,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TabTarget {
    pub session: SessionKey,
    pub tab: TabId,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PaneTarget {
    pub tab: TabTarget,
    pub pane: PaneId,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ProcTarget {
    pub session: SessionKey,
    pub instance: ProcInstance,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActivateTarget {
    Session(SessionKey),
    Tab(TabTarget),
    Pane(PaneTarget),
    Proc(ProcTarget),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ToolbarLayout {
    #[default]
    TopTabs,
    Sidebar,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Overlay {
    SessionSwitch,
    Palette,
    TabsOverview,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RadarSurface {
    Hidden,
    Sidebar,
    Overlay,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct NavLayout {
    pub toolbar: ToolbarLayout,
    pub sidebar_collapsed: bool,
    pub stage_mode: bool,
    pub stage_follow: bool,
    pub radar_active: bool,
}

impl NavLayout {
    pub fn show_top_tabs(self) -> bool {
        !self.stage_mode && self.toolbar == ToolbarLayout::TopTabs
    }

    pub fn show_sidebar(self) -> bool {
        !self.stage_mode && self.toolbar == ToolbarLayout::Sidebar && !self.sidebar_collapsed
    }

    pub fn left_button(self) -> Option<CommandId> {
        if self.stage_mode {
            return None;
        }
        Some(match self.toolbar {
            ToolbarLayout::TopTabs => CommandId::TabsOverview,
            ToolbarLayout::Sidebar => CommandId::SidebarToggle,
        })
    }

    pub fn radar_surface(self) -> RadarSurface {
        if self.stage_mode || !self.radar_active {
            return RadarSurface::Hidden;
        }
        match self.toolbar {
            ToolbarLayout::TopTabs => RadarSurface::Overlay,
            ToolbarLayout::Sidebar => RadarSurface::Sidebar,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PaneContent {
    pub block: BlockRef,
    pub kind: BlockKind,
    pub title: String,
    /// Identity used to resolve fresh status and cwd. Historical panes can keep earlier instances.
    pub instance: Option<ProcInstance>,
    pub cwd: Option<String>,
}

impl PaneContent {
    fn belongs_to(&self, session: SessionId) -> bool {
        self.block.session_id == session && self.instance.is_none_or(|instance| {
            matches!(self.kind, BlockKind::Terminal(id) | BlockKind::Agent(id) if id == instance.proc_id)
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Pane {
    pub id: PaneId,
    pub content: PaneContent,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Tab {
    pub id: TabId,
    pub title: Option<String>,
    pub tree: SplitTree,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Peek {
    pub session: SessionKey,
    pub content: PaneContent,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SelectionExtent {
    Default,
    Screen,
    ScreenAndScrollback,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CommandEffect {
    None,
    LayoutChanged,
    NavigationChanged,
    ShowOverlay(Overlay),
    SessionSelected(SessionKey),
    FocusPane {
        host: HostId,
        session: SessionId,
        tab: TabId,
        pane: PaneId,
    },
    OpenPeek(BlockRef),
    ClosePeek,
    PaneClosed(PaneId),
    SelectAll {
        pane: PaneId,
        extent: SelectionExtent,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CommandError {
    UnknownWindow,
    UnknownTarget,
    AmbiguousTarget,
    UnknownCommand,
    MissingArgument,
    NoSelection,
    WrongSession,
    IdExhausted,
}

impl std::fmt::Display for CommandError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::UnknownWindow => "unknown Workbench window",
            Self::UnknownTarget => "unknown or stale Workbench target",
            Self::AmbiguousTarget => "Workbench target matches more than one item",
            Self::UnknownCommand => "unknown Workbench command",
            Self::MissingArgument => "Workbench command requires an argument",
            Self::NoSelection => "Workbench selection is empty",
            Self::WrongSession => "Block belongs to a different Session or Proc",
            Self::IdExhausted => "Workbench identity space exhausted",
        })
    }
}

impl std::error::Error for CommandError {}

struct Session {
    workspace: WorkspaceId,
    title: Option<String>,
}

struct Workspace {
    title: String,
    root: String,
}

#[derive(Default)]
pub struct WorkbenchModel {
    hosts: BTreeMap<HostId, String>,
    workspaces: BTreeMap<(HostId, WorkspaceId), Workspace>,
    sessions: BTreeMap<SessionKey, Session>,
    procs: BTreeMap<(SessionKey, ProcId), ObservedProc>,
    windows: BTreeMap<WindowId, WindowState>,
    foreground: Option<WindowId>,
    next_id: u64,
}

impl WorkbenchModel {
    pub fn register_host(&mut self, id: HostId, name: impl Into<String>) {
        self.hosts.insert(id, name.into());
    }

    pub fn register_workspace(
        &mut self,
        host: HostId,
        id: WorkspaceId,
        title: impl Into<String>,
        root: impl Into<String>,
    ) -> Result<(), CommandError> {
        if !self.hosts.contains_key(&host) {
            return Err(CommandError::UnknownTarget);
        }
        self.workspaces.insert(
            (host, id),
            Workspace {
                title: title.into(),
                root: root.into(),
            },
        );
        Ok(())
    }

    /// A blank catalog title or the CLI's default title denotes automatic naming.
    pub fn register_session(
        &mut self,
        host: HostId,
        record: &SessionRecord,
    ) -> Result<SessionKey, CommandError> {
        if !self.workspaces.contains_key(&(host, record.workspace)) {
            return Err(CommandError::UnknownTarget);
        }
        let key = SessionKey {
            host,
            session: record.id,
        };
        self.sessions.insert(
            key,
            Session {
                workspace: record.workspace,
                title: nonempty(&record.title)
                    .filter(|title| *title != "Untitled session")
                    .map(str::to_owned),
            },
        );
        Ok(key)
    }

    pub fn add_window(&mut self, id: WindowId) {
        self.windows.entry(id).or_default();
    }

    pub fn remove_window(&mut self, id: WindowId) {
        self.windows.remove(&id);
        if self.foreground == Some(id) {
            self.foreground = None;
        }
    }

    pub fn set_foreground(&mut self, window: Option<WindowId>) -> Result<(), CommandError> {
        if window.is_some_and(|id| !self.windows.contains_key(&id)) {
            return Err(CommandError::UnknownWindow);
        }
        self.foreground = window;
        Ok(())
    }

    pub fn window(&self, id: WindowId) -> Result<&WindowState, CommandError> {
        self.windows.get(&id).ok_or(CommandError::UnknownWindow)
    }

    fn window_mut(&mut self, id: WindowId) -> Result<&mut WindowState, CommandError> {
        self.windows.get_mut(&id).ok_or(CommandError::UnknownWindow)
    }

    pub fn set_radar_filter(
        &mut self,
        window: WindowId,
        filter: RadarFilter,
    ) -> Result<(), CommandError> {
        self.window_mut(window)?.filter = filter;
        Ok(())
    }

    fn allocate(&mut self) -> Result<u64, CommandError> {
        self.next_id = self
            .next_id
            .checked_add(1)
            .ok_or(CommandError::IdExhausted)?;
        Ok(self.next_id)
    }

    pub fn open_tab(
        &mut self,
        window: WindowId,
        session: SessionKey,
        title: Option<String>,
        mut content: PaneContent,
    ) -> Result<CommandEffect, CommandError> {
        self.prepare_content(window, session, &mut content)?;
        let tab = TabId(self.allocate()?);
        let pane = PaneId(self.allocate()?);
        let state = self.window_mut(window)?;
        state.tabs.entry(session).or_default().push(Tab {
            id: tab,
            title,
            tree: SplitTree::Leaf(Pane { id: pane, content }),
        });
        state.focus(PaneTarget {
            tab: TabTarget { session, tab },
            pane,
        })
    }

    fn prepare_content(
        &self,
        window: WindowId,
        session: SessionKey,
        content: &mut PaneContent,
    ) -> Result<(), CommandError> {
        let state = self.window(window)?;
        if !self.sessions.contains_key(&session) {
            return Err(CommandError::UnknownTarget);
        }
        if !content.belongs_to(session.session) {
            return Err(CommandError::WrongSession);
        }
        if content.cwd.as_deref().and_then(nonempty).is_none() {
            let focused_cwd = state
                .focused()
                .filter(|_| state.selection == Some(session))
                .and_then(|pane| self.pane_cwd(session, &pane.content));
            content.cwd = focused_cwd
                .or_else(|| self.session_cwd(session))
                .map(str::to_owned);
        }
        Ok(())
    }

    pub fn pane_cwd<'a>(&'a self, session: SessionKey, pane: &'a PaneContent) -> Option<&'a str> {
        pane.instance
            .and_then(|instance| self.process(ProcTarget { session, instance }))
            .and_then(ObservedProc::cwd)
            .or_else(|| pane.cwd.as_deref().and_then(nonempty))
    }

    pub fn session_cwd(&self, key: SessionKey) -> Option<&str> {
        let session = self.sessions.get(&key)?;
        self.session_procs(key)
            .filter(|proc| proc.follows_directory())
            .filter_map(|proc| Some(((proc.started_at, proc.target.instance.proc_id), proc.cwd()?)))
            .min_by_key(|(order, _)| *order)
            .map(|(_, cwd)| cwd)
            .or_else(|| nonempty(&self.workspaces.get(&(key.host, session.workspace))?.root))
    }

    pub fn session_title(&self, key: SessionKey) -> Option<String> {
        let session = self.sessions.get(&key)?;
        Some(session.title.clone().unwrap_or_else(|| {
            self.session_cwd(key)
                .map(|cwd| {
                    let trimmed = cwd.trim_end_matches(['/', '\\']);
                    nonempty(trimmed.rsplit(['/', '\\']).next().unwrap_or(""))
                        .unwrap_or(cwd)
                        .to_owned()
                })
                .unwrap_or_else(|| {
                    self.workspaces[&(key.host, session.workspace)]
                        .title
                        .clone()
                })
        }))
    }

    pub fn activate(
        &mut self,
        window: WindowId,
        target: ActivateTarget,
    ) -> Result<CommandEffect, CommandError> {
        match target {
            ActivateTarget::Session(session) => {
                if !self.sessions.contains_key(&session) {
                    return Err(CommandError::UnknownTarget);
                }
                self.window_mut(window)?.select_session(session)
            }
            ActivateTarget::Tab(tab) => self.window_mut(window)?.activate_tab(tab),
            ActivateTarget::Pane(pane) => self.window_mut(window)?.focus(pane),
            ActivateTarget::Proc(proc) => {
                let observed = self.process(proc).ok_or(CommandError::UnknownTarget)?;
                if let Some(pane) = self.window(window)?.find_proc(proc) {
                    self.window_mut(window)?.focus(pane)
                } else {
                    let block = observed.content();
                    self.show_peek(
                        window,
                        Peek {
                            session: proc.session,
                            content: block,
                        },
                    )
                }
            }
        }
    }

    fn resolve_proc(
        &self,
        window: WindowId,
        reference: &ProcRef,
    ) -> Result<&ObservedProc, CommandError> {
        let state = self.window(window)?;
        let host = match &reference.host {
            Some(ProcHost::Id(id)) if self.hosts.contains_key(id) => *id,
            Some(ProcHost::Id(_)) => return Err(CommandError::UnknownTarget),
            Some(ProcHost::Name(name)) => only(
                self.hosts
                    .iter()
                    .filter(|(_, label)| *label == name)
                    .map(|(id, _)| *id),
            )?,
            None => state.selection.ok_or(CommandError::NoSelection)?.host,
        };
        let matches = || {
            self.procs.values().filter(|proc| {
                proc.target.session.host == host
                    && proc.is_live()
                    && (proc.handle == reference.handle
                        || proc.alias.as_deref() == Some(&reference.handle))
            })
        };
        if reference.host.is_none()
            && let Some(session) = state.selection
            && let Some(proc) =
                optional_only(matches().filter(|proc| proc.target.session == session))?
        {
            return Ok(proc);
        }
        only(matches())
    }

    fn open_peek(
        &mut self,
        window: WindowId,
        target: PeekTarget,
    ) -> Result<CommandEffect, CommandError> {
        let peek = match target {
            PeekTarget::Proc(reference) => {
                let proc = self.resolve_proc(window, &reference)?;
                Peek {
                    session: proc.target.session,
                    content: proc.content(),
                }
            }
            PeekTarget::Block(block) => {
                let state = self.window(window)?;
                let from_pane = state
                    .tabs
                    .iter()
                    .filter(|(key, _)| key.session == block.session_id)
                    .flat_map(|(key, tabs)| {
                        tabs.iter().flat_map(move |tab| {
                            tab.tree
                                .panes()
                                .into_iter()
                                .filter(move |pane| pane.content.block == block)
                                .map(move |pane| (*key, pane.content.clone()))
                        })
                    });
                let from_proc = self
                    .procs
                    .values()
                    .filter(|proc| proc.block == block)
                    .map(|proc| (proc.target.session, proc.content()));
                let mut candidates = BTreeMap::new();
                for (session, content) in from_proc.chain(from_pane) {
                    candidates.entry(session).or_insert(content);
                }
                let (session, content) = if let Some(session) = state.selection
                    && let Some(content) = candidates.remove(&session)
                {
                    (session, content)
                } else {
                    only(candidates.into_iter())?
                };
                Peek { session, content }
            }
        };
        self.show_peek(window, peek)
    }

    /// Accept a Block authorized by the display host, including static Blocks
    /// that haven't been mounted or observed in this window.
    pub fn show_peek(
        &mut self,
        window: WindowId,
        peek: Peek,
    ) -> Result<CommandEffect, CommandError> {
        if !self.sessions.contains_key(&peek.session) {
            return Err(CommandError::UnknownTarget);
        }
        if !peek.content.belongs_to(peek.session.session) {
            return Err(CommandError::WrongSession);
        }
        let block = peek.content.block;
        let state = self.window_mut(window)?;
        state.peek = Some(peek);
        state.overlay = None;
        Ok(CommandEffect::OpenPeek(block))
    }

    fn split(
        &mut self,
        window: WindowId,
        tab: TabTarget,
        anchor: PaneId,
        mut content: PaneContent,
        axis: SplitAxis,
    ) -> Result<CommandEffect, CommandError> {
        self.prepare_content(window, tab.session, &mut content)?;
        let pane = PaneId(self.allocate()?);
        let state = self.window_mut(window)?;
        let target = state
            .tabs
            .get_mut(&tab.session)
            .and_then(|tabs| tabs.iter_mut().find(|candidate| candidate.id == tab.tab))
            .ok_or(CommandError::UnknownTarget)?;
        if !target.tree.split(anchor, Pane { id: pane, content }, axis) {
            return Err(CommandError::UnknownTarget);
        }
        state.focus(PaneTarget { tab, pane })
    }

    fn promote(&mut self, window: WindowId, to_tab: bool) -> Result<CommandEffect, CommandError> {
        let state = self.window(window)?;
        let peek = state.peek.clone().ok_or(CommandError::NoSelection)?;
        if let Some(instance) = peek.content.instance
            && self
                .procs
                .get(&(peek.session, instance.proc_id))
                .is_some_and(|proc| proc.target.instance != instance)
        {
            return Err(CommandError::UnknownTarget);
        }
        let target = state
            .active()
            .filter(|_| state.selection == Some(peek.session))
            .or_else(|| state.tabs(peek.session).first());
        let effect = if let Some(tab) = target.filter(|_| !to_tab) {
            let anchor = state
                .focused_pane
                .filter(|id| tab.tree.pane(*id).is_some())
                .unwrap_or_else(|| tab.tree.first_pane());
            self.split(
                window,
                TabTarget {
                    session: peek.session,
                    tab: tab.id,
                },
                anchor,
                peek.content,
                SplitAxis::Horizontal,
            )?
        } else {
            self.open_tab(window, peek.session, None, peek.content)?
        };
        self.window_mut(window)?.peek = None;
        Ok(effect)
    }

    pub fn dispatch(
        &mut self,
        window: WindowId,
        command: UiCommand,
    ) -> Result<CommandEffect, CommandError> {
        match command {
            UiCommand::Activate(target) => return self.activate(window, target),
            UiCommand::PeekOpen(target) => return self.open_peek(window, target),
            UiCommand::PeekPromoteSplit => return self.promote(window, false),
            UiCommand::PeekPromoteTab => return self.promote(window, true),
            UiCommand::PaneSplit { axis, content } => {
                let state = self.window(window)?;
                return self.split(
                    window,
                    state.active_target()?,
                    state.focused_pane.ok_or(CommandError::NoSelection)?,
                    content,
                    axis,
                );
            }
            _ => {}
        }

        let state = self.window_mut(window)?;
        let effect = match command {
            UiCommand::SessionSwitch | UiCommand::PaletteOpen | UiCommand::TabsOverview => {
                let overlay = match command {
                    UiCommand::SessionSwitch => Overlay::SessionSwitch,
                    UiCommand::PaletteOpen => Overlay::Palette,
                    _ => Overlay::TabsOverview,
                };
                state.overlay = Some(overlay);
                CommandEffect::ShowOverlay(overlay)
            }
            UiCommand::RadarToggle => {
                state.nav.radar_active = !state.nav.radar_active;
                if state.nav.radar_surface() == RadarSurface::Sidebar {
                    state.nav.sidebar_collapsed = false;
                }
                CommandEffect::NavigationChanged
            }
            UiCommand::SidebarToggle => {
                state.nav.sidebar_collapsed = !state.nav.sidebar_collapsed;
                CommandEffect::NavigationChanged
            }
            UiCommand::ToolbarToggleLayout => {
                state.overlay = None;
                state.nav.toolbar = match state.nav.toolbar {
                    ToolbarLayout::TopTabs => ToolbarLayout::Sidebar,
                    ToolbarLayout::Sidebar => ToolbarLayout::TopTabs,
                };
                CommandEffect::NavigationChanged
            }
            UiCommand::StageToggle => {
                state.nav.stage_mode = !state.nav.stage_mode;
                state.overlay = None;
                CommandEffect::NavigationChanged
            }
            UiCommand::StageFollow { enabled } => {
                state.nav.stage_follow = enabled;
                CommandEffect::NavigationChanged
            }
            UiCommand::PaneZoom => {
                let pane = state.focused_pane.ok_or(CommandError::NoSelection)?;
                state.zoomed_pane = (state.zoomed_pane != Some(pane)).then_some(pane);
                CommandEffect::LayoutChanged
            }
            UiCommand::PaneResize { anchor, ratio } => {
                if !state.active_mut()?.tree.resize(anchor, ratio) {
                    return Err(CommandError::UnknownTarget);
                }
                CommandEffect::LayoutChanged
            }
            UiCommand::PaneSwap { first, second } => {
                if !state.active_mut()?.tree.swap(first, second) {
                    return Err(CommandError::UnknownTarget);
                }
                CommandEffect::LayoutChanged
            }
            UiCommand::PaneBalance => {
                state.active_mut()?.tree.balance();
                CommandEffect::LayoutChanged
            }
            UiCommand::PaneClose => return state.close(),
            UiCommand::PaneUndoClose => return state.undo_close(),
            UiCommand::PaneFocusNext => return state.cycle_focus(true),
            UiCommand::PaneFocusPrev => return state.cycle_focus(false),
            UiCommand::PeekClose => {
                if state.peek.take().is_some() {
                    CommandEffect::ClosePeek
                } else {
                    CommandEffect::None
                }
            }
            UiCommand::SelectionSmartAll { alt_screen } => {
                let pane = state.focused().ok_or(CommandError::NoSelection)?;
                let extent = match (
                    matches!(pane.content.kind, BlockKind::Terminal(_)),
                    alt_screen,
                ) {
                    (false, _) => SelectionExtent::Default,
                    (true, false) => SelectionExtent::ScreenAndScrollback,
                    (true, true) => SelectionExtent::Screen,
                };
                CommandEffect::SelectAll {
                    pane: pane.id,
                    extent,
                }
            }
            UiCommand::Activate(_)
            | UiCommand::PeekOpen(_)
            | UiCommand::PeekPromoteSplit
            | UiCommand::PeekPromoteTab
            | UiCommand::PaneSplit { .. } => unreachable!("handled by Workbench"),
        };
        Ok(effect)
    }
}

fn nonempty(text: &str) -> Option<&str> {
    let text = text.trim();
    (!text.is_empty()).then_some(text)
}

fn optional_only<T>(mut values: impl Iterator<Item = T>) -> Result<Option<T>, CommandError> {
    let first = values.next();
    if values.next().is_some() {
        Err(CommandError::AmbiguousTarget)
    } else {
        Ok(first)
    }
}

fn only<T>(values: impl Iterator<Item = T>) -> Result<T, CommandError> {
    optional_only(values)?.ok_or(CommandError::UnknownTarget)
}
