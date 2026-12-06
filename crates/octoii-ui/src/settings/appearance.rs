use octara::prelude::*;
use octara_kit::icons;

use crate::design::{
    appearance::{
        ClientAppearancePrefs, ColorSchemePref, InterfaceStyle, PaneMaterial, PaneStyle,
        TERMINAL_FONT_FAMILIES, TerminalCursorPref, ToolbarLayout,
    },
    controls::{ActionTone, Segment, inline_stepper, segmented_pill, toggle_switch},
    navigation::{ThemeSwatch, VisualPreview, theme_swatch_card, visual_option_card},
    theme::{DesignTheme, GROUPED_RULE},
    tokens::{SPACE_6, SPACE_8, SPACE_12, SPACE_16},
};

use super::{Context, SettingsAction, card, edit_text, request, row, secondary, section, segments};

fn change(w: &mut WriteCx<'_>, cx: &Context, edit: impl FnOnce(&mut ClientAppearancePrefs)) {
    let mut updated = w.with(cx.snapshot, |snapshot| snapshot.appearance.clone());
    edit(&mut updated);
    updated.normalize();
    if w.with(cx.snapshot, |snapshot| updated != snapshot.appearance) {
        cx.send(w, SettingsAction::Appearance(Box::new(updated)));
    }
}

fn binding<T: Clone + PartialEq + 'static>(
    b: &mut BuildCx<'_>,
    cx: &Context,
    get: impl Fn(&ClientAppearancePrefs) -> T + 'static,
    set: impl Fn(&mut ClientAppearancePrefs, T) + 'static,
) -> Binding<T> {
    let snapshot = cx.snapshot;
    let cx = cx.clone();
    b.binding(
        move |r| r.with(snapshot, |snapshot| get(&snapshot.appearance)),
        move |w, value| change(w, &cx, |appearance| set(appearance, value)),
    )
}

