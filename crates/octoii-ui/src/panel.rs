use std::{collections::BTreeMap, fmt, sync::Arc};

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    ButtonVariant, Size, button_part,
    headless::{TabsState, tabs::Activation, tabs::Orientation},
    icon_button, popover, separator,
};
use octoii_core::agent::ViewVisibility;
use octoii_core::view::{ActiveViewContext, ViewAnchor, ViewKind, ViewTarget};
use octoii_runtime::{reactive::ThreadProjection, workspace::DiffScope};
use serde::{Deserialize, Serialize};

use crate::{
    App,
    shell::{ChromePadding, chrome_padding},
    views,
};

#[derive(Clone, Copy)]
pub(crate) struct PanelState {
    threads: Signal<BTreeMap<String, ThreadTabs>>,
}

#[derive(Default, Deserialize, Serialize)]
struct ThreadTabs {
    tabs: Vec<TabKey>,
    dismissed: BTreeMap<String, u64>,
    targets: Vec<ViewTarget>,
    change_scope: Option<DiffScope>,
    change_path: Option<String>,
    file: Option<String>,
    browser_url: Option<String>,
    focused: Option<TabKey>,
    #[serde(skip)]
    anchors: BTreeMap<TabKey, ViewAnchor>,
    #[serde(skip)]
    terminals: BTreeMap<TabKey, TerminalPresentation>,
}

#[derive(Clone, Default)]
pub(super) struct TerminalPresentation {
    pub offset: u64,
    pub locked: Option<Arc<String>>,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, Serialize)]
pub(super) enum TabKey {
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
struct Tab {
    key: TabKey,
    label: String,
    kind: ViewKind,
}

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

    pub(super) fn change_scope(self, r: &mut ReadCx<'_>, thread: &str) -> DiffScope {
        self.read(r, thread, |tabs| tabs.and_then(|tabs| tabs.change_scope))
            .unwrap_or(DiffScope::Uncommitted)
    }

    pub(super) fn set_change_scope(self, w: &mut WriteCx<'_>, thread: &str, scope: DiffScope) {
        self.update(w, thread, |tabs| {
            tabs.change_scope = Some(scope);
            tabs.change_path = None;
            tabs.anchors.remove(&TabKey::Changes);
        });
    }

    pub(super) fn change_path(self, r: &mut ReadCx<'_>, thread: &str) -> Option<String> {
        self.read(r, thread, |tabs| {
            tabs.and_then(|tabs| tabs.change_path.clone())
        })
    }

    pub(super) fn set_change_path(self, w: &mut WriteCx<'_>, thread: &str, path: String) {
        self.update(w, thread, |tabs| {
            tabs.change_path = Some(path);
            tabs.anchors.remove(&TabKey::Changes);
        });
    }

    pub(super) fn file(self, r: &mut ReadCx<'_>, thread: &str) -> Option<String> {
        self.read(r, thread, |tabs| tabs.and_then(|tabs| tabs.file.clone()))
    }

    pub(super) fn set_file(self, w: &mut WriteCx<'_>, thread: &str, path: String) {
        self.update(w, thread, |tabs| {
            tabs.file = Some(path);
            tabs.anchors.remove(&TabKey::Files);
        });
    }

    pub(super) fn browser_url(self, r: &mut ReadCx<'_>, thread: &str) -> Option<String> {
        self.read(r, thread, |tabs| {
            tabs.and_then(|tabs| tabs.browser_url.clone())
        })
    }

    pub(super) fn set_browser_url(self, w: &mut WriteCx<'_>, thread: &str, url: String) {
        self.update(w, thread, |tabs| tabs.browser_url = Some(url));
    }

    pub(super) fn set_anchor(
        self,
        w: &mut WriteCx<'_>,
        thread: &str,
        key: TabKey,
        anchor: ViewAnchor,
    ) {
        self.update(w, thread, |tabs| tabs.anchors.insert(key, anchor));
    }

    pub(super) fn anchor(
        self,
        r: &mut ReadCx<'_>,
        thread: &str,
        key: &TabKey,
    ) -> Option<ViewAnchor> {
        self.read(r, thread, |tabs| {
            tabs.and_then(|tabs| tabs.anchors.get(key).cloned())
        })
    }

