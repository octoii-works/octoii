//! Settings navigation, search, and the shared leave guard.

mod appearance;
mod registry;
mod sections;

use std::collections::BTreeSet;

use octara::prelude::*;
use octara_kit::{headless::DialogState, icon_button, search_field};
use octoii_ui_core::{
    App, SettingsDestination,
    design::{
        controls::{nav_row, setting_list, surface_control},
        surface::hairline_divider,
        tokens::{HEADER_HEIGHT, SETTINGS_NAV_WIDTH, SPACE_2, SPACE_3, SPACE_4, SPACE_5, SPACE_7},
        workbench::{ActionGlyph, Border, HAIRLINE, TINT},
    },
};

use registry::{Control, Hit, SECTIONS, Scope, Section, Setting, search};

pub use appearance::apply_preset;
pub use sections::{device_enrollment, revoke_device};

const FOCUS_RESULT: &str = "octoii.settings.focus-result";

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum Draft {
    ThemeImport,
    Skill,
    Mcp,
    WorkspacePath,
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
    section: Signal<Section>,
    query: Signal<String>,
    revealed: Signal<Option<Hit>>,
    matches: Memo<Vec<Hit>>,
    advanced_open: Signal<bool>,
    guard: LeaveGuard,
}

impl Session {
    fn new(b: &mut BuildCx<'_>) -> Self {
        let query = b.signal(String::new());
        Self {
            section: b.signal(Section::Appearance),
            query,
            revealed: b.signal(None),
            matches: b.memo(move |r| r.with(query, |query| search(query))),
            advanced_open: b.signal(false),
            guard: LeaveGuard {
                dirty: b.signal(BTreeSet::new()),
                asking: b.signal(false),
            },
        }
    }

    fn show_section(self, w: &mut WriteCx<'_>, section: Section, hit: Option<Hit>) {
        let show = move |w: &mut WriteCx<'_>| {
            w.set_if_changed(self.section, section);
            w.set_if_changed(self.query, String::new());
            w.set_if_changed(self.revealed, hit);
            if hit.is_some_and(|hit| hit.setting.advanced) {
                w.set_if_changed(self.advanced_open, true);
            }
            if hit.is_some() {
                w.request_command_after_commit(FOCUS_RESULT);
            }
        };
        if w.get(self.section) == section {
            show(w);
        } else {
            self.guard.leave(w, show);
        }
    }

    fn preview(self, r: &mut ReadCx<'_>, section: Section) -> Option<Hit> {
        r.with(self.matches, |matches| {
            matches.iter().find(|hit| hit.section == section).copied()
        })
    }
}

#[ui]
pub fn settings_modal(b: &mut BuildCx<'_>, app: App) -> View {
    let session = Session::new(b);
    let open = b.binding(
        move |r| r.get(app.layout.settings_open),
        move |w, open| {
            if open {
                w.set_if_changed(app.layout.settings_open, true);
                return;
            }
            session.guard.leave(w, move |w| {
                w.set_if_changed(app.layout.settings_open, false);
                w.set_if_changed(session.section, Section::Appearance);
                w.set_if_changed(session.query, String::new());
                w.set_if_changed(session.revealed, None);
                w.set_if_changed(session.advanced_open, false);
            });
        },
    );
    b.watch(
        move |r| r.get(app.layout.settings_destination),
        move |w, destination, _| {
            let section = match destination {
                Some(SettingsDestination::Accounts) => Section::Accounts,
                Some(SettingsDestination::Workspaces) => Section::Workspaces,
                None => return,
            };
            w.set(app.layout.settings_destination, None);
            session.show_section(w, section, None);
        },
    );
    let dialog = DialogState::controlled(open);
    dialog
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
            let viewport = b.viewport();
            let compact = app.layout.compact;
            let panel = Border::Hairline
                .apply(col())
                .rounded(6.0)
                .bg(ColorToken::Surface)
                .test_id("settings")
                .on_command("navigation.back", move |w| dialog.set_open(w, false))
                .on_command("octoii.close", move |w| dialog.set_open(w, false))
                .on_command(FOCUS_RESULT, move |w| {
                    if let Some(hit) = w.get(session.revealed) {
                        w.focus(hit.setting.id);
                    }
                })
                .style_with(move |r, style| {
                    let size = r.get(viewport).unobscured_size();
                    style
                        .w((size.width - 24.0).clamp(0.0, 860.0))
                        .h((size.height - 24.0).clamp(0.0, 640.0))
                })
                .text_family(FontFamilyToken::Sans)
                .text_color(ColorToken::Text)
                .min_w(0.0)
                .min_h(0.0)
                .overflow_x(Overflow::Hidden)
                .overflow_y(Overflow::Hidden)
                .contain_strict()
                .child((
                    header(dialog),
                    hairline_divider(),
                    row()
                        .grow(1.0)
                        .min_h(0.0)
                        .style_with(move |r, style| {
                            if r.get(compact) {
                                style.direction(FlexDirection::Column)
                            } else {
                                style
                            }
                        })
                        .child((
                            navigation(b, session, compact),
                            keyed(
                                move |r| r.get(session.section),
                                move |b, section| page_body(b, app, session, *section, compact),
                            ),
                        )),
                ));
            col()
                .position(Position::Absolute)
                .inset(0.0)
                .size(rel(1.0))
                .align(AlignItems::Center)
                .justify(JustifyContent::Center)
                .child((
                    dialog.backdrop(
                        el().position(Position::Absolute)
                            .inset(0.0)
                            .size(rel(1.0))
                            .bg(Color::BLACK.with_alpha(0.55)),
                    ),
                    dialog.panel(panel),
                ))
        })
        .into()
}

