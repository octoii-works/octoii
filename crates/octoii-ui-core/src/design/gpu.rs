//! Restrained Apple Silicon Metal GPU materials and Liquid Glass backdrop presets.
//!
//! Native hosts register scoped [`octara::CustomPass`] encoders via [`register_gpu_passes`].
//! When no native custom-pass backend is registered (headless inspection, tests, or
//! non-native renderers), each helper degrades cleanly to ordinary built-in fills
//! with zero unsupported-paint diagnostics.

use std::sync::OnceLock;

use octara::{BackdropBlendMode, BackdropFilter, PaintInput, PaintProgram, prelude::*};

/// Host-registered [`octara::CustomPass`] programs for native GPU materials.
#[derive(Clone)]
pub struct GpuPasses {
    pub tactile_sheen: PaintProgram,
    pub breathing_pulse_animated: PaintProgram,
    pub breathing_pulse_static: PaintProgram,
    pub text_shimmer_animated: PaintProgram,
    pub text_shimmer_static: PaintProgram,
    pub sparkline_area: PaintProgram,
}

static GPU_PASSES: OnceLock<GpuPasses> = OnceLock::new();

/// Registers the active native host's scoped `CustomPass` material programs.
///
/// Subsequent calls are ignored once initialized.
pub fn register_gpu_passes(passes: GpuPasses) {
    let _ = GPU_PASSES.set(passes);
}

fn gpu_passes() -> Option<&'static GpuPasses> {
    GPU_PASSES.get()
}

/// Preset intensity for [`tactile_sheen_overlay`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TactileSheen {
    /// Saturated primary CTA pill (`ActionButton::primary`).
    PrimaryButton,
    /// Compact semantic squircle badge (`CardDeckIcon::squircle`).
    Squircle,
    /// Subtle overhead catch-light for zero-border selected floating pills (`PillRow`).
    SelectedPill,
}

impl TactileSheen {
    const fn params(self) -> [f32; 4] {
        // [top_lift, top_rim, bottom_shade, grain]
        match self {
            Self::PrimaryButton => [0.10, 0.24, 0.12, 0.006],
            Self::Squircle => [0.12, 0.26, 0.14, 0.006],
            Self::SelectedPill => [0.012, 0.024, 0.0, 0.002],
        }
    }
}

/// Non-interactive GPU sheen layer to place inside a `Position::Relative` control.
#[ui]
pub fn tactile_sheen_overlay(radius: Radius, preset: TactileSheen) -> El {
    let base = el()
        .position(Position::Absolute)
        .inset(0.0)
        .rounded(radius)
        .overflow_x(Overflow::Hidden)
        .overflow_y(Overflow::Hidden)
        .pointer_events_none()
        .a11y_hidden();
    match gpu_passes() {
        Some(passes) => base.child(
            el().position(Position::Absolute)
                .inset(0.0)
                .pointer_events_none()
                .a11y_hidden()
                .paint(
                    passes.tactile_sheen.clone(),
                    PaintInput::from(preset.params()),
                ),
        ),
        None => base,
    }
}

/// Pure GPU 120 Hz breathing status dot (core + smooth radial ripple, zero CPU timers).
#[ui]
pub fn breathing_pulse_dot(color: Color, size: f32, static_phase: Option<f32>) -> El {
    let base = el()
        .size(size)
        .shrink(0.0)
        .pointer_events_none()
        .a11y_hidden();
    match gpu_passes() {
        Some(passes) => {
            let [r, g, b, _] = color.components;
            let params = [r, g, b, static_phase.unwrap_or(-1.0)];
            let program = if static_phase.is_some() {
                passes.breathing_pulse_static.clone()
            } else {
                passes.breathing_pulse_animated.clone()
            };
            base.paint(program, PaintInput::from(params))
        }
        None => base.rounded_full().bg(color),
    }
}

/// Calibrated macOS Tahoe Liquid Glass backdrop lens for floating overlays
/// (`FloatingSurface::overlay`, `ActionMenu`, `CommandPaletteFrame`, context menus).
///
/// Uses a transparent internal tint so the host element's translucent theme-aware
/// `.bg(...)` provides both the frosted glass tint on Metal and a readable fallback
/// fill on CPU / headless / non-blur renderers, with compensated specular rim energy.
pub const fn liquid_glass_overlay_filter() -> BackdropFilter {
    BackdropFilter {
        radius: 22.0,
        saturation: 1.40,
        contrast: 1.02,
        vibrancy: 0.025,
        tint: Color::TRANSPARENT,
        blend_mode: BackdropBlendMode::Normal,
        grain: 0.008,
        highlight: 0.62,
        chromatic: 0.35,
    }
}

