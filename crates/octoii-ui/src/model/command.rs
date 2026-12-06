use std::str::FromStr;

use octoii_core::{BlockRef, HostId, ProcRef, SessionId};

use super::{ActionError, ChromeMode, NavTarget, PaneContent, PaneId, RunMode, SplitRatio};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Shortcut {
    pub mode: Option<&'static str>,
    pub sequence: &'static [&'static str],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BindingSource {
    Default,
    Preset,
    UserConfig { line: usize },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ActionMeta {
    pub id: &'static str,
    pub title: &'static str,
    pub category: &'static str,
    pub keywords: &'static str,
    pub shortcut: Option<Shortcut>,
    pub shortcut_aliases: &'static [Shortcut],
    pub summary: &'static str,
    pub source: BindingSource,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PeekTarget {
    Block(BlockRef),
    Proc(ProcRef),
}

impl FromStr for PeekTarget {
    type Err = ActionError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        text.parse().map(Self::Block).or_else(|_| {
            text.parse()
                .map(Self::Proc)
                .map_err(|_| ActionError::UnknownTarget)
        })
    }
}

macro_rules! actions {
    ($($variant:ident $( { $($field:ident: $ty:ty),+ } )? $( ( $argument:ty ) )?
        => ($id:literal, $title:literal, $category:literal, $keywords:literal $(, $key:literal $(, $alias:literal)*)?)
        $(= $default:expr)?);+ $(;)?) => {
        #[derive(Clone, Debug, Eq, PartialEq)]
        pub enum Action {
            $($variant $( { $($field: $ty),+ } )? $( ( $argument ) )?),+
        }

        pub const ACTIONS: &[ActionMeta] = &[$(ActionMeta {
            id: $id, title: $title, category: $category, keywords: $keywords,
            shortcut: actions!(@key $($key)?),
            shortcut_aliases: &[$($(Shortcut { mode: None, sequence: &[$alias] }),*)?],
            summary: $title, source: BindingSource::Default,
        }),+];

        impl Action {
            pub fn id(&self) -> &'static str {
                match self { $(actions!(@pattern $variant $( { $($field),+ } )? $( ( $argument ) )?) => $id),+ }
            }

            pub fn meta(&self) -> &'static ActionMeta {
                ACTIONS.iter().find(|meta| meta.id == self.id()).expect("registered action")
            }
        }

        impl FromStr for Action {
            type Err = ActionError;

            fn from_str(id: &str) -> Result<Self, Self::Err> {
                match id {
                    $($id => actions!(@default $($default)?)),+,
                    _ => Err(ActionError::UnknownAction),
                }
            }
        }
    };
    (@pattern $variant:ident { $($field:ident),+ }) => { Self::$variant { $($field: _),+ } };
    (@pattern $variant:ident ( $argument:ty )) => { Self::$variant(..) };
    (@pattern $variant:ident) => { Self::$variant };
    (@key $key:literal) => { Some(Shortcut { mode: None, sequence: &[$key] }) };
    (@key) => { None };
    (@default $default:expr) => { Ok($default) };
    (@default) => { Err(ActionError::MissingArgument) };
}

