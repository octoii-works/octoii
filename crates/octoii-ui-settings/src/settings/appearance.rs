//! Native appearance & interface preferences.

use octara::prelude::*;
use octara_kit::number_field;
use octoii_ui_core::{
    App,
    design::{
        inputs::{FormRow, FramelessInput, SegmentedPill, ToggleSwitch},
        primitives::ActionButton,
    },
    theme::{
        AppearanceMode, InterfaceStyle, MAX_FONT_SIZE, MIN_FONT_SIZE, ReduceMotion, ThemeSettings,
        TranscriptDensity,
    },
};

use super::registry::{Control, Setting};

pub(super) fn control(b: &mut BuildCx<'_>, app: App, setting: &Setting) -> El {
    let preferences = app.appearance.theme;
    let widget = match setting.control {
        Control::AppearanceMode => {
            let value = b.binding(
                move |r| r.get(preferences.appearance()),
                move |w, mode| app.set_appearance(w, mode),
            );
            SegmentedPill::new(
                "appearance-mode",
                setting.name,
                value,
                [
                    (AppearanceMode::System, "System", "system"),
                    (AppearanceMode::Light, "Light", "light"),
                    (AppearanceMode::Dark, "Dark", "dark"),
                ],
            )
            .build(b)
            .into_view()
        }
        Control::InterfaceStyle => {
            let value = b.binding(
                move |r| r.get(preferences.interface_style()),
                move |w, style| {
                    w.set_if_changed(preferences.interface_style(), style);
                },
            );
            SegmentedPill::new(
                "appearance-interface-style",
                setting.name,
                value,
                [
                    (InterfaceStyle::Glass, "Glass", "glass"),
                    (InterfaceStyle::Classic, "Classic", "classic"),
                ],
            )
            .build(b)
            .into_view()
        }
        Control::GlassPanes => {
            let value = b.binding(
                move |r| r.get(preferences.glass_panes()),
                move |w, enabled| {
                    w.set_if_changed(preferences.glass_panes(), enabled);
                },
            );
            ToggleSwitch::new(value, setting.name)
                .test_id("appearance-glass-panes")
                .into_view()
        }
        Control::TranscriptDensity => {
            let value = b.binding(
                move |r| r.get(preferences.density()),
                move |w, density| {
                    w.set_if_changed(preferences.density(), density);
                },
            );
            SegmentedPill::new(
                "appearance-transcript-density",
                setting.name,
                value,
                [
                    (TranscriptDensity::Comfortable, "Comfortable", "comfortable"),
                    (TranscriptDensity::Compact, "Compact", "compact"),
                ],
            )
            .build(b)
            .into_view()
        }
        Control::CopyOnSelect => {
            let value = b.binding(
                move |r| r.get(preferences.copy_on_select()),
                move |w, enabled| {
                    w.set_if_changed(preferences.copy_on_select(), enabled);
                },
            );
            ToggleSwitch::new(value, setting.name)
                .test_id("appearance-copy-on-select")
                .into_view()
        }
        Control::Font => font_family(b, setting.name, "appearance-ui-font", preferences.ui_font()),
        Control::CodeFont => font_family(
            b,
            setting.name,
            "appearance-code-font",
            preferences.code_font(),
        ),
        Control::UiFontSize => font_size(
            b,
            setting.name,
            "appearance-ui-font-size",
            preferences.ui_font_size(),
        ),
        Control::ContentFontSize => font_size(
            b,
            setting.name,
            "appearance-content-font-size",
            preferences.content_font_size(),
        ),
        Control::CodeFontSize => font_size(
            b,
            setting.name,
            "appearance-code-font-size",
            preferences.code_font_size(),
        ),
        Control::ReduceMotion => {
            let value = b.binding(
                move |r| r.get(preferences.reduce_motion()),
                move |w, motion| w.set(preferences.reduce_motion(), motion),
            );
            SegmentedPill::new(
                "appearance-reduce-motion",
                setting.name,
                value,
                [
                    (ReduceMotion::System, "System", "system"),
                    (ReduceMotion::On, "On", "on"),
                    (ReduceMotion::Off, "Off", "off"),
                ],
            )
            .build(b)
            .into_view()
        }
        Control::ResetAppearance => {
            return col().pb(sp(2.0)).child(
                ActionButton::subtle(setting.name)
                    .test_id("appearance-reset")
                    .on_press(move |w| {
                        w.set_if_changed(preferences, ThemeSettings::default());
                    })
                    .build()
                    .align_self(AlignItems::Start),
            );
        }
        _ => unreachable!("appearance control is registered in General"),
    };
    FormRow::new(setting.name, widget)
        .description(setting.help)
        .build()
}

fn font_size(b: &mut BuildCx<'_>, label: &'static str, id: &'static str, size: Field<u16>) -> View {
    let initial = b.sample(size).to_string();
    let draft = b.signal(initial);
    b.watch(
        move |r| r.get(size),
        move |w, size, _| {
            w.set_if_changed(draft, size.to_string());
        },
    );
    let value = b.binding(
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
    number_field(value)
        .range(f64::from(MIN_FONT_SIZE), f64::from(MAX_FONT_SIZE))
        .test_id(id)
        .label(label)
        .w(84.0)
        .on_submit(restore)
        .on_blur(restore)
        .build(b)
        .border(0.0)
        .bg(ColorToken::SurfaceElevated)
        .rounded_md()
        .when(State::FOCUS_WITHIN, |s| s.bg(ColorToken::SurfaceSelected))
        .into_view()
}

fn font_family(
    b: &mut BuildCx<'_>,
    label: &'static str,
    id: &'static str,
    font: Field<String>,
) -> View {
    let initial = b.sample(font);
    let draft = b.signal(initial);
    b.watch(
        move |r| r.get(font),
        move |w, family, _| {
            w.set_if_changed(draft, family.clone());
        },
    );
    let save = move |w: &mut WriteCx<'_>| {
        let family = w.with(draft, |value| value.trim().to_owned());
        w.set_if_changed(font, family.clone());
        w.set_if_changed(draft, family);
    };
    FramelessInput::single_line(draft.into())
        .test_id(id)
        .label(label)
        .placeholder("System")
        .on_submit(save)
        .build()
        .w(148.0)
        .on_blur(save)
        .into_view()
}
