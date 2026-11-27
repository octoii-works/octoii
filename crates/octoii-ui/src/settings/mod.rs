//! Settings modal shell and section navigation.

mod appearance;
mod sections;

use std::fmt;

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{headless::DialogState, icon_button, search_field};

use crate::{
    App,
    design::{
        controls::{nav_row, themed_control},
        surface::{hairline_divider, themed_color, vertical_divider},
        tokens::{
            HEADER_HEIGHT, RADIUS_LG, SETTINGS_NAV_WIDTH, SPACE_2, SPACE_3, SPACE_4, SPACE_5,
            SPACE_7,
        },
    },
    theme::{CodexThemeSpec, SELECTED, SIDEBAR},
};

pub(crate) use appearance::apply_preset;

#[derive(Clone, Copy, Eq, PartialEq)]
enum SettingsPage {
    General,
    Models,
    Workspaces,
    Daemon,
    Keybindings,
}

impl SettingsPage {
    const ALL: [Self; 5] = [
        Self::General,
        Self::Models,
        Self::Workspaces,
        Self::Daemon,
        Self::Keybindings,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Models => "Models",
            Self::Workspaces => "Workspaces & Devices",
            Self::Daemon => "Daemon",
            Self::Keybindings => "Keybindings",
        }
    }

    fn id(self) -> &'static str {
        match self {
            Self::General => "settings-general",
            Self::Models => "settings-models",
            Self::Workspaces => "settings-workspaces",
            Self::Daemon => "settings-daemon",
            Self::Keybindings => "settings-keybindings",
        }
    }

    fn icon(self) -> icons::LucideIcon {
        match self {
            Self::General => icons::SLIDERS_HORIZONTAL,
            Self::Models => icons::SPARKLES,
            Self::Workspaces => icons::FOLDER,
            Self::Daemon => icons::SERVER,
            Self::Keybindings => icons::KEYBOARD,
        }
    }

    fn search_terms(self) -> &'static str {
        match self {
            Self::General => {
                "appearance theme system light dark colors surface ink accent palette preset contrast opaque windows transparency opacity font typography size import export copy advanced reset reduce motion separate full width diff markers"
            }
            Self::Models => "default model provider credentials api key vault secret",
            Self::Workspaces => {
                "register workspace project directory path paired device enrollment grant peer remote relay address sync revoke"
            }
            Self::Daemon => "background service launchagent login startup pid sync",
            Self::Keybindings => {
                "keyboard shortcuts command palette composer send thread stop close sidebar views"
            }
        }
    }

    fn matches(self, query: &str) -> bool {
        let label = self.label().to_lowercase();
        query
            .split_whitespace()
            .all(|word| label.contains(word) || self.search_terms().contains(word))
    }
}

impl fmt::Display for SettingsPage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

pub(crate) fn settings_modal(b: &mut BuildCx<'_>, app: App) -> View {
    let dialog = DialogState::new(b, app.layout.settings_open);
    dialog
        .root(
            el().position(Position::Absolute).size(0.0).a11y_hidden(),
            move |b| {
                let viewport = b.viewport();
                let compact = b.memo(move |r| r.get(viewport).width < 640.0);
                let selected = b.signal(SettingsPage::General);
                let panel = col()
                    .test_id("settings")
                    .style_with(move |r, style| {
                        let size = r.get(viewport);
                        style
                            .w((size.width - 32.0).clamp(0.0, 860.0))
                            .h((size.height - 32.0).clamp(0.0, 640.0))
                            .text_family(appearance::active(r, app, CodexThemeSpec::ui_family))
                    })
                    .min_w(0.0)
                    .min_h(0.0)
                    .rounded(RADIUS_LG)
                    .border(1.0)
                    .border_color(move |r: &mut ReadCx<'_>| {
                        app.color(r, ColorToken::Border).multiply_alpha(0.75)
                    })
                    .bg(themed_color(app, ColorToken::Surface))
                    .text_color(themed_color(app, ColorToken::Text))
                    .shadow(ShadowToken::Lg)
                    .overflow_x(Overflow::Hidden)
                    .overflow_y(Overflow::Hidden)
                    .child(
                        row()
                            .h(HEADER_HEIGHT)
                            .shrink(0.0)
                            .px(SPACE_4 + 2.0)
                            .gap(SPACE_2)
                            .align(AlignItems::Center)
                            .child(
                                dialog.title(
                                    text("Settings")
                                        .text_size(13.5)
                                        .text_weight(500)
                                        .text_color(themed_color(app, ColorToken::TextMuted)),
                                ),
                            )
                            .child(
                                text("/")
                                    .a11y_hidden()
                                    .text_size(13.0)
                                    .text_color(themed_color(app, ColorToken::TextMuted)),
                            )
                            .child(
                                text(bind(move |r| r.get(selected).label()))
                                    .grow(1.0)
                                    .text_size(13.5)
                                    .text_weight(600),
                            )
                            .child(
                                icon_button(icons::X, "Close settings")
                                    .style(StyleProp::ColorMotion(Curve::Instant))
                                    .text_color(themed_color(app, ColorToken::TextMuted))
                                    .test_id("settings-close")
                                    .on_press(move |w| dialog.set_open(w, false)),
                            ),
                    )
                    .child(hairline_divider(app))
                    .child(
                        row()
                            .grow(1.0)
                            .min_h(0.0)
                            .style_with(move |r, style| {
                                if r.get(compact) {
                                    style.direction(FlexDirection::Column)
                                } else {
                                    style.direction(FlexDirection::Row)
                                }
                            })
                            .child(navigation(b, app, selected, compact))
                            .child(vertical_divider(app).style_with(move |r, style| {
                                if r.get(compact) {
                                    style.w(rel(1.0)).h(1.0)
                                } else {
                                    style.w(1.0).h(rel(1.0))
                                }
                            }))
                            .child(keyed(
                                move |r| r.get(selected),
                                move |b, page| page_body(b, app, *page, compact),
                            )),
                    );

                col()
                    .position(Position::Absolute)
                    .inset(0.0)
                    .size(rel(1.0))
                    .align(AlignItems::Center)
                    .justify(JustifyContent::Center)
                    .child(
                        dialog.backdrop(
                            el().position(Position::Absolute)
                                .inset(0.0)
                                .size(rel(1.0))
                                .bg(Color::BLACK.multiply_alpha(0.55)),
                        ),
                    )
                    .child(dialog.panel(panel))
            },
        )
        .into()
}

