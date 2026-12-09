//! Quiet Instrument v1 visual tokens for Ice Merino (Light) and Abyssal Ink (Dark).

use octara::prelude::*;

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
    theme.set_color_scheme(scheme);
    theme.metrics.spacing = 4.0;
    theme.metrics.line_height = 1.5;

    match scheme {
        ColorScheme::Light => apply_ice_merino(theme),
        ColorScheme::Dark => apply_abyssal_ink(theme),
    }
}

/// Sole Home list attention Cobalt tint for native palette SF Symbols.
pub fn attention_dot_color(scheme: ColorScheme) -> Color {
    match scheme {
        ColorScheme::Light => rgb(0x086BEC),
        ColorScheme::Dark => rgb(0x2F81F7),
    }
}

/// Secondary ink tint paired with Cobalt attention symbols.
pub fn secondary_ink_color(scheme: ColorScheme) -> Color {
    match scheme {
        ColorScheme::Light => rgb(0x6C7074),
        ColorScheme::Dark => rgb(0x757B82),
    }
}

/// Card surface color used inside Compact InsetGrouped lists.
pub fn card_color(scheme: ColorScheme) -> Color {
    match scheme {
        ColorScheme::Light => rgb(0xFAFBFC),
        ColorScheme::Dark => rgb(0x13171D),
    }
}

fn apply_ice_merino(theme: &mut Theme) {
    theme.name = "Quiet Instrument · Ice Merino";
    // Three-tier surface ladder (S0 / S1 / S2)
    theme.set_color(ColorToken::Canvas, rgb(0xFAFBFC));
    theme.set_color(ColorToken::Surface, rgb(0xECEEF2));
    theme.set_color(ColorToken::Recessed, rgb(0xF2F4F8));
    theme.set_color(ColorToken::Elevated, rgba8(0xF1F3F7, 224));
    theme.set_color(ColorToken::ControlSurface, rgb(0xFAFBFC));
    theme.set_color(ColorToken::ControlBorder, rgba8(0x22252A, 22));

    // Interactive fills (95% achromatic — quiet slate selection, zero heavy blue wash)
    theme.set_color(ColorToken::Fill, rgba8(0x22252A, 12));
    theme.set_color(ColorToken::FillHover, rgba8(0x22252A, 18));
    theme.set_color(ColorToken::FillPressed, rgba8(0x22252A, 28));
    theme.set_color(ColorToken::FillSelected, rgba8(0x22252A, 22));

    // Ink ramp (95% achromatic)
    theme.set_color(ColorToken::Label, rgb(0x22252A));
    theme.set_color(ColorToken::LabelSecondary, rgb(0x6C7074));
    theme.set_color(ColorToken::LabelTertiary, rgb(0x898C8F));
    theme.set_color(ColorToken::LabelQuaternary, rgb(0xA2A3A4));

    // Hairlines
    theme.set_color(ColorToken::Border, rgba8(0x22252A, 22));
    theme.set_color(ColorToken::Separator, rgba8(0x22252A, 22));
    theme.set_color(ColorToken::Outline, rgba8(0x22252A, 38));

    // Earned semantic signals (5%)
    theme.set_color(ColorToken::Accent, rgb(0x015EF1));
    theme.set_color(ColorToken::AccentHover, rgb(0x0050D0));
    theme.set_color(ColorToken::AccentPressed, rgb(0x0043B0));
    theme.set_color(ColorToken::AccentSubtle, rgba8(0x015EF1, 24));
    theme.set_color(ColorToken::AccentBorder, rgba8(0x015EF1, 72));
    theme.set_color(ColorToken::OnAccent, rgb(0xFAFBFC));
    theme.set_color(ColorToken::Focus, rgb(0x015EF1));
    theme.set_color(ColorToken::Selection, rgba8(0x015EF1, 46));
    theme.set_color(ColorToken::Info, rgb(0x015EF1));
    theme.set_color(ColorToken::Success, rgb(0x1A7F37));
    theme.set_color(ColorToken::Warning, rgb(0xB45D09));
    theme.set_color(ColorToken::Danger, rgb(0xCF222E));

    // Custom Quiet Instrument tokens
    theme.set_color(tokens::GROUPED_CANVAS, rgb(0xE8EBEF));
    theme.set_color(tokens::CARD, rgb(0xFAFBFC));
    theme.set_color(tokens::PANE_BORDER, rgba8(0x22252A, 24));
    theme.set_color(tokens::PANE_BORDER_FOCUSED, rgba8(0x22252A, 48));
    theme.set_color(tokens::GLASS, rgba8(0xF1F3F7, 224));
    theme.set_color(tokens::GLASS_CHIP, rgb(0xFAFBFC));
    theme.set_color(tokens::GLASS_RIM, rgba8(0x22252A, 22));
    theme.set_color(tokens::CTA_BG, rgb(0x22252A));
    theme.set_color(tokens::CTA_FG, rgb(0xFAFBFC));
    theme.set_color(tokens::ATTENTION_DOT, rgb(0x086BEC));
    theme.set_color(tokens::BLOCKED_BG, rgb(0xDCDDDE));
    theme.set_color(tokens::BLOCKED_FG, rgb(0x49494A));
    theme.set_color(tokens::DIFF_ADD_BG, rgba8(0x1A7F37, 26));
    theme.set_color(tokens::DIFF_DEL_BG, rgba8(0xCF222E, 26));
}

