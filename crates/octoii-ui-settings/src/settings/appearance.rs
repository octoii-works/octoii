//! Frameless minimalist Appearance settings page.
//!
//! Uses spacious hairline-divided rows (zero box-in-a-box chrome) with crisp
//! left title/description proximity and a straight right-aligned control axis.

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::{
    ButtonVariant, ComboboxState, button, combobox,
    headless::{Choice, SelectionModel, action::interactive},
    icon_button, number_field, text_area, text_field,
    theme::parts::{concentric, focus_outline},
};

use octoii_ui_core::{
    App,
    design::{
        controls::{
            nav_row, segmented_control, setting_list, setting_row, slider_control, surface_control,
            switch_control,
        },
        popups::{choice_details, picker_popup},
        surface::{hairline_divider, picker_trigger},
    },
    theme::{
        AppearanceMode, CodexThemeSpec, DiffMarkers, MAX_FONT_SIZE, MIN_FONT_SIZE, ReduceMotion,
        SIDEBAR, ThemePreset, ThemeSettings, ThemeVariant, WELL, export_codex_theme, hex_rgb,
        parse_codex_theme,
    },
};

pub(super) fn active<T>(r: &mut ReadCx<'_>, app: App, get: impl FnOnce(&CodexThemeSpec) -> T) -> T {
    let spec = app.appearance.active_spec(r);
    r.with(spec, get)
}

fn edit_theme(w: &mut WriteCx<'_>, app: App, edit: impl FnMut(&mut CodexThemeSpec)) {
    let mut settings = w.get(app.appearance.theme);
    settings.edit_active(w.get(app.appearance.variant), edit);
    w.set(app.appearance.theme, settings);
}

pub fn apply_preset(w: &mut WriteCx<'_>, app: App, preset: ThemePreset) {
    let mut settings = w.get(app.appearance.theme);
    settings.select_preset(preset, w.get(app.appearance.variant));
    w.set(app.appearance.theme, settings);
}

