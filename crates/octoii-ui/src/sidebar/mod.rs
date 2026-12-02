mod advisories;
mod filters;
mod footer;
mod list;

use std::collections::{BTreeMap, BTreeSet};

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::search_field;
use octoii_core::catalog::ThreadSummary;
use serde::{Deserialize, Serialize};

use crate::{
    App, WorkspaceRoute,
    bridge::thread_title_text,
    design::{
        keyed_by,
        primitives::IconAction,
        scaffolds::SidebarShell,
        sidebar::SidebarNavRow,
        tokens::{PILL_ROW_MARGIN_X, SIDEBAR_TOP_HEIGHT},
    },
};

#[derive(Clone, Copy)]
pub(crate) struct SidebarState {
    pub(crate) query: Signal<String>,
    pub(crate) filter_open: Signal<bool>,
    active: Signal<bool>,
    grouped: Signal<bool>,
    host_filter: Signal<Option<String>>,
    pins: Binding<Pins>,
    extent: ExtentCache<list::projection::RowKey>,
}

#[derive(Clone, Default, Deserialize, Eq, PartialEq, Serialize)]
struct Pins {
    threads: BTreeSet<String>,
    order: Vec<String>,
}

impl Pins {
    fn contains(&self, thread: &str) -> bool {
        self.threads.contains(thread)
    }

    fn rank(&self, thread: &str) -> Option<usize> {
        self.order.iter().position(|id| id == thread)
    }

    fn toggle(&mut self, thread: &str) {
        if self.threads.remove(thread) {
            self.order.retain(|id| id != thread);
        } else {
            self.threads.insert(thread.to_owned());
            if !self.order.is_empty() {
                self.order.push(thread.to_owned());
            }
        }
    }
}

impl SidebarState {
    pub(crate) fn new(b: &mut BuildCx<'_>, app: App) -> Self {
        let profiles = b.persisted("octoii.sidebar-pins", BTreeMap::<String, Pins>::new);
        let profile = b.read(|r| format!("{:02x?}", app.local_device(r).0));
        let read_profile = profile.clone();
        let pins = b.binding(
            move |r| {
                r.with(profiles, |profiles| {
                    profiles.get(&read_profile).cloned().unwrap_or_default()
                })
            },
            move |w, next| {
                w.update(profiles, |profiles| {
                    profiles.insert(profile.clone(), next);
                });
            },
        );
        let grouped = b.persisted("octoii.sidebar-grouped", || true);
        Self {
            query: b.signal(String::new()),
            filter_open: b.signal(false),
            active: app.layout.sidebar_active,
            grouped,
            host_filter: b.signal(None),
            pins,
            extent: ExtentCache::new(b),
        }
    }

    fn toggle_pin(self, w: &mut WriteCx<'_>, thread: &str) {
        let mut pins = w.get(self.pins);
        pins.toggle(thread);
        w.set(self.pins, pins);
    }

    pub(crate) fn open_filter(self, w: &mut WriteCx<'_>) {
        w.set_if_changed(self.filter_open, true);
        w.focus("sidebar-search");
    }

    pub(crate) fn close_filter(self, w: &mut WriteCx<'_>) {
        w.set_if_changed(self.query, String::new());
        w.set_if_changed(self.filter_open, false);
    }
}

#[ui]
pub(crate) fn sidebar(b: &mut BuildCx<'_>, app: App) -> El {
    let state = b
        .context::<SidebarState>()
        .expect("sidebar state provided by the shell");
    b.on_chord(
        "mod+shift+p".parse().expect("valid pin shortcut"),
        move |w| {
            if w.with(app.security, Option::is_none)
                && w.get(app.layout.section).has_thread()
                && let Some(id) = w.get(app.layout.current)
                && w.with_row(app.data.summaries, &id, |thread| {
                    thread.is_some_and(|thread| !thread.archived)
                })
            {
                state.toggle_pin(w, &id);
            }
        },
    );
    b.on_chord(
        "alt+mod+f".parse().expect("valid filter shortcut"),
        move |w| {
            if w.with(app.security, Option::is_none) {
                if !w.get(app.layout.sidebar_open) {
                    w.set(app.layout.sidebar_open, true);
                }
                state.open_filter(w);
            }
        },
    );
    let projects = filters::projects(b, app);
    let (threads, activity) = list::threads(b, app, state, projects);
    let advisories = advisories::notices(b, app);
    let nav = top_nav(app, state, activity);

    let list_body = col()
        .w(rel(1.0))
        .min_w(0.0)
        .grow(1.0)
        .min_h(0.0)
        .child(nav)
        .child(threads)
        .child(advisories);

    let compact = app.layout.compact;
    SidebarShell::new(list_body)
        .top(show(
            move |r| !r.get(compact),
            move |_| titlebar(app, state),
        ))
        .filter(transient_filter_bar(b, state))
        .bottom(show(
            move |r| !r.get(compact),
            move |b| footer::footer(b, app, state, activity),
        ))
        .test_id("sidebar")
        .build()
        .role(Role::Navigation)
        .label("Threads")
        .w(rel(1.0))
        .text_color(ColorToken::Text)
}

