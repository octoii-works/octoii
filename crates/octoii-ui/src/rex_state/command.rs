use std::str::FromStr;

use octoii_core::proc_kernel::{BlockRef, ProcRef};

use super::{ActivateTarget, CommandError, PaneContent, PaneId, SplitAxis, SplitRatio};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CommandSpec {
    pub command: CommandId,
    pub id: &'static str,
    pub title: &'static str,
    pub keywords: &'static str,
    pub shortcut: Option<&'static str>,
}

macro_rules! commands {
    ($($variant:ident => ($id:literal, $title:literal, $keywords:literal, $shortcut:expr)),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub enum CommandId { $($variant),+ }

        pub const COMMANDS: &[CommandSpec] = &[$(CommandSpec {
            command: CommandId::$variant, id: $id, title: $title,
            keywords: $keywords, shortcut: $shortcut,
        }),+];

        impl CommandId {
            pub fn spec(self) -> &'static CommandSpec {
                &COMMANDS[self as usize]
            }
        }
    };
}

commands! {
    SessionSwitch => ("session.switch", "Switch Session", "workspace jump", Some("⌘K")),
    PaletteOpen => ("palette.open", "Open Command Palette", "actions search", Some("⇧⌘P")),
    TabsOverview => ("tabs.overview", "Show All Tabs", "toolbar session navigator", None),
    RadarToggle => ("radar.toggle", "Toggle Radar", "activity blocked error working done", Some("⌘.")),
    SidebarToggle => ("sidebar.toggle", "Toggle Sidebar", "collapse expand tree", Some("⌘/")),
    ToolbarToggleLayout => ("toolbar.toggle_layout", "Switch Tab Layout", "top tabs sidebar", Some("⇧⌘S")),
    StageToggle => ("stage.toggle", "Toggle Stage", "presentation", None),
    StageFollow => ("stage.follow", "Follow in Stage", "active process presentation", None),
    PaneSplitRight => ("pane.split_right", "Split Right", "horizontal columns", Some("⌘D")),
    PaneSplitDown => ("pane.split_down", "Split Down", "vertical rows", Some("⇧⌘D")),
    PaneResize => ("pane.resize", "Resize Split", "ratio divider", None),
    PaneSwap => ("pane.swap", "Swap Panes", "move exchange", None),
    PaneBalance => ("pane.balance", "Balance Splits", "equal ratio", None),
    PaneZoom => ("pane.zoom", "Zoom Pane", "maximize restore", Some("⇧⌘↩")),
    PaneClose => ("pane.close", "Close Pane", "detach", Some("⌘W")),
    PaneUndoClose => ("pane.undo_close", "Undo Close", "restore reopen pane", Some("⇧⌘T")),
    PaneFocusNext => ("pane.focus_next", "Focus Next Pane", "cycle", None),
    PaneFocusPrev => ("pane.focus_prev", "Focus Previous Pane", "cycle", None),
    PeekOpen => ("peek.open", "Open Peek", "preview process block", None),
    PeekPromoteSplit => ("peek.promote_split", "Promote Peek to Split", "pin preview pane", None),
    PeekPromoteTab => ("peek.promote_tab", "Promote Peek to Tab", "pin preview tab", None),
    PeekClose => ("peek.close", "Close Peek", "dismiss preview", Some("Esc")),
    SelectionSmartAll => ("selection.smart_all", "Select All", "terminal screen scrollback", Some("⌘A")),
}

impl FromStr for CommandId {
    type Err = CommandError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        COMMANDS
            .iter()
            .find(|command| command.id == value)
            .map(|command| command.command)
            .ok_or(CommandError::UnknownCommand)
    }
}

impl CommandId {
    pub fn from_shortcut(shortcut: &str) -> Option<Self> {
        COMMANDS
            .iter()
            .find(|spec| spec.shortcut == Some(shortcut))
            .map(|spec| spec.command)
    }
}

/// All query words must match. Exact IDs then word prefixes, substrings and
/// subsequences rank ahead of more indirect matches. Ties keep registry order.
pub fn search_commands(query: &str) -> Vec<&'static CommandSpec> {
    let query = query.trim().to_lowercase();
    let mut results: Vec<_> = COMMANDS
        .iter()
        .filter_map(|spec| {
            if query == spec.id {
                return Some((0, spec));
            }
            let fields = format!("{} {} {}", spec.id, spec.title, spec.keywords).to_lowercase();
            let score = query.split_whitespace().try_fold(1, |total, word| {
                if fields
                    .split(|ch: char| !ch.is_alphanumeric())
                    .any(|field| field.starts_with(word))
                {
                    Some(total + 1)
                } else if fields.contains(word) {
                    Some(total + 2)
                } else {
                    let mut haystack = fields.chars();
                    word.chars()
                        .all(|ch| haystack.any(|candidate| ch == candidate))
                        .then_some(total + 3)
                }
            })?;
            Some((score, spec))
        })
        .collect();
    results.sort_by_key(|(score, _)| *score);
    results.into_iter().map(|(_, spec)| spec).collect()
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PeekTarget {
    Block(BlockRef),
    Proc(ProcRef),
}

