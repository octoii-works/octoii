use super::{ActionError, Pane, PaneContent, PaneId};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SplitAxis {
    Horizontal,
    Vertical,
}

/// Share of the first child in basis points. Neither child can occupy less than 5%.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SplitRatio(u16);

impl SplitRatio {
    pub const HALF: Self = Self(5_000);

    pub fn new(basis_points: u16) -> Option<Self> {
        (500..=9_500)
            .contains(&basis_points)
            .then_some(Self(basis_points))
    }

    pub const fn basis_points(self) -> u16 {
        self.0
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SplitTree {
    Leaf(Pane),
    Split {
        axis: SplitAxis,
        ratio: SplitRatio,
        first: Box<Self>,
        second: Box<Self>,
    },
}

/// Declarative layout without window-local pane IDs or scroll positions.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LayoutSpec {
    Horizontal {
        ratio: SplitRatio,
        first: Box<Self>,
        second: Box<Self>,
    },
    Vertical {
        ratio: SplitRatio,
        first: Box<Self>,
        second: Box<Self>,
    },
    Leaf(PaneContent),
}

impl LayoutSpec {
    pub(super) fn mount(
        self,
        pane: &mut impl FnMut(PaneContent) -> Result<Pane, ActionError>,
    ) -> Result<SplitTree, ActionError> {
        let (axis, ratio, first, second) = match self {
            Self::Leaf(content) => return pane(content).map(SplitTree::Leaf),
            Self::Horizontal {
                ratio,
                first,
                second,
            } => (SplitAxis::Horizontal, ratio, first, second),
            Self::Vertical {
                ratio,
                first,
                second,
            } => (SplitAxis::Vertical, ratio, first, second),
        };
        Ok(SplitTree::pair(
            axis,
            ratio,
            first.mount(pane)?,
            second.mount(pane)?,
        ))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct RestorePoint {
    siblings: Vec<PaneId>,
    axis: SplitAxis,
    ratio: SplitRatio,
    before: bool,
}

impl SplitTree {
    #[cfg(unix)]
    pub(crate) fn ratio_at(&self, split: &[bool]) -> Option<SplitRatio> {
        match self {
            Self::Leaf(_) => None,
            Self::Split {
                ratio,
                first,
                second,
                ..
            } => match split.split_first() {
                None => Some(*ratio),
                Some((&right, rest)) => if right { second } else { first }.ratio_at(rest),
            },
        }
    }

    #[cfg(unix)]
    pub(crate) fn resize_at(&mut self, split: &[bool], value: SplitRatio) {
        if let Self::Split {
            ratio,
            first,
            second,
            ..
        } = self
        {
            if let Some((&right, rest)) = split.split_first() {
                if right { second } else { first }.resize_at(rest, value);
            } else {
                *ratio = value;
            }
        }
    }

    pub fn layout_spec(&self) -> LayoutSpec {
        match self {
            Self::Leaf(pane) => LayoutSpec::Leaf(pane.content.clone()),
            Self::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                let first = Box::new(first.layout_spec());
                let second = Box::new(second.layout_spec());
                match axis {
                    SplitAxis::Horizontal => LayoutSpec::Horizontal {
                        ratio: *ratio,
                        first,
                        second,
                    },
                    SplitAxis::Vertical => LayoutSpec::Vertical {
                        ratio: *ratio,
                        first,
                        second,
                    },
                }
            }
        }
    }

    pub(super) fn pane_mut(&mut self, id: PaneId) -> Option<&mut Pane> {
        match self {
            Self::Leaf(pane) => (pane.id == id).then_some(pane),
            Self::Split { first, second, .. } => first.pane_mut(id).or_else(|| second.pane_mut(id)),
        }
    }

    fn pair(axis: SplitAxis, ratio: SplitRatio, first: Self, second: Self) -> Self {
        Self::Split {
            axis,
            ratio,
            first: Box::new(first),
            second: Box::new(second),
        }
    }

    /// Layout order, from first child to second.
    pub fn panes(&self) -> Vec<&Pane> {
        fn collect<'a>(tree: &'a SplitTree, panes: &mut Vec<&'a Pane>) {
            match tree {
                SplitTree::Leaf(pane) => panes.push(pane),
                SplitTree::Split { first, second, .. } => {
                    collect(first, panes);
                    collect(second, panes);
                }
            }
        }
        let mut panes = Vec::new();
        collect(self, &mut panes);
        panes
    }

    pub fn pane(&self, id: PaneId) -> Option<&Pane> {
        match self {
            Self::Leaf(pane) => (pane.id == id).then_some(pane),
            Self::Split { first, second, .. } => first.pane(id).or_else(|| second.pane(id)),
        }
    }

