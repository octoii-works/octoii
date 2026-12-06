//! Platform-independent window state. Catalog and terminal observations are
//! borrowed from the host. The model emits requests for host-owned operations.

mod command;
mod radar;
mod split;
mod window;

#[cfg(test)]
mod tests;

use octoii_core::{AccessMode, BlockKind, BlockRef, HostId, ProcInstance, SessionId, WorkMode};

pub use command::{
    ACTIONS, Action, ActionMeta, BindingSource, PeekTarget, Shortcut, action_for_shortcut,
    search_actions,
};
pub use radar::{
    Catalog, HostGroup, NavItem, RadarCounts, RadarFilter, RadarStatus, TerminalPresentation,
    Workspace, WorkspaceGroup, radar_notifications,
};
#[cfg(unix)]
pub(crate) use radar::{bounded_summary, terminal_radar_status};
pub use split::{LayoutSpec, SplitAxis, SplitRatio, SplitTree};
pub use window::{SessionLayout, WindowState};

pub const CLOSED_HISTORY_LIMIT: usize = 16;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct PaneId(u64);

impl PaneId {
    #[cfg(unix)]
    pub(crate) const fn peek() -> Self {
        Self(0)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NavTarget {
    Session {
        session: SessionId,
        pane: PaneId,
    },
    Proc {
        host: HostId,
        instance: ProcInstance,
    },
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ChromeMode {
    #[default]
    TopTabs,
    Sidebar {
        collapsed: bool,
        radar_only: bool,
    },
    Focus {
        follow: bool,
    },
}

impl ChromeMode {
    pub fn left_button(self) -> Option<Action> {
        match self {
            Self::TopTabs => Some(Action::AllTabs),
            Self::Sidebar { .. } => Some(Action::SidebarToggle),
            Self::Focus { .. } => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Overlay {
    QuickSwitch,
    GoToAnything,
    Palette,
    AllTabs,
    Radar,
    ToolbarOverflow,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RunMode {
    Plan,
    Ask,
    #[default]
    Auto,
    Full,
}

impl RunMode {
    pub const fn modes(self) -> (WorkMode, AccessMode) {
        match self {
            Self::Plan => (WorkMode::Plan, AccessMode::ReadOnly),
            Self::Ask => (WorkMode::Execute, AccessMode::Ask),
            Self::Auto => (WorkMode::Execute, AccessMode::Auto),
            Self::Full => (WorkMode::Execute, AccessMode::Full),
        }
    }

    pub fn from_modes(work: WorkMode, access: AccessMode) -> Option<Self> {
        [Self::Plan, Self::Ask, Self::Auto, Self::Full]
            .into_iter()
            .find(|preset| preset.modes() == (work, access))
    }

    fn next(self) -> Self {
        match self {
            Self::Plan => Self::Ask,
            Self::Ask => Self::Auto,
            Self::Auto => Self::Full,
            Self::Full => Self::Plan,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum NewPaneKind {
    #[default]
    Agent,
    Terminal,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WorkspacePrefs {
    pub mode: RunMode,
    pub model_id: Option<String>,
    pub effort: Option<octoii_core::llm::ReasoningEffort>,
    pub pane_kind: NewPaneKind,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PaneScrollState {
    pub follow_tail: bool,
    pub unread_below: bool,
}

impl Default for PaneScrollState {
    fn default() -> Self {
        Self {
            follow_tail: true,
            unread_below: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClosePaneDisposition {
    Remove,
    Detach,
}

impl ClosePaneDisposition {
    pub fn for_status(status: RadarStatus) -> Self {
        match status {
            RadarStatus::Working | RadarStatus::Blocked => Self::Detach,
            _ => Self::Remove,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PaneContent {
    pub block: BlockRef,
    pub kind: BlockKind,
    pub title: String,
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
    pub scroll: PaneScrollState,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Peek {
    pub host: HostId,
    pub content: PaneContent,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SelectionExtent {
    Default,
    Screen,
    ScreenAndScrollback,
}

/// These are requests. The native or CLI host must still check resource identity and authorization.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum HostEffect {
    FocusBlock {
        host: HostId,
        pane: PaneId,
        block: BlockRef,
        instance: Option<ProcInstance>,
    },
    DetachPane {
        pane: PaneId,
        host: HostId,
        instance: ProcInstance,
    },
    ApplyMode {
        host: HostId,
        instance: ProcInstance,
        preset: RunMode,
    },
    OpenTab {
        host: HostId,
        session: SessionId,
        cwd: Option<String>,
        prefs: WorkspacePrefs,
    },
    ResolvePeek {
        host: HostId,
        block: BlockRef,
    },
    SelectAll {
        pane: PaneId,
        extent: SelectionExtent,
    },
    Notify {
        host: HostId,
        instance: ProcInstance,
        status: RadarStatus,
        summary: String,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActionError {
    UnknownTarget,
    AmbiguousTarget,
    UnknownAction,
    MissingArgument,
    NoSelection,
    WrongSession,
    IdExhausted,
}

impl std::fmt::Display for ActionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::UnknownTarget => "unknown or stale window target",
            Self::AmbiguousTarget => "window target matches more than one item",
            Self::UnknownAction => "unknown window action",
            Self::MissingArgument => "window action requires an argument",
            Self::NoSelection => "window selection is empty",
            Self::WrongSession => "Block belongs to a different Session or Proc",
            Self::IdExhausted => "window identity space exhausted",
        })
    }
}

impl std::error::Error for ActionError {}

fn nonempty(text: &str) -> Option<&str> {
    let text = text.trim();
    (!text.is_empty()).then_some(text)
}

fn only<T>(mut values: impl Iterator<Item = T>) -> Result<T, ActionError> {
    let first = values.next().ok_or(ActionError::UnknownTarget)?;
    if values.next().is_some() {
        Err(ActionError::AmbiguousTarget)
    } else {
        Ok(first)
    }
}