actions! {
    QuickSwitch => ("picker.sessions", "Switch Session", "Navigation", "workspace jump", "⇧⌘K") = Self::QuickSwitch;
    GoToAnything => ("picker.go_to", "Go to Anything", "Navigation", "target search", "⌘P") = Self::GoToAnything;
    Palette => ("picker.actions", "Open Command Palette", "Navigation", "actions search", "⌘K", "⇧⌘P") = Self::Palette;
    OpenSchedules => ("schedule.open", "Schedules", "Navigation", "reminders recurring tasks") = Self::OpenSchedules;
    NewSchedule => ("schedule.new", "New Schedule", "Schedule", "reminder recurring task") = Self::NewSchedule;
    OpenMemory => ("memory.open", "Memory", "Navigation", "notes knowledge markdown") = Self::OpenMemory;
    AllTabs => ("session.overview", "Show All Tabs", "Navigation", "toolbar navigator") = Self::AllTabs;
    Activity => ("activity.open", "Show Activity", "Navigation", "radar blocked error working done", "⌘.") = Self::Activity;
    RadarToggle => ("radar.toggle", "Filter Sidebar by Activity", "Navigation", "radar blocked error working done") = Self::RadarToggle;
    OpenSettings => ("settings.open", "Settings", "Navigation", "preferences configuration general", "⌘,") = Self::OpenSettings;
    InterfaceSettings => ("settings.interface", "Interface Settings", "Layout", "toolbar position panes appearance theme") = Self::InterfaceSettings;
    RemoteHosts => ("settings.hosts", "Remote Hosts", "Navigation", "devices connection pairing") = Self::RemoteHosts;
    AddWorkspace => ("workspace.add", "Add Folder", "Navigation", "workspace folder open") = Self::AddWorkspace;
    ToolbarAbove => ("chrome.toolbar_above", "Toolbar Above", "Layout", "toolbar position top") = Self::ToolbarAbove;
    ToolbarLeft => ("chrome.toolbar_left", "Toolbar on Left", "Layout", "toolbar position sidebar") = Self::ToolbarLeft;
    ToolbarRight => ("chrome.toolbar_right", "Toolbar on Right", "Layout", "toolbar position sidebar") = Self::ToolbarRight;
    ToolbarBelow => ("chrome.toolbar_below", "Toolbar Below", "Layout", "toolbar position bottom") = Self::ToolbarBelow;
    SidebarToggle => ("chrome.sidebar", "Toggle Sidebar", "Layout", "collapse tree", "⌘/") = Self::SidebarToggle;
    LayoutToggle => ("chrome.toggle_layout", "Switch Tab Layout", "Layout", "top tabs sidebar", "⇧⌘S") = Self::LayoutToggle;
    ShowNavigation => ("chrome.show_navigation", "Show navigation", "Layout", "show top tabs") = Self::ShowNavigation;
    SetChrome { mode: ChromeMode } => ("chrome.set_mode", "Set Tab Layout", "Layout", "top tabs sidebar focus");
    FocusToggle => ("chrome.focus", "Toggle Focus", "Layout", "presentation") = Self::FocusToggle;
    FocusFollow { enabled: bool } => ("chrome.follow", "Follow in Focus", "Layout", "presentation") = Self::FocusFollow { enabled: true };
    SelectSession { host: HostId, session: SessionId } => ("session.select", "Select Session", "Navigation", "workspace jump");
    Activate { target: NavTarget } => ("picker.activate", "Activate Target", "Navigation", "focus jump");
    NewTab => ("session.new", "Open New Tab", "Layout", "agent terminal directory", "⌘T") = Self::NewTab;
    SplitRight { content: PaneContent } => ("pane.split_right", "Split Right", "Layout", "horizontal columns", "⌘D");
    SplitDown { content: PaneContent } => ("pane.split_down", "Split Down", "Layout", "vertical rows", "⇧⌘D");
    Resize { anchor: PaneId, ratio: SplitRatio } => ("pane.resize", "Resize Split", "Layout", "ratio divider");
    Swap { first: PaneId, second: PaneId } => ("pane.swap", "Swap Panes", "Layout", "move exchange");
    Balance => ("pane.balance", "Balance Splits", "Layout", "equal ratio") = Self::Balance;
    Zoom => ("pane.zoom", "Zoom Pane", "Layout", "maximize restore", "⇧⌘↩") = Self::Zoom;
    ClosePane => ("pane.close", "Close Pane", "Layout", "detach", "⌘W") = Self::ClosePane;
    UndoClose => ("pane.undo_close", "Undo Close", "Layout", "restore reopen", "⇧⌘T") = Self::UndoClose;
    FocusNext => ("pane.focus_next", "Focus Next Pane", "Layout", "cycle") = Self::FocusNext;
    FocusPrevious => ("pane.focus_prev", "Focus Previous Pane", "Layout", "cycle") = Self::FocusPrevious;
    OpenPeek { target: PeekTarget } => ("peek.open", "Open Peek", "Navigation", "preview block process");
    OpenBrowserEvidence { block: BlockRef } => ("browser.handoff", "Open browser evidence", "Navigation", "browser client artifact");
    PromoteSplit => ("peek.promote_split", "Promote Peek to Split", "Layout", "pin preview pane") = Self::PromoteSplit;
    PromoteTab => ("peek.promote_tab", "Promote Peek to Tab", "Layout", "pin preview tab") = Self::PromoteTab;
    ClosePeek => ("peek.close", "Close Peek", "Navigation", "dismiss preview") = Self::ClosePeek;
    Escape => ("picker.escape", "Dismiss Overlay, Peek or Zoom", "Navigation", "close dismiss", "Esc") = Self::Escape;
    ModeCycle => ("proc.mode_cycle", "Cycle Agent Mode", "Agent", "plan ask auto full", "⇧Tab") = Self::ModeCycle;
    ModeSelect(RunMode) => ("proc.mode_select", "Select Agent Mode", "Agent", "plan ask auto full");
    SmartSelectAll { alt_screen: bool } => ("selection.smart_all", "Select All", "Terminal", "screen scrollback", "⌘A");
}

pub fn action_for_shortcut(mode: Option<&str>, sequence: &[&str]) -> Option<&'static ActionMeta> {
    let matches = |spec_mode| {
        ACTIONS.iter().find(|meta| {
            meta.shortcut
                .into_iter()
                .chain(meta.shortcut_aliases.iter().copied())
                .any(|shortcut| shortcut.mode == spec_mode && shortcut.sequence == sequence)
        })
    };
    matches(mode).or_else(|| matches(None))
}

/// Exact IDs rank first, then word prefixes, substrings and subsequences.
pub fn search_actions(query: &str) -> Vec<&'static ActionMeta> {
    let query = query.trim().to_lowercase();
    let mut matches: Vec<_> = ACTIONS
        .iter()
        .filter_map(|meta| {
            if query == meta.id {
                return Some((0, meta));
            }
            let text = format!(
                "{} {} {} {}",
                meta.id, meta.title, meta.category, meta.keywords
            )
            .to_lowercase();
            let score = query.split_whitespace().try_fold(1, |score, word| {
                if text
                    .split(|ch: char| !ch.is_alphanumeric())
                    .any(|field| field.starts_with(word))
                {
                    Some(score + 1)
                } else if text.contains(word) {
                    Some(score + 2)
                } else {
                    let mut chars = text.chars();
                    word.chars()
                        .all(|ch| chars.any(|candidate| ch == candidate))
                        .then_some(score + 3)
                }
            })?;
            Some((score, meta))
        })
        .collect();
    matches.sort_by_key(|(score, _)| *score);
    matches.into_iter().map(|(_, meta)| meta).collect()
}
