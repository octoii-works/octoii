use std::{collections::BTreeMap, fmt, sync::Arc};

use octara::prelude::*;
use octoii_client::workspace::DiffScope;
use octoii_core::agent::ViewVisibility;
use octoii_core::view::{
    ActiveViewContext, ArtifactManifest, DurableView, ViewAnchor, ViewKind, ViewPayload, ViewTarget,
};
use octoii_ui_core::{App, live::TerminalStreamState, prose::PeekTarget};
use serde::{Deserialize, Serialize};

use super::ThreadTabs;
use crate::views;

#[derive(Clone, Copy)]
pub struct PanelState {
    threads: Signal<BTreeMap<String, ThreadTabs>>,
    pub(crate) diff_layout: Signal<DiffLayout>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Deserialize, Serialize)]
pub(crate) enum DiffLayout {
    #[default]
    Unified,
    Split,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct TerminalPresentation {
    pub offset: u64,
    pub locked: Option<TerminalStreamState>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, Serialize)]
pub enum TabKey {
    Changes,
    Files,
    Terminals,
    Browser,
    Surfaces,
    Artifacts,
    View(String),
    Terminal(String),
    Artifact(String),
    Target(usize),
}

impl fmt::Display for TabKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Changes => f.write_str("changes"),
            Self::Files => f.write_str("files"),
            Self::Terminals => f.write_str("terminals"),
            Self::Browser => f.write_str("browser"),
            Self::Surfaces => f.write_str("surfaces"),
            Self::Artifacts => f.write_str("artifacts"),
            Self::View(id) => write!(f, "view-{id}"),
            Self::Terminal(id) => write!(f, "terminal-{id}"),
            Self::Artifact(id) => write!(f, "artifact-{id}"),
            Self::Target(index) => write!(f, "target-{index}"),
        }
    }
}

