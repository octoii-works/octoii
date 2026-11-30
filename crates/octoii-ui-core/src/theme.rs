//! Codex appearance settings and their Octara colors.

use std::{
    collections::HashSet,
    sync::{Mutex, OnceLock},
};

use octara::model::theme::TerminalBorder;
use octara::prelude::{
    Breakpoint, Color, ColorScheme, ColorToken, Curve, Density, FontSizeToken, MaterialStyle,
    MaterialToken, Motion, MotionToken, OklchColor, RadiusToken, ShadowToken, Spring, Store,
    TextScale, Theme, ThemePack, ThemePatch, ThemeTokenOverlay, VibrancyMaterial, WindowMaterial,
    oklch, rgb,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};

pub const SIDEBAR: ColorToken = ColorToken::custom("sidebar");
pub const WELL: ColorToken = ColorToken::custom("well");
pub const DIFF_ADDED: ColorToken = ColorToken::custom("diff-added");
pub const DIFF_REMOVED: ColorToken = ColorToken::custom("diff-removed");
pub const SKILL: ColorToken = ColorToken::custom("skill");

pub const MIN_FONT_SIZE: u16 = 8;
pub const MAX_FONT_SIZE: u16 = 32;
const DEFAULT_UI_FONT_SIZE: u16 = 13;

static LIGHT_TOKENS: ThemeTokenOverlay = workbench_tokens(rgb(0xf9f9f9));
static DARK_TOKENS: ThemeTokenOverlay = workbench_tokens(rgb(0x1d1d1d));

const fn workbench_tokens(fallback: Color) -> ThemeTokenOverlay {
    // Kit popups and Octara tooltips request glass by default. Explicit fills
    // still resolve through the active theme palette.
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
        .with_motion(
            MotionToken::Tactile,
            Motion::all(Curve::Spring(Spring::SNAP)),
        )
        .with_motion(
            MotionToken::Snappy,
            Motion::all(Curve::Spring(Spring::SETTLE)),
        )
        .with_motion(
            MotionToken::Smooth,
            Motion::all(Curve::Spring(Spring::REFLOW)),
        )
}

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

impl From<ColorScheme> for ThemeVariant {
    fn from(scheme: ColorScheme) -> Self {
        match scheme {
            ColorScheme::Light => Self::Light,
            ColorScheme::Dark => Self::Dark,
        }
    }
}

impl From<ThemeVariant> for ColorScheme {
    fn from(variant: ThemeVariant) -> Self {
        match variant {
            ThemeVariant::Light => Self::Light,
            ThemeVariant::Dark => Self::Dark,
        }
    }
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
    pub fn enabled(self, system: bool) -> bool {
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

#[derive(Serialize, Deserialize)]
#[serde(remote = "Density", rename_all = "kebab-case")]
enum ThemeDensity {
    Compact,
    Default,
    Comfortable,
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

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Store)]
#[serde(rename_all = "camelCase")]
pub struct CodexThemeSpec {
    pub variant: ThemeVariant,
    pub code_theme_id: String,
    #[serde(flatten)]
    #[store(nested)]
    pub palette: ThemePalette,
    #[serde(default)]
    pub fonts: ThemeFonts,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Store)]
#[serde(rename_all = "camelCase")]
pub struct ThemePalette {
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

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, Store)]
#[serde(default)]
pub struct ThemeSettings {
    pub appearance: AppearanceMode,
    #[store(nested)]
    pub light: CodexThemeSpec,
    #[store(nested)]
    pub dark: CodexThemeSpec,
    #[serde(deserialize_with = "deserialize_font_size")]
    pub ui_font_size: u16,
    #[serde(deserialize_with = "deserialize_font_size")]
    pub content_font_size: u16,
    #[serde(deserialize_with = "deserialize_font_size")]
    pub code_font_size: u16,
    #[serde(with = "ThemeDensity")]
    pub density: Density,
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
            density: Density::Default,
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

