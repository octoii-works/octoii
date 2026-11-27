//! Frameless minimalist Appearance settings page.
//!
//! Uses spacious hairline-divided rows (zero box-in-a-box chrome) with crisp
//! left title/description proximity and a straight right-aligned control axis.

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    ButtonVariant, ComboboxOptions, Size as ControlSize, button, choice_row, combobox,
    headless::{Choice, Selection},
    icon_button, number_field,
    parts::button_part,
    text_area, text_field,
};

use crate::{
    App,
    design::{
        controls::{
            nav_row, segmented_control, setting_list, setting_row, slider_control, switch_control,
            themed_control,
        },
        surface::{hairline_divider, themed_color},
        tokens::{CONTROL_SM, RADIUS_MD, SPACE_1, SPACE_2, SPACE_3, SPACE_4, SPACE_6},
    },
    theme::{
        AppearanceMode, CodexThemeSpec, DiffMarkers, MAX_FONT_SIZE, MIN_FONT_SIZE, ReduceMotion,
        SELECTED, SIDEBAR, ThemePreset, ThemeSettings, ThemeVariant, WELL, export_codex_theme,
        hex_rgb, parse_codex_theme,
    },
};

pub(super) fn active<T>(r: &mut ReadCx<'_>, app: App, get: impl FnOnce(&CodexThemeSpec) -> T) -> T {
    let system = r.get(app.appearance.system);
    r.with(app.appearance.theme, |theme| get(theme.active(system)))
}

fn edit_theme(w: &mut WriteCx<'_>, app: App, edit: impl FnMut(&mut CodexThemeSpec)) {
    let system = w.get(app.appearance.system);
    w.update(app.appearance.theme, |theme| {
        theme.edit_active(system, edit)
    });
}

pub(crate) fn apply_preset(w: &mut WriteCx<'_>, app: App, preset: ThemePreset) {
    let system = w.get(app.appearance.system);
    w.update(app.appearance.theme, |theme| {
        theme.select_preset(preset, system)
    });
}

pub(super) fn appearance(b: &mut BuildCx<'_>, app: App) -> El {
    let mode_picker = col().gap(SPACE_2).pb(SPACE_2).child(
        row().min_w(0.0).gap(SPACE_3).child(View::fragment(
            [
                ("System", "appearance-system", AppearanceMode::System),
                ("Light", "appearance-light", AppearanceMode::Light),
                ("Dark", "appearance-dark", AppearanceMode::Dark),
            ]
            .map(|(label, id, mode)| appearance_card(app, label, id, mode).into_view()),
        )),
    );

    let core_rows = setting_list(
        app,
        [
            theme_transfer(b, app),
            setting_row(
                app,
                "Accent",
                "Set the color for highlights and selected controls",
                theme_color(
                    b,
                    app,
                    "Accent",
                    ColorToken::Accent,
                    |s| s.palette.accent.clone(),
                    |s, value| {
                        s.palette.accent = value;
                        s.palette.accent_source = Some("custom".into());
                    },
                ),
            ),
            setting_row(
                app,
                "Background",
                "Set the color behind app content",
                theme_color(
                    b,
                    app,
                    "Surface",
                    ColorToken::Surface,
                    |s| s.palette.surface.clone(),
                    |s, value| s.palette.surface = value,
                ),
            ),
            setting_row(
                app,
                "Foreground",
                "Choose the main text color",
                theme_color(
                    b,
                    app,
                    "Ink",
                    ColorToken::Text,
                    |s| s.palette.ink.clone(),
                    |s, value| s.palette.ink = value,
                ),
            ),
            setting_row(
                app,
                "Font",
                "Set the font for menus and controls",
                theme_font(
                    b,
                    app,
                    "UI font",
                    |s| s.fonts.ui.clone(),
                    |s, value| s.fonts.ui = value,
                ),
            ),
        ],
    );

    col()
        .gap(SPACE_4)
        .child(mode_picker)
        .child(hairline_divider(app))
        .child(core_rows)
        .child(advanced_section(b, app))
}