    pub(super) fn terminal(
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

    pub(super) fn update_terminal(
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

    pub(super) fn target(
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

fn builtin_tabs() -> [Tab; 6] {
    [
        Tab::new(TabKey::Changes, "Changes", ViewKind::Diff),
        Tab::new(TabKey::Files, "Files", ViewKind::File),
        Tab::new(TabKey::Terminals, "Terminal", ViewKind::Terminal),
        Tab::new(TabKey::Browser, "Browser", ViewKind::Browser),
        Tab::new(TabKey::Surfaces, "Surface", ViewKind::Surface),
        Tab::new(TabKey::Artifacts, "Artifact", ViewKind::Artifact),
    ]
}

fn tabs(app: App, r: &mut ReadCx<'_>, thread: &str) -> Vec<Tab> {
    let projection = app.data.thread(r, thread);
    app.panel.read(r, thread, |state| {
        visible_tabs(state, projection.as_deref())
    })
}

fn visible_tabs(state: Option<&ThreadTabs>, projection: Option<&ThreadProjection>) -> Vec<Tab> {
    let mut result = Vec::new();
    if let Some(state) = state {
        result.extend(
            state
                .tabs
                .iter()
                .filter_map(|key| tab(key, state, projection)),
        );
    }
    if let Some(projection) = projection {
        result.extend(projection.views.values().filter_map(|view| {
            let dismissed = state.and_then(|state| state.dismissed.get(&view.id));
            (view.open && dismissed != Some(&view.revision))
                .then(|| Tab::new(TabKey::View(view.id.clone()), &view.title, view.kind()))
        }));
    }
    result
}

fn tab(key: &TabKey, state: &ThreadTabs, projection: Option<&ThreadProjection>) -> Option<Tab> {
    match key {
        TabKey::Files => Some(Tab::new(
            key.clone(),
            state.file.as_deref().map_or("Files", views::basename),
            ViewKind::File,
        )),
        TabKey::Terminal(id) => Some(Tab::new(key.clone(), id, ViewKind::Terminal)),
        TabKey::Artifact(id) => {
            let manifest = projection?.artifacts.get(id)?;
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
        _ => builtin_tabs().into_iter().find(|tab| &tab.key == key),
    }
}

fn selected(r: &mut ReadCx<'_>, app: App, thread: &str, tabs: &[Tab]) -> Option<TabKey> {
    let local = app.panel.read(r, thread, |state| {
        state.and_then(|state| state.focused.clone())
    });
    r.with(app.data.focused_views, |focus| {
        focus
            .get(thread)
            .and_then(|id| tabs.iter().find(|tab| tab.key.focus_id() == *id))
            .or_else(|| local.and_then(|key| tabs.iter().find(|tab| tab.key == key)))
            .or_else(|| tabs.first())
            .map(|tab| tab.key.clone())
    })
}

fn focus(w: &mut WriteCx<'_>, app: App, thread: &str, key: Option<&TabKey>) {
    app.panel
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

pub(super) fn open_tab(w: &mut WriteCx<'_>, app: App, thread: &str, key: TabKey) {
    app.panel.update(w, thread, |state| {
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
    w.set_if_changed(app.panel_open, true);
}

pub(super) fn open_target(w: &mut WriteCx<'_>, app: App, thread: &str, target: ViewTarget) {
    let index = app.panel.update(w, thread, |state| {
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
    let Some(thread) = w.get(app.current) else {
        return;
    };
    if let Some(path) = path {
        app.panel.set_change_path(w, &thread, path);
    }
    open_tab(w, *app, &thread, TabKey::Changes);
}

fn close_tab(w: &mut WriteCx<'_>, app: App, thread: &str, key: &TabKey) {
    let (all, active, revision) = w.read(|r| {
        let all = tabs(app, r, thread);
        let active = selected(r, app, thread, &all);
        let revision = match key {
            TabKey::View(id) => app
                .data
                .thread(r, thread)
                .and_then(|thread| thread.views.get(id).map(|view| view.revision)),
            _ => None,
        };
        (all, active, revision)
    });
    app.panel.update(w, thread, |state| {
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
    if !r.get(app.panel_open) {
        return None;
    }
    let all = tabs(*app, r, thread);
    let key = selected(r, *app, thread, &all)?;
    let kind = all.iter().find(|tab| tab.key == key)?.kind;
    let anchor = app.panel.anchor(r, thread, &key);
    let (id, initial) = match &key {
        TabKey::Changes => (
            views::diff_id(app.panel.change_path(r, thread).as_deref()),
            ViewAnchor::Whole,
        ),
        TabKey::Files => (
            views::file_id(&app.panel.file(r, thread)?),
            ViewAnchor::Whole,
        ),
        TabKey::Browser => (
            format!("browser:{}", app.panel.browser_url(r, thread)?),
            ViewAnchor::Whole,
        ),
        TabKey::Target(index) => views::target_context(&app.panel.target(r, thread, *index)?),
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

pub(crate) fn panel(b: &mut BuildCx<'_>, app: App) -> El {
    let chrome = chrome_padding(b);
    let toolbar_edges = b.memo(move |r| {
        let mut chrome = r.get(chrome);
        if !r.get(app.compact) && (!r.get(app.panel_filled) || r.get(app.sidebar_open)) {
            chrome.left = 0.0;
        }
        chrome
    });
    col()
        .test_id("right-panel")
        .label("Right panel")
        .size(rel(1.0))
        .min_w(0)
        .min_h(0)
        .bg(move |r: &mut ReadCx<'_>| app.color(r, ColorToken::Surface))
        .on_command("navigation.back", move |w| {
            if w.get(app.compact) {
                w.set(app.panel_open, false);
            }
        })
        .child(keyed(
            move |r| r.get(app.current).unwrap_or_default(),
            move |b, thread| {
                if thread.is_empty() {
                    row()
                        .window_drag_region(true)
                        .style_with(move |r, style| {
                            let chrome = r.get(toolbar_edges);
                            style.pl(chrome.left).pr(chrome.right).min_h(chrome.bottom)
                        })
                        .child(views::status("Select a thread to open its views."))
                } else {
                    thread_panel(b, app, thread.clone(), toolbar_edges)
                }
            },
        ))
}

fn thread_panel(
    b: &mut BuildCx<'_>,
    app: App,
    thread: String,
    toolbar_edges: Memo<ChromePadding>,
) -> El {
    let list_thread = thread.clone();
    let choices = b.derive_list(move |r| {
        tabs(app, r, &list_thread)
            .into_iter()
            .map(|tab| (tab.key.clone(), tab))
            .collect()
    });
    let read_thread = thread.clone();
    let write_thread = thread.clone();
    let active = b.memo(move |r| {
        let tabs = tabs(app, r, &read_thread);
        selected(r, app, &read_thread, &tabs)
    });
    let selection = b.binding(
        move |r| r.get(active),
        move |w, key| focus(w, app, &write_thread, key.as_ref()),
    );
    let control = TabsState::new(b, selection, Activation::Automatic, Orientation::Horizontal);
    let open = b.signal(false);
    let compact = app.compact;
    let strip_thread = thread.clone();
    let menu_thread = thread.clone();
    let panel_thread = thread.clone();
    let empty_thread = Arc::<str>::from(thread);
    col()
        .size(rel(1.0))
        .min_w(0)
        .min_h(0)
        .child(
            row()
                .test_id("panel-toolbar")
                .window_drag_region(true)
                .align(AlignItems::Center)
                .gap(4)
                .style_with(move |r, style| {
                    let chrome = r.get(toolbar_edges);
                    style
                        .pl(8.0 + chrome.left)
                        .pr(8.0 + chrome.right)
                        .min_h(42.0_f32.max(chrome.bottom))
                })
                .shrink(0.0)
                .child(show(
                    move |r| r.get(compact),
                    move |_| {
                        icon_button(icons::ARROW_LEFT, "Back")
                            .test_id("panel-back")
                            .on_press(move |w| w.set(app.panel_open, false))
                    },
                ))
                .child(
                    control
                        .list(
                            row()
                                .test_id("panel-tabs")
                                .label("Panel tabs")
                                .align(AlignItems::Center)
                                .min_w(0)
                                .overflow_x(Overflow::Scroll)
                                .gap(4),
                        )
                        .child(each(choices, move |b, key, tab| {
                            panel_tab(b, app, &strip_thread, control, key, tab)
                        })),
                )
                .child(popover(
                    "panel-new-tab",
                    open.into(),
                    Placement::BELOW.fit(true),
                    icon_button(icons::PLUS, "New tab"),
                    move |_| opening_menu(app, &menu_thread, open),
                ))
                .child(spacer())
                .child(keyed(
                    move |r| {
                        if r.get(compact) {
                            "compact"
                        } else if r.get(app.panel_filled) {
                            "filled"
                        } else {
                            "normal"
                        }
                    },
                    move |_, state| match *state {
                        "compact" => el(),
                        "filled" => icon_button(icons::MINIMIZE_2, "Restore panel")
                            .test_id("panel-fill")
                            .on_press(move |w| w.set(app.panel_filled, false)),
                        _ => icon_button(icons::MAXIMIZE_2, "Fill panel")
                            .test_id("panel-fill")
                            .on_press(move |w| w.set(app.panel_filled, true)),
                    },
                ))
                .child(show(
                    move |r| !r.get(compact),
                    move |_| {
                        icon_button(icons::PANEL_RIGHT_CLOSE, "Hide panel")
                            .test_id("panel-hide")
                            .tooltip("Hide panel (⌘⌥B)")
                            .on_press(move |w| w.set(app.panel_open, false))
                    },
                )),
        )
        .child(separator())
        .child(show(
            move |r| r.len(choices) == 0,
            move |_| empty_panel(app, &empty_thread),
        ))
        .child(
            control
                .panels(col().grow(1.0).basis(0).min_h(0).min_w(0))
                .child(each(choices, move |_, key, _| {
                    let thread = panel_thread.clone();
                    let visible = key.clone();
                    let content = key.clone();
                    control.panel(
                        col()
                            .size(rel(1.0))
                            .min_h(0)
                            .min_w(0)
                            .test_id(format!("panel-body-{key}"))
                            .child(show(
                                move |r| control.is_selected(r, &visible),
                                move |b| views::render(b, app, &thread, &content),
                            )),
                        key.clone(),
                    )
                })),
        )
}

fn empty_panel(app: App, thread: &Arc<str>) -> El {
    col()
        .test_id("panel-empty")
        .align(AlignItems::Center)
        .gap(4)
        .grow(1.)
        .justify(JustifyContent::Center)
        .child(views::status("No tabs open"))
        .child(
            row()
                .wrap(FlexWrap::Wrap)
                .justify(JustifyContent::Center)
                .gap(4)
                .p(8)
                .children(builtin_tabs().into_iter().map(|tab| {
                    let thread = thread.clone();
                    let id = format!("panel-empty-{}", tab.key);
                    tab_action(&tab, Size::Sm, ButtonVariant::Secondary)
                        .test_id(id)
                        .on_press(move |w| open_tab(w, app, &thread, tab.key.clone()))
                })),
        )
}

fn panel_tab(
    b: &mut BuildCx<'_>,
    app: App,
    thread: &str,
    control: TabsState<TabKey>,
    key: &TabKey,
    tab: RowSignal<TabKey, Tab>,
) -> El {
    let kind = tab.clone();
    let caption = tab.clone();
    let current = key.clone();
    let close_visible = key.clone();
    let hovered = b.signal(false);
    let close = key.clone();
    let close_key = key.clone();
    let owner = thread.to_owned();
    let close_owner = owner.clone();
    let tab_button = button_part(
        row()
            .gap(5)
            .child(keyed(
                move |r| kind.with(r, |tab| tab.map_or("surface", |tab| kind_name(tab.kind))),
                move |_, name| icon(kind_icon(name)).size(13).shrink(0.).a11y_hidden(),
            ))
            .child(
                text(bind(move |r| {
                    caption.with(r, |tab| {
                        tab.map(|tab| tab.label.clone()).unwrap_or_default()
                    })
                }))
                .min_w(0)
                .text_overflow(TextOverflow::Ellipsis),
            ),
        Size::Sm,
        ButtonVariant::Ghost,
    )
    .min_w(42)
    .max_w(132)
    .test_id(format!("panel-tab-{key}"))
    .style_with(move |r, style| style.style(StyleProp::ColorMotion(app.control_motion(r))))
    .on_key(move |w, key| {
        if key.key == Key::Delete {
            close_tab(w, app, &close_owner, &close_key);
            return true;
        }
        false
    });
    row()
        .align(AlignItems::Center)
        .shrink(0.)
        .rounded(RadiusToken::Md)
        .on_hover_change(move |w, hovering| {
            w.set_if_changed(hovered, hovering);
        })
        .style_with(move |r, style| {
            if control.is_selected(r, &current) {
                style.bg(app.color(r, ColorToken::SurfacePressed))
            } else {
                style
            }
        })
        .child(control.tab(tab_button, key.clone()))
        .child(
            icon_button(icons::X, "Close tab")
                .tab_index(-1)
                .size(22)
                .style_with(move |r, style| {
                    let show = r.get(hovered) || control.is_selected(r, &close_visible);
                    style.opacity(if show { 1.0 } else { 0.0 })
                })
                .when(When::Touch, |style| style.opacity(1.0))
                .test_id(format!("panel-close-{key}"))
                .label(bind(move |r| {
                    tab.with(r, |tab| {
                        tab.map(|tab| format!("Close {}", tab.label))
                            .unwrap_or_default()
                    })
                }))
                .on_press(move |w| close_tab(w, app, &owner, &close)),
        )
}

fn opening_menu(app: App, thread: &str, open: Signal<bool>) -> El {
    let open_thread = Arc::<str>::from(thread);
    let shortcut_thread = open_thread.clone();
    col()
        .label("New tab")
        .min_w(172)
        .gap(2)
        .on_key(move |w, event| {
            let Key::Char(letter) = event.key else {
                return false;
            };
            if !event.modifiers.is_empty() {
                return false;
            }
            let Some(index) = "cftbsa".find(letter.to_ascii_lowercase()) else {
                return false;
            };
            w.set(open, false);
            open_tab(w, app, &shortcut_thread, builtin_tabs()[index].key.clone());
            true
        })
        .children(builtin_tabs().into_iter().map(|tab| {
            let thread = open_thread.clone();
            let key = tab.key.clone();
            tab_action(&tab, Size::Md, ButtonVariant::Ghost)
                .justify(JustifyContent::Start)
                .test_id(format!("panel-open-{key}"))
                .on_press(move |w| {
                    w.set(open, false);
                    open_tab(w, app, &thread, key.clone());
                })
        }))
}

fn tab_action(tab: &Tab, size: Size, appearance: ButtonVariant) -> El {
    button_part(
        row()
            .gap(7)
            .child(icon(kind_icon(kind_name(tab.kind))).size(14).a11y_hidden())
            .child(text(tab.label.clone())),
        size,
        appearance,
    )
}

pub(super) fn kind_name(kind: ViewKind) -> &'static str {
    match kind {
        ViewKind::Diff => "diff",
        ViewKind::File => "file",
        ViewKind::Terminal => "terminal",
        ViewKind::Browser => "browser",
        ViewKind::Surface => "surface",
        ViewKind::Artifact => "artifact",
    }
}

fn kind_icon(name: &str) -> Icon {
    match name {
        "diff" => icons::FILE_DIFF,
        "file" => icons::FILES,
        "terminal" => icons::TERMINAL,
        "browser" => icons::GLOBE,
        "artifact" => icons::PACKAGE,
        _ => icons::LAYOUT_PANEL_TOP,
    }
    .into()
}

#[cfg(test)]
mod tests {
    use octoii_core::view::{DurableView, SurfaceContent, ViewPayload};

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

        let tabs = visible_tabs(Some(&state), Some(&projection));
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
        let tabs = visible_tabs(Some(&state), Some(&projection));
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
        assert_eq!(visible_tabs(Some(&state), Some(&projection)).len(), 2);
    }
}