    pub fn spec(&self, variant: ThemeVariant) -> &CodexThemeSpec {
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

    pub fn edit_active(&mut self, active: ThemeVariant, mut edit: impl FnMut(&mut CodexThemeSpec)) {
        match (self.separate_modes, active) {
            (true, ThemeVariant::Light) => edit(&mut self.light),
            (true, ThemeVariant::Dark) => edit(&mut self.dark),
            (false, _) => {
                edit(&mut self.light);
                edit(&mut self.dark);
            }
        }
    }

    pub fn select_preset(&mut self, preset: ThemePreset, active: ThemeVariant) {
        self.edit_active(active, |spec| *spec = preset.spec(spec.variant));
    }

    pub fn theme(&self, system: ThemeVariant) -> Theme {
        ThemePack::theme(self, self.appearance.variant(system).into())
    }
}

impl ThemePack for ThemeSettings {
    fn theme(&self, scheme: ColorScheme) -> Theme {
        self.spec(scheme.into()).resolved_theme(
            self.ui_font_size,
            self.density,
            self.reduce_motion.enabled(false),
        )
    }
}

impl ThemeVariant {
    pub fn spec_store(self, settings: Store<ThemeSettings>) -> Store<CodexThemeSpec> {
        match self {
            Self::Light => settings.light(),
            Self::Dark => settings.dark(),
        }
    }
}

pub fn window_material(opaque_windows: bool) -> WindowMaterial {
    if opaque_windows {
        WindowMaterial::Opaque
    } else {
        WindowMaterial::Vibrancy(VibrancyMaterial::Sidebar)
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
        CodexThemeSpec {
            variant,
            code_theme_id: code.into(),
            fonts: ThemeFonts::default(),
            palette: ThemePalette {
                surface: surface.into(),
                ink: ink.into(),
                accent: accent.into(),
                accent_source: (self == Self::Default).then(|| "chatgpt".into()),
                contrast,
                opaque_windows: true,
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
    pub fn theme(&self) -> Theme {
        self.resolved_theme(DEFAULT_UI_FONT_SIZE, Density::Default, false)
    }

    pub(crate) fn resolved_theme(
        &self,
        ui_font_size: u16,
        density: Density,
        reduced_motion: bool,
    ) -> Theme {
        let tokens = match self.variant {
            ThemeVariant::Light => &LIGHT_TOKENS,
            ThemeVariant::Dark => &DARK_TOKENS,
        };
        let mut theme = self
            .palette_theme()
            .with_density(density)
            .with_token_overlay(tokens);
        if let Some(font) = &self.fonts.ui {
            theme = theme.font_sans(intern_font(font));
        }
        if let Some(font) = &self.fonts.code {
            theme = theme.font_mono(intern_font(font));
        }

        let size = f32::from(ui_font_size);
        let scale = size / f32::from(DEFAULT_UI_FONT_SIZE);
        let text_step = |size: f32| TextScale::new(size, (size * 1.4).round());
        let theme = theme
            .breakpoint(Breakpoint::Medium, 768.0)
            .radius(RadiusToken::Sm, 4.0)
            .radius(RadiusToken::Md, 6.0)
            .radius(RadiusToken::Lg, 6.0)
            .text_scale(FontSizeToken::Xs, text_step(11.0 * scale))
            .text_scale(FontSizeToken::Sm, text_step(size))
            .text_scale(FontSizeToken::Base, text_step(size))
            .line_height(1.4)
            .shadow(ShadowToken::Xs2, [])
            .shadow(ShadowToken::Xs, [])
            .shadow(ShadowToken::Sm, [])
            .shadow(ShadowToken::Md, [])
            .shadow(ShadowToken::Lg, [])
            .shadow(ShadowToken::Xl, [])
            .shadow(ShadowToken::Xl2, []);
        if reduced_motion {
            ThemePatch::default().motion_scale(0.0).resolve(&theme).0
        } else {
            theme
        }
    }

    fn palette_theme(&self) -> Theme {
        use ColorToken::*;

        let color = |value: &str| hex_rgb(value).expect("valid theme color");
        let palette = &self.palette;
        let surface = color(&palette.surface);
        let raw_ink = color(&palette.ink);
        let accent = color(&palette.accent);
        let added = color(&palette.semantic_colors.diff_added);
        let removed = color(&palette.semantic_colors.diff_removed);
        let skill = color(&palette.semantic_colors.skill);
        let strength = f32::from(palette.contrast.min(100)) / 100.0;
        let ink = readable_ink(surface, raw_ink, 75.0);
        let tint = |amount| mix(surface, ink, amount);
        let text_tint = |amount, minimum| ink_at_contrast(surface, surface, ink, amount, minimum);
        let dark = self.variant == ThemeVariant::Dark;
        let base = match self.variant {
            ThemeVariant::Light => Theme::light(),
            ThemeVariant::Dark => Theme::dark(),
        };
        let theme = base
            .color(Surface, surface)
            .with_accent(accent.discard_alpha().convert());

        let colors = [
            (
                Background,
                surface.with_alpha(if palette.opaque_windows { 1.0 } else { 0.96 }),
            ),
            (SurfaceElevated, tint(0.025)),
            (
                SIDEBAR,
                mix(surface, rgb(0x000000), if dark { 0.19 } else { 0.029 }),
            ),
            (WELL, tint(0.04 + strength * 0.02)),
            (SurfaceHover, tint(0.055 + strength * 0.03)),
            (SurfacePressed, tint(0.085 + strength * 0.05)),
            (SurfaceSelected, tint(0.085 + strength * 0.05)),
            (Border, tint(0.065 + strength * 0.09)),
            (BorderSubtle, tint(0.04 + strength * 0.06)),
            (BorderStrong, tint(0.13 + strength * 0.14)),
            (Text, ink),
            (TextMuted, text_tint(0.49 + strength * 0.26, 60.0)),
            (TextSubtle, text_tint(0.38 + strength * 0.16, 45.0)),
            (Focus, theme.get(Accent)),
            (
                Selection,
                mix(surface, accent, if dark { 0.34 } else { 0.22 }),
            ),
            (Info, readable_ink(surface, accent, 60.0)),
            (
                Warning,
                readable_ink(surface, rgb(if dark { 0xe7b969 } else { 0x8a5611 }), 60.0),
            ),
            (Danger, readable_ink(surface, removed, 60.0)),
            (Success, readable_ink(surface, added, 60.0)),
            (DIFF_ADDED, added),
            (DIFF_REMOVED, removed),
            (SKILL, skill),
        ];
        colors
            .into_iter()
            .fold(theme, |theme, (token, value)| theme.color(token, value))
    }
}

fn readable_ink(surface: Color, source: Color, minimum: f64) -> Color {
    if apca_contrast(source, surface) >= minimum {
        return source;
    }
    let black = rgb(0x000000);
    let white = rgb(0xffffff);
    let endpoint = if apca_contrast(black, surface) >= apca_contrast(white, surface) {
        black
    } else {
        white
    };
    ink_at_contrast(surface, source, endpoint, 0.0, minimum)
}

fn ink_at_contrast(surface: Color, from: Color, to: Color, mut amount: f32, minimum: f64) -> Color {
    let candidate = mix(from, to, amount);
    if apca_contrast(candidate, surface) >= minimum {
        return candidate;
    }
    if apca_contrast(to, surface) < minimum {
        return to;
    }
    let mut passing = 1.0;
    for _ in 0..12 {
        let midpoint = amount.midpoint(passing);
        if apca_contrast(mix(from, to, midpoint), surface) >= minimum {
            passing = midpoint;
        } else {
            amount = midpoint;
        }
    }
    mix(from, to, passing)
}

// APCA 0.0.98G-4g for sRGB surfaces. Octara uses the same metric in its accent resolver.
fn apca_contrast(text: Color, background: Color) -> f64 {
    let luminance = |color: Color| {
        let weights = [0.212_672_9, 0.715_152_2, 0.072_175_0];
        let [red, green, blue, _] = color.components;
        let y: f64 = [red, green, blue]
            .into_iter()
            .zip(weights)
            .map(|(channel, weight)| f64::from(channel).powf(2.4) * weight)
            .sum();
        y + (0.022 - y).max(0.0).powf(1.414)
    };
    let text = luminance(text);
    let background = luminance(background);
    if (background - text).abs() < 0.0005 {
        return 0.0;
    }
    let score = 1.14
        * if background > text {
            background.powf(0.56) - text.powf(0.57)
        } else {
            text.powf(0.62) - background.powf(0.65)
        };
    if score < 0.1 {
        0.0
    } else {
        (score - 0.027) * 100.0
    }
}

fn mix(from: Color, to: Color, amount: f32) -> Color {
    // Preserve exact source bytes at the endpoints of the OKLCH interpolation.
    if amount == 0.0 {
        return from;
    }
    if amount == 1.0 {
        return to;
    }
    let from: OklchColor = from.discard_alpha().convert();
    let to: OklchColor = to.discard_alpha().convert();
    let [lightness, chroma, hue] = from.components;
    let [target_lightness, target_chroma, target_hue] = to.components;
    let lerp = |start, end| start + (end - start) * amount;
    let hue = if chroma < 1e-6 { target_hue } else { hue };
    let target_hue = if target_chroma < 1e-6 {
        hue
    } else {
        target_hue
    };
    let hue_delta = (target_hue - hue + 180.0).rem_euclid(360.0) - 180.0;
    let rgb: Color = oklch(
        lerp(lightness, target_lightness),
        lerp(chroma, target_chroma),
        hue + hue_delta * amount,
    )
    .with_alpha(1.0)
    .convert();
    rgb.map(|r, g, b, a| [r.clamp(0.0, 1.0), g.clamp(0.0, 1.0), b.clamp(0.0, 1.0), a])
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
    fn official_clipboard_samples_round_trip() {
        let light = r##"codex-theme-v1:{"codeThemeId":"codex","theme":{"accent":"#3a83f7","accentSource":"chatgpt","contrast":45,"fonts":{"code":null,"ui":null},"ink":"#1a1c1f","opaqueWindows":false,"semanticColors":{"diffAdded":"#00a240","diffRemoved":"#ba2623","skill":"#924ff7"},"surface":"#ffffff"},"variant":"light"}"##;
        let dark = r##"codex-theme-v1:{"codeThemeId":"codex","theme":{"accent":"#3a83f7","accentSource":"chatgpt","contrast":60,"fonts":{"code":null,"ui":null},"ink":"#ffffff","opaqueWindows":false,"semanticColors":{"diffAdded":"#40c977","diffRemoved":"#fa423e","skill":"#ad7bf9"},"surface":"#181818"},"variant":"dark"}"##;

        for (variant, original) in [(ThemeVariant::Light, light), (ThemeVariant::Dark, dark)] {
            let parsed = parse_codex_theme(original).unwrap();
            assert_eq!(export_codex_theme(&parsed).as_bytes(), original.as_bytes());
            let mut preset = ThemePreset::Default.spec(variant);
            preset.palette.opaque_windows = false;
            assert_eq!(parsed, preset);
        }
    }

    #[test]
    fn workbench_materials_resolve_to_matte_in_both_schemes() {
        let defaults = ThemeSettings::default();
        for variant in [ThemeVariant::Light, ThemeVariant::Dark] {
            let spec = defaults.active(variant);
            assert!(spec.palette.opaque_windows);
            let theme = defaults.theme(variant);
            assert_eq!(theme.get(ColorToken::Background).components[3], 1.0);
            assert_eq!(
                MaterialToken::Elevated
                    .resolve(&theme, false, false)
                    .fallback,
                theme.get(ColorToken::SurfaceElevated)
            );
            for token in [
                MaterialToken::GlassThin,
                MaterialToken::GlassRegular,
                MaterialToken::GlassThick,
                MaterialToken::GlassChrome,
            ] {
                let material = token.resolve(&theme, false, false);
                assert_eq!(material.fallback.components[3], 1.0);
                assert!(material.backdrop.is_none());
            }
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
        let settings = ThemeSettings {
            density: Density::Compact,
            ..ThemeSettings::default()
        };
        let json = serde_json::to_value(&settings).unwrap();
        assert_eq!(json["appearance"], "system");
        assert_eq!(json["density"], "compact");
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
        assert_eq!(saved.density, Density::Default);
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

        let active = settings.appearance.variant(ThemeVariant::Dark);
        settings.select_preset(ThemePreset::Nord, active);
        assert_eq!(
            (settings.light.variant, settings.dark.variant),
            (ThemeVariant::Light, ThemeVariant::Dark)
        );
        assert_eq!(settings.dark, ThemePreset::Nord.spec(ThemeVariant::Dark));
        settings.edit_active(active, |spec| spec.palette.contrast = 70);
        assert_eq!(
            (
                settings.light.palette.contrast,
                settings.dark.palette.contrast
            ),
            (70, 70)
        );
        settings.separate_modes = true;
        settings.select_preset(ThemePreset::Default, active);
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
    fn theme_pack_resolves_the_requested_scheme_density_and_motion() {
        let mut settings = ThemeSettings {
            appearance: AppearanceMode::Dark,
            density: Density::Comfortable,
            ..ThemeSettings::default()
        };
        let light = ThemePack::theme(&settings, ColorScheme::Light);
        let dark = settings.theme(ThemeVariant::Light);
        assert_eq!(light.scheme, ColorScheme::Light);
        assert_eq!(dark.scheme, ColorScheme::Dark);
        assert_eq!(light.density(), Density::Comfortable);
        assert_eq!(light.spacing_step(), 5.0);
        assert_eq!(
            light.motion_of(MotionToken::Snappy, false, false).layout,
            Curve::Spring(Spring::SETTLE)
        );
        assert_eq!(
            light.motion_of(MotionToken::Snappy, true, false),
            Motion::NONE
        );
        settings.reduce_motion = ReduceMotion::On;
        let reduced = settings.theme(ThemeVariant::Light);
        assert_eq!(
            reduced.motion_of(MotionToken::Snappy, false, false),
            Motion::NONE
        );
        assert_eq!(
            reduced.motion_of(MotionToken::Color, false, false),
            Motion::NONE
        );
    }

    #[test]
    fn themes_resolve_text_and_accent_states_at_perceptual_contrast_targets() {
        let settings = ThemeSettings::default();
        for variant in [ThemeVariant::Light, ThemeVariant::Dark] {
            let mut spec = settings.spec(variant).clone();
            spec.palette.ink = spec.palette.surface.clone();
            spec.palette.accent = "#777777".to_owned();
            let theme = spec.theme();
            let surface = theme.get(ColorToken::Surface);
            for (token, minimum) in [
                (ColorToken::Text, 75.0),
                (ColorToken::TextMuted, 60.0),
                (ColorToken::TextSubtle, 45.0),
            ] {
                assert!(
                    apca_contrast(theme.get(token), surface) >= minimum,
                    "{variant:?} {token:?}"
                );
            }
            let accent_text = theme.get(ColorToken::AccentText);
            for token in [
                ColorToken::Accent,
                ColorToken::AccentHover,
                ColorToken::AccentPressed,
            ] {
                assert!(
                    apca_contrast(accent_text, theme.get(token)) >= 60.0,
                    "{variant:?} {token:?}"
                );
            }
            assert_eq!(parse_codex_theme(&export_codex_theme(&spec)).unwrap(), spec);
        }
    }

    #[test]
    fn perceptual_contrast_matches_srgb_reference_endpoints() {
        let black = rgb(0x000000);
        let white = rgb(0xffffff);
        assert!((apca_contrast(black, white) - 106.04).abs() < 0.01);
        assert!((apca_contrast(white, black) - 107.88).abs() < 0.01);
        assert_eq!(apca_contrast(white, white), 0.0);
    }

    #[test]
    fn contrast_changes_chrome_and_preserves_imported_semantic_colors() {
        use octara::prelude::contrast;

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
