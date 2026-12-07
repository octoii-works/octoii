//! The native shell owns window-local presentation and accepts resolved blocks
//! through the authenticated host. Session and Proc records stay in the reader.

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, VecDeque},
    rc::Rc,
    sync::Arc,
};

use octara::{App, AppError, prelude::*, tree::NodeId};
use octara_kit::{ControlSize, OverlayExt, SheetEdge, button, text_field};
use octoii_client::browser::BrowserPane;
use octoii_client::rpc::{
    AnchoredDraft, BlockPlacement, BlockTarget, CiteRange, ModelInfo, ModelSelection, MountedBlock,
    PaneRef, WindowCommand, WindowError, WindowMode, WindowReply, WindowSnapshot, WindowStatus,
};
use octoii_core::browser::BrowserHandle;
use octoii_core::{
    BlockKind, BlockRef, DispatchId, HostId, ProcInstance, ProcRecord, SessionAddr, SessionId,
    WorkspaceId,
};

use crate::{
    approval::{self, HostSecuritySurface},
    design::appearance::{ClientAppearancePrefs, ToolbarLayout},
    model::{
        Action, Catalog, ChromeMode, HostEffect, Overlay, Pane, PaneContent, Peek, RadarFilter,
        RadarStatus, RunMode, SplitAxis, SplitTree, TerminalPresentation, WindowState, Workspace,
        WorkspacePrefs,
    },
    picker,
    settings::SettingsPage,
    surface::{
        self,
        doc::{self, AgentDocument, caption, card},
    },
};

mod tools;
pub(crate) use tools::ComposerMemoryScope;
pub use tools::{ToolCall, complete_tool, disconnect_tools, publish_schedules};
mod browser;
pub(crate) use browser::may_release;
pub use browser::{
    BrowserAction, BrowserPresentation, complete_browser_cite, mounted_browsers,
    remove_browser_pane, update_browser_pane, update_browser_presentation,
};
mod evidence;
pub(crate) use evidence::target_label as browser_target_label;

pub(crate) const PANE: &str = "document-pane";
pub(crate) const REGION: &str = "document-region";
pub(crate) const CONTENT: &str = "document-text";

#[derive(Clone, Default, PartialEq)]
struct State {
    window: WindowState,
    blocks: BTreeMap<BlockRef, Arc<MountedBlock>>,
    follow_scope: Option<SessionId>,
    prefs: BTreeMap<WorkspaceId, WorkspacePrefs>,
    inline_diff: Option<InlineDiff>,
}

#[derive(Clone, PartialEq)]
struct InlineDiff {
    session: SessionId,
    owner: ProcInstance,
    path: Arc<str>,
    patch: Arc<str>,
}

impl State {
    fn peek_open(&self) -> bool {
        self.inline_diff.is_some() || self.window.peek().is_some()
    }

    fn visible(&self) -> impl Iterator<Item = &Arc<MountedBlock>> {
        let panes = self
            .window
            .active_layout()
            .into_iter()
            .flat_map(|layout| layout.tree.panes());
        panes
            .filter(|pane| self.window.zoomed_pane().is_none_or(|id| id == pane.id))
            .map(|pane| &pane.content)
            .chain(self.window.peek().map(|peek| &peek.content))
            .filter_map(|content| self.resolved(content))
    }

    fn resolved(&self, pane: &PaneContent) -> Option<&Arc<MountedBlock>> {
        self.blocks
            .get(&pane.block)
            .filter(|block| pane.instance == Some(block.pane.owner) && pane.kind == block.pane.kind)
    }

    fn put(
        &mut self,
        block: MountedBlock,
        place: BlockPlacement,
        focus: bool,
        host: HostId,
    ) -> Result<(), WindowError> {
        if matches!(block.pane.kind, BlockKind::Browser(_)) || block.browser.is_some() {
            return self.put_browser(block, place, focus, host);
        }
        let content = PaneContent {
            block: block.pane.block,
            kind: block.pane.kind.clone(),
            title: block.title.clone(),
            instance: Some(block.pane.owner),
            cwd: None,
        };
        if place == BlockPlacement::Peek {
            self.inline_diff = None;
            self.window.close_overlay();
            self.window.set_peek(Some(Peek { host, content }));
        } else {
            let session = if place == BlockPlacement::Replace {
                block.pane.block.session_id
            } else {
                self.window
                    .active_session()
                    .unwrap_or(block.pane.block.session_id)
            };
            let axis = match place {
                BlockPlacement::Right => Some(SplitAxis::Horizontal),
                BlockPlacement::Down => Some(SplitAxis::Vertical),
                _ => None,
            };
            if self.window.active_session() != Some(session) {
                self.inline_diff = None;
            }
            self.window.activate_session(host, session);
            self.window
                .mount_resolved(host, session, content, axis, focus)
                .map_err(host_error)?;
        }
        self.blocks.insert(block.pane.block, Arc::new(block));
        Ok(())
    }

    fn check_scope(&self, scope: Option<SessionId>) -> Result<(), WindowError> {
        if scope.is_some_and(|scope| {
            self.visible()
                .any(|block| block.pane.block.session_id != scope)
        }) {
            return Err(WindowError::Unauthorized);
        }
        Ok(())
    }

    fn status(&self) -> WindowStatus {
        let panes: Vec<_> = self.visible().map(|block| block.pane.clone()).collect();
        let (mode, follow) = match self.window.chrome() {
            ChromeMode::Focus { follow } => (WindowMode::Focus, follow),
            _ => (WindowMode::Standard, false),
        };
        let pane = self
            .window
            .focused_pane()
            .and_then(|pane| {
                panes
                    .iter()
                    .find(|mounted| mounted.block == pane.content.block)
            })
            .or_else(|| panes.first())
            .cloned();
        WindowStatus {
            mode,
            follow,
            pane,
            panes,
        }
    }
}

pub(crate) fn pane_test_id(prefix: &str, pane: &PaneRef) -> String {
    format!("{prefix}-{}", pane.block)
}

type TerminalPresentations = BTreeMap<ProcInstance, TerminalPresentation>;