fn apply_abyssal_ink(theme: &mut Theme) {
    theme.name = "Quiet Instrument · Abyssal Ink";
    // Three-tier surface ladder (S0 / S1 / S2) — calibrated to Rex frame-in-frame contrast
    theme.set_color(ColorToken::Canvas, rgb(0x0E1217));
    theme.set_color(ColorToken::Surface, rgb(0x181B20));
    theme.set_color(ColorToken::Recessed, rgb(0x14181F));
    theme.set_color(ColorToken::Elevated, rgba8(0x252A32, 232));
    theme.set_color(ColorToken::ControlSurface, rgb(0x1C2027));
    theme.set_color(ColorToken::ControlBorder, rgba8(0xCDD3DA, 30));

    // Interactive fills (95% achromatic — quiet slate selection, zero heavy blue wash)
    theme.set_color(ColorToken::Fill, rgba8(0xCDD3DA, 16));
    theme.set_color(ColorToken::FillHover, rgba8(0xCDD3DA, 22));
    theme.set_color(ColorToken::FillPressed, rgba8(0xCDD3DA, 34));
    theme.set_color(ColorToken::FillSelected, rgba8(0xCDD3DA, 28));

    // Ink ramp (95% achromatic)
    theme.set_color(ColorToken::Label, rgb(0xCDD3DA));
    theme.set_color(ColorToken::LabelSecondary, rgb(0x757B82));
    theme.set_color(ColorToken::LabelTertiary, rgb(0x636B74));
    theme.set_color(ColorToken::LabelQuaternary, rgb(0x525962));

    // Hairlines
    theme.set_color(ColorToken::Border, rgba8(0xCDD3DA, 22));
    theme.set_color(ColorToken::Separator, rgba8(0xCDD3DA, 22));
    theme.set_color(ColorToken::Outline, rgba8(0xCDD3DA, 42));

    // Earned semantic signals (5%)
    theme.set_color(ColorToken::Accent, rgb(0x2F81F7));
    theme.set_color(ColorToken::AccentHover, rgb(0x4791FF));
    theme.set_color(ColorToken::AccentPressed, rgb(0x1F6FE5));
    theme.set_color(ColorToken::AccentSubtle, rgba8(0x2F81F7, 34));
    theme.set_color(ColorToken::AccentBorder, rgba8(0x2F81F7, 92));
    theme.set_color(ColorToken::OnAccent, rgb(0xFAFBFC));
    theme.set_color(ColorToken::Focus, rgb(0x2F81F7));
    theme.set_color(ColorToken::Selection, rgba8(0x2F81F7, 64));
    theme.set_color(ColorToken::Info, rgb(0x2F81F7));
    theme.set_color(ColorToken::Success, rgb(0x00C020));
    theme.set_color(ColorToken::Warning, rgb(0xFFAB01));
    theme.set_color(ColorToken::Danger, rgb(0xF85149));

    // Custom Quiet Instrument tokens
    theme.set_color(tokens::GROUPED_CANVAS, rgb(0x181B20));
    theme.set_color(tokens::CARD, rgb(0x13171D));
    theme.set_color(tokens::PANE_BORDER, rgba8(0xFFFFFF, 20));
    theme.set_color(tokens::PANE_BORDER_FOCUSED, rgba8(0xFFFFFF, 42));
    theme.set_color(tokens::GLASS, rgba8(0x2C3139, 209));
    theme.set_color(tokens::GLASS_CHIP, rgb(0x44494F));
    theme.set_color(tokens::GLASS_RIM, rgba8(0xCDD3DA, 31));
    theme.set_color(tokens::CTA_BG, rgb(0xCDD3DA));
    theme.set_color(tokens::CTA_FG, rgb(0x0B1117));
    theme.set_color(tokens::ATTENTION_DOT, rgb(0x2F81F7));
    theme.set_color(tokens::BLOCKED_BG, rgb(0x232A33));
    theme.set_color(tokens::BLOCKED_FG, rgb(0xCDD3DA));
    theme.set_color(tokens::DIFF_ADD_BG, rgb(0x193020));
    theme.set_color(tokens::DIFF_DEL_BG, rgb(0x3E2326));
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
