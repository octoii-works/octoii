//! Native Octara themes and persisted appearance preferences.

use std::{
    collections::HashSet,
    sync::{LazyLock, Mutex},
};

use octara::model::theme::TerminalBorder;
use octara::prelude::*;
use serde::{Deserialize, Deserializer, Serialize, de};

pub const MIN_FONT_SIZE: u16 = 8;
pub const MAX_FONT_SIZE: u16 = 32;
const DEFAULT_UI_FONT_SIZE: u16 = 16;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AppearanceMode {
    #[default]
    System,
    Light,
    Dark,
}

impl AppearanceMode {
    pub const fn scheme(self, system: ColorScheme) -> ColorScheme {
        match self {
            Self::System => system,
            Self::Light => ColorScheme::Light,
            Self::Dark => ColorScheme::Dark,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReduceMotion {
    #[default]
    System,
    On,
    Off,
}

impl ReduceMotion {
    pub const fn enabled(self, system: bool) -> bool {
        match self {
            Self::System => system,
            Self::On => true,
            Self::Off => false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TranscriptDensity {
    #[default]
    Comfortable,
    Compact,
}

impl TranscriptDensity {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Comfortable => "Comfortable",
            Self::Compact => "Compact",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Store)]
#[serde(default, deny_unknown_fields)]
pub struct ThemeSettings {
    pub appearance: AppearanceMode,
    pub ui_font: String,
    pub code_font: String,
    #[serde(deserialize_with = "deserialize_font_size")]
    pub ui_font_size: u16,
    #[serde(deserialize_with = "deserialize_font_size")]
    pub content_font_size: u16,
    #[serde(deserialize_with = "deserialize_font_size")]
    pub code_font_size: u16,
    pub reduce_motion: ReduceMotion,
    pub density: TranscriptDensity,
    pub copy_on_select: bool,
    pub window_transparency: bool,
}

impl Default for ThemeSettings {
    fn default() -> Self {
        Self {
            appearance: AppearanceMode::System,
            ui_font: String::new(),
            code_font: String::new(),
            ui_font_size: DEFAULT_UI_FONT_SIZE,
            content_font_size: 14,
            code_font_size: 12,
            reduce_motion: ReduceMotion::System,
            density: TranscriptDensity::Comfortable,
            copy_on_select: true,
            window_transparency: false,
        }
    }
}

impl ThemePack for ThemeSettings {
    fn theme(&self, scheme: ColorScheme) -> Theme {
        resolve_theme(
            scheme,
            self.ui_font_size,
            &self.ui_font,
            &self.code_font,
            self.reduce_motion.enabled(false),
            self.window_transparency,
        )
    }
}

fn deserialize_font_size<'de, D: Deserializer<'de>>(input: D) -> Result<u16, D::Error> {
    let value = u16::deserialize(input)?;
    if !(MIN_FONT_SIZE..=MAX_FONT_SIZE).contains(&value) {
        return Err(de::Error::custom("font size must be between 8 and 32"));
    }
    Ok(value)
}

pub fn native_theme(scheme: ColorScheme) -> Theme {
    match scheme {
        ColorScheme::Light => apply_matte_palette(
            Theme::light().with_token_overlay(&LIGHT_MATTE),
            ColorScheme::Light,
            false,
        ),
        ColorScheme::Dark => apply_matte_palette(
            Theme::dark().with_token_overlay(&DARK_MATTE),
            ColorScheme::Dark,
            false,
        ),
    }
}

const LIGHT_MATTE: ThemeTokenOverlay = matte_materials(rgb(0xFAFAFA));
const DARK_MATTE: ThemeTokenOverlay = matte_materials(rgb(0x111113));

const fn matte_materials(fallback: Color) -> ThemeTokenOverlay {
    let matte = MaterialStyle {
        fallback,
        backdrop: None,
        terminal_border: Some(TerminalBorder::Rounded),
    };
    ThemeTokenOverlay::new()
        .with_material(MaterialToken::GlassThin, matte)
        .with_material(MaterialToken::GlassRegular, matte)
        .with_material(MaterialToken::GlassThick, matte)
        .with_material(MaterialToken::GlassChrome, matte)
}

fn apply_matte_palette(theme: Theme, scheme: ColorScheme, transparent: bool) -> Theme {
    match scheme {
        ColorScheme::Light => theme
            .color(
                ColorToken::Background,
                if transparent {
                    rgb(0xFFFFFF).with_alpha(0.84)
                } else {
                    rgb(0xFFFFFF)
                },
            )
            .color(ColorToken::Surface, rgb(0xF4F4F5))
            .color(ColorToken::SurfaceElevated, rgb(0xFAFAFA))
            .color(ColorToken::SurfaceHover, rgb(0x000000).with_alpha(0.04))
            .color(ColorToken::SurfacePressed, rgb(0x000000).with_alpha(0.08))
            .color(ColorToken::SurfaceSelected, rgb(0x000000).with_alpha(0.06))
            .color(ColorToken::Border, rgb(0x000000).with_alpha(0.07))
            .color(ColorToken::BorderSubtle, rgb(0x000000).with_alpha(0.05))
            .color(ColorToken::Text, rgb(0x18181B))
            .color(ColorToken::TextMuted, rgb(0x71717A)),
        ColorScheme::Dark => theme
            .color(
                ColorToken::Background,
                if transparent {
                    rgb(0x09090B).with_alpha(0.80)
                } else {
                    rgb(0x09090B)
                },
            )
            .color(ColorToken::Surface, rgb(0x141417))
            .color(ColorToken::SurfaceElevated, rgb(0x111113))
            .color(ColorToken::SurfaceHover, rgb(0xFFFFFF).with_alpha(0.05))
            .color(ColorToken::SurfacePressed, rgb(0xFFFFFF).with_alpha(0.09))
            .color(ColorToken::SurfaceSelected, rgb(0xFFFFFF).with_alpha(0.07))
            .color(ColorToken::Border, rgb(0xFFFFFF).with_alpha(0.07))
            .color(ColorToken::BorderSubtle, rgb(0xFFFFFF).with_alpha(0.05))
            .color(ColorToken::Text, rgb(0xFAFAFA))
            .color(ColorToken::TextMuted, rgb(0x8E8E93)),
    }
}

pub(crate) fn resolve_theme(
    scheme: ColorScheme,
    ui_size: u16,
    ui_font: &str,
    code_font: &str,
    reduced_motion: bool,
    window_transparency: bool,
) -> Theme {
    let mut theme = match scheme {
        ColorScheme::Light => apply_matte_palette(
            Theme::light().with_token_overlay(&LIGHT_MATTE),
            ColorScheme::Light,
            window_transparency,
        ),
        ColorScheme::Dark => apply_matte_palette(
            Theme::dark().with_token_overlay(&DARK_MATTE),
            ColorScheme::Dark,
            window_transparency,
        ),
    };
    if ui_size != DEFAULT_UI_FONT_SIZE {
        let scale = f32::from(ui_size) / f32::from(DEFAULT_UI_FONT_SIZE);
        for token in [FontSizeToken::Xs, FontSizeToken::Sm, FontSizeToken::Base] {
            let mut step = theme.text_scale_of(token);
            step.size *= scale;
            step.line_height *= scale;
            theme = theme.text_scale(token, step);
        }
    }
    if !ui_font.is_empty() {
        theme = theme.font_sans(intern_font(ui_font));
    }
    if !code_font.is_empty() {
        theme = theme.font_mono(intern_font(code_font));
    }
    if reduced_motion {
        theme = ThemePatch::default().motion_scale(0.0).resolve(&theme).0;
    }
    theme
}

fn intern_font(font: &str) -> &'static str {
    // Octara stores font family names as static strings.
    static FONTS: LazyLock<Mutex<HashSet<&'static str>>> = LazyLock::new(Mutex::default);
    let mut fonts = FONTS.lock().expect("font registry");
    if let Some(font) = fonts.get(font) {
        return font;
    }
    let font = Box::leak(font.to_owned().into_boxed_str());
    fonts.insert(font);
    font
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palettes_apply_ghostty_matte_tokens_and_kit_glass_resolves_to_matte() {
        let light = native_theme(ColorScheme::Light);
        assert_eq!(light.get(ColorToken::Background), rgb(0xFFFFFF));
        assert_eq!(light.get(ColorToken::Surface), rgb(0xF4F4F5));
        assert_eq!(light.get(ColorToken::SurfaceElevated), rgb(0xFAFAFA));
        assert_eq!(light.get(ColorToken::Text), rgb(0x18181B));
        assert_eq!(light.get(ColorToken::TextMuted), rgb(0x71717A));

        let dark = native_theme(ColorScheme::Dark);
        assert_eq!(dark.get(ColorToken::Background), rgb(0x09090B));
        assert_eq!(dark.get(ColorToken::Surface), rgb(0x141417));
        assert_eq!(dark.get(ColorToken::SurfaceElevated), rgb(0x111113));
        assert_eq!(dark.get(ColorToken::Text), rgb(0xFAFAFA));
        assert_eq!(dark.get(ColorToken::TextMuted), rgb(0x8E8E93));

        for theme in [light, dark] {
            for token in [
                MaterialToken::GlassThin,
                MaterialToken::GlassRegular,
                MaterialToken::GlassThick,
                MaterialToken::GlassChrome,
            ] {
                let material = token.resolve(&theme, false, false);
                assert_eq!(material.fallback, theme.get(ColorToken::SurfaceElevated));
                assert_eq!(material.fallback.components[3], 1.0);
                assert!(material.backdrop.is_none());
            }
        }
    }

    #[test]
    fn preferences_round_trip_and_apply_to_stock_theme() {
        let settings = ThemeSettings {
            appearance: AppearanceMode::Dark,
            ui_font: "Helvetica".into(),
            code_font: "Menlo".into(),
            ui_font_size: 18,
            reduce_motion: ReduceMotion::On,
            ..ThemeSettings::default()
        };
        let saved: ThemeSettings =
            serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert_eq!(settings, saved);
        let theme = settings.theme(settings.appearance.scheme(ColorScheme::Light));
        assert_eq!(theme.scheme, ColorScheme::Dark);
        assert_eq!(theme.font_sans, "Helvetica");
        assert_eq!(theme.font_mono, "Menlo");
        assert_eq!(theme.text_scale_of(FontSizeToken::Base).size, 18.0);
        assert_eq!(theme.motion_scale(), 0.0);
        assert!(serde_json::from_str::<ThemeSettings>(r#"{"ui_font_size":0}"#).is_err());
        assert!(serde_json::from_str::<ThemeSettings>(r#"{"unknown":true}"#).is_err());
    }
}
