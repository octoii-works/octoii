//! Portable Settings window content and the typed host boundary.

use std::{fmt, rc::Rc};

use octara::prelude::*;
use octara_kit::{OverlayExt, icons};

use crate::design::{
    controls::{ActionTone, Segment, action_button, frameless_search_with_editor, icon_action},
    icons::BadgeTone,
    navigation::{DaemonStatus, daemon_status_card, settings_nav_row},
    surfaces::{grouped_card, grouped_row},
    theme::{BADGE_COLORS, GROUPED_RULE, window_backdrop},
    tokens::{
        CLAMPED_SCROLL_Y, SETTINGS_SIDEBAR_WIDTH, SPACE_4, SPACE_6, SPACE_8, SPACE_12, SPACE_16,
        SPACE_24, TOOLBAR_HEIGHT,
    },
};

mod appearance;
mod model;
mod pages;
mod pairing;
mod search;
#[cfg(test)]
mod tests;

pub use model::*;
pub use pairing::{PairingCard, PairingCardError};

type Callback = Rc<dyn Fn(&mut WriteCx<'_>, SettingsAction)>;

const CONTENT: &str = "settings-scroll";
const REVEAL: &str = "settings.reveal";

/// Window-local route and host-projected Settings data.
#[derive(Clone, Copy)]
pub struct SettingsState {
    pub route: Signal<SettingsPage>,
    pub snapshot: Signal<SettingsSnapshot>,
}

impl SettingsState {
    pub fn new(b: &mut BuildCx<'_>, page: SettingsPage, snapshot: SettingsSnapshot) -> Self {
        Self {
            route: b.signal(page),
            snapshot: b.signal(snapshot),
        }
    }
}

#[derive(Clone)]
struct Context {
    snapshot: Signal<SettingsSnapshot>,
    on_action: Callback,
}

impl Context {
    fn send(&self, w: &mut WriteCx<'_>, action: SettingsAction) {
        (self.on_action)(w, action);
    }

    fn project<T: Clone + PartialEq + 'static>(
        &self,
        read: impl Fn(&SettingsSnapshot) -> T + 'static,
        render: impl Fn(&mut BuildCx<'_>, &T, &Context) -> El + 'static,
    ) -> View {
        let cx = self.clone();
        let snapshot = self.snapshot;
        keyed(
            move |r| Projected(r.with(snapshot, &read)),
            move |b, value| render(b, &value.0, &cx),
        )
    }
}

#[derive(PartialEq)]
struct Projected<T>(T);

impl<T> fmt::Display for Projected<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("settings")
    }
}

#[derive(Clone)]
struct History {
    pages: Vec<SettingsPage>,
    current: usize,
}

impl History {
    fn visit(&mut self, page: SettingsPage) {
        if self.pages[self.current] != page {
            self.pages.truncate(self.current + 1);
            self.pages.push(page);
            self.current += 1;
        }
    }

    fn can_move(&self, step: isize) -> bool {
        self.current
            .checked_add_signed(step)
            .is_some_and(|index| index < self.pages.len())
    }
}

#[derive(Clone, Copy)]
struct Navigation {
    route: Signal<SettingsPage>,
    history: Signal<History>,
    query: Signal<String>,
    target: Signal<Option<&'static str>>,
}

impl Navigation {
    fn visit(self, w: &mut WriteCx<'_>, page: SettingsPage, target: Option<&'static str>) {
        w.update(self.history, |history| history.visit(page));
        w.set_if_changed(self.route, page);
        w.set_if_changed(self.query, String::new());
        w.set_if_changed(self.target, target);
        w.request_command_after_commit(REVEAL);
    }

    fn step(self, w: &mut WriteCx<'_>, step: isize) {
        let page = w.update(self.history, |history| {
            if history.can_move(step) {
                history.current = history.current.saturating_add_signed(step);
            }
            history.pages[history.current]
        });
        w.set_if_changed(self.route, page);
        w.set_if_changed(self.query, String::new());
        w.set_if_changed(self.target, None);
        w.request_command_after_commit(REVEAL);
    }
}

