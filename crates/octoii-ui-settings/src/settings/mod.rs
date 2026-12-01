//! Settings navigation, search, and the shared leave guard.

mod appearance;
mod registry;
pub(crate) mod sections;

use std::collections::BTreeSet;

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{DialogState, list, list_header, list_item, search_field};
use octoii_ui_core::{
    App, SettingsPage, SettingsRoute,
    design::{
        inputs::FormSection, navigation::HistoryDirection, primitives::IconAction,
        scaffolds::SettingsScaffold, tokens::SETTINGS_NAV_WIDTH,
    },
};

use registry::{Control, Hit, SECTIONS, Setting, search, spec};

pub use sections::{device_enrollment, revoke_device};

const FOCUS_RESULT: &str = "octoii.settings.focus-result";
const FOCUS_SEARCH: &str = "octoii.settings.focus-search";

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Draft {
    Skill,
    Mcp,
    WorkspacePath,
    WorkspaceMarkers,
    RemoteWorkspace,
    Enrollment,
}

#[derive(Clone, Copy)]
pub(crate) struct LeaveGuard {
    dirty: Signal<BTreeSet<Draft>>,
    asking: Signal<bool>,
}

impl LeaveGuard {
    pub(crate) fn track(
        self,
        b: &mut BuildCx<'_>,
        draft: Draft,
        changed: impl Fn(&mut ReadCx<'_>) -> bool + 'static,
    ) {
        b.watch(changed, move |w, dirty, _| {
            w.mutate(self.dirty, |drafts| {
                if *dirty {
                    drafts.insert(draft)
                } else {
                    drafts.remove(&draft)
                }
            });
        });
    }

    fn leave(self, w: &mut WriteCx<'_>, proceed: impl FnOnce(&mut WriteCx<'_>) + 'static) {
        if w.get(self.asking) {
            return;
        }
        if w.with(self.dirty, BTreeSet::is_empty) {
            proceed(w);
            return;
        }
        w.set(self.asking, true);
        w.ask(
            Ask::Prompt {
                level: PromptLevel::Warning,
                message: "Discard unsaved changes?".into(),
                detail: None,
                answers: vec!["Keep editing".into(), "Discard changes".into()],
            },
            move |w, answer| {
                if w.try_get(self.asking).is_none() {
                    return;
                }
                w.set(self.asking, false);
                if matches!(answer, Answer::Prompt(Some(1))) {
                    w.set(self.dirty, BTreeSet::new());
                    proceed(w);
                }
            },
        );
    }
}

#[derive(Clone, Copy)]
struct Session {
    nav: Navigator<SettingsRoute>,
    query: Signal<String>,
    revealed: Signal<Option<Hit>>,
    matches: Memo<Vec<Hit>>,
    guard: LeaveGuard,
}

impl Session {
    fn new(b: &mut BuildCx<'_>, app: App) -> Self {
        let nav = app.layout.settings;
        let query = b.signal(String::new());
        let guard = LeaveGuard {
            dirty: b.signal(BTreeSet::new()),
            asking: b.signal(false),
        };
        b.on_before_leave(nav, move |r, from, to| {
            from == to || (!r.get(guard.asking) && r.with(guard.dirty, BTreeSet::is_empty))
        });
        Self {
            nav,
            query,
            revealed: b.signal(None),
            matches: b.memo(move |r| {
                let launch_at_login_available = r.get(app.status.launch_at_login).is_some();
                r.with(query, |query| {
                    search(query)
                        .into_iter()
                        .filter(|hit| {
                            hit.setting.control != Control::LaunchAtLogin
                                || launch_at_login_available
                        })
                        .collect()
                })
            }),
            guard,
        }
    }

