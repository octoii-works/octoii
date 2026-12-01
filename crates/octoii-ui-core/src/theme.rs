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

pub const COMPOSER_BG: ColorToken = ColorToken::custom("composer-bg");
pub const USER_BUBBLE_BG: ColorToken = ColorToken::custom("user-bubble-bg");
pub const CODE_BG: ColorToken = ColorToken::custom("code-bg");
pub const SEGMENT_TRACK_BG: ColorToken = ColorToken::custom("segment-track-bg");
pub const SEGMENT_ACTIVE_BG: ColorToken = ColorToken::custom("segment-active-bg");
pub const HAIRLINE: ColorToken = ColorToken::custom("hairline");
pub const DIFF_ADD_BG: ColorToken = ColorToken::custom("diff-add-bg");
pub const DIFF_DEL_BG: ColorToken = ColorToken::custom("diff-del-bg");
pub const TEXT_STRONG: ColorToken = ColorToken::custom("text-strong");

pub const READING_WIDTH: ContainerWidthToken = ContainerWidthToken::Xl2;

const THEME_SCALE_TOKENS: [FontSizeToken; 6] = [
    FontSizeToken::Xs,
    FontSizeToken::Sm,
    FontSizeToken::Base,
    FontSizeToken::Lg,
    FontSizeToken::Xl,
    FontSizeToken::Xl2,
];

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
            self.density,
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
    let base = match scheme {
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
    };
    apply_design_tokens(base, TranscriptDensity::Comfortable)
}

const LIGHT_MATTE: ThemeTokenOverlay = matte_materials(rgb(0xF4F4F5));
const DARK_MATTE: ThemeTokenOverlay = matte_materials(rgb(0x1C1C20));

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

fn apply_design_tokens(theme: Theme, density: TranscriptDensity) -> Theme {
    let density = match density {
        TranscriptDensity::Comfortable => Density::Default,
        TranscriptDensity::Compact => Density::Compact,
    };
    theme
        .spacing(4.0)
        .with_density(density)
        .radius(RadiusToken::Xs, 3.0)
        .radius(RadiusToken::Sm, 4.0)
        .radius(RadiusToken::Md, 6.0)
        .radius(RadiusToken::Lg, 10.0)
        .radius(RadiusToken::Xl, 14.0)
        .text_scale(
            FontSizeToken::Xs,
            TextScale::new(11.5, 16.0).with_tracking(0.03),
        )
        .text_scale(FontSizeToken::Sm, TextScale::new(13.0, 18.0))
        .text_scale(FontSizeToken::Base, TextScale::new(16.0, 24.0))
        .text_scale(FontSizeToken::Lg, TextScale::new(18.0, 26.0))
        .text_scale(FontSizeToken::Xl, TextScale::new(20.0, 28.0))
        .text_scale(FontSizeToken::Xl2, TextScale::new(24.0, 32.0))
        .container(READING_WIDTH, 720.0)
}

fn apply_matte_palette(theme: Theme, scheme: ColorScheme, transparent: bool) -> Theme {
    let diff_add = theme.get(ColorToken::Success).with_alpha(0.16);
    let diff_del = theme.get(ColorToken::Danger).with_alpha(0.16);
    match scheme {
        ColorScheme::Light => theme
            .color(
                ColorToken::Background,
                if transparent {
                    rgb(0xFFFFFF).with_alpha(0.86)
                } else {
                    rgb(0xFFFFFF)
                },
            )
            .color(ColorToken::Surface, rgb(0xF7F7F8))
            .color(ColorToken::SurfaceElevated, rgb(0xF4F4F5))
            .color(ColorToken::SurfaceHover, rgb(0x000000).with_alpha(0.04))
            .color(ColorToken::SurfacePressed, rgb(0x000000).with_alpha(0.08))
            .color(ColorToken::SurfaceSelected, rgb(0x000000).with_alpha(0.06))
            .color(ColorToken::Border, rgb(0x000000).with_alpha(0.08))
            .color(ColorToken::BorderSubtle, rgb(0x000000).with_alpha(0.055))
            .color(ColorToken::BorderStrong, rgb(0x000000).with_alpha(0.16))
            .color(ColorToken::Text, rgb(0x18181B))
            .color(ColorToken::TextMuted, rgb(0x71717A))
            .color(ColorToken::TextSubtle, rgb(0xA1A1AA))
            .color(COMPOSER_BG, rgb(0xF4F4F5))
            .color(USER_BUBBLE_BG, rgb(0xF4F4F5))
            .color(CODE_BG, rgb(0xF7F7F8))
            .color(SEGMENT_TRACK_BG, rgb(0xF4F4F5))
            .color(SEGMENT_ACTIVE_BG, rgb(0xFFFFFF))
            .color(HAIRLINE, rgb(0x000000).with_alpha(0.06))
            .color(TEXT_STRONG, rgb(0x09090B))
            .color(DIFF_ADD_BG, diff_add)
            .color(DIFF_DEL_BG, diff_del),
        ColorScheme::Dark => theme
            .color(
                ColorToken::Background,
                if transparent {
                    rgb(0x111113).with_alpha(0.82)
                } else {
                    rgb(0x111113)
                },
            )
            .color(ColorToken::Surface, rgb(0x161619))
            .color(ColorToken::SurfaceElevated, rgb(0x1C1C20))
            .color(ColorToken::SurfaceHover, rgb(0xFFFFFF).with_alpha(0.045))
            .color(ColorToken::SurfacePressed, rgb(0xFFFFFF).with_alpha(0.08))
            .color(ColorToken::SurfaceSelected, rgb(0x222227))
            .color(ColorToken::Border, rgb(0xFFFFFF).with_alpha(0.08))
            .color(ColorToken::BorderSubtle, rgb(0xFFFFFF).with_alpha(0.055))
            .color(ColorToken::BorderStrong, rgb(0xFFFFFF).with_alpha(0.14))
            .color(ColorToken::Text, rgb(0xE4E4E7))
            .color(ColorToken::TextMuted, rgb(0x98989F))
            .color(ColorToken::TextSubtle, rgb(0x63636C))
            .color(COMPOSER_BG, rgb(0x17171A))
            .color(USER_BUBBLE_BG, rgb(0x19191D))
            .color(CODE_BG, rgb(0x161619))
            .color(SEGMENT_TRACK_BG, rgb(0x17171A))
            .color(SEGMENT_ACTIVE_BG, rgb(0x222227))
            .color(HAIRLINE, rgb(0xFFFFFF).with_alpha(0.055))
            .color(TEXT_STRONG, rgb(0xFAFAFA))
            .color(DIFF_ADD_BG, diff_add)
            .color(DIFF_DEL_BG, diff_del),
    }
}

