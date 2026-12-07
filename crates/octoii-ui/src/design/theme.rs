//! Color and depth for the portable Octoii theme pack.

pub use octara::prelude::ColorScheme;
use octara::prelude::{
    BoxShadow, Color, ColorToken, El, Material, OklchColor, RadiusToken, Theme, ThemePack,
    VibrancyMaterial, WindowMaterial, oklch, rgb,
};

use super::tokens::{PANE_RADIUS, Z0, Z1, Z2};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InterfaceStyle {
    #[default]
    Glass,
    Classic,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DesignTheme {
    pub scheme: ColorScheme,
    pub style: InterfaceStyle,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    pub l0: Color,
    pub l1: Color,
    pub l2: Color,
    pub hover: Color,
    pub selected: Color,
    pub pressed: Color,
    pub text: Color,
    pub muted: Color,
    pub subtle: Color,
    pub accent: Color,
    pub on_accent: Color,
    pub success: Color,
    pub warning: Color,
    pub danger: Color,
}

const LIGHT: Palette = Palette {
    l0: rgb(0xf0f1f3),
    l1: rgb(0xffffff),
    l2: rgb(0xf5f5f7),
    hover: rgb(0xe8e9ec),
    selected: rgb(0xe0e2e6),
    pressed: rgb(0xd6d8dd),
    text: rgb(0x161618),
    muted: rgb(0x6c6c72),
    subtle: rgb(0x96969c),
    accent: rgb(0x0061f6),
    on_accent: Color::WHITE,
    success: rgb(0x1f8238),
    warning: rgb(0xb86b00),
    danger: rgb(0xd70015),
};

const DARK: Palette = Palette {
    l0: rgb(0x242426),
    l1: rgb(0x18181a),
    l2: rgb(0x1e1e21),
    hover: rgb(0x27272b),
    selected: rgb(0x313135),
    pressed: rgb(0x3b3b40),
    text: rgb(0xf2f2f4),
    muted: rgb(0x98989f),
    subtle: rgb(0x6c6c73),
    accent: rgb(0x007aff),
    on_accent: Color::WHITE,
    success: rgb(0x30d158),
    warning: rgb(0xff9f0a),
    danger: rgb(0xff453a),
};

// Vibrant Apple HIG icon badge colors with legible white glyphs in both appearances.
pub(crate) const BADGE_COLORS: [(ColorToken, Color); 8] = [
    (ColorToken::custom("octoii.badge.neutral"), rgb(0x7c808a)),
    (ColorToken::custom("octoii.badge.violet"), rgb(0x9b51e0)),
    (ColorToken::custom("octoii.badge.indigo"), rgb(0x5856d6)),
    (ColorToken::custom("octoii.badge.graphite"), rgb(0x2c2e35)),
    (ColorToken::custom("octoii.badge.blue"), rgb(0x0a84ff)),
    (ColorToken::custom("octoii.badge.green"), rgb(0x28a745)),
    (ColorToken::custom("octoii.badge.orange"), rgb(0xff7a1a)),
    (ColorToken::custom("octoii.badge.red"), rgb(0xe03e4b)),
];
/// Reactive window backdrop: reveals native macOS vibrancy in Glass mode
/// (with a calibrated semantic tint so L0 vs L1 contrast stays crisp in both
/// Dark and Light appearances) and falls back to opaque L0 in Classic or
/// Reduce Transparency mode.
pub fn window_canvas() -> octara::ColorValue {
    ColorToken::Canvas.alpha(0.48)
}

pub fn window_backdrop<C>(b: &mut octara::prelude::BuildCx<'_>, root: El<C>) -> El<C> {
    let material = b.window_material();
    let reduce = b.env().reduce_transparency;
    let scheme = b.env().color_scheme;
    root.background(
        move |r: &mut octara::prelude::ReadCx<'_>| -> octara::ColorValue {
            if matches!(r.get(material), WindowMaterial::Vibrancy(_)) && !r.get(reduce) {
                let alpha = match r.get(scheme) {
                    ColorScheme::Dark => 0.56,
                    ColorScheme::Light => 0.78,
                };
                ColorToken::Canvas.alpha(alpha)
            } else {
                ColorToken::Canvas.into()
            }
        },
    )
}