/// Lighter Liquid Glass lens calibrated for docked Sidebar panes and calm sheets
/// (softer specular rim so dark mode never draws a harsh white outline).
pub const fn liquid_glass_sidebar_filter() -> BackdropFilter {
    BackdropFilter {
        radius: 26.0,
        saturation: 1.24,
        contrast: 1.0,
        vibrancy: 0.012,
        tint: Color::TRANSPARENT,
        blend_mode: BackdropBlendMode::Normal,
        grain: 0.004,
        highlight: 0.07,
        chromatic: 0.0,
    }
}

/// Applies calibrated docked-pane Liquid Glass (soft specular rim, zero harsh border in Dark mode).
#[ui]
pub fn apply_liquid_glass_sidebar(el: El) -> El {
    el.light(|s| s.bg(ColorToken::Surface.alpha(0.72)))
        .dark(|s| s.bg(ColorToken::Surface.alpha(0.68)))
        .backdrop_filter(liquid_glass_sidebar_filter())
        .shadow(ShadowToken::Md)
}

/// Lighter Liquid Glass pill lens for compact floating controls (`ToastBanner`,
/// `Jump to latest`, `[ Cite  Copy ]`, floating footer pills).
pub const fn liquid_glass_pill_filter() -> BackdropFilter {
    BackdropFilter {
        radius: 16.0,
        saturation: 1.46,
        contrast: 1.02,
        vibrancy: 0.03,
        tint: Color::TRANSPARENT,
        blend_mode: BackdropBlendMode::Normal,
        grain: 0.006,
        highlight: 0.68,
        chromatic: 0.42,
    }
}

/// Applies the calibrated Liquid Glass overlay fill + backdrop filter to an `El`.
pub fn apply_liquid_glass_overlay(el: El) -> El {
    el.light(|s| s.bg(ColorToken::Surface.alpha(0.68)))
        .dark(|s| s.bg(ColorToken::SurfaceElevated.alpha(0.58)))
        .backdrop_filter(liquid_glass_overlay_filter())
}

/// Applies the calibrated Liquid Glass pill fill + backdrop filter to an `El`.
pub fn apply_liquid_glass_pill(el: El) -> El {
    el.light(|s| s.bg(ColorToken::Surface.alpha(0.60)))
        .dark(|s| s.bg(ColorToken::SurfaceElevated.alpha(0.48)))
        .backdrop_filter(liquid_glass_pill_filter())
}

/// Zero-halo shimmer overlay for active working/thinking status text.
///
/// Pass `static_phase: None` for live animation (`dim = 0.44`), or `Some(0.0..=1.0)`
/// for deterministic storybook / snapshot captures.
#[ui]
pub fn text_shimmer_overlay(surface_color: Color, static_phase: Option<f32>) -> El {
    let base = el()
        .position(Position::Absolute)
        .inset(0.0)
        .pointer_events_none()
        .a11y_hidden();
    match gpu_passes() {
        Some(passes) => {
            let [r, g, b, _] = surface_color.to_rgba8().to_u8_array();
            let control = match static_phase {
                Some(phase) => phase.clamp(0.0, 1.0),
                None => -0.44,
            };
            let program = if static_phase.is_some() {
                passes.text_shimmer_static.clone()
            } else {
                passes.text_shimmer_animated.clone()
            };
            base.paint(
                program,
                PaintInput::from([
                    f32::from(r) / 255.0,
                    f32::from(g) / 255.0,
                    f32::from(b) / 255.0,
                    control,
                ]),
            )
        }
        None => base,
    }
}

/// GPU area sparkline surface (Apple Stocks-style smooth curve + fade).
#[ui]
pub fn sparkline_area_chart(accent: Color, fill_strength: f32) -> El {
    let base = el().w(rel(1.0)).h(64.0).rounded_md();
    match gpu_passes() {
        Some(passes) => {
            let [r, g, b, _] = accent.to_rgba8().to_u8_array();
            base.paint(
                passes.sparkline_area.clone(),
                PaintInput::from([
                    f32::from(r) / 255.0,
                    f32::from(g) / 255.0,
                    f32::from(b) / 255.0,
                    fill_strength.clamp(0.0, 0.5),
                ]),
            )
        }
        None => base.bg(accent.with_alpha(fill_strength.clamp(0.0, 0.5) * 0.25)),
    }
}
