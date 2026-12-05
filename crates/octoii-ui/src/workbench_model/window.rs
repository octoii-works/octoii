use std::collections::{BTreeMap, VecDeque};

use octoii_core::{BlockKind, HostId, ProcHost, ProcKind, SessionAddr, SessionId, WorkspaceId};

use super::{
    Action, ActionError, AgentModePreset, CLOSED_HISTORY_LIMIT, Catalog, ChromeMode,
    ClosePaneDisposition, HostEffect, LayoutSpec, NavTarget, Overlay, Pane, PaneContent, PaneId,
    PaneScrollState, Peek, PeekTarget, SelectionExtent, SplitAxis, SplitTree, TabId,
    WorkspacePrefs, nonempty, only, radar::live, split::RestorePoint,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Tab {
    pub id: TabId,
    pub host: HostId,
    pub session: SessionId,
    pub title: Option<String>,
    pub tree: SplitTree,
    focused: PaneId,
}

impl Tab {
    pub fn focused(&self) -> &Pane {
        self.tree
            .pane(self.focused)
            .expect("tab focus belongs to its tree")
    }
}

struct ClosedPane {
    tab: TabId,
    host: HostId,
    session: SessionId,
    index: usize,
    title: Option<String>,
    pane: Pane,
    restore: Option<RestorePoint>,
}

#[derive(Default)]
pub struct WindowState {
    chrome: ChromeMode,
    overlay: Option<Overlay>,
    tabs: Vec<Tab>,
    active: Option<TabId>,
    empty_session: Option<SessionAddr>,
    zoom: Option<PaneId>,
    peek: Option<Peek>,
    closed_history: VecDeque<ClosedPane>,
    next_id: u64,
}

impl WindowState {
    pub fn chrome(&self) -> ChromeMode {
        self.chrome
    }
    pub fn overlay(&self) -> Option<Overlay> {
        self.overlay
    }
    pub fn tabs(&self) -> &[Tab] {
        &self.tabs
    }
    pub fn active_tab(&self) -> Option<&Tab> {
        self.tabs.iter().find(|tab| Some(tab.id) == self.active)
    }
    pub fn focused_pane(&self) -> Option<&Pane> {
        self.active_tab().map(Tab::focused)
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
        self.active_tab()
            .map(|tab| SessionAddr::new(tab.host, tab.session))
            .or(self.empty_session)
    }

    pub fn pane_dimmed(&self, pane: PaneId) -> bool {
        self.active_tab()
            .is_some_and(|tab| tab.focused != pane && tab.tree.pane(pane).is_some())
    }

    fn active_mut(&mut self) -> Result<&mut Tab, ActionError> {
        self.tabs
            .iter_mut()
            .find(|tab| Some(tab.id) == self.active)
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
        let tab = TabId(Self::allocate(&mut next_id)?);
        self.next_id = next_id;
        let pane = tree.first_pane();
        self.tabs.push(Tab {
            id: tab,
            host,
            session,
            title,
            tree,
            focused: pane,
        });
        self.focus(tab, pane)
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

    fn focus(&mut self, tab: TabId, pane: PaneId) -> Result<HostEffect, ActionError> {
        let tab = self
            .tabs
            .iter_mut()
            .find(|candidate| candidate.id == tab)
            .ok_or(ActionError::UnknownTarget)?;
        let target = tab.tree.pane(pane).ok_or(ActionError::UnknownTarget)?;
        let effect = HostEffect::FocusBlock {
            host: tab.host,
            pane,
            block: target.content.block,
            instance: target.content.instance,
        };
        tab.focused = pane;
        self.active = Some(tab.id);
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
            .active_tab()
            .filter(|tab| (tab.host, tab.session) == (host, session))
            .or_else(|| {
                self.tabs
                    .iter()
                    .find(|tab| (tab.host, tab.session) == (host, session))
            });
        if let Some(tab) = tab {
            return self.focus(tab.id, tab.focused).map(Some);
        }
        self.active = None;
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
            NavTarget::Tab { tab, pane } => {
                let selected = self
                    .tabs
                    .iter()
                    .find(|candidate| candidate.id == tab)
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
                let matches = |tab: &Tab| (tab.host, tab.session) == (host, proc.session_id);
                let target = self
                    .active_tab()
                    .filter(|tab| matches(tab))
                    .into_iter()
                    .chain(self.tabs.iter().filter(|tab| matches(tab)))
                    .find_map(|tab| {
                        let pane = tab.focused();
                        if pane.content.instance == Some(instance) {
                            return Some((tab.id, pane.id));
                        }
                        let pane = tab
                            .tree
                            .panes()
                            .into_iter()
                            .find(|pane| pane.content.instance == Some(instance))?;
                        Some((tab.id, pane.id))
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
                    .tabs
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
                                || proc.alias.as_deref() == Some(reference.handle.as_str()))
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
        tab: TabId,
        content: PaneContent,
        axis: SplitAxis,
    ) -> Result<HostEffect, ActionError> {
        let target = self
            .tabs
            .iter()
            .find(|candidate| candidate.id == tab)
            .ok_or(ActionError::NoSelection)?;
        let (host, session, anchor) = (target.host, target.session, target.focused);
        catalog
            .session(host, session)
            .ok_or(ActionError::UnknownTarget)?;
        let inherited = self.focused_cwd(catalog, host, session);
        let pane = Self::make_pane(&mut self.next_id, session, content, inherited.as_deref())?;
        let id = pane.id;
        let target = self
            .tabs
            .iter_mut()
            .find(|candidate| candidate.id == tab)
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
        let same_session = |tab: &Tab| (tab.host, tab.session) == (peek.host, session);
        let tab = self
            .active_tab()
            .filter(|tab| same_session(tab))
            .or_else(|| self.tabs.iter().find(|tab| same_session(tab)));
        if let Some(tab) = tab.filter(|_| split) {
            self.split(catalog, tab.id, peek.content, SplitAxis::Horizontal)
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

    fn set_chrome(&mut self, mode: ChromeMode) {
        self.chrome = mode;
        self.overlay = None;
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
            ChromeMode::Stage { .. } => {}
        }
    }

    fn cycle_focus(&mut self, forward: bool) -> Result<HostEffect, ActionError> {
        let tab = self.active_tab().ok_or(ActionError::NoSelection)?;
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
        self.focus(tab.id, panes[next].id)
    }

    fn close_pane(&mut self, catalog: Catalog<'_>) -> Result<Option<HostEffect>, ActionError> {
        let index = self
            .tabs
            .iter()
            .position(|tab| Some(tab.id) == self.active)
            .ok_or(ActionError::NoSelection)?;
        let tab = &mut self.tabs[index];
        let (remaining, pane, restore) = tab
            .tree
            .clone()
            .remove(tab.focused)
            .expect("focused pane is present");
        let closed = ClosedPane {
            tab: tab.id,
            host: tab.host,
            session: tab.session,
            index,
            title: tab.title.clone(),
            pane,
            restore,
        };
        let effect = closed
            .pane
            .content
            .instance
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
            self.tabs.remove(index);
            self.active = self
                .tabs
                .iter()
                .find(|tab| (tab.host, tab.session) == (closed.host, closed.session))
                .map(|tab| tab.id);
            self.empty_session = self
                .active
                .is_none()
                .then_some(SessionAddr::new(closed.host, closed.session));
        }
        self.closed_history.push_front(closed);
        self.closed_history.truncate(CLOSED_HISTORY_LIMIT);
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
        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.id == closed.tab) {
            tab.tree.restore(closed.pane, closed.restore.as_ref());
        } else {
            self.tabs.insert(
                closed.index.min(self.tabs.len()),
                Tab {
                    id: closed.tab,
                    host: closed.host,
                    session: closed.session,
                    title: closed.title,
                    tree: SplitTree::Leaf(closed.pane),
                    focused: id,
                },
            );
        }
        self.focus(closed.tab, id).map(Some)
    }

    fn pane_mut(&mut self, pane: PaneId) -> Result<&mut Pane, ActionError> {
        self.tabs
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
            Action::AllTabs => {
                self.overlay = Some(Overlay::AllTabs);
                None
            }
            Action::RadarToggle => {
                self.toggle_radar();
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
            Action::SetChrome { mode } => {
                self.set_chrome(mode);
                None
            }
            Action::StageToggle => {
                self.set_chrome(if matches!(self.chrome, ChromeMode::Stage { .. }) {
                    ChromeMode::TopTabs
                } else {
                    ChromeMode::Stage { follow: false }
                });
                None
            }
            Action::StageFollow { enabled } => {
                if enabled || matches!(self.chrome, ChromeMode::Stage { .. }) {
                    self.set_chrome(ChromeMode::Stage { follow: enabled });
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
                self.active.ok_or(ActionError::NoSelection)?,
                content,
                SplitAxis::Horizontal,
            )?),
            Action::SplitDown { content } => Some(self.split(
                catalog,
                self.active.ok_or(ActionError::NoSelection)?,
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
                        .and_then(|proc| {
                            AgentModePreset::from_modes(proc.work_mode, proc.access_mode)
                        })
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