fn navigation(
    b: &mut BuildCx<'_>,
    app: App,
    selected: Signal<SettingsPage>,
    compact: ReadSignal<bool>,
) -> El {
    let query = b.signal(String::new());
    let matches = b.memo(move |r| {
        let query = r.get(query).to_lowercase();
        SettingsPage::ALL
            .into_iter()
            .filter(|page| page.matches(&query))
            .collect::<Vec<_>>()
    });
    let select = move |w: &mut WriteCx<'_>, page| {
        w.set_if_changed(selected, page);
        w.set_if_changed(query, String::new());
    };
    col()
        .role(Role::Navigation)
        .label("Settings sections")
        .shrink(0.0)
        .min_w(0.0)
        .p(SPACE_3)
        .gap(SPACE_3)
        .bg(themed_color(app, SIDEBAR))
        .style_with(move |r, style| {
            if r.get(compact) {
                style.w(rel(1.0))
            } else {
                style.w(SETTINGS_NAV_WIDTH)
            }
        })
        .child(search_field(
            b,
            "settings-search",
            "Search settings",
            query.into(),
            |editor| {
                themed_control(app, editor)
                    .min_w(0.0)
                    .rounded(8.0)
                    .placeholder("Search settings")
                    .on_submit(move |w| {
                        if let Some(page) = w.get(matches).first().copied() {
                            select(w, page);
                        }
                    })
            },
        ))
        .child(
            col()
                .gap(2.0)
                .min_w(0.0)
                .style_with(move |r, style| {
                    if r.get(compact) {
                        style.direction(FlexDirection::Row).wrap(FlexWrap::Wrap)
                    } else {
                        style.direction(FlexDirection::Column)
                    }
                })
                .child(View::fragment(SettingsPage::ALL.map(|page| {
                    show(
                        move |r| r.with(matches, |matches| matches.contains(&page)),
                        move |_| {
                            nav_row(
                                app,
                                row()
                                    .align(AlignItems::Center)
                                    .gap(SPACE_2)
                                    .child(
                                        icon(page.icon().into())
                                            .size(14.0)
                                            .text_color(themed_color(app, ColorToken::TextMuted))
                                            .a11y_hidden(),
                                    )
                                    .child(text(page.label()).text_size(13.0).select_none()),
                            )
                            .style(StyleProp::ColorMotion(Curve::Instant))
                            .test_id(page.id())
                            .label(page.label())
                            .shrink(0.0)
                            .selected(move |r: &mut ReadCx<'_>| r.get(selected) == page)
                            .bg(move |r: &mut ReadCx<'_>| {
                                if r.get(selected) == page {
                                    app.color(r, SELECTED)
                                } else {
                                    Color::TRANSPARENT
                                }
                            })
                            .on_press(move |w| select(w, page))
                        },
                    )
                })))
                .child(show(
                    move |r| r.with(matches, Vec::is_empty),
                    move |_| {
                        text("No settings found")
                            .p(SPACE_2)
                            .text_size(12.5)
                            .text_color(themed_color(app, ColorToken::TextMuted))
                    },
                )),
        )
}

fn page_body(b: &mut BuildCx<'_>, app: App, page: SettingsPage, compact: ReadSignal<bool>) -> El {
    let body = col().gap(SPACE_4).child(
        text(page.label())
            .role(Role::Heading)
            .level(2)
            .text_size(18.0)
            .text_weight(600),
    );
    let body = match page {
        SettingsPage::General => body.child(appearance::appearance(b, app)),
        SettingsPage::Models => body.child(sections::models(b, app)),
        SettingsPage::Workspaces => body
            .child(sections::workspaces(b, app))
            .child(hairline_divider(app))
            .child(sections::devices(b, app)),
        SettingsPage::Daemon => body.child(sections::daemon(app)),
        SettingsPage::Keybindings => body.child(sections::keybindings(app)),
    };
    body.test_id("settings-body")
        .grow(1.0)
        .basis(0.0)
        .min_w(0.0)
        .min_h(0.0)
        .overflow_y(Overflow::Scroll)
        .style_with(move |r, style| {
            if r.get(compact) {
                style.px(SPACE_4).py(SPACE_4)
            } else {
                style.px(SPACE_7).py(SPACE_5)
            }
        })
}