#[derive(Clone, Copy)]
pub(crate) struct Shell {
    state: Signal<State>,
    terminals: Signal<TerminalPresentations>,
    models: Signal<BTreeMap<ProcInstance, ModelInfo>>,
    pub(crate) snapshot: Signal<WindowSnapshot>,
    pub(crate) security: Signal<Option<HostSecuritySurface>>,
    pub(crate) query: Signal<String>,
    pub(crate) filter: Signal<RadarFilter>,
    pub(crate) picker_selection: Signal<usize>,
    pub(crate) appearance: Signal<ClientAppearancePrefs>,
    pub(crate) sidebar_filter: Signal<bool>,
    pub(crate) collapsed_workspaces: Signal<BTreeSet<WorkspaceId>>,
    pub(crate) expanded_sessions: Signal<BTreeSet<SessionId>>,
    sidebar_width_changed: Signal<Option<u16>>,
    document: AgentDocument,
    selection: Signal<Option<AnchoredDraft>>,
    pub(crate) browser_ui: Signal<browser::BrowserUi>,
    draft: Signal<Option<Arc<AnchoredDraft>>>,
    comment: Signal<String>,
    submission: Signal<Submission>,
    intent: Signal<Option<Intent>>,
    notice: Signal<Option<String>>,
    script_diagnostic: Signal<Option<String>>,
    pub(crate) script_pickers: Signal<Vec<ConfiguredPicker>>,
    pub(crate) script_shortcuts: Signal<Vec<ConfiguredShortcut>>,
    tools: Signal<tools::Tools>,
    notifications: Signal<VecDeque<activity::Notification>>,
    placement: Signal<Option<BlockPlacement>>,
    host: HostId,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfiguredPicker {
    pub id: String,
    pub title: String,
    pub items: Vec<ConfiguredPickerItem>,
    pub line: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfiguredPickerItem {
    pub label: String,
    pub action: Action,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfiguredShortcut {
    pub action: Action,
    pub chord: String,
    pub line: usize,
}

impl ConfiguredShortcut {
    pub fn metadata(&self) -> crate::model::ActionMeta {
        crate::model::ActionMeta {
            source: crate::model::BindingSource::UserConfig { line: self.line },
            shortcut: None,
            shortcut_aliases: &[],
            ..*self.action.meta()
        }
    }
}

#[derive(Clone, Default, PartialEq)]
enum Submission {
    #[default]
    Idle,
    Queued,
    Sending,
    Failed(String),
}

impl Submission {
    fn busy(&self) -> bool {
        matches!(self, Self::Queued | Self::Sending)
    }
}

/// Explicit user gestures consumed by the authenticated native host.
#[derive(Clone, Debug, PartialEq)]
pub enum Intent {
    AddWorkspace,
    SetToolbarLayout {
        layout: ToolbarLayout,
    },
    SetSidebarWidth {
        width: u16,
    },
    OpenSettings {
        page: SettingsPage,
    },
    Tool(ToolCall),
    OpenBrowserEvidence {
        block: BlockRef,
    },
    Browser {
        pane: PaneRef,
        handle: BrowserHandle,
        revision: u64,
        action: BrowserAction,
    },
    Open {
        session: SessionId,
        target: BlockTarget,
        place: BlockPlacement,
    },
    NewSession {
        workspace: WorkspaceId,
        cwd: Option<String>,
        prefs: WorkspacePrefs,
    },
    Send {
        instance: ProcInstance,
        text: String,
        attachments: Vec<octoii_client::rpc::ComposerAttachment>,
    },
    PickAttachments {
        instance: ProcInstance,
    },
    CancelTurn {
        instance: ProcInstance,
        dispatch: DispatchId,
    },
    Configure {
        instance: ProcInstance,
        mode: RunMode,
    },
    InspectModel {
        instance: ProcInstance,
    },
    SelectModel {
        instance: ProcInstance,
        selection: ModelSelection,
    },
    Notify {
        instance: ProcInstance,
        summary: String,
    },
    Follow {
        enabled: bool,
    },
}

#[derive(Clone)]
pub struct WindowMount {
    windows: Rc<RefCell<BTreeMap<WindowId, Shell>>>,
    terminal: Option<Rc<TerminalRenderer>>,
    browser: Option<Rc<BrowserRenderer>>,
    host: HostId,
    appearance: ClientAppearancePrefs,
}

pub(crate) type TerminalRenderer = dyn for<'a> Fn(&mut BuildCx<'a>, &PaneRef) -> El;
pub(crate) type BrowserRenderer = dyn for<'a> Fn(&mut BuildCx<'a>, &PaneRef, &BrowserPane) -> El;

impl Default for WindowMount {
    fn default() -> Self {
        Self {
            windows: Default::default(),
            terminal: None,
            browser: None,
            host: HostId::from_verification_bytes([0; 32]),
            appearance: ClientAppearancePrefs::default(),
        }
    }
}

impl WindowMount {
    pub fn with_appearance(mut self, prefs: ClientAppearancePrefs) -> Self {
        self.appearance = prefs;
        self
    }

    pub fn with_terminal(
        mut self,
        renderer: impl for<'a> Fn(&mut BuildCx<'a>, &PaneRef) -> El + 'static,
    ) -> Self {
        self.terminal = Some(Rc::new(renderer));
        self
    }

    pub fn with_browser(
        mut self,
        renderer: impl for<'a> Fn(&mut BuildCx<'a>, &PaneRef, &BrowserPane) -> El + 'static,
    ) -> Self {
        self.browser = Some(Rc::new(renderer));
        self
    }

    pub fn with_host(mut self, host: HostId) -> Self {
        self.host = host;
        self
    }

    pub(crate) fn terminal(&self) -> Option<&TerminalRenderer> {
        self.terminal.as_deref()
    }

    pub(crate) fn browser(&self) -> Option<&BrowserRenderer> {
        self.browser.as_deref()
    }

    pub(crate) fn get(&self, window: WindowId) -> Option<Shell> {
        self.windows.borrow().get(&window).copied()
    }
}

