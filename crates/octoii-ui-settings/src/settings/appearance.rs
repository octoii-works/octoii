//! Native appearance preferences.

use octara::prelude::*;
use octara_kit::{button, number_field, text_field};
use octoii_ui_core::{
    App,
    design::controls::{segmented_control, setting_row},
    theme::{AppearanceMode, MAX_FONT_SIZE, MIN_FONT_SIZE, ReduceMotion, ThemeSettings},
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
            segmented_control(
                b,
                "appearance-mode",
                setting.name,
                value,
                [
                    (AppearanceMode::System, "System", "system"),
                    (AppearanceMode::Light, "Light", "light"),
                    (AppearanceMode::Dark, "Dark", "dark"),
                ],
            )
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
            segmented_control(
                b,
                "appearance-reduce-motion",
                setting.name,
                value,
                [
                    (ReduceMotion::System, "System", "system"),
                    (ReduceMotion::On, "On", "on"),
                    (ReduceMotion::Off, "Off", "off"),
                ],
            )
            .into_view()
        }
        Control::ResetAppearance => {
            return button(setting.name)
                .sm()
                .test_id("appearance-reset")
                .align_self(AlignItems::Start)
                .on_press(move |w| {
                    w.set_if_changed(preferences, ThemeSettings::default());
                })
                .build();
        }
        _ => unreachable!("appearance control is registered in General"),
    };
    setting_row(setting.name, setting.help, widget)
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
        .w(80.0)
        .on_submit(restore)
        .on_blur(restore)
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
    text_field(draft.into())
        .test_id(id)
        .label(label)
        .placeholder("System")
        .submit_on_enter()
        .w(148.0)
        .build()
        .on_submit(save)
        .on_blur(save)
        .into_view()
}
