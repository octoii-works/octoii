use std::{collections::BTreeMap, fmt, path::PathBuf, time::Duration};

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    ButtonVariant, PickerOptions, Size as ControlSize, button, button_part, choice_row, combobox,
    headless::{Choice, DialogState, Selection, SliderState, checkbox, range::Range},
    icon_button, search_field, separator, text_area, text_field,
};
use octoii_core::{
    agent::{WatchControl, WatchDirective, WatchTrigger},
    catalog::{McpConfig, McpTransport},
};
use octoii_runtime::PeerTunnelConfig;

use crate::{
    App, LaunchAgentAction, Section,
    sidebar::quiet_button,
    theme::{
        AppearanceMode, CodexThemeSpec, POPOVER, SELECTED, SIDEBAR, ThemePreset, ThemeVariant,
        WELL, export_codex_theme, hex_rgb, parse_codex_theme,
    },
};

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
                "appearance theme system light dark colors surface ink accent palette preset contrast opaque windows transparency opacity font typography import export copy"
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
    let dialog = DialogState::new(b, app.settings_open);
    dialog
        .root(
            el().position(Position::Absolute).size(0.0).a11y_hidden(),
            move |b| {
                let viewport = b.viewport();
                let compact = b.memo(move |r| r.get(viewport).width < 620.0);
                let selected = b.signal(SettingsPage::General);
                let panel = col()
                    .test_id("settings")
                    .style_with(move |r, style| {
                        let size = r.get(viewport);
                        style
                            .w((size.width - 24.0).clamp(0.0, 820.0))
                            .h((size.height - 24.0).clamp(0.0, 600.0))
                            .text_family(active(r, app, CodexThemeSpec::ui_family))
                    })
                    .min_w(0.0)
                    .min_h(0.0)
                    .rounded(RadiusToken::Lg)
                    .border(1.0)
                    .border_color(themed_color(app, ColorToken::Border))
                    .bg(themed_color(app, ColorToken::Background))
                    .text_color(themed_color(app, ColorToken::Text))
                    .shadow(ShadowToken::Lg)
                    .overflow_x(Overflow::Hidden)
                    .overflow_y(Overflow::Hidden)
                    .child(
                        row()
                            .h(44.0)
                            .shrink(0.0)
                            .px(16.0)
                            .gap(7.0)
                            .align(AlignItems::Center)
                            .bg(themed_color(app, POPOVER))
                            .child(dialog.title(text("Settings").text_size(13.0)))
                            .child(
                                text("/")
                                    .a11y_hidden()
                                    .text_color(themed_color(app, ColorToken::TextMuted)),
                            )
                            .child(
                                text(bind(move |r| r.get(selected).label()))
                                    .grow(1.0)
                                    .text_size(13.0)
                                    .text_weight(550),
                            )
                            .child(
                                icon_button(icons::X, "Close settings")
                                    .style(StyleProp::ColorMotion(Curve::Instant))
                                    .text_color(themed_color(app, ColorToken::TextMuted))
                                    .test_id("settings-close")
                                    .on_press(move |w| dialog.set_open(w, false)),
                            ),
                    )
                    .child(separator().bg(themed_color(app, ColorToken::Border)))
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
                            .child(settings_navigation(b, app, selected, compact))
                            .child(
                                el().a11y_hidden()
                                    .shrink(0.0)
                                    .bg(themed_color(app, ColorToken::Border))
                                    .style_with(move |r, style| {
                                        if r.get(compact) {
                                            style.h(1.0)
                                        } else {
                                            style.w(1.0)
                                        }
                                    }),
                            )
                            .child(keyed(
                                move |r| r.get(selected),
                                move |b, page| settings_page(b, app, *page, compact),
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
                                .bg(Color::BLACK.multiply_alpha(0.72)),
                        ),
                    )
                    .child(dialog.panel(panel))
            },
        )
        .into()
}

fn themed_color(app: App, token: ColorToken) -> impl FnMut(&mut ReadCx<'_>) -> Color {
    move |r| app.color(r, token)
}

fn style_control<C>(app: App, control: El<C>) -> El<C> {
    control
        .style(StyleProp::ColorMotion(Curve::Instant))
        .bg(themed_color(app, ColorToken::Surface))
        .border_color(themed_color(app, ColorToken::Border))
        .text_color(themed_color(app, ColorToken::Text))
}

fn settings_action(
    app: App,
    label: &'static str,
    click: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    style_control(app, action(label, click))
}

fn settings_navigation(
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
        .p(8.0)
        .gap(6.0)
        .bg(themed_color(app, SIDEBAR))
        .style_with(move |r, style| {
            if r.get(compact) {
                style.w(rel(1.0))
            } else {
                style.w(188.0)
            }
        })
        .child(search_field(
            "settings-search",
            "Search settings",
            query.into(),
            |editor| {
                style_control(app, editor)
                    .min_w(0.0)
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
                            quiet_button(
                                app,
                                row()
                                    .gap(8.0)
                                    .child(icon(page.icon().into()).size(14.0).a11y_hidden())
                                    .child(text(page.label()).text_size(12.0).select_none()),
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
                            .p(8.0)
                            .text_size(12.0)
                            .text_color(themed_color(app, ColorToken::TextMuted))
                    },
                )),
        )
}

