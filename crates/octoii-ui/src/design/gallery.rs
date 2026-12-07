//! Independent, in-memory fixtures for the Component Gallery.

use octara::prelude::*;
use octara_kit::icons as glyph;

use super::{
    composer::{
        AttachmentKind, ComposerAction, ComposerAttachment, ComposerOptions, floating_composer,
    },
    controls::{
        ActionTone, Segment, action_button, frameless_search, icon_action, inline_stepper, keycap,
        segmented_pill, toggle_switch,
    },
    icons::{IconState, icon},
    navigation::{
        DaemonStatus, DeckLayout, DeckStatus, ThemeSwatch, VisualPreview, daemon_status_card,
        pill_row, session_capsule, settings_nav_row, theme_swatch_card, visual_option_card,
    },
    overlays::{
        ActivityItem, ActivityStatus, PaletteAction, PaletteItem, activity_popover_view,
        command_palette_view, device_setup_card,
    },
    stream::{
        centered_reading_axis, directive_card, frameless_inline_diff, security_surface_card,
        thinking_disclosure, tool_row, user_bubble,
    },
    surfaces::{GapAxis, PaneFrame, grouped_card, grouped_row, hover_gap_handle, pane_frame},
    theme::{ColorScheme, DesignTheme, InterfaceStyle},
    tokens::{SETTINGS_SIDEBAR_WIDTH, SIDEBAR_WIDTH, TOOLBAR_HEIGHT},
};
use crate::directives::{Directive, Metric};

pub const WIDTH: i32 = 1360;
pub const HEIGHT: i32 = 896;

#[derive(Clone, Copy)]
pub enum Screen {
    Foundations,
    ShellAndOverlays,
    SettingsCards,
    AgentStreamAndComposer,
}

impl Screen {
    const ALL: [Self; 4] = [
        Self::Foundations,
        Self::ShellAndOverlays,
        Self::SettingsCards,
        Self::AgentStreamAndComposer,
    ];

    const fn title(self) -> &'static str {
        match self {
            Self::Foundations => "Foundations",
            Self::ShellAndOverlays => "Workspace",
            Self::SettingsCards => "Settings",
            Self::AgentStreamAndComposer => "Agent stream",
        }
    }
}

pub fn app(screen: Screen, scheme: ColorScheme) -> AppDefinition {
    AppDefinition::new().window(window(screen, scheme))
}

/// Entry registered with the Octara inspector and audit runner.
pub fn startup() -> AppDefinition {
    let mut app = AppDefinition::new();
    for screen in Screen::ALL {
        for scheme in [ColorScheme::Dark, ColorScheme::Light] {
            app = app.window(window(screen, scheme));
        }
    }
    app
}

fn window(screen: Screen, scheme: ColorScheme) -> WindowDefinition {
    let theme = DesignTheme::new(scheme, InterfaceStyle::Glass);
    let scheme_name = if theme.is_dark() { "Dark" } else { "Light" };
    WindowDefinition::new(
        WindowOptions {
            titlebar: TitlebarStyle::HiddenInset {
                traffic_light_offset: None,
            },
            viewport: WindowViewport {
                size: Size::new(WIDTH as f32, HEIGHT as f32),
                ..WindowViewport::default()
            },
            presentation: WindowPresentation {
                title: format!("Component Gallery · {} · {scheme_name}", screen.title()).into(),
                theme: theme.octara_theme(),
                material: theme.window_material(),
                ..WindowPresentation::default()
            },
            ..WindowOptions::default()
        },
        move |b| gallery(b, screen, theme),
    )
}

