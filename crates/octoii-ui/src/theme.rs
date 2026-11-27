//! Codex appearance settings and their Octara colors.

use std::{
    collections::HashSet,
    sync::{Mutex, OnceLock},
};

use octara::prelude::{
    BoxShadow, Breakpoint, Color, ColorToken, FontSizeToken, RadiusToken, ShadowToken, TextScale,
    Theme, contrast, rgb,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

pub const SIDEBAR: ColorToken = ColorToken::custom("sidebar");
pub const SELECTED: ColorToken = ColorToken::custom("selected");
pub const WELL: ColorToken = ColorToken::custom("well");
pub const DIFF_ADDED: ColorToken = ColorToken::custom("diff-added");
pub const DIFF_REMOVED: ColorToken = ColorToken::custom("diff-removed");
pub const SKILL: ColorToken = ColorToken::custom("skill");
pub const POPOVER: ColorToken = ColorToken::custom("popover");

pub(crate) const MIN_FONT_SIZE: u16 = 8;
pub(crate) const MAX_FONT_SIZE: u16 = 32;
const DEFAULT_UI_FONT_SIZE: u16 = 13;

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

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReduceMotion {
    #[default]
    System,
    On,
    Off,
}

impl ReduceMotion {
    pub(crate) fn enabled(self, system: bool) -> bool {
        match self {
            Self::System => system,
            Self::On => true,
            Self::Off => false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DiffMarkers {
    #[default]
    Color,
    PlusMinus,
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
    #[serde(flatten)]
    pub(crate) palette: ThemePalette,
    #[serde(default)]
    pub fonts: ThemeFonts,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ThemePalette {
    #[serde(deserialize_with = "deserialize_hex")]
    pub surface: String,
    #[serde(deserialize_with = "deserialize_hex")]
    pub ink: String,
    #[serde(deserialize_with = "deserialize_hex")]
    pub accent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accent_source: Option<String>,
    #[serde(deserialize_with = "deserialize_contrast")]
    pub contrast: u8,
    pub opaque_windows: bool,
    pub semantic_colors: SemanticColors,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ThemeSettings {
    pub appearance: AppearanceMode,
    pub light: CodexThemeSpec,
    pub dark: CodexThemeSpec,
    #[serde(deserialize_with = "deserialize_font_size")]
    pub ui_font_size: u16,
    #[serde(deserialize_with = "deserialize_font_size")]
    pub content_font_size: u16,
    #[serde(deserialize_with = "deserialize_font_size")]
    pub code_font_size: u16,
    pub reduce_motion: ReduceMotion,
    pub separate_modes: bool,
    pub full_width_pages: bool,
    pub diff_markers: DiffMarkers,
}

impl Default for ThemeSettings {
    fn default() -> Self {
        Self {
            appearance: AppearanceMode::System,
            light: ThemePreset::Default.spec(ThemeVariant::Light),
            dark: ThemePreset::Default.spec(ThemeVariant::Dark),
            ui_font_size: DEFAULT_UI_FONT_SIZE,
            content_font_size: 14,
            code_font_size: 12,
            reduce_motion: ReduceMotion::System,
            separate_modes: false,
            full_width_pages: false,
            diff_markers: DiffMarkers::Color,
        }
    }
}

impl ThemeSettings {
    pub fn active(&self, system: ThemeVariant) -> &CodexThemeSpec {
        self.spec(self.appearance.variant(system))
    }

    pub(crate) fn spec(&self, variant: ThemeVariant) -> &CodexThemeSpec {
        match variant {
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

    pub(crate) fn edit_active(
        &mut self,
        system: ThemeVariant,
        mut edit: impl FnMut(&mut CodexThemeSpec),
    ) {
        match (self.separate_modes, self.appearance.variant(system)) {
            (true, ThemeVariant::Light) => edit(&mut self.light),
            (true, ThemeVariant::Dark) => edit(&mut self.dark),
            (false, _) => {
                edit(&mut self.light);
                edit(&mut self.dark);
            }
        }
    }

    pub(crate) fn select_preset(&mut self, preset: ThemePreset, system: ThemeVariant) {
        self.edit_active(system, |spec| *spec = preset.spec(spec.variant));
    }

    pub fn theme(&self, system: ThemeVariant) -> Theme {
        self.active(system).theme_with_ui_size(self.ui_font_size)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ThemePreset {
    Default,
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
        Self::Default,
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
            Self::Default => "Default",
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
            (Self::Default, Light) => ("codex", "#ffffff", "#1a1c1f", "#3a83f7"),
            (Self::Default, Dark) => ("codex", "#181818", "#ffffff", "#3a83f7"),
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
        let (added, removed, skill, contrast) = match (self, variant) {
            (Self::Default, Light) => ("#00a240", "#ba2623", "#924ff7", 45),
            (Self::Default, Dark) => ("#40c977", "#fa423e", "#ad7bf9", 60),
            (_, Light) => ("#1a7f37", "#cf222e", "#7c3aed", 50),
            (_, Dark) => ("#40c977", "#fa423e", "#ad7bf9", 50),
        };
        let (accent_source, opaque_windows) = match self {
            Self::Default => (Some("chatgpt".into()), false),
            _ => (None, true),
        };
        CodexThemeSpec {
            variant,
            code_theme_id: code.into(),
            fonts: ThemeFonts::default(),
            palette: ThemePalette {
                surface: surface.into(),
                ink: ink.into(),
                accent: accent.into(),
                accent_source,
                contrast,
                opaque_windows,
                semantic_colors: SemanticColors {
                    diff_added: added.into(),
                    diff_removed: removed.into(),
                    skill: skill.into(),
                },
            },
        }
    }
}

pub type ThemeParseError = serde_json::Error;

const CODEX_THEME_PREFIX: &str = "codex-theme-v1:";

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClipboardTheme {
    code_theme_id: String,
    theme: ClipboardThemeValues,
    variant: ThemeVariant,
}

#[derive(Serialize, Deserialize)]
struct ClipboardThemeValues {
    #[serde(flatten)]
    palette: ThemePalette,
    #[serde(default, serialize_with = "serialize_clipboard_fonts")]
    fonts: ThemeFonts,
}

fn serialize_clipboard_fonts<S: Serializer>(
    fonts: &ThemeFonts,
    output: S,
) -> Result<S::Ok, S::Error> {
    serde_json::json!({ "code": fonts.code, "ui": fonts.ui }).serialize(output)
}

pub fn parse_codex_theme(input: &str) -> Result<CodexThemeSpec, ThemeParseError> {
    let input = input.trim();
    let imported: ClipboardTheme =
        serde_json::from_str(input.strip_prefix(CODEX_THEME_PREFIX).unwrap_or(input))?;
    Ok(CodexThemeSpec {
        variant: imported.variant,
        code_theme_id: imported.code_theme_id,
        palette: imported.theme.palette,
        fonts: imported.theme.fonts,
    })
}

pub fn export_codex_theme(spec: &CodexThemeSpec) -> String {
    let clipboard = ClipboardTheme {
        code_theme_id: spec.code_theme_id.clone(),
        theme: ClipboardThemeValues {
            palette: spec.palette.clone(),
            fonts: spec.fonts.clone(),
        },
        variant: spec.variant,
    };
    let mut json = serde_json::to_value(clipboard).expect("theme fields are JSON values");
    json.sort_all_objects();
    format!("{CODEX_THEME_PREFIX}{json}")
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

fn deserialize_font_size<'de, D: Deserializer<'de>>(input: D) -> Result<u16, D::Error> {
    let value = u16::deserialize(input)?;
    if !(MIN_FONT_SIZE..=MAX_FONT_SIZE).contains(&value) {
        return Err(de::Error::custom(format!(
            "font size must be between {MIN_FONT_SIZE} and {MAX_FONT_SIZE}"
        )));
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
        let palette = &self.palette;
        let surface = color(&palette.surface);
        let ink = color(&palette.ink);
        let accent = color(&palette.accent);
        let strength = f32::from(palette.contrast.min(100)) / 100.0;
        let dark = self.variant == ThemeVariant::Dark;
        match token {
            ColorToken::Background => {
                let [red, green, blue, _] = surface.components;
                Color::new([
                    red,
                    green,
                    blue,
                    if palette.opaque_windows { 1.0 } else { 0.96 },
                ])
            }
            ColorToken::Surface => surface,
            ColorToken::SurfaceElevated | POPOVER => {
                if dark {
                    mix(surface, ink, 0.065)
                } else {
                    surface
                }
            }
            SIDEBAR => mix(surface, rgb(0x000000), if dark { 0.19 } else { 0.029 }),
            WELL => mix(surface, ink, 0.04 + strength * 0.02),
            ColorToken::SurfaceHover => mix(surface, ink, 0.055 + strength * 0.03),
            ColorToken::SurfacePressed | ColorToken::SurfaceSelected | SELECTED => {
                mix(surface, ink, 0.085 + strength * 0.05)
            }
            ColorToken::Border => mix(surface, ink, 0.065 + strength * 0.09),
            ColorToken::BorderSubtle => mix(surface, ink, 0.04 + strength * 0.06),
            ColorToken::BorderStrong => mix(surface, ink, 0.13 + strength * 0.14),
            ColorToken::Text => ink,
            ColorToken::TextMuted => muted_ink(surface, ink, 0.49 + strength * 0.26),
            ColorToken::TextSubtle => mix(surface, ink, 0.38 + strength * 0.16),
            ColorToken::Accent | ColorToken::Focus | ColorToken::Info => accent,
            ColorToken::Selection => mix(surface, accent, if dark { 0.34 } else { 0.22 }),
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
            ColorToken::Danger | DIFF_REMOVED => color(&palette.semantic_colors.diff_removed),
            ColorToken::Success | DIFF_ADDED => color(&palette.semantic_colors.diff_added),
            SKILL => color(&palette.semantic_colors.skill),
            ColorToken::Custom(_) => octara::model::theme::MISSING,
        }
    }

    pub fn theme(&self) -> Theme {
        self.theme_with_ui_size(DEFAULT_UI_FONT_SIZE)
    }

    fn theme_with_ui_size(&self, ui_font_size: u16) -> Theme {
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
        let scale = f32::from(ui_font_size) / f32::from(DEFAULT_UI_FONT_SIZE);
        let text_step = |size: f32| TextScale::new(size, (size * 1.4).round());
        theme
            .breakpoint(Breakpoint::Medium, 768.0)
            .radius(RadiusToken::Sm, 4.0)
            .radius(RadiusToken::Md, 8.0)
            .radius(RadiusToken::Lg, 12.0)
            .text_scale(FontSizeToken::Xs, text_step(11.0 * scale))
            .text_scale(FontSizeToken::Sm, text_step(13.0 * scale))
            .text_scale(FontSizeToken::Base, text_step(f32::from(ui_font_size)))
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

pub(crate) fn mix(base: Color, tint: Color, strength: f32) -> Color {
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
    fn default_preset_matches_the_official_clipboard_bytes() {
        let light = r##"codex-theme-v1:{"codeThemeId":"codex","theme":{"accent":"#3a83f7","accentSource":"chatgpt","contrast":45,"fonts":{"code":null,"ui":null},"ink":"#1a1c1f","opaqueWindows":false,"semanticColors":{"diffAdded":"#00a240","diffRemoved":"#ba2623","skill":"#924ff7"},"surface":"#ffffff"},"variant":"light"}"##;
        let dark = r##"codex-theme-v1:{"codeThemeId":"codex","theme":{"accent":"#3a83f7","accentSource":"chatgpt","contrast":60,"fonts":{"code":null,"ui":null},"ink":"#ffffff","opaqueWindows":false,"semanticColors":{"diffAdded":"#40c977","diffRemoved":"#fa423e","skill":"#ad7bf9"},"surface":"#181818"},"variant":"dark"}"##;

        let defaults = ThemeSettings::default();
        for (variant, original) in [(ThemeVariant::Light, light), (ThemeVariant::Dark, dark)] {
            let parsed = parse_codex_theme(original).unwrap();
            assert_eq!(parsed, ThemePreset::Default.spec(variant));
            assert_eq!(defaults.active(variant), &parsed);
            assert_eq!(export_codex_theme(&parsed).as_bytes(), original.as_bytes());
        }
    }

    #[test]
    fn presets_round_trip_using_codex_json_fields() {
        for preset in ThemePreset::ALL {
            for variant in [ThemeVariant::Light, ThemeVariant::Dark] {
                let spec = preset.spec(variant);
                let exported = export_codex_theme(&spec);
                let bare = exported.strip_prefix(CODEX_THEME_PREFIX).unwrap();
                let json: serde_json::Value = serde_json::from_str(bare).unwrap();
                assert_eq!(json.as_object().unwrap().len(), 3);
                assert_eq!(json["codeThemeId"], spec.code_theme_id);
                assert_eq!(json["variant"], serde_json::json!(variant));
                assert_eq!(json["theme"]["opaqueWindows"], spec.palette.opaque_windows);
                assert_eq!(
                    json["theme"]["fonts"],
                    serde_json::json!({"code": null, "ui": null})
                );
                assert_eq!(
                    json["theme"]["semanticColors"]["diffAdded"],
                    spec.palette.semantic_colors.diff_added
                );
                assert_eq!(parse_codex_theme(&exported).unwrap(), spec);
                assert_eq!(parse_codex_theme(bare).unwrap(), spec);
            }
        }
    }

    #[test]
    fn imported_accent_source_and_named_fonts_survive_export() {
        let input = r##"codex-theme-v1:{
          "codeThemeId": "codex",
          "theme": {
            "accent": "#3f6d91",
            "accentSource": "custom",
            "contrast": 64,
            "fonts": { "code": "Menlo", "ui": null },
            "ink": "#171717",
            "opaqueWindows": false,
            "semanticColors": {"diffAdded": "#257a4d", "diffRemoved": "#a3383c", "skill": "#6739ba"},
            "surface": "#f8fafc"
          },
          "variant": "light"
        }"##;
        let spec = parse_codex_theme(input).unwrap();
        assert_eq!(spec.palette.accent_source.as_deref(), Some("custom"));
        assert_eq!(spec.fonts.code.as_deref(), Some("Menlo"));
        assert_eq!(spec.fonts.ui, None);
        assert_eq!(parse_codex_theme(&export_codex_theme(&spec)).unwrap(), spec);
    }

    #[test]
    fn stored_preferences_keep_their_flat_per_variant_shape() {
        let settings = ThemeSettings::default();
        let json = serde_json::to_value(&settings).unwrap();
        assert_eq!(json["appearance"], "system");
        assert_eq!(json["dark"]["surface"], "#181818");
        assert_eq!(json["dark"]["codeThemeId"], "codex");
        assert_eq!(json["dark"]["fonts"], serde_json::json!({}));
        assert!(json["dark"].get("theme").is_none());
        assert_eq!(
            serde_json::from_value::<ThemeSettings>(json).unwrap(),
            settings
        );
    }

    #[test]
    fn appearance_preferences_have_safe_defaults_and_validate_sizes() {
        let mut json = serde_json::json!({
            "appearance": "dark",
            "dark": ThemePreset::Nord.spec(ThemeVariant::Dark),
        });
        let saved: ThemeSettings = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(
            (
                saved.ui_font_size,
                saved.content_font_size,
                saved.code_font_size
            ),
            (13, 14, 12)
        );
        assert_eq!(saved.reduce_motion, ReduceMotion::System);
        assert_eq!(saved.diff_markers, DiffMarkers::Color);
        assert!(!saved.separate_modes);
        assert!(!saved.full_width_pages);
        assert_eq!(saved.dark, ThemePreset::Nord.spec(ThemeVariant::Dark));
        json["ui_font_size"] = serde_json::json!(18);
        let saved: ThemeSettings = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(
            saved
                .theme(ThemeVariant::Light)
                .text_scale_of(FontSizeToken::Base)
                .size,
            18.0
        );
        json["code_font_size"] = serde_json::json!(0);
        assert!(serde_json::from_value::<ThemeSettings>(json).is_err());
    }

    #[test]
    fn invalid_colors_and_contrast_are_rejected() {
        let spec = ThemePreset::Default.spec(ThemeVariant::Light);
        let json = export_codex_theme(&spec);
        assert!(parse_codex_theme(&json.replace("#ffffff", "#fff")).is_err());
        assert!(parse_codex_theme(&json.replace("#ba2623", "#ba26zg")).is_err());
        assert!(parse_codex_theme(&json.replace("\"contrast\":45", "\"contrast\":101")).is_err());
    }

    #[test]
    fn paired_presets_and_independent_edits_keep_their_variants() {
        let mut settings = ThemeSettings::default();
        let light = ThemePreset::Nord.spec(ThemeVariant::Light);
        settings.apply(light.clone());
        assert_eq!(settings.active(ThemeVariant::Light), &light);
        assert_eq!(
            settings.active(ThemeVariant::Dark),
            &ThemePreset::Default.spec(ThemeVariant::Dark)
        );
        settings.appearance = AppearanceMode::Light;
        assert_eq!(settings.active(ThemeVariant::Dark), &light);

        settings.select_preset(ThemePreset::Nord, ThemeVariant::Dark);
        assert_eq!(
            (settings.light.variant, settings.dark.variant),
            (ThemeVariant::Light, ThemeVariant::Dark)
        );
        assert_eq!(settings.dark, ThemePreset::Nord.spec(ThemeVariant::Dark));
        settings.edit_active(ThemeVariant::Dark, |spec| spec.palette.contrast = 70);
        assert_eq!(
            (
                settings.light.palette.contrast,
                settings.dark.palette.contrast
            ),
            (70, 70)
        );
        settings.separate_modes = true;
        settings.select_preset(ThemePreset::Default, ThemeVariant::Dark);
        assert_eq!(
            settings.light,
            ThemePreset::Default.spec(ThemeVariant::Light)
        );
        assert_eq!(settings.dark.palette.contrast, 70);
        assert_eq!(settings.dark.palette.surface, "#2e3440");
    }

    #[test]
    fn motion_policies_follow_or_override_the_host_preference() {
        assert!(ReduceMotion::System.enabled(true));
        assert!(!ReduceMotion::System.enabled(false));
        assert!(ReduceMotion::On.enabled(false));
        assert!(!ReduceMotion::Off.enabled(true));
    }

    #[test]
    fn contrast_changes_chrome_and_preserves_imported_semantic_colors() {
        let mut spec = ThemePreset::Default.spec(ThemeVariant::Dark);
        spec.palette.contrast = 0;
        let low = spec.theme();
        spec.palette.contrast = 100;
        spec.palette.opaque_windows = false;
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