#[ui]
pub(super) fn interface(b: &mut BuildCx<'_>, cx: &Context) -> El {
    let scheme = binding(b, cx, |p| p.color_scheme, |p, value| p.color_scheme = value);
    let style = binding(
        b,
        cx,
        |p| p.interface_style,
        |p, value| p.interface_style = value,
    );
    let tint = binding(
        b,
        cx,
        |p| p.tint_with_theme,
        |p, value| p.tint_with_theme = value,
    );
    let material = binding(
        b,
        cx,
        |p| usize::from(p.pane_material == PaneMaterial::Glass),
        |p, value| {
            p.pane_material = if value == 0 {
                PaneMaterial::Opaque
            } else {
                PaneMaterial::Glass
            }
        },
    );
    const LAYOUT: [ToolbarLayout; 4] = [
        ToolbarLayout::Above,
        ToolbarLayout::Left,
        ToolbarLayout::Right,
        ToolbarLayout::Below,
    ];
    let toolbar = binding(
        b,
        cx,
        |p| {
            LAYOUT
                .iter()
                .position(|layout| *layout == p.toolbar_layout)
                .unwrap_or(1)
        },
        |p, value| p.toolbar_layout = LAYOUT[value],
    );
    let density = binding(
        b,
        cx,
        |p| usize::from(p.pane_style == PaneStyle::Compact),
        |p, value| {
            p.pane_style = if value == 0 {
                PaneStyle::Comfortable
            } else {
                PaneStyle::Compact
            }
        },
    );
    let hover = binding(
        b,
        cx,
        |p| p.hover_tool_headers,
        |p, value| p.hover_tool_headers = value,
    );
    let size = binding(b, cx, |p| p.ui_font_size, |p, value| p.ui_font_size = value);

    section()
        .child(card(
            "settings-appearance",
            "Appearance",
            [
                hstack()
                    .wrap(FlexWrap::Wrap)
                    .align(Align::Center)
                    .spacing(SPACE_16)
                    .padding(Edges::xy(SPACE_16, SPACE_12))
                    .child(visual_options(
                        "settings-color-scheme",
                        "Color scheme",
                        scheme,
                        [
                            ("Auto", VisualPreview::Auto, ColorSchemePref::Auto),
                            ("Light", VisualPreview::Light, ColorSchemePref::Light),
                            ("Dark", VisualPreview::Dark, ColorSchemePref::Dark),
                        ],
                    ))
                    .child(
                        hstack()
                            .width(1)
                            .height(64)
                            .fixed()
                            .background(GROUPED_RULE)
                            .decorative(),
                    )
                    .child(visual_options(
                        "settings-interface-style",
                        "Interface style",
                        style,
                        [
                            ("Classic", VisualPreview::Classic, InterfaceStyle::Classic),
                            ("Glass", VisualPreview::Glass, InterfaceStyle::Glass),
                        ],
                    )),
                row(
                    "settings-theme-tint",
                    "Tint with theme",
                    Some("Use the selected theme to tint interface surfaces."),
                    toggle_switch("settings-theme-tint-toggle", "Tint with theme", tint),
                ),
                row(
                    "settings-pane-material",
                    "Pane material",
                    Some("Choose solid or translucent content panes."),
                    segmented_pill(
                        b,
                        "settings-pane-material-options",
                        "Pane material",
                        material,
                        &segments(["Opaque", "Glass"]),
                    ),
                ),
            ],
        ))
        .child(card(
            "settings-toolbar",
            "Toolbar",
            [row(
                "settings-toolbar-layout",
                "Toolbar layout",
                None,
                segmented_pill(
                    b,
                    "settings-toolbar-layout-options",
                    "Toolbar layout",
                    toolbar,
                    &[
                        Segment {
                            label: "Above",
                            icon: Some(icons::ALIGN_TOP_SIMPLE),
                        },
                        Segment {
                            label: "Left",
                            icon: Some(icons::ALIGN_LEFT_SIMPLE),
                        },
                        Segment {
                            label: "Right",
                            icon: Some(icons::ALIGN_RIGHT_SIMPLE),
                        },
                        Segment {
                            label: "Below",
                            icon: Some(icons::ALIGN_BOTTOM_SIMPLE),
                        },
                    ],
                ),
            )],
        ))
        .child(card(
            "settings-panes",
            "Panes & Typography",
            [
                row(
                    "settings-pane-style",
                    "Pane style",
                    None,
                    segmented_pill(
                        b,
                        "settings-pane-style-options",
                        "Pane style",
                        density,
                        &segments(["Comfortable", "Compact"]),
                    ),
                ),
                row(
                    "settings-hover-headers",
                    "Show tool pane headers on hover",
                    Some("Reveal Terminal, Browser and Changes controls as you move over them."),
                    toggle_switch(
                        "settings-hover-headers-toggle",
                        "Show tool pane headers on hover",
                        hover,
                    ),
                ),
                row(
                    "settings-ui-font-size",
                    "Interface font size",
                    None,
                    inline_stepper(
                        "settings-ui-font-size-stepper",
                        "Interface font size",
                        size,
                        10..=24,
                    ),
                ),
            ],
        ))
}