#[ui]
fn gallery(b: &mut BuildCx<'_>, screen: Screen, theme: DesignTheme) -> El {
    let board = match screen {
        Screen::Foundations => foundations(b, theme),
        Screen::ShellAndOverlays => workspace(b, theme),
        Screen::SettingsCards => settings(b, theme),
        Screen::AgentStreamAndComposer => agent_stream(b, theme),
    };
    theme.pack().apply(
        vstack()
            .test_id("component-gallery")
            .fill()
            .foreground(ColorToken::Label)
            .background(ColorToken::Canvas)
            .scroll(Axis::Vertical)
            .scroll_policy(crate::design::tokens::CLAMPED_SCROLL_Y)
            .child(
                hstack()
                    .fill_width()
                    .height(HEIGHT)
                    .fixed()
                    .scroll(Axis::Horizontal)
                    .scroll_policy(crate::design::tokens::CLAMPED_SCROLL_X)
                    .child(board.width(WIDTH).height(HEIGHT).fixed()),
            ),
        theme.scheme,
    )
}

#[ui]
fn heading(id: &str, title: &str, font: Font) -> El {
    text(title.to_owned())
        .test_id(id.to_owned())
        .semantic_role(SemanticRole::Heading)
        .font(font)
        .font_weight(Weight::Semibold)
}

#[ui]
fn section(id: &str, title: &str, body: El) -> El {
    vstack()
        .test_id(id.to_owned())
        .spacing(16)
        .padding(24)
        .shape(Shape::Concentric)
        .corner_radius(crate::design::tokens::PANE_RADIUS)
        .background(ColorToken::Surface)
        .child((heading(&format!("{id}-heading"), title, Font::Title3), body))
}