impl FromStr for PeekTarget {
    type Err = CommandError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if let Ok(block) = text.parse() {
            Ok(Self::Block(block))
        } else {
            text.parse()
                .map(Self::Proc)
                .map_err(|_| CommandError::UnknownTarget)
        }
    }
}

/// Local Workbench intents. IPC commands still require the host's existing gate.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UiCommand {
    SessionSwitch,
    PaletteOpen,
    TabsOverview,
    RadarToggle,
    SidebarToggle,
    ToolbarToggleLayout,
    StageToggle,
    StageFollow {
        enabled: bool,
    },
    Activate(ActivateTarget),
    PaneSplit {
        axis: SplitAxis,
        content: PaneContent,
    },
    PaneResize {
        anchor: PaneId,
        ratio: SplitRatio,
    },
    PaneSwap {
        first: PaneId,
        second: PaneId,
    },
    PaneBalance,
    PaneZoom,
    PaneClose,
    PaneUndoClose,
    PaneFocusNext,
    PaneFocusPrev,
    PeekOpen(PeekTarget),
    PeekPromoteSplit,
    PeekPromoteTab,
    PeekClose,
    SelectionSmartAll {
        alt_screen: bool,
    },
}

impl UiCommand {
    pub fn id(&self) -> Option<CommandId> {
        Some(match self {
            Self::SessionSwitch => CommandId::SessionSwitch,
            Self::PaletteOpen => CommandId::PaletteOpen,
            Self::TabsOverview => CommandId::TabsOverview,
            Self::RadarToggle => CommandId::RadarToggle,
            Self::SidebarToggle => CommandId::SidebarToggle,
            Self::ToolbarToggleLayout => CommandId::ToolbarToggleLayout,
            Self::StageToggle => CommandId::StageToggle,
            Self::StageFollow { .. } => CommandId::StageFollow,
            Self::Activate(_) => return None,
            Self::PaneSplit {
                axis: SplitAxis::Horizontal,
                ..
            } => CommandId::PaneSplitRight,
            Self::PaneSplit {
                axis: SplitAxis::Vertical,
                ..
            } => CommandId::PaneSplitDown,
            Self::PaneResize { .. } => CommandId::PaneResize,
            Self::PaneSwap { .. } => CommandId::PaneSwap,
            Self::PaneBalance => CommandId::PaneBalance,
            Self::PaneZoom => CommandId::PaneZoom,
            Self::PaneClose => CommandId::PaneClose,
            Self::PaneUndoClose => CommandId::PaneUndoClose,
            Self::PaneFocusNext => CommandId::PaneFocusNext,
            Self::PaneFocusPrev => CommandId::PaneFocusPrev,
            Self::PeekOpen(_) => CommandId::PeekOpen,
            Self::PeekPromoteSplit => CommandId::PeekPromoteSplit,
            Self::PeekPromoteTab => CommandId::PeekPromoteTab,
            Self::PeekClose => CommandId::PeekClose,
            Self::SelectionSmartAll { .. } => CommandId::SelectionSmartAll,
        })
    }
}

/// Resolve commands that can run without a host-supplied target or viewport state.
/// Stage Follow defaults to enabled, the same as the existing CLI.
impl FromStr for UiCommand {
    type Err = CommandError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        Ok(match text.parse::<CommandId>()? {
            CommandId::SessionSwitch => Self::SessionSwitch,
            CommandId::PaletteOpen => Self::PaletteOpen,
            CommandId::TabsOverview => Self::TabsOverview,
            CommandId::RadarToggle => Self::RadarToggle,
            CommandId::SidebarToggle => Self::SidebarToggle,
            CommandId::ToolbarToggleLayout => Self::ToolbarToggleLayout,
            CommandId::StageToggle => Self::StageToggle,
            CommandId::StageFollow => Self::StageFollow { enabled: true },
            CommandId::PaneBalance => Self::PaneBalance,
            CommandId::PaneZoom => Self::PaneZoom,
            CommandId::PaneClose => Self::PaneClose,
            CommandId::PaneUndoClose => Self::PaneUndoClose,
            CommandId::PaneFocusNext => Self::PaneFocusNext,
            CommandId::PaneFocusPrev => Self::PaneFocusPrev,
            CommandId::PeekPromoteSplit => Self::PeekPromoteSplit,
            CommandId::PeekPromoteTab => Self::PeekPromoteTab,
            CommandId::PeekClose => Self::PeekClose,
            CommandId::PaneSplitRight
            | CommandId::PaneSplitDown
            | CommandId::PaneResize
            | CommandId::PaneSwap
            | CommandId::PeekOpen
            | CommandId::SelectionSmartAll => {
                return Err(CommandError::MissingArgument);
            }
        })
    }
}