    fn show_section(self, w: &mut WriteCx<'_>, section: SettingsPage, hit: Option<Hit>) {
        let route = SettingsRoute::Page(section);
        let change = w.read(|r| self.nav.current(r)) != route;
        let show = move |w: &mut WriteCx<'_>| {
            if change && !self.nav.push(w, route) {
                return;
            }
            w.set_if_changed(self.query, String::new());
            w.set_if_changed(self.revealed, hit);
            if hit.is_some() {
                w.request_command_after_commit(FOCUS_RESULT);
            } else if change {
                w.request_command_after_commit(FOCUS_SEARCH);
            }
        };
        if change {
            self.guard.leave(w, show);
        } else {
            show(w);
        }
    }

    fn travel(self, w: &mut WriteCx<'_>, direction: HistoryDirection) {
        if w.read(|r| direction.available(self.nav, r)) {
            self.guard.leave(w, move |w| {
                if direction.go(self.nav, w) {
                    self.clear_navigation(w);
                }
            });
        }
    }

    fn close(self, w: &mut WriteCx<'_>) {
        self.guard.leave(w, move |w| {
            self.nav.pop_to_root(w);
            self.clear_navigation(w);
        });
    }

    fn clear_navigation(self, w: &mut WriteCx<'_>) {
        w.set_if_changed(self.query, String::new());
        w.set_if_changed(self.revealed, None);
        if w.read(|r| self.nav.current(r).is_open()) {
            w.request_command_after_commit(FOCUS_SEARCH);
        }
    }

    fn preview(self, r: &mut ReadCx<'_>, section: SettingsPage) -> Option<Hit> {
        r.with(self.matches, |matches| {
            matches.iter().find(|hit| hit.section == section).copied()
        })
    }
}

#[ui]
pub fn settings_modal(b: &mut BuildCx<'_>, app: App) -> View {
    let session = Session::new(b, app);
    let open = b.binding(
        move |r| r.get(app.layout.settings_open),
        move |w, open| {
            if open {
                app.open_settings(w, SettingsPage::General);
            } else {
                session.close(w);
            }
        },
    );
    let state = DialogState::controlled(open);
    let compact = app.layout.compact;
    state
        .root(el().position(Position::Absolute).size(0.0), move |b| {
            b.on_close_request(move |w| {
                if w.with(session.guard.dirty, BTreeSet::is_empty) {
                    return true;
                }
                session.guard.leave(w, |w| {
                    if let Some(window) = w.window_id() {
                        w.close_window(window);
                    }
                });
                false
            });
            let scroll_y = b.signal(0.0_f32);
            let close_btn = IconAction::ghost(icons::X, "Close settings")
                .size(28.0)
                .test_id("settings-close")
                .on_press(move |w| state.set_open(w, false))
                .build()
                .preserve_focus_on_press();

            let nav = navigation(b, session, compact);
            let content_route = col()
                .test_id("settings-scroll")
                .grow(1.0)
                .min_w(0.0)
                .min_h(0.0)
                .child(route_stack(
                    session.nav,
                    RouteMount::Unmount,
                    move |b, route| match *route {
                        SettingsRoute::Closed => el(),
                        SettingsRoute::Page(section) => {
                            page_body(b, app, session, section, compact)
                        }
                    },
                ));

            let sheet = SettingsScaffold::new(scroll_y.read_only(), nav)
                .header_leading(
                    state.title(
                        text(bind(move |r| match session.nav.current(r) {
                            SettingsRoute::Page(page) => spec(page).label,
                            SettingsRoute::Closed => "Settings",
                        }))
                        .text_base()
                        .text_weight(600)
                        .select_none(),
                    ),
                )
                .compact(compact)
                .header_trailing(close_btn)
                .section(content_route)
                .test_id("settings")
                .build()
                .on_command("navigation.back", move |w| {
                    session.travel(w, HistoryDirection::Back)
                })
                .on_command("navigation.forward", move |w| {
                    session.travel(w, HistoryDirection::Forward)
                })
                .on_command("octoii.settings", |_| {})
                .on_command("octoii.settings.accounts", move |w| {
                    session.show_section(w, SettingsPage::Accounts, None)
                })
                .on_command("octoii.settings.workspaces", move |w| {
                    session.show_section(w, SettingsPage::Workspaces, None)
                })
                .on_command("octoii.close", move |w| state.set_open(w, false))
                .on_command(FOCUS_SEARCH, |w| w.focus("settings-search"))
                .on_command(FOCUS_RESULT, move |w| {
                    if let Some(hit) = w.get(session.revealed) {
                        w.focus(hit.setting.id);
                    }
                });

            settings_frame(state, b.viewport(), sheet)
        })
        .into_view()
}