#[ui]
fn header(dialog: DialogState) -> impl IntoView {
    row()
        .h(HEADER_HEIGHT)
        .shrink(0.0)
        .px(SPACE_4)
        .align(AlignItems::Center)
        .child((
            dialog.title(text("Settings").grow(1.0).text_size(14.0).text_weight(600)),
            icon_button(ActionGlyph::Close.icon())
                .label("Close settings")
                .test_id("settings-close")
                .preserve_focus_on_press()
                .on_press(move |w| dialog.set_open(w, false)),
        ))
}

#[ui]
fn navigation(b: &mut BuildCx<'_>, session: Session, compact: Memo<bool>) -> El {
    let searching = b.memo(move |r| r.with(session.query, |query| !query.trim().is_empty()));
    col()
        .role(Role::Navigation)
        .label("Settings sections")
        .shrink(0.0)
        .min_w(0.0)
        .min_h(0.0)
        .p(SPACE_3)
        .gap(SPACE_2)
        .bg(TINT)
        .style_with(move |r, style| {
            if r.get(compact) {
                style.w(rel(1.0)).border_b(1.0).border_color(HAIRLINE)
            } else {
                style
                    .w(SETTINGS_NAV_WIDTH)
                    .border_r(1.0)
                    .border_color(HAIRLINE)
            }
        })
        .child(
            search_field(session.query.into())
                .input_id("settings-search")
                .label("Search settings")
                .configure_editor(move |editor| {
                    surface_control(editor)
                        .min_w(0.0)
                        .autofocus()
                        .on_input(move |w, _| {
                            w.set_if_changed(session.revealed, None);
                        })
                        .on_submit(move |w| {
                            if let Some(hit) =
                                w.with(session.matches, |matches| matches.first().copied())
                            {
                                session.show_section(w, hit.section, Some(hit));
                            }
                        })
                })
                .build(b),
        )
        .child(show(
            move |r| !r.get(searching),
            move |_| section_navigation(session, compact),
        ))
        .child(show(
            move |r| r.get(searching),
            move |b| search_results(b, session, compact),
        ))
}

