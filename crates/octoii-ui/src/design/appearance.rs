//! Client-local presentation preferences shared by the shell and Settings.

use octara::prelude::{ColorScheme, Font, Theme, WindowPresentation, rgb};
use serde::{Deserialize, Serialize};

use super::theme::{DesignTheme, Palette, TerminalPalette};
use super::tokens::{SIDEBAR_MAX_WIDTH, SIDEBAR_MIN_WIDTH, SIDEBAR_WIDTH};
pub use super::{
    surfaces::{PaneDensity as PaneStyle, PaneMaterial},
    theme::InterfaceStyle,
};

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ColorSchemePref {
    #[default]
    Auto,
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolbarLayout {
    Above,
    #[default]
    Left,
    Right,
    Below,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalCursorPref {
    #[default]
    Block,
    Bar,
    Underline,
}

pub const TERMINAL_FONT_FAMILIES: [&str; 2] = ["Menlo", "Monaco"];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BuiltinThemePreset {
    pub id: &'static str,
    pub name: &'static str,
    pub scheme: ColorScheme,
    pub background: u32,
    pub foreground: u32,
    pub accent: u32,
    pub selection: u32,
    pub palette: [u32; 8],
}

pub const BUILTIN_LIGHT_THEMES: [BuiltinThemePreset; 4] = [
    BuiltinThemePreset {
        id: "octoii-light",
        name: "Octoii Light",
        scheme: ColorScheme::Light,
        background: 0xffffff,
        foreground: 0x161618,
        accent: 0x0061f6,
        selection: 0xd6e6ff,
        palette: [
            0x2a2b2f, 0xd70015, 0x1f8238, 0xb86b00, 0x0061f6, 0x7c3aed, 0x0d7a8f, 0x5c606a,
        ],
    },
    BuiltinThemePreset {
        id: "alpine-paper",
        name: "Alpine Paper",
        scheme: ColorScheme::Light,
        background: 0xf7f8fa,
        foreground: 0x1c212b,
        accent: 0x3b82f6,
        selection: 0xdbeafe,
        palette: [
            0x334155, 0xdc2626, 0x16a34a, 0xd97706, 0x3b82f6, 0x8b5cf6, 0x0ea5e9, 0x64748b,
        ],
    },
    BuiltinThemePreset {
        id: "warm-linen",
        name: "Warm Linen",
        scheme: ColorScheme::Light,
        background: 0xf9f3e5,
        foreground: 0x2e261f,
        accent: 0xc25d29,
        selection: 0xeedcc2,
        palette: [
            0x44362c, 0xb8382c, 0x4b7740, 0xb67b1d, 0x3d6d99, 0x875480, 0x2e7a74, 0x796859,
        ],
    },
    BuiltinThemePreset {
        id: "coastal-mist",
        name: "Coastal Mist",
        scheme: ColorScheme::Light,
        background: 0xedf4f6,
        foreground: 0x172a30,
        accent: 0x0f766e,
        selection: 0xcce4e8,
        palette: [
            0x29434b, 0xc73e4b, 0x1f7a5c, 0xa87124, 0x1c6ea4, 0x6d54a0, 0x0f766e, 0x587179,
        ],
    },
];

pub const BUILTIN_DARK_THEMES: [BuiltinThemePreset; 4] = [
    BuiltinThemePreset {
        id: "octoii-dark",
        name: "Octoii Dark",
        scheme: ColorScheme::Dark,
        background: 0x18181a,
        foreground: 0xf2f2f4,
        accent: 0x0a84ff,
        selection: 0x223a5e,
        palette: [
            0x6c6c73, 0xff453a, 0x30d158, 0xff9f0a, 0x0a84ff, 0xbf5af2, 0x64d2ff, 0xd1d1d6,
        ],
    },
    BuiltinThemePreset {
        id: "abyssal-navy",
        name: "Abyssal Navy",
        scheme: ColorScheme::Dark,
        background: 0x0f1824,
        foreground: 0xe3eef7,
        accent: 0x2dd4bf,
        selection: 0x1f364d,
        palette: [
            0x5c748c, 0xf4727e, 0x34d399, 0xfbbf24, 0x38bdf8, 0xa78bfa, 0x2dd4bf, 0xcbd9e6,
        ],
    },
    BuiltinThemePreset {
        id: "basalt-slate",
        name: "Basalt Slate",
        scheme: ColorScheme::Dark,
        background: 0x1c1f24,
        foreground: 0xe8eaee,
        accent: 0x6ee7b7,
        selection: 0x2d3540,
        palette: [
            0x6b7280, 0xf87171, 0x6ee7b7, 0xfcd34d, 0x60a5fa, 0xc084fc, 0x67e8f9, 0xd1d5db,
        ],
    },
    BuiltinThemePreset {
        id: "amber-dusk",
        name: "Amber Dusk",
        scheme: ColorScheme::Dark,
        background: 0x1e1914,
        foreground: 0xf3e8dc,
        accent: 0xf59e0b,
        selection: 0x3d3022,
        palette: [
            0x7c6a58, 0xe86c5a, 0x86c077, 0xf59e0b, 0x7da4d4, 0xc48bb8, 0x68b7ad, 0xdfd0be,
        ],
    },
];

pub fn builtin_themes(scheme: ColorScheme) -> &'static [BuiltinThemePreset] {
    match scheme {
        ColorScheme::Light => &BUILTIN_LIGHT_THEMES,
        ColorScheme::Dark => &BUILTIN_DARK_THEMES,
    }
}

pub fn find_builtin_theme(scheme: ColorScheme, id: &str) -> Option<&'static BuiltinThemePreset> {
    builtin_themes(scheme).iter().find(|preset| preset.id == id)
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct ClientAppearancePrefs {
    pub color_scheme: ColorSchemePref,
    pub interface_style: InterfaceStyle,
    pub tint_with_theme: bool,
    pub pane_material: PaneMaterial,
    pub toolbar_layout: ToolbarLayout,
    pub pane_style: PaneStyle,
    pub hover_tool_headers: bool,
    pub sidebar_width: u16,
    pub light_theme_id: String,
    pub dark_theme_id: String,
    pub ui_font_size: u8,
    pub terminal_font_size: u8,
    pub terminal_font_family: Option<String>,
    pub terminal_line_height: u16,
    pub terminal_cursor: TerminalCursorPref,
    pub terminal_scrollback: u32,
    pub terminal_activity: bool,
    pub extended_theme_palette: bool,
    pub imported_light: Option<ImportedTheme>,
    pub imported_dark: Option<ImportedTheme>,
}

/// Window-local preferences available to mounted terminal carriers.
pub struct TerminalAppearanceKey;

impl octara::prelude::EnvKey for TerminalAppearanceKey {
    type Value = octara::prelude::ReadSignal<ClientAppearancePrefs>;
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ImportedTheme {
    pub name: String,
    pub background: u32,
    pub foreground: u32,
    pub selection: Option<u32>,
    pub palette: [u32; 16],
}

impl Default for ClientAppearancePrefs {
    fn default() -> Self {
        Self {
            color_scheme: ColorSchemePref::Auto,
            interface_style: InterfaceStyle::Glass,
            tint_with_theme: true,
            pane_material: PaneMaterial::Opaque,
            toolbar_layout: ToolbarLayout::Left,
            pane_style: PaneStyle::Comfortable,
            hover_tool_headers: false,
            sidebar_width: SIDEBAR_WIDTH as u16,
            light_theme_id: "octoii-light".into(),
            dark_theme_id: "octoii-dark".into(),
            ui_font_size: 13,
            terminal_font_size: 13,
            terminal_font_family: None,
            terminal_line_height: 100,
            terminal_cursor: TerminalCursorPref::Block,
            terminal_scrollback: 4000,
            terminal_activity: true,
            extended_theme_palette: false,
            imported_light: None,
            imported_dark: None,
        }
    }
}

impl ClientAppearancePrefs {
    pub const fn design_theme(&self, system: ColorScheme) -> DesignTheme {
        let scheme = match self.color_scheme {
            ColorSchemePref::Auto => system,
            ColorSchemePref::Light => ColorScheme::Light,
            ColorSchemePref::Dark => ColorScheme::Dark,
        };
        DesignTheme::new(scheme, self.interface_style)
    }

    pub fn normalize(&mut self) {
        self.sidebar_width = self
            .sidebar_width
            .clamp(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH)
            & !1;
        self.ui_font_size = self.ui_font_size.clamp(10, 24);
        self.terminal_font_size = self.terminal_font_size.clamp(10, 32);
        self.terminal_line_height = self.terminal_line_height.clamp(80, 160);
        self.terminal_scrollback = self.terminal_scrollback.clamp(100, 10_000);
        if self
            .terminal_font_family
            .as_deref()
            .is_some_and(|name| !TERMINAL_FONT_FAMILIES.contains(&name))
        {
            self.terminal_font_family = None;
        }
        for theme in [&mut self.imported_light, &mut self.imported_dark]
            .into_iter()
            .flatten()
        {
            theme.name = theme
                .name
                .chars()
                .filter(|ch| !ch.is_control())
                .take(64)
                .collect();
            theme.background &= 0xffffff;
            theme.foreground &= 0xffffff;
            theme.selection = theme.selection.map(|value| value & 0xffffff);
            for color in &mut theme.palette {
                *color &= 0xffffff;
            }
        }
        let valid_light = (self.imported_light.is_some()
            && self.light_theme_id == "imported-light")
            || find_builtin_theme(ColorScheme::Light, &self.light_theme_id).is_some();
        if !valid_light {
            self.light_theme_id = "octoii-light".into();
        }
        let valid_dark = (self.imported_dark.is_some() && self.dark_theme_id == "imported-dark")
            || find_builtin_theme(ColorScheme::Dark, &self.dark_theme_id).is_some();
        if !valid_dark {
            self.dark_theme_id = "octoii-dark".into();
        }
    }

    pub fn terminal_font_name(&self) -> Option<&'static str> {
        let selected = self.terminal_font_family.as_deref()?;
        TERMINAL_FONT_FAMILIES
            .into_iter()
            .find(|name| *name == selected)
    }

    pub fn current_import(&self, scheme: ColorScheme) -> Option<&ImportedTheme> {
        match scheme {
            ColorScheme::Light if self.light_theme_id == "imported-light" => {
                self.imported_light.as_ref()
            }
            ColorScheme::Dark if self.dark_theme_id == "imported-dark" => {
                self.imported_dark.as_ref()
            }
            _ => None,
        }
    }

    pub fn current_builtin(&self, scheme: ColorScheme) -> Option<&'static BuiltinThemePreset> {
        let id = match scheme {
            ColorScheme::Light => self.light_theme_id.as_str(),
            ColorScheme::Dark => self.dark_theme_id.as_str(),
        };
        find_builtin_theme(scheme, id)
    }

    pub fn appearance(&self, system: ColorScheme) -> Theme {
        let design = self.design_theme(system);
        let mut theme = design.octara_theme();
        let ratio = f32::from(self.ui_font_size) / 13.;
        for role in [
            Font::Caption,
            Font::Subheadline,
            Font::Body,
            Font::Headline,
            Font::Title3,
            Font::Title2,
            Font::Title1,
            Font::LargeTitle,
        ] {
            let mut scale = theme.text_scale_of(role);
            scale.size *= ratio;
            scale.line_height *= ratio;
            theme = theme.text_scale(role, scale);
        }
        if self.tint_with_theme {
            if let Some(imported) = self.current_import(design.scheme) {
                theme = theme.with_accent(rgb(imported.palette[4]).discard_alpha().convert());
            } else if let Some(preset) = self.current_builtin(design.scheme)
                && preset.id != "octoii-light"
                && preset.id != "octoii-dark"
            {
                theme = theme.with_accent(rgb(preset.accent).discard_alpha().convert());
            }
        }
        theme
    }

    pub fn terminal_palette(&self, system: ColorScheme) -> TerminalPalette {
        let design = self.design_theme(system);
        let mut palette = design.pack().terminal_palette(design.scheme);
        if let Some(imported) = self.current_import(design.scheme) {
            palette.background = rgb(imported.background);
            palette.foreground = rgb(imported.foreground);
            palette.ansi = imported.palette.map(rgb);
            if let Some(selection) = imported.selection {
                palette.selection = rgb(selection);
            }
        } else if let Some(preset) = self.current_builtin(design.scheme)
            && preset.id != "octoii-light"
            && preset.id != "octoii-dark"
        {
            palette.background = rgb(preset.background);
            palette.foreground = rgb(preset.foreground);
            palette.selection = rgb(preset.selection);
            palette.ansi = std::array::from_fn(|index| rgb(preset.palette[index % 8]));
        }
        palette
    }

    pub fn presentation(&self, system: ColorScheme, title: &str) -> WindowPresentation {
        let design = self.design_theme(system);
        WindowPresentation {
            title: title.into(),
            theme: self.appearance(system),
            material: design.window_material(),
            ..WindowPresentation::default()
        }
    }

    pub fn preview_palette(&self, scheme: ColorScheme) -> Palette {
        let mut palette = DesignTheme::new(scheme, self.interface_style).palette();
        if let Some(theme) = self.current_import(scheme) {
            palette.l1 = rgb(theme.background);
            palette.text = rgb(theme.foreground);
        }
        palette
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_explicit_edges_survive_serialization() {
        let default: ClientAppearancePrefs = serde_json::from_str("{}").unwrap();
        assert_eq!(default.toolbar_layout, ToolbarLayout::Left);
        assert_eq!(
            default.design_theme(ColorScheme::Dark).scheme,
            ColorScheme::Dark
        );
        for edge in [
            ToolbarLayout::Above,
            ToolbarLayout::Left,
            ToolbarLayout::Right,
            ToolbarLayout::Below,
        ] {
            let prefs = ClientAppearancePrefs {
                toolbar_layout: edge,
                color_scheme: ColorSchemePref::Light,
                sidebar_width: 251,
                terminal_font_size: 255,
                ..default.clone()
            };
            let mut restored: ClientAppearancePrefs =
                serde_json::from_slice(&serde_json::to_vec(&prefs).unwrap()).unwrap();
            restored.normalize();
            assert_eq!(restored.toolbar_layout, edge);
            assert_eq!(
                restored.design_theme(ColorScheme::Dark).scheme,
                ColorScheme::Light
            );
            assert_eq!(restored.sidebar_width, 250);
            assert_eq!(restored.terminal_font_size, 32);
        }
    }
}