fn settings_page(
    b: &mut BuildCx<'_>,
    app: App,
    page: SettingsPage,
    compact: ReadSignal<bool>,
) -> El {
    let body = col().gap(18.0).child(
        text(page.label())
            .role(Role::Heading)
            .level(2)
            .text_size(18.0)
            .text_weight(600),
    );
    let body = match page {
        SettingsPage::General => body.child(appearance(b, app)),
        SettingsPage::Models => body.child(settings_group(
            app,
            "Models & credentials",
            [credentials(b, app).p(12.0)],
        )),
        SettingsPage::Workspaces => body
            .child(settings_group(
                app,
                "Workspaces",
                [workspaces(b, app).p(12.0)],
            ))
            .child(settings_group(
                app,
                "Paired devices",
                [devices(b, app).p(12.0)],
            )),
        SettingsPage::Daemon => body.child(settings_group(
            app,
            "Background service",
            [daemon(app).p(12.0)],
        )),
        SettingsPage::Keybindings => body.child(keybindings(app)),
    };
    body.test_id("settings-body")
        .grow(1.0)
        .basis(0.0)
        .min_w(0.0)
        .min_h(0.0)
        .overflow_y(Overflow::Scroll)
        .style_with(move |r, style| style.p(if r.get(compact) { 16.0 } else { 24.0 }))
}

fn settings_group(app: App, title: &'static str, rows: impl IntoIterator<Item = El>) -> El {
    let mut card = col()
        .min_w(0.0)
        .border(1.0)
        .border_color(themed_color(app, ColorToken::Border))
        .rounded(RadiusToken::Md)
        .bg(themed_color(app, WELL));
    for (index, entry) in rows.into_iter().enumerate() {
        if index > 0 {
            card = card.child(separator().bg(themed_color(app, ColorToken::Border)));
        }
        card = card.child(entry);
    }
    col()
        .gap(8.0)
        .min_w(0.0)
        .child(
            text(title)
                .role(Role::Heading)
                .level(3)
                .text_size(13.0)
                .text_weight(600),
        )
        .child(card)
}

fn settings_row(label: impl IntoText, control: impl IntoView) -> El {
    row()
        .align(AlignItems::Center)
        .gap(10.0)
        .min_w(0.0)
        .px(12.0)
        .py(7.0)
        .child(text(label).text_size(13.0).grow(1.0).min_w(0.0))
        .child(control)
}

fn daemon(app: App) -> El {
    col()
        .gap(8.0)
        .child(text(bind(move |r| {
            r.get(app.data.daemon).map_or_else(
                || "Local runtime".to_owned(),
                |status| format!("Daemon PID {}", status.pid),
            )
        })))
        .child(show(
            move |r| r.get(app.launch_agent).is_some(),
            move |_| {
                text(bind(move |r| {
                    if r.get(app.launch_agent).unwrap_or(false) {
                        "LaunchAgent registered"
                    } else {
                        "LaunchAgent available"
                    }
                }))
                .text_color(themed_color(app, ColorToken::TextMuted))
            },
        ))
        .child(
            row()
                .wrap(FlexWrap::Wrap)
                .gap(8.0)
                .child(settings_action(app, "Sync now", move |w| app.sync(w)))
                .child(show(
                    move |r| r.get(app.launch_agent).is_some(),
                    move |_| {
                        keyed(
                            move |r| r.get(app.launch_agent).unwrap_or(false),
                            move |_, installed| {
                                if *installed {
                                    settings_action(app, "Uninstall LaunchAgent", move |w| {
                                        app.launch_agent(w, LaunchAgentAction::Uninstall)
                                    })
                                } else {
                                    settings_action(app, "Enable at login", move |w| {
                                        app.launch_agent(w, LaunchAgentAction::Install)
                                    })
                                }
                            },
                        )
                    },
                )),
        )
}

fn keybindings(app: App) -> El {
    settings_group(
        app,
        "Shortcuts",
        [
            ("Command palette", "⌘K"),
            ("New thread", "⌘N"),
            ("Toggle sidebar", "⌘B"),
            ("Toggle views", "⌥⌘B"),
            ("Focus composer", "⌘L"),
            ("Send message", "Return"),
            ("Stop turn", "⌘."),
            ("Close window", "⌘W"),
            ("Dismiss dialog", "Esc"),
        ]
        .map(|(label, shortcut)| {
            settings_row(
                label,
                text(shortcut)
                    .px(6.0)
                    .py(2.0)
                    .rounded(RadiusToken::Sm)
                    .border(1.0)
                    .border_color(themed_color(app, ColorToken::Border))
                    .text_size(12.0)
                    .text_color(themed_color(app, ColorToken::TextMuted)),
            )
        }),
    )
}

fn appearance(b: &mut BuildCx<'_>, app: App) -> El {
    let contrast = b.binding(
        move |r| f64::from(active(r, app, |spec| spec.palette.contrast)),
        move |w, value: f64| {
            edit_theme(w, app, |spec| {
                spec.palette.contrast = value.round().clamp(0.0, 100.0) as u8
            })
        },
    );
    let opaque = b.binding(
        move |r| active(r, app, |spec| spec.palette.opaque_windows),
        move |w, opaque| edit_theme(w, app, |spec| spec.palette.opaque_windows = opaque),
    );

    let preview = col()
        .gap(8.0)
        .p(12.0)
        .child(text("Theme").text_size(13.0))
        .child(
            row().min_w(0.0).gap(8.0).child(View::fragment(
                [
                    ("System", "appearance-system", AppearanceMode::System),
                    ("Light", "appearance-light", AppearanceMode::Light),
                    ("Dark", "appearance-dark", AppearanceMode::Dark),
                ]
                .map(|(label, id, mode)| appearance_card(app, label, id, mode).into_view()),
            )),
        );
    let colors = row()
        .wrap(FlexWrap::Wrap)
        .gap(10.0)
        .p(12.0)
        .child(theme_color(
            b,
            app,
            "Surface",
            ColorToken::Surface,
            |s| s.palette.surface.clone(),
            |s, value| s.palette.surface = value,
        ))
        .child(theme_color(
            b,
            app,
            "Ink",
            ColorToken::Text,
            |s| s.palette.ink.clone(),
            |s, value| s.palette.ink = value,
        ))
        .child(theme_color(
            b,
            app,
            "Accent",
            ColorToken::Accent,
            |s| s.palette.accent.clone(),
            |s, value| {
                s.palette.accent = value;
                s.palette.accent_source = Some("custom".into());
            },
        ));

    col()
        .gap(18.0)
        .child(settings_group(
            app,
            "Appearance",
            [
                preview,
                settings_row("Preset", preset_picker(b, app)),
                colors,
                settings_row(
                    bind(move |r| {
                        format!(
                            "Contrast · {}",
                            active(r, app, |spec| spec.palette.contrast)
                        )
                    }),
                    contrast_slider(b, app, contrast),
                ),
                settings_row(
                    "Opaque windows",
                    opaque_switch(app, opaque).tooltip("Applies when the window opens"),
                ),
                theme_transfer(b, app).p(12.0),
            ],
        ))
        .child(settings_group(
            app,
            "Typography",
            [
                theme_font(
                    b,
                    app,
                    "UI font",
                    |s| s.fonts.ui.clone(),
                    |s, value| s.fonts.ui = value,
                ),
                theme_font(
                    b,
                    app,
                    "Code font",
                    |s| s.fonts.code.clone(),
                    |s, value| s.fonts.code = value,
                ),
            ],
        ))
}

