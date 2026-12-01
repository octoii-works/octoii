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

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InterfaceStyle {
    Glass,
    Classic,
}

impl Default for InterfaceStyle {
    fn default() -> Self {
        if cfg!(target_os = "macos") {
            Self::Glass
        } else {
            Self::Classic
        }
    }
}

impl InterfaceStyle {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Glass => "Glass",
            Self::Classic => "Classic",
        }
    }

    pub const fn window_material(self) -> WindowMaterial {
        match self {
            Self::Glass => WindowMaterial::Vibrancy(VibrancyMaterial::UnderWindowBackground),
            Self::Classic => WindowMaterial::Opaque,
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
    pub interface_style: InterfaceStyle,
    pub glass_panes: bool,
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
}

impl Default for ThemeSettings {
    fn default() -> Self {
        Self {
            appearance: AppearanceMode::System,
            interface_style: InterfaceStyle::default(),
            glass_panes: false,
            ui_font: String::new(),
            code_font: String::new(),
            ui_font_size: DEFAULT_UI_FONT_SIZE,
            content_font_size: 14,
            code_font_size: 12,
            reduce_motion: ReduceMotion::System,
            density: TranscriptDensity::Comfortable,
            copy_on_select: false,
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
            self.interface_style,
            self.glass_panes,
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
        ColorScheme::Light => apply_palette(
            Theme::light().with_token_overlay(&LIGHT_MATTE),
            ColorScheme::Light,
            InterfaceStyle::default(),
            false,
        ),
        ColorScheme::Dark => apply_palette(
            Theme::dark().with_token_overlay(&DARK_MATTE),
            ColorScheme::Dark,
            InterfaceStyle::default(),
            false,
        ),
    };
    apply_design_tokens(base, TranscriptDensity::Comfortable)
}

const LIGHT_MATTE: ThemeTokenOverlay = matte_materials(rgb(0xF4F4F5));
const DARK_MATTE: ThemeTokenOverlay = matte_materials(rgb(0x202024));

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
        .radius(RadiusToken::Lg, 8.0)
        .radius(RadiusToken::Xl, 12.0)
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

fn apply_palette(
    theme: Theme,
    scheme: ColorScheme,
    interface_style: InterfaceStyle,
    glass_panes: bool,
) -> Theme {
    let is_glass = interface_style == InterfaceStyle::Glass;
    match scheme {
        ColorScheme::Light => theme
            .color(
                ColorToken::Background,
                if is_glass {
                    rgb(0xF2F2F5).with_alpha(0.74)
                } else {
                    rgb(0xF2F2F5)
                },
            )
            .color(
                ColorToken::Surface,
                if is_glass {
                    rgb(0xFFFFFF).with_alpha(if glass_panes { 0.86 } else { 0.98 })
                } else {
                    rgb(0xFFFFFF)
                },
            )
            .color(
                ColorToken::SurfaceElevated,
                if is_glass {
                    rgb(0xFFFFFF).with_alpha(0.72)
                } else {
                    rgb(0xF4F4F5)
                },
            )
            .color(ColorToken::SurfaceHover, rgb(0x000000).with_alpha(0.04))
            .color(ColorToken::SurfacePressed, rgb(0x000000).with_alpha(0.09))
            .color(ColorToken::SurfaceSelected, rgb(0x000000).with_alpha(0.07))
            .color(ColorToken::Border, rgb(0x000000).with_alpha(0.08))
            .color(ColorToken::BorderSubtle, rgb(0x000000).with_alpha(0.055))
            .color(ColorToken::BorderStrong, rgb(0x000000).with_alpha(0.16))
            .color(ColorToken::Text, rgb(0x18181B))
            .color(ColorToken::TextMuted, rgb(0x6E6E77))
            .color(ColorToken::TextSubtle, rgb(0xA1A1AA)),
        ColorScheme::Dark => theme
            .color(
                ColorToken::Background,
                if is_glass {
                    rgb(0x0E0E10).with_alpha(0.72)
                } else {
                    rgb(0x0E0E10)
                },
            )
            .color(
                ColorToken::Surface,
                if is_glass {
                    rgb(0x17171A).with_alpha(if glass_panes { 0.84 } else { 0.98 })
                } else {
                    rgb(0x17171A)
                },
            )
            .color(
                ColorToken::SurfaceElevated,
                if is_glass {
                    rgb(0xFFFFFF).with_alpha(0.08)
                } else {
                    rgb(0x202024)
                },
            )
            .color(ColorToken::SurfaceHover, rgb(0xFFFFFF).with_alpha(0.05))
            .color(ColorToken::SurfacePressed, rgb(0xFFFFFF).with_alpha(0.09))
            .color(ColorToken::SurfaceSelected, rgb(0x26262B))
            .color(ColorToken::Border, rgb(0xFFFFFF).with_alpha(0.08))
            .color(ColorToken::BorderSubtle, rgb(0xFFFFFF).with_alpha(0.055))
            .color(ColorToken::BorderStrong, rgb(0xFFFFFF).with_alpha(0.14))
            .color(ColorToken::Text, rgb(0xE6E6EA))
            .color(ColorToken::TextMuted, rgb(0x8E8E96))
            .color(ColorToken::TextSubtle, rgb(0x5C5C64)),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn resolve_theme(
    scheme: ColorScheme,
    ui_size: u16,
    ui_font: &str,
    code_font: &str,
    reduced_motion: bool,
    interface_style: InterfaceStyle,
    glass_panes: bool,
    density: TranscriptDensity,
) -> Theme {
    let base = match scheme {
        ColorScheme::Light => apply_palette(
            Theme::light().with_token_overlay(&LIGHT_MATTE),
            ColorScheme::Light,
            interface_style,
            glass_panes,
        ),
        ColorScheme::Dark => apply_palette(
            Theme::dark().with_token_overlay(&DARK_MATTE),
            ColorScheme::Dark,
            interface_style,
            glass_panes,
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
    fn zero_custom_color_tokens_across_all_modes_and_schemes() {
        for scheme in [ColorScheme::Dark, ColorScheme::Light] {
            for interface_style in [InterfaceStyle::Glass, InterfaceStyle::Classic] {
                for glass_panes in [false, true] {
                    let settings = ThemeSettings {
                        interface_style,
                        glass_panes,
                        ..ThemeSettings::default()
                    };
                    let theme = settings.theme(scheme);
                    assert_eq!(
                        theme.custom_color_names().count(),
                        0,
                        "expected zero custom tokens for {scheme:?}/{interface_style:?}/glass_panes={glass_panes}"
                    );
                }
            }
        }
    }

    #[test]
    fn palettes_match_design_spec_and_kit_glass_resolves_without_blur_shaders() {
        let dark_glass = ThemeSettings {
            interface_style: InterfaceStyle::Glass,
            glass_panes: false,
            ..ThemeSettings::default()
        }
        .theme(ColorScheme::Dark);
        assert_eq!(
            dark_glass.get(ColorToken::Background),
            rgb(0x0E0E10).with_alpha(0.72)
        );
        assert_eq!(
            dark_glass.get(ColorToken::Surface),
            rgb(0x17171A).with_alpha(0.98)
        );
        assert_eq!(
            dark_glass.get(ColorToken::SurfaceElevated),
            rgb(0xFFFFFF).with_alpha(0.08)
        );
        assert_eq!(
            dark_glass.get(ColorToken::SurfaceHover),
            rgb(0xFFFFFF).with_alpha(0.05)
        );
        assert_eq!(dark_glass.get(ColorToken::SurfaceSelected), rgb(0x26262B));
        assert_eq!(dark_glass.get(ColorToken::Text), rgb(0xE6E6EA));
        assert_eq!(dark_glass.get(ColorToken::TextMuted), rgb(0x8E8E96));
        assert_eq!(dark_glass.get(ColorToken::TextSubtle), rgb(0x5C5C64));

        let dark_glass_panes = ThemeSettings {
            interface_style: InterfaceStyle::Glass,
            glass_panes: true,
            ..ThemeSettings::default()
        }
        .theme(ColorScheme::Dark);
        assert_eq!(
            dark_glass_panes.get(ColorToken::Surface),
            rgb(0x17171A).with_alpha(0.84)
        );

        let dark_classic = ThemeSettings {
            interface_style: InterfaceStyle::Classic,
            glass_panes: true,
            ..ThemeSettings::default()
        }
        .theme(ColorScheme::Dark);
        assert_eq!(dark_classic.get(ColorToken::Background), rgb(0x0E0E10));
        assert_eq!(dark_classic.get(ColorToken::Surface), rgb(0x17171A));
        assert_eq!(dark_classic.get(ColorToken::SurfaceElevated), rgb(0x202024));

        let light_glass = ThemeSettings {
            interface_style: InterfaceStyle::Glass,
            glass_panes: false,
            ..ThemeSettings::default()
        }
        .theme(ColorScheme::Light);
        assert_eq!(
            light_glass.get(ColorToken::Background),
            rgb(0xF2F2F5).with_alpha(0.74)
        );
        assert_eq!(
            light_glass.get(ColorToken::Surface),
            rgb(0xFFFFFF).with_alpha(0.98)
        );
        assert_eq!(
            light_glass.get(ColorToken::SurfaceElevated),
            rgb(0xFFFFFF).with_alpha(0.72)
        );
        assert_eq!(
            light_glass.get(ColorToken::SurfaceHover),
            rgb(0x000000).with_alpha(0.04)
        );
        assert_eq!(
            light_glass.get(ColorToken::SurfaceSelected),
            rgb(0x000000).with_alpha(0.07)
        );
        assert_eq!(light_glass.get(ColorToken::Text), rgb(0x18181B));
        assert_eq!(light_glass.get(ColorToken::TextMuted), rgb(0x6E6E77));
        assert_eq!(light_glass.get(ColorToken::TextSubtle), rgb(0xA1A1AA));

        let light_glass_panes = ThemeSettings {
            interface_style: InterfaceStyle::Glass,
            glass_panes: true,
            ..ThemeSettings::default()
        }
        .theme(ColorScheme::Light);
        assert_eq!(
            light_glass_panes.get(ColorToken::Surface),
            rgb(0xFFFFFF).with_alpha(0.86)
        );

        let light_classic = ThemeSettings {
            interface_style: InterfaceStyle::Classic,
            glass_panes: false,
            ..ThemeSettings::default()
        }
        .theme(ColorScheme::Light);
        assert_eq!(light_classic.get(ColorToken::Background), rgb(0xF2F2F5));
        assert_eq!(light_classic.get(ColorToken::Surface), rgb(0xFFFFFF));
        assert_eq!(
            light_classic.get(ColorToken::SurfaceElevated),
            rgb(0xF4F4F5)
        );

        for theme in [dark_classic, light_classic] {
            assert_eq!(theme.container_of(READING_WIDTH), 720.0);
            assert_eq!(theme.radius_of(RadiusToken::Sm), 4.0);
            assert_eq!(theme.radius_of(RadiusToken::Md), 6.0);
            assert_eq!(theme.radius_of(RadiusToken::Lg), 8.0);
            assert_eq!(theme.radius_of(RadiusToken::Xl), 12.0);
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
    fn defaults_and_window_material_match_spec() {
        let defaults = ThemeSettings::default();
        assert!(!defaults.copy_on_select);
        assert!(!defaults.glass_panes);
        if cfg!(target_os = "macos") {
            assert_eq!(defaults.interface_style, InterfaceStyle::Glass);
            assert_eq!(
                defaults.interface_style.window_material(),
                WindowMaterial::Vibrancy(VibrancyMaterial::UnderWindowBackground)
            );
        } else {
            assert_eq!(defaults.interface_style, InterfaceStyle::Classic);
            assert_eq!(
                defaults.interface_style.window_material(),
                WindowMaterial::Opaque
            );
        }
        assert_eq!(
            InterfaceStyle::Glass.window_material(),
            WindowMaterial::Vibrancy(VibrancyMaterial::UnderWindowBackground)
        );
        assert_eq!(
            InterfaceStyle::Classic.window_material(),
            WindowMaterial::Opaque
        );
    }

    #[test]
    fn preferences_round_trip_and_apply_to_stock_theme() {
        let settings = ThemeSettings {
            appearance: AppearanceMode::Dark,
            interface_style: InterfaceStyle::Glass,
            glass_panes: true,
            ui_font: "Helvetica".into(),
            code_font: "Menlo".into(),
            ui_font_size: 18,
            density: TranscriptDensity::Compact,
            reduce_motion: ReduceMotion::On,
            copy_on_select: true,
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
        assert_eq!(theme.custom_color_names().count(), 0);
        assert!(serde_json::from_str::<ThemeSettings>(r#"{"ui_font_size":0}"#).is_err());
        assert!(serde_json::from_str::<ThemeSettings>(r#"{"unknown":true}"#).is_err());
    }
}
