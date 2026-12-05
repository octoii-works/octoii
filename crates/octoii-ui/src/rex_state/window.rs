use std::collections::{BTreeMap, VecDeque};

use octoii_core::proc_kernel::ProcInstance;

use super::{
    CLOSED_HISTORY_LIMIT, CommandEffect, CommandError, NavLayout, Overlay, Pane, PaneId,
    PaneTarget, Peek, ProcTarget, RadarFilter, SessionKey, SplitTree, Tab, TabId, TabTarget,
    split::RestorePoint,
};

struct ClosedPane {
    tab: TabTarget,
    tab_index: usize,
    title: Option<String>,
    pane: Pane,
    restore: Option<RestorePoint>,
}

#[derive(Default)]
pub struct WindowState {
    pub(super) nav: NavLayout,
    pub(super) overlay: Option<Overlay>,
    pub(super) selection: Option<SessionKey>,
    pub(super) active_tab: Option<TabId>,
    pub(super) focused_pane: Option<PaneId>,
    pub(super) zoomed_pane: Option<PaneId>,
    pub(super) peek: Option<Peek>,
    pub(super) tabs: BTreeMap<SessionKey, Vec<Tab>>,
    closed_history: VecDeque<ClosedPane>,
    pub(super) filter: RadarFilter,
}

impl WindowState {
    pub fn nav(&self) -> NavLayout {
        self.nav
    }
    pub fn overlay(&self) -> Option<Overlay> {
        self.overlay
    }
    pub fn selected_session(&self) -> Option<SessionKey> {
        self.selection
    }
    pub fn active_tab(&self) -> Option<TabId> {
        self.active_tab
    }
    pub fn focused_pane(&self) -> Option<PaneId> {
        self.focused_pane
    }
    pub fn zoomed_pane(&self) -> Option<PaneId> {
        self.zoomed_pane
    }
    pub fn peek(&self) -> Option<&Peek> {
        self.peek.as_ref()
    }
    pub fn closed_count(&self) -> usize {
        self.closed_history.len()
    }
    pub fn radar_filter(&self) -> &RadarFilter {
        &self.filter
    }

    pub fn tabs(&self, session: SessionKey) -> &[Tab] {
        self.tabs.get(&session).map_or(&[], Vec::as_slice)
    }

    pub fn pane_dimmed(&self, pane: PaneId) -> bool {
        self.active()
            .is_some_and(|tab| tab.tree.pane(pane).is_some())
            && self.focused_pane != Some(pane)
    }

    pub(super) fn active_target(&self) -> Result<TabTarget, CommandError> {
        Ok(TabTarget {
            session: self.selection.ok_or(CommandError::NoSelection)?,
            tab: self.active_tab.ok_or(CommandError::NoSelection)?,
        })
    }

    pub(super) fn active(&self) -> Option<&Tab> {
        let key = self.active_target().ok()?;
        self.tabs(key.session).iter().find(|tab| tab.id == key.tab)
    }

    pub(super) fn active_mut(&mut self) -> Result<&mut Tab, CommandError> {
        let key = self.active_target()?;
        self.tabs
            .get_mut(&key.session)
            .and_then(|tabs| tabs.iter_mut().find(|tab| tab.id == key.tab))
            .ok_or(CommandError::NoSelection)
    }

    pub(super) fn focused(&self) -> Option<&Pane> {
        self.active()?.tree.pane(self.focused_pane?)
    }

    pub(super) fn preferred_proc_panes(
        &self,
        session: SessionKey,
    ) -> BTreeMap<ProcInstance, PaneTarget> {
        let active = self.active_target().ok();
        let mut panes = BTreeMap::<_, PaneTarget>::new();
        for tab in self.tabs(session) {
            let tab_target = TabTarget {
                session,
                tab: tab.id,
            };
            for pane in tab.tree.panes() {
                let Some(instance) = pane.content.instance else {
                    continue;
                };
                let target = PaneTarget {
                    tab: tab_target,
                    pane: pane.id,
                };
                let preferred = panes.entry(instance).or_insert(target);
                if active == Some(tab_target)
                    && (Some(preferred.tab) != active || self.focused_pane == Some(pane.id))
                {
                    *preferred = target;
                }
            }
        }
        panes
    }

    pub(super) fn find_proc(&self, target: ProcTarget) -> Option<PaneTarget> {
        self.preferred_proc_panes(target.session)
            .get(&target.instance)
            .copied()
    }

