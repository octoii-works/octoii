//! Codex appearance settings and their Octara colors.

use std::{
    collections::HashSet,
    sync::{Mutex, OnceLock},
};

use octara::prelude::{
    BoxShadow, Breakpoint, Color, ColorToken, FontSizeToken, RadiusToken, ShadowToken, Theme,
    contrast, rgb,
};
use serde::{Deserialize, Deserializer, Serialize, de};

pub const SIDEBAR: ColorToken = ColorToken::custom("sidebar");
pub const SELECTED: ColorToken = ColorToken::custom("selected");
pub const WELL: ColorToken = ColorToken::custom("well");
pub const DIFF_ADDED: ColorToken = ColorToken::custom("diff-added");
pub const DIFF_REMOVED: ColorToken = ColorToken::custom("diff-removed");
pub const SKILL: ColorToken = ColorToken::custom("skill");
pub const POPOVER: ColorToken = ColorToken::custom("popover");

const CUSTOM: [ColorToken; 7] = [
    SIDEBAR,
    SELECTED,
    WELL,
    DIFF_ADDED,
    DIFF_REMOVED,
    SKILL,
    POPOVER,
];

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AppearanceMode {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeVariant {
    #[default]
    Light,
    Dark,
}

impl AppearanceMode {
    pub const fn variant(self, system: ThemeVariant) -> ThemeVariant {
        match self {
            Self::System => system,
            Self::Light => ThemeVariant::Light,
            Self::Dark => ThemeVariant::Dark,
        }
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct ThemeFonts {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ui: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SemanticColors {
    #[serde(deserialize_with = "deserialize_hex")]
    pub diff_added: String,
    #[serde(deserialize_with = "deserialize_hex")]
    pub diff_removed: String,
    #[serde(deserialize_with = "deserialize_hex")]
    pub skill: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexThemeSpec {
    pub variant: ThemeVariant,
    pub code_theme_id: String,
    #[serde(deserialize_with = "deserialize_hex")]
    pub surface: String,
    #[serde(deserialize_with = "deserialize_hex")]
    pub ink: String,
    #[serde(deserialize_with = "deserialize_hex")]
    pub accent: String,
    #[serde(deserialize_with = "deserialize_contrast")]
    pub contrast: u8,
    pub opaque_windows: bool,
    #[serde(default)]
    pub fonts: ThemeFonts,
    pub semantic_colors: SemanticColors,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ThemeSettings {
    pub appearance: AppearanceMode,
    pub light: CodexThemeSpec,
    pub dark: CodexThemeSpec,
}

impl Default for ThemeSettings {
    fn default() -> Self {
        Self {
            appearance: AppearanceMode::System,
            light: ThemePreset::Codex.spec(ThemeVariant::Light),
            dark: ThemePreset::Codex.spec(ThemeVariant::Dark),
        }
    }
}

impl ThemeSettings {
    pub fn active(&self, system: ThemeVariant) -> &CodexThemeSpec {
        match self.appearance.variant(system) {
            ThemeVariant::Light => &self.light,
            ThemeVariant::Dark => &self.dark,
        }
    }

    pub fn apply(&mut self, spec: CodexThemeSpec) {
        match spec.variant {
            ThemeVariant::Light => self.light = spec,
            ThemeVariant::Dark => self.dark = spec,
        }
    }

    pub fn theme(&self, system: ThemeVariant) -> Theme {
        self.active(system).theme()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ThemePreset {
    Codex,
    GitHub,
    Linear,
    Notion,
    Dracula,
    Catppuccin,
    Nord,
    TokyoNight,
    Solarized,
}

impl ThemePreset {
    pub const ALL: [Self; 9] = [
        Self::Codex,
        Self::GitHub,
        Self::Linear,
        Self::Notion,
        Self::Dracula,
        Self::Catppuccin,
        Self::Nord,
        Self::TokyoNight,
        Self::Solarized,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::GitHub => "GitHub",
            Self::Linear => "Linear",
            Self::Notion => "Notion",
            Self::Dracula => "Dracula",
            Self::Catppuccin => "Catppuccin",
            Self::Nord => "Nord",
            Self::TokyoNight => "Tokyo Night",
            Self::Solarized => "Solarized",
        }
    }

    pub fn spec(self, variant: ThemeVariant) -> CodexThemeSpec {
        use ThemeVariant::{Dark, Light};
        let (code, surface, ink, accent) = match (self, variant) {
            (Self::Codex, Light) => ("codex-light", "#ffffff", "#171717", "#0169cc"),
            (Self::Codex, Dark) => ("codex-dark", "#181818", "#f3f3f3", "#3898ff"),
            (Self::GitHub, Light) => ("github-light", "#ffffff", "#1f2328", "#0969da"),
            (Self::GitHub, Dark) => ("github-dark", "#0d1117", "#e6edf3", "#58a6ff"),
            (Self::Linear, Light) => ("linear-light", "#ffffff", "#24252a", "#5e6ad2"),
            (Self::Linear, Dark) => ("linear-dark", "#101012", "#eeeeef", "#8a8de7"),
            (Self::Notion, Light) => ("notion-light", "#ffffff", "#37352f", "#0875b8"),
            (Self::Notion, Dark) => ("notion-dark", "#191919", "#e8e8e7", "#5ab5ed"),
            (Self::Dracula, Light) => ("dracula-light", "#fffbeb", "#1f1f1f", "#644ac9"),
            (Self::Dracula, Dark) => ("dracula", "#282a36", "#f8f8f2", "#bd93f9"),
            (Self::Catppuccin, Light) => ("catppuccin-latte", "#eff1f5", "#4c4f69", "#1e66f5"),
            (Self::Catppuccin, Dark) => ("catppuccin-mocha", "#1e1e2e", "#cdd6f4", "#89b4fa"),
            (Self::Nord, Light) => ("nord-light", "#eceff4", "#2e3440", "#4c678d"),
            (Self::Nord, Dark) => ("nord", "#2e3440", "#eceff4", "#88c0d0"),
            (Self::TokyoNight, Light) => ("tokyo-night-day", "#e1e2e7", "#343b58", "#34548a"),
            (Self::TokyoNight, Dark) => ("tokyo-night", "#1a1b26", "#c0caf5", "#7aa2f7"),
            (Self::Solarized, Light) => ("solarized-light", "#fdf6e3", "#435a63", "#176ca1"),
            (Self::Solarized, Dark) => ("solarized-dark", "#002b36", "#b1c3c5", "#48a9e6"),
        };
        let (added, removed, skill) = match variant {
            Light => ("#1a7f37", "#cf222e", "#7c3aed"),
            Dark => ("#40c977", "#fa423e", "#ad7bf9"),
        };
        CodexThemeSpec {
            variant,
            code_theme_id: code.into(),
            surface: surface.into(),
            ink: ink.into(),
            accent: accent.into(),
            contrast: 50,
            opaque_windows: true,
            fonts: ThemeFonts::default(),
            semantic_colors: SemanticColors {
                diff_added: added.into(),
                diff_removed: removed.into(),
                skill: skill.into(),
            },
        }
    }
}

pub type ThemeParseError = serde_json::Error;

pub fn parse_codex_theme(input: &str) -> Result<CodexThemeSpec, ThemeParseError> {
    serde_json::from_str(input)
}

pub fn export_codex_theme(spec: &CodexThemeSpec) -> String {
    serde_json::to_string_pretty(spec).expect("theme fields are JSON values")
}

/// Return the RGB value of the exact hex string used by the interchange format.
pub fn hex_rgb(value: &str) -> Option<Color> {
    let hex = value.strip_prefix('#')?;
    if hex.len() != 6 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(hex, 16).ok().map(rgb)
}

fn deserialize_hex<'de, D: Deserializer<'de>>(input: D) -> Result<String, D::Error> {
    let value = String::deserialize(input)?;
    hex_rgb(&value).ok_or_else(|| de::Error::custom("expected a color in #RRGGBB format"))?;
    Ok(value)
}

fn deserialize_contrast<'de, D: Deserializer<'de>>(input: D) -> Result<u8, D::Error> {
    let value = u8::deserialize(input)?;
    if value > 100 {
        return Err(de::Error::custom("contrast must be between 0 and 100"));
    }
    Ok(value)
}

impl CodexThemeSpec {
    pub(crate) fn ui_family(&self) -> octara::model::theme::Family {
        self.fonts
            .ui
            .as_deref()
            .map_or(octara::model::theme::Family::Sans, |font| {
                octara::model::theme::Family::Named(intern_font(font))
            })
    }

    pub(crate) fn code_family(&self) -> octara::model::theme::Family {
        self.fonts
            .code
            .as_deref()
            .map_or(octara::model::theme::Family::Mono, |font| {
                octara::model::theme::Family::Named(intern_font(font))
            })
    }

    /// Customized colors should be committed only after validating them with [hex_rgb].
    pub fn color(&self, token: ColorToken) -> Color {
        let color = |value: &str| hex_rgb(value).expect("valid theme color");
        let surface = color(&self.surface);
        let ink = color(&self.ink);
        let accent = color(&self.accent);
        let strength = f32::from(self.contrast.min(100)) / 100.0;
        let dark = self.variant == ThemeVariant::Dark;
        match token {
            ColorToken::Background => {
                let [red, green, blue, _] = surface.components;
                Color::new([
                    red,
                    green,
                    blue,
                    if self.opaque_windows { 1.0 } else { 0.96 },
                ])
            }
            ColorToken::Surface => surface,
            POPOVER => {
                if dark {
                    mix(surface, ink, 0.065)
                } else {
                    surface
                }
            }
            SIDEBAR => mix(surface, rgb(0x000000), if dark { 0.19 } else { 0.029 }),
            WELL => mix(surface, ink, 0.04 + strength * 0.02),
            ColorToken::SurfaceHover => mix(surface, ink, 0.055 + strength * 0.03),
            ColorToken::SurfacePressed | SELECTED => mix(surface, ink, 0.085 + strength * 0.05),
            ColorToken::Border => mix(surface, ink, 0.065 + strength * 0.09),
            ColorToken::Text => ink,
            ColorToken::TextMuted => muted_ink(surface, ink, 0.49 + strength * 0.26),
            ColorToken::Accent | ColorToken::Focus => accent,
            ColorToken::AccentHover => {
                let away_from_text = if accent_text(accent) == rgb(0xffffff) {
                    rgb(0x000000)
                } else {
                    rgb(0xffffff)
                };
                mix(accent, away_from_text, 0.10)
            }
            ColorToken::AccentText => accent_text(accent),
            ColorToken::Warning => rgb(if dark { 0xe7b969 } else { 0x8a5611 }),
            ColorToken::Danger | DIFF_REMOVED => color(&self.semantic_colors.diff_removed),
            ColorToken::Success | DIFF_ADDED => color(&self.semantic_colors.diff_added),
            SKILL => color(&self.semantic_colors.skill),
            ColorToken::Custom(_) => octara::model::theme::MISSING,
        }
    }

    pub fn theme(&self) -> Theme {
        let mut theme = match self.variant {
            ThemeVariant::Light => Theme::light(),
            ThemeVariant::Dark => Theme::dark(),
        };
        for token in ColorToken::BUILTIN.into_iter().chain(CUSTOM) {
            theme = theme.color(token, self.color(token));
        }
        if let Some(font) = &self.fonts.ui {
            theme = theme.font_sans(intern_font(font));
        }
        if let Some(font) = &self.fonts.code {
            theme = theme.font_mono(intern_font(font));
        }
        let shadow = BoxShadow::new(
            0.0,
            10.0,
            Color::new([
                0.0,
                0.0,
                0.0,
                if self.variant == ThemeVariant::Dark {
                    0.42
                } else {
                    0.17
                },
            ]),
        )
        .blur_radius(28.0)
        .spread_radius(-9.0);
        theme
            .breakpoint(Breakpoint::Medium, 768.0)
            .radius(RadiusToken::Sm, 4.0)
            .radius(RadiusToken::Md, 8.0)
            .radius(RadiusToken::Lg, 12.0)
            .text_size(FontSizeToken::Xs, 11.0)
            .text_size(FontSizeToken::Sm, 13.0)
            .text_size(FontSizeToken::Base, 14.0)
            .line_height(1.4)
            .shadow(ShadowToken::Lg, vec![shadow])
    }
}

fn muted_ink(surface: Color, ink: Color, mut strength: f32) -> Color {
    let muted = mix(surface, ink, strength);
    if contrast(surface, muted) >= 4.5 {
        return muted;
    }
    let mut readable = 1.0;
    for _ in 0..8 {
        let candidate = f32::midpoint(strength, readable);
        if contrast(surface, mix(surface, ink, candidate)) >= 4.5 {
            readable = candidate;
        } else {
            strength = candidate;
        }
    }
    mix(surface, ink, readable)
}

fn accent_text(accent: Color) -> Color {
    let white = rgb(0xffffff);
    let black = rgb(0x000000);
    if contrast(accent, white) >= contrast(accent, black) {
        white
    } else {
        black
    }
}

fn mix(base: Color, tint: Color, strength: f32) -> Color {
    let [r, g, b, _] = base.components;
    let [tr, tg, tb, _] = tint.components;
    Color::new([
        r + (tr - r) * strength,
        g + (tg - g) * strength,
        b + (tb - b) * strength,
        1.0,
    ])
}

fn intern_font(font: &str) -> &'static str {
    // Octara stores font family names as static strings, so each distinct family is interned once.
    static FONTS: OnceLock<Mutex<HashSet<&'static str>>> = OnceLock::new();
    let mut fonts = FONTS
        .get_or_init(Mutex::default)
        .lock()
        .expect("font registry");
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
    fn presets_round_trip_using_codex_json_fields() {
        for preset in ThemePreset::ALL {
            for variant in [ThemeVariant::Light, ThemeVariant::Dark] {
                let spec = preset.spec(variant);
                let json = export_codex_theme(&spec);
                assert!(json.contains("\"codeThemeId\""));
                assert!(json.contains("\"opaqueWindows\""));
                assert!(json.contains("\"diffAdded\""));
                assert_eq!(parse_codex_theme(&json).unwrap(), spec);
            }
        }
    }

    #[test]
    fn invalid_colors_and_contrast_are_rejected() {
        let spec = ThemePreset::Codex.spec(ThemeVariant::Light);
        let json = export_codex_theme(&spec);
        assert!(parse_codex_theme(&json.replace("#ffffff", "#fff")).is_err());
        assert!(parse_codex_theme(&json.replace("#cf222e", "#cf22zg")).is_err());
        assert!(parse_codex_theme(&json.replace("\"contrast\": 50", "\"contrast\": 101")).is_err());
    }

    #[test]
    fn mode_and_preset_choices_are_independent() {
        let mut settings = ThemeSettings::default();
        let light = ThemePreset::Nord.spec(ThemeVariant::Light);
        settings.apply(light.clone());
        assert_eq!(settings.active(ThemeVariant::Light), &light);
        assert_eq!(
            settings.active(ThemeVariant::Dark),
            &ThemePreset::Codex.spec(ThemeVariant::Dark)
        );
        settings.appearance = AppearanceMode::Light;
        assert_eq!(settings.active(ThemeVariant::Dark), &light);
    }

    #[test]
    fn contrast_changes_chrome_and_preserves_imported_semantic_colors() {
        let mut spec = ThemePreset::Codex.spec(ThemeVariant::Dark);
        spec.contrast = 0;
        let low = spec.theme();
        spec.contrast = 100;
        spec.opaque_windows = false;
        let high = spec.theme();
        let surface = high.get(ColorToken::Surface);
        assert_eq!(surface, rgb(0x181818));
        assert_eq!(high.get(DIFF_ADDED), rgb(0x40c977));
        assert_eq!(high.get(DIFF_REMOVED), rgb(0xfa423e));
        assert_eq!(high.get(SKILL), rgb(0xad7bf9));
        assert!(
            contrast(surface, high.get(ColorToken::Border))
                > contrast(surface, low.get(ColorToken::Border))
        );
        assert!(high.get(ColorToken::Background).components[3] < 1.0);
    }
}