    pub(super) fn first_pane(&self) -> PaneId {
        match self {
            Self::Leaf(pane) => pane.id,
            Self::Split { first, .. } => first.first_pane(),
        }
    }

    pub(super) fn split(&mut self, anchor: PaneId, pane: Pane, axis: SplitAxis) -> bool {
        match self {
            Self::Leaf(existing) if existing.id == anchor => {
                *self = Self::pair(axis, SplitRatio::HALF, self.clone(), Self::Leaf(pane));
                true
            }
            Self::Leaf(_) => false,
            Self::Split { first, second, .. } => {
                if first.pane(anchor).is_some() {
                    first.split(anchor, pane, axis)
                } else {
                    second.split(anchor, pane, axis)
                }
            }
        }
    }

    pub(super) fn resize(&mut self, anchor: PaneId, ratio: SplitRatio) -> bool {
        let Self::Split {
            ratio: current,
            first,
            second,
            ..
        } = self
        else {
            return false;
        };
        for child in [&mut **first, &mut **second] {
            if matches!(child, Self::Leaf(pane) if pane.id == anchor) {
                *current = ratio;
                return true;
            }
            if child.resize(anchor, ratio) {
                return true;
            }
        }
        false
    }

    pub(super) fn swap(&mut self, a: PaneId, b: PaneId) -> bool {
        let (Some(first), Some(second)) = (self.pane(a).cloned(), self.pane(b).cloned()) else {
            return false;
        };
        self.swap_leaves(&first, &second);
        true
    }

    fn swap_leaves(&mut self, a: &Pane, b: &Pane) {
        match self {
            Self::Leaf(pane) if pane.id == a.id => *pane = b.clone(),
            Self::Leaf(pane) if pane.id == b.id => *pane = a.clone(),
            Self::Leaf(_) => {}
            Self::Split { first, second, .. } => {
                first.swap_leaves(a, b);
                second.swap_leaves(a, b);
            }
        }
    }

    pub(super) fn balance(&mut self) {
        if let Self::Split {
            ratio,
            first,
            second,
            ..
        } = self
        {
            *ratio = SplitRatio::HALF;
            first.balance();
            second.balance();
        }
    }

    pub(super) fn remove(self, id: PaneId) -> Option<(Option<Self>, Pane, Option<RestorePoint>)> {
        match self {
            Self::Leaf(pane) => (pane.id == id).then_some((None, pane, None)),
            Self::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                let before = first.pane(id).is_some();
                let (branch, sibling) = if before {
                    (first, second)
                } else {
                    (second, first)
                };
                let (remaining, pane, restore) = branch.remove(id)?;
                match remaining {
                    Some(remaining) => {
                        let (first, second) = if before {
                            (remaining, *sibling)
                        } else {
                            (*sibling, remaining)
                        };
                        Some((Some(Self::pair(axis, ratio, first, second)), pane, restore))
                    }
                    None => {
                        let restore = RestorePoint {
                            siblings: sibling.panes().into_iter().map(|pane| pane.id).collect(),
                            axis,
                            ratio,
                            before,
                        };
                        Some((Some(*sibling), pane, Some(restore)))
                    }
                }
            }
        }
    }

    pub(super) fn restore(&mut self, pane: Pane, point: Option<&RestorePoint>) {
        if let Some(point) = point {
            // Restore beside the original subtree if it survived. Otherwise use its
            // first surviving pane as the anchor and preserve intervening layout edits.
            let anchor = point
                .siblings
                .iter()
                .copied()
                .find(|id| self.pane(*id).is_some());
            let target = self.restore_target(&point.siblings, anchor);
            let sibling = target.clone();
            let leaf = Self::Leaf(pane);
            let (first, second) = if point.before {
                (leaf, sibling)
            } else {
                (sibling, leaf)
            };
            *target = Self::pair(point.axis, point.ratio, first, second);
        } else {
            self.split(self.first_pane(), pane, SplitAxis::Horizontal);
        }
    }

    fn restore_target(&mut self, siblings: &[PaneId], anchor: Option<PaneId>) -> &mut Self {
        let Some(anchor) = anchor else { return self };
        if self
            .panes()
            .into_iter()
            .map(|pane| pane.id)
            .eq(siblings.iter().copied())
        {
            return self;
        }
        match self {
            Self::Leaf(_) => self,
            Self::Split { first, second, .. } => {
                if first.pane(anchor).is_some() {
                    first.restore_target(siblings, Some(anchor))
                } else {
                    second.restore_target(siblings, Some(anchor))
                }
            }
        }
    }
}