#[ui]
fn top_nav(app: App, state: SidebarState, activity: ReadSignal<list::projection::Activity>) -> El {
    col()
        .w(rel(1.0))
        .min_w(0.0)
        .shrink(0.0)
        .px(PILL_ROW_MARGIN_X)
        .pt(2.0)
        .pb(6.0)
        .gap(2.0)
        .child(keyed_by(
            "sidebar-nav-needs-you",
            move |r| (r.get(activity).waiting, r.get(state.active)),
            move |_, (waiting, active)| {
                if *waiting == 0 && !*active {
                    return el();
                }
                SidebarNavRow::needs_you(waiting.to_string())
                    .selected(*active)
                    .on_press(move |w| w.update(state.active, |value| *value = !*value))
                    .build()
                    .test_id("sidebar-nav-needs-you")
            },
        ))
        .child(keyed_by(
            "sidebar-nav-automations",
            move |r| r.get(app.layout.section) == WorkspaceRoute::Automations,
            move |_, is_automations| {
                SidebarNavRow::automations("")
                    .selected(*is_automations)
                    .on_press(move |w| app.navigate(w, WorkspaceRoute::Automations))
                    .build()
                    .test_id("sidebar-nav-automations")
            },
        ))
}

#[ui]
fn titlebar(app: App, state: SidebarState) -> El {
    row()
        .test_id("sidebar-header")
        .window_drag_region(true)
        .w(rel(1.0))
        .shrink(0.0)
        .min_w(0.0)
        .style_with(move |r, style| {
            let chrome = r.get(app.layout.chrome_padding);
            let left = if chrome.left > 0.0 {
                chrome.left + 4.0
            } else {
                4.0
            };
            style
                .h(SIDEBAR_TOP_HEIGHT.max(chrome.bottom))
                .pl(left)
                .pr(chrome.right)
        })
        .align(AlignItems::Center)
        .justify(JustifyContent::End)
        .gap(2.0)
        .child(
            IconAction::ghost(icons::SIDEBAR_SIMPLE, "Hide sidebar")
                .size(26.0)
                .test_id("sidebar-collapse")
                .on_press(move |w| w.set(app.layout.sidebar_open, false)),
        )
        .child(
            IconAction::ghost(icons::MAGNIFYING_GLASS, "Filter sidebar")
                .size(26.0)
                .icon_size(13.5)
                .test_id("sidebar-filter-toggle")
                .on_press(move |w| {
                    if w.get(state.filter_open) {
                        state.close_filter(w);
                    } else {
                        state.open_filter(w);
                    }
                }),
        )
        .child(
            IconAction::ghost(icons::PLUS, "New thread")
                .size(26.0)
                .test_id("sidebar-new-thread")
                .on_press(|w| w.request_command("octoii.new")),
        )
}

fn transient_filter_bar(b: &mut BuildCx<'_>, state: SidebarState) -> View {
    let visible =
        b.memo(move |r| r.get(state.filter_open) || r.with(state.query, |q| !q.is_empty()));
    show(
        move |r| r.get(visible),
        move |b| {
            search_field(state.query.into())
                .input_id("sidebar-search")
                .label("Search threads")
                .autofocus()
                .build(b)
                .test_id("sidebar-toolbar")
                .border(0.0)
                .bg(ColorToken::SurfaceElevated)
                .rounded_md()
                .px_2()
                .focus_within(|style| style.bg(ColorToken::SurfaceSelected).ring(0.0))
                .mx(sp(1.0))
                .min_w(0.0)
                .shrink(0.0)
                .motion_smooth()
                .on_key(move |w, event| {
                    if event.key == Key::Escape && event.modifiers.is_empty() {
                        state.close_filter(w);
                        return true;
                    }
                    false
                })
        },
    )
}

fn thread_title(thread: Option<&ThreadSummary>) -> String {
    thread_title_text(thread).to_owned()
}

fn dot(token: ColorToken) -> El {
    el().size(6.0)
        .shrink(0.0)
        .rounded(Radius::Full)
        .bg(token)
        .a11y_hidden()
}