fn contrast_slider(b: &mut BuildCx<'_>, app: App, value: Binding<f64>) -> El {
    const THUMB: f32 = 14.0;
    let state = SliderState::new(b, value, Range::new(0.0, 100.0, 1.0));
    let track = canvas(move |r, canvas| {
        let travel = (canvas.width() - THUMB).max(0.0);
        let filled = travel * (state.value(r) / 100.0) as f32;
        let x = THUMB / 2.0;
        let y = canvas.height() / 2.0;
        let accent = app.color(r, ColorToken::Accent);
        canvas.fill(
            &Path::rounded_rect(Rect::new(x, y - 2.0, travel, 4.0), 2.0),
            app.color(r, ColorToken::Border),
        );
        canvas.fill(
            &Path::rounded_rect(Rect::new(x, y - 2.0, filled, 4.0), 2.0),
            accent,
        );
        canvas.fill(&Path::circle(point(x + filled, y), THUMB / 2.0), accent);
    })
    .test_id("theme-contrast")
    .label("Contrast")
    .w(200.0)
    .max_w(rel(0.53))
    .h(28.0)
    .when(When::Touch, |style| style.min_h(44.0));
    state.slider_with_thumb(focus_ring(track), THUMB)
}

fn opaque_switch(app: App, value: Binding<bool>) -> El {
    let thumb = el()
        .size(15.0)
        .rounded(Radius::Full)
        .bg(themed_color(app, ColorToken::Surface));
    let track = row()
        .w(32.0)
        .h(20.0)
        .p(2.0)
        .align(AlignItems::Center)
        .rounded(Radius::Full)
        .style_with(move |r, style| {
            if value.get(r) {
                style
                    .bg(app.color(r, ColorToken::Accent))
                    .justify(JustifyContent::End)
            } else {
                style
                    .bg(app.color(r, ColorToken::Border))
                    .justify(JustifyContent::Start)
            }
        })
        .child(thumb)
        .a11y_hidden();
    let control = el()
        .test_id("settings-opaque-windows")
        .label("Opaque windows")
        .align(AlignItems::Center)
        .justify(JustifyContent::Center)
        .when(When::Touch, |style| style.min_w(44.0).min_h(44.0))
        .child(track);
    checkbox::switch(focus_ring(control), value)
}

fn focus_ring(control: El) -> El {
    control
        .rounded(RadiusToken::Md)
        .border(1.0)
        .border_color(Color::TRANSPARENT)
        .when(State::FOCUS_VISIBLE, |style| {
            style.border_color(ColorToken::Focus)
        })
}

fn preset_picker(b: &mut BuildCx<'_>, app: App) -> View {
    let preset = b.binding(
        move |r| {
            active(r, app, |spec| {
                ThemePreset::ALL
                    .into_iter()
                    .find(|preset| preset.spec(spec.variant) == *spec)
                    .map(|preset| preset.label().to_owned())
            })
        },
        move |w, preset| {
            if let Some(preset) = preset.and_then(|name| {
                ThemePreset::ALL
                    .into_iter()
                    .find(|preset| preset.label() == name)
            }) {
                apply_preset(w, app, preset);
            }
        },
    );
    let presets = b.list_from(
        ThemePreset::ALL
            .into_iter()
            .map(|preset| (preset.label().to_owned(), Choice::new(preset.label()))),
    );
    combobox(
        "theme-preset",
        "Theme preset",
        Selection::Single(preset),
        presets.read_only(),
        PickerOptions::default(),
        move |label| {
            style_control(
                app,
                button_part(
                    row()
                        .gap(8.0)
                        .child(text(bind(move |r| {
                            let label = r.get(label);
                            if label.is_empty() {
                                "Custom".into()
                            } else {
                                label
                            }
                        })))
                        .child(
                            icon(icons::CHEVRONS_UP_DOWN.into())
                                .size(12.0)
                                .a11y_hidden(),
                        ),
                    ControlSize::Sm,
                    ButtonVariant::Secondary,
                ),
            )
            .min_w(114.0)
        },
        choice_row,
    )
}