pub(super) fn appearance(b: &mut BuildCx<'_>, app: App) -> El {
    let mode_picker = col().gap(sp(2.0)).pb(sp(2.0)).child(
        row().min_w(0.0).gap(sp(3.0)).child(View::fragment(
            [
                ("System", "appearance-system", AppearanceMode::System),
                ("Light", "appearance-light", AppearanceMode::Light),
                ("Dark", "appearance-dark", AppearanceMode::Dark),
            ]
            .map(|(label, id, mode)| appearance_card(app, label, id, mode).into_view()),
        )),
    );

    let core_rows = setting_list([
        theme_transfer(b, app),
        setting_row(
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
    ]);

    col()
        .gap(sp(4.0))
        .child(mode_picker)
        .child(hairline_divider())
        .child(core_rows)
        .child(advanced_section(b, app))
}

fn advanced_section(b: &mut BuildCx<'_>, app: App) -> El {
    let open = b.signal(false);
    col()
        .pt(sp(2.0))
        .gap(sp(2.0))
        .child(
            row()
                .align(AlignItems::Center)
                .justify(JustifyContent::SpaceBetween)
                .child(
                    nav_row(
                        row()
                            .align(AlignItems::Center)
                            .gap(sp(1.0))
                            .child(
                                text("Advanced")
                                    .text_size(FontSizeToken::Sm)
                                    .text_color(ColorToken::TextMuted),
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
                                        .text_color(ColorToken::TextMuted)
                                        .a11y_hidden()
                                },
                            )),
                    )
                    .px(0.0)
                    .label("Advanced")
                    .test_id("appearance-advanced")
                    .controls(Some("appearance-advanced-rows".to_owned()))
                    .expanded(open)
                    .on_press(move |w| w.update(open, |open| *open = !*open)),
                )
                .child(
                    nav_row(
                        text("Reset to default")
                            .text_size(FontSizeToken::Sm)
                            .text_color(ColorToken::TextMuted),
                    )
                    .px(sp(2.0))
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
    let preferences = app.appearance.theme;
    let density = field_binding(b, preferences.density());
    let motion = field_binding(b, preferences.reduce_motion());
    let separate = field_binding(b, preferences.separate_modes());
    let full_width = field_binding(b, preferences.full_width_pages());
    let diff_markers = field_binding(b, preferences.diff_markers());
    let opaque = b.binding(
        move |r| {
            let spec = app.appearance.active_spec(r);
            r.get(spec.palette().opaque_windows())
        },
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

    setting_list([
        setting_row(
            "Density",
            "Adjust the spacing and height of controls",
            segmented_control(
                b,
                "Density",
                density,
                [
                    (Density::Compact, "Compact", "appearance-density-compact"),
                    (Density::Default, "Default", "appearance-density-default"),
                    (
                        Density::Comfortable,
                        "Comfortable",
                        "appearance-density-comfortable",
                    ),
                ],
            ),
        ),
        setting_row(
            "UI font size",
            "Adjust the base size for menus and controls",
            font_size(
                b,
                "UI font size",
                "appearance-ui-font-size",
                preferences.ui_font_size(),
            ),
        ),
        setting_row(
            "Content font size",
            "Adjust the base size for messages and pages",
            font_size(
                b,
                "Content font size",
                "appearance-content-font-size",
                preferences.content_font_size(),
            ),
        ),
        setting_row(
            "Code font size",
            "Adjust the base size for code across chats and diffs",
            font_size(
                b,
                "Code font size",
                "appearance-code-font-size",
                preferences.code_font_size(),
            ),
        ),
        setting_row(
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
            "Opaque windows",
            "Use solid window surfaces instead of sidebar translucency",
            switch_control(app, "Opaque windows", "settings-opaque-windows", opaque),
        ),
        setting_row(
            "Contrast",
            "Adjust how strongly text and controls stand out from the background",
            row()
                .align(AlignItems::Center)
                .gap(sp(3.0))
                .child(slider_control(b, "theme-contrast", "Contrast", contrast))
                .child(
                    text(bind(move |r| {
                        active(r, app, |spec| spec.palette.contrast).to_string()
                    }))
                    .min_w(sp(6.0))
                    .text_align(TextAlign::End)
                    .text_size(FontSizeToken::Sm)
                    .text_color(ColorToken::TextMuted)
                    .a11y_hidden(),
                ),
        ),
        setting_row(
            "Full width pages",
            "Use the full page width for conversation content",
            switch_control(app, "Full width pages", "appearance-full-width", full_width),
        ),
        setting_row(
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
    ])
}

fn field_binding<T: Copy + 'static>(b: &mut BuildCx<'_>, field: Field<T>) -> Binding<T> {
    b.binding(move |r| r.get(field), move |w, value| w.set(field, value))
}

fn font_size(b: &mut BuildCx<'_>, label: &'static str, id: &'static str, size: Field<u16>) -> El {
    let initial = b.sample(size).to_string();
    let draft = b.signal(initial);
    b.watch(
        move |r| r.get(size),
        move |w, value, _| {
            w.set_if_changed(draft, value.to_string());
        },
    );
    let binding = b.binding(
        move |r| r.get(draft),
        move |w, input: String| {
            if let Ok(value) = input.parse::<u16>()
                && (MIN_FONT_SIZE..=MAX_FONT_SIZE).contains(&value)
            {
                w.set_if_changed(size, value);
            }
            w.set_if_changed(draft, input);
        },
    );
    let restore = move |w: &mut WriteCx<'_>| {
        let size = w.get(size).to_string();
        w.set_if_changed(draft, size);
    };
    row()
        .align(AlignItems::Center)
        .gap(sp(2.0))
        .child(surface_control(
            number_field(binding)
                .range(f64::from(MIN_FONT_SIZE), f64::from(MAX_FONT_SIZE))
                .test_id(id)
                .label(label)
                .rounded_concentric()
                .w(56.0)
                .px(sp(2.0))
                .min_h(sp(7.0))
                .on_submit(restore)
                .on_blur(restore)
                .build(b),
        ))
        .child(
            text("px")
                .text_size(FontSizeToken::Xs)
                .text_color(ColorToken::TextMuted)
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
    let selection = SelectionModel::single(b, preset);
    let presets = presets.read_only();
    combobox(ComboboxState::new(b, presets, selection))
        .test_id("theme-preset")
        .label("Theme preset")
        .options(presets)
        .placeholder("Search presets…")
        .popup(picker_popup())
        .trigger(|label| {
            let badge = el()
                .size(20.0)
                .shrink(0.0)
                .align(AlignItems::Center)
                .justify(JustifyContent::Center)
                .rounded(Radius::Full)
                .border(1.0)
                .border_color(ColorToken::Border)
                .child(
                    text("Aa")
                        .text_size(10.5)
                        .text_color(ColorToken::Accent)
                        .text_weight(600),
                )
                .a11y_hidden();
            picker_trigger(
                Some(badge),
                move |r: &mut ReadCx<'_>| r.get(label),
                ButtonVariant::Secondary,
            )
            .min_w(136.0)
            .h(Length::Auto)
            .min_h(sp(7.0))
            .text_size(FontSizeToken::Sm)
            .px(10.0)
        })
        .render(choice_details(preset))
        .into_view()
}

fn appearance_card(app: App, label: &'static str, id: &'static str, mode: AppearanceMode) -> El {
    let chosen = move |r: &mut ReadCx<'_>| r.get(app.appearance.theme.appearance()) == mode;
    let content = concentric(
        col()
            .gap(sp(2.0))
            .child(appearance_preview(app, mode))
            .child(
                text(label)
                    .text_size(FontSizeToken::Sm)
                    .text_weight(500)
                    .select_none()
                    .a11y_hidden(),
            ),
        RadiusToken::Lg,
        2.0,
    );
    focus_outline(surface_control(interactive::button(content)))
        .motion(MotionToken::Tactile)
        .test_id(id)
        .label(label)
        .selected(chosen)
        .align(AlignItems::Stretch)
        .grow(1.0)
        .basis(0.0)
        .min_w(0.0)
        .border_color(move |r: &mut ReadCx<'_>| {
            if chosen(r) {
                ColorToken::Accent
            } else {
                ColorToken::Border
            }
        })
        .on_press(move |w| app.set_appearance(w, mode))
}

fn appearance_preview(app: App, mode: AppearanceMode) -> El {
    let thumbnail = canvas(move |r, canvas| {
        let size = canvas.size();
        let theme = app.appearance.theme;
        let mut draw_variant = |canvas: &mut Canvas, variant: ThemeVariant| {
            let spec = variant.spec_store(theme);
            let colors = r.with(spec, CodexThemeSpec::theme);
            draw_preview(canvas, &colors);
        };
        match mode {
            AppearanceMode::System => {
                let half = size.width / 2.0;
                canvas.clip(Rect::new(0.0, 0.0, half, size.height), 0.0, |canvas| {
                    draw_variant(canvas, ThemeVariant::Light);
                });
                canvas.clip(Rect::new(half, 0.0, half, size.height), 0.0, |canvas| {
                    draw_variant(canvas, ThemeVariant::Dark);
                });
            }
            AppearanceMode::Light => draw_variant(canvas, ThemeVariant::Light),
            AppearanceMode::Dark => draw_variant(canvas, ThemeVariant::Dark),
        }
    });
    el().w_full()
        .h(52.0)
        .rounded_concentric()
        .contain_content()
        .child(thumbnail.w_full().h_full())
        .a11y_hidden()
}

fn draw_preview(canvas: &mut Canvas, theme: &Theme) {
    let size = canvas.size();
    let sidebar = size.width * 0.24;
    let inset = (size.width * 0.07).min(10.0);
    let content = sidebar + inset;
    let composer_width = (size.width - content - inset).max(0.0);
    let composer_y = size.height - 16.0;
    let color = |token| theme.get(token);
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
            color(ColorToken::SurfaceSelected),
        );
    }
    let bubble_width = composer_width * 0.27;
    canvas.fill(
        &Path::rounded_rect(
            Rect::new(size.width - inset - bubble_width, 9.0, bubble_width, 6.0),
            3.0,
        ),
        color(ColorToken::SurfaceSelected),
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
        .gap(sp(2.0))
        .child(
            el().size(14.0)
                .shrink(0.0)
                .rounded(Radius::Full)
                .border(1.0)
                .border_color(ColorToken::Border)
                .bg(token)
                .a11y_hidden(),
        )
        .child(
            surface_control(text_field(binding).build())
                .label(label)
                .placeholder("#RRGGBB")
                .invalid_when(move |r| r.with(draft, |text| hex_rgb(text.trim()).is_none()))
                .on_submit(restore)
                .on_blur(restore)
                .rounded(Radius::Full)
                .px(10.0)
                .py(sp(1.0))
                .w(96.0)
                .min_w(0.0)
                .min_h(sp(7.0))
                .text_size(FontSizeToken::Sm),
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
    surface_control(text_field(draft.into()).build())
        .label(label)
        .placeholder("System")
        .on_submit(save)
        .on_blur(save)
        .rounded(Radius::Full)
        .w(148.0)
        .min_w(0.0)
        .min_h(sp(7.0))
        .px(sp(3.0))
        .py(sp(1.0))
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
        .gap(sp(1.0))
        .wrap(FlexWrap::Wrap)
        .child(
            icon_button(icons::DOWNLOAD)
                .label("Import theme")
                .build()
                .test_id("theme-import-open")
                .controls(Some("theme-import-form".to_owned()))
                .expanded(import_open)
                .text_color(ColorToken::TextMuted)
                .on_press(move |w| {
                    w.set_if_changed(status, None);
                    w.update(import_open, |open| *open = !*open);
                }),
        )
        .child(
            icon_button(icons::COPY)
                .label("Copy theme")
                .test_id("theme-copy")
                .text_color(ColorToken::TextMuted)
                .on_press(move |w| {
                    let text = w.read(|r| active(r, app, export_codex_theme));
                    w.request_service(
                        ServiceRequest::WriteClipboard {
                            items: vec![ClipboardItem::Text(text)],
                        },
                        move |w, outcome| {
                            let result = match outcome {
                                ServiceOutcome::ClipboardWritten => Ok("Theme copied"),
                                ServiceOutcome::Error(error) => Err(error.to_string()),
                                ServiceOutcome::Clipboard(_) | ServiceOutcome::Print(_) => {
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
            "Theme",
            "Start with a preset, then adjust its colors and fonts",
            actions,
        ))
        .child(show(
            move |r| r.get(import_open),
            move |_| {
                col()
                    .id("theme-import-form")
                    .gap(sp(2.0))
                    .pb(sp(3.0))
                    .child(
                        surface_control(text_area(import.into()).build())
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
                        surface_control(button("Import theme").sm().build())
                            .on_press(move |w| match parse_codex_theme(&w.get(import)) {
                                Ok(spec) => {
                                    w.set(
                                        app.appearance.theme.appearance(),
                                        match spec.variant {
                                            ThemeVariant::Light => AppearanceMode::Light,
                                            ThemeVariant::Dark => AppearanceMode::Dark,
                                        },
                                    );
                                    w.set(spec.variant.spec_store(app.appearance.theme), spec);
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
                .text_size(FontSizeToken::Xs)
                .pb(sp(3.0))
                .text_color(move |r: &mut ReadCx<'_>| {
                    if r.with(status, |state| state.as_ref().is_some_and(Result::is_err)) {
                        ColorToken::Danger
                    } else {
                        ColorToken::TextMuted
                    }
                })
            },
        ))
}