#[ui]
fn foundations(b: &mut BuildCx<'_>, theme: DesignTheme) -> El {
    let enabled = b.signal(true);
    let disabled = b.signal(false);
    let position = b.signal(0);
    let density = b.signal(0);
    let step = b.signal(14);
    let filter = b.signal(String::new());
    let message = b.signal("Ready");
    let p = theme.palette();
    let surfaces = [
        ("L0", "Window backdrop", p.l0),
        ("L1", "Pane", p.l1),
        ("L2", "Inset", p.l2),
        ("Hover", "Pointer over", p.hover),
        ("Selected", "Current item", p.selected),
        ("Pressed", "Pointer down", p.pressed),
    ];
    let icons = [
        ("Workspace", glyph::SIDEBAR_SIMPLE),
        ("Session", glyph::STACK),
        ("Agent", glyph::CHAT_CIRCLE_TEXT),
        ("Terminal", glyph::TERMINAL_WINDOW),
        ("Browser", glyph::BROWSER),
        ("Diff", glyph::GIT_DIFF),
        ("Approval", glyph::SHIELD_CHECK),
        ("Activity", glyph::BELL),
        ("Shortcuts", glyph::KEYBOARD),
        ("Settings", glyph::GEAR),
        ("Hosts", glyph::GLOBE),
        ("Filter", glyph::FUNNEL_SIMPLE),
    ];
    let samples = surfaces.chunks(3).enumerate().map(|(row, samples)| {
        hstack()
            .spacing(12)
            .children(
                samples
                    .iter()
                    .enumerate()
                    .map(move |(column, (code, label, color))| {
                        let chip = vstack()
                            .height(54)
                            .shape(Shape::Concentric)
                            .corner_radius(12);
                        let chip = if *code == "L1" {
                            chip.background(ColorToken::Canvas)
                                .padding(Edges::xy(32, 8))
                                .child(
                                    vstack()
                                        .fill()
                                        .shape(Shape::Concentric)
                                        .corner_radius(8)
                                        .background(*color),
                                )
                        } else {
                            chip.background(*color)
                        };
                        vstack()
                            .test_id(format!("surface-{row}-{column}"))
                            .width(176)
                            .spacing(8)
                            .child(chip.decorative())
                            .child(text(*code).font_weight(Weight::Semibold))
                            .child(
                                text(*label)
                                    .font(Font::Caption)
                                    .foreground(ColorToken::LabelSecondary),
                            )
                    }),
            )
    });
    let icon_rows = icons.chunks(4).enumerate().map(|(row, glyphs)| {
        hstack().spacing(14).children(glyphs.iter().enumerate().map(
            move |(column, (name, glyph))| {
                let id = format!("icon-sample-{row}-{column}");
                vstack()
                    .test_id(id.clone())
                    .width(128)
                    .height(70)
                    .align(Align::Center)
                    .distribute(Distribute::Center)
                    .spacing(8)
                    .shape(Shape::Concentric)
                    .corner_radius(12)
                    .background(ColorToken::Elevated)
                    .child(hstack().spacing(14).child((
                        icon(&format!("{id}-regular"), *glyph, IconState::Idle, 20),
                        icon(&format!("{id}-fill"), *glyph, IconState::Active, 20),
                    )))
                    .child(
                        text(*name)
                            .font(Font::Caption)
                            .foreground(ColorToken::LabelSecondary),
                    )
            },
        ))
    });
    let actions = hstack().spacing(8).align(Align::Center).child((
        action_button("foundation-apply", "Apply", ActionTone::Primary, move |w| {
            w.set(message, "Applied")
        }),
        action_button("foundation-reset", "Reset", ActionTone::Subtle, move |w| {
            w.set(step, 14);
            w.set(message, "Reset");
        }),
        action_button(
            "foundation-remove",
            "Clear filter",
            ActionTone::Danger,
            move |w| w.set(filter, String::new()),
        ),
        icon_action(
            "foundation-details",
            "Show details",
            glyph::EYE,
            false,
            move |w| w.set(message, "Details shown"),
        ),
    ));
    let controls = vstack()
        .spacing(14)
        .child(grouped_row("foundation-actions", "Actions", None, actions))
        .child(grouped_row(
            "foundation-enabled",
            "Live updates",
            None,
            toggle_switch("foundation-on", "Live updates", enabled.into()),
        ))
        .child(grouped_row(
            "foundation-disabled",
            "Quiet mode",
            None,
            toggle_switch("foundation-off", "Quiet mode", disabled.into()),
        ))
        .child(grouped_row(
            "foundation-placement",
            "Session navigation",
            None,
            segmented_pill(
                b,
                "foundation-position",
                "Session navigation",
                position.into(),
                &[
                    Segment {
                        label: "Left",
                        icon: Some(glyph::SIDEBAR_SIMPLE),
                    },
                    Segment {
                        label: "Above",
                        icon: Some(glyph::LAYOUT),
                    },
                ],
            ),
        ))
        .child(grouped_row(
            "foundation-density",
            "Density",
            None,
            segmented_pill(
                b,
                "foundation-density-pick",
                "Density",
                density.into(),
                &[
                    Segment {
                        label: "Comfortable",
                        icon: Some(glyph::LAYOUT),
                    },
                    Segment {
                        label: "Compact",
                        icon: Some(glyph::ROWS),
                    },
                ],
            ),
        ))
        .child(grouped_row(
            "foundation-step",
            "Editor text size",
            None,
            inline_stepper(
                "foundation-stepper",
                "Editor text size",
                step.into(),
                10..=24,
            ),
        ))
        .child(
            frameless_search(
                b,
                "foundation-search",
                "Filter examples",
                "Filter examples",
                filter.into(),
            )
            .fill_width(),
        )
        .child(
            hstack().spacing(8).align(Align::Center).child((
                keycap("foundation-command-key", "⌘ K"),
                keycap("foundation-palette-key", "⇧ ⌘ P"),
                keycap("foundation-confirm-key", "⌘ ↩"),
                keycap("foundation-escape-key", "Esc"),
                text(move |r: &mut ReadCx<'_>| r.get(message))
                    .font(Font::Caption)
                    .foreground(ColorToken::LabelSecondary),
            )),
        );
    vstack()
        .test_id("foundations-screen")
        .padding(Edges::from(
            [56, 48, 32, 48].map(|value| Some(Length::from(value))),
        ))
        .spacing(22)
        .child(heading("foundations-heading", "Foundations", Font::Title1))
        .child(hstack().spacing(20).align(Align::Start).child((
            vstack().width(624).spacing(16).child((
                section(
                    "foundation-materials",
                    "Surface hierarchy",
                    vstack().spacing(12).children(samples),
                ),
                section(
                    "foundation-icons",
                    "Phosphor · Regular and Fill",
                    vstack().spacing(10).children(icon_rows),
                ),
            )),
            section("foundation-controls", "Controls", controls).expand(),
        )))
}

#[ui]
fn workspace(b: &mut BuildCx<'_>, theme: DesignTheme) -> El {
    let palette_open = b.signal(true);
    let activity_open = b.signal(true);
    let selected = b.signal(0);
    let status = b.signal("Review event routing");
    let sidebar_visible = b.signal(true);
    let split = b.signal(720.0_f32);
    let sessions = [
        (
            "Event routing",
            DeckLayout::SideBySide,
            Some(DeckStatus::Working),
        ),
        (
            "Index migration",
            DeckLayout::Stacked,
            Some(DeckStatus::Blocked),
        ),
        ("Release notes", DeckLayout::Single, None),
        (
            "Fixture cleanup",
            DeckLayout::Three,
            Some(DeckStatus::Error),
        ),
        ("API review", DeckLayout::Single, Some(DeckStatus::Done)),
    ];
    let sidebar =
        vstack()
            .test_id("workspace-sidebar")
            .width(SIDEBAR_WIDTH)
            .fixed()
            .fill_height()
            .padding(Edges::from(
                [6, 8, 8, 8].map(|value| Some(Length::from(value))),
            ))
            .spacing(12)
            .visible_when(move |r: &mut ReadCx<'_>| r.get(sidebar_visible))
            .child(
                hstack()
                    .height(TOOLBAR_HEIGHT)
                    .align(Align::Center)
                    .distribute(Distribute::End)
                    .spacing(2)
                    .child((
                        icon_action(
                            "workspace-activity",
                            "Activity",
                            glyph::BELL,
                            move |r: &mut ReadCx<'_>| r.get(activity_open),
                            move |w| {
                                let open = w.get(activity_open);
                                w.set(activity_open, !open);
                            },
                        ),
                        icon_action(
                            "workspace-palette",
                            "Commands",
                            glyph::COMMAND,
                            move |r: &mut ReadCx<'_>| r.get(palette_open),
                            move |w| {
                                let open = w.get(palette_open);
                                w.set(palette_open, !open);
                            },
                        ),
                        icon_action(
                            "workspace-new",
                            "New session",
                            glyph::PLUS,
                            false,
                            move |w| w.set(status, "New session"),
                        ),
                    )),
            )
            .child(
                vstack()
                    .spacing(4)
                    .child(
                        text("Sessions")
                            .font(Font::Subheadline)
                            .font_weight(Weight::Semibold)
                            .foreground(ColorToken::LabelSecondary)
                            .padding(Edges::left(16)),
                    )
                    .children(sessions.into_iter().enumerate().map(
                        |(index, (label, layout, dot))| {
                            pill_row(
                                &format!("workspace-session-{index}"),
                                label,
                                layout,
                                dot,
                                None,
                                move |r: &mut ReadCx<'_>| r.get(selected) == index,
                                move |w| {
                                    w.set(selected, index);
                                    w.set(status, label);
                                },
                            )
                        },
                    )),
            )
            .child(vstack().expand())
            .child(hstack().spacing(4).padding(Edges::left(12)).child((
                icon_action("workspace-hosts", "Hosts", glyph::GLOBE, false, move |w| {
                    w.set(status, "Connected hosts")
                }),
                icon_action(
                    "workspace-filter",
                    "Filter sessions",
                    glyph::FUNNEL_SIMPLE,
                    false,
                    move |w| w.set(palette_open, true),
                ),
                icon_action(
                    "workspace-settings",
                    "Settings",
                    glyph::GEAR,
                    false,
                    move |w| w.set(status, "Settings"),
                ),
            )));
    let mut focused = PaneFrame::new("Agent", glyph::CHAT_CIRCLE_TEXT);
    focused.focused = true;
    let agent = pane_frame(
        b,
        "workspace-agent-pane",
        theme,
        focused,
        vstack()
            .fill()
            .padding(24)
            .spacing(12)
            .child(session_capsule(
                "workspace-session-capsule",
                "Event routing",
                DeckLayout::SideBySide,
                Some(DeckStatus::Working),
                true,
                move |w| w.set(status, "Event routing"),
            ))
            .child(text(move |r: &mut ReadCx<'_>| r.get(status)).font(Font::Title2))
            .child(
                text("Check the reconnect path before starting the integration run.")
                    .foreground(ColorToken::LabelSecondary),
            ),
        move |w, _| w.set(status, "Pane layout updated"),
    )
    .style_with(move |r, p| p.width(r.get(split)))
    .fixed();
    let terminal = pane_frame(
        b,
        "workspace-terminal-pane",
        theme,
        PaneFrame::new("Terminal", glyph::TERMINAL_WINDOW),
        vstack()
            .fill()
            .spacing(8)
            .padding(24)
            .padding(Edges::top(398))
            .child(
                text("fixtures  /  event-routing")
                    .monospaced()
                    .foreground(ColorToken::LabelSecondary),
            )
            .child(
                text("✓  Replay fixture ready")
                    .monospaced()
                    .foreground(ColorToken::Success),
            )
            .child(text("$").monospaced()),
        move |w, _| w.set(status, "Terminal layout updated"),
    )
    .expand();
    let palette = command_palette_view(
        b,
        theme,
        [
            ("Open session", &["⌘", "O"][..], true),
            ("New review session", &["⌘", "N"], false),
            ("Show connected hosts", &["⌘", "3"], false),
            ("Switch session navigation", &["⌃", "⌘", "S"], false),
            ("Search memory", &["⇧", "⌘", "M"], true),
        ]
        .into_iter()
        .map(|(title, keys, submenu)| PaletteItem {
            title: title.into(),
            keys: keys.iter().map(|key| (*key).into()).collect(),
            submenu,
        })
        .collect(),
        move |w, action| {
            match action {
                PaletteAction::Execute(3) => {
                    let visible = w.get(sidebar_visible);
                    w.set(sidebar_visible, !visible);
                }
                PaletteAction::Execute(_) => w.set(status, "Command selected"),
                PaletteAction::Rebind(_) => w.set(status, "Change keybinding"),
                PaletteAction::Dismiss => (),
            }
            w.set(palette_open, false);
        },
    )
    .width(466)
    .absolute()
    .left(390)
    .top(220)
    .visible_when(move |r: &mut ReadCx<'_>| r.get(palette_open));
    let activity = activity_popover_view(
        b,
        theme,
        [
            (
                "Approval requested",
                "Index migration",
                ActivityStatus::Blocked,
            ),
            (
                "Fixture run failed",
                "Fixture cleanup",
                ActivityStatus::Error,
            ),
            (
                "Replaying session events",
                "Event routing",
                ActivityStatus::Working,
            ),
            ("Review complete", "API review", ActivityStatus::Done),
        ]
        .into_iter()
        .map(|(title, detail, status)| ActivityItem {
            title: title.into(),
            detail: detail.into(),
            status,
        })
        .collect(),
        move |w, _| {
            w.set(status, "Activity selected");
            w.set(activity_open, false);
        },
    )
    .width(314)
    .absolute()
    .right(24)
    .top(60)
    .visible_when(move |r: &mut ReadCx<'_>| r.get(activity_open));
    zstack()
        .test_id("workspace-screen")
        .fill()
        .child(
            hstack().fill().child((
                sidebar,
                hstack()
                    .expand()
                    .padding(Edges::from(
                        [6, 6, 6, 0].map(|value| Some(Length::from(value))),
                    ))
                    .child((
                        agent,
                        hover_gap_handle("workspace-resize", GapAxis::Vertical, move |w, delta| {
                            let width = w.get(split);
                            w.set(split, (width + delta).clamp(520., 780.));
                        }),
                        terminal,
                    )),
            )),
        )
        .child((palette, activity))
}

#[ui]
fn settings(b: &mut BuildCx<'_>, theme: DesignTheme) -> El {
    let query = b.signal(String::new());
    let selected = b.signal(0);
    let appearance = b.signal(if theme.is_dark() { 2 } else { 1 });
    let material = b.signal(1);
    let swatch = b.signal(usize::from(theme.is_dark()));
    let position = b.signal(0);
    let tint = b.signal(true);
    let size = b.signal(14);
    let p = theme.palette();
    let nav = [
        ("Interface", glyph::LAYOUT, p.accent),
        ("Keyboard", glyph::KEYBOARD, p.warning),
        ("Themes", glyph::PALETTE, p.danger),
        ("Remote Hosts", glyph::GLOBE, p.success),
        ("Security", glyph::SHIELD_CHECK, p.accent),
    ];
    let sidebar = vstack()
        .test_id("settings-sidebar")
        .width(SETTINGS_SIDEBAR_WIDTH)
        .fixed()
        .padding(Edges::from(
            [48, 12, 12, 12].map(|value| Some(Length::from(value))),
        ))
        .spacing(12)
        .child(frameless_search(
            b,
            "settings-search",
            "Search settings",
            "Search",
            query.into(),
        ))
        .child(daemon_status_card(
            "settings-daemon",
            DaemonStatus::Running,
            "",
            move |w| w.set(selected, 3),
        ))
        .child(
            vstack()
                .spacing(4)
                .children(
                    nav.into_iter()
                        .enumerate()
                        .map(|(index, (label, icon, tint))| {
                            settings_nav_row(
                                &format!("settings-nav-{index}"),
                                label,
                                icon,
                                tint,
                                move |r: &mut ReadCx<'_>| r.get(selected) == index,
                                move |w| w.set(selected, index),
                            )
                            .visible_when(move |r: &mut ReadCx<'_>| {
                                r.with(query, |query| {
                                    label.to_lowercase().contains(&query.to_lowercase())
                                })
                            })
                        }),
                ),
        );
    let appearance_cards = hstack().spacing(12).child((
        visual_option_card(
            "settings-auto",
            "Auto",
            VisualPreview::Auto,
            move |r: &mut ReadCx<'_>| r.get(appearance) == 0,
            move |w| w.set(appearance, 0),
        ),
        visual_option_card(
            "settings-light",
            "Light",
            VisualPreview::Light,
            move |r: &mut ReadCx<'_>| r.get(appearance) == 1,
            move |w| w.set(appearance, 1),
        ),
        visual_option_card(
            "settings-dark",
            "Dark",
            VisualPreview::Dark,
            move |r: &mut ReadCx<'_>| r.get(appearance) == 2,
            move |w| w.set(appearance, 2),
        ),
    ));
    let material_cards = hstack().spacing(12).child((
        visual_option_card(
            "settings-classic",
            "Classic",
            VisualPreview::Classic,
            move |r: &mut ReadCx<'_>| r.get(material) == 0,
            move |w| w.set(material, 0),
        ),
        visual_option_card(
            "settings-glass",
            "Glass",
            VisualPreview::Glass,
            move |r: &mut ReadCx<'_>| r.get(material) == 1,
            move |w| w.set(material, 1),
        ),
    ));
    let interface = grouped_card(
        "settings-interface",
        "Interface",
        [
            grouped_row(
                "settings-appearance-row",
                "Appearance",
                Some("Choose how windows follow the system."),
                appearance_cards,
            ),
            grouped_row(
                "settings-material-row",
                "Window material",
                Some("Set the translucency of window chrome."),
                material_cards,
            ),
            grouped_row(
                "settings-tint-row",
                "Tint with theme",
                None,
                toggle_switch("settings-tint", "Tint with theme", tint.into()),
            ),
        ],
    );
    let workspace = grouped_card(
        "settings-workspace",
        "Workspace",
        [
            grouped_row(
                "settings-navigation-row",
                "Session navigation",
                None,
                segmented_pill(
                    b,
                    "settings-position",
                    "Session navigation",
                    position.into(),
                    &[
                        Segment {
                            label: "Left",
                            icon: Some(glyph::SIDEBAR_SIMPLE),
                        },
                        Segment {
                            label: "Above",
                            icon: Some(glyph::LAYOUT),
                        },
                    ],
                ),
            ),
            grouped_row(
                "settings-size-row",
                "Reading text size",
                None,
                inline_stepper(
                    "settings-reading-size",
                    "Reading text size",
                    size.into(),
                    10..=24,
                ),
            ),
        ],
    );
    let themes = vstack()
        .test_id("settings-themes")
        .spacing(8)
        .child(
            heading("settings-themes-heading", "Themes", Font::Subheadline)
                .foreground(ColorToken::LabelSecondary),
        )
        .child(
            hstack().spacing(12).children(
                [ColorScheme::Light, ColorScheme::Dark]
                    .into_iter()
                    .enumerate()
                    .map(|(index, scheme)| {
                        let theme = DesignTheme::new(scheme, InterfaceStyle::Glass);
                        let colors = theme.palette();
                        let ansi = theme.ansi();
                        theme_swatch_card(
                            &format!("settings-theme-{index}"),
                            theme.pack().metadata(scheme).name,
                            ThemeSwatch {
                                background: colors.l1,
                                foreground: colors.text,
                                accent: colors.accent,
                                palette: std::array::from_fn(|i| ansi[i]),
                            },
                            move |r: &mut ReadCx<'_>| r.get(swatch) == index,
                            move |w| w.set(swatch, index),
                        )
                    }),
            ),
        );
    hstack().test_id("settings-screen").fill().child((
        sidebar,
        vstack()
            .test_id("settings-details")
            .expand()
            .padding(Edges::from(
                [32, 38, 24, 30].map(|value| Some(Length::from(value))),
            ))
            .spacing(14)
            .child(heading("settings-title", "Settings", Font::Title1))
            .child(interface)
            .child(
                hstack()
                    .spacing(16)
                    .align(Align::Start)
                    .child((workspace.expand(), themes.expand())),
            )
            .child(
                vstack()
                    .spacing(8)
                    .child(
                        heading("settings-hosts-heading", "Remote Hosts", Font::Subheadline)
                            .foreground(ColorToken::LabelSecondary),
                    )
                    .child(device_setup_card(b, true)),
            ),
    ))
}

#[ui]
fn agent_stream(b: &mut BuildCx<'_>, theme: DesignTheme) -> El {
    let status = b.signal("Ready for review");
    let metrics = Directive::Metrics(vec![
        Metric {
            label: "Test groups".into(),
            value: "4".into(),
            detail: "Passed".into(),
        },
        Metric {
            label: "Failed".into(),
            value: "0".into(),
            detail: "Passed".into(),
        },
        Metric {
            label: "Run time".into(),
            value: "2.4 s".into(),
            detail: "Local".into(),
        },
    ]);
    let excerpt = "diff --git a/src/retry.rs b/src/retry.rs\n--- a/src/retry.rs\n+++ b/src/retry.rs\n@@ -11,3 +11,3 @@\n fn retry_budget() -> u8 {\n-    2\n+    4\n }";
    let composer = floating_composer(
        b, theme,
        ComposerOptions {
            markdown: "Check whether the retry stays inside the request deadline.\nKeep the same cap for the background worker.".into(),
            attachments: vec![
                ComposerAttachment { id: "retry".into(), label: "Retry observer".into(), kind: AttachmentKind::Cite },
                ComposerAttachment { id: "fixture".into(), label: "replay.json".into(), kind: AttachmentKind::File },
            ],
            running: false,
        },
        move |w, action| {
            w.set(status, match action {
                ComposerAction::Send(_) => "Draft sent",
                ComposerAction::Stop => "Run stopped",
                ComposerAction::AddAttachment => "Attach a file",
                ComposerAction::RemoveAttachment(_) => "Attachment removed",
                ComposerAction::Model(_) => "Model updated",
                ComposerAction::Mode(_) => "Run mode updated",
                ComposerAction::Isolation(_) => "Profile updated",
                ComposerAction::Command(_) => "Command selected",
            });
        },
    );
    let mut pane = PaneFrame::new("Agent · Event routing", glyph::CHAT_CIRCLE_TEXT);
    pane.focused = true;
    let stream = vstack()
        .test_id("agent-stream-content")
        .fill_width()
        .spacing(14)
        .child(heading(
            "agent-stream-title",
            "Retry budget review",
            Font::Title2,
        ))
        .child(user_bubble(
            "Review the retry budget before we run the integration tests.",
        ))
        .child(thinking_disclosure(
            b,
            "Checked the worker and request path",
            "Both paths share the same budget. The reconnect test exercises the new limit.",
        ))
        .child(tool_row(
            "Run integration tests",
            "cargo test -p relay-fixtures · 4 groups passed",
        ))
        .child(frameless_inline_diff("src/retry.rs", excerpt, move |w| {
            w.set(status, "Reviewing src/retry.rs")
        }))
        .child(directive_card(b, &metrics, move |w, _| {
            w.set(status, "Run results selected")
        }))
        .child(security_surface_card(b));
    let body = vstack()
        .expand()
        .fill_width()
        .spacing(12)
        .padding(Edges::from(
            [20, 16, 16, 16].map(|value| Some(Length::from(value))),
        ))
        .child(
            vstack()
                .expand()
                .scroll(Axis::Vertical)
                .scroll_policy(crate::design::tokens::CLAMPED_SCROLL_Y)
                .child(centered_reading_axis(stream)),
        )
        .child(centered_reading_axis(
            vstack().spacing(6).child((
                composer,
                text(move |r: &mut ReadCx<'_>| r.get(status))
                    .font(Font::Caption)
                    .foreground(ColorToken::LabelSecondary),
            )),
        ));
    vstack()
        .test_id("agent-stream-screen")
        .fill()
        .padding(Edges::from(
            [42, 8, 8, 8].map(|value| Some(Length::from(value))),
        ))
        .child(
            pane_frame(b, "agent-stream-pane", theme, pane, body, move |w, _| {
                w.set(status, "Pane layout updated");
            })
            .expand(),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use octara_inspect::{AgentCommand, AgentRequest, HeadlessDriver};

    #[test]
    fn all_gallery_windows_settle_with_named_controls_and_visible_content() {
        let mut driver = HeadlessDriver::default();
        let windows = driver.launch(startup()).unwrap();
        let screens: [&[&str]; 4] = [
            &[
                "foundations-heading",
                "foundation-search",
                "foundation-stepper",
            ],
            &[
                "workspace-session-0",
                "workspace-agent-pane-split-right",
                "command-palette",
                "activity-popover",
            ],
            &[
                "settings-daemon",
                "settings-glass",
                "settings-theme-0",
                "device-pair-fixture",
            ],
            &[
                "agent-stream-title",
                "user-bubble",
                "inline-diff",
                "fixture-security-surface",
                "floating-composer",
            ],
        ];
        assert_eq!(windows.len(), screens.len() * 2);
        for (pair, targets) in windows.as_chunks::<2>().0.iter().zip(screens) {
            for (&window, scheme) in pair.iter().zip([ColorScheme::Dark, ColorScheme::Light]) {
                let runtime = driver.app().runtime().window(window).unwrap();
                assert_eq!(runtime.presentation().theme.scheme, scheme);
                for id in targets {
                    let [node] = runtime.tree().test_ids(id) else {
                        panic!("missing or duplicate Gallery test ID {id}");
                    };
                    let area = runtime.geometry(*node).unwrap().rect;
                    assert!(area.w > 0.0 && area.h > 0.0, "empty Gallery component {id}");
                }

                let audit = driver.execute(AgentRequest::new(Some(window), AgentCommand::Audit));
                assert!(audit.ok && audit.findings.is_some_and(|issues| issues.is_empty()));
            }
        }
    }
}