#[ui]
fn settings_frame(state: DialogState, viewport: ReadSignal<WindowViewport>, sheet: El) -> El {
    let panel = sheet.contain_strict().style_with(move |r, style| {
        let available = r.get(viewport).unobscured_size();
        let width = (available.width - 32.0).clamp(0.0, 860.0);
        let height = (available.height - 32.0).clamp(0.0, 640.0);
        style.w(width).max_w(width).h(height).max_h(height)
    });
    col()
        .position(Position::Absolute)
        .inset(0)
        .size(rel(1.0))
        .align(AlignItems::Center)
        .justify(JustifyContent::Center)
        .overflow_x(Overflow::Hidden)
        .overflow_y(Overflow::Hidden)
        .p_4()
        .child((
            state.backdrop(
                el().position(Position::Absolute)
                    .inset(0)
                    .size(rel(1.0))
                    .bg(Color::BLACK.multiply_alpha(0.35)),
            ),
            state.panel(panel),
        ))
}

#[ui]
fn navigation(b: &mut BuildCx<'_>, session: Session, compact: Memo<bool>) -> El {
    let searching = b.memo(move |r| r.with(session.query, |query| !query.trim().is_empty()));
    col()
        .label("Settings sections")
        .w(rel(1.0))
        .min_w(0.0)
        .min_h(0.0)
        .gap_2()
        .style_with(move |r, style| {
            if r.get(compact) {
                style.w(rel(1.0))
            } else {
                style.w(SETTINGS_NAV_WIDTH - 24.0)
            }
        })
        .child(
            search_field(session.query.into())
                .input_id("settings-search")
                .label("Search settings")
                .autofocus()
                .on_input(move |w, _| {
                    w.set_if_changed(session.revealed, None);
                })
                .on_submit(move |w| {
                    if let Some(hit) = w.with(session.matches, |matches| matches.first().copied()) {
                        session.show_section(w, hit.section, Some(hit));
                    }
                })
                .build(b)
                .border(0.0)
                .bg(ColorToken::SurfaceElevated)
                .rounded_md()
                .when(State::FOCUS_WITHIN, |style| {
                    style.bg(ColorToken::SurfaceSelected)
                }),
        )
        .child(show(
            move |r| !r.get(searching),
            move |b| section_navigation(b, session, compact),
        ))
        .child(show(
            move |r| r.get(searching),
            move |b| search_results(b, session, compact),
        ))
}

fn section_navigation(b: &mut BuildCx<'_>, session: Session, compact: Memo<bool>) -> El {
    list()
        .test_id("settings-sections")
        .label("Settings categories")
        .child(View::fragment(SECTIONS.iter().map(|spec| {
            list_item(
                row().align(AlignItems::Center).gap_2().child((
                    icon(spec.icon.into()).size(14.0).a11y_hidden(),
                    text(spec.label)
                        .text_sm()
                        .max_lines(1)
                        .text_wrap(TextWrap::None)
                        .text_overflow(TextOverflow::Ellipsis),
                )),
            )
            .test_id(spec.id)
            .selected(move |r: &mut ReadCx<'_>| {
                session.nav.current(r) == SettingsRoute::Page(spec.section)
            })
            .on_press(move |w| session.show_section(w, spec.section, None))
            .build(b)
            .rounded_lg()
            .border(0.0)
            .select_none()
            .cursor(CursorStyle::Arrow)
            .motion_color()
            .preserve_focus_on_press()
        })))
        .overflow_y(Overflow::Scroll)
        .min_h(0.0)
        .build(b)
        .style_with(move |r, style| {
            if r.get(compact) {
                style.direction(FlexDirection::Row).wrap(FlexWrap::Wrap)
            } else {
                style
            }
        })
}

