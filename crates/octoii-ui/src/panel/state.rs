use std::{collections::BTreeMap, fmt, sync::Arc};

use octara::prelude::*;
use octoii_core::agent::ViewVisibility;
use octoii_core::view::{
    ActiveViewContext, ArtifactManifest, DurableView, ViewAnchor, ViewKind, ViewTarget,
};
use octoii_runtime::workspace::DiffScope;
use serde::{Deserialize, Serialize};

use super::ThreadTabs;
use crate::{App, views};

#[derive(Clone, Copy)]
pub(crate) struct PanelState {
    threads: Signal<BTreeMap<String, ThreadTabs>>,
}

#[derive(Clone, Default)]
pub(crate) struct TerminalPresentation {
    pub offset: u64,
    pub locked: Option<Arc<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, Serialize)]
pub(crate) enum TabKey {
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
    pub(crate) fn new(b: &mut BuildCx<'_>) -> Self {
        Self {
            threads: b.persisted("octoii.panel-tabs", BTreeMap::new),
        }
    }

    fn read<T>(
        self,
        r: &mut ReadCx<'_>,
        thread: &str,
        read: impl FnOnce(Option<&ThreadTabs>) -> T,
    ) -> T {
        r.with(self.threads, |threads| read(threads.get(thread)))
    }