pub(crate) fn mount(b: &mut BuildCx<'_>, mount: WindowMount) -> El {
    let snapshot = b.signal(WindowSnapshot::default());
    let intent = b.signal(None);
    let mut state = State::default();
    state
        .window
        .set_navigation_mode(navigation_mode(mount.appearance.toolbar_layout));
    let shell = Shell {
        state: b.signal(state),
        terminals: b.signal(BTreeMap::new()),
        models: b.signal(BTreeMap::new()),
        snapshot,
        security: b.signal(None),
        query: b.signal(String::new()),
        filter: b.signal(RadarFilter::default()),
        picker_selection: b.signal(0),
        appearance: b.signal(mount.appearance.clone()),
        sidebar_filter: b.signal(false),
        collapsed_workspaces: b.signal(BTreeSet::new()),
        expanded_sessions: b.signal(BTreeSet::new()),
        sidebar_width_changed: b.signal(None),
        document: AgentDocument::new(b, snapshot, intent),
        selection: b.signal(None),
        browser_ui: b.signal(browser::BrowserUi::default()),
        draft: b.signal(None),
        comment: b.signal(String::new()),
        submission: b.signal(Submission::Idle),
        intent,
        notice: b.signal(None),
        script_diagnostic: b.signal(None),
        script_pickers: b.signal(Vec::new()),
        script_shortcuts: b.signal(Vec::new()),
        tools: b.signal(tools::Tools::default()),
        notifications: b.signal(VecDeque::new()),
        placement: b.signal(None),
        host: mount.host,
    };
    let window = b.window();
    mount.windows.borrow_mut().insert(window, shell);
    b.on_cleanup({
        let mount = mount.clone();
        move |_| {
            mount.windows.borrow_mut().remove(&window);
        }
    });

    shell.bind_shortcuts(b);
    let peek_open = b.binding(
        move |r| {
            let tools = r.with(shell.tools, tools::Tools::in_peek);
            r.with(shell.state, |state| {
                (tools || state.peek_open()) && state.window.overlay().is_none()
            })
        },
        move |w, open| {
            if !open {
                shell.run(w, Action::ClosePeek);
            }
        },
    );
    let root = vstack()
        .fill()
        .min_width(0)
        .min_height(0)
        .relative()
        .test_id("octoii-window")
        .child(shell.context_shortcuts())
        .child(shell.workspace(b, mount.clone()))
        .child(shell.approval_status(b))
        .child(shell.citation_actions())
        .child(shell.draft_view())
        .child(
            caption(move |r: &mut ReadCx<'_>| r.get(shell.script_diagnostic).unwrap_or_default())
                .test_id("script-config-diagnostic")
                .visible_when(move |r: &mut ReadCx<'_>| {
                    r.with(shell.script_diagnostic, Option::is_some)
                }),
        )
        .child(
            text(move |r: &mut ReadCx<'_>| r.get(shell.notice).unwrap_or_default())
                .visible_when(move |r: &mut ReadCx<'_>| r.with(shell.notice, Option::is_some)),
        );
    let root =
        picker::attach(root, b, shell).edge_sheet(peek_open, SheetEdge::Trailing, move |sheet| {
            use crate::design::tokens::{
                CLAMPED_SCROLL_Y, PANE_RADIUS, PEEK_INSET, PEEK_WIDTH, Z2,
            };
            sheet
                .title("")
                .show_close_button(false)
                .extent(PEEK_WIDTH)
                .style_panel(|s| {
                    s.top(PEEK_INSET)
                        .right(PEEK_INSET)
                        .bottom(PEEK_INSET)
                        .height(Length::Auto)
                        .max_width(fraction(0.88))
                        .material(Material::GlassThick)
                        .corner_radius(PANE_RADIUS)
                        .overflow_x(Overflow::Hidden)
                        .overflow_y(Overflow::Hidden)
                        .shadow(Z2)
                        .padding(0)
                })
                .style_header(|s| s.height(0).padding(0))
                .style_body(|s| s.scroll_policy(CLAMPED_SCROLL_Y).padding(0).spacing(0))
                .style_backdrop(|s| s.background(Color::BLACK.with_alpha(0.08)))
                .content(move |_| shell.peek_content(mount.clone()))
        });
    approval::security_sheet(root, b, shell.security)
}

fn navigation_mode(layout: ToolbarLayout) -> ChromeMode {
    match layout {
        ToolbarLayout::Left | ToolbarLayout::Right => ChromeMode::Sidebar {
            collapsed: false,
            radar_only: false,
        },
        ToolbarLayout::Above | ToolbarLayout::Below => ChromeMode::TopTabs,
    }
}

pub fn update_appearance(
    mount: &WindowMount,
    app: &mut App,
    window: WindowId,
    prefs: ClientAppearancePrefs,
) -> Result<(), AppError> {
    let Some(shell) = mount.get(window) else {
        return Ok(());
    };
    app.update_window(window, |w| shell.apply_appearance(w, prefs))
}

/// Builds grouping metadata on demand. Process and Session rows are borrowed from
/// the verified read view, and there is no mirror of this catalog in the window.
fn catalog<T>(
    snapshot: &WindowSnapshot,
    terminals: &TerminalPresentations,
    local: HostId,
    f: impl FnOnce(Catalog<'_>) -> T,
) -> T {
    let mut hosts = BTreeMap::from([(local, "This device")]);
    let mut workspaces = BTreeMap::new();
    for session in &snapshot.sessions {
        let mut has_proc = false;
        for proc in snapshot
            .processes
            .iter()
            .filter(|proc| proc.session_id == session.id)
        {
            has_proc = true;
            hosts.entry(proc.host).or_insert_with(|| {
                proc.display_ref
                    .split_once('/')
                    .map_or("Remote host", |(host, _)| host)
            });
            let directory = proc.cwd_hint.as_str();
            let title = directory
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .filter(|title| !title.is_empty())
                .unwrap_or(&session.title);
            workspaces
                .entry((proc.host, session.workspace))
                .or_insert(Workspace {
                    host: proc.host,
                    id: session.workspace,
                    title,
                    cwd: directory,
                });
        }
        if !has_proc {
            workspaces
                .entry((local, session.workspace))
                .or_insert(Workspace {
                    host: local,
                    id: session.workspace,
                    title: &session.title,
                    cwd: "",
                });
        }
    }
    f(Catalog {
        sequence: 0,
        hosts: &hosts.into_iter().collect::<Vec<_>>(),
        workspaces: &workspaces.into_values().collect::<Vec<_>>(),
        sessions: &snapshot.sessions,
        procs: &snapshot.processes,
        terminal: terminals,
    })
}

impl Shell {
    fn apply_appearance(self, w: &mut WriteCx<'_>, mut prefs: ClientAppearancePrefs) {
        prefs.normalize();
        if w.with(self.appearance, |old| {
            old.toolbar_layout != prefs.toolbar_layout
        }) {
            let mut state = w.get(self.state);
            state
                .window
                .set_navigation_mode(navigation_mode(prefs.toolbar_layout));
            w.set_if_changed(self.state, state);
        }
        w.set_if_changed(self.appearance, prefs);
    }

    fn set_toolbar_layout(self, w: &mut WriteCx<'_>, layout: ToolbarLayout) {
        self.close_overlay(w);
        if self.post(w, Intent::SetToolbarLayout { layout }) {
            let mut prefs = w.get(self.appearance);
            prefs.toolbar_layout = layout;
            let mut state = w.get(self.state);
            state.window.set_navigation_mode(navigation_mode(layout));
            w.set_if_changed(self.state, state);
            w.set_if_changed(self.appearance, prefs);
        }
    }

    pub(crate) fn host(self) -> HostId {
        self.host
    }

    pub(crate) fn post(self, w: &mut WriteCx<'_>, intent: Intent) -> bool {
        if w.with(self.security, Option::is_some) || w.with(self.intent, Option::is_some) {
            return false;
        }
        w.set(self.intent, Some(intent));
        true
    }

    pub(crate) fn model_info(
        self,
        r: &mut ReadCx<'_>,
        instance: ProcInstance,
    ) -> Option<ModelInfo> {
        r.with(self.models, |models| models.get(&instance).cloned())
    }

    pub(crate) fn document(self) -> AgentDocument {
        self.document
    }

    pub(crate) fn radar_sidebar(self, r: &mut ReadCx<'_>) -> bool {
        r.with(self.state, |state| {
            matches!(
                state.window.chrome(),
                ChromeMode::Sidebar {
                    radar_only: true,
                    ..
                }
            )
        })
    }

    pub(crate) fn overlay(self, r: &mut ReadCx<'_>) -> Option<Overlay> {
        r.with(self.state, |state| state.window.overlay())
    }

    pub(crate) fn close_overlay(self, w: &mut WriteCx<'_>) {
        let mut state = w.get(self.state);
        state.window.close_overlay();
        w.set_if_changed(self.placement, None);
        w.set_if_changed(self.state, state);
    }

    pub(crate) fn open_settings(self, w: &mut WriteCx<'_>, page: SettingsPage) {
        if !w.with(self.security, Option::is_some) {
            self.close_overlay(w);
            self.post(w, Intent::OpenSettings { page });
        }
    }

    pub(crate) fn open_directive_diff(
        self,
        w: &mut WriteCx<'_>,
        session: SessionId,
        owner: ProcInstance,
        path: Arc<str>,
        patch: Arc<str>,
    ) {
        if w.with(self.security, Option::is_some)
            || !w.with(self.snapshot, |snapshot| {
                !snapshot.unavailable
                    && snapshot
                        .processes
                        .iter()
                        .any(|proc| proc.session_id == session && proc.instance() == owner)
            })
        {
            return;
        }
        self.close_tool_peek(w);
        let mut state = w.get(self.state);
        state.window.close_overlay();
        state.window.set_peek(None);
        state.inline_diff = Some(InlineDiff {
            session,
            owner,
            path,
            patch,
        });
        w.set_if_changed(self.state, state);
    }

    fn reference(
        self,
        r: &mut ReadCx<'_>,
        session: SessionId,
        target: &crate::model::PeekTarget,
    ) -> Option<(Peek, crate::model::RadarStatus, bool)> {
        use crate::model::PeekTarget;
        use octoii_core::ProcHost;
        let mounted = match target {
            PeekTarget::Block(block) if block.session_id == session => {
                r.with(self.state, |state| state.blocks.get(block).cloned())
            }
            PeekTarget::Block(_) => return None,
            PeekTarget::Proc(_) => None,
        };
        let terminals = r.get(self.terminals);
        r.with(self.snapshot, |snapshot| {
            if snapshot.unavailable || !snapshot.sessions.iter().any(|row| row.id == session) {
                return None;
            }
            catalog(snapshot, &terminals, self.host, |catalog| {
                let mut matches = snapshot
                    .processes
                    .iter()
                    .filter(|proc| proc.session_id == session)
                    .filter(|proc| match target {
                        PeekTarget::Block(block) => mounted.as_ref().map_or_else(
                            || content_for(proc).block == *block,
                            |block| proc.instance() == block.pane.owner,
                        ),
                        PeekTarget::Proc(reference) => {
                            let host = match &reference.host {
                                None => true,
                                Some(ProcHost::Id(host)) => *host == proc.host,
                                Some(ProcHost::Name(name)) => proc
                                    .display_ref
                                    .split_once('/')
                                    .is_some_and(|(host, _)| host == name),
                            };
                            host && (proc.display_ref.rsplit('/').next()
                                == Some(reference.handle.as_str())
                                || proc.name.as_deref() == Some(reference.handle.as_str()))
                        }
                    });
                let proc = matches.next()?;
                if matches.next().is_some() {
                    return None;
                }
                let content = mounted.as_ref().map_or_else(
                    || content_for(proc),
                    |block| PaneContent {
                        block: block.pane.block,
                        kind: block.pane.kind.clone(),
                        title: block.title.clone(),
                        instance: Some(block.pane.owner),
                        cwd: None,
                    },
                );
                Some((
                    Peek {
                        host: proc.host,
                        content,
                    },
                    catalog.status(proc),
                    mounted.is_some(),
                ))
            })
        })
    }

    pub(crate) fn directive_status(
        self,
        r: &mut ReadCx<'_>,
        session: SessionId,
        target: &crate::model::PeekTarget,
    ) -> Option<crate::model::RadarStatus> {
        self.reference(r, session, target)
            .map(|(_, status, _)| status)
    }

    pub(crate) fn open_directive_reference(
        self,
        w: &mut WriteCx<'_>,
        session: SessionId,
        target: &crate::model::PeekTarget,
    ) {
        if w.with(self.security, Option::is_some) {
            return;
        }
        let Some((peek, _, mounted)) = w.read(|r| self.reference(r, session, target)) else {
            return;
        };
        if let BlockKind::Terminal(proc_id) = peek.content.kind
            && !mounted
        {
            self.post(
                w,
                Intent::Open {
                    session,
                    target: BlockTarget::Terminal(octoii_core::ProcRef::local(proc_id.to_string())),
                    place: BlockPlacement::Peek,
                },
            );
            return;
        }
        let mut state = w.get(self.state);
        state.inline_diff = None;
        state.window.close_overlay();
        state.window.set_peek(Some(peek));
        w.set_if_changed(self.state, state);
    }

    pub(crate) fn run(self, w: &mut WriteCx<'_>, action: Action) {
        if w.with(self.security, Option::is_some) {
            return;
        }
        match action {
            Action::OpenSettings => return self.open_settings(w, SettingsPage::General),
            Action::InterfaceSettings => return self.open_settings(w, SettingsPage::Interface),
            Action::RemoteHosts => return self.open_settings(w, SettingsPage::RemoteHosts),
            Action::AddWorkspace => {
                self.close_overlay(w);
                self.post(w, Intent::AddWorkspace);
                return;
            }
            Action::ToolbarAbove => return self.set_toolbar_layout(w, ToolbarLayout::Above),
            Action::ToolbarLeft => return self.set_toolbar_layout(w, ToolbarLayout::Left),
            Action::ToolbarRight => return self.set_toolbar_layout(w, ToolbarLayout::Right),
            Action::ToolbarBelow => return self.set_toolbar_layout(w, ToolbarLayout::Below),
            _ => {}
        }
        if let Action::OpenBrowserEvidence { block } = action {
            self.open_browser_evidence(w, block);
            return;
        }
        if self.run_tool_action(w, &action) {
            return;
        }
        if matches!(action, Action::OpenPeek { .. }) {
            self.close_tool_peek(w);
        }
        let mut state = w.get(self.state);
        if state.inline_diff.is_some()
            && (action == Action::ClosePeek
                || action == Action::Escape && state.window.overlay().is_none())
        {
            state.inline_diff = None;
            w.set_if_changed(self.state, state);
            return;
        }
        let overlay = state.window.overlay();
        let followed = state.status().follow;
        let previous_prefs = matches!(action, Action::ModeSelect(_) | Action::ModeCycle)
            .then(|| state.prefs.clone());
        let terminals = w.get(self.terminals);
        let effect = w.with(self.snapshot, |snapshot| {
            catalog(snapshot, &terminals, self.host, |catalog| {
                state.window.dispatch(catalog, &mut state.prefs, action)
            })
        });
        match effect {
            Ok(Some(HostEffect::OpenTab {
                session,
                cwd,
                prefs,
                ..
            })) => {
                let workspace = w.with(self.snapshot, |snapshot| {
                    snapshot
                        .sessions
                        .iter()
                        .find(|row| row.id == session)
                        .map(|row| row.workspace)
                });
                if let Some(workspace) = workspace {
                    w.set(
                        self.intent,
                        Some(Intent::NewSession {
                            workspace,
                            cwd,
                            prefs,
                        }),
                    );
                }
            }
            Ok(Some(HostEffect::ApplyMode {
                instance, preset, ..
            })) => {
                if let Some(previous) = previous_prefs {
                    state.prefs = previous;
                }
                w.set(
                    self.intent,
                    Some(Intent::Configure {
                        instance,
                        mode: preset,
                    }),
                );
            }
            Ok(_) => {}
            Err(error) => {
                w.set_if_changed(self.notice, Some(error.to_string()));
            }
        }
        if state.window.peek().is_some() {
            state.inline_diff = None;
        }
        let follow = state.status().follow;
        if follow != followed {
            state.follow_scope = None;
            w.set(self.intent, Some(Intent::Follow { enabled: follow }));
        }
        if state.window.overlay().is_some() && state.window.overlay() != overlay {
            w.set(self.query, String::new());
            w.set(self.picker_selection, 0);
        }
        if state.window.overlay() != Some(Overlay::GoToAnything) {
            w.set_if_changed(self.placement, None);
        }
        w.set_if_changed(self.state, state);
    }

    pub(crate) fn choose_published_proc(
        self,
        w: &mut WriteCx<'_>,
        addr: SessionAddr,
        instance: ProcInstance,
    ) {
        let proc = w.with(self.snapshot, |snapshot| {
            if snapshot.unavailable || !snapshot.sessions.iter().any(|row| row.id == addr.session) {
                return None;
            }
            let records = || {
                snapshot
                    .processes
                    .iter()
                    .filter(|proc| proc.host == addr.host && proc.id == instance.proc_id)
            };
            let proc = records().max_by_key(|proc| proc.instance_gen)?;
            (proc.instance() == instance
                && proc.session_id == addr.session
                && records()
                    .filter(|proc| proc.instance() == instance)
                    .nth(1)
                    .is_none())
            .then(|| proc.clone())
        });
        if let Some(proc) = proc {
            self.choose_proc(w, &proc);
        }
    }

    pub(crate) fn choose_proc(self, w: &mut WriteCx<'_>, proc: &ProcRecord) {
        if w.with(self.security, Option::is_some) {
            return;
        }
        let mut state = w.get(self.state);
        let place = w.get(self.placement);
        w.set_if_changed(self.placement, None);
        let content = content_for(proc);
        if let Some(place) = place {
            if matches!(content.kind, BlockKind::Terminal(_)) {
                w.set(
                    self.intent,
                    Some(Intent::Open {
                        session: proc.session_id,
                        target: BlockTarget::Terminal(octoii_core::ProcRef::local(
                            proc.id.to_string(),
                        )),
                        place,
                    }),
                );
            } else {
                let axis = match place {
                    BlockPlacement::Right => Some(SplitAxis::Horizontal),
                    BlockPlacement::Down => Some(SplitAxis::Vertical),
                    _ => None,
                };
                state.window.activate_session(proc.host, proc.session_id);
                let _ =
                    state
                        .window
                        .mount_resolved(proc.host, proc.session_id, content, axis, true);
            }
        } else {
            let id = state
                .window
                .layouts()
                .iter()
                .filter(|layout| layout.host == proc.host)
                .flat_map(|layout| layout.tree.panes())
                .find(|pane| {
                    pane.content.block.session_id == proc.session_id
                        && pane.content.instance == Some(proc.instance())
                })
                .map(|pane| pane.id);
            if let Some(id) = id {
                state.window.activate_session(proc.host, proc.session_id);
                state.window.focus_local(id);
            } else {
                self.close_tool_peek(w);
                state.inline_diff = None;
                state.window.set_peek(Some(Peek {
                    host: proc.host,
                    content,
                }));
            }
        }
        state.window.close_overlay();
        w.set_if_changed(self.state, state);
    }

    pub(crate) fn choose_session(self, w: &mut WriteCx<'_>, session: SessionId) {
        if w.with(self.security, Option::is_some)
            || !w.with(self.snapshot, |snapshot| {
                !snapshot.unavailable && snapshot.sessions.iter().any(|row| row.id == session)
            })
        {
            return;
        }
        let mut state = w.get(self.state);
        let primary = w.with(self.snapshot, |snapshot| {
            snapshot
                .processes
                .iter()
                .filter(|row| row.session_id == session)
                .find(|row| row.driver.has_entries())
                .cloned()
        });
        if state.window.active_session() != Some(session) {
            state.inline_diff = None;
        }
        let host = primary.as_ref().map_or(self.host, |proc| proc.host);
        state.window.activate_session(host, session);
        if state.window.active_layout().is_none()
            && let Some(proc) = primary
        {
            let _ = state
                .window
                .mount_resolved(host, session, content_for(&proc), None, true);
        }
        state.window.close_overlay();
        w.set_if_changed(self.placement, None);
        w.set_if_changed(self.state, state);
    }

    pub(crate) fn new_session_in(self, w: &mut WriteCx<'_>, host: HostId, workspace: WorkspaceId) {
        if host != self.host || w.with(self.security, Option::is_some) {
            return;
        }
        let terminals = w.get(self.terminals);
        let cwd = w.with(self.snapshot, |snapshot| {
            if snapshot.unavailable {
                return None;
            }
            catalog(snapshot, &terminals, self.host, |catalog| {
                let row = catalog
                    .workspaces
                    .iter()
                    .find(|row| row.host == host && row.id == workspace)?;
                Some((!row.cwd.is_empty()).then(|| row.cwd.to_owned()))
            })
        });
        if let Some(cwd) = cwd {
            let prefs = w.with(self.state, |state| {
                state.prefs.get(&workspace).cloned().unwrap_or_default()
            });
            self.post(
                w,
                Intent::NewSession {
                    workspace,
                    cwd,
                    prefs,
                },
            );
        }
    }

    pub(crate) fn session_selected(self, r: &mut ReadCx<'_>, session: SessionId) -> bool {
        r.with(self.state, |state| {
            state.window.active_session() == Some(session)
        })
    }

    pub(crate) fn open_session_tiles(self, r: &mut ReadCx<'_>) -> Vec<picker::SessionTile> {
        let state = r.get(self.state);
        let terminals = r.get(self.terminals);
        r.with(self.snapshot, |snapshot| {
            let tiles = catalog(snapshot, &terminals, self.host, |catalog| {
                picker::session_tiles(catalog, &state.window)
            })
            .into_iter()
            .map(|tile| (tile.session, tile))
            .collect::<BTreeMap<_, _>>();
            state
                .window
                .open_sessions()
                .iter()
                .filter_map(|id| tiles.get(id).cloned())
                .collect()
        })
    }

    pub(crate) fn sidebar_groups(self, r: &mut ReadCx<'_>) -> Vec<picker::Group> {
        let mut state = r.get(self.state);
        state.window.close_overlay();
        let filter = if self.radar_sidebar(r) || r.get(self.sidebar_filter) {
            r.get(self.filter)
        } else {
            RadarFilter::default()
        };
        let terminals = r.get(self.terminals);
        r.with(self.snapshot, |snapshot| {
            catalog(snapshot, &terminals, self.host, |catalog| {
                picker::groups(catalog, &state.window, &filter)
            })
        })
    }

    pub(crate) fn navigation(self, r: &mut ReadCx<'_>, query: String) -> Vec<picker::Group> {
        let state = r.get(self.state);
        let mut filter = r.get(self.filter);
        filter.query = query;
        let terminals = r.get(self.terminals);
        r.with(self.snapshot, |snapshot| {
            catalog(snapshot, &terminals, self.host, |catalog| {
                picker::groups(catalog, &state.window, &filter)
            })
        })
    }

    pub(crate) fn show_picker(self, w: &mut WriteCx<'_>, place: BlockPlacement) {
        if !w.with(self.security, Option::is_some) {
            w.set(self.placement, Some(place));
            self.run(w, Action::GoToAnything);
        }
    }
}

fn content_for(proc: &ProcRecord) -> PaneContent {
    let kind = if matches!(proc.driver, octoii_core::DriverKind::Pty { .. }) {
        BlockKind::Terminal(proc.id)
    } else {
        BlockKind::Agent(proc.id)
    };
    PaneContent {
        block: BlockRef::for_kind(proc.session_id, &kind),
        kind,
        instance: Some(proc.instance()),
        title: proc
            .name
            .clone()
            .unwrap_or_else(|| proc.display_ref.clone()),
        cwd: (!proc.cwd_hint.is_empty()).then(|| proc.cwd_hint.clone()),
    }
}

mod activity;
mod layout;

pub use activity::apply_terminal_activity;

fn host_error(error: impl std::fmt::Display) -> WindowError {
    WindowError::Host {
        message: error.to_string(),
    }
}

pub fn dispatch_action(mount: &WindowMount, w: &mut WriteCx<'_>, window: WindowId, action: Action) {
    if let Some(shell) = mount.get(window) {
        shell.run(w, action);
    }
}

pub fn set_script_diagnostic(
    mount: &WindowMount,
    w: &mut WriteCx<'_>,
    window: WindowId,
    diagnostic: Option<String>,
) {
    if let Some(shell) = mount.get(window) {
        w.set_if_changed(shell.script_diagnostic, diagnostic);
    }
}

pub fn set_script_pickers(
    mount: &WindowMount,
    w: &mut WriteCx<'_>,
    window: WindowId,
    pickers: Vec<ConfiguredPicker>,
) {
    if let Some(shell) = mount.get(window) {
        w.set_if_changed(shell.script_pickers, pickers);
    }
}

pub fn set_script_shortcuts(
    mount: &WindowMount,
    w: &mut WriteCx<'_>,
    window: WindowId,
    shortcuts: Vec<ConfiguredShortcut>,
) {
    if let Some(shell) = mount.get(window) {
        w.set_if_changed(shell.script_shortcuts, shortcuts);
    }
}

/// Applies a command authorized by the daemon. Focus effects stay window-local.
pub fn display_command(
    mount: &WindowMount,
    app: &mut App,
    window: WindowId,
    command: WindowCommand,
) -> Result<(WindowReply, bool), WindowError> {
    let shell = mount.get(window).ok_or(WindowError::WindowUnavailable)?;
    app.update_window(window, |w| {
        let mut state = w.get(shell.state);
        let activate = match command {
            WindowCommand::Status => {
                return Ok((WindowReply::Status(Box::new(state.status())), false));
            }
            WindowCommand::Open {
                block,
                place,
                scope,
                focus,
            } => {
                state.check_scope(scope)?;
                if scope.is_some_and(|session| block.pane.block.session_id != session) {
                    return Err(WindowError::Unauthorized);
                }
                let browser_open = matches!(block.pane.kind, BlockKind::Browser(_));
                let focus = if browser_open {
                    let configuration = browser::valid_mount(&block)?;
                    let focus = focus
                        && configuration.controller == octoii_core::browser::BrowserOwner::Human;
                    if state.browser_mounts().contains_key(&block.pane.block)
                        && !browser::update_browser(shell, w, &block.pane, configuration.clone())
                    {
                        return Err(WindowError::PaneChanged);
                    }
                    focus
                } else {
                    focus
                };
                state.put(block, place, focus, shell.host)?;
                state.check_scope(scope)?;
                if place == BlockPlacement::Peek && (!browser_open || focus) {
                    shell.close_tool_peek(w);
                }
                focus
            }
            WindowCommand::Focus { pane } => {
                if !state.visible().any(|block| block.pane == pane) {
                    return Err(WindowError::PaneChanged);
                }
                let id = state.window.active_layout().and_then(|layout| {
                    layout
                        .tree
                        .panes()
                        .into_iter()
                        .find(|leaf| leaf.content.block == pane.block)
                        .map(|leaf| leaf.id)
                });
                if let Some(id) = id {
                    state.window.focus_local(id);
                }
                true
            }
            WindowCommand::ToggleFocus { scope, focus } => {
                state.check_scope(scope)?;
                state.window.toggle_focus();
                state.follow_scope = None;
                focus
            }
            WindowCommand::FocusFollow {
                enabled,
                scope,
                focus,
            } => {
                state.check_scope(scope)?;
                if enabled || matches!(state.window.chrome(), ChromeMode::Focus { .. }) {
                    state
                        .window
                        .set_chrome(ChromeMode::Focus { follow: enabled });
                }
                state.follow_scope = if enabled { scope } else { None };
                focus
            }
            WindowCommand::FollowBlock(block) => {
                if state.status().follow
                    && state
                        .follow_scope
                        .is_none_or(|scope| scope == block.pane.block.session_id)
                    && !state.visible().any(|current| current.pane == block.pane)
                {
                    state.put(block, BlockPlacement::Replace, false, shell.host)?;
                }
                false
            }
            WindowCommand::Capture { .. } => return Err(WindowError::CaptureUnavailable),
            WindowCommand::Browser { pane, command } => {
                let octoii_client::browser::BrowserCommand::Update(configuration) = *command else {
                    return Ok((
                        WindowReply::Browser(Err(
                            octoii_core::browser::BrowserError::ClientUnavailable,
                        )),
                        false,
                    ));
                };
                if !browser::update_browser(shell, w, &pane, configuration) {
                    return Err(WindowError::PaneChanged);
                }
                return Ok((
                    WindowReply::Browser(Ok(octoii_client::browser::BrowserCommandReply::Ack)),
                    false,
                ));
            }
        };
        shell.sync_browsers(w, state.browser_mounts());
        w.set_if_changed(shell.state, state);
        w.set_if_changed(shell.selection, None);
        // A modal host surface retains its input focus until authorized dismissal.
        let activate = activate && !w.with(shell.security, Option::is_some);
        if activate {
            w.focus_window(window);
        }
        Ok((WindowReply::Ack, activate))
    })
    .map_err(host_error)?
}

pub fn selected_session(
    mount: &WindowMount,
    app: &mut App,
    window: WindowId,
) -> Result<Option<SessionId>, AppError> {
    let Some(shell) = mount.get(window) else {
        return Ok(None);
    };
    app.update_window(window, |w| {
        w.with(shell.state, |state| state.window.active_session())
    })
}

pub fn selected_entries(
    mount: &WindowMount,
    app: &mut App,
    window: WindowId,
) -> Result<Option<(ProcInstance, Option<u64>)>, AppError> {
    let Some(shell) = mount.get(window) else {
        return Ok(None);
    };
    app.update_window(window, |w| {
        let instance = w.with(shell.state, |state| {
            let pane = state.window.focused_pane()?;
            matches!(pane.content.kind, BlockKind::Agent(_))
                .then_some(pane.content.instance)
                .flatten()
        })?;
        w.with(shell.snapshot, |snapshot| {
            let proc = snapshot
                .processes
                .iter()
                .find(|row| row.instance() == instance)?;
            if !proc.driver.has_entries() {
                return None;
            }
            let after = snapshot
                .proc_entries
                .get(&instance)
                .and_then(|tail| tail.entries.last())
                .map(|(seq, _)| *seq);
            Some((instance, after))
        })
    })
}

pub fn agent_sessions(
    mount: &WindowMount,
    app: &mut App,
    window: WindowId,
) -> Result<BTreeSet<SessionId>, AppError> {
    let Some(shell) = mount.get(window) else {
        return Ok(BTreeSet::new());
    };
    app.update_window(window, |w| {
        w.with(shell.state, |state| {
            state
                .window
                .active_layout()
                .into_iter()
                .flat_map(|layout| layout.tree.panes().into_iter().map(|pane| &pane.content))
                .chain(state.window.peek().map(|peek| &peek.content))
                .filter(|pane| matches!(pane.kind, BlockKind::Agent(_)))
                .map(|pane| pane.block.session_id)
                .collect()
        })
    })
}

pub fn active_terminal_pane(
    mount: &WindowMount,
    app: &mut App,
    window: WindowId,
) -> Result<Option<PaneRef>, AppError> {
    let Some(shell) = mount.get(window) else {
        return Ok(None);
    };
    app.update_window(window, |w| {
        w.with(shell.state, |state| {
            let focused = state.window.focused_pane().map(|pane| pane.content.block);
            state
                .visible()
                .filter(|block| matches!(block.pane.kind, BlockKind::Terminal(_)))
                .min_by_key(|block| Some(block.pane.block) != focused)
                .map(|block| block.pane.clone())
        })
    })
}

pub fn update(
    mount: &WindowMount,
    app: &mut App,
    window: WindowId,
    snapshot: WindowSnapshot,
) -> Result<(), AppError> {
    let Some(shell) = mount.get(window) else {
        return Ok(());
    };
    app.update_window(window, |w| {
        let alerts = w.with(shell.snapshot, |previous| {
            if previous.unavailable || snapshot.unavailable {
                return Vec::new();
            }
            snapshot
                .processes
                .iter()
                .filter_map(|proc| {
                    let old = previous.processes.iter().find(|row| {
                        row.instance() == proc.instance() && row.session_id == proc.session_id
                    })?;
                    let status = RadarStatus::from_proc_state(&proc.state);
                    (status != RadarStatus::from_proc_state(&old.state)).then_some((
                        proc.session_id,
                        proc.instance(),
                        status,
                    ))
                })
                .collect::<Vec<_>>()
        });
        let mut state = w.get(shell.state);
        if state.inline_diff.as_ref().is_some_and(|diff| {
            snapshot.unavailable
                || !snapshot
                    .processes
                    .iter()
                    .any(|proc| proc.session_id == diff.session && proc.instance() == diff.owner)
        }) {
            state.inline_diff = None;
        }
        if let Some(peek) = state.window.peek() {
            let registered = state.blocks.contains_key(&peek.content.block);
            let exact = snapshot
                .processes
                .iter()
                .any(|proc| Some(proc.instance()) == peek.content.instance);
            if !registered && !exact {
                state.window.set_peek(None);
            }
        }
        let first = state
            .window
            .active_session()
            .is_none()
            .then(|| snapshot.sessions.first().map(|row| row.id))
            .flatten();
        w.set_if_changed(shell.state, state);
        shell.prune_terminal_activity(w, &snapshot);
        let mut models = w.get(shell.models);
        models.retain(|instance, _| {
            snapshot
                .processes
                .iter()
                .any(|proc| proc.instance() == *instance)
        });
        w.set_if_changed(shell.models, models);
        w.set_if_changed(shell.snapshot, snapshot);
        if let Some(first) = first {
            shell.choose_session(w, first);
        }
        for (session, instance, status) in alerts {
            shell.queue_kernel_notification(w, session, instance, status);
        }
    })
}

pub fn take_intent(
    mount: &WindowMount,
    app: &mut App,
    window: WindowId,
) -> Result<Option<Intent>, AppError> {
    let Some(shell) = mount.get(window) else {
        return Ok(None);
    };
    app.update_window(window, |w| {
        let browsers = w.with(shell.state, State::browser_mounts);
        if w.with(shell.state, |state| {
            state
                .blocks
                .iter()
                .any(|(key, block)| block.browser.is_some() && !browsers.contains_key(key))
        }) {
            let mut state = w.get(shell.state);
            state
                .blocks
                .retain(|key, block| block.browser.is_none() || browsers.contains_key(key));
            w.set_if_changed(shell.state, state);
        }
        shell.sync_browsers(w, browsers);
        if let Some(intent) = w.get(shell.intent) {
            w.set(shell.intent, None);
            return Some(intent);
        }
        if let Some(width) = w.get(shell.sidebar_width_changed) {
            w.set(shell.sidebar_width_changed, None);
            return Some(Intent::SetSidebarWidth { width });
        }
        shell
            .take_browser_intent(w)
            .or_else(|| shell.take_tool(w).map(Intent::Tool))
            .or_else(|| shell.take_notification(w))
    })
}

pub fn write_notice(mount: &WindowMount, w: &mut WriteCx<'_>, window: WindowId, notice: String) {
    if w.window_id() == Some(window)
        && let Some(shell) = mount.get(window)
    {
        w.set_if_changed(shell.notice, Some(notice));
    }
}

pub fn show_notice(
    mount: &WindowMount,
    app: &mut App,
    window: WindowId,
    notice: Option<String>,
) -> Result<(), AppError> {
    let Some(shell) = mount.get(window) else {
        return Ok(());
    };
    app.update_window(window, |w| {
        w.set_if_changed(shell.notice, notice);
    })
}

pub fn complete_send(
    mount: &WindowMount,
    app: &mut App,
    window: WindowId,
    instance: ProcInstance,
    result: Result<(), String>,
) -> Result<(), AppError> {
    let Some(shell) = mount.get(window) else {
        return Ok(());
    };
    app.update_window(window, |w| {
        shell.document.complete_send(w, instance, result.is_ok());
        w.set_if_changed(shell.notice, result.err());
    })
}

pub fn complete_attachment_pick(
    mount: &WindowMount,
    app: &mut App,
    window: WindowId,
    instance: ProcInstance,
    result: Result<Vec<octoii_client::rpc::ComposerAttachment>, String>,
) -> Result<(), AppError> {
    let Some(shell) = mount.get(window) else {
        return Ok(());
    };
    app.update_window(window, |w| {
        match shell
            .document
            .complete_attachment_pick(w, shell, instance, result)
        {
            Ok(true) => {
                w.set_if_changed(shell.notice, None);
            }
            Ok(false) => {}
            Err(error) => {
                w.set_if_changed(shell.notice, Some(error));
            }
        }
    })
}

pub fn complete_configure(
    mount: &WindowMount,
    app: &mut App,
    window: WindowId,
    instance: ProcInstance,
    mode: RunMode,
    result: Result<(), String>,
) -> Result<(), AppError> {
    let Some(shell) = mount.get(window) else {
        return Ok(());
    };
    app.update_window(window, |w| {
        if result.is_ok() {
            let workspace = w.with(shell.snapshot, |snapshot| {
                let session = snapshot
                    .processes
                    .iter()
                    .find(|proc| proc.instance() == instance)?
                    .session_id;
                snapshot
                    .sessions
                    .iter()
                    .find(|row| row.id == session)
                    .map(|row| row.workspace)
            });
            if let Some(workspace) = workspace {
                let mut state = w.get(shell.state);
                state.prefs.entry(workspace).or_default().mode = mode;
                w.set_if_changed(shell.state, state);
            }
        }
        w.set_if_changed(shell.notice, result.err());
    })
}

pub fn complete_model(
    mount: &WindowMount,
    app: &mut App,
    window: WindowId,
    instance: ProcInstance,
    result: Result<Option<ModelInfo>, String>,
    remember: bool,
) -> Result<(), AppError> {
    let Some(shell) = mount.get(window) else {
        return Ok(());
    };
    app.update_window(window, |w| match result {
        Ok(info) => {
            let workspace = w.with(shell.snapshot, |snapshot| {
                let session = snapshot
                    .processes
                    .iter()
                    .find(|proc| proc.instance() == instance)?
                    .session_id;
                snapshot
                    .sessions
                    .iter()
                    .find(|row| row.id == session)
                    .map(|row| row.workspace)
            });
            let Some(workspace) = workspace else {
                return;
            };
            let mut models = w.get(shell.models);
            if let Some(info) = info {
                if remember {
                    let mut state = w.get(shell.state);
                    let prefs = state.prefs.entry(workspace).or_default();
                    prefs.model_id = Some(info.selected.reference.clone());
                    prefs.effort = info.selected.effort;
                    w.set_if_changed(shell.state, state);
                }
                models.insert(instance, info);
            } else {
                models.remove(&instance);
            }
            w.set_if_changed(shell.models, models);
        }
        Err(error) => {
            w.set_if_changed(shell.notice, Some(error));
        }
    })
}

/// Returns the live, typed Block subtree for this capture grant.
pub fn capture_pane(
    display: &WindowMount,
    app: &mut App,
    window_id: WindowId,
    pane: &PaneRef,
) -> Result<NodeId, WindowError> {
    let shell = display
        .get(window_id)
        .ok_or(WindowError::WindowUnavailable)?;
    let (artifact, security_active) = app
        .update_window(window_id, |w| {
            let artifact = w.with(shell.state, |state| {
                state.visible().find(|block| &block.pane == pane).cloned()
            });
            let security_active = w.with(shell.security, Option::is_some);
            (artifact, security_active)
        })
        .map_err(host_error)?;
    let artifact = artifact.ok_or(WindowError::PaneChanged)?;
    if matches!(pane.kind, BlockKind::Browser(_)) {
        return Err(WindowError::CaptureUnavailable);
    }
    let runtime = app.runtime();
    let window = runtime
        .window(window_id)
        .ok_or(WindowError::WindowUnavailable)?;
    let tree = window.tree();
    let security = tree.test_ids("host-security-surface");
    let peek = tree.test_ids("peek-content");
    let belongs =
        |modal, ids: &[NodeId]| matches!(ids, [id] if tree.subtree(modal).any(|node| node == *id));
    if security_active != tree.modal_layers().any(|modal| belongs(modal, security))
        || tree
            .modal_layers()
            .any(|modal| !belongs(modal, security) && !belongs(modal, peek))
    {
        return Err(WindowError::CaptureUnavailable);
    }
    let safe = |node| {
        tree.is_shown(node)
            && !security.iter().any(|&secret| {
                tree.subtree(secret).any(|descendant| descendant == node)
                    || tree.subtree(node).any(|descendant| descendant == secret)
            })
    };
    if matches!(
        pane.kind,
        BlockKind::Terminal(_) | BlockKind::Scene(_) | BlockKind::Agent(_)
    ) {
        let [node] = tree.test_ids(&pane_test_id("capture-block", pane)) else {
            return Err(WindowError::CaptureUnavailable);
        };
        return safe(*node).then_some(*node).ok_or(WindowError::PaneChanged);
    }
    let [node] = tree.test_ids(&pane_test_id(PANE, pane)) else {
        return Err(WindowError::CaptureUnavailable);
    };
    let [text] = tree.test_ids(&pane_test_id(CONTENT, pane)) else {
        return Err(WindowError::CaptureUnavailable);
    };
    if !safe(*node)
        || !tree.subtree(*node).any(|id| id == *text)
        || tree
            .text(*text)
            .is_none_or(|rendered| Some(rendered.text.as_ref()) != artifact.text.as_deref())
    {
        return Err(WindowError::PaneChanged);
    }
    Ok(*node)
}

pub fn sync_selection(
    display: &WindowMount,
    app: &mut App,
    window_id: WindowId,
) -> Result<(), AppError> {
    let Some(shell) = display.get(window_id) else {
        return Ok(());
    };
    let (blocks, agents) = app.update_window(window_id, |w| {
        let (blocks, panes) = w.with(shell.state, |state| {
            (
                state.visible().cloned().collect::<Vec<_>>(),
                state
                    .window
                    .active_layout()
                    .into_iter()
                    .flat_map(|layout| layout.tree.panes())
                    .filter(|pane| matches!(pane.content.kind, BlockKind::Agent(_)))
                    .filter(|pane| state.window.zoomed_pane().is_none_or(|id| id == pane.id))
                    .filter_map(|pane| Some((pane.content.block, pane.content.instance?)))
                    .collect::<BTreeSet<_>>(),
            )
        });
        let agents = w.with(shell.snapshot, |snapshot| {
            panes
                .into_iter()
                .filter_map(|(block, owner)| {
                    let cursor = snapshot.session_cursors.get(&block.session_id)?.clone();
                    let tail = snapshot.proc_entries.get(&owner)?.clone();
                    Some((
                        PaneRef {
                            block,
                            owner,
                            kind: BlockKind::Agent(owner.proc_id),
                            source_cursor: cursor,
                            recorded: None,
                        },
                        tail,
                    ))
                })
                .collect::<Vec<_>>()
        });
        (blocks, agents)
    })?;
    let selection = app.runtime().window(window_id).and_then(|window| {
        let tree = window.tree();
        let source_range = |id: &str, source: &str, require_node: Option<NodeId>| {
            let [region] = tree.test_ids(id) else {
                return None;
            };
            if !tree.is_shown(*region) {
                return None;
            }
            let document = tree.doc_selection(*region)?;
            let ranges = tree.selected_text_ranges(*region, document)?;
            let [(node, range)] = ranges.as_slice() else {
                return None;
            };
            if require_node.is_some_and(|expected| expected != *node)
                || tree.text(*node)?.text.as_ref() != source
                || range.is_empty()
            {
                return None;
            }
            Some(CiteRange {
                start: u32::try_from(range.start).ok()?,
                end: u32::try_from(range.end).ok()?,
            })
        };
        let docs = blocks.iter().filter_map(|block| {
            let [content] = tree.test_ids(&pane_test_id(CONTENT, &block.pane)) else {
                return None;
            };
            let range = source_range(
                &pane_test_id(REGION, &block.pane),
                block.text.as_deref()?,
                Some(*content),
            )?;
            AnchoredDraft::cite(block, range)
        });
        let messages = agents.iter().flat_map(|(pane, tail)| {
            tail.entries.iter().filter_map(|(seq, entry)| {
                let octoii_core::EntryBody::Message { markdown, .. } = &entry.body else {
                    return None;
                };
                let name = doc::message_test_id(pane.block.session_id, pane.owner, *seq);
                let range = source_range(&name, markdown, None)?;
                AnchoredDraft::cite_message(pane, *seq, markdown, range)
            })
        });
        let mut matches = docs.chain(messages);
        let selection = matches.next()?;
        matches.next().is_none().then_some(selection)
    });
    app.update_window(window_id, |w| w.set_if_changed(shell.selection, selection))?;

    Ok(())
}

pub fn take_submission(
    display: &WindowMount,
    app: &mut App,
    window: WindowId,
) -> Result<Option<Arc<AnchoredDraft>>, AppError> {
    let Some(shell) = display.get(window) else {
        return Ok(None);
    };
    app.update_window(window, |w| {
        if w.get(shell.submission) != Submission::Queued {
            return None;
        }
        let draft = w.get(shell.draft);
        w.set(
            shell.submission,
            if draft.is_some() {
                Submission::Sending
            } else {
                Submission::Idle
            },
        );
        draft
    })
}

pub fn complete_submission(
    display: &WindowMount,
    app: &mut App,
    window: WindowId,
    outcome: Result<(), String>,
) -> Result<(), AppError> {
    let Some(shell) = display.get(window) else {
        return Ok(());
    };
    app.update_window(window, |w| {
        if w.get(shell.submission) != Submission::Sending {
            return;
        }
        match outcome {
            Ok(()) => {
                w.set(shell.draft, None);
                w.set(shell.submission, Submission::Idle);
            }
            Err(error) => w.set(shell.submission, Submission::Failed(error)),
        }
    })
}

impl Shell {
    fn selected_draft(self, w: &mut WriteCx<'_>) -> Option<AnchoredDraft> {
        w.get(self.selection)
    }

    pub(crate) fn citation_composer_tray(self, session: SessionId, instance: ProcInstance) -> View {
        show(
            move |r| {
                r.with(self.draft, |draft| {
                    draft.as_ref().is_some_and(|draft| {
                        draft.pane.block.session_id == session && draft.owner() == instance
                    })
                })
            },
            move |_| self.citation_controls(),
        )
    }

    fn draft_view(self) -> View {
        show(
            move |r| {
                let Some(draft) = r.get(self.draft) else {
                    return false;
                };
                !r.with(self.state, |state| {
                    state.window.active_layout().is_some_and(|layout| {
                        layout.tree.panes().into_iter().any(|pane| {
                            state.window.zoomed_pane().is_none_or(|id| id == pane.id)
                                && pane.content.block.session_id == draft.pane.block.session_id
                                && pane.content.instance == Some(draft.owner())
                                && matches!(pane.content.kind, BlockKind::Agent(_))
                        })
                    })
                })
            },
            move |_| {
                crate::design::stream::reading_axis(
                    vstack()
                        .padding(Edges::vertical(12))
                        .child(self.citation_controls()),
                )
            },
        )
    }

    fn citation_controls(self) -> El {
        use crate::design::{composer::attachment_chip, controls::icon_action};
        use octara_kit::icons::{LINK, X};

        let busy = move |r: &mut ReadCx<'_>| r.with(self.submission, Submission::busy);
        vstack()
            .test_id("citation-draft")
            .fill_width()
            .min_width(0)
            .spacing(6)
            .child(attachment_chip(
                LINK,
                caption(move |r: &mut ReadCx<'_>| {
                    r.with(self.draft, |draft| {
                        draft
                            .as_ref()
                            .map_or_else(String::new, |draft| format!("Cite · {}", draft.excerpt))
                    })
                })
                .min_width(0)
                .truncate()
                .sensitive(),
                icon_action("draft-dismiss", "Remove citation", X, false, move |w| {
                    if !w.with(self.submission, Submission::busy) {
                        w.set(self.draft, None);
                        w.set(self.submission, Submission::Idle);
                    }
                })
                .disabled(busy),
            ))
            .child(
                hstack()
                    .align(Align::Center)
                    .min_width(0)
                    .spacing(6)
                    .child(
                        text_field(self.comment.into())
                            .label("Citation comment")
                            .placeholder("Add a comment")
                            .test_id("citation-draft-comment")
                            .grow(1.0)
                            .min_width(0)
                            .disabled(busy)
                            .build()
                            .sensitive(),
                    )
                    .child(
                        button(move |r: &mut ReadCx<'_>| {
                            r.with(self.submission, |state| match state {
                                Submission::Queued | Submission::Sending => "Sending…",
                                Submission::Failed(_) => "Retry citation",
                                Submission::Idle => "Send citation",
                            })
                        })
                        .control_size(ControlSize::Small)
                        .test_id("draft-send")
                        .disabled(move |r: &mut ReadCx<'_>| {
                            busy(r) || r.with(self.security, Option::is_some)
                        })
                        .on_tap(move |w| {
                            let Some(mut draft) = w.get(self.draft) else {
                                return;
                            };
                            if w.with(self.submission, Submission::busy)
                                || w.with(self.security, Option::is_some)
                            {
                                return;
                            }
                            Arc::make_mut(&mut draft).comment = w.get(self.comment);
                            w.set(self.draft, Some(draft));
                            w.set(self.submission, Submission::Queued);
                        }),
                    ),
            )
            .child(
                caption(move |r: &mut ReadCx<'_>| {
                    r.with(self.submission, |state| match state {
                        Submission::Failed(error) => error.clone(),
                        _ => String::new(),
                    })
                })
                .test_id("citation-draft-error")
                .foreground(ColorToken::Danger)
                .text_wrap(TextWrap::Words)
                .sensitive()
                .visible_when(move |r: &mut ReadCx<'_>| {
                    r.with(self.submission, |state| {
                        matches!(state, Submission::Failed(_))
                    })
                }),
            )
    }
}

#[cfg(test)]
mod tests;