fn appearance_card(app: App, label: &'static str, id: &'static str, mode: AppearanceMode) -> El {
    let chosen = move |r: &mut ReadCx<'_>| r.with(app.theme, |theme| theme.appearance == mode);
    style_control(
        app,
        button_part(
            col()
                .gap(5.0)
                .child(appearance_preview(app, mode))
                .child(text(label).text_size(12.0).select_none().a11y_hidden()),
            ControlSize::Sm,
            ButtonVariant::Secondary,
        ),
    )
    .test_id(id)
    .label(label)
    .selected(chosen)
    .align(AlignItems::Stretch)
    .p(6.0)
    .grow(1.0)
    .basis(0.0)
    .min_w(0.0)
    .border_color(move |r: &mut ReadCx<'_>| {
        let token = if chosen(r) {
            ColorToken::Accent
        } else {
            ColorToken::Border
        };
        app.color(r, token)
    })
    .on_press(move |w| app.set_appearance(w, mode))
}

fn appearance_preview(app: App, mode: AppearanceMode) -> El {
    canvas(move |r, canvas| {
        let size = canvas.size();
        let bounds = Rect::new(0.0, 0.0, size.width, size.height);
        r.with(app.theme, |theme| {
            canvas.clip(bounds, 5.0, |canvas| match mode {
                AppearanceMode::System => {
                    let half = size.width / 2.0;
                    canvas.clip(Rect::new(0.0, 0.0, half, size.height), 0.0, |canvas| {
                        draw_preview(canvas, theme.spec(ThemeVariant::Light));
                    });
                    canvas.clip(Rect::new(half, 0.0, half, size.height), 0.0, |canvas| {
                        draw_preview(canvas, theme.spec(ThemeVariant::Dark));
                    });
                }
                AppearanceMode::Light => draw_preview(canvas, theme.spec(ThemeVariant::Light)),
                AppearanceMode::Dark => draw_preview(canvas, theme.spec(ThemeVariant::Dark)),
            });
        });
    })
    .w(rel(1.0))
    .h(58.0)
    .a11y_hidden()
}

fn draw_preview(canvas: &mut Canvas, spec: &CodexThemeSpec) {
    let size = canvas.size();
    let sidebar = size.width * 0.24;
    let inset = (size.width * 0.07).min(10.0);
    let content = sidebar + inset;
    let composer_width = (size.width - content - inset).max(0.0);
    let composer_y = size.height - 16.0;
    let color = |token| spec.color(token);
    canvas.rect(
        Rect::new(0.0, 0.0, size.width, size.height),
        color(ColorToken::Surface),
    );
    canvas.rect(Rect::new(0.0, 0.0, sidebar, size.height), color(SIDEBAR));
    canvas.rect(
        Rect::new(sidebar, 0.0, 1.0, size.height),
        color(ColorToken::Border),
    );
    for (y, width) in [(8.0, 0.52), (19.0, 0.4), (28.0, 0.48)] {
        canvas.fill(
            &Path::rounded_rect(Rect::new(inset, y, sidebar * width, 5.0), 2.5),
            color(SELECTED),
        );
    }
    let bubble_width = composer_width * 0.27;
    canvas.fill(
        &Path::rounded_rect(
            Rect::new(size.width - inset - bubble_width, 9.0, bubble_width, 6.0),
            3.0,
        ),
        color(SELECTED),
    );
    for (y, width) in [(21.0, 0.58), (30.0, 0.45)] {
        canvas.fill(
            &Path::rounded_rect(Rect::new(content, y, composer_width * width, 3.5), 2.0),
            color(ColorToken::TextMuted),
        );
    }
    canvas.fill(
        &Path::rounded_rect(Rect::new(content, composer_y, composer_width, 10.0), 3.0),
        color(WELL),
    );
    canvas.fill(
        &Path::circle(point(size.width - inset - 5.0, composer_y + 5.0), 2.5),
        color(ColorToken::Accent),
    );
}

fn theme_color(
    b: &mut BuildCx<'_>,
    app: App,
    label: &'static str,
    token: ColorToken,
    get: fn(&CodexThemeSpec) -> String,
    set: fn(&mut CodexThemeSpec, String),
) -> El {
    let draft = theme_draft(b, app, get);
    let binding = b.binding(
        move |r| r.get(draft),
        move |w, value: String| {
            let color = value.trim();
            if hex_rgb(color).is_some() && w.read(|r| active(r, app, get)) != color {
                edit_theme(w, app, |spec| set(spec, color.to_owned()));
            }
            w.set_if_changed(draft, value);
        },
    );
    let restore = move |w: &mut WriteCx<'_>| {
        let value = w.read(|r| active(r, app, get));
        w.set_if_changed(draft, value);
    };
    col()
        .gap(4.0)
        .grow(1.0)
        .basis(120.0)
        .min_w(0.0)
        .child(text(label).text_size(12.0))
        .child(
            row()
                .align(AlignItems::Center)
                .gap(6.0)
                .child(
                    el().size(15.0)
                        .shrink(0.0)
                        .rounded(RadiusToken::Sm)
                        .border(1.0)
                        .border_color(themed_color(app, ColorToken::Border))
                        .bg(move |r: &mut ReadCx<'_>| app.color(r, token))
                        .a11y_hidden(),
                )
                .child(
                    style_control(app, text_field(binding))
                        .label(label)
                        .placeholder("#RRGGBB")
                        .invalid_when(move |r| r.with(draft, |text| hex_rgb(text.trim()).is_none()))
                        .on_submit(restore)
                        .on_blur(restore)
                        .px(6.0)
                        .grow(1.0)
                        .basis(0.0)
                        .min_w(0.0),
                ),
        )
}

fn theme_font(
    b: &mut BuildCx<'_>,
    app: App,
    label: &'static str,
    get: fn(&CodexThemeSpec) -> Option<String>,
    set: fn(&mut CodexThemeSpec, Option<String>),
) -> El {
    let read = move |spec: &CodexThemeSpec| get(spec).unwrap_or_default();
    let draft = theme_draft(b, app, read);
    let save = move |w: &mut WriteCx<'_>| {
        let value = font(w.get(draft).trim().to_owned());
        if w.read(|r| active(r, app, get)) != value {
            edit_theme(w, app, |spec| set(spec, value));
        }
        let saved = w.read(|r| active(r, app, read));
        w.set_if_changed(draft, saved);
    };
    settings_row(
        label,
        style_control(app, text_field(draft.into()))
            .label(label)
            .placeholder("System default")
            .on_submit(save)
            .on_blur(save)
            .w(224.0)
            .max_w(rel(0.6))
            .min_w(0.0),
    )
}