fn search_results(b: &mut BuildCx<'_>, session: Session, compact: Memo<bool>) -> El {
    let sections = b.derive_list(move |r| {
        r.with(session.matches, |hits| {
            let mut sections = Vec::new();
            for hit in hits {
                if !sections.iter().any(|(section, ())| *section == hit.section) {
                    sections.push((hit.section, ()));
                }
            }
            sections
        })
    });
    list()
        .label("Settings search results")
        .min_h(0.0)
        .overflow_y(Overflow::Scroll)
        .empty(move |r: &mut ReadCx<'_>| r.len(sections) == 0)
        .child(each(sections, move |b, section, _| {
            let spec = spec(*section);
            let results = b.derive_list(move |r| {
                r.with(session.matches, |hits| {
                    hits.iter()
                        .filter(|hit| hit.section == spec.section)
                        .map(|hit| (hit.setting.id, *hit))
                        .collect()
                })
            });
            col()
                .child(list_header(spec.label))
                .child(each(results, move |b, id, row| {
                    let hit = b.sample(row);
                    list_item(text(hit.setting.name))
                        .test_id(format!("find-{id}"))
                        .selected(move |r: &mut ReadCx<'_>| {
                            r.with(session.matches, |hits| hits.first() == Some(&hit))
                        })
                        .on_press(move |w| session.show_section(w, spec.section, Some(hit)))
                        .build(b)
                        .rounded_lg()
                        .border(0.0)
                        .preserve_focus_on_press()
                }))
        }))
        .build(b)
        .style_with(move |r, style| {
            if r.get(compact) {
                style.max_h(140.0)
            } else {
                style
            }
        })
}

fn page_body(
    b: &mut BuildCx<'_>,
    app: App,
    session: Session,
    section: SettingsPage,
    _compact: Memo<bool>,
) -> El {
    let spec = spec(section);
    let render = move |b: &mut BuildCx<'_>, setting: &Setting| {
        let control = match setting.control {
            Control::Keybindings => sections::keybindings(),
            Control::ProviderDiagnostics => sections::provider_diagnostics(app),
            Control::DefaultModel => sections::model(b, app, setting),
            Control::Credentials => sections::credentials(b, app),
            Control::Accounts => sections::accounts(b, app),
            Control::Skills => sections::skills(b, app, session.guard),
            Control::Mcp => sections::mcp(b, app, session.guard),
            Control::Workspaces => sections::workspaces(b, app, session.guard),
            Control::WorkspaceMarkers => {
                sections::workspace_markers(b, app, session.guard, setting)
            }
            Control::Devices => sections::devices(b, app, session.guard),
            Control::LaunchAtLogin => sections::launch_at_login(b, app, setting),
            Control::Daemon => sections::daemon(app),
            _ => sections::interface_control(b, app, setting),
        };
        let id = setting.id;
        col()
            .id(id)
            .test_id(id)
            .role(Role::Group)
            .label(setting.name)
            .focusable()
            .tab_index(-1)
            .min_w(0.0)
            .rounded_md()
            .bg(move |r: &mut ReadCx<'_>| -> Fill {
                let hit = session
                    .preview(r, section)
                    .or_else(|| r.get(session.revealed));
                if hit.is_some_and(|hit| hit.setting.id == id) {
                    ColorToken::Accent.alpha(0.09).into()
                } else {
                    Color::TRANSPARENT.into()
                }
            })
            .child(control)
    };
    let rows = FormSection::new().rows(spec.settings.iter().map(|setting| {
        if setting.control == Control::LaunchAtLogin {
            show(
                move |r| r.get(app.status.launch_at_login).is_some(),
                move |b| render(b, setting),
            )
        } else {
            render(b, setting).into_view()
        }
    }));
    col()
        .test_id("settings-page")
        .on_command("navigation.back", move |w| {
            session.travel(w, HistoryDirection::Back)
        })
        .min_w(0.0)
        .child(rows)
}
