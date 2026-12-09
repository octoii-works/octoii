//! Pure client-side Ghostty/Rex unrestricted split tree, pane zoom, and tabs.
//!
//! Zero layout concepts leak into `octoii-daemon` or `octoii-host`: every leaf
//! pane independently borrows ref-counted handles from `AppHost`.

pub(crate) mod pane;

use std::fmt;

use octoii_core::{ProcInstance, SessionId};

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct PaneId(pub u64);

impl fmt::Display for PaneId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "pane-{}", self.0)
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct SplitId(pub u64);

impl fmt::Display for SplitId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "split-{}", self.0)
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct TabId(pub u64);

impl fmt::Display for TabId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "tab-{}", self.0)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SplitAxis {
    /// Side-by-side panes (left | right).
    Horizontal,
    /// Stacked panes (top / bottom).
    Vertical,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FocusDir {
    Left,
    Right,
    Up,
    Down,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PaneContent {
    #[default]
    Empty,
    Thread {
        session: SessionId,
        focus_proc: Option<ProcInstance>,
    },
    Terminal {
        session: SessionId,
        target: ProcInstance,
    },
    Diff {
        session: SessionId,
        target: Option<ProcInstance>,
    },
    ProcTree {
        session: SessionId,
    },
}

impl PaneContent {
    pub fn session(self) -> Option<SessionId> {
        match self {
            Self::Empty => None,
            Self::Thread { session, .. }
            | Self::Terminal { session, .. }
            | Self::Diff { session, .. }
            | Self::ProcTree { session } => Some(session),
        }
    }

    pub fn kind_label(self) -> &'static str {
        match self {
            Self::Empty => "Workspace",
            Self::Thread { .. } => "Thread",
            Self::Terminal { .. } => "Terminal",
            Self::Diff { .. } => "Changes",
            Self::ProcTree { .. } => "Procs",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum SplitNode {
    Leaf {
        id: PaneId,
        content: PaneContent,
    },
    Split {
        id: SplitId,
        axis: SplitAxis,
        ratio: f32,
        first: Box<SplitNode>,
        second: Box<SplitNode>,
    },
}

impl SplitNode {
    pub fn leaf_count(&self) -> usize {
        match self {
            Self::Leaf { .. } => 1,
            Self::Split { first, second, .. } => first.leaf_count() + second.leaf_count(),
        }
    }

    pub fn first_leaf(&self) -> PaneId {
        match self {
            Self::Leaf { id, .. } => *id,
            Self::Split { first, .. } => first.first_leaf(),
        }
    }

    pub fn contains(&self, target: PaneId) -> bool {
        match self {
            Self::Leaf { id, .. } => *id == target,
            Self::Split { first, second, .. } => first.contains(target) || second.contains(target),
        }
    }

    pub fn content(&self, target: PaneId) -> Option<PaneContent> {
        match self {
            Self::Leaf { id, content } if *id == target => Some(*content),
            Self::Leaf { .. } => None,
            Self::Split { first, second, .. } => {
                first.content(target).or_else(|| second.content(target))
            }
        }
    }

    pub fn set_content(&mut self, target: PaneId, next: PaneContent) -> bool {
        match self {
            Self::Leaf { id, content } if *id == target => {
                *content = next;
                true
            }
            Self::Leaf { .. } => false,
            Self::Split { first, second, .. } => {
                first.set_content(target, next) || second.set_content(target, next)
            }
        }
    }

    pub fn set_ratio(&mut self, target: SplitId, ratio: f32) -> bool {
        match self {
            Self::Leaf { .. } => false,
            Self::Split {
                id,
                ratio: current,
                first,
                second,
                ..
            } => {
                if *id == target {
                    *current = ratio.clamp(0.15, 0.85);
                    true
                } else {
                    first.set_ratio(target, ratio) || second.set_ratio(target, ratio)
                }
            }
        }
    }

    fn split_leaf(
        &mut self,
        target: PaneId,
        axis: SplitAxis,
        split_id: SplitId,
        new_pane: PaneId,
        new_content: PaneContent,
    ) -> bool {
        match self {
            Self::Leaf { id, content } if *id == target => {
                let existing = Self::Leaf {
                    id: *id,
                    content: *content,
                };
                let added = Self::Leaf {
                    id: new_pane,
                    content: new_content,
                };
                *self = Self::Split {
                    id: split_id,
                    axis,
                    ratio: 0.5,
                    first: Box::new(existing),
                    second: Box::new(added),
                };
                true
            }
            Self::Leaf { .. } => false,
            Self::Split { first, second, .. } => {
                first.split_leaf(target, axis, split_id, new_pane, new_content)
                    || second.split_leaf(target, axis, split_id, new_pane, new_content)
            }
        }
    }

    /// Removes `target` if it exists inside a split, returning the surviving replacement node.
    fn remove_leaf(self, target: PaneId) -> (Option<Self>, bool) {
        match self {
            Self::Leaf { id, .. } if id == target => (None, true),
            Self::Leaf { .. } => (Some(self), false),
            Self::Split {
                id,
                axis,
                ratio,
                first,
                second,
            } => {
                let (next_first, removed_first) = first.remove_leaf(target);
                if removed_first {
                    return match next_first {
                        Some(first) => (
                            Some(Self::Split {
                                id,
                                axis,
                                ratio,
                                first: Box::new(first),
                                second,
                            }),
                            true,
                        ),
                        None => (Some(*second), true),
                    };
                }
                let (next_second, removed_second) = second.remove_leaf(target);
                if removed_second {
                    return match next_second {
                        Some(second) => (
                            Some(Self::Split {
                                id,
                                axis,
                                ratio,
                                first: Box::new(next_first.expect("first survived")),
                                second: Box::new(second),
                            }),
                            true,
                        ),
                        None => (next_first, true),
                    };
                }
                (
                    Some(Self::Split {
                        id,
                        axis,
                        ratio,
                        first: Box::new(next_first.expect("first survived")),
                        second: Box::new(next_second.expect("second survived")),
                    }),
                    false,
                )
            }
        }
    }

    fn collect_rects(&self, bounds: [f32; 4], out: &mut Vec<(PaneId, [f32; 4])>) {
        match self {
            Self::Leaf { id, .. } => out.push((*id, bounds)),
            Self::Split {
                axis,
                ratio,
                first,
                second,
                ..
            } => {
                let [x, y, w, h] = bounds;
                match axis {
                    SplitAxis::Horizontal => {
                        let w1 = w * *ratio;
                        first.collect_rects([x, y, w1, h], out);
                        second.collect_rects([x + w1, y, w - w1, h], out);
                    }
                    SplitAxis::Vertical => {
                        let h1 = h * *ratio;
                        first.collect_rects([x, y, w, h1], out);
                        second.collect_rects([x, y + h1, w, h - h1], out);
                    }
                }
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct WorkspaceTab {
    pub id: TabId,
    pub root: SplitNode,
    pub focused: PaneId,
    pub zoomed: Option<PaneId>,
}

impl WorkspaceTab {
    pub fn pane_count(&self) -> usize {
        self.root.leaf_count()
    }

    pub fn focused_content(&self) -> PaneContent {
        self.root.content(self.focused).unwrap_or_default()
    }

    pub fn focused_session(&self) -> Option<SessionId> {
        self.focused_content().session()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct WorkspaceLayout {
    next_id: u64,
    pub tabs: Vec<WorkspaceTab>,
    pub active_tab: usize,
}

impl Default for WorkspaceLayout {
    fn default() -> Self {
        Self::new(PaneContent::Empty)
    }
}

impl WorkspaceLayout {
    pub fn new(initial: PaneContent) -> Self {
        let pane = PaneId(1);
        let tab = TabId(2);
        Self {
            next_id: 3,
            tabs: vec![WorkspaceTab {
                id: tab,
                root: SplitNode::Leaf {
                    id: pane,
                    content: initial,
                },
                focused: pane,
                zoomed: None,
            }],
            active_tab: 0,
        }
    }

    fn alloc_pane(&mut self) -> PaneId {
        let id = PaneId(self.next_id);
        self.next_id += 1;
        id
    }

    fn alloc_split(&mut self) -> SplitId {
        let id = SplitId(self.next_id);
        self.next_id += 1;
        id
    }

    fn alloc_tab(&mut self) -> TabId {
        let id = TabId(self.next_id);
        self.next_id += 1;
        id
    }

    pub fn active(&self) -> &WorkspaceTab {
        &self.tabs[self.active_tab.min(self.tabs.len().saturating_sub(1))]
    }

    fn active_mut(&mut self) -> &mut WorkspaceTab {
        let idx = self.active_tab.min(self.tabs.len().saturating_sub(1));
        self.active_tab = idx;
        &mut self.tabs[idx]
    }

    pub fn new_tab(&mut self, content: PaneContent) -> TabId {
        let pane = self.alloc_pane();
        let tab = self.alloc_tab();
        self.tabs.push(WorkspaceTab {
            id: tab,
            root: SplitNode::Leaf { id: pane, content },
            focused: pane,
            zoomed: None,
        });
        self.active_tab = self.tabs.len() - 1;
        tab
    }

    pub fn select_tab(&mut self, id: TabId) -> bool {
        if let Some(index) = self.tabs.iter().position(|tab| tab.id == id) {
            self.active_tab = index;
            true
        } else {
            false
        }
    }

    pub fn close_tab(&mut self, id: TabId) {
        if self.tabs.len() <= 1 {
            let tab = self.active_mut();
            let pane = tab.root.first_leaf();
            tab.root = SplitNode::Leaf {
                id: pane,
                content: PaneContent::Empty,
            };
            tab.focused = pane;
            tab.zoomed = None;
            return;
        }
        if let Some(index) = self.tabs.iter().position(|tab| tab.id == id) {
            self.tabs.remove(index);
            if self.active_tab >= self.tabs.len() {
                self.active_tab = self.tabs.len() - 1;
            }
        }
    }

    /// Split the focused pane along `axis` with no cap on split depth or pane count.
    pub fn split_focused(&mut self, axis: SplitAxis, new_content: Option<PaneContent>) -> PaneId {
        let split_id = self.alloc_split();
        let new_pane = self.alloc_pane();
        let tab = self.active_mut();
        let target = tab.focused;
        let content = new_content.unwrap_or_else(|| tab.focused_content());
        tab.root
            .split_leaf(target, axis, split_id, new_pane, content);
        tab.zoomed = None;
        tab.focused = new_pane;
        new_pane
    }

    pub fn focus_pane(&mut self, pane: PaneId) {
        let tab = self.active_mut();
        if tab.root.contains(pane) {
            tab.focused = pane;
            if tab.zoomed.is_some_and(|zoomed| zoomed != pane) {
                tab.zoomed = None;
            }
        }
    }

    pub fn toggle_zoom(&mut self) {
        let tab = self.active_mut();
        if tab.pane_count() <= 1 {
            tab.zoomed = None;
            return;
        }
        tab.zoomed = match tab.zoomed {
            Some(id) if id == tab.focused => None,
            _ => Some(tab.focused),
        };
    }

    pub fn set_split_ratio(&mut self, split: SplitId, ratio: f32) {
        self.active_mut().root.set_ratio(split, ratio);
    }

    pub fn open_session_in_focused(&mut self, session: SessionId) {
        let tab = self.active_mut();
        let target = tab.focused;
        tab.root.set_content(
            target,
            PaneContent::Thread {
                session,
                focus_proc: None,
            },
        );
    }

    pub fn set_pane_content(&mut self, pane: PaneId, content: PaneContent) {
        let tab = self.active_mut();
        if tab.root.set_content(pane, content) {
            tab.focused = pane;
        }
    }

    pub fn close_pane(&mut self, pane: PaneId) {
        if self.active().pane_count() <= 1 {
            let id = self.active().id;
            self.close_tab(id);
            return;
        }
        let tab = self.active_mut();
        let placeholder = SplitNode::Leaf {
            id: pane,
            content: PaneContent::Empty,
        };
        let root = std::mem::replace(&mut tab.root, placeholder);
        let (next, removed) = root.remove_leaf(pane);
        tab.root = next.expect("multi-pane split always keeps surviving leaf");
        if removed {
            if !tab.root.contains(tab.focused) {
                tab.focused = tab.root.first_leaf();
            }
            if tab.zoomed.is_some_and(|zoomed| !tab.root.contains(zoomed)) || tab.pane_count() <= 1
            {
                tab.zoomed = None;
            }
        }
    }

    pub fn focus_direction(&mut self, dir: FocusDir) -> bool {
        let tab = self.active_mut();
        if tab.zoomed.is_some() || tab.pane_count() <= 1 {
            return false;
        }
        let mut rects = Vec::new();
        tab.root.collect_rects([0.0, 0.0, 1.0, 1.0], &mut rects);
        let Some((_, current)) = rects.iter().find(|(id, _)| *id == tab.focused).copied() else {
            return false;
        };
        let [cx, cy, cw, ch] = current;
        let center_x = cx + cw * 0.5;
        let center_y = cy + ch * 0.5;

        let mut best: Option<(PaneId, f32)> = None;
        for &(id, [x, y, w, h]) in &rects {
            if id == tab.focused {
                continue;
            }
            let nx = x + w * 0.5;
            let ny = y + h * 0.5;
            let eps = 0.001;
            let (in_dir, overlap, primary_dist, secondary_dist) = match dir {
                FocusDir::Left => (
                    x + w <= cx + eps,
                    (y.max(cy) < (y + h).min(cy + ch) - eps),
                    (cx - (x + w)).abs(),
                    (ny - center_y).abs(),
                ),
                FocusDir::Right => (
                    x >= cx + cw - eps,
                    (y.max(cy) < (y + h).min(cy + ch) - eps),
                    (x - (cx + cw)).abs(),
                    (ny - center_y).abs(),
                ),
                FocusDir::Up => (
                    y + h <= cy + eps,
                    (x.max(cx) < (x + w).min(cx + cw) - eps),
                    (cy - (y + h)).abs(),
                    (nx - center_x).abs(),
                ),
                FocusDir::Down => (
                    y >= cy + ch - eps,
                    (x.max(cx) < (x + w).min(cx + cw) - eps),
                    (y - (cy + ch)).abs(),
                    (nx - center_x).abs(),
                ),
            };
            if !in_dir || !overlap {
                continue;
            }
            let score = primary_dist * 10.0 + secondary_dist;
            if best.is_none_or(|(_, best_score)| score < best_score) {
                best = Some((id, score));
            }
        }
        if let Some((next, _)) = best {
            tab.focused = next;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unrestricted_splits_zoom_directional_focus_and_collapse_work() {
        let s1 = SessionId([1; 16]);
        let s2 = SessionId([2; 16]);
        let mut layout = WorkspaceLayout::new(PaneContent::Thread {
            session: s1,
            focus_proc: None,
        });
        let p1 = layout.active().focused;
        assert_eq!(layout.active().pane_count(), 1);

        // Unrestricted arbitrary nesting: 1 -> 2 -> 3 -> 4 -> 5 -> 6 panes
        let p2 = layout.split_focused(SplitAxis::Horizontal, None);
        let p3 = layout.split_focused(SplitAxis::Vertical, None);
        let p4 = layout.split_focused(SplitAxis::Horizontal, None);
        let p5 = layout.split_focused(SplitAxis::Vertical, None);
        let p6 = layout.split_focused(
            SplitAxis::Horizontal,
            Some(PaneContent::Diff {
                session: s2,
                target: None,
            }),
        );
        assert_eq!(layout.active().pane_count(), 6);
        assert_eq!(layout.active().focused, p6);
        assert_eq!(layout.active().focused_session(), Some(s2));

        // Zoom focused pane & exit zoom
        layout.toggle_zoom();
        assert_eq!(layout.active().zoomed, Some(p6));
        layout.toggle_zoom();
        assert_eq!(layout.active().zoomed, None);

        // Directional focus walks across nested splits
        assert!(layout.focus_direction(FocusDir::Left));
        assert_eq!(layout.active().focused, p5);
        assert!(layout.focus_direction(FocusDir::Up));
        assert_eq!(layout.active().focused, p4);
        assert!(layout.focus_direction(FocusDir::Left));
        assert_eq!(layout.active().focused, p3);
        assert!(layout.focus_direction(FocusDir::Up));
        assert_eq!(layout.active().focused, p2);
        assert!(layout.focus_direction(FocusDir::Left));
        assert_eq!(layout.active().focused, p1);

        // Closing panes collapses cleanly back to 1
        for pane in [p6, p5, p4, p3, p2] {
            layout.close_pane(pane);
        }
        assert_eq!(layout.active().pane_count(), 1);
        assert_eq!(layout.active().focused, p1);
    }

    #[test]
    fn tabs_isolate_independent_split_trees() {
        let mut layout = WorkspaceLayout::default();
        let t1 = layout.active().id;
        layout.split_focused(SplitAxis::Horizontal, None);
        assert_eq!(layout.active().pane_count(), 2);

        let t2 = layout.new_tab(PaneContent::Empty);
        assert_eq!(layout.tabs.len(), 2);
        assert_eq!(layout.active().id, t2);
        assert_eq!(layout.active().pane_count(), 1);

        assert!(layout.select_tab(t1));
        assert_eq!(layout.active().pane_count(), 2);
        layout.close_tab(t1);
        assert_eq!(layout.tabs.len(), 1);
        assert_eq!(layout.active().id, t2);
    }
}