impl TabKey {
    fn focus_id(&self) -> String {
        match self {
            Self::View(id) => id.clone(),
            key => format!("panel:{key}"),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Tab {
    pub(super) key: TabKey,
    pub(super) label: String,
    pub(super) kind: ViewKind,
}

pub(super) type DurableRows<T> = BTreeMap<String, Arc<T>>;

impl Tab {
    fn new(key: TabKey, label: impl Into<String>, kind: ViewKind) -> Self {
        Self {
            key,
            label: label.into(),
            kind,
        }
    }
}

impl PanelState {
    pub fn bind(b: &mut BuildCx<'_>) -> Self {
        let panel = Self {
            threads: b.persisted("octoii.panel-tabs", BTreeMap::new),
            diff_layout: b.persisted("octoii.diff-layout", DiffLayout::default),
        };
        b.provide(panel);
        panel
    }

    pub fn from_context(b: &BuildCx<'_>) -> Self {
        b.context::<Self>().expect("panel state")
    }

    fn read<T>(
        self,
        r: &mut ReadCx<'_>,
        thread: &str,
        read: impl FnOnce(Option<&ThreadTabs>) -> T,
    ) -> T {
        r.with(self.threads, |threads| read(threads.get(thread)))
    }

    fn mutate(
        self,
        w: &mut WriteCx<'_>,
        thread: &str,
        update: impl FnOnce(&mut ThreadTabs) -> bool,
    ) {
        w.mutate(self.threads, |threads| {
            if let Some(tabs) = threads.get_mut(thread) {
                return update(tabs);
            }
            let mut tabs = ThreadTabs::default();
            let changed = update(&mut tabs);
            if changed {
                threads.insert(thread.into(), tabs);
            }
            changed
        });
    }

    pub(super) fn visible_tabs(
        self,
        r: &mut ReadCx<'_>,
        thread: &str,
        views: Option<&DurableRows<DurableView>>,
        artifacts: Option<&DurableRows<ArtifactManifest>>,
    ) -> Vec<Tab> {
        self.read(r, thread, |state| visible_tabs(state, views, artifacts))
    }

    pub(crate) fn change_scope(self, r: &mut ReadCx<'_>, thread: &str) -> DiffScope {
        self.read(r, thread, |tabs| tabs.and_then(|tabs| tabs.change_scope))
            .unwrap_or(DiffScope::Uncommitted)
    }

    #[cfg(test)]
    pub(super) fn set_tab_order(self, w: &mut WriteCx<'_>, thread: &str, order: Vec<TabKey>) {
        self.mutate(w, thread, |tabs| {
            replace_if_changed(&mut tabs.tab_order, order)
        });
    }

    pub fn set_change_scope(self, w: &mut WriteCx<'_>, thread: &str, scope: DiffScope) {
        self.mutate(w, thread, |tabs| {
            let scope_changed = replace_if_changed(&mut tabs.change_scope, Some(scope));
            let path_cleared = tabs.change_path.take().is_some();
            let anchor_cleared = tabs.anchors.remove(&TabKey::Changes).is_some();
            scope_changed || path_cleared || anchor_cleared
        });
    }

    pub fn change_path(self, r: &mut ReadCx<'_>, thread: &str) -> Option<String> {
        self.read(r, thread, |tabs| {
            tabs.and_then(|tabs| tabs.change_path.clone())
        })
    }

    pub(crate) fn set_change_path(self, w: &mut WriteCx<'_>, thread: &str, path: String) {
        self.mutate(w, thread, |tabs| {
            let path_changed = replace_if_changed(&mut tabs.change_path, Some(path));
            let anchor_cleared = tabs.anchors.remove(&TabKey::Changes).is_some();
            path_changed || anchor_cleared
        });
    }

    pub(crate) fn file(self, r: &mut ReadCx<'_>, thread: &str) -> Option<String> {
        self.read(r, thread, |tabs| tabs.and_then(|tabs| tabs.file.clone()))
    }

    pub(crate) fn set_file(self, w: &mut WriteCx<'_>, thread: &str, path: String) {
        self.mutate(w, thread, |tabs| {
            let path_changed = replace_if_changed(&mut tabs.file, Some(path));
            let anchor_cleared = tabs.anchors.remove(&TabKey::Files).is_some();
            path_changed || anchor_cleared
        });
    }

    pub(crate) fn clear_file(self, w: &mut WriteCx<'_>, thread: &str) {
        self.mutate(w, thread, |tabs| {
            let path_cleared = tabs.file.take().is_some();
            let anchor_cleared = tabs.anchors.remove(&TabKey::Files).is_some();
            path_cleared || anchor_cleared
        });
    }

    pub(crate) fn browser_url(self, r: &mut ReadCx<'_>, thread: &str) -> Option<String> {
        self.read(r, thread, |tabs| {
            tabs.and_then(|tabs| tabs.browser_url.clone())
        })
    }

    pub(crate) fn set_browser_url(self, w: &mut WriteCx<'_>, thread: &str, url: String) {
        self.mutate(w, thread, |tabs| {
            replace_if_changed(&mut tabs.browser_url, Some(url))
        });
    }

    pub(crate) fn set_anchor(
        self,
        w: &mut WriteCx<'_>,
        thread: &str,
        key: TabKey,
        anchor: ViewAnchor,
    ) {
        self.mutate(w, thread, |tabs| {
            if let Some(current) = tabs.anchors.get_mut(&key) {
                return replace_if_changed(current, anchor);
            }
            tabs.anchors.insert(key, anchor);
            true
        });
    }

    pub(crate) fn anchor(
        self,
        r: &mut ReadCx<'_>,
        thread: &str,
        key: &TabKey,
    ) -> Option<ViewAnchor> {
        self.read(r, thread, |tabs| {
            tabs.and_then(|tabs| tabs.anchors.get(key).cloned())
        })
    }

    pub(crate) fn terminal(
        self,
        r: &mut ReadCx<'_>,
        thread: &str,
        key: &TabKey,
    ) -> TerminalPresentation {
        self.read(r, thread, |tabs| {
            tabs.and_then(|tabs| tabs.terminals.get(key).cloned())
        })
        .unwrap_or_default()
    }

    pub(crate) fn update_terminal(
        self,
        w: &mut WriteCx<'_>,
        thread: &str,
        key: &TabKey,
        update: impl FnOnce(&mut TerminalPresentation),
    ) {
        self.mutate(w, thread, |tabs| {
            if let Some(terminal) = tabs.terminals.get_mut(key) {
                let previous = terminal.clone();
                update(terminal);
                return *terminal != previous;
            }
            let mut terminal = TerminalPresentation::default();
            update(&mut terminal);
            if terminal == TerminalPresentation::default() {
                return false;
            }
            tabs.terminals.insert(key.clone(), terminal);
            true
        });
    }

    pub(crate) fn target(
        self,
        r: &mut ReadCx<'_>,
        thread: &str,
        index: usize,
    ) -> Option<ViewTarget> {
        self.read(r, thread, |tabs| {
            tabs.and_then(|tabs| tabs.targets.get(index).cloned())
        })
    }
}

fn replace_if_changed<T: PartialEq>(current: &mut T, next: T) -> bool {
    if *current == next {
        return false;
    }
    *current = next;
    true
}

pub const BUILTIN_TABS: [(TabKey, &str, ViewKind); 6] = [
    (TabKey::Changes, "Changes", ViewKind::Diff),
    (TabKey::Files, "Files", ViewKind::File),
    (TabKey::Terminals, "Terminal", ViewKind::Terminal),
    (TabKey::Browser, "Browser", ViewKind::Browser),
    (TabKey::Surfaces, "Surface", ViewKind::Surface),
    (TabKey::Artifacts, "Artifact", ViewKind::Artifact),
];

fn tabs(app: App, panel: PanelState, r: &mut ReadCx<'_>, thread: &str) -> Vec<Tab> {
    let projection = app.data.thread(r, thread);
    panel.visible_tabs(
        r,
        thread,
        projection.as_ref().map(|thread| thread.views.as_ref()),
        projection.as_ref().map(|thread| thread.artifacts.as_ref()),
    )
}

fn visible_tabs(
    state: Option<&ThreadTabs>,
    views: Option<&DurableRows<DurableView>>,
    artifacts: Option<&DurableRows<ArtifactManifest>>,
) -> Vec<Tab> {
    let mut result = Vec::new();
    if let Some(state) = state {
        result.extend(
            state
                .tabs
                .iter()
                .filter_map(|key| tab(key, state, artifacts)),
        );
    }
    if let Some(views) = views {
        result.extend(views.values().filter_map(|view| {
            let dismissed = state.and_then(|state| state.dismissed.get(&view.id));
            (view.open && dismissed != Some(&view.revision))
                .then(|| Tab::new(TabKey::View(view.id.clone()), &view.title, view.kind()))
        }));
    }
    if let Some(state) = state {
        result.sort_by_key(|tab| {
            state
                .tab_order
                .iter()
                .position(|key| key == &tab.key)
                .unwrap_or(usize::MAX)
        });
    }
    result
}

fn tab(
    key: &TabKey,
    state: &ThreadTabs,
    artifacts: Option<&DurableRows<ArtifactManifest>>,
) -> Option<Tab> {
    match key {
        TabKey::Files if let Some(path) = state.file.as_deref() => {
            Some(Tab::new(key.clone(), views::basename(path), ViewKind::File))
        }
        TabKey::Terminal(id) => Some(Tab::new(key.clone(), id, ViewKind::Terminal)),
        TabKey::Artifact(id) => {
            let manifest = artifacts?.get(id)?;
            Some(Tab::new(key.clone(), &manifest.title, ViewKind::Artifact))
        }
        TabKey::Target(index) => {
            let target = state.targets.get(*index)?;
            Some(Tab::new(
                key.clone(),
                views::target_label(target),
                target.kind(),
            ))
        }
        TabKey::View(_) => None,
        _ => BUILTIN_TABS
            .into_iter()
            .find(|(tab, _, _)| tab == key)
            .map(|(tab, label, kind)| Tab::new(tab, label, kind)),
    }
}

pub(super) fn selected<'a>(
    r: &mut ReadCx<'_>,
    app: App,
    panel: PanelState,
    thread: &str,
    mut keys: impl Iterator<Item = &'a TabKey> + Clone,
) -> Option<TabKey> {
    let local = panel.read(r, thread, |state| {
        state.and_then(|state| state.focused.clone())
    });
    r.with(app.data.focused_views, |focus| {
        focus
            .get(thread)
            .and_then(|id| keys.clone().find(|key| key.focus_id() == *id))
            .or_else(|| local.and_then(|local| keys.clone().find(|key| **key == local)))
            .or_else(|| keys.next())
            .cloned()
    })
}

pub(super) fn focus(
    w: &mut WriteCx<'_>,
    app: App,
    panel: PanelState,
    thread: &str,
    key: Option<&TabKey>,
) {
    panel.mutate(w, thread, |state| {
        replace_if_changed(&mut state.focused, key.cloned())
    });
    let id = key.map(TabKey::focus_id).unwrap_or_default();
    if let Err(error) = app
        .runtime(w)
        .reactive()
        .focus_view(thread.into(), id.clone())
    {
        app.report(w, error);
        return;
    }
    w.mutate(app.data.focused_views, |focus| {
        if focus.get(thread) == Some(&id) {
            return false;
        }
        focus.insert(thread.into(), id);
        true
    });
}

pub fn open_tab(w: &mut WriteCx<'_>, app: App, panel: PanelState, thread: &str, key: TabKey) {
    panel.mutate(w, thread, |state| {
        if let TabKey::View(id) = &key {
            return state.dismissed.remove(id).is_some();
        }
        if state.tabs.contains(&key) {
            return false;
        }
        state.tabs.push(key.clone());
        true
    });
    if let TabKey::View(id) = &key
        && w.read(|r| {
            app.data
                .thread(r, thread)
                .is_some_and(|thread| thread.views.get(id).is_some_and(|view| !view.open))
        })
    {
        set_visibility(w, app, thread, id, ViewVisibility::Open);
    }
    focus(w, app, panel, thread, Some(&key));
    w.set_if_changed(app.layout.panel_open, true);
}

pub(crate) fn open_target(
    w: &mut WriteCx<'_>,
    app: App,
    panel: PanelState,
    thread: &str,
    target: ViewTarget,
) {
    let (existing, next) = w.read(|r| {
        panel.read(r, thread, |state| {
            state.map_or((None, 0), |state| {
                (
                    state.targets.iter().position(|entry| *entry == target),
                    state.targets.len(),
                )
            })
        })
    });
    if existing.is_none() {
        panel.mutate(w, thread, |state| {
            state.targets.push(target);
            true
        });
    }
    open_tab(
        w,
        app,
        panel,
        thread,
        TabKey::Target(existing.unwrap_or(next)),
    );
}

pub fn open_view(w: &mut WriteCx<'_>, app: &App, panel: PanelState, thread: &str, id: &str) {
    open_tab(w, *app, panel, thread, TabKey::View(id.into()));
}

pub fn open_peek(
    w: &mut WriteCx<'_>,
    app: App,
    panel: PanelState,
    thread: &str,
    target: &PeekTarget,
) {
    match target {
        PeekTarget::View(id) => open_view(w, &app, panel, thread, id),
        PeekTarget::File { path, anchor } => {
            panel.set_file(w, thread, path.clone());
            panel.set_anchor(w, thread, TabKey::Files, anchor.clone());
            open_tab(w, app, panel, thread, TabKey::Files);
        }
    }
    w.request_command_after_commit("workbench.focus-active-pane");
}

pub fn open_changes(w: &mut WriteCx<'_>, app: &App, panel: PanelState, path: Option<String>) {
    let Some(thread) = w.get(app.layout.current) else {
        return;
    };
    if let Some(path) = path {
        panel.set_change_path(w, &thread, path);
    }
    open_tab(w, *app, panel, &thread, TabKey::Changes);
}

pub(crate) fn close_tab(
    w: &mut WriteCx<'_>,
    app: App,
    panel: PanelState,
    thread: &str,
    key: &TabKey,
) {
    let (all, active, revision) = w.read(|r| {
        let all = tabs(app, panel, r, thread);
        let active = selected(r, app, panel, thread, all.iter().map(|tab| &tab.key));
        let revision = match key {
            TabKey::View(id) => app
                .data
                .thread(r, thread)
                .and_then(|thread| thread.views.get(id).map(|view| view.revision)),
            _ => None,
        };
        (all, active, revision)
    });
    panel.mutate(w, thread, |state| {
        let previous_count = state.tabs.len();
        state.tabs.retain(|tab| tab != key);
        let previous_order = state.tab_order.len();
        state.tab_order.retain(|tab| tab != key);
        let anchor_cleared = state.anchors.remove(key).is_some();
        let terminal_cleared = state.terminals.remove(key).is_some();
        let dismissed = match (key, revision) {
            (TabKey::View(id), Some(revision)) => {
                state.dismissed.insert(id.clone(), revision) != Some(revision)
            }
            _ => false,
        };
        state.tabs.len() != previous_count
            || state.tab_order.len() != previous_order
            || anchor_cleared
            || terminal_cleared
            || dismissed
    });
    if let TabKey::View(id) = key {
        set_visibility(w, app, thread, id, ViewVisibility::Closed);
    }
    let empty_after_close = w.read(|r| tabs(app, panel, r, thread).is_empty());
    if empty_after_close {
        if w.get(app.layout.current).as_deref() == Some(thread) {
            w.set(app.layout.panel_open, false);
            w.set(app.layout.panel_filled, false);
            w.request_command_after_commit("workbench.focus-conversation");
        }
        return;
    }
    if active.as_ref() == Some(key) {
        let neighbor = all
            .iter()
            .position(|tab| &tab.key == key)
            .and_then(|index| {
                index
                    .checked_sub(1)
                    .and_then(|previous| all.get(previous))
                    .or_else(|| all.get(index + 1))
            });
        focus(w, app, panel, thread, neighbor.map(|tab| &tab.key));
    }
}

fn set_visibility(
    w: &mut WriteCx<'_>,
    app: App,
    thread: &str,
    id: &str,
    visibility: ViewVisibility,
) {
    let runtime = app.runtime(w);
    let thread = thread.to_owned();
    let id = id.to_owned();
    app.run(
        w,
        "Set view visibility",
        async move { runtime.set_view_visibility(&thread, id, visibility).await },
        |_, _| {},
    );
}

pub fn active_context(
    r: &mut ReadCx<'_>,
    app: &App,
    panel: PanelState,
    thread: &str,
) -> Option<ActiveViewContext> {
    if !r.get(app.layout.panel_open) {
        return None;
    }
    let all = tabs(*app, panel, r, thread);
    let key = selected(r, *app, panel, thread, all.iter().map(|tab| &tab.key))?;
    let kind = all.iter().find(|tab| tab.key == key)?.kind;
    let anchor = panel.anchor(r, thread, &key);
    let (id, initial) = match &key {
        TabKey::Changes => (
            views::diff_id(panel.change_path(r, thread).as_deref()),
            ViewAnchor::Whole,
        ),
        TabKey::Files => (views::file_id(&panel.file(r, thread)?), ViewAnchor::Whole),
        TabKey::Browser => (
            format!("browser:{}", panel.browser_url(r, thread)?),
            ViewAnchor::Whole,
        ),
        TabKey::Target(index) => views::target_context(&panel.target(r, thread, *index)?),
        TabKey::Terminal(id) => (format!("terminal:{id}"), ViewAnchor::Whole),
        TabKey::Artifact(id) => (format!("artifact:{id}"), ViewAnchor::Whole),
        TabKey::View(id) => {
            let projection = app.data.thread(r, thread)?;
            let view = projection.views.get(id)?;
            let location = match &view.content {
                octoii_core::view::ViewPayload::Target(target) => views::target_context(target).1,
                octoii_core::view::ViewPayload::Surface(_) => ViewAnchor::Whole,
            };
            (id.clone(), location)
        }
        TabKey::Terminals | TabKey::Surfaces | TabKey::Artifacts => return None,
    };
    Some(ActiveViewContext {
        view_id: id,
        kind,
        location: anchor.unwrap_or(initial),
    })
}

pub fn browser_is_active(r: &mut ReadCx<'_>, app: App, panel: PanelState) -> bool {
    if !r.get(app.layout.panel_open) {
        return false;
    }
    let Some(thread) = r.get(app.layout.current) else {
        return false;
    };
    let all = tabs(app, panel, r, &thread);
    match selected(r, app, panel, &thread, all.iter().map(|tab| &tab.key)) {
        Some(TabKey::Browser) => true,
        Some(TabKey::Target(index)) => {
            matches!(
                panel.target(r, &thread, index),
                Some(ViewTarget::Browser { .. })
            )
        }
        Some(TabKey::View(id)) => app.data.thread(r, &thread).is_some_and(|thread| {
            thread.views.get(&id).is_some_and(|view| {
                matches!(
                    view.content,
                    ViewPayload::Target(ViewTarget::Browser { .. })
                )
            })
        }),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, rc::Rc};

    use octara::AppRuntime;
    use octoii_client::reactive::ThreadProjection;
    use octoii_core::view::{SurfaceContent, ViewPayload};

    use super::*;

    #[test]
    fn reselecting_a_file_only_invalidates_readers_when_its_anchor_is_cleared() {
        let mut runtime = AppRuntime::new(|_, _| unreachable!());
        let reads = Rc::new(Cell::new(0));
        let (panel, reader) = runtime
            .build(|b| {
                let panel = PanelState::bind(b);
                let reads = reads.clone();
                let reader = b.memo(move |r| {
                    reads.set(reads.get() + 1);
                    (
                        panel.file(r, "thread"),
                        panel.anchor(r, "thread", &TabKey::Files),
                    )
                });
                (panel, reader)
            })
            .unwrap();
        runtime
            .update(None, |w| {
                panel.set_file(w, "thread", "src/lib.rs".into());
                panel.set_anchor(w, "thread", TabKey::Files, ViewAnchor::Whole);
                assert_eq!(
                    w.get(reader),
                    (Some("src/lib.rs".into()), Some(ViewAnchor::Whole))
                );
                panel.set_file(w, "thread", "src/lib.rs".into());
                assert_eq!(w.get(reader), (Some("src/lib.rs".into()), None));

                let previous = reads.get();
                panel.set_file(w, "thread", "src/lib.rs".into());
                assert_eq!(w.get(reader), (Some("src/lib.rs".into()), None));
                assert_eq!(reads.get(), previous);
            })
            .unwrap();
    }

    #[test]
    fn tabs_bind_durable_open_state_and_local_dismissal_by_revision() {
        let mut state = ThreadTabs {
            tabs: vec![TabKey::Changes, TabKey::Files],
            file: Some("src/lib.rs".into()),
            dismissed: BTreeMap::from([("surface".into(), 1)]),
            ..ThreadTabs::default()
        };
        let view = DurableView {
            id: "surface".into(),
            title: "Checks".into(),
            revision: 1,
            open: true,
            content: ViewPayload::Surface(SurfaceContent::Checklist { items: Vec::new() }),
        };
        let mut projection = ThreadProjection::default();
        Arc::make_mut(&mut projection.views).insert(view.id.clone(), Arc::new(view.clone()));

        let tabs = visible_tabs(Some(&state), Some(&projection.views), None);
        assert_eq!(
            tabs.iter()
                .map(|tab| tab.label.as_str())
                .collect::<Vec<_>>(),
            vec!["Changes", "lib.rs"]
        );

        Arc::make_mut(&mut projection.views).insert(
            view.id.clone(),
            Arc::new(DurableView {
                revision: 2,
                ..view.clone()
            }),
        );
        let tabs = visible_tabs(Some(&state), Some(&projection.views), None);
        assert_eq!(
            tabs.last().map(|tab| &tab.key),
            Some(&TabKey::View("surface".into()))
        );

        state.tab_order = vec![TabKey::View("surface".into()), TabKey::Files];
        let ordered = visible_tabs(Some(&state), Some(&projection.views), None);
        assert!(ordered.into_iter().map(|tab| tab.key).eq([
            TabKey::View("surface".into()),
            TabKey::Files,
            TabKey::Changes,
        ]));

        state.dismissed.clear();
        Arc::make_mut(&mut projection.views).insert(
            view.id.clone(),
            Arc::new(DurableView {
                open: false,
                ..view
            }),
        );
        assert_eq!(
            visible_tabs(Some(&state), Some(&projection.views), None).len(),
            2
        );
    }
}
