//! RFC-0003 §2: Server-authoritative logical layout (`Session -> Tab -> SplitTree`).

#![forbid(unsafe_code)]

use std::collections::HashSet;

use octoii_core::{ProcId, SessionId};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const LAYOUT_SCHEMA_VERSION: u16 = 1;
pub const MIN_SPLIT_RATIO_PERMILLE: u16 = 100;
pub const MAX_SPLIT_RATIO_PERMILLE: u16 = 900;
pub const DEFAULT_SPLIT_RATIO_PERMILLE: u16 = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TabId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PaneId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitAxis {
    Horizontal,
    Vertical,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SplitNode {
    Pane {
        pane_id: PaneId,
        proc_id: ProcId,
    },
    Split {
        axis: SplitAxis,
        ratio_permille: u16,
        first: Box<SplitNode>,
        second: Box<SplitNode>,
    },
}

impl SplitNode {
    fn contains_pane(&self, target: PaneId) -> bool {
        match self {
            Self::Pane { pane_id, .. } => *pane_id == target,
            Self::Split { first, second, .. } => {
                first.contains_pane(target) || second.contains_pane(target)
            }
        }
    }

    fn flatten_into(&self, out: &mut Vec<(PaneId, ProcId)>) {
        match self {
            Self::Pane { pane_id, proc_id } => out.push((*pane_id, *proc_id)),
            Self::Split { first, second, .. } => {
                first.flatten_into(out);
                second.flatten_into(out);
            }
        }
    }

    fn split_leaf(
        &mut self,
        target: PaneId,
        axis: SplitAxis,
        ratio_permille: u16,
        new_pane_id: PaneId,
        new_proc_id: ProcId,
    ) -> bool {
        match self {
            Self::Pane { pane_id, proc_id } => {
                if *pane_id != target {
                    return false;
                }
                let existing = Self::Pane {
                    pane_id: *pane_id,
                    proc_id: *proc_id,
                };
                let added = Self::Pane {
                    pane_id: new_pane_id,
                    proc_id: new_proc_id,
                };
                *self = Self::Split {
                    axis,
                    ratio_permille,
                    first: Box::new(existing),
                    second: Box::new(added),
                };
                true
            }
            Self::Split { first, second, .. } => {
                first.split_leaf(target, axis, ratio_permille, new_pane_id, new_proc_id)
                    || second.split_leaf(target, axis, ratio_permille, new_pane_id, new_proc_id)
            }
        }
    }

    /// Removes `target` from a non-leaf split tree, promoting its sibling subtree.
    /// Caller must verify `target` is inside `self` and `self` is a `Split`.
    fn remove_pane_promoting_sibling(self, target: PaneId) -> Self {
        match self {
            Self::Pane { .. } => self,
            Self::Split {
                axis,
                ratio_permille,
                first,
                second,
            } => {
                if matches!(&*first, Self::Pane { pane_id, .. } if *pane_id == target) {
                    return *second;
                }
                if matches!(&*second, Self::Pane { pane_id, .. } if *pane_id == target) {
                    return *first;
                }
                if first.contains_pane(target) {
                    Self::Split {
                        axis,
                        ratio_permille,
                        first: Box::new(first.remove_pane_promoting_sibling(target)),
                        second,
                    }
                } else {
                    Self::Split {
                        axis,
                        ratio_permille,
                        first,
                        second: Box::new(second.remove_pane_promoting_sibling(target)),
                    }
                }
            }
        }
    }

    /// Resizes the innermost `Split` whose `first` subtree contains `target_pane_in_first`.
    fn resize_split_for_first_pane(
        &mut self,
        target_pane_in_first: PaneId,
        new_ratio: u16,
    ) -> bool {
        let Self::Split {
            ratio_permille,
            first,
            second,
            ..
        } = self
        else {
            return false;
        };

        if first.contains_pane(target_pane_in_first) {
            // Prefer the deepest split inside `first` whose `first` child owns the pane.
            if !first.resize_split_for_first_pane(target_pane_in_first, new_ratio) {
                *ratio_permille = new_ratio;
            }
            return true;
        }

        second.resize_split_for_first_pane(target_pane_in_first, new_ratio)
    }

    fn collect_panes_and_validate(
        &self,
        tab_panes: &mut HashSet<PaneId>,
        global_panes: &mut HashSet<PaneId>,
    ) -> Result<(), LayoutError> {
        match self {
            Self::Pane { pane_id, .. } => {
                if !global_panes.insert(*pane_id) {
                    return Err(LayoutError::DuplicatePaneId(*pane_id));
                }
                tab_panes.insert(*pane_id);
                Ok(())
            }
            Self::Split {
                ratio_permille,
                first,
                second,
                ..
            } => {
                validate_ratio(*ratio_permille)?;
                first.collect_panes_and_validate(tab_panes, global_panes)?;
                second.collect_panes_and_validate(tab_panes, global_panes)?;
                Ok(())
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabLayout {
    pub id: TabId,
    pub title: String,
    pub root: SplitNode,
    pub active_pane: PaneId,
    pub zoomed_pane: Option<PaneId>,
}

impl TabLayout {
    /// Flattens the tab's binary split tree in left-to-right / top-to-bottom order
    /// for single-pane mobile swipe projection (RFC-0005 §5).
    pub fn flatten_panes(&self) -> Vec<(PaneId, ProcId)> {
        let mut panes = Vec::new();
        self.root.flatten_into(&mut panes);
        panes
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionLayout {
    pub schema_version: u16,
    pub session_id: SessionId,
    pub tabs: Vec<TabLayout>,
    pub active_tab: Option<TabId>,
    pub next_tab_id: u64,
    pub next_pane_id: u64,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum LayoutError {
    #[error("tab {0:?} not found")]
    TabNotFound(TabId),

    #[error("pane {pane_id:?} not found in tab {tab_id:?}")]
    PaneNotFound { tab_id: TabId, pane_id: PaneId },

    #[error(
        "split ratio {0} permille out of allowed range {MIN_SPLIT_RATIO_PERMILLE}..={MAX_SPLIT_RATIO_PERMILLE}"
    )]
    InvalidSplitRatio(u16),

    #[error("tab target index {index} out of bounds for {len} tabs")]
    InvalidTabIndex { index: usize, len: usize },

    #[error("pane {pane_id:?} is not in the first child of any split in tab {tab_id:?}")]
    SplitNotFoundForPane { tab_id: TabId, pane_id: PaneId },

    #[error("duplicate tab id {0:?}")]
    DuplicateTabId(TabId),

    #[error("duplicate pane id {0:?}")]
    DuplicatePaneId(PaneId),

    #[error("dangling active_tab {0:?}")]
    DanglingActiveTab(TabId),

    #[error("active_tab must be set when tabs is non-empty")]
    MissingActiveTab,

    #[error("dangling active_pane {pane_id:?} in tab {tab_id:?}")]
    DanglingActivePane { tab_id: TabId, pane_id: PaneId },

    #[error("dangling zoomed_pane {pane_id:?} in tab {tab_id:?}")]
    DanglingZoomedPane { tab_id: TabId, pane_id: PaneId },

    #[error("unsupported layout schema version {0} (expected {LAYOUT_SCHEMA_VERSION})")]
    UnsupportedSchemaVersion(u16),

    #[error("layout metadata JSON error: {0}")]
    MetadataCodec(String),
}

impl SessionLayout {
    pub fn new(session_id: SessionId) -> Self {
        Self {
            schema_version: LAYOUT_SCHEMA_VERSION,
            session_id,
            tabs: Vec::new(),
            active_tab: None,
            next_tab_id: 1,
            next_pane_id: 1,
        }
    }

    pub fn open_tab(&mut self, title: impl Into<String>, proc_id: ProcId) -> (TabId, PaneId) {
        let tab_id = self.allocate_tab_id();
        let pane_id = self.allocate_pane_id();
        self.tabs.push(TabLayout {
            id: tab_id,
            title: title.into(),
            root: SplitNode::Pane { pane_id, proc_id },
            active_pane: pane_id,
            zoomed_pane: None,
        });
        self.active_tab = Some(tab_id);
        (tab_id, pane_id)
    }

    pub fn close_tab(&mut self, tab_id: TabId) -> Result<(), LayoutError> {
        let pos = self
            .tabs
            .iter()
            .position(|t| t.id == tab_id)
            .ok_or(LayoutError::TabNotFound(tab_id))?;
        self.tabs.remove(pos);

        if self.tabs.is_empty() {
            self.active_tab = None;
        } else if self.active_tab == Some(tab_id) {
            let next_idx = if pos < self.tabs.len() { pos } else { pos - 1 };
            self.active_tab = Some(self.tabs[next_idx].id);
        }
        Ok(())
    }

    pub fn rename_tab(
        &mut self,
        tab_id: TabId,
        title: impl Into<String>,
    ) -> Result<(), LayoutError> {
        let tab = self.find_tab_mut(tab_id)?;
        tab.title = title.into();
        Ok(())
    }

    pub fn focus_tab(&mut self, tab_id: TabId) -> Result<(), LayoutError> {
        if !self.tabs.iter().any(|t| t.id == tab_id) {
            return Err(LayoutError::TabNotFound(tab_id));
        }
        self.active_tab = Some(tab_id);
        Ok(())
    }

    pub fn reorder_tab(&mut self, tab_id: TabId, new_index: usize) -> Result<(), LayoutError> {
        let old_index = self
            .tabs
            .iter()
            .position(|t| t.id == tab_id)
            .ok_or(LayoutError::TabNotFound(tab_id))?;
        if new_index >= self.tabs.len() {
            return Err(LayoutError::InvalidTabIndex {
                index: new_index,
                len: self.tabs.len(),
            });
        }
        if old_index != new_index {
            let tab = self.tabs.remove(old_index);
            self.tabs.insert(new_index, tab);
        }
        Ok(())
    }

    pub fn split_pane(
        &mut self,
        tab_id: TabId,
        target_pane: PaneId,
        axis: SplitAxis,
        ratio_permille: u16,
        new_proc_id: ProcId,
    ) -> Result<PaneId, LayoutError> {
        validate_ratio(ratio_permille)?;
        if !self
            .tabs
            .iter()
            .find(|t| t.id == tab_id)
            .ok_or(LayoutError::TabNotFound(tab_id))?
            .root
            .contains_pane(target_pane)
        {
            return Err(LayoutError::PaneNotFound {
                tab_id,
                pane_id: target_pane,
            });
        }

        let new_pane_id = self.allocate_pane_id();
        let tab = self.find_tab_mut(tab_id)?;
        let did_split =
            tab.root
                .split_leaf(target_pane, axis, ratio_permille, new_pane_id, new_proc_id);
        debug_assert!(did_split);
        tab.active_pane = new_pane_id;
        tab.zoomed_pane = None;
        Ok(new_pane_id)
    }

    pub fn close_pane(&mut self, tab_id: TabId, pane_id: PaneId) -> Result<(), LayoutError> {
        let tab_idx = self
            .tabs
            .iter()
            .position(|t| t.id == tab_id)
            .ok_or(LayoutError::TabNotFound(tab_id))?;

        if !self.tabs[tab_idx].root.contains_pane(pane_id) {
            return Err(LayoutError::PaneNotFound { tab_id, pane_id });
        }

        if matches!(&self.tabs[tab_idx].root, SplitNode::Pane { .. }) {
            return self.close_tab(tab_id);
        }

        let flat_before = self.tabs[tab_idx].flatten_panes();
        let removed_pos = flat_before
            .iter()
            .position(|(pid, _)| *pid == pane_id)
            .expect("verified pane_id exists");
        let replacement_active = if removed_pos + 1 < flat_before.len() {
            flat_before[removed_pos + 1].0
        } else {
            flat_before[removed_pos - 1].0
        };

        let tab = &mut self.tabs[tab_idx];
        let old_root = std::mem::replace(
            &mut tab.root,
            SplitNode::Pane {
                pane_id,
                proc_id: ProcId([0; 16]),
            },
        );
        tab.root = old_root.remove_pane_promoting_sibling(pane_id);

        if tab.active_pane == pane_id {
            tab.active_pane = replacement_active;
        }
        if tab.zoomed_pane == Some(pane_id) {
            tab.zoomed_pane = None;
        }
        Ok(())
    }

    pub fn focus_pane(&mut self, tab_id: TabId, pane_id: PaneId) -> Result<(), LayoutError> {
        let tab = self.find_tab_mut(tab_id)?;
        if !tab.root.contains_pane(pane_id) {
            return Err(LayoutError::PaneNotFound { tab_id, pane_id });
        }
        tab.active_pane = pane_id;
        Ok(())
    }

    pub fn resize_split(
        &mut self,
        tab_id: TabId,
        target_pane_in_first: PaneId,
        ratio_permille: u16,
    ) -> Result<(), LayoutError> {
        validate_ratio(ratio_permille)?;
        let tab = self.find_tab_mut(tab_id)?;
        if !tab.root.contains_pane(target_pane_in_first) {
            return Err(LayoutError::PaneNotFound {
                tab_id,
                pane_id: target_pane_in_first,
            });
        }
        if !tab
            .root
            .resize_split_for_first_pane(target_pane_in_first, ratio_permille)
        {
            return Err(LayoutError::SplitNotFoundForPane {
                tab_id,
                pane_id: target_pane_in_first,
            });
        }
        Ok(())
    }

    pub fn toggle_zoom(
        &mut self,
        tab_id: TabId,
        pane_id: PaneId,
    ) -> Result<Option<PaneId>, LayoutError> {
        let tab = self.find_tab_mut(tab_id)?;
        if !tab.root.contains_pane(pane_id) {
            return Err(LayoutError::PaneNotFound { tab_id, pane_id });
        }
        tab.zoomed_pane = if tab.zoomed_pane == Some(pane_id) {
            None
        } else {
            Some(pane_id)
        };
        Ok(tab.zoomed_pane)
    }

    /// Removes all panes referencing `proc_id` across all tabs, returning the count removed.
    pub fn remove_proc(&mut self, proc_id: ProcId) -> usize {
        let targets: Vec<(TabId, PaneId)> = self
            .tabs
            .iter()
            .flat_map(|tab| {
                tab.flatten_panes()
                    .into_iter()
                    .filter(move |(_, pid)| *pid == proc_id)
                    .map(move |(pane_id, _)| (tab.id, pane_id))
            })
            .collect();

        let mut removed = 0;
        for (tab_id, pane_id) in targets {
            if self.close_pane(tab_id, pane_id).is_ok() {
                removed += 1;
            }
        }
        removed
    }

    /// Validates all layout invariants: schema version, unique TabId/PaneId,
    /// valid `active_tab`/`active_pane`/`zoomed_pane`, and split ratios within `100..=900`.
    pub fn validate(&self) -> Result<(), LayoutError> {
        if self.schema_version != LAYOUT_SCHEMA_VERSION {
            return Err(LayoutError::UnsupportedSchemaVersion(self.schema_version));
        }

        let mut tab_ids = HashSet::with_capacity(self.tabs.len());
        let mut global_panes = HashSet::new();

        for tab in &self.tabs {
            if !tab_ids.insert(tab.id) {
                return Err(LayoutError::DuplicateTabId(tab.id));
            }
            let mut tab_panes = HashSet::new();
            tab.root
                .collect_panes_and_validate(&mut tab_panes, &mut global_panes)?;

            if !tab_panes.contains(&tab.active_pane) {
                return Err(LayoutError::DanglingActivePane {
                    tab_id: tab.id,
                    pane_id: tab.active_pane,
                });
            }
            if let Some(zoomed) = tab.zoomed_pane
                && !tab_panes.contains(&zoomed)
            {
                return Err(LayoutError::DanglingZoomedPane {
                    tab_id: tab.id,
                    pane_id: zoomed,
                });
            }
        }

        if self.tabs.is_empty() {
            if let Some(id) = self.active_tab {
                return Err(LayoutError::DanglingActiveTab(id));
            }
        } else {
            let Some(active) = self.active_tab else {
                return Err(LayoutError::MissingActiveTab);
            };
            if !tab_ids.contains(&active) {
                return Err(LayoutError::DanglingActiveTab(active));
            }
        }

        Ok(())
    }

    /// Validates and serializes this `SessionLayout` as JSON for `Ring0Session.metadata`.
    pub fn to_metadata_bytes(&self) -> Result<Vec<u8>, LayoutError> {
        self.validate()?;
        serde_json::to_vec(self).map_err(|e| LayoutError::MetadataCodec(e.to_string()))
    }

    /// Deserializes JSON metadata into `SessionLayout`, checking `schema_version == 1` and invariants.
    pub fn from_metadata_bytes(bytes: &[u8]) -> Result<Self, LayoutError> {
        let layout: Self =
            serde_json::from_slice(bytes).map_err(|e| LayoutError::MetadataCodec(e.to_string()))?;
        layout.validate()?;
        Ok(layout)
    }

    fn find_tab_mut(&mut self, tab_id: TabId) -> Result<&mut TabLayout, LayoutError> {
        self.tabs
            .iter_mut()
            .find(|t| t.id == tab_id)
            .ok_or(LayoutError::TabNotFound(tab_id))
    }

    fn allocate_tab_id(&mut self) -> TabId {
        loop {
            let raw = if self.next_tab_id == 0 {
                1
            } else {
                self.next_tab_id
            };
            let candidate = TabId(raw);
            self.next_tab_id = raw.wrapping_add(1).max(1);
            if !self.tabs.iter().any(|t| t.id == candidate) {
                return candidate;
            }
        }
    }

    fn allocate_pane_id(&mut self) -> PaneId {
        loop {
            let raw = if self.next_pane_id == 0 {
                1
            } else {
                self.next_pane_id
            };
            let candidate = PaneId(raw);
            self.next_pane_id = raw.wrapping_add(1).max(1);
            if !self.tabs.iter().any(|t| t.root.contains_pane(candidate)) {
                return candidate;
            }
        }
    }
}

fn validate_ratio(ratio_permille: u16) -> Result<(), LayoutError> {
    if !(MIN_SPLIT_RATIO_PERMILLE..=MAX_SPLIT_RATIO_PERMILLE).contains(&ratio_permille) {
        return Err(LayoutError::InvalidSplitRatio(ratio_permille));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sid(n: u8) -> SessionId {
        SessionId([n; 16])
    }

    fn pid(n: u8) -> ProcId {
        ProcId([n; 16])
    }

    #[test]
    fn open_rename_focus_reorder_and_close_tabs_maintains_active_tab() {
        let mut layout = SessionLayout::new(sid(1));
        assert_eq!(layout.schema_version, 1);
        assert_eq!(layout.active_tab, None);
        layout.validate().unwrap();

        let (t1, _) = layout.open_tab("shell", pid(1));
        let (t2, _) = layout.open_tab("agent", pid(2));
        let (t3, _) = layout.open_tab("logs", pid(3));
        assert_eq!(layout.active_tab, Some(t3));

        layout.rename_tab(t2, "coder").unwrap();
        assert_eq!(layout.tabs[1].title, "coder");

        layout.focus_tab(t1).unwrap();
        assert_eq!(layout.active_tab, Some(t1));

        // Reorder t3 from index 2 to index 0
        layout.reorder_tab(t3, 0).unwrap();
        assert_eq!(
            layout.tabs.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![t3, t1, t2]
        );
        assert!(matches!(
            layout.reorder_tab(t1, 99),
            Err(LayoutError::InvalidTabIndex { index: 99, len: 3 })
        ));

        // Close active tab t1 (index 1) -> selects adjacent tab t2 (shifted to index 1)
        layout.close_tab(t1).unwrap();
        assert_eq!(layout.active_tab, Some(t2));

        // Close active tab t2 (last index 1) -> selects previous adjacent tab t3
        layout.close_tab(t2).unwrap();
        assert_eq!(layout.active_tab, Some(t3));

        // Close final tab -> active_tab becomes None
        layout.close_tab(t3).unwrap();
        assert_eq!(layout.active_tab, None);
        assert!(layout.tabs.is_empty());
        layout.validate().unwrap();
    }

    #[test]
    fn split_resize_zoom_flatten_and_close_panes_including_last_pane() {
        let mut layout = SessionLayout::new(sid(2));
        let (t1, p1) = layout.open_tab("main", pid(10));

        // Zoom p1, then split p1 -> zoom must clear and focus must shift to p2
        assert_eq!(layout.toggle_zoom(t1, p1).unwrap(), Some(p1));
        let p2 = layout
            .split_pane(t1, p1, SplitAxis::Horizontal, 600, pid(20))
            .unwrap();
        assert_eq!(layout.tabs[0].zoomed_pane, None);
        assert_eq!(layout.tabs[0].active_pane, p2);

        // Split p2 vertically into (p2, p3), and split p1 vertically into (p1, p4)
        let p3 = layout
            .split_pane(t1, p2, SplitAxis::Vertical, 300, pid(30))
            .unwrap();
        let p4 = layout
            .split_pane(t1, p1, SplitAxis::Vertical, 450, pid(40))
            .unwrap();

        // Mobile flattening order: left-to-right / top-to-bottom => [p1, p4, p2, p3]
        assert_eq!(
            layout.tabs[0].flatten_panes(),
            vec![(p1, pid(10)), (p4, pid(40)), (p2, pid(20)), (p3, pid(30))]
        );

        // Resize innermost split where p1 is first (split of p1/p4 -> 700),
        // and outer horizontal split where p4 is in first (root -> 250).
        layout.resize_split(t1, p1, 700).unwrap();
        layout.resize_split(t1, p4, 250).unwrap();
        // Rightmost leaf p3 is never in `first` of any split
        assert!(matches!(
            layout.resize_split(t1, p3, 500),
            Err(LayoutError::SplitNotFoundForPane { .. })
        ));
        // Invalid ratio rejected
        assert_eq!(
            layout.resize_split(t1, p1, 99),
            Err(LayoutError::InvalidSplitRatio(99))
        );
        assert_eq!(
            layout.split_pane(t1, p1, SplitAxis::Horizontal, 901, pid(99)),
            Err(LayoutError::InvalidSplitRatio(901))
        );

        let SplitNode::Split {
            ratio_permille: outer_ratio,
            first,
            ..
        } = &layout.tabs[0].root
        else {
            panic!("expected root split");
        };
        assert_eq!(*outer_ratio, 250);
        let SplitNode::Split {
            ratio_permille: inner_ratio,
            ..
        } = &**first
        else {
            panic!("expected inner split");
        };
        assert_eq!(*inner_ratio, 700);

        // Focus & zoom p2, then close p2 -> sibling p3 promoted, active switches to p3, zoom clears
        layout.focus_pane(t1, p2).unwrap();
        assert_eq!(layout.toggle_zoom(t1, p2).unwrap(), Some(p2));
        layout.close_pane(t1, p2).unwrap();
        assert_eq!(layout.tabs[0].zoomed_pane, None);
        assert_eq!(layout.tabs[0].active_pane, p3);
        assert_eq!(
            layout.tabs[0].flatten_panes(),
            vec![(p1, pid(10)), (p4, pid(40)), (p3, pid(30))]
        );

        // remove_proc cleans up matching proc across tabs, closing last pane removes its tab too
        let (t2, _p5) = layout.open_tab("extra", pid(30));
        assert_eq!(layout.remove_proc(pid(30)), 2);
        assert_eq!(layout.tabs.len(), 1);
        assert_eq!(layout.tabs[0].id, t1);
        assert!(matches!(
            layout.focus_tab(t2),
            Err(LayoutError::TabNotFound(_))
        ));

        // Closing p4 leaves only p1; closing p1 closes tab t1
        layout.close_pane(t1, p4).unwrap();
        layout.close_pane(t1, p1).unwrap();
        assert!(layout.tabs.is_empty());
        assert_eq!(layout.active_tab, None);
        layout.validate().unwrap();
    }

    #[test]
    fn metadata_roundtrip_and_validate_rejects_corrupt_invariants() {
        let mut layout = SessionLayout::new(sid(7));
        let (t1, p1) = layout.open_tab("work", pid(1));
        let p2 = layout
            .split_pane(t1, p1, SplitAxis::Vertical, 500, pid(2))
            .unwrap();
        layout.toggle_zoom(t1, p2).unwrap();

        let bytes = layout.to_metadata_bytes().unwrap();
        let decoded = SessionLayout::from_metadata_bytes(&bytes).unwrap();
        assert_eq!(decoded, layout);

        // Bad schema_version rejected
        let mut bad_ver = layout.clone();
        bad_ver.schema_version = 99;
        assert_eq!(
            bad_ver.validate(),
            Err(LayoutError::UnsupportedSchemaVersion(99))
        );
        let bad_json = serde_json::to_vec(&bad_ver).unwrap();
        assert_eq!(
            SessionLayout::from_metadata_bytes(&bad_json),
            Err(LayoutError::UnsupportedSchemaVersion(99))
        );

        // Dangling active_tab rejected
        let mut bad_active_tab = layout.clone();
        bad_active_tab.active_tab = Some(TabId(999));
        assert_eq!(
            bad_active_tab.validate(),
            Err(LayoutError::DanglingActiveTab(TabId(999)))
        );

        // Dangling active_pane rejected
        let mut bad_active_pane = layout.clone();
        bad_active_pane.tabs[0].active_pane = PaneId(999);
        assert_eq!(
            bad_active_pane.validate(),
            Err(LayoutError::DanglingActivePane {
                tab_id: t1,
                pane_id: PaneId(999),
            })
        );

        // Dangling zoomed_pane rejected
        let mut bad_zoom = layout.clone();
        bad_zoom.tabs[0].zoomed_pane = Some(PaneId(888));
        assert_eq!(
            bad_zoom.validate(),
            Err(LayoutError::DanglingZoomedPane {
                tab_id: t1,
                pane_id: PaneId(888),
            })
        );

        // Duplicate pane ID across tabs rejected
        let mut dup_pane = layout.clone();
        dup_pane.tabs.push(TabLayout {
            id: TabId(2),
            title: "dup".to_string(),
            root: SplitNode::Pane {
                pane_id: p1,
                proc_id: pid(3),
            },
            active_pane: p1,
            zoomed_pane: None,
        });
        assert_eq!(dup_pane.validate(), Err(LayoutError::DuplicatePaneId(p1)));

        // Out-of-range split ratio rejected
        let mut bad_ratio = layout.clone();
        if let SplitNode::Split { ratio_permille, .. } = &mut bad_ratio.tabs[0].root {
            *ratio_permille = 50;
        }
        assert_eq!(
            bad_ratio.validate(),
            Err(LayoutError::InvalidSplitRatio(50))
        );

        // Missing active_tab when non-empty and duplicate tab ID rejected
        let mut missing_active = layout.clone();
        missing_active.active_tab = None;
        assert_eq!(missing_active.validate(), Err(LayoutError::MissingActiveTab));

        let mut dup_tab = layout;
        dup_tab.tabs.push(TabLayout {
            id: t1,
            title: "dup-tab".to_string(),
            root: SplitNode::Pane {
                pane_id: PaneId(99),
                proc_id: pid(9),
            },
            active_pane: PaneId(99),
            zoomed_pane: None,
        });
        assert_eq!(dup_tab.validate(), Err(LayoutError::DuplicateTabId(t1)));

        // Invalid JSON metadata rejected cleanly
        assert!(matches!(
            SessionLayout::from_metadata_bytes(b"{not-json"),
            Err(LayoutError::MetadataCodec(_))
        ));
    }

    #[test]
    fn non_active_tab_close_zoom_toggle_off_and_noop_remove_proc() {
        let mut layout = SessionLayout::new(sid(9));
        let (t1, p1) = layout.open_tab("a", pid(1));
        let (t2, _p2) = layout.open_tab("b", pid(2));
        assert_eq!(layout.active_tab, Some(t2));

        // Closing non-active t1 keeps active_tab on t2
        layout.close_tab(t1).unwrap();
        assert_eq!(layout.active_tab, Some(t2));
        assert!(matches!(
            layout.close_pane(t1, p1),
            Err(LayoutError::TabNotFound(_))
        ));

        // Toggle zoom on then off
        let p2 = layout.tabs[0].active_pane;
        assert_eq!(layout.toggle_zoom(t2, p2).unwrap(), Some(p2));
        assert_eq!(layout.toggle_zoom(t2, p2).unwrap(), None);

        // Removing unknown proc is a clean no-op
        assert_eq!(layout.remove_proc(pid(250)), 0);
        layout.validate().unwrap();
    }
}