    pub(super) fn focus(&mut self, target: PaneTarget) -> Result<CommandEffect, CommandError> {
        if !self
            .tabs(target.tab.session)
            .iter()
            .any(|tab| tab.id == target.tab.tab && tab.tree.pane(target.pane).is_some())
        {
            return Err(CommandError::UnknownTarget);
        }
        if self.selection != Some(target.tab.session) {
            self.peek = None;
        }
        if self.zoomed_pane != Some(target.pane) {
            self.zoomed_pane = None;
        }
        self.selection = Some(target.tab.session);
        self.active_tab = Some(target.tab.tab);
        self.focused_pane = Some(target.pane);
        self.overlay = None;
        Ok(CommandEffect::FocusPane {
            host: target.tab.session.host,
            session: target.tab.session.session,
            tab: target.tab.tab,
            pane: target.pane,
        })
    }

    pub(super) fn activate_tab(
        &mut self,
        target: TabTarget,
    ) -> Result<CommandEffect, CommandError> {
        let tab = self
            .tabs(target.session)
            .iter()
            .find(|tab| tab.id == target.tab)
            .ok_or(CommandError::UnknownTarget)?;
        let pane = self
            .focused_pane
            .filter(|id| tab.tree.pane(*id).is_some())
            .unwrap_or_else(|| tab.tree.first_pane());
        self.focus(PaneTarget { tab: target, pane })
    }

    pub(super) fn select_session(
        &mut self,
        session: SessionKey,
    ) -> Result<CommandEffect, CommandError> {
        if let Some(tab) = self
            .tabs(session)
            .iter()
            .find(|tab| self.selection == Some(session) && self.active_tab == Some(tab.id))
            .or_else(|| self.tabs(session).first())
        {
            return self.activate_tab(TabTarget {
                session,
                tab: tab.id,
            });
        }
        if self.selection != Some(session) {
            self.peek = None;
        }
        self.selection = Some(session);
        self.active_tab = None;
        self.focused_pane = None;
        self.zoomed_pane = None;
        self.overlay = None;
        Ok(CommandEffect::SessionSelected(session))
    }

    pub(super) fn cycle_focus(&mut self, forward: bool) -> Result<CommandEffect, CommandError> {
        let tab = self.active_target()?;
        let panes = self.active().ok_or(CommandError::NoSelection)?.tree.panes();
        let index = panes
            .iter()
            .position(|pane| Some(pane.id) == self.focused_pane)
            .ok_or(CommandError::NoSelection)?;
        let next = if forward {
            (index + 1) % panes.len()
        } else {
            (index + panes.len() - 1) % panes.len()
        };
        self.focus(PaneTarget {
            tab,
            pane: panes[next].id,
        })
    }

    pub(super) fn close(&mut self) -> Result<CommandEffect, CommandError> {
        let key = self.active_target()?;
        let focused = self.focused_pane.ok_or(CommandError::NoSelection)?;
        let tabs = self
            .tabs
            .get_mut(&key.session)
            .ok_or(CommandError::NoSelection)?;
        let index = tabs
            .iter()
            .position(|tab| tab.id == key.tab)
            .ok_or(CommandError::NoSelection)?;
        let tab = &mut tabs[index];
        let (remaining, pane, restore) = tab
            .tree
            .clone()
            .remove(focused)
            .ok_or(CommandError::NoSelection)?;
        let title = tab.title.clone();
        if let Some(tree) = remaining {
            tab.tree = tree;
        } else {
            tabs.remove(index);
            self.active_tab = tabs
                .get(index.min(tabs.len().saturating_sub(1)))
                .map(|tab| tab.id);
        }
        self.closed_history.push_front(ClosedPane {
            tab: key,
            tab_index: index,
            title,
            pane,
            restore,
        });
        self.closed_history.truncate(CLOSED_HISTORY_LIMIT);
        self.focused_pane = self.active().map(|tab| tab.tree.first_pane());
        self.zoomed_pane = None;
        Ok(CommandEffect::PaneClosed(focused))
    }

    pub(super) fn undo_close(&mut self) -> Result<CommandEffect, CommandError> {
        let Some(closed) = self.closed_history.pop_front() else {
            return Ok(CommandEffect::None);
        };
        let pane = closed.pane.id;
        let tabs = self.tabs.entry(closed.tab.session).or_default();
        if let Some(tab) = tabs.iter_mut().find(|tab| tab.id == closed.tab.tab) {
            tab.tree.restore(closed.pane, closed.restore.as_ref());
        } else {
            tabs.insert(
                closed.tab_index.min(tabs.len()),
                Tab {
                    id: closed.tab.tab,
                    title: closed.title,
                    tree: SplitTree::Leaf(closed.pane),
                },
            );
        }
        self.focus(PaneTarget {
            tab: closed.tab,
            pane,
        })
    }
}