pub(crate) const GLASS_RIM: ColorToken = ColorToken::custom("octoii.glass.rim");
pub(crate) const SETTINGS_CANVAS: ColorToken = ColorToken::custom("octoii.settings.canvas");
pub(crate) const SETTINGS_SIDEBAR: ColorToken = ColorToken::custom("octoii.settings.sidebar");
pub(crate) const SETTINGS_CARD: ColorToken = ColorToken::custom("octoii.settings.card");
pub(crate) const GROUPED_RULE: ColorToken = ColorToken::custom("octoii.grouped.rule");
pub(crate) const DANGER_ACTION_LABEL: ColorToken = ColorToken::custom("octoii.danger.action.label");

/// Reactive translucent backdrop for the Settings sidebar pane, pairing
/// native vibrancy with a deep/crisp semantic tint while the right detail
/// pane stays clean and high-contrast.
pub(crate) fn settings_sidebar_backdrop<C>(
    b: &mut octara::prelude::BuildCx<'_>,
    sidebar: El<C>,
) -> El<C> {
    let material = b.window_material();
    let reduce = b.env().reduce_transparency;
    let scheme = b.env().color_scheme;
    sidebar.background(
        move |r: &mut octara::prelude::ReadCx<'_>| -> octara::ColorValue {
            if matches!(r.get(material), WindowMaterial::Vibrancy(_)) && !r.get(reduce) {
                let alpha = match r.get(scheme) {
                    ColorScheme::Dark => 0.72,
                    ColorScheme::Light => 0.84,
                };
                SETTINGS_SIDEBAR.alpha(alpha)
            } else {
                SETTINGS_SIDEBAR.into()
            }
        },
    )
}

pub(crate) const BADGE_FOREGROUND: ColorToken = ColorToken::custom("octoii.badge.foreground");

impl Default for DesignTheme {
    fn default() -> Self {
        Self::new(ColorScheme::Light, InterfaceStyle::Glass)
    }
}

impl DesignTheme {
    pub const fn new(scheme: ColorScheme, style: InterfaceStyle) -> Self {
        Self { scheme, style }
    }

    pub const fn is_dark(self) -> bool {
        matches!(self.scheme, ColorScheme::Dark)
    }

    pub const fn palette(self) -> Palette {
        match self.scheme {
            ColorScheme::Light => LIGHT,
            ColorScheme::Dark => DARK,
        }
    }

    pub const fn pack(self) -> OctoiiThemePack {
        OctoiiThemePack::new(self.style)
    }

    pub fn octara_theme(self) -> Theme {
        self.pack().theme(self.scheme)
    }

    pub const fn window_material(self) -> WindowMaterial {
        match self.style {
            InterfaceStyle::Classic => WindowMaterial::Opaque,
            InterfaceStyle::Glass => WindowMaterial::Vibrancy(VibrancyMaterial::Sidebar),
        }
    }

