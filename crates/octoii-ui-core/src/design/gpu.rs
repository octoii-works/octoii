//! Restrained Apple Silicon Metal GPU materials and Liquid Glass backdrop presets.
//!
//! All shaders target direct Metal (`ShaderArtifact::Metal`) on Apple hosts and
//! WGSL (`ShaderArtifact::Wgsl`) on portable `wgpu` hosts, degrading cleanly to
//! ordinary `.bg(...)` + shadow fallbacks on CPU, headless inspection, and
//! terminal renderers.

use std::sync::OnceLock;

use octara::{
    BackdropBlendMode, BackdropFilter, PaintInput, PaintProgram, ShaderArtifact, ShaderMaterial,
    prelude::*,
};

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
            Self::SelectedPill => [0.025, 0.065, 0.04, 0.003],
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
const TACTILE_SHEEN_METAL: &str = r#"
static float octoii_sheen_grain(float2 uv) {
    float2 p = floor(uv * 256.0f);
    return fract(sin(dot(p, float2(12.9898f, 78.233f))) * 43758.5453f) - 0.5f;
}

float4 octara_material(float2 uv, float4 params, float time) {
    (void)time;
    float top_lift = params.x;
    float top_rim = params.y;
    float bottom_shade = params.z;
    float grain_amt = params.w;

    float side_arc = smoothstep(0.0f, 0.22f, uv.x) * smoothstep(0.0f, 0.22f, 1.0f - uv.x);

    // Whisper-soft top specular catch-light + gentle upper dome lift (leaves center text untouched).
    float rim = exp(-uv.y * 16.0f) * (0.45f + 0.55f * side_arc) * top_rim;
    float lift = pow(max(1.0f - smoothstep(0.0f, 0.44f, uv.y), 0.0f), 1.5f) * top_lift;
    float white_a = clamp(rim + lift, 0.0f, 0.45f);

    // Delicate lower edge grounding so pills & squircles read as physical milled surfaces.
    float black_a = smoothstep(0.58f, 1.0f, uv.y) * bottom_shade;

    float grain = octoii_sheen_grain(uv) * grain_amt;
    if (white_a >= black_a) {
        return float4(1.0f, 1.0f, 1.0f, clamp(white_a - black_a + max(grain, 0.0f), 0.0f, 1.0f));
    }
    return float4(0.0f, 0.0f, 0.0f, clamp(black_a - white_a + max(-grain, 0.0f), 0.0f, 1.0f));
}
"#;

#[cfg(not(any(target_os = "macos", target_os = "ios")))]
const TACTILE_SHEEN_WGSL: &str = r#"
fn octoii_sheen_grain(uv: vec2f) -> f32 {
    let p = floor(uv * 256.0);
    return fract(sin(dot(p, vec2f(12.9898, 78.233))) * 43758.5453) - 0.5;
}

fn octara_material(uv: vec2f, params: vec4f, _time: f32) -> vec4f {
    let top_lift = params.x;
    let top_rim = params.y;
    let bottom_shade = params.z;
    let grain_amt = params.w;

    let side_arc = smoothstep(0.0, 0.22, uv.x) * smoothstep(0.0, 0.22, 1.0 - uv.x);
    let rim = exp(-uv.y * 16.0) * (0.45 + 0.55 * side_arc) * top_rim;
    let lift = pow(max(1.0 - smoothstep(0.0, 0.44, uv.y), 0.0), 1.5) * top_lift;
    let white_a = clamp(rim + lift, 0.0, 0.45);
    let black_a = smoothstep(0.58, 1.0, uv.y) * bottom_shade;
    let grain = octoii_sheen_grain(uv) * grain_amt;

    if white_a >= black_a {
        return vec4f(1.0, 1.0, 1.0, clamp(white_a - black_a + max(grain, 0.0), 0.0, 1.0));
    }
    return vec4f(0.0, 0.0, 0.0, clamp(black_a - white_a + max(-grain, 0.0), 0.0, 1.0));
}
"#;

/// Shared compiled GPU tactile-sheen overlay shader.
///
/// Emits transparent linear-light specular highlights and bottom grounding so it
/// composes over any themed `.bg(ColorToken::...)` (including hover/pressed states
/// and Light/Dark switching) and degrades to a zero-pixel no-op on CPU/headless.
pub fn tactile_sheen_program() -> PaintProgram {
    static PROGRAM: OnceLock<PaintProgram> = OnceLock::new();
    PROGRAM
        .get_or_init(|| {
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            let artifact = ShaderArtifact::Metal(TACTILE_SHEEN_METAL);
            #[cfg(not(any(target_os = "macos", target_os = "ios")))]
            let artifact = ShaderArtifact::Wgsl(TACTILE_SHEEN_WGSL);
            PaintProgram::from(ShaderMaterial::new(artifact))
        })
        .clone()
}

/// Non-interactive GPU sheen layer to place inside a `Position::Relative` control.
#[ui]
pub fn tactile_sheen_overlay(radius: Radius, preset: TactileSheen) -> El {
    el().position(Position::Absolute)
        .inset(0.0)
        .rounded(radius)
        .pointer_events_none()
        .a11y_hidden()
        .paint(tactile_sheen_program(), PaintInput::from(preset.params()))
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