/// Mount under the host's Settings window shell. The route can change from a
/// native entry point at any time. The callback receives requests only. The host
/// authorizes protected requests and publishes any resulting state.
#[ui]
pub fn mount_settings(
    b: &mut BuildCx<'_>,
    route: Signal<SettingsPage>,
    snapshot: Signal<SettingsSnapshot>,
    on_action: impl Fn(&mut WriteCx<'_>, SettingsAction) + 'static,
) -> El {
    let ctx = Context {
        snapshot,
        on_action: Rc::new(on_action),
    };
    let initial = b.read(|r| r.get(route));
    let nav = Navigation {
        route,
        history: b.signal(History {
            pages: vec![initial],
            current: 0,
        }),
        query: b.signal(String::new()),
        target: b.signal(None),
    };
    b.watch(
        move |r| r.get(route),
        move |w, page, _| {
            if w.with(nav.history, |history| {
                history.pages[history.current] != *page
            }) {
                w.update(nav.history, |history| history.visit(*page));
                w.set_if_changed(nav.query, String::new());
                w.set_if_changed(nav.target, None);
                w.request_command_after_commit(REVEAL);
            }
        },
    );

    let chrome = b.window_chrome();
    let header = hstack()
        .fill_width()
        .fixed()
        .min_height(TOOLBAR_HEIGHT)
        .spacing(SPACE_12)
        .padding(Edges::horizontal(SPACE_24))
        .align(Align::Center)
        .window_drag_region(true)
        .child(history_buttons(nav))
        .child(
            text(move |r: &mut ReadCx<'_>| r.get(route).title())
                .test_id("settings-page-title")
                .font(Font::Title3)
                .font_weight(Weight::Semibold)
                .semantic_role(SemanticRole::Heading)
                .select_none(),
        );
    let left_pane = sidebar(b, nav, &ctx).style_with(move |r, style| {
        style.padding(Edges {
            top: Some(r.get(chrome).titlebar_height.max(12.).into()),
            left: Some(SPACE_12.into()),
            right: Some(SPACE_12.into()),
            bottom: Some(SPACE_8.into()),
        })
    });
    let detail_pane = vstack()
        .expand()
        .min_width(0)
        .min_height(0)
        .background(ColorToken::Canvas)
        .style_with(move |r, style| {
            style.padding(Edges::top(r.get(chrome).titlebar_height.max(12.)))
        })
        .child(header)
        .child(
            vstack()
                .id(CONTENT)
                .test_id(CONTENT)
                .expand()
                .min_height(0)
                .scroll(Axis::Vertical)
                .scroll_policy(CLAMPED_SCROLL_Y)
                .padding(Edges::xy(SPACE_24, SPACE_12))
                .spacing(SPACE_16)
                .child(show(
                    move |r| r.with(snapshot, |snapshot| snapshot.notice.is_some()),
                    move |_| {
                        secondary(move |r: &mut ReadCx<'_>| {
                            r.with(snapshot, |snapshot| {
                                snapshot.notice.clone().unwrap_or_default()
                            })
                        })
                        .test_id("settings-notice")
                    },
                ))
                .child(keyed(
                    move |r| r.get(route),
                    move |b, page| match page {
                        SettingsPage::Interface => appearance::interface(b, &ctx),
                        SettingsPage::Themes => appearance::themes(b, &ctx),
                        SettingsPage::Terminal => appearance::terminal(b, &ctx),
                        _ => pages::body(b, *page, &ctx),
                    },
                )),
        );
    window_backdrop(
        b,
        hstack()
            .fill()
            .test_id("settings-window")
            .child(left_pane)
            .child(detail_pane)
            .on_command(REVEAL, move |w| {
                let Some(port) = w.scroll_port(CONTENT) else {
                    return;
                };
                let offset = w
                    .get(nav.target)
                    .and_then(|target| {
                        Some((
                            w.named_bounds(target)?,
                            w.named_bounds(CONTENT)?,
                            w.scroll_offset_at(port)?,
                        ))
                    })
                    .map_or(0., |(row, view, current)| {
                        (row.y - view.y + current.y - SPACE_12 as f32).max(0.)
                    });
                w.scroll_to(port, Vec2::new(0., offset));
            }),
    )
}

#[ui]
fn history_buttons(nav: Navigation) -> El {
    hstack()
        .shape(Shape::Capsule)
        .material(Material::GlassChrome)
        .align(Align::Center)
        .padding(Edges::xy(4, 2))
        .spacing(2)
        .child((
            icon_action(
                "settings-back",
                "Back",
                icons::CARET_LEFT,
                false,
                move |w| nav.step(w, -1),
            )
            .disabled(move |r: &mut ReadCx<'_>| !r.with(nav.history, |h| h.can_move(-1))),
            hstack()
                .width(hairline())
                .height(14)
                .fixed()
                .background(GROUPED_RULE)
                .decorative(),
            icon_action(
                "settings-forward",
                "Forward",
                icons::CARET_RIGHT,
                false,
                move |w| nav.step(w, 1),
            )
            .disabled(move |r: &mut ReadCx<'_>| !r.with(nav.history, |h| h.can_move(1))),
        ))
}

#[ui]
fn sidebar(b: &mut BuildCx<'_>, nav: Navigation, ctx: &Context) -> El {
    let query = nav.query;
    vstack()
        .test_id("settings-sidebar")
        .width(SETTINGS_SIDEBAR_WIDTH)
        .fill_height()
        .fixed()
        .min_height(0)
        .spacing(SPACE_12)
        .child(frameless_search_with_editor(
            b,
            "settings-search",
            "Search Settings",
            "Search Settings",
            query.into(),
            move |editor| {
                editor.on_submit(move |w| {
                    let result = w.with(query, |query| search::find(query).next());
                    if let Some(result) = result {
                        nav.visit(w, result.page, Some(result.target));
                    }
                })
            },
        ))
        .child(
            vstack()
                .expand()
                .min_height(0)
                .scroll(Axis::Vertical)
                .scroll_policy(CLAMPED_SCROLL_Y)
                .child(show(move |r| r.with(query, |q| q.trim().is_empty()), {
                    let ctx = ctx.clone();
                    move |_| navigation_rows(nav, &ctx)
                }))
                .child(show(
                    move |r| r.with(query, |q| !q.trim().is_empty()),
                    move |_| search_results(nav),
                )),
        )
}

#[ui]
fn navigation_rows(nav: Navigation, ctx: &Context) -> El {
    let route = nav.route;
    let daemon = ctx.project(
        |s| (s.daemon.state, s.daemon.uptime_secs),
        move |_, status, _| {
            let open = move |w: &mut WriteCx<'_>| nav.visit(w, SettingsPage::Daemon, None);
            let selected = move |r: &mut ReadCx<'_>| r.get(route) == SettingsPage::Daemon;
            let detail = status.1.map(pages::duration_label).unwrap_or_default();
            let status = match status.0 {
                DaemonState::Running => DaemonStatus::Running,
                DaemonState::Locked => DaemonStatus::Locked,
                DaemonState::Stopped => DaemonStatus::Stopped,
                DaemonState::Unavailable => {
                    return vstack()
                        .shape(Shape::Concentric)
                        .corner_radius(crate::design::tokens::PANE_RADIUS)
                        .background(ColorToken::Surface)
                        .child(
                            settings_nav_row(
                                "settings-nav-daemon",
                                "Octoii Daemon",
                                icons::HARD_DRIVES,
                                tint(BadgeTone::Blue),
                                selected,
                                open,
                            )
                            .description("Status unavailable"),
                        )
                        .child(secondary("Status unavailable").padding(Edges::from(
                            [0, SPACE_16, SPACE_8, SPACE_16].map(|side| Some(Length::from(side))),
                        )));
                }
            };
            daemon_status_card("settings-nav-daemon", status, &detail, open).selected(selected)
        },
    );

    let groups: [&[_]; 3] = [
        &[
            SettingsPage::General,
            SettingsPage::RemoteHosts,
            SettingsPage::Providers,
        ],
        &[
            SettingsPage::Interface,
            SettingsPage::Themes,
            SettingsPage::Terminal,
        ],
        &[
            SettingsPage::Shortcuts,
            SettingsPage::Memory,
            SettingsPage::Security,
        ],
    ];
    vstack()
        .spacing(SPACE_12)
        .child(daemon)
        .children(groups.into_iter().map(|group| {
            vstack()
                .spacing(SPACE_4)
                .children(group.iter().copied().map(|page| {
                    let (glyph, tone) = page_badge(page);
                    settings_nav_row(
                        &format!("settings-nav-{}", page.id()),
                        page.title(),
                        glyph,
                        tint(tone),
                        move |r: &mut ReadCx<'_>| r.get(route) == page,
                        move |w| nav.visit(w, page, None),
                    )
                }))
        }))
}

#[ui]
fn search_results(nav: Navigation) -> El {
    vstack().spacing(SPACE_4).child(keyed(
        move |r| Projected(r.with(nav.query, |query| search::find(query).collect::<Vec<_>>())),
        move |_, results| {
            if results.0.is_empty() {
                return vstack()
                    .padding(SPACE_8)
                    .child(secondary("No matching settings."));
            }
            vstack()
                .spacing(SPACE_4)
                .children(results.0.iter().copied().map(|result| {
                    let (glyph, tone) = page_badge(result.page);
                    settings_nav_row(
                        &format!("settings-search-result-{}", result.target),
                        result.title,
                        glyph,
                        tint(tone),
                        false,
                        move |w| nav.visit(w, result.page, Some(result.target)),
                    )
                    .description(result.page.title())
                    .tooltip(format!(
                        "{} · {}",
                        result.page.title(),
                        result.details
                    ))
                }))
        },
    ))
}

fn tint(tone: BadgeTone) -> Color {
    BADGE_COLORS[tone as usize].1
}

fn page_badge(page: SettingsPage) -> (icons::PhosphorIcon, BadgeTone) {
    match page {
        SettingsPage::Daemon => (icons::HARD_DRIVES, BadgeTone::Blue),
        SettingsPage::General => (icons::GEAR, BadgeTone::Neutral),
        SettingsPage::RemoteHosts => (icons::GLOBE, BadgeTone::Violet),
        SettingsPage::Providers => (icons::CPU, BadgeTone::Indigo),
        SettingsPage::Interface => (icons::LAYOUT, BadgeTone::Graphite),
        SettingsPage::Themes => (icons::PALETTE, BadgeTone::Violet),
        SettingsPage::Terminal => (icons::TERMINAL_WINDOW, BadgeTone::Green),
        SettingsPage::Shortcuts => (icons::COMMAND, BadgeTone::Graphite),
        SettingsPage::Memory => (icons::ARCHIVE, BadgeTone::Orange),
        SettingsPage::Security => (icons::SHIELD_CHECK, BadgeTone::Blue),
    }
}

#[ui]
fn secondary(value: impl IntoText) -> El {
    text(value)
        .font(Font::Caption)
        .foreground(ColorToken::LabelSecondary)
        .text_wrap(TextWrap::Words)
        .select_none()
}

fn card(id: &str, title: &str, rows: impl IntoIterator<Item = El>) -> El {
    grouped_card(id, title, rows).id(id.to_owned())
}

fn row(id: &str, title: &str, detail: Option<&str>, control: El) -> El {
    grouped_row(id, title, detail, control).id(id.to_owned())
}

fn hint(value: impl IntoText) -> El {
    secondary(value).padding(Edges::xy(SPACE_16, SPACE_8))
}

fn status(value: impl IntoText) -> El {
    secondary(value).max_width(180)
}

fn section() -> El {
    vstack().fill_width().min_width(0).spacing(SPACE_16)
}

fn request(id: &str, title: &str, tone: ActionTone, cx: &Context, action: SettingsAction) -> El {
    let cx = cx.clone();
    action_button(id, title, tone, move |w| cx.send(w, action.clone()))
}

fn protected_request(
    id: &str,
    title: &str,
    tone: ActionTone,
    cx: &Context,
    action: SettingsAction,
) -> El {
    use octara::model::input::Key;
    request(id, title, tone, cx, action)
        .on_key(|_, key| matches!(key.key, Key::Space | Key::Enter) && key.modifiers.is_empty())
}

#[ui]
fn choice_menu<T: Clone + 'static>(
    b: &mut BuildCx<'_>,
    id: &str,
    title: &str,
    active: &str,
    choices: Vec<(T, String)>,
    choose: impl Fn(&mut WriteCx<'_>, T) + 'static,
) -> El {
    let open = b.signal(false);
    let choose = Rc::new(choose);
    let id = id.to_owned();
    action_button(&id, active, ActionTone::Subtle, move |w| w.set(open, true))
        .label(title.to_owned())
        .description(active.to_owned())
        .disabled(choices.is_empty())
        .popover(open.into(), move |popover| {
            popover.content(move |_| {
                vstack()
                    .min_width(144)
                    .max_height(280)
                    .scroll(Axis::Vertical)
                    .scroll_policy(CLAMPED_SCROLL_Y)
                    .padding(SPACE_4)
                    .children(choices.iter().enumerate().map(|(index, (value, label))| {
                        let choose = choose.clone();
                        let value = value.clone();
                        action_button(
                            &format!("{id}-{index}"),
                            label,
                            ActionTone::Ghost,
                            move |w| {
                                w.set(open, false);
                                choose(w, value.clone());
                            },
                        )
                    }))
            })
        })
}

fn segments<'a, const N: usize>(labels: [&'a str; N]) -> [Segment<'a>; N] {
    labels.map(|label| Segment { label, icon: None })
}

#[ui]
fn edit_text<T: 'static>(
    b: &mut BuildCx<'_>,
    id: &str,
    label: &str,
    initial: &str,
    placeholder: &str,
    validate: impl Fn(&str) -> Option<T> + Clone + 'static,
    save: impl Fn(&mut WriteCx<'_>, T) + 'static,
) -> El {
    let draft = b.signal(initial.to_owned());
    let valid = validate.clone();
    let unchanged = initial.to_owned();
    hstack().align(Align::Center).spacing(SPACE_6).child((
        octara_kit::text_field(draft.into())
            .label(label.to_owned())
            .placeholder(placeholder.to_owned())
            .test_id(format!("{id}-input"))
            .width(132),
        action_button(
            &format!("{id}-save"),
            "Save",
            ActionTone::Subtle,
            move |w| {
                if let Some(value) = validate(w.get(draft).trim()) {
                    save(w, value);
                }
            },
        )
        .label(format!("Save {label}"))
        .disabled(move |r: &mut ReadCx<'_>| {
            r.with(draft, |draft| {
                draft.trim() == unchanged || valid(draft.trim()).is_none()
            })
        }),
    ))
}