fn section_navigation(session: Session, compact: Memo<bool>) -> El {
    col()
        .gap(SPACE_2)
        .children(Scope::ALL.map(|scope| {
            col()
                .gap(2.0)
                .child(
                    text(scope.label())
                        .role(Role::Heading)
                        .level(2)
                        .text_color(ColorToken::TextMuted)
                        .text_size(12.0),
                )
                .child(
                    col()
                        .style_with(move |r, style| {
                            if r.get(compact) {
                                style.direction(FlexDirection::Row).wrap(FlexWrap::Wrap)
                            } else {
                                style
                            }
                        })
                        .children(SECTIONS.iter().filter(move |spec| spec.scope == scope).map(
                            |spec| {
                                nav_row(
                                    row().align(AlignItems::Center).gap(SPACE_2).child((
                                        icon(spec.icon.into())
                                            .size(14.0)
                                            .text_color(ColorToken::TextMuted)
                                            .a11y_hidden(),
                                        text(spec.label).text_size(13.0),
                                    )),
                                )
                                .rounded(5.0)
                                .test_id(spec.id)
                                .label(spec.label)
                                .shrink(0.0)
                                .selected(move |r: &mut ReadCx<'_>| {
                                    r.get(session.section) == spec.section
                                })
                                .bg(move |r: &mut ReadCx<'_>| -> Fill {
                                    if r.get(session.section) == spec.section {
                                        ColorToken::SurfaceSelected.into()
                                    } else {
                                        Color::TRANSPARENT.into()
                                    }
                                })
                                .preserve_focus_on_press()
                                .on_press(move |w| session.show_section(w, spec.section, None))
                            },
                        )),
                )
        }))
        .overflow_y(Overflow::Scroll)
        .min_h(0.0)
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
    col()
        .min_h(0.0)
        .overflow_y(Overflow::Scroll)
        .style_with(move |r, style| {
            if r.get(compact) {
                style.max_h(140.0)
            } else {
                style
            }
        })
        .child(show(
            move |r| r.len(sections) == 0,
            |_| {
                text("No settings found")
                    .p(SPACE_2)
                    .text_size(12.0)
                    .text_color(ColorToken::TextMuted)
                    .role(Role::Status)
            },
        ))
        .child(each(sections, move |b, section, _| {
            let spec = section.spec();
            let results = b.derive_list(move |r| {
                r.with(session.matches, |hits| {
                    hits.iter()
                        .filter(|hit| hit.section == spec.section)
                        .map(|hit| (hit.setting.id, *hit))
                        .collect()
                })
            });
            col()
                .gap(2.0)
                .py(SPACE_2)
                .child(
                    text(spec.label)
                        .role(Role::Heading)
                        .level(2)
                        .text_size(12.0)
                        .text_color(ColorToken::TextMuted),
                )
                .child(each(results, move |b, id, row| {
                    let hit = b.sample(row);
                    let first = move |r: &mut ReadCx<'_>| {
                        r.with(session.matches, |hits| hits.first() == Some(&hit))
                    };
                    nav_row(text(hit.setting.name))
                        .test_id(format!("find-{id}"))
                        .label(format!("{}, {}", hit.setting.name, spec.label))
                        .rounded(5.0)
                        .preserve_focus_on_press()
                        .selected(first)
                        .bg(move |r: &mut ReadCx<'_>| -> Fill {
                            if first(r) {
                                ColorToken::SurfaceSelected.into()
                            } else {
                                Color::TRANSPARENT.into()
                            }
                        })
                        .on_press(move |w| session.show_section(w, spec.section, Some(hit)))
                }))
        }))
}

fn page_body(
    b: &mut BuildCx<'_>,
    app: App,
    session: Session,
    section: Section,
    compact: Memo<bool>,
) -> El {
    let spec = section.spec();
    let render = move |b: &mut BuildCx<'_>, setting: &Setting| {
        let control = match setting.control {
            Control::Keybindings => sections::keybindings(),
            Control::ProviderDiagnostics => sections::provider_diagnostics(app),
            Control::DefaultModel => sections::model(b, app),
            Control::Credentials => sections::credentials(b, app),
            Control::Accounts => sections::accounts(b, app),
            Control::Skills => crate::integrations::skills(b, app, session.guard),
            Control::Mcp => crate::integrations::mcp(b, app, session.guard),
            Control::Workspaces => sections::workspaces(b, app, session.guard),
            Control::Devices => sections::devices(b, app, session.guard),
            Control::LaunchAtLogin => sections::launch_at_login(app),
            Control::Daemon => sections::daemon(app),
            _ => appearance::control(b, app, session.guard, setting),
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
            .rounded(5.0)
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
    let rows = setting_list(
        spec.settings
            .iter()
            .filter(|setting| !setting.advanced)
            .map(|setting| render(b, setting)),
    );
    col()
        .test_id("settings-body")
        .grow(1.0)
        .basis(0.0)
        .min_w(0.0)
        .min_h(0.0)
        .overflow_y(Overflow::Scroll)
        .gap(SPACE_4)
        .style_with(move |r, style| {
            if r.get(compact) {
                style.p(SPACE_4)
            } else {
                style.px(SPACE_7).py(SPACE_5)
            }
        })
        .child(
            text(spec.label)
                .role(Role::Heading)
                .level(2)
                .text_size(18.0)
                .text_weight(600),
        )
        .child(rows)
        .children((section == Section::Appearance).then(|| {
            let expanded = b.memo(move |r| {
                r.get(session.advanced_open)
                    || r.with(session.matches, |hits| {
                        hits.iter()
                            .any(|hit| hit.section == section && hit.setting.advanced)
                    })
            });
            appearance::advanced_section(session.advanced_open, expanded, move |b| {
                setting_list(
                    spec.settings
                        .iter()
                        .filter(|setting| setting.advanced)
                        .map(|setting| render(b, setting)),
                )
                .id("appearance-advanced-rows")
            })
        }))
}