fn advanced_section(b: &mut BuildCx<'_>, app: App) -> El {
    let open = b.signal(false);
    col()
        .pt(SPACE_2)
        .gap(SPACE_2)
        .child(
            row()
                .align(AlignItems::Center)
                .justify(JustifyContent::SpaceBetween)
                .child(
                    nav_row(
                        app,
                        row()
                            .align(AlignItems::Center)
                            .gap(SPACE_1)
                            .child(
                                text("Advanced")
                                    .text_size(13.0)
                                    .text_color(themed_color(app, ColorToken::TextMuted)),
                            )
                            .child(keyed(
                                move |r| r.get(open),
                                move |_, open| {
                                    let glyph = if *open {
                                        icons::CHEVRON_DOWN
                                    } else {
                                        icons::CHEVRON_RIGHT
                                    };
                                    icon(glyph.into())
                                        .size(12.0)
                                        .text_color(themed_color(app, ColorToken::TextMuted))
                                        .a11y_hidden()
                                },
                            )),
                    )
                    .px(0.0)
                    .label("Advanced")
                    .test_id("appearance-advanced")
                    .controls("appearance-advanced-rows")
                    .expanded(open)
                    .on_press(move |w| w.update(open, |open| *open = !*open)),
                )
                .child(
                    nav_row(
                        app,
                        text("Reset to default")
                            .text_size(13.0)
                            .text_color(themed_color(app, ColorToken::TextMuted)),
                    )
                    .px(SPACE_2)
                    .label("Reset to default")
                    .test_id("appearance-reset")
                    .on_press(move |w| {
                        w.set_if_changed(app.appearance.theme, ThemeSettings::default());
                    }),
                ),
        )
        .child(show(
            move |r| r.get(open),
            move |b| advanced_rows(b, app).id("appearance-advanced-rows"),
        ))
}