fn theme_draft(
    b: &mut BuildCx<'_>,
    app: App,
    get: impl Fn(&CodexThemeSpec) -> String + 'static,
) -> Signal<String> {
    let initial = b.read(|r| active(r, app, &get));
    let draft = b.signal(initial);
    b.watch(
        move |r| active(r, app, &get),
        move |w, value, _| {
            w.set_if_changed(draft, value.clone());
        },
    );
    draft
}

fn theme_transfer(b: &mut BuildCx<'_>, app: App) -> El {
    let import = b.signal(String::new());
    let status = b.signal(None::<Result<&'static str, String>>);
    col()
        .gap(8.0)
        .child(
            style_control(app, text_area(import.into()))
                .rows(2, 3)
                .label("Import theme")
                .placeholder("codex-theme-v1:{…}")
                .test_id("theme-import-text")
                .on_input(move |w, _| {
                    w.set_if_changed(status, None);
                }),
        )
        .child(
            row()
                .wrap(FlexWrap::Wrap)
                .gap(8.0)
                .child(
                    settings_action(app, "Import theme", move |w| {
                        match parse_codex_theme(&w.get(import)) {
                            Ok(spec) => {
                                w.update(app.theme, |theme| {
                                    theme.appearance = match spec.variant {
                                        ThemeVariant::Light => AppearanceMode::Light,
                                        ThemeVariant::Dark => AppearanceMode::Dark,
                                    };
                                    theme.apply(spec);
                                });
                                w.set(import, String::new());
                                w.set(status, Some(Ok("Theme imported")));
                            }
                            Err(error) => w.set(status, Some(Err(error.to_string()))),
                        }
                    })
                    .disabled(move |r: &mut ReadCx<'_>| {
                        r.with(import, |text| text.trim().is_empty())
                    })
                    .test_id("theme-import"),
                )
                .child(
                    settings_action(app, "Copy theme", move |w| {
                        let text = w.read(|r| active(r, app, export_codex_theme));
                        w.request_service(
                            ServiceRequest::WriteClipboardText { text },
                            move |w, outcome| {
                                let result = match outcome {
                                    ServiceOutcome::ClipboardWritten => Ok("Theme copied"),
                                    ServiceOutcome::Error(error) => Err(error.to_string()),
                                    ServiceOutcome::ClipboardText(_)
                                    | ServiceOutcome::FilePicked(_) => {
                                        Err("The clipboard write did not complete".into())
                                    }
                                };
                                w.set(status, Some(result));
                            },
                        );
                    })
                    .test_id("theme-copy"),
                ),
        )
        .child(show(
            move |r| r.with(status, Option::is_some),
            move |_| {
                text(bind(move |r| {
                    r.get(status).map_or_else(String::new, |result| {
                        result.map(str::to_owned).unwrap_or_else(|error| error)
                    })
                }))
                .live(Live::Polite)
                .text_size(12.0)
                .text_color(move |r: &mut ReadCx<'_>| {
                    let invalid =
                        r.with(status, |state| state.as_ref().is_some_and(Result::is_err));
                    app.color(
                        r,
                        if invalid {
                            ColorToken::Danger
                        } else {
                            ColorToken::TextMuted
                        },
                    )
                })
            },
        ))
}

fn font(value: String) -> Option<String> {
    (!value.is_empty()).then_some(value)
}

fn active<T>(r: &mut ReadCx<'_>, app: App, get: impl FnOnce(&CodexThemeSpec) -> T) -> T {
    let system = r.get(app.system);
    r.with(app.theme, |theme| get(theme.active(system)))
}

fn edit_theme(w: &mut WriteCx<'_>, app: App, edit: impl FnOnce(&mut CodexThemeSpec)) {
    let system = w.get(app.system);
    w.update(app.theme, |theme| {
        let mut spec = theme.active(system).clone();
        edit(&mut spec);
        theme.apply(spec);
    });
}

pub(crate) fn apply_preset(w: &mut WriteCx<'_>, app: App, preset: ThemePreset) {
    edit_theme(w, app, |spec| *spec = preset.spec(spec.variant));
}

fn credentials(b: &mut BuildCx<'_>, app: App) -> El {
    let model = b.binding(
        move |r| r.get(app.model),
        move |w, model| w.set(app.model, model),
    );
    let name = b.signal(String::new());
    let secret = b.signal(String::new());
    let names = b.derive_list(move |r| {
        r.get(app.data.catalog)
            .secret_names
            .iter()
            .map(|name| (name.clone(), name.clone()))
            .collect()
    });
    col()
        .gap(8.0)
        .child(
            style_control(app, text_field(model))
                .label("Model identifier")
                .placeholder("provider/model"),
        )
        .child(each(names, move |_, _, row| {
            text(bind(move |r| row.read(r).unwrap_or_default()))
                .text_color(themed_color(app, ColorToken::TextMuted))
        }))
        .child(
            style_control(app, text_field(name.into()))
                .label("Vault key")
                .placeholder("Secret name"),
        )
        .child(
            style_control(app, text_field(secret.into()))
                .label("Secret value")
                .placeholder("Secret value")
                .secure(true),
        )
        .child(settings_action(app, "Save credential", move |w| {
            let name = w.get(name).trim().to_owned();
            let value = w.get(secret);
            if name.is_empty() || value.is_empty() {
                return;
            }
            w.set(secret, String::new());
            let runtime = app.runtime(w);
            app.run(
                w,
                "Save credential",
                async move { runtime.set_secret(&name, value).await },
                |_, ()| {},
            );
        }))
}

