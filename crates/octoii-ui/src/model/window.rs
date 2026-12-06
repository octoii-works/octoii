use std::collections::{BTreeMap, VecDeque};

use octoii_core::{BlockKind, HostId, ProcHost, ProcKind, SessionAddr, SessionId, WorkspaceId};

use super::{
    Action, ActionError, CLOSED_HISTORY_LIMIT, Catalog, ChromeMode, ClosePaneDisposition,
    HostEffect, LayoutSpec, NavTarget, Overlay, Pane, PaneContent, PaneId, PaneScrollState, Peek,
    PeekTarget, RunMode, SelectionExtent, SplitAxis, SplitRatio, SplitTree, WorkspacePrefs,
    nonempty, only, radar::live, split::RestorePoint,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionLayout {
    pub host: HostId,
    pub session: SessionId,
    pub title: Option<String>,
    pub tree: SplitTree,
    focused: PaneId,
}

impl SessionLayout {
    pub fn focused(&self) -> &Pane {
        self.tree
            .pane(self.focused)
            .expect("tab focus belongs to its tree")
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ClosedPane {
    host: HostId,
    session: SessionId,
    index: usize,
    title: Option<String>,
    pane: Pane,
    restore: Option<RestorePoint>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WindowState {
    chrome: ChromeMode,
    before_focus: ChromeMode,
    overlay: Option<Overlay>,
    layouts: Vec<SessionLayout>,
    open_sessions: Vec<SessionId>,
    active_session: Option<SessionId>,
    empty_session: Option<SessionAddr>,
    zoom: Option<PaneId>,
    peek: Option<Peek>,
    closed_history: VecDeque<ClosedPane>,
    next_id: u64,
}

impl WindowState {
    pub fn open_sessions(&self) -> &[SessionId] {
        &self.open_sessions
    }

    pub fn active_session(&self) -> Option<SessionId> {
        self.active_session
    }

    pub(crate) fn activate_session(&mut self, host: HostId, session: SessionId) {
        if self.active_session != Some(session) {
            self.zoom = None;
        }
        self.active_session = Some(session);
        self.empty_session = Some(SessionAddr::new(host, session));
        if !self.open_sessions.contains(&session) {
            self.open_sessions.push(session);
        }
        self.overlay = None;
    }

    #[cfg(unix)]
    pub(crate) fn open_background_session(&mut self, session: SessionId) {
        if !self.open_sessions.contains(&session) {
            self.open_sessions.push(session);
        }
    }

    #[cfg(unix)]
    pub(crate) fn remove_browser(&mut self, handle: octoii_core::browser::BrowserHandle) {
        let block = octoii_core::BlockRef::for_kind(handle.session, &BlockKind::Browser(handle));
        if self
            .peek
            .as_ref()
            .is_some_and(|peek| peek.content.block == block)
        {
            self.peek = None;
        }
        let Some((index, id)) = self.layouts.iter().enumerate().find_map(|(index, layout)| {
            layout
                .tree
                .panes()
                .into_iter()
                .find(|pane| pane.content.block == block)
                .map(|pane| (index, pane.id))
        }) else {
            return;
        };
        let tab = &mut self.layouts[index];
        if let Some((tree, _, _)) = tab.tree.clone().remove(id) {
            if let Some(tree) = tree {
                if tab.focused == id {
                    tab.focused = tree.first_pane();
                }
                tab.tree = tree;
            } else {
                let session = tab.session;
                self.layouts.remove(index);
                self.open_sessions.retain(|open| *open != session);
                if self.active_session == Some(session) {
                    self.active_session = self.open_sessions.last().copied();
                    self.empty_session = None;
                }
            }
        }
        if self.zoom == Some(id) {
            self.zoom = None;
        }
    }

    /// Mounts a block already resolved by the host into this window's selected layout.
    pub(crate) fn mount_resolved(
        &mut self,
        host: HostId,
        session: SessionId,
        content: PaneContent,
        axis: Option<SplitAxis>,
        focus: bool,
    ) -> Result<(), ActionError> {
        let existing = self
            .layouts
            .iter_mut()
            .find(|layout| layout.session == session);
        if let Some(layout) = existing {
            if let Some(id) = layout
                .tree
                .panes()
                .into_iter()
                .find(|pane| pane.content.block == content.block)
                .map(|pane| pane.id)
            {
                layout.tree.pane_mut(id).expect("resolved pane").content = content;
                if focus {
                    layout.focused = id;
                }
                return Ok(());
            }
            let pane = Pane {
                id: PaneId(Self::allocate(&mut self.next_id)?),
                content,
                scroll: PaneScrollState::default(),
            };
            let id = pane.id;
            if let Some(axis) = axis {
                layout.tree.split(layout.focused, pane, axis);
            } else {
                *layout.tree.pane_mut(layout.focused).expect("focused pane") = pane;
            }
            if focus || axis.is_none() {
                layout.focused = id;
                self.zoom = None;
            }
        } else {
            let id = PaneId(Self::allocate(&mut self.next_id)?);
            self.layouts.push(SessionLayout {
                host,
                session,
                title: None,
                focused: id,
                tree: SplitTree::Leaf(Pane {
                    id,
                    content,
                    scroll: PaneScrollState::default(),
                }),
            });
        }
        Ok(())
    }

    pub(crate) fn focus_local(&mut self, id: PaneId) {
        if let Some(layout) = self
            .layouts
            .iter_mut()
            .find(|layout| layout.tree.pane(id).is_some())
        {
            layout.focused = id;
            self.zoom = self.zoom.filter(|zoom| *zoom == id);
        }
    }

    #[cfg(unix)]
    pub(crate) fn resize_active(&mut self, path: &[bool], ratio: SplitRatio) {
        if let Ok(layout) = self.active_mut() {
            layout.tree.resize_at(path, ratio);
        }
    }

    pub(crate) fn close_overlay(&mut self) {
        self.overlay = None;
    }

    #[cfg(unix)]
    pub(crate) fn open_toolbar_overflow(&mut self) {
        self.overlay = Some(Overlay::ToolbarOverflow);
    }

    pub(crate) fn set_peek(&mut self, peek: Option<Peek>) {
        self.peek = peek;
    }

    pub fn chrome(&self) -> ChromeMode {
        self.chrome
    }
    pub fn overlay(&self) -> Option<Overlay> {
        self.overlay
    }
    pub fn layouts(&self) -> &[SessionLayout] {
        &self.layouts
    }
    pub fn active_layout(&self) -> Option<&SessionLayout> {
        self.layouts
            .iter()
            .find(|tab| Some(tab.session) == self.active_session)
    }
    pub fn focused_pane(&self) -> Option<&Pane> {
        self.active_layout().map(SessionLayout::focused)
    }
    pub fn zoomed_pane(&self) -> Option<PaneId> {
        self.zoom
    }
    pub fn peek(&self) -> Option<&Peek> {
        self.peek.as_ref()
    }
    pub fn closed_count(&self) -> usize {
        self.closed_history.len()
    }

    pub fn selected_session(&self) -> Option<SessionAddr> {
        self.active_layout()
            .map(|tab| SessionAddr::new(tab.host, tab.session))
            .or(self.empty_session)
    }

    pub fn pane_dimmed(&self, pane: PaneId) -> bool {
        self.active_layout()
            .is_some_and(|tab| tab.focused != pane && tab.tree.pane(pane).is_some())
    }

    fn active_mut(&mut self) -> Result<&mut SessionLayout, ActionError> {
        self.layouts
            .iter_mut()
            .find(|tab| Some(tab.session) == self.active_session)
            .ok_or(ActionError::NoSelection)
    }

    fn allocate(next_id: &mut u64) -> Result<u64, ActionError> {
        *next_id = next_id.checked_add(1).ok_or(ActionError::IdExhausted)?;
        Ok(*next_id)
    }

    fn focused_cwd(
        &self,
        catalog: Catalog<'_>,
        host: HostId,
        session: SessionId,
    ) -> Option<String> {
        let pane = self
            .focused_pane()
            .filter(|_| self.selected_session() == Some(SessionAddr::new(host, session)));
        pane.and_then(|pane| {
            pane.content
                .instance
                .and_then(|instance| catalog.process(host, instance))
                .filter(|proc| proc.session_id == session && live(proc))
                .and_then(|proc| catalog.proc_cwd(proc))
                .or_else(|| pane.content.cwd.as_deref().and_then(nonempty))
        })
        .or_else(|| catalog.session_cwd(host, session))
        .map(str::to_owned)
    }

    fn make_pane(
        next_id: &mut u64,
        session: SessionId,
        mut content: PaneContent,
        inherited: Option<&str>,
    ) -> Result<Pane, ActionError> {
        if !content.belongs_to(session) {
            return Err(ActionError::WrongSession);
        }
        if content.cwd.as_deref().and_then(nonempty).is_none() {
            content.cwd = inherited.map(str::to_owned);
        }
        Ok(Pane {
            id: PaneId(Self::allocate(next_id)?),
            content,
            scroll: PaneScrollState::default(),
        })
    }

    pub fn open_layout(
        &mut self,
        catalog: Catalog<'_>,
        host: HostId,
        session: SessionId,
        title: Option<String>,
        layout: LayoutSpec,
    ) -> Result<HostEffect, ActionError> {
        catalog
            .session(host, session)
            .ok_or(ActionError::UnknownTarget)?;
        let cwd = self.focused_cwd(catalog, host, session);
        let mut next_id = self.next_id;
        let tree = layout.mount(&mut |content| {
            Self::make_pane(&mut next_id, session, content, cwd.as_deref())
        })?;
        self.next_id = next_id;
        let pane = tree.first_pane();
        self.layouts.retain(|layout| layout.session != session);
        self.layouts.push(SessionLayout {
            host,
            session,
            title,
            tree,
            focused: pane,
        });
        self.focus(session, pane)
    }

    pub fn show_peek(&mut self, catalog: Catalog<'_>, peek: Peek) -> Result<(), ActionError> {
        catalog
            .session(peek.host, peek.content.block.session_id)
            .ok_or(ActionError::UnknownTarget)?;
        if !peek.content.belongs_to(peek.content.block.session_id) {
            return Err(ActionError::WrongSession);
        }
        self.peek = Some(peek);
        self.overlay = None;
        Ok(())
    }

    fn focus(&mut self, tab: SessionId, pane: PaneId) -> Result<HostEffect, ActionError> {
        let tab = self
            .layouts
            .iter_mut()
            .find(|candidate| candidate.session == tab)
            .ok_or(ActionError::UnknownTarget)?;
        let target = tab.tree.pane(pane).ok_or(ActionError::UnknownTarget)?;
        let effect = HostEffect::FocusBlock {
            host: tab.host,
            pane,
            block: target.content.block,
            instance: target.content.instance,
        };
        tab.focused = pane;
        self.active_session = Some(tab.session);
        if !self.open_sessions.contains(&tab.session) {
            self.open_sessions.push(tab.session);
        }
        self.empty_session = None;
        self.overlay = None;
        self.peek = None;
        self.zoom = self.zoom.filter(|zoom| *zoom == pane);
        Ok(effect)
    }

    fn select_session(
        &mut self,
        catalog: Catalog<'_>,
        host: HostId,
        session: SessionId,
    ) -> Result<Option<HostEffect>, ActionError> {
        catalog
            .session(host, session)
            .ok_or(ActionError::UnknownTarget)?;
        let tab = self
            .active_layout()
            .filter(|tab| (tab.host, tab.session) == (host, session))
            .or_else(|| {
                self.layouts
                    .iter()
                    .find(|tab| (tab.host, tab.session) == (host, session))
            });
        if let Some(tab) = tab {
            return self.focus(tab.session, tab.focused).map(Some);
        }
        self.active_session = Some(session);
        if !self.open_sessions.contains(&session) {
            self.open_sessions.push(session);
        }
        self.empty_session = Some(SessionAddr::new(host, session));
        self.overlay = None;
        self.peek = None;
        self.zoom = None;
        Ok(None)
    }

    fn activate(
        &mut self,
        catalog: Catalog<'_>,
        target: NavTarget,
    ) -> Result<Option<HostEffect>, ActionError> {
        match target {
            NavTarget::Session { session: tab, pane } => {
                let selected = self
                    .layouts
                    .iter()
                    .find(|candidate| candidate.session == tab)
                    .ok_or(ActionError::UnknownTarget)?;
                catalog
                    .session(selected.host, selected.session)
                    .ok_or(ActionError::UnknownTarget)?;
                self.focus(tab, pane).map(Some)
            }
            NavTarget::Proc { host, instance } => {
                let proc = catalog
                    .process(host, instance)
                    .ok_or(ActionError::UnknownTarget)?;
                let matches =
                    |tab: &SessionLayout| (tab.host, tab.session) == (host, proc.session_id);
                let target = self
                    .active_layout()
                    .filter(|tab| matches(tab))
                    .into_iter()
                    .chain(self.layouts.iter().filter(|tab| matches(tab)))
                    .find_map(|tab| {
                        let pane = tab.focused();
                        if pane.content.instance == Some(instance) {
                            return Some((tab.session, pane.id));
                        }
                        let pane = tab
                            .tree
                            .panes()
                            .into_iter()
                            .find(|pane| pane.content.instance == Some(instance))?;
                        Some((tab.session, pane.id))
                    });
                if let Some((tab, pane)) = target {
                    self.focus(tab, pane).map(Some)
                } else {
                    self.show_peek(
                        catalog,
                        Peek {
                            host,
                            content: catalog.content(proc),
                        },
                    )?;
                    Ok(None)
                }
            }
        }
    }

    fn open_peek(
        &mut self,
        catalog: Catalog<'_>,
        target: PeekTarget,
    ) -> Result<Option<HostEffect>, ActionError> {
        match target {
            PeekTarget::Block(block) => {
                let selected = self.selected_session().and_then(|address| {
                    catalog
                        .session(address.host, block.session_id)
                        .map(|_| address.host)
                });
                let host = match selected {
                    Some(host) => host,
                    None => only(catalog.hosts.iter().filter_map(|(host, _)| {
                        catalog.session(*host, block.session_id).map(|_| *host)
                    }))?,
                };
                if let Some(content) = self
                    .layouts
                    .iter()
                    .filter(|tab| tab.host == host && tab.session == block.session_id)
                    .flat_map(|tab| tab.tree.panes())
                    .find(|pane| pane.content.block == block)
                    .map(|pane| pane.content.clone())
                {
                    self.show_peek(catalog, Peek { host, content })?;
                    return Ok(None);
                }
                if let Some(proc) = catalog
                    .current_procs()
                    .values()
                    .find(|proc| proc.host == host && catalog.content(proc).block == block)
                {
                    self.show_peek(
                        catalog,
                        Peek {
                            host,
                            content: catalog.content(proc),
                        },
                    )?;
                    return Ok(None);
                }
                Ok(Some(HostEffect::ResolvePeek { host, block }))
            }
            PeekTarget::Proc(reference) => {
                let host = match &reference.host {
                    Some(ProcHost::Id(host)) => *host,
                    Some(ProcHost::Name(name)) => only(
                        catalog
                            .hosts
                            .iter()
                            .filter(|(_, label)| label == name)
                            .map(|(id, _)| *id),
                    )?,
                    None => {
                        self.selected_session()
                            .ok_or(ActionError::NoSelection)?
                            .host
                    }
                };
                let current = catalog.current_procs();
                let matches = || {
                    current.values().copied().filter(|proc| {
                        proc.host == host
                            && live(proc)
                            && (proc.display_ref == reference.handle
                                || proc
                                    .display_ref
                                    .rsplit_once('/')
                                    .is_some_and(|(_, handle)| handle == reference.handle)
                                || proc.name.as_deref() == Some(reference.handle.as_str()))
                    })
                };
                let local = if reference.host.is_none() {
                    self.selected_session()
                        .and_then(|SessionAddr { session, .. }| {
                            matches()
                                .any(|proc| proc.session_id == session)
                                .then_some(session)
                        })
                } else {
                    None
                };
                let proc = only(
                    matches().filter(|proc| local.is_none_or(|session| session == proc.session_id)),
                )?;
                self.show_peek(
                    catalog,
                    Peek {
                        host,
                        content: catalog.content(proc),
                    },
                )?;
                Ok(None)
            }
        }
    }

    fn split(
        &mut self,
        catalog: Catalog<'_>,
        tab: SessionId,
        content: PaneContent,
        axis: SplitAxis,
    ) -> Result<HostEffect, ActionError> {
        let target = self
            .layouts
            .iter()
            .find(|candidate| candidate.session == tab)
            .ok_or(ActionError::NoSelection)?;
        let (host, session, anchor) = (target.host, target.session, target.focused);
        catalog
            .session(host, session)
            .ok_or(ActionError::UnknownTarget)?;
        let inherited = self.focused_cwd(catalog, host, session);
        let pane = Self::make_pane(&mut self.next_id, session, content, inherited.as_deref())?;
        let id = pane.id;
        let target = self
            .layouts
            .iter_mut()
            .find(|candidate| candidate.session == tab)
            .expect("selected tab remains open");
        assert!(target.tree.split(anchor, pane, axis));
        self.focus(tab, id)
    }

    fn promote(&mut self, catalog: Catalog<'_>, split: bool) -> Result<HostEffect, ActionError> {
        let peek = self.peek.clone().ok_or(ActionError::NoSelection)?;
        let session = peek.content.block.session_id;
        if peek.content.instance.is_some_and(|instance| {
            catalog
                .process(peek.host, instance)
                .is_none_or(|proc| proc.session_id != session)
        }) {
            return Err(ActionError::UnknownTarget);
        }
        let same_session = |tab: &SessionLayout| (tab.host, tab.session) == (peek.host, session);
        let tab = self
            .active_layout()
            .filter(|tab| same_session(tab))
            .or_else(|| self.layouts.iter().find(|tab| same_session(tab)));
        if let Some(tab) = tab.filter(|_| split) {
            self.split(catalog, tab.session, peek.content, SplitAxis::Horizontal)
        } else {
            self.open_layout(
                catalog,
                peek.host,
                session,
                None,
                LayoutSpec::Leaf(peek.content),
            )
        }
    }

    pub fn set_chrome(&mut self, mode: ChromeMode) {
        if !matches!(self.chrome, ChromeMode::Focus { .. })
            && matches!(mode, ChromeMode::Focus { .. })
        {
            self.before_focus = self.chrome;
        }
        self.chrome = mode;
        self.overlay = None;
    }

    pub(crate) fn set_navigation_mode(&mut self, mode: ChromeMode) {
        if matches!(self.chrome, ChromeMode::Focus { .. }) {
            self.before_focus = mode;
        } else {
            self.set_chrome(mode);
        }
    }

    pub(crate) fn toggle_focus(&mut self) {
        let mode = if matches!(self.chrome, ChromeMode::Focus { .. }) {
            self.before_focus
        } else {
            ChromeMode::Focus { follow: false }
        };
        self.set_chrome(mode);
    }

    fn toggle_radar(&mut self) {
        match self.chrome {
            ChromeMode::TopTabs => {
                self.overlay = (self.overlay != Some(Overlay::Radar)).then_some(Overlay::Radar);
            }
            ChromeMode::Sidebar {
                radar_only,
                collapsed,
            } => {
                self.set_chrome(ChromeMode::Sidebar {
                    radar_only: !radar_only,
                    collapsed: radar_only && collapsed,
                });
            }
            ChromeMode::Focus { .. } => {}
        }
    }

    fn cycle_focus(&mut self, forward: bool) -> Result<HostEffect, ActionError> {
        let tab = self.active_layout().ok_or(ActionError::NoSelection)?;
        let panes = tab.tree.panes();
        let index = panes
            .iter()
            .position(|pane| pane.id == tab.focused)
            .expect("tab has focus");
        let next = if forward {
            index + 1
        } else {
            index + panes.len() - 1
        } % panes.len();
        self.focus(tab.session, panes[next].id)
    }

    fn close_pane(&mut self, catalog: Catalog<'_>) -> Result<Option<HostEffect>, ActionError> {
        let index = self
            .layouts
            .iter()
            .position(|tab| Some(tab.session) == self.active_session)
            .ok_or(ActionError::NoSelection)?;
        let tab = &mut self.layouts[index];
        let (remaining, pane, restore) = tab
            .tree
            .clone()
            .remove(tab.focused)
            .expect("focused pane is present");
        let closed = ClosedPane {
            host: tab.host,
            session: tab.session,
            index,
            title: tab.title.clone(),
            pane,
            restore,
        };
        let browser = matches!(closed.pane.content.kind, BlockKind::Browser(_));
        let effect = (!browser)
            .then_some(closed.pane.content.instance)
            .flatten()
            .and_then(|instance| catalog.process(closed.host, instance))
            .filter(|proc| proc.session_id == closed.session && live(proc))
            .filter(|proc| {
                ClosePaneDisposition::for_status(catalog.status(proc))
                    == ClosePaneDisposition::Detach
            })
            .map(|proc| HostEffect::DetachPane {
                pane: closed.pane.id,
                host: closed.host,
                instance: proc.instance(),
            });
        if let Some(tree) = remaining {
            tab.focused = tree.first_pane();
            tab.tree = tree;
        } else {
            self.layouts.remove(index);
            self.open_sessions
                .retain(|session| *session != closed.session);
            self.active_session = self.open_sessions.last().copied();
            self.empty_session = None;
        }
        if !browser {
            self.closed_history.push_front(closed);
            self.closed_history.truncate(CLOSED_HISTORY_LIMIT);
        }
        self.zoom = None;
        Ok(effect)
    }

    fn undo_close(&mut self, catalog: Catalog<'_>) -> Result<Option<HostEffect>, ActionError> {
        let Some(closed) = self.closed_history.front() else {
            return Ok(None);
        };
        catalog
            .session(closed.host, closed.session)
            .ok_or(ActionError::UnknownTarget)?;
        let closed = self
            .closed_history
            .pop_front()
            .expect("checked close history");
        let id = closed.pane.id;
        if let Some(tab) = self
            .layouts
            .iter_mut()
            .find(|tab| tab.session == closed.session)
        {
            tab.tree.restore(closed.pane, closed.restore.as_ref());
        } else {
            self.layouts.insert(
                closed.index.min(self.layouts.len()),
                SessionLayout {
                    host: closed.host,
                    session: closed.session,
                    title: closed.title,
                    tree: SplitTree::Leaf(closed.pane),
                    focused: id,
                },
            );
        }
        self.focus(closed.session, id).map(Some)
    }

    fn pane_mut(&mut self, pane: PaneId) -> Result<&mut Pane, ActionError> {
        self.layouts
            .iter_mut()
            .find_map(|tab| tab.tree.pane_mut(pane))
            .ok_or(ActionError::UnknownTarget)
    }

    pub fn scroll_changed(&mut self, pane: PaneId, at_bottom: bool) -> Result<(), ActionError> {
        let state = &mut self.pane_mut(pane)?.scroll;
        state.follow_tail = at_bottom;
        if at_bottom {
            state.unread_below = false;
        }
        Ok(())
    }

    /// Returns whether to advance the viewport for newly appended entries.
    pub fn entries_arrived(&mut self, pane: PaneId) -> Result<bool, ActionError> {
        let state = &mut self.pane_mut(pane)?.scroll;
        state.unread_below |= !state.follow_tail;
        Ok(state.follow_tail)
    }

    pub fn jump_to_bottom(&mut self, pane: PaneId) -> Result<(), ActionError> {
        self.scroll_changed(pane, true)
    }

    /// Apply local actions immediately. The caller handles any returned request.
    pub fn dispatch(
        &mut self,
        catalog: Catalog<'_>,
        prefs: &mut BTreeMap<WorkspaceId, WorkspacePrefs>,
        action: Action,
    ) -> Result<Option<HostEffect>, ActionError> {
        let effect = match action {
            Action::QuickSwitch => {
                self.overlay = Some(Overlay::QuickSwitch);
                None
            }
            Action::GoToAnything => {
                self.overlay = Some(Overlay::GoToAnything);
                None
            }
            Action::Palette => {
                self.overlay = Some(Overlay::Palette);
                None
            }
            Action::OpenSchedules
            | Action::NewSchedule
            | Action::OpenMemory
            | Action::OpenSettings
            | Action::InterfaceSettings
            | Action::RemoteHosts
            | Action::AddWorkspace
            | Action::ToolbarAbove
            | Action::ToolbarLeft
            | Action::ToolbarRight
            | Action::ToolbarBelow
            | Action::OpenBrowserEvidence { .. } => return Ok(None),
            Action::AllTabs => {
                self.overlay = Some(Overlay::AllTabs);
                None
            }
            Action::RadarToggle => {
                self.toggle_radar();
                None
            }
            Action::Activity => {
                if !matches!(self.chrome, ChromeMode::Focus { .. }) {
                    self.overlay = (self.overlay != Some(Overlay::Radar)).then_some(Overlay::Radar);
                }
                None
            }
            Action::SidebarToggle => {
                if let ChromeMode::Sidebar {
                    collapsed,
                    radar_only,
                } = self.chrome
                {
                    self.set_chrome(ChromeMode::Sidebar {
                        collapsed: !collapsed,
                        radar_only,
                    });
                }
                None
            }
            Action::LayoutToggle => {
                self.set_chrome(if self.chrome == ChromeMode::TopTabs {
                    ChromeMode::Sidebar {
                        collapsed: false,
                        radar_only: false,
                    }
                } else {
                    ChromeMode::TopTabs
                });
                None
            }
            Action::ShowNavigation => {
                self.set_chrome(ChromeMode::TopTabs);
                None
            }
            Action::SetChrome { mode } => {
                self.set_chrome(mode);
                None
            }
            Action::FocusToggle => {
                self.toggle_focus();
                None
            }
            Action::FocusFollow { enabled } => {
                if enabled || matches!(self.chrome, ChromeMode::Focus { .. }) {
                    self.set_chrome(ChromeMode::Focus { follow: enabled });
                }
                None
            }
            Action::Escape => {
                if self.overlay.take().is_none() && self.peek.take().is_none() {
                    self.zoom = None;
                }
                None
            }
            Action::SelectSession { host, session } => {
                return self.select_session(catalog, host, session);
            }
            Action::Activate { target } => return self.activate(catalog, target),
            Action::NewTab => {
                let SessionAddr { host, session } =
                    self.selected_session().ok_or(ActionError::NoSelection)?;
                let workspace = catalog
                    .session(host, session)
                    .ok_or(ActionError::UnknownTarget)?
                    .workspace;
                Some(HostEffect::OpenTab {
                    host,
                    session,
                    cwd: self.focused_cwd(catalog, host, session),
                    prefs: prefs.get(&workspace).cloned().unwrap_or_default(),
                })
            }
            Action::SplitRight { content } => Some(self.split(
                catalog,
                self.active_session.ok_or(ActionError::NoSelection)?,
                content,
                SplitAxis::Horizontal,
            )?),
            Action::SplitDown { content } => Some(self.split(
                catalog,
                self.active_session.ok_or(ActionError::NoSelection)?,
                content,
                SplitAxis::Vertical,
            )?),
            Action::Resize { anchor, ratio } => {
                if !self.active_mut()?.tree.resize(anchor, ratio) {
                    return Err(ActionError::UnknownTarget);
                }
                None
            }
            Action::Swap { first, second } => {
                if !self.active_mut()?.tree.swap(first, second) {
                    return Err(ActionError::UnknownTarget);
                }
                None
            }
            Action::Balance => {
                self.active_mut()?.tree.balance();
                None
            }
            Action::Zoom => {
                let pane = self.focused_pane().ok_or(ActionError::NoSelection)?.id;
                self.zoom = (self.zoom != Some(pane)).then_some(pane);
                None
            }
            Action::ClosePane => return self.close_pane(catalog),
            Action::UndoClose => return self.undo_close(catalog),
            Action::FocusNext => Some(self.cycle_focus(true)?),
            Action::FocusPrevious => Some(self.cycle_focus(false)?),
            Action::OpenPeek { target } => return self.open_peek(catalog, target),
            Action::PromoteSplit => Some(self.promote(catalog, true)?),
            Action::PromoteTab => Some(self.promote(catalog, false)?),
            Action::ClosePeek => {
                self.peek = None;
                None
            }
            Action::ModeCycle | Action::ModeSelect(_) => {
                let SessionAddr { host, session } =
                    self.selected_session().ok_or(ActionError::NoSelection)?;
                let workspace = catalog
                    .session(host, session)
                    .ok_or(ActionError::UnknownTarget)?
                    .workspace;
                let proc = self
                    .focused_pane()
                    .and_then(|pane| pane.content.instance)
                    .and_then(|instance| catalog.process(host, instance))
                    .filter(|proc| {
                        proc.session_id == session && proc.kind == ProcKind::Agent && live(proc)
                    });
                let preference = prefs.entry(workspace).or_default();
                preference.mode = match action {
                    Action::ModeSelect(preset) => preset,
                    _ => proc
                        .and_then(|proc| RunMode::from_modes(proc.work_mode, proc.access_mode))
                        .unwrap_or(preference.mode)
                        .next(),
                };
                proc.map(|proc| HostEffect::ApplyMode {
                    host,
                    instance: proc.instance(),
                    preset: preference.mode,
                })
            }
            Action::SmartSelectAll { alt_screen } => {
                let pane = self.focused_pane().ok_or(ActionError::NoSelection)?;
                let extent = match (
                    matches!(pane.content.kind, BlockKind::Terminal(_)),
                    alt_screen,
                ) {
                    (false, _) => SelectionExtent::Default,
                    (true, true) => SelectionExtent::Screen,
                    (true, false) => SelectionExtent::ScreenAndScrollback,
                };
                Some(HostEffect::SelectAll {
                    pane: pane.id,
                    extent,
                })
            }
        };
        Ok(effect)
    }
}