fn advanced_rows(b: &mut BuildCx<'_>, app: App) -> El {
    let motion = preference(
        b,
        app,
        |theme| theme.reduce_motion,
        |theme, value| theme.reduce_motion = value,
    );
    let separate = preference(
        b,
        app,
        |theme| theme.separate_modes,
        |theme, value| theme.separate_modes = value,
    );
    let full_width = preference(
        b,
        app,
        |theme| theme.full_width_pages,
        |theme, value| theme.full_width_pages = value,
    );
    let diff_markers = preference(
        b,
        app,
        |theme| theme.diff_markers,
        |theme, value| theme.diff_markers = value,
    );
    let opaque = b.binding(
        move |r| active(r, app, |spec| spec.palette.opaque_windows),
        move |w, opaque| edit_theme(w, app, |spec| spec.palette.opaque_windows = opaque),
    );
    let contrast = b.binding(
        move |r| f64::from(active(r, app, |spec| spec.palette.contrast)),
        move |w, value: f64| {
            edit_theme(w, app, |spec| {
                spec.palette.contrast = value.round().clamp(0.0, 100.0) as u8
            })
        },
    );

    setting_list(
        app,
        [
            setting_row(
                app,
                "UI font size",
                "Adjust the base size for menus and controls",
                font_size(
                    b,
                    app,
                    "UI font size",
                    "appearance-ui-font-size",
                    |theme| theme.ui_font_size,
                    |theme, value| theme.ui_font_size = value,
                ),
            ),
            setting_row(
                app,
                "Content font size",
                "Adjust the base size for messages and pages",
                font_size(
                    b,
                    app,
                    "Content font size",
                    "appearance-content-font-size",
                    |theme| theme.content_font_size,
                    |theme, value| theme.content_font_size = value,
                ),
            ),
            setting_row(
                app,
                "Code font size",
                "Adjust the base size for code across chats and diffs",
                font_size(
                    b,
                    app,
                    "Code font size",
                    "appearance-code-font-size",
                    |theme| theme.code_font_size,
                    |theme, value| theme.code_font_size = value,
                ),
            ),
            setting_row(
                app,
                "Reduce motion",
                "Reduce animations or match your system",
                segmented_control(
                    b,
                    "Reduce motion",
                    motion,
                    [
                        (
                            ReduceMotion::System,
                            "System",
                            "appearance-reduce-motion-system",
                        ),
                        (ReduceMotion::On, "On", "appearance-reduce-motion-on"),
                        (ReduceMotion::Off, "Off", "appearance-reduce-motion-off"),
                    ],
                ),
            ),
            setting_row(
                app,
                "Separate light and dark modes",
                "Choose a theme, colors, and font for each",
                switch_control(
                    app,
                    "Separate light and dark modes",
                    "appearance-separate-modes",
                    separate,
                ),
            ),
            setting_row(
                app,
                "Code font",
                "Set the font for code",
                theme_font(
                    b,
                    app,
                    "Code font",
                    |s| s.fonts.code.clone(),
                    |s, value| s.fonts.code = value,
                ),
            ),
            setting_row(
                app,
                "Opaque windows",
                "Use solid window surfaces instead of sidebar translucency",
                switch_control(app, "Opaque windows", "settings-opaque-windows", opaque),
            ),
            setting_row(
                app,
                "Contrast",
                "Adjust how strongly text and controls stand out from the background",
                row()
                    .align(AlignItems::Center)
                    .gap(SPACE_3)
                    .child(slider_control(
                        b,
                        app,
                        "theme-contrast",
                        "Contrast",
                        contrast,
                    ))
                    .child(
                        text(bind(move |r| {
                            active(r, app, |spec| spec.palette.contrast).to_string()
                        }))
                        .min_w(SPACE_6)
                        .text_align(TextAlign::End)
                        .text_size(13.0)
                        .text_color(themed_color(app, ColorToken::TextMuted))
                        .a11y_hidden(),
                    ),
            ),
            setting_row(
                app,
                "Full width pages",
                "Use the full page width for conversation content",
                switch_control(app, "Full width pages", "appearance-full-width", full_width),
            ),
            setting_row(
                app,
                "Diff markers",
                "Show changes using colors or +/− markers",
                segmented_control(
                    b,
                    "Diff markers",
                    diff_markers,
                    [
                        (DiffMarkers::Color, "Color", "appearance-diff-markers-color"),
                        (
                            DiffMarkers::PlusMinus,
                            "+/−",
                            "appearance-diff-markers-plus-minus",
                        ),
                    ],
                ),
            ),
        ],
    )
}

fn preference<T: Copy + 'static>(
    b: &mut BuildCx<'_>,
    app: App,
    get: fn(&ThemeSettings) -> T,
    set: fn(&mut ThemeSettings, T),
) -> Binding<T> {
    b.binding(
        move |r| r.with(app.appearance.theme, get),
        move |w, value| {
            w.update(app.appearance.theme, |theme| set(theme, value));
        },
    )
}