pub(crate) fn workspace_picker(b: &mut BuildCx<'_>, app: App) -> View {
    let choice = b.binding(
        move |r| Some(r.get(app.workspace).unwrap_or_default()),
        move |w, id: Option<String>| w.set(app.workspace, id.filter(|id| !id.is_empty())),
    );
    let options = b.derive_list(move |r| {
        let mut choices = vec![(String::new(), Choice::new("No workspace"))];
        choices.extend(
            r.get(app.data.catalog)
                .workspaces
                .values()
                .map(|workspace| {
                    (
                        workspace.id.clone(),
                        Choice::new(&workspace.name).description(&workspace.root_path),
                    )
                }),
        );
        choices
    });
    combobox(
        "workspace-picker",
        "Workspace",
        Selection::Single(choice),
        options,
        PickerOptions::default(),
        |label| button("Workspace", ControlSize::Md, ButtonVariant::Secondary).label(label),
        choice_row,
    )
}

fn workspaces(b: &mut BuildCx<'_>, app: App) -> El {
    let path = b.signal(String::new());
    let direct = b.signal(String::new());
    let relays = b.signal(String::new());
    let list = b.derive_list(move |r| {
        r.get(app.data.catalog)
            .workspaces
            .values()
            .map(|workspace| (workspace.id.clone(), workspace.clone()))
            .collect()
    });
    col()
        .gap(8.0)
        .child(each(list, move |_, _, entry| {
            text(bind(move |r| {
                entry.with(r, |value| {
                    value
                        .map(|w| format!("{}  ·  {}", w.name, w.root_path))
                        .unwrap_or_default()
                })
            }))
            .text_color(themed_color(app, ColorToken::TextMuted))
        }))
        .child(
            style_control(app, text_field(path.into()))
                .label("Workspace directory")
                .placeholder("/path/to/project"),
        )
        .child(settings_action(app, "Register workspace", move |w| {
            let path = PathBuf::from(w.get(path).trim());
            if !path.is_absolute() {
                app.report(w, "Enter an absolute workspace path");
                return;
            }
            let runtime = app.runtime(w);
            app.run(
                w,
                "Register workspace",
                async move { runtime.register_workspace(path).await },
                |_, _| {},
            );
        }))
        .child(workspace_picker(b, app))
        .child(show(
            move |r| {
                let Some(id) = r.get(app.workspace) else {
                    return false;
                };
                let local = app.local_device(r);
                r.with(app.data.catalog, |catalog| {
                    catalog
                        .workspaces
                        .get(&id)
                        .is_some_and(|spec| spec.host_device_id != local)
                })
            },
            move |_| {
                col()
                    .gap(8.0)
                    .child(
                        style_control(app, text_area(direct.into()))
                            .rows(1, 3)
                            .label("Direct addresses")
                            .placeholder("Direct socket addresses, one per line"),
                    )
                    .child(
                        style_control(app, text_area(relays.into()))
                            .rows(1, 3)
                            .label("Relay URLs")
                            .placeholder("Relay URLs, one per line"),
                    )
                    .child(settings_action(app, "Save remote workspace", move |w| {
                        let Some(workspace) = w.get(app.workspace) else {
                            return;
                        };
                        let direct = w.get(direct);
                        let direct_addrs = match direct
                            .lines()
                            .map(str::trim)
                            .filter(|line| !line.is_empty())
                            .map(str::parse)
                            .collect::<Result<Vec<_>, _>>()
                        {
                            Ok(addresses) => addresses,
                            Err(_) => {
                                app.report(w, "Enter valid direct socket addresses");
                                return;
                            }
                        };
                        let relays = w
                            .get(relays)
                            .lines()
                            .map(str::trim)
                            .filter(|line| !line.is_empty())
                            .map(str::to_owned)
                            .collect();
                        let config = PeerTunnelConfig {
                            direct_addrs,
                            relays,
                        };
                        let runtime = app.runtime(w);
                        app.run(
                            w,
                            "Configure remote workspace",
                            async move { runtime.set_remote_workspace(&workspace, config).await },
                            |_, ()| {},
                        );
                    }))
            },
        ))
}

fn devices(b: &mut BuildCx<'_>, app: App) -> El {
    let devices = b.derive_list(move |r| {
        r.get(app.data.catalog)
            .devices
            .iter()
            .map(|(id, device)| (id.clone(), device.clone()))
            .collect()
    });
    let request = b.signal(String::new());
    let grant = b.signal(None::<String>);
    col()
        .gap(8.0)
        .child(each(devices, move |b, _, entry| {
            let device = b.memo(move |r| entry.read(r));
            row_view(
                app,
                bind(move |r| {
                    r.get(device)
                        .map(|device| format!("{}  ·  {}", device.name, device.os))
                        .unwrap_or_default()
                }),
            )
            .child(show(
                move |r| {
                    r.get(device)
                        .is_some_and(|device| device.id != app.local_device(r))
                },
                move |_| {
                    row()
                        .gap(4.0)
                        .child(settings_action(app, "Sync", move |w| {
                            if let Some(device) = w.get(device) {
                                let runtime = app.runtime(w);
                                app.run(
                                    w,
                                    "Sync peer",
                                    async move {
                                        runtime
                                            .sync_peer(device.id, PeerTunnelConfig::default())
                                            .await
                                    },
                                    |_, ()| {},
                                );
                            }
                        }))
                        .child(settings_action(app, "Revoke", move |w| {
                            let Some(device) = w.get(device) else {
                                return;
                            };
                            w.ask(
                                Ask::Prompt {
                                    level: PromptLevel::Warning,
                                    message: format!("Revoke {}?", device.name),
                                    detail: None,
                                    answers: vec!["Revoke".into(), "Cancel".into()],
                                },
                                move |w, answer| {
                                    if matches!(answer, Answer::Prompt(Some(0))) {
                                        let runtime = app.runtime(w);
                                        app.run(
                                            w,
                                            "Revoke device",
                                            async move { runtime.revoke_device(device.id).await },
                                            |_, ()| {},
                                        );
                                    }
                                },
                            );
                        }))
                },
            ))
        }))
        .child(
            style_control(app, text_area(request.into()))
                .rows(2, 3)
                .label("Device enrollment request")
                .placeholder("Paste a device enrollment request"),
        )
        .child(settings_action(app, "Add device", move |w| {
            let request = match serde_json::from_str(&w.get(request)) {
                Ok(request) => request,
                Err(_) => {
                    app.report(w, "Enter a valid device enrollment request");
                    return;
                }
            };
            let runtime = app.runtime(w);
            app.run(
                w,
                "Add device",
                async move { runtime.add_device(request).await },
                move |w, value| w.set(grant, serde_json::to_string(&value).ok()),
            );
        }))
        .child(show(
            move |r| r.get(grant).is_some(),
            move |_| {
                settings_action(app, "Copy device grant", move |w| {
                    if let Some(text) = w.get(grant) {
                        w.request_service(ServiceRequest::WriteClipboardText { text }, |_, _| {});
                    }
                })
            },
        ))
}