#[ui]
fn visual_options<T: Copy + PartialEq + 'static, const N: usize>(
    id: &str,
    label: &str,
    value: Binding<T>,
    options: [(&'static str, VisualPreview, T); N],
) -> El {
    vstack()
        .spacing(SPACE_6)
        .id(id.to_owned())
        .test_id(id.to_owned())
        .child(secondary(label.to_owned()))
        .child(
            hstack()
                .spacing(SPACE_6)
                .children(options.into_iter().enumerate().map(
                    |(index, (label, visual, option))| {
                        visual_option_card(
                            &format!("{id}-{index}"),
                            label,
                            visual,
                            move |r: &mut ReadCx<'_>| r.get(value) == option,
                            move |w| {
                                w.set_if_changed(value, option);
                            },
                        )
                    },
                )),
        )
}

#[ui]
pub(super) fn themes(b: &mut BuildCx<'_>, cx: &Context) -> El {
    let palette = binding(
        b,
        cx,
        |p| p.extended_theme_palette,
        |p, value| p.extended_theme_palette = value,
    );
    section()
        .child(theme_group(cx, ColorScheme::Light))
        .child(theme_group(cx, ColorScheme::Dark))
        .child(card(
            "settings-theme-options",
            "Theme Colors",
            [row(
                "settings-extended-palette",
                "Use extended theme palette",
                None,
                toggle_switch(
                    "settings-extended-palette-toggle",
                    "Use extended theme palette",
                    palette,
                ),
            )],
        ))
        .child(vstack().id("settings-import-theme").child(cx.project(
            |s| s.capabilities.import_theme,
            |_, can_import, cx| {
                card(
                    "settings-theme-import-card",
                    "Import Theme",
                    [row(
                        "settings-import-theme-file",
                        "Theme file",
                        Some("Import a compatible terminal color palette."),
                        request(
                            "settings-import-theme-open",
                            "Import…",
                            ActionTone::Subtle,
                            cx,
                            SettingsAction::ImportTheme,
                        )
                        .disabled(!*can_import),
                    )],
                )
            },
        )))
}

#[ui]
fn theme_group(cx: &Context, scheme: ColorScheme) -> El {
    let snapshot = cx.snapshot;
    let (id, title, import_id) = match scheme {
        ColorScheme::Light => ("settings-light-themes", "Light Mode", "imported-light"),
        ColorScheme::Dark => ("settings-dark-themes", "Dark Mode", "imported-dark"),
    };
    vstack().id(id).child(cx.project(
        move |s| {
            let p = &s.appearance;
            let active = s
                .system_scheme
                .map(|system| p.design_theme(system).scheme)
                .or(match p.color_scheme {
                    ColorSchemePref::Auto => None,
                    ColorSchemePref::Light => Some(ColorScheme::Light),
                    ColorSchemePref::Dark => Some(ColorScheme::Dark),
                });
            let imported = match scheme {
                ColorScheme::Light => &p.imported_light,
                ColorScheme::Dark => &p.imported_dark,
            };
            (active == Some(scheme), p.interface_style, imported.clone())
        },
        move |_, (active, style, imported), cx| {
            let theme = DesignTheme::new(scheme, *style);
            let colors = theme.palette();
            let meta = theme.pack().metadata(scheme);
            let mut swatches = vec![(
                meta.id,
                meta.name.to_owned(),
                ThemeSwatch {
                    background: colors.l1,
                    foreground: colors.text,
                    accent: colors.accent,
                    palette: std::array::from_fn(|i| theme.ansi()[i]),
                },
            )];
            if let Some(imported) = imported {
                swatches.push((
                    import_id,
                    imported.name.clone(),
                    ThemeSwatch {
                        background: rgb(imported.background),
                        foreground: rgb(imported.foreground),
                        accent: rgb(imported.palette[4]),
                        palette: std::array::from_fn(|i| rgb(imported.palette[i])),
                    },
                ));
            }
            let heading = if *active {
                format!("{title} — Active")
            } else {
                title.to_owned()
            };
            card(
                &format!("{id}-card"),
                &heading,
                [hstack()
                    .wrap(FlexWrap::Wrap)
                    .spacing(SPACE_8)
                    .padding(SPACE_12)
                    .children(swatches.into_iter().map(|(theme_id, label, swatch)| {
                        let cx = cx.clone();
                        theme_swatch_card(
                            &format!("{id}-{theme_id}"),
                            &label,
                            swatch,
                            move |r: &mut ReadCx<'_>| {
                                r.with(snapshot, |s| match scheme {
                                    ColorScheme::Light => s.appearance.light_theme_id == theme_id,
                                    ColorScheme::Dark => s.appearance.dark_theme_id == theme_id,
                                })
                            },
                            move |w| {
                                change(w, &cx, |p| match scheme {
                                    ColorScheme::Light => p.light_theme_id = theme_id.into(),
                                    ColorScheme::Dark => p.dark_theme_id = theme_id.into(),
                                })
                            },
                        )
                    }))],
            )
        },
    ))
}