fn font_size(
    b: &mut BuildCx<'_>,
    app: App,
    label: &'static str,
    id: &'static str,
    get: fn(&ThemeSettings) -> u16,
    set: fn(&mut ThemeSettings, u16),
) -> El {
    let size = preference(b, app, get, set);
    let initial = b.read(|r| size.get(r)).to_string();
    let draft = b.signal(initial);
    b.watch(
        move |r| size.get(r),
        move |w, value, _| {
            w.set_if_changed(draft, value.to_string());
        },
    );
    let binding = b.binding(
        move |r| r.get(draft),
        move |w, input: String| {
            if let Ok(value) = input.parse::<u16>()
                && (MIN_FONT_SIZE..=MAX_FONT_SIZE).contains(&value)
                && w.read(|r| size.get(r)) != value
            {
                size.set(w, value);
            }
            w.set_if_changed(draft, input);
        },
    );
    let restore = move |w: &mut WriteCx<'_>| {
        let size = w.read(|r| size.get(r)).to_string();
        w.set_if_changed(draft, size);
    };
    row()
        .align(AlignItems::Center)
        .gap(SPACE_2)
        .child(
            themed_control(
                app,
                number_field(
                    b,
                    binding,
                    f64::from(MIN_FONT_SIZE),
                    f64::from(MAX_FONT_SIZE),
                    1.0,
                ),
            )
            .test_id(id)
            .label(label)
            .rounded(8.0)
            .w(56.0)
            .px(SPACE_2)
            .min_h(CONTROL_SM)
            .on_submit(restore)
            .on_blur(restore),
        )
        .child(
            text("px")
                .text_size(12.0)
                .text_color(themed_color(app, ColorToken::TextMuted))
                .a11y_hidden(),
        )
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
        ComboboxOptions::default().placeholder("Search presets…"),
        move |label| {
            themed_control(
                app,
                button_part(
                    row()
                        .align(AlignItems::Center)
                        .gap(SPACE_2)
                        .child(
                            el().size(20.0)
                                .shrink(0.0)
                                .align(AlignItems::Center)
                                .justify(JustifyContent::Center)
                                .rounded(Radius::Full)
                                .border(1.0)
                                .border_color(themed_color(app, ColorToken::Border))
                                .child(
                                    text("Aa")
                                        .text_size(10.5)
                                        .text_color(themed_color(app, ColorToken::Accent))
                                        .text_weight(600),
                                )
                                .a11y_hidden(),
                        )
                        .child(
                            text(bind(move |r| {
                                let label = r.get(label);
                                if label.is_empty() {
                                    "Custom".into()
                                } else {
                                    label
                                }
                            }))
                            .text_size(13.0)
                            .grow(1.0),
                        )
                        .child(
                            icon(icons::CHEVRON_DOWN.into())
                                .size(12.0)
                                .text_color(themed_color(app, ColorToken::TextMuted))
                                .a11y_hidden(),
                        ),
                    ControlSize::Sm,
                    ButtonVariant::Secondary,
                ),
            )
            .min_w(136.0)
            .min_h(CONTROL_SM)
            .rounded(Radius::Full)
            .px(10.0)
        },
        choice_row,
    )
}