    fn update<T>(
        self,
        w: &mut WriteCx<'_>,
        thread: &str,
        update: impl FnOnce(&mut ThreadTabs) -> T,
    ) -> T {
        w.update(self.threads, |threads| {
            update(threads.entry(thread.into()).or_default())
        })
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

    pub(crate) fn set_change_scope(self, w: &mut WriteCx<'_>, thread: &str, scope: DiffScope) {
        self.update(w, thread, |tabs| {
            tabs.change_scope = Some(scope);
            tabs.change_path = None;
            tabs.anchors.remove(&TabKey::Changes);
        });
    }

    pub(crate) fn change_path(self, r: &mut ReadCx<'_>, thread: &str) -> Option<String> {
        self.read(r, thread, |tabs| {
            tabs.and_then(|tabs| tabs.change_path.clone())
        })
    }

    pub(crate) fn set_change_path(self, w: &mut WriteCx<'_>, thread: &str, path: String) {
        self.update(w, thread, |tabs| {
            tabs.change_path = Some(path);
            tabs.anchors.remove(&TabKey::Changes);
        });
    }

    pub(crate) fn file(self, r: &mut ReadCx<'_>, thread: &str) -> Option<String> {
        self.read(r, thread, |tabs| tabs.and_then(|tabs| tabs.file.clone()))
    }

    pub(crate) fn set_file(self, w: &mut WriteCx<'_>, thread: &str, path: String) {
        self.update(w, thread, |tabs| {
            tabs.file = Some(path);
            tabs.anchors.remove(&TabKey::Files);
        });
    }

    pub(crate) fn browser_url(self, r: &mut ReadCx<'_>, thread: &str) -> Option<String> {
        self.read(r, thread, |tabs| {
            tabs.and_then(|tabs| tabs.browser_url.clone())
        })
    }

    pub(crate) fn set_browser_url(self, w: &mut WriteCx<'_>, thread: &str, url: String) {
        self.update(w, thread, |tabs| tabs.browser_url = Some(url));
    }

    pub(crate) fn set_anchor(
        self,
        w: &mut WriteCx<'_>,
        thread: &str,
        key: TabKey,
        anchor: ViewAnchor,
    ) {
        self.update(w, thread, |tabs| tabs.anchors.insert(key, anchor));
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
        self.update(w, thread, |tabs| {
            update(tabs.terminals.entry(key.clone()).or_default())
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

pub(crate) const BUILTIN_TABS: [(TabKey, &str, ViewKind); 6] = [
    (TabKey::Changes, "Changes", ViewKind::Diff),
    (TabKey::Files, "Files", ViewKind::File),
    (TabKey::Terminals, "Terminal", ViewKind::Terminal),
    (TabKey::Browser, "Browser", ViewKind::Browser),
    (TabKey::Surfaces, "Surface", ViewKind::Surface),
    (TabKey::Artifacts, "Artifact", ViewKind::Artifact),
];

fn tabs(app: App, r: &mut ReadCx<'_>, thread: &str) -> Vec<Tab> {
    let projection = app.data.thread(r, thread);
    app.layout.panel.visible_tabs(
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
    thread: &str,
    mut keys: impl Iterator<Item = &'a TabKey> + Clone,
) -> Option<TabKey> {
    let local = app.layout.panel.read(r, thread, |state| {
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

pub(super) fn focus(w: &mut WriteCx<'_>, app: App, thread: &str, key: Option<&TabKey>) {
    app.layout
        .panel
        .update(w, thread, |state| state.focused = key.cloned());
    let id = key.map(TabKey::focus_id).unwrap_or_default();
    if let Err(error) = app
        .runtime(w)
        .reactive()
        .focus_view(thread.into(), id.clone())
    {
        app.report(w, error);
        return;
    }
    w.update(app.data.focused_views, |focus| {
        focus.insert(thread.into(), id)
    });
}

pub(crate) fn open_tab(w: &mut WriteCx<'_>, app: App, thread: &str, key: TabKey) {
    app.layout.panel.update(w, thread, |state| {
        if let TabKey::View(id) = &key {
            state.dismissed.remove(id);
        } else if !state.tabs.contains(&key) {
            state.tabs.push(key.clone());
        }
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
    focus(w, app, thread, Some(&key));
    w.set_if_changed(app.layout.panel_open, true);
}

pub(crate) fn open_target(w: &mut WriteCx<'_>, app: App, thread: &str, target: ViewTarget) {
    let index = app.layout.panel.update(w, thread, |state| {
        if let Some(index) = state.targets.iter().position(|entry| *entry == target) {
            return index;
        }
        state.targets.push(target);
        state.targets.len() - 1
    });
    open_tab(w, app, thread, TabKey::Target(index));
}

pub(crate) fn open_view(w: &mut WriteCx<'_>, app: &App, thread: &str, id: &str) {
    open_tab(w, *app, thread, TabKey::View(id.into()));
}

pub(crate) fn open_changes(w: &mut WriteCx<'_>, app: &App, path: Option<String>) {
    let Some(thread) = w.get(app.layout.current) else {
        return;
    };
    if let Some(path) = path {
        app.layout.panel.set_change_path(w, &thread, path);
    }
    open_tab(w, *app, &thread, TabKey::Changes);
}

pub(super) fn close_tab(w: &mut WriteCx<'_>, app: App, thread: &str, key: &TabKey) {
    let (all, active, revision) = w.read(|r| {
        let all = tabs(app, r, thread);
        let active = selected(r, app, thread, all.iter().map(|tab| &tab.key));
        let revision = match key {
            TabKey::View(id) => app
                .data
                .thread(r, thread)
                .and_then(|thread| thread.views.get(id).map(|view| view.revision)),
            _ => None,
        };
        (all, active, revision)
    });
    app.layout.panel.update(w, thread, |state| {
        state.tabs.retain(|tab| tab != key);
        state.anchors.remove(key);
        state.terminals.remove(key);
        if let (TabKey::View(id), Some(revision)) = (key, revision) {
            state.dismissed.insert(id.clone(), revision);
        }
    });
    if let TabKey::View(id) = key {
        set_visibility(w, app, thread, id, ViewVisibility::Closed);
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
        focus(w, app, thread, neighbor.map(|tab| &tab.key));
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

pub(crate) fn active_context(
    r: &mut ReadCx<'_>,
    app: &App,
    thread: &str,
) -> Option<ActiveViewContext> {
    if !r.get(app.layout.panel_open) {
        return None;
    }
    let all = tabs(*app, r, thread);
    let key = selected(r, *app, thread, all.iter().map(|tab| &tab.key))?;
    let kind = all.iter().find(|tab| tab.key == key)?.kind;
    let anchor = app.layout.panel.anchor(r, thread, &key);
    let (id, initial) = match &key {
        TabKey::Changes => (
            views::diff_id(app.layout.panel.change_path(r, thread).as_deref()),
            ViewAnchor::Whole,
        ),
        TabKey::Files => (
            views::file_id(&app.layout.panel.file(r, thread)?),
            ViewAnchor::Whole,
        ),
        TabKey::Browser => (
            format!("browser:{}", app.layout.panel.browser_url(r, thread)?),
            ViewAnchor::Whole,
        ),
        TabKey::Target(index) => {
            views::target_context(&app.layout.panel.target(r, thread, *index)?)
        }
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

#[cfg(test)]
mod tests {
    use octoii_core::view::{SurfaceContent, ViewPayload};
    use octoii_runtime::reactive::ThreadProjection;

    use super::*;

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