pub(crate) fn resolve_theme(
    scheme: ColorScheme,
    ui_size: u16,
    ui_font: &str,
    code_font: &str,
    reduced_motion: bool,
    window_transparency: bool,
    density: TranscriptDensity,
) -> Theme {
    let base = match scheme {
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
    let mut theme = apply_design_tokens(base, density);
    if ui_size != DEFAULT_UI_FONT_SIZE {
        let scale = f32::from(ui_size) / f32::from(DEFAULT_UI_FONT_SIZE);
        for token in THEME_SCALE_TOKENS {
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
        assert_eq!(light.get(ColorToken::Surface), rgb(0xF7F7F8));
        assert_eq!(light.get(ColorToken::SurfaceElevated), rgb(0xF4F4F5));
        assert_eq!(light.get(ColorToken::Text), rgb(0x18181B));
        assert_eq!(light.get(ColorToken::TextMuted), rgb(0x71717A));
        assert_eq!(light.get(COMPOSER_BG), rgb(0xF4F4F5));
        assert_eq!(light.get(CODE_BG), rgb(0xF7F7F8));

        let dark = native_theme(ColorScheme::Dark);
        assert_eq!(dark.get(ColorToken::Background), rgb(0x111113));
        assert_eq!(dark.get(ColorToken::Surface), rgb(0x161619));
        assert_eq!(dark.get(ColorToken::SurfaceElevated), rgb(0x1C1C20));
        assert_eq!(dark.get(ColorToken::SurfaceSelected), rgb(0x222227));
        assert_eq!(dark.get(ColorToken::Text), rgb(0xE4E4E7));
        assert_eq!(dark.get(ColorToken::TextMuted), rgb(0x98989F));
        assert_eq!(dark.get(ColorToken::TextSubtle), rgb(0x63636C));
        assert_eq!(dark.get(COMPOSER_BG), rgb(0x17171A));
        assert_eq!(dark.get(USER_BUBBLE_BG), rgb(0x19191D));
        assert_eq!(dark.get(CODE_BG), rgb(0x161619));
        assert_eq!(dark.get(SEGMENT_TRACK_BG), rgb(0x17171A));
        assert_eq!(dark.get(SEGMENT_ACTIVE_BG), rgb(0x222227));
        assert_ne!(dark.get(HAIRLINE), octara::model::theme::MISSING);
        assert_ne!(dark.get(DIFF_ADD_BG), octara::model::theme::MISSING);
        assert_ne!(dark.get(DIFF_DEL_BG), octara::model::theme::MISSING);

        for theme in [light, dark] {
            assert_eq!(theme.container_of(READING_WIDTH), 720.0);
            assert_eq!(theme.radius_of(RadiusToken::Md), 6.0);
            assert_eq!(theme.radius_of(RadiusToken::Lg), 10.0);
            assert_eq!(theme.density(), Density::Default);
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
            density: TranscriptDensity::Compact,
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
        assert_eq!(theme.density(), Density::Compact);
        assert_eq!(theme.text_scale_of(FontSizeToken::Base).size, 18.0);
        assert_eq!(theme.motion_scale(), 0.0);
        assert!(serde_json::from_str::<ThemeSettings>(r#"{"ui_font_size":0}"#).is_err());
        assert!(serde_json::from_str::<ThemeSettings>(r#"{"unknown":true}"#).is_err());
    }
}
