//! Quiet Instrument v1 visual tokens for Ice Merino (Light) and Abyssal Ink (Dark).

use octara::{model::surface::host::capabilities::HostSurfaceKind, prelude::*};

/// Explicit theme override; `Auto` tracks the host system color scheme.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ThemeMode {
    #[default]
    Auto,
    Light,
    Dark,
}

impl ThemeMode {
    pub fn resolve(self, system: ColorScheme) -> ColorScheme {
        match self {
            Self::Auto => system,
            Self::Light => ColorScheme::Light,
            Self::Dark => ColorScheme::Dark,
        }
    }

    pub fn cycle(self) -> Self {
        match self {
            Self::Auto => Self::Light,
            Self::Light => Self::Dark,
            Self::Dark => Self::Auto,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }
}

/// Custom semantic color tokens layered onto Octara's built-in palette.
pub mod tokens {
    use octara::prelude::ColorToken;

    /// S0 grouped / Rex window-frame chrome backdrop (`#E8EBEF` Light / `#181B20` Dark).
    pub const GROUPED_CANVAS: ColorToken = ColorToken::custom("grouped_canvas");
    /// S1 card surface inside grouped lists (`#FAFBFC` Light / `#12171D` Dark).
    pub const CARD: ColorToken = ColorToken::custom("card");
    /// Crisp hairline border framing floating rounded panes (`rgba(34,37,42,0.09)` Light / `rgba(255,255,255,0.08)` Dark).
    pub const PANE_BORDER: ColorToken = ColorToken::custom("pane_border");
    /// Focused pane hairline border (`rgba(34,37,42,0.18)` Light / `rgba(255,255,255,0.16)` Dark).
    pub const PANE_BORDER_FOCUSED: ColorToken = ColorToken::custom("pane_border_focused");
    /// S2 floating Liquid Glass base (`#F1F3F7` @ 88% Light / `#2C3139` @ 82% Dark).
    pub const GLASS: ColorToken = ColorToken::custom("glass");
    /// S2 floating Liquid Glass active inner chip (`#FAFBFC` Light / `#44494F` Dark).
    pub const GLASS_CHIP: ColorToken = ColorToken::custom("glass_chip");
    /// S2 glass hairline rim (`rgba(34,37,42,0.085)` Light / `rgba(205,211,218,0.12)` Dark).
    pub const GLASS_RIM: ColorToken = ColorToken::custom("glass_rim");
    /// Calm monochrome CTA fill (`#22252A` Light / `#CDD3DA` Dark).
    pub const CTA_BG: ColorToken = ColorToken::custom("cta_bg");
    /// Calm monochrome CTA ink (`#FAFBFC` Light / `#0B1117` Dark).
    pub const CTA_FG: ColorToken = ColorToken::custom("cta_fg");
    /// Sole Home list attention dot Cobalt (`#086BEC` Light / `#2F81F7` Dark).
    pub const ATTENTION_DOT: ColorToken = ColorToken::custom("attention_dot");
    /// Calm neutral Home `[Blocked]` pill background (`#DCDDDE` Light / `#232A33` Dark).
    pub const BLOCKED_BG: ColorToken = ColorToken::custom("blocked_bg");
    /// Calm neutral Home `[Blocked]` pill ink (`#49494A` Light / `#CDD3DA` Dark).
    pub const BLOCKED_FG: ColorToken = ColorToken::custom("blocked_fg");
    /// Diff added wash (`rgba(26,127,55,0.10)` Light / `#193020` Dark).
    pub const DIFF_ADD_BG: ColorToken = ColorToken::custom("diff_add_bg");
    /// Diff deleted wash (`rgba(207,34,46,0.10)` Light / `#3E2326` Dark).
    pub const DIFF_DEL_BG: ColorToken = ColorToken::custom("diff_del_bg");
}

const fn rgba8(hex: u32, alpha: u8) -> Color {
    Color::from_rgba8((hex >> 16) as u8, (hex >> 8) as u8, hex as u8, alpha)
}

/// Apply the Quiet Instrument v1 palette and metrics onto `theme` for `scheme`.
pub fn apply_quiet_instrument(theme: &mut Theme, scheme: ColorScheme) {
    apply_quiet_instrument_for_surface(theme, scheme, HostSurfaceKind::Headless);
}

/// Apply Quiet Instrument v1 calibrated for the active host surface.
///
/// On iOS, `GROUPED_CANVAS` matches `UIColor.systemGroupedBackground` (`#F2F2F7` Light /
/// `#000000` Dark) so the Dynamic Island, Home Indicator, and native `UITableView(InsetGrouped)`
/// blend seamlessly into one continuous canvas with zero box seams.
pub fn apply_quiet_instrument_for_surface(
    theme: &mut Theme,
    scheme: ColorScheme,
    surface: HostSurfaceKind,
) {
    theme.set_color_scheme(scheme);
    theme.metrics.spacing = 4.0;
    theme.metrics.line_height = 1.5;

    match scheme {
        ColorScheme::Light => apply_ice_merino(theme),
        ColorScheme::Dark => apply_abyssal_ink(theme),
    }

    if surface == HostSurfaceKind::Ios {
        match scheme {
            ColorScheme::Light => {
                // Match UIColor.systemGroupedBackground & secondarySystemGroupedBackground so
                // Dynamic Island, Home Indicator, InsetGrouped cards, and Landscape detail panes
                // share one seamless iOS 27 canvas with zero box seams.
                theme.set_color(tokens::GROUPED_CANVAS, rgb(0xF2F2F7));
                theme.set_color(ColorToken::Canvas, rgb(0xFFFFFF));
                theme.set_color(tokens::CARD, rgb(0xFFFFFF));
                theme.set_color(ColorToken::Recessed, rgb(0xF2F2F7));
                theme.set_color(tokens::GLASS, rgba8(0xFFFFFF, 212));
                theme.set_color(tokens::GLASS_RIM, rgba8(0x161618, 18));
                theme.elevations.set_rim_highlight(Elevation::Subtle, None);
            }
            ColorScheme::Dark => {
                // Match UIColor.systemGroupedBackground (#000000) & secondarySystemGroupedBackground (#1C1C1E)
                // with zero harsh white outline on floating Landscape panes and quiet macOS-like selection pill.
                theme.set_color(tokens::GROUPED_CANVAS, rgb(0x000000));
                theme.set_color(ColorToken::Canvas, rgb(0x141416));
                theme.set_color(tokens::CARD, rgb(0x1C1C1E));
                theme.set_color(ColorToken::Recessed, rgb(0x232326));
                theme.set_color(ColorToken::FillSelected, rgba8(0xFFFFFF, 16));
                theme.elevations.set_rim_highlight(Elevation::Subtle, None);
            }
        }
    }
}

/// Sole Home list attention Cobalt tint for native palette SF Symbols.
pub fn attention_dot_color(scheme: ColorScheme) -> Color {
    match scheme {
        ColorScheme::Light => rgb(0x007AFF),
        ColorScheme::Dark => rgb(0x0A84FF),
    }
}

/// Secondary ink tint paired with Cobalt attention symbols.
pub fn secondary_ink_color(scheme: ColorScheme) -> Color {
    match scheme {
        ColorScheme::Light => rgb(0x6E6E73),
        ColorScheme::Dark => rgb(0x8E8E93),
    }
}

/// Card surface color used inside Compact InsetGrouped lists.
pub fn card_color(scheme: ColorScheme) -> Color {
    match scheme {
        ColorScheme::Light => rgb(0xFFFFFF),
        ColorScheme::Dark => rgb(0x1C1C1E),
    }
}

fn apply_ice_merino(theme: &mut Theme) {
    theme.name = "Quiet Instrument · Warm Alabaster";
    // Pure neutral paper & instrument ladder (zero cold blue cast)
    theme.set_color(ColorToken::Canvas, rgb(0xFFFFFF));
    theme.set_color(ColorToken::Surface, rgb(0xEFEFF2));
    theme.set_color(ColorToken::Recessed, rgb(0xF4F4F6));
    theme.set_color(ColorToken::Elevated, rgba8(0xFFFFFF, 238));
    theme.set_color(ColorToken::ControlSurface, rgb(0xFFFFFF));
    theme.set_color(ColorToken::ControlBorder, rgba8(0x161618, 22));

    // Interactive fills (96% achromatic — soft neutral stone)
    theme.set_color(ColorToken::Fill, rgba8(0x161618, 11));
    theme.set_color(ColorToken::FillHover, rgba8(0x161618, 16));
    theme.set_color(ColorToken::FillPressed, rgba8(0x161618, 24));
    theme.set_color(ColorToken::FillSelected, rgba8(0x161618, 18));

    // Ink ramp (high-legibility Apple neutral charcoal)
    theme.set_color(ColorToken::Label, rgb(0x161618));
    theme.set_color(ColorToken::LabelSecondary, rgb(0x6E6E73));
    theme.set_color(ColorToken::LabelTertiary, rgb(0x8E8E93));
    theme.set_color(ColorToken::LabelQuaternary, rgb(0xC2C2C7));

    // Whisper-soft hairlines
    theme.set_color(ColorToken::Border, rgba8(0x161618, 16));
    theme.set_color(ColorToken::Separator, rgba8(0x161618, 14));
    theme.set_color(ColorToken::Outline, rgba8(0x161618, 28));

    // Earned semantic signals (4% — refined, never garish)
    theme.set_color(ColorToken::Accent, rgb(0x007AFF));
    theme.set_color(ColorToken::AccentHover, rgb(0x0066D6));
    theme.set_color(ColorToken::AccentPressed, rgb(0x0055B8));
    theme.set_color(ColorToken::AccentSubtle, rgba8(0x007AFF, 20));
    theme.set_color(ColorToken::AccentBorder, rgba8(0x007AFF, 64));
    theme.set_color(ColorToken::OnAccent, rgb(0xFFFFFF));
    theme.set_color(ColorToken::Focus, rgb(0x007AFF));
    theme.set_color(ColorToken::Selection, rgba8(0x007AFF, 42));
    theme.set_color(ColorToken::Info, rgb(0x007AFF));
    theme.set_color(ColorToken::Success, rgb(0x227841));
    theme.set_color(ColorToken::Warning, rgb(0xB26A00));
    theme.set_color(ColorToken::Danger, rgb(0xC53030));

    // Custom Paper & Instrument tokens
    theme.set_color(tokens::GROUPED_CANVAS, rgb(0xEEEEF1));
    theme.set_color(tokens::CARD, rgb(0xFFFFFF));
    theme.set_color(tokens::PANE_BORDER, rgba8(0x161618, 10));
    theme.set_color(tokens::PANE_BORDER_FOCUSED, rgba8(0x161618, 24));
    theme.set_color(tokens::GLASS, rgba8(0xFFFFFF, 224));
    theme.set_color(tokens::GLASS_CHIP, rgb(0xFFFFFF));
    theme.set_color(tokens::GLASS_RIM, rgba8(0x161618, 12));
    theme.set_color(tokens::CTA_BG, rgb(0x18181B));
    theme.set_color(tokens::CTA_FG, rgb(0xFFFFFF));
    theme.set_color(tokens::ATTENTION_DOT, rgb(0x007AFF));
    theme.set_color(tokens::BLOCKED_BG, rgb(0xE8E8EC));
    theme.set_color(tokens::BLOCKED_FG, rgb(0x48484C));
    theme.set_color(tokens::DIFF_ADD_BG, rgba8(0x227841, 18));
    theme.set_color(tokens::DIFF_DEL_BG, rgba8(0xC53030, 18));

    // Silky diffuse ambient shadows + pure white specular top rim
    theme.elevations.set(
        Elevation::Subtle,
        [
            BoxShadow::new(0.0, 1.0, rgba8(0x000000, 10)).blur_radius(3.0),
            BoxShadow::new(0.0, 4.0, rgba8(0x000000, 12)).blur_radius(16.0),
        ],
    );
    theme
        .elevations
        .set_rim_highlight(Elevation::Subtle, Some(rgba8(0xFFFFFF, 220).into()));

    theme.elevations.set(
        Elevation::Floating,
        [
            BoxShadow::new(0.0, 1.0, rgba8(0x000000, 12)).blur_radius(4.0),
            BoxShadow::new(0.0, 10.0, rgba8(0x000000, 18)).blur_radius(28.0),
        ],
    );
    theme
        .elevations
        .set_rim_highlight(Elevation::Floating, Some(rgba8(0xFFFFFF, 235).into()));

    theme.elevations.set(
        Elevation::Modal,
        [
            BoxShadow::new(0.0, 4.0, rgba8(0x000000, 18)).blur_radius(12.0),
            BoxShadow::new(0.0, 20.0, rgba8(0x000000, 34)).blur_radius(48.0),
        ],
    );
    theme
        .elevations
        .set_rim_highlight(Elevation::Modal, Some(rgba8(0xFFFFFF, 240).into()));
}

fn apply_abyssal_ink(theme: &mut Theme) {
    theme.name = "Quiet Instrument · True Obsidian";
    // Pure neutral obsidian paper & instrument ladder (eliminates muddy blue-slate cast)
    theme.set_color(ColorToken::Canvas, rgb(0x161618));
    theme.set_color(ColorToken::Surface, rgb(0x111113));
    theme.set_color(ColorToken::Recessed, rgb(0x202024));
    theme.set_color(ColorToken::Elevated, rgba8(0x242428, 236));
    theme.set_color(ColorToken::ControlSurface, rgb(0x232327));
    theme.set_color(ColorToken::ControlBorder, rgba8(0xFFFFFF, 20));

    // Interactive fills (96% achromatic — quiet velvet highlight)
    theme.set_color(ColorToken::Fill, rgba8(0xFFFFFF, 14));
    theme.set_color(ColorToken::FillHover, rgba8(0xFFFFFF, 20));
    theme.set_color(ColorToken::FillPressed, rgba8(0xFFFFFF, 30));
    theme.set_color(ColorToken::FillSelected, rgba8(0xFFFFFF, 16));

    // Ink ramp (pure luminous white-silver hierarchy)
    theme.set_color(ColorToken::Label, rgb(0xF2F2F5));
    theme.set_color(ColorToken::LabelSecondary, rgb(0x8E8E93));
    theme.set_color(ColorToken::LabelTertiary, rgb(0x636366));
    theme.set_color(ColorToken::LabelQuaternary, rgb(0x48484A));

    // Whisper-soft hairlines (calibrated for linear-space Metal blending)
    theme.set_color(ColorToken::Border, rgba8(0xFFFFFF, 10));
    theme.set_color(ColorToken::Separator, rgba8(0xFFFFFF, 8));
    theme.set_color(ColorToken::Outline, rgba8(0xFFFFFF, 18));

    // Earned semantic signals (4% — desaturated champagne amber, soft emerald/coral)
    theme.set_color(ColorToken::Accent, rgb(0x0A84FF));
    theme.set_color(ColorToken::AccentHover, rgb(0x409CFF));
    theme.set_color(ColorToken::AccentPressed, rgb(0x0066D6));
    theme.set_color(ColorToken::AccentSubtle, rgba8(0x0A84FF, 28));
    theme.set_color(ColorToken::AccentBorder, rgba8(0x0A84FF, 76));
    theme.set_color(ColorToken::OnAccent, rgb(0xFFFFFF));
    theme.set_color(ColorToken::Focus, rgb(0x0A84FF));
    theme.set_color(ColorToken::Selection, rgba8(0x0A84FF, 58));
    theme.set_color(ColorToken::Info, rgb(0x0A84FF));
    theme.set_color(ColorToken::Success, rgb(0x3FB950));
    theme.set_color(ColorToken::Warning, rgb(0xD99B26));
    theme.set_color(ColorToken::Danger, rgb(0xE5534B));

    // Custom Paper & Instrument tokens
    theme.set_color(tokens::GROUPED_CANVAS, rgb(0x101012));
    theme.set_color(tokens::CARD, rgb(0x1E1E22));
    theme.set_color(tokens::PANE_BORDER, rgba8(0xFFFFFF, 11));
    theme.set_color(tokens::PANE_BORDER_FOCUSED, rgba8(0xFFFFFF, 14));
    theme.set_color(tokens::GLASS, rgba8(0x242428, 218));
    theme.set_color(tokens::GLASS_CHIP, rgb(0x36363C));
    theme.set_color(tokens::GLASS_RIM, rgba8(0xFFFFFF, 8));
    theme.set_color(tokens::CTA_BG, rgb(0xF2F2F5));
    theme.set_color(tokens::CTA_FG, rgb(0x141416));
    theme.set_color(tokens::ATTENTION_DOT, rgb(0x0A84FF));
    theme.set_color(tokens::BLOCKED_BG, rgb(0x26262B));
    theme.set_color(tokens::BLOCKED_FG, rgb(0xD2D2D7));
    theme.set_color(tokens::DIFF_ADD_BG, rgba8(0x3FB950, 22));
    theme.set_color(tokens::DIFF_DEL_BG, rgba8(0xE5534B, 22));

    // Deep velvety dark ambient shadows + crisp hairline specular top rim
    theme.elevations.set(
        Elevation::Subtle,
        [
            BoxShadow::new(0.0, 1.0, rgba8(0x000000, 90)).blur_radius(4.0),
            BoxShadow::new(0.0, 6.0, rgba8(0x000000, 80)).blur_radius(18.0),
        ],
    );
    theme
        .elevations
        .set_rim_highlight(Elevation::Subtle, Some(rgba8(0xFFFFFF, 6).into()));

    theme.elevations.set(
        Elevation::Floating,
        [
            BoxShadow::new(0.0, 2.0, rgba8(0x000000, 110)).blur_radius(8.0),
            BoxShadow::new(0.0, 12.0, rgba8(0x000000, 130)).blur_radius(32.0),
        ],
    );
    theme
        .elevations
        .set_rim_highlight(Elevation::Floating, Some(rgba8(0xFFFFFF, 8).into()));

    theme.elevations.set(
        Elevation::Modal,
        [
            BoxShadow::new(0.0, 6.0, rgba8(0x000000, 135)).blur_radius(14.0),
            BoxShadow::new(0.0, 24.0, rgba8(0x000000, 185)).blur_radius(56.0),
        ],
    );
    theme
        .elevations
        .set_rim_highlight(Elevation::Modal, Some(rgba8(0xFFFFFF, 12).into()));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiet_instrument_defines_all_custom_tokens_in_light_and_dark() {
        for scheme in [ColorScheme::Light, ColorScheme::Dark] {
            let mut theme = Theme::default();
            apply_quiet_instrument(&mut theme, scheme);
            for token in [
                tokens::GROUPED_CANVAS,
                tokens::CARD,
                tokens::PANE_BORDER,
                tokens::PANE_BORDER_FOCUSED,
                tokens::GLASS,
                tokens::GLASS_CHIP,
                tokens::GLASS_RIM,
                tokens::CTA_BG,
                tokens::CTA_FG,
                tokens::ATTENTION_DOT,
                tokens::BLOCKED_BG,
                tokens::BLOCKED_FG,
                tokens::DIFF_ADD_BG,
                tokens::DIFF_DEL_BG,
            ] {
                assert!(
                    theme.try_get(token).is_some(),
                    "missing {token:?} in {scheme:?}"
                );
            }
        }
    }
}