#[ui]
pub(super) fn terminal(b: &mut BuildCx<'_>, cx: &Context) -> El {
    let font = binding(
        b,
        cx,
        |p| {
            p.terminal_font_name()
                .and_then(|name| {
                    TERMINAL_FONT_FAMILIES
                        .iter()
                        .position(|family| *family == name)
                })
                .map_or(0, |index| index + 1)
        },
        |p, index| {
            p.terminal_font_family = index
                .checked_sub(1)
                .and_then(|index| TERMINAL_FONT_FAMILIES.get(index))
                .map(|name| (*name).to_owned())
        },
    );
    let size = binding(
        b,
        cx,
        |p| p.terminal_font_size,
        |p, value| p.terminal_font_size = value,
    );
    let height = binding(
        b,
        cx,
        |p| p.terminal_line_height as u8,
        |p, value| p.terminal_line_height = u16::from(value),
    );
    let report = binding(
        b,
        cx,
        |p| p.terminal_activity,
        |p, value| p.terminal_activity = value,
    );
    const CURSORS: [TerminalCursorPref; 3] = [
        TerminalCursorPref::Block,
        TerminalCursorPref::Bar,
        TerminalCursorPref::Underline,
    ];
    let cursor = binding(
        b,
        cx,
        |p| {
            CURSORS
                .iter()
                .position(|cursor| *cursor == p.terminal_cursor)
                .unwrap_or(0)
        },
        |p, value| p.terminal_cursor = CURSORS[value],
    );
    section()
        .child(card(
            "settings-terminal-typography",
            "Typography",
            [
                row(
                    "settings-terminal-font",
                    "Font family",
                    None,
                    segmented_pill(
                        b,
                        "settings-terminal-font-family",
                        "Terminal font family",
                        font,
                        &[
                            Segment {
                                label: "System",
                                icon: None,
                            },
                            Segment {
                                label: TERMINAL_FONT_FAMILIES[0],
                                icon: None,
                            },
                            Segment {
                                label: TERMINAL_FONT_FAMILIES[1],
                                icon: None,
                            },
                        ],
                    ),
                ),
                row(
                    "settings-terminal-size",
                    "Terminal font size",
                    None,
                    inline_stepper(
                        "settings-terminal-size-stepper",
                        "Terminal font size",
                        size,
                        10..=32,
                    ),
                ),
                row(
                    "settings-terminal-height",
                    "Line height",
                    Some("As a percentage of the standard row height."),
                    inline_stepper(
                        "settings-terminal-height-stepper",
                        "Terminal line-height percent",
                        height,
                        80..=160,
                    ),
                ),
            ],
        ))
        .child(card(
            "settings-terminal-behavior",
            "Behavior",
            [
                row(
                    "settings-cursor-shape",
                    "Cursor shape",
                    None,
                    segmented_pill(
                        b,
                        "settings-cursor-shape-options",
                        "Cursor shape",
                        cursor,
                        &segments(["Block", "Bar", "Underline"]),
                    ),
                ),
                vstack().id("settings-scrollback").child(cx.project(
                    |s| s.appearance.terminal_scrollback,
                    |b, lines, cx| {
                        let cx = cx.clone();
                        row(
                            "settings-scrollback-lines",
                            "Scrollback lines",
                            Some("Keep between 100 and 10,000 lines."),
                            edit_text(
                                b,
                                "settings-scrollback",
                                "Scrollback lines",
                                &lines.to_string(),
                                "",
                                |input| {
                                    input
                                        .parse::<u32>()
                                        .ok()
                                        .filter(|n| (100..=10_000).contains(n))
                                },
                                move |w, lines| change(w, &cx, |p| p.terminal_scrollback = lines),
                            ),
                        )
                    },
                )),
                row(
                    "settings-terminal-activity",
                    "Report terminal activity",
                    Some("Handle OSC 9, 133 and 777 activity notifications."),
                    toggle_switch(
                        "settings-terminal-activity-toggle",
                        "Report terminal activity",
                        report,
                    ),
                ),
            ],
        ))
}
