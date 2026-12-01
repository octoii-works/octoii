mod advisories;
mod filters;
mod footer;
mod list;

use std::collections::{BTreeMap, BTreeSet};

use octara::prelude::*;
use octara_kit::{icon_button, search_field};
use octoii_core::catalog::ThreadSummary;
use serde::{Deserialize, Serialize};

use self::filters::ProjectFilter;

use crate::{
    App,
    bridge::thread_title_text,
    design::{
        tokens::{CONTROL_SM, HEADER_HEIGHT, SPACE_1, SPACE_2, SPACE_3},
        workbench::ActionGlyph,
    },
};

#[derive(Clone, Copy)]
pub(crate) struct SidebarState {
    query: Signal<String>,
    filter: Signal<ProjectFilter>,
    active: Signal<bool>,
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
        Self {
            query: b.signal(String::new()),
            filter: b.signal(ProjectFilter::All),
            active: app.layout.sidebar_active,
            pins,
            extent: ExtentCache::new(b),
        }
    }

    fn toggle_pin(self, w: &mut WriteCx<'_>, thread: &str) {
        let mut pins = w.get(self.pins);
        pins.toggle(thread);
        w.set(self.pins, pins);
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
    let projects = filters::projects(b, app);
    let (threads, activity) = list::threads(b, app, state, projects);
    let filters = filters::strip(b, state, projects, activity);
    let advisories = advisories::notices(b, app);
    let footer = footer::footer(b, app);

    col()
        .test_id("sidebar")
        .role(Role::Navigation)
        .label("Threads")
        .h(rel(1.0))
        .min_h(0.0)
        .min_w(0.0)
        .text_color(ColorToken::Text)
        .child((
            titlebar(app, state.filter),
            search(b, state.query),
            filters,
            threads,
            advisories,
            footer,
        ))
}

#[ui]
fn titlebar(app: App, filter: Signal<ProjectFilter>) -> El {
    row()
        .test_id("sidebar-header")
        .window_drag_region(true)
        .shrink(0.0)
        .min_w(0.0)
        .style_with(move |r, style| {
            let chrome = r.get(app.layout.chrome_padding);
            let left = if chrome.left > 0.0 {
                chrome.left + SPACE_2
            } else {
                SPACE_3
            };
            style
                .h(HEADER_HEIGHT.max(chrome.bottom))
                .pl(left)
                .pr(chrome.right + SPACE_2)
        })
        .align(AlignItems::Center)
        .gap(SPACE_1)
        .child(
            icon_button(ActionGlyph::Sidebar.icon())
                .label("Hide sidebar")
                .build()
                .size(CONTROL_SM)
                .test_id("sidebar-collapse")
                .on_press(move |w| w.set(app.layout.sidebar_open, false)),
        )
        .child(
            icon_button(ActionGlyph::Add.icon())
                .label("New thread")
                .build()
                .size(CONTROL_SM)
                .test_id("sidebar-new-thread")
                .on_press(move |w| match w.get(filter) {
                    ProjectFilter::Workspace(id) => app.begin_new_in(w, id),
                    ProjectFilter::Personal => {
                        app.begin_new(w);
                        w.set(app.composer.workspace, None);
                    }
                    ProjectFilter::All => w.request_command("octoii.new"),
                }),
        )
}

fn search(b: &mut BuildCx<'_>, query: Signal<String>) -> El {
    search_field(query.into())
        .input_id("sidebar-search")
        .label("Search threads")
        .build(b)
        .test_id("sidebar-toolbar")
        .border(0.0)
        .bg(Color::TRANSPARENT)
        .rounded(RadiusToken::Sm)
        .px(SPACE_1)
        .focus_within(|style| style.bg(ColorToken::Text.alpha(0.04)).ring(0.0))
        .mx(SPACE_2)
        .my(SPACE_1)
        .min_w(0.0)
        .shrink(0.0)
}

fn thread_title(thread: Option<&ThreadSummary>) -> String {
    thread_title_text(thread).to_owned()
}

fn dot(token: ColorToken) -> El {
    el().size(6.0)
        .shrink(0.0)
        .rounded(3.0)
        .bg(token)
        .a11y_hidden()
}