pub(crate) fn automations(b: &mut BuildCx<'_>, app: App) -> El {
    let minutes = b.signal(String::new());
    let reason = b.signal(String::new());
    let watches = b.derive_list(move |r| {
        r.keys(app.data.threads)
            .into_iter()
            .flat_map(|id| {
                app.data.thread(r, &id).into_iter().flat_map(move |thread| {
                    thread
                        .active_watches
                        .values()
                        .map(|watch| {
                            let trigger = match watch.trigger {
                                WatchTrigger::Timer { .. } => "Timer",
                                WatchTrigger::External { .. } => "Watch",
                            };
                            (
                                format!("{id}/{}", watch.id),
                                (
                                    id.clone(),
                                    watch.id.clone(),
                                    format!("{} · {trigger}", watch.reason),
                                ),
                            )
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect()
    });
    page(app, "Automations", "automations")
        .child(show(
            move |r| r.len(watches) == 0,
            move |_| text("No watches or alarms are active").text_color(ColorToken::TextMuted),
        ))
        .child(each(watches, move |b, _, entry| {
            let watch = b.memo(move |r| entry.read(r));
            row_view(
                app,
                bind(move |r| {
                    r.get(watch)
                        .map(|(_, _, reason)| reason)
                        .unwrap_or_default()
                }),
            )
            .child(action("Open thread", move |w| {
                if let Some((id, _, _)) = w.get(watch) {
                    app.select(w, &id);
                }
            }))
            .child(action("Run now", move |w| {
                if let Some((thread, id, _)) = w.get(watch) {
                    let runtime = app.runtime(w);
                    app.run(
                        w,
                        "Trigger watch",
                        async move {
                            runtime
                                .control_watch(&thread, WatchControl::Trigger(id))
                                .await
                        },
                        |_, _| {},
                    );
                }
            }))
            .child(action("Cancel", move |w| {
                if let Some((thread, id, _)) = w.get(watch) {
                    let runtime = app.runtime(w);
                    app.run(
                        w,
                        "Cancel watch",
                        async move {
                            runtime
                                .control_watch(
                                    &thread,
                                    WatchControl::Update(WatchDirective::Cancel(id)),
                                )
                                .await
                        },
                        |_, _| {},
                    );
                }
            }))
        }))
        .child(show(
            move |r| r.get(app.current).is_some(),
            move |_| {
                group(
                    "Schedule a timer for this thread",
                    col()
                        .gap(8.0)
                        .child(
                            text_field(minutes.into())
                                .label("Delay in minutes")
                                .placeholder("Minutes"),
                        )
                        .child(
                            text_field(reason.into())
                                .label("Timer instructions")
                                .placeholder("What should the thread do?"),
                        )
                        .child(action("Schedule timer", move |w| {
                            let Some(thread) = w.get(app.current) else {
                                return;
                            };
                            let Some(seconds) = w
                                .get(minutes)
                                .trim()
                                .parse::<u64>()
                                .ok()
                                .and_then(|value| value.checked_mul(60))
                                .filter(|value| *value > 0)
                            else {
                                app.report(w, "Enter a positive delay in minutes");
                                return;
                            };
                            let reason = w.get(reason);
                            let runtime = app.runtime(w);
                            app.run(
                                w,
                                "Schedule timer",
                                async move {
                                    runtime
                                        .schedule_watch(
                                            &thread,
                                            Duration::from_secs(seconds),
                                            reason,
                                        )
                                        .await
                                },
                                |_, _| {},
                            );
                        })),
                )
            },
        ))
}

pub(crate) fn integrations(b: &mut BuildCx<'_>, app: App) -> El {
    let list = b.derive_list(move |r| {
        r.get(app.data.catalog)
            .mcp_servers
            .iter()
            .map(|(name, endpoint)| (name.clone(), (name.clone(), endpoint.clone())))
            .collect()
    });
    let name = b.signal(String::new());
    let endpoint = b.signal(String::new());
    let args = b.signal(String::new());
    let bearer = b.signal(String::new());
    let tools = b.signal(BTreeMap::<String, Vec<String>>::new());
    page(app, "Skills & MCP", "integrations")
        .child(group("Skills", skills(b, app)))
        .child(group(
            "MCP servers",
            col()
                .gap(8.0)
                .child(each(list, move |_, id, row| {
                    let id = id.clone();
                    let server = id.clone();
                    let list_id = id.clone();
                    col()
                        .gap(6.0)
                        .child(
                            row_view(
                                app,
                                bind(move |r| {
                                    row.with(r, |value| {
                                        value
                                            .map(|(name, endpoint)| {
                                                format!("{name}  ·  {endpoint}")
                                            })
                                            .unwrap_or_default()
                                    })
                                }),
                            )
                            .child(action("List tools", move |w| {
                                let runtime = app.runtime(w);
                                let server = server.clone();
                                let id = server.clone();
                                app.run(
                                    w,
                                    "List MCP tools",
                                    async move { runtime.mcp_tool_names(&server).await },
                                    move |w, names| {
                                        w.update(tools, |tools| {
                                            tools.insert(id, names);
                                        });
                                    },
                                );
                            }))
                            .child(action("Remove", move |w| {
                                let id = id.clone();
                                let runtime = app.runtime(w);
                                app.run(
                                    w,
                                    "Remove MCP server",
                                    async move { runtime.remove_mcp(&id).await },
                                    |_, ()| {},
                                );
                            })),
                        )
                        .child(
                            text(bind(move |r| {
                                r.with(tools, |tools| {
                                    tools
                                        .get(&list_id)
                                        .map(|names| {
                                            if names.is_empty() {
                                                "No tools published".into()
                                            } else {
                                                names.join(" · ")
                                            }
                                        })
                                        .unwrap_or_default()
                                })
                            }))
                            .text_color(ColorToken::TextMuted),
                        )
                }))
                .child(
                    text_field(name.into())
                        .label("Server name")
                        .placeholder("Server name"),
                )
                .child(
                    text_field(endpoint.into())
                        .label("Program or endpoint")
                        .placeholder("/path/to/program or https://endpoint"),
                )
                .child(
                    text_area(args.into())
                        .rows(2, 3)
                        .label("Stdio arguments")
                        .placeholder("Stdio arguments, one per line"),
                )
                .child(
                    text_field(bearer.into())
                        .label("Bearer secret name")
                        .placeholder("Vault key for optional HTTP credential"),
                )
                .child(action("Add MCP server", move |w| {
                    let name = w.get(name).trim().to_owned();
                    let endpoint = w.get(endpoint).trim().to_owned();
                    let transport =
                        if endpoint.starts_with("http://") || endpoint.starts_with("https://") {
                            let bearer = w.get(bearer).trim().to_owned();
                            McpTransport::Http {
                                endpoint,
                                bearer_secret: (!bearer.is_empty()).then_some(bearer),
                            }
                        } else {
                            McpTransport::Stdio {
                                program: endpoint,
                                args: w.get(args).lines().map(str::to_owned).collect(),
                                env: BTreeMap::new(),
                            }
                        };
                    let runtime = app.runtime(w);
                    app.run(
                        w,
                        "Add MCP server",
                        async move { runtime.set_mcp(&name, &McpConfig { transport }).await },
                        |_, ()| {},
                    );
                })),
        ))
}

fn skills(b: &mut BuildCx<'_>, app: App) -> El {
    let saved = b.signal(Vec::<octoii_core::memory::MemoryEntry>::new());
    let title = b.signal(String::new());
    let instructions = b.signal(String::new());
    b.spawn("Load skills", move |task| async move {
        let Some(runtime) = task.write(|w| app.runtime(w)) else {
            return;
        };
        if let Ok(skills) = runtime.skills().await {
            task.write(|w| w.set(saved, skills));
        }
    });
    let list = b.derive_list(move |r| {
        r.with(saved, |entries| {
            entries
                .iter()
                .map(|entry| (entry.id.clone(), entry.title.clone()))
                .collect()
        })
    });
    col()
        .gap(8.0)
        .child(each(list, move |_, _, entry| {
            text(bind(move |r| entry.read(r).unwrap_or_default()))
        }))
        .child(
            text_field(title.into())
                .label("Skill name")
                .placeholder("Skill name"),
        )
        .child(
            text_area(instructions.into())
                .rows(2, 5)
                .label("Skill instructions")
                .placeholder("Reusable instructions"),
        )
        .child(action("Save skill", move |w| {
            let name = w.get(title);
            let body = w.get(instructions);
            let runtime = app.runtime(w);
            app.run(
                w,
                "Save skill",
                async move {
                    runtime.save_skill(name, body).await?;
                    runtime.skills().await
                },
                move |w, skills| {
                    w.set(saved, skills);
                    w.set(title, String::new());
                    w.set(instructions, String::new());
                },
            );
        }))
}

fn page(app: App, title: &'static str, id: &'static str) -> El {
    col()
        .test_id(id)
        .grow(1.0)
        .min_h(0.0)
        .overflow_y(Overflow::Scroll)
        .gap(24.0)
        .p(20.0)
        .child(
            row()
                .align(AlignItems::Center)
                .gap(12.0)
                .child(action("Back", move |w| app.navigate(w, Section::Thread)))
                .child(text(title).text_size(19.0).text_weight(600)),
        )
}

fn group(title: &'static str, body: El) -> El {
    col()
        .gap(10.0)
        .max_w(640.0)
        .min_w(0.0)
        .child(text(title).text_size(15.0).text_weight(600))
        .child(body)
}

fn row_view(app: App, text_value: impl IntoText) -> El {
    row().gap(8.0).align(AlignItems::Center).min_w(0.0).child(
        text(text_value)
            .grow(1.0)
            .min_w(0.0)
            .style_with(move |r, p| p.text_color(app.color(r, ColorToken::TextMuted))),
    )
}

fn action(label: &'static str, click: impl Fn(&mut WriteCx<'_>) + 'static) -> El {
    button(label, ControlSize::Sm, ButtonVariant::Secondary).on_press(click)
}