    pub fn ansi(self) -> [Color; 16] {
        self.pack().terminal_palette(self.scheme).ansi
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ThemeMetadata {
    pub id: &'static str,
    pub name: &'static str,
    pub scheme: ColorScheme,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TerminalPalette {
    pub ansi: [Color; 16],
    pub background: Color,
    pub foreground: Color,
    pub selection: Color,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct OctoiiThemePack {
    style: InterfaceStyle,
}

impl OctoiiThemePack {
    pub const fn new(style: InterfaceStyle) -> Self {
        Self { style }
    }

    pub const fn metadata(self, scheme: ColorScheme) -> ThemeMetadata {
        let (id, name) = match scheme {
            ColorScheme::Light => ("octoii-light", "Octoii Light"),
            ColorScheme::Dark => ("octoii-dark", "Octoii Dark"),
        };
        ThemeMetadata { id, name, scheme }
    }

    pub fn apply<C>(self, root: El<C>, scheme: ColorScheme) -> El<C> {
        octara_kit::theme::theme_pack(root, &self, scheme)
    }

    pub fn terminal_palette(self, scheme: ColorScheme) -> TerminalPalette {
        let design = DesignTheme::new(scheme, self.style);
        let p = design.palette();
        let accent: OklchColor = p.accent.discard_alpha().convert();
        let [lightness, chroma, hue] = accent.components;
        let accent_family = Theme::system(scheme)
            .oklch_color(
                ColorToken::Info,
                oklch(lightness, chroma * 0.65, hue - 54.0),
            )
            .oklch_color(
                ColorToken::Accent,
                oklch(lightness, chroma * 0.70, hue + 60.0),
            );
        let base = [
            p.text.lerp_rect(p.l1, 0.50),
            p.danger,
            p.success,
            p.warning,
            p.accent,
            accent_family.get(ColorToken::Accent),
            accent_family.get(ColorToken::Info),
            p.text,
        ];
        let ansi = std::array::from_fn(|index| {
            let color = base[index % base.len()];
            if index < base.len() {
                color
            } else {
                let perceptual: OklchColor = color.discard_alpha().convert();
                let [lightness, chroma, hue] = perceptual.components;
                let step = if design.is_dark() { 0.12 } else { -0.10 };
                Theme::system(scheme)
                    .oklch_color(
                        ColorToken::Info,
                        oklch((lightness + step).clamp(0.12, 0.98), chroma * 0.85, hue),
                    )
                    .get(ColorToken::Info)
            }
        });
        TerminalPalette {
            ansi,
            background: p.l1,
            foreground: p.text,
            selection: p.accent.lerp_rect(p.l1, 0.72),
        }
    }
}

impl ThemePack for OctoiiThemePack {
    fn theme(&self, scheme: ColorScheme) -> Theme {
        let design = DesignTheme::new(scheme, self.style);
        let p = design.palette();
        let rim = if self.style == InterfaceStyle::Glass {
            Some(
                Color::WHITE
                    .with_alpha(if design.is_dark() { 0.065 } else { 0.22 })
                    .into(),
            )
        } else {
            None
        };
        let shadow = BoxShadow::new(0.0, 8.0, Color::BLACK.with_alpha(0.17)).blur_radius(20.0);
        Theme::system(scheme)
            .radius(RadiusToken::ExtraLarge, PANE_RADIUS as f32)
            .radius(RadiusToken::Panel, PANE_RADIUS as f32)
            .spacing(4.0)
            .shadow(Z0, [])
            .shadow(Z1, [])
            .shadow(Z2, [shadow])
            .with_rim_highlight(Z0, rim)
            .with_rim_highlight(Z2, rim)
            .color(ColorToken::Surface, p.l1)
            .with_accent(p.accent.discard_alpha().convert())
            .override_with(|theme| {
                theme.name = self.metadata(scheme).id;
                theme.set_concentric_radius(RadiusToken::Panel, PANE_RADIUS as f32);
                theme.set_color(BADGE_FOREGROUND, Color::WHITE);
                let glass_rim = if design.is_dark() {
                    Color::WHITE.with_alpha(0.068)
                } else {
                    Color::BLACK.with_alpha(0.072)
                };
                let (settings_canvas, settings_sidebar, settings_card) = if design.is_dark() {
                    (rgb(0x0c0e13), rgb(0x111319), rgb(0x171a21))
                } else {
                    (rgb(0xffffff), rgb(0xf6f7f9), rgb(0xf4f5f7))
                };
                for (token, color) in [
                    (GLASS_RIM, glass_rim),
                    (SETTINGS_CANVAS, settings_canvas),
                    (SETTINGS_SIDEBAR, settings_sidebar),
                    (SETTINGS_CARD, settings_card),
                    (
                        GROUPED_RULE,
                        if design.is_dark() {
                            Color::WHITE.with_alpha(0.07)
                        } else {
                            Color::BLACK.with_alpha(0.065)
                        },
                    ),
                    (ColorToken::Canvas, p.l0),
                    (ColorToken::Surface, p.l1),
                    (ColorToken::Elevated, p.l2),
                    (ColorToken::Recessed, p.l1),
                    (ColorToken::Fill, p.l2),
                    (ColorToken::ControlSurface, p.l2),
                    (ColorToken::ControlBorder, Color::TRANSPARENT),
                    (ColorToken::FillHover, p.hover),
                    (ColorToken::FillSelected, p.selected),
                    (ColorToken::FillPressed, p.pressed),
                    (ColorToken::Label, p.text),
                    (ColorToken::LabelSecondary, p.muted),
                    (ColorToken::LabelTertiary, p.subtle),
                    (ColorToken::Accent, p.accent),
                    (ColorToken::OnAccent, p.on_accent),
                    (ColorToken::Success, p.success),
                    (ColorToken::Warning, p.warning),
                    (ColorToken::Danger, p.danger),
                    (
                        DANGER_ACTION_LABEL,
                        if design.is_dark() {
                            p.danger.lerp_rect(p.text, 0.18)
                        } else {
                            p.danger
                        },
                    ),
                    (ColorToken::Info, p.accent),
                ]
                .into_iter()
                .chain(BADGE_COLORS)
                {
                    theme.set_color(token, color);
                }
                let mut pane = Material::GlassThin.resolve(theme, false, 0.0, false);
                if let Some(ref mut filter) = pane.backdrop {
                    filter.tint = p.l1.with_alpha(0.88);
                    filter.highlight = if design.is_dark() { 0.08 } else { 0.12 };
                    filter.chromatic = 0.06;
                }
                theme.materials.set(Material::GlassThin, pane);
                let mut chrome = Material::GlassChrome.resolve(theme, false, 0.0, false);
                chrome.fallback = if design.is_dark() {
                    rgb(0x22252d)
                } else {
                    rgb(0xf4f5f8)
                };
                if let Some(ref mut filter) = chrome.backdrop {
                    filter.radius = 22.0;
                    filter.tint =
                        chrome
                            .fallback
                            .with_alpha(if design.is_dark() { 0.72 } else { 0.78 });
                    filter.saturation = 1.55;
                    filter.highlight = if design.is_dark() { 0.18 } else { 0.22 };
                    filter.chromatic = 0.10;
                    filter.grain = 0.005;
                }
                theme.materials.set(Material::GlassChrome, chrome);
                for material in [Material::GlassRegular, Material::GlassThick] {
                    let mut surface = material.resolve(theme, false, 0.0, false);
                    surface.fallback = if design.is_dark() {
                        rgb(0x1c1e24)
                    } else {
                        rgb(0xfafbfc)
                    };
                    if let Some(ref mut filter) = surface.backdrop {
                        let (radius, tint_alpha) = match (material, design.is_dark()) {
                            (Material::GlassThick, true) => (28.0, 0.86),
                            (Material::GlassThick, false) => (28.0, 0.90),
                            (_, true) => (24.0, 0.78),
                            (_, false) => (24.0, 0.84),
                        };
                        filter.radius = radius;
                        filter.tint = surface.fallback.with_alpha(tint_alpha);
                        filter.saturation = 1.48;
                        filter.highlight = if design.is_dark() { 0.16 } else { 0.20 };
                        filter.chromatic = 0.06;
                        filter.grain = 0.006;
                    }
                    theme.materials.set(material, surface);
                }
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use octara::prelude::contrast;

    #[test]
    fn palette_matches_designed_srgb_and_has_readable_text() {
        let light = DesignTheme::new(ColorScheme::Light, InterfaceStyle::Classic);
        let dark = DesignTheme::new(ColorScheme::Dark, InterfaceStyle::Glass);
        for design in [light, dark] {
            let p = design.palette();
            let t = design.octara_theme();
            assert_eq!(
                [
                    t.get(ColorToken::Canvas),
                    t.get(ColorToken::Surface),
                    t.get(ColorToken::Elevated)
                ],
                [p.l0, p.l1, p.l2],
            );
            assert_eq!(t.get(ColorToken::Accent), p.accent);
            assert!(contrast(p.text, p.l1) >= 7.0);
            assert!(contrast(p.muted, p.l1) >= 4.5);
            assert_eq!(t.get(ColorToken::OnAccent), Color::WHITE);
            assert!(t.elevations.get(Z1).is_empty());
            assert!(t.elevations.get(Z0).is_empty());
            let glass = Material::GlassThin.resolve(&t, false, 0.0, false);
            assert_eq!(glass.backdrop.unwrap().tint, p.l1.with_alpha(0.88));
            assert!(
                Material::GlassThin
                    .resolve(&t, true, 0.0, false)
                    .backdrop
                    .is_none()
            );
        }
        assert_eq!(dark.palette().l0, rgb(0x242426));
        assert_eq!(dark.palette().l1, rgb(0x18181a));
        assert_eq!(dark.palette().l2, rgb(0x1e1e21));
        assert!(
            contrast(dark.palette().text, dark.palette().l1)
                > contrast(dark.palette().text, dark.palette().l0)
        );
        assert_eq!(light.palette().l0, rgb(0xf0f1f3));
        assert_eq!(light.palette().l1, rgb(0xffffff));
        assert_eq!(light.palette().l2, rgb(0xf5f5f7));
        assert_ne!(dark.ansi(), light.ansi());
    }
}