fn appearance_card(app: App, label: &'static str, id: &'static str, mode: AppearanceMode) -> El {
    let chosen =
        move |r: &mut ReadCx<'_>| r.with(app.appearance.theme, |theme| theme.appearance == mode);
    themed_control(
        app,
        button_part(
            col()
                .gap(SPACE_2)
                .child(appearance_preview(app, mode))
                .child(
                    text(label)
                        .text_size(12.5)
                        .text_weight(500)
                        .select_none()
                        .a11y_hidden(),
                ),
            ControlSize::Sm,
            ButtonVariant::Secondary,
        ),
    )
    .test_id(id)
    .label(label)
    .selected(chosen)
    .align(AlignItems::Stretch)
    .rounded(RADIUS_MD)
    .p(SPACE_2)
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
        r.with(app.appearance.theme, |theme| {
            canvas.clip(bounds, 6.0, |canvas| match mode {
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
    .h(52.0)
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
    for (y, width) in [(9.0, 0.52), (20.0, 0.4), (30.0, 0.48)] {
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
    for (y, width) in [(22.0, 0.58), (31.0, 0.45)] {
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
    row()
        .align(AlignItems::Center)
        .gap(SPACE_2)
        .child(
            el().size(14.0)
                .shrink(0.0)
                .rounded(Radius::Full)
                .border(1.0)
                .border_color(themed_color(app, ColorToken::Border))
                .bg(themed_color(app, token))
                .a11y_hidden(),
        )
        .child(
            themed_control(app, text_field(binding))
                .label(label)
                .placeholder("#RRGGBB")
                .invalid_when(move |r| r.with(draft, |text| hex_rgb(text.trim()).is_none()))
                .on_submit(restore)
                .on_blur(restore)
                .rounded(Radius::Full)
                .px(10.0)
                .py(SPACE_1)
                .w(96.0)
                .min_w(0.0)
                .min_h(CONTROL_SM)
                .text_size(12.5),
        )
}

fn theme_font(
    b: &mut BuildCx<'_>,
    app: App,
    label: &'static str,
    get: fn(&CodexThemeSpec) -> Option<String>,
    set: fn(&mut CodexThemeSpec, Option<String>),
) -> View {
    let read = move |spec: &CodexThemeSpec| get(spec).unwrap_or_default();
    let draft = theme_draft(b, app, read);
    let save = move |w: &mut WriteCx<'_>| {
        let trimmed = w.get(draft).trim().to_owned();
        let value = (!trimmed.is_empty()).then_some(trimmed);
        if w.read(|r| active(r, app, get)) != value {
            edit_theme(w, app, |spec| set(spec, value.clone()));
        }
        let saved = w.read(|r| active(r, app, read));
        w.set_if_changed(draft, saved);
    };
    themed_control(app, text_field(draft.into()))
        .label(label)
        .placeholder("System")
        .on_submit(save)
        .on_blur(save)
        .rounded(Radius::Full)
        .w(148.0)
        .min_w(0.0)
        .min_h(CONTROL_SM)
        .px(SPACE_3)
        .py(SPACE_1)
        .into_view()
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
    let import_open = b.signal(false);
    let import = b.signal(String::new());
    let status = b.signal(None::<Result<&'static str, String>>);
    let actions = row()
        .align(AlignItems::Center)
        .gap(SPACE_1)
        .wrap(FlexWrap::Wrap)
        .child(
            icon_button(icons::DOWNLOAD, "Import theme")
                .test_id("theme-import-open")
                .controls("theme-import-form")
                .expanded(import_open)
                .text_color(themed_color(app, ColorToken::TextMuted))
                .on_press(move |w| {
                    w.set_if_changed(status, None);
                    w.update(import_open, |open| *open = !*open);
                }),
        )
        .child(
            icon_button(icons::COPY, "Copy theme")
                .test_id("theme-copy")
                .text_color(themed_color(app, ColorToken::TextMuted))
                .on_press(move |w| {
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
                }),
        )
        .child(preset_picker(b, app));

    col()
        .child(setting_row(
            app,
            "Theme",
            "Start with a preset, then adjust its colors and fonts",
            actions,
        ))
        .child(show(
            move |r| r.get(import_open),
            move |_| {
                col()
                    .id("theme-import-form")
                    .gap(SPACE_2)
                    .pb(SPACE_3)
                    .child(
                        themed_control(app, text_area(import.into()))
                            .rows(2, 3)
                            .label("Theme to import")
                            .placeholder("codex-theme-v1:{…}")
                            .test_id("theme-import-text")
                            .autofocus()
                            .on_input(move |w, _| {
                                w.set_if_changed(status, None);
                            }),
                    )
                    .child(
                        themed_control(
                            app,
                            button("Import theme", ControlSize::Sm, ButtonVariant::Secondary),
                        )
                        .on_press(move |w| match parse_codex_theme(&w.get(import)) {
                            Ok(spec) => {
                                w.update(app.appearance.theme, |theme| {
                                    theme.appearance = match spec.variant {
                                        ThemeVariant::Light => AppearanceMode::Light,
                                        ThemeVariant::Dark => AppearanceMode::Dark,
                                    };
                                    theme.apply(spec);
                                });
                                w.set(import, String::new());
                                w.set(import_open, false);
                                w.set(status, Some(Ok("Theme imported")));
                                w.focus("theme-import-open");
                            }
                            Err(error) => w.set(status, Some(Err(error.to_string()))),
                        })
                        .disabled(move |r: &mut ReadCx<'_>| {
                            r.with(import, |text| text.trim().is_empty())
                        })
                        .test_id("theme-import")
                        .align_self(AlignItems::End),
                    )
            },
        ))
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
                .pb(SPACE_3)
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
