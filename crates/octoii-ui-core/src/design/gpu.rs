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
            Self::SelectedPill => [0.012, 0.024, 0.0, 0.002],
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

#[cfg(any(target_os = "macos", target_os = "ios"))]
const BREATHING_PULSE_METAL: &str = r#"
float4 octara_material(float2 uv, float4 params, float time) {
    float2 centered = uv - float2(0.5f, 0.5f);
    float dist = length(centered) * 2.0f;
    float phase = params.w >= 0.0f ? params.w : fract(time * 0.55f);
    float core = 1.0f - smoothstep(0.32f, 0.44f, dist);
    float ring_radius = 0.36f + phase * 0.58f;
    float ring = exp(-pow((dist - ring_radius) * 6.5f, 2.0f)) * (1.0f - phase) * 0.55f;
    float glow = exp(-dist * dist * 4.2f) * (0.24f + 0.12f * sin(phase * 6.28318f));
    float alpha = clamp(core + ring + glow, 0.0f, 1.0f);
    return float4(params.x, params.y, params.z, alpha);
}
"#;

#[cfg(not(any(target_os = "macos", target_os = "ios")))]
const BREATHING_PULSE_WGSL: &str = r#"
fn octara_material(uv: vec2f, params: vec4f, time: f32) -> vec4f {
    let centered = uv - vec2f(0.5, 0.5);
    let dist = length(centered) * 2.0;
    let phase = select(fract(time * 0.55), params.w, params.w >= 0.0);
    let core = 1.0 - smoothstep(0.32, 0.44, dist);
    let ring_radius = 0.36 + phase * 0.58;
    let ring = exp(-pow((dist - ring_radius) * 6.5, 2.0)) * (1.0 - phase) * 0.55;
    let glow = exp(-dist * dist * 4.2) * (0.24 + 0.12 * sin(phase * 6.28318));
    let alpha = clamp(core + ring + glow, 0.0, 1.0);
    return vec4f(params.x, params.y, params.z, alpha);
}
"#;

/// Shared compiled 120 Hz GPU breathing pulse shader for running agents & syncing peers.
pub fn breathing_pulse_program() -> PaintProgram {
    static PROGRAM: OnceLock<PaintProgram> = OnceLock::new();
    PROGRAM
        .get_or_init(|| {
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            let artifact = ShaderArtifact::Metal(BREATHING_PULSE_METAL);
            #[cfg(not(any(target_os = "macos", target_os = "ios")))]
            let artifact = ShaderArtifact::Wgsl(BREATHING_PULSE_WGSL);
            PaintProgram::from(ShaderMaterial::new(artifact))
        })
        .clone()
}

/// Pure GPU 120 Hz breathing status dot (core + smooth radial ripple, zero CPU timers).
#[ui]
pub fn breathing_pulse_dot(color: Color, size: f32, static_phase: Option<f32>) -> El {
    let [r, g, b, _] = color.components;
    let params = [r, g, b, static_phase.unwrap_or(-1.0)];
    el().size(size)
        .shrink(0.0)
        .pointer_events_none()
        .a11y_hidden()
        .paint(breathing_pulse_program(), PaintInput::from(params))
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

#[cfg(any(target_os = "macos", target_os = "ios"))]
const TEXT_SHIMMER_METAL: &str = r#"
float4 octara_material(float2 uv, float4 params, float time) {
    // params.rgb = host surface sRGB color; params.a = negative for animated (abs = dim),
    // or positive [0..1] for deterministic static phase (for storybook captures).
    float3 srgb = params.rgb;
    float3 lo = srgb / 12.92f;
    float3 hi = pow(max((srgb + 0.055f) / 1.055f, float3(0.0f)), float3(2.4f));
    float3 surface = select(hi, lo, srgb <= 0.04045f);

    float phase = params.a < 0.0f ? fract(time * 0.42f) : params.a;
    float dim = params.a < 0.0f ? clamp(-params.a, 0.15f, 0.72f) : 0.58f;

    // Subtle diagonal beam sweeps across the text:
    // outside beam -> blends toward surface (muted); inside beam -> 0 alpha (crisp full ink).
    float sweep_pos = mix(-0.22f, 1.22f, phase);
    float diagonal_x = uv.x - (uv.y - 0.5f) * 0.06f;
    float dist = (diagonal_x - sweep_pos) / 0.16f;
    float beam = exp(-dist * dist);
    float alpha = dim * (1.0f - beam);
    return float4(surface, clamp(alpha, 0.0f, 0.65f));
}
"#;

#[cfg(not(any(target_os = "macos", target_os = "ios")))]
const TEXT_SHIMMER_WGSL: &str = r#"
fn octara_material(uv: vec2f, params: vec4f, time: f32) -> vec4f {
    let srgb = params.rgb;
    let lo = srgb / 12.92;
    let hi = pow(max((srgb + 0.055) / 1.055, vec3f(0.0)), vec3f(2.4));
    let surface = select(hi, lo, srgb <= vec3f(0.04045));

    let phase = select(params.a, fract(time * 0.42), params.a < 0.0);
    let dim = select(0.58, clamp(-params.a, 0.15, 0.72), params.a < 0.0);

    let sweep_pos = mix(-0.22, 1.22, phase);
    let diagonal_x = uv.x - (uv.y - 0.5) * 0.06;
    let dist = (diagonal_x - sweep_pos) / 0.16;
    let beam = exp(-dist * dist);
    let alpha = dim * (1.0 - beam);
    return vec4f(surface, clamp(alpha, 0.0, 0.65));
}
"#;

/// Animated zero-halo GPU text shimmer shader.
///
/// Overlays the host surface color with a traveling zero-alpha window so text
/// glyphs gleam smoothly without creating a bright box behind the text.
pub fn text_shimmer_program(animated: bool) -> PaintProgram {
    static ANIMATED: OnceLock<PaintProgram> = OnceLock::new();
    static STATIC: OnceLock<PaintProgram> = OnceLock::new();
    let slot = if animated { &ANIMATED } else { &STATIC };
    slot.get_or_init(|| {
        #[cfg(any(target_os = "macos", target_os = "ios"))]
        let artifact = ShaderArtifact::Metal(TEXT_SHIMMER_METAL);
        #[cfg(not(any(target_os = "macos", target_os = "ios")))]
        let artifact = ShaderArtifact::Wgsl(TEXT_SHIMMER_WGSL);
        let material = ShaderMaterial::new(artifact);
        PaintProgram::from(if animated {
            material.animated()
        } else {
            material
        })
    })
    .clone()
}

/// Zero-halo shimmer overlay for active working/thinking status text.
///
/// Pass `static_phase: None` for live animation (`dim = 0.44`), or `Some(0.0..=1.0)`
/// for deterministic storybook / snapshot captures.
#[ui]
pub fn text_shimmer_overlay(surface_color: Color, static_phase: Option<f32>) -> El {
    let [r, g, b, _] = surface_color.to_rgba8().to_u8_array();
    let control = match static_phase {
        Some(phase) => phase.clamp(0.0, 1.0),
        None => -0.44,
    };
    el().position(Position::Absolute)
        .inset(0.0)
        .pointer_events_none()
        .a11y_hidden()
        .paint(
            text_shimmer_program(static_phase.is_none()),
            PaintInput::from([
                f32::from(r) / 255.0,
                f32::from(g) / 255.0,
                f32::from(b) / 255.0,
                control,
            ]),
        )
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
const SPARKLINE_AREA_METAL: &str = r#"
static float octoii_spark_curve(float x) {
    // Smooth telemetry latency curve (normalized y in 0..1, 0 = top, 1 = bottom).
    float trend = 0.56f - 0.26f * x;
    float wave = 0.11f * sin(x * 11.5f + 0.4f) + 0.065f * cos(x * 23.0f - 0.8f);
    return clamp(trend + wave, 0.14f, 0.86f);
}

float4 octara_material(float2 uv, float4 params, float time) {
    (void)time;
    float3 srgb = params.rgb;
    float3 lo = srgb / 12.92f;
    float3 hi = pow(max((srgb + 0.055f) / 1.055f, float3(0.0f)), float3(2.4f));
    float3 accent = select(hi, lo, srgb <= 0.04045f);
    float fill_strength = params.a;

    float y_curve = octoii_spark_curve(uv.x);
    float dy = (octoii_spark_curve(uv.x + 0.004f) - octoii_spark_curve(uv.x - 0.004f)) / 0.008f;
    float perp_dist = abs(uv.y - y_curve) / sqrt(1.0f + dy * dy * 0.16f);

    // Crisp anti-aliased 1.8 px equivalent stroke + soft vertical gradient area fill underneath.
    float stroke = 1.0f - smoothstep(0.016f, 0.038f, perp_dist);
    float under = smoothstep(y_curve - 0.01f, y_curve + 0.015f, uv.y);
    float depth = clamp(1.0f - (uv.y - y_curve) / max(1.0f - y_curve, 0.08f), 0.0f, 1.0f);
    float area = under * pow(depth, 1.8f) * fill_strength;

    // Subtle terminal dot at x = 0.96 for Apple Stocks-style live reading anchor (aspect-corrected for ~10.5:1 chart).
    float2 tip = float2(0.96f, octoii_spark_curve(0.96f));
    float2 d_tip = (uv - tip) * float2(10.5f, 1.0f);
    float dot_mask = 1.0f - smoothstep(0.055f, 0.085f, length(d_tip));

    float alpha = clamp(max(max(stroke * 0.92f, area), dot_mask), 0.0f, 1.0f);
    return float4(accent, alpha);
}
"#;

#[cfg(not(any(target_os = "macos", target_os = "ios")))]
const SPARKLINE_AREA_WGSL: &str = r#"
fn octoii_spark_curve(x: f32) -> f32 {
    let trend = 0.56 - 0.26 * x;
    let wave = 0.11 * sin(x * 11.5 + 0.4) + 0.065 * cos(x * 23.0 - 0.8);
    return clamp(trend + wave, 0.14, 0.86);
}

fn octara_material(uv: vec2f, params: vec4f, _time: f32) -> vec4f {
    let srgb = params.rgb;
    let lo = srgb / 12.92;
    let hi = pow(max((srgb + 0.055) / 1.055, vec3f(0.0)), vec3f(2.4));
    let accent = select(hi, lo, srgb <= vec3f(0.04045));
    let fill_strength = params.a;

    let y_curve = octoii_spark_curve(uv.x);
    let dy = (octoii_spark_curve(uv.x + 0.004) - octoii_spark_curve(uv.x - 0.004)) / 0.008;
    let perp_dist = abs(uv.y - y_curve) / sqrt(1.0 + dy * dy * 0.16);
    let stroke = 1.0 - smoothstep(0.016, 0.038, perp_dist);
    let under = smoothstep(y_curve - 0.01, y_curve + 0.015, uv.y);
    let depth = clamp(1.0 - (uv.y - y_curve) / max(1.0 - y_curve, 0.08), 0.0, 1.0);
    let area = under * pow(depth, 1.8) * fill_strength;

    let tip = vec2f(0.96, octoii_spark_curve(0.96));
    let d_tip = (uv - tip) * vec2f(10.5, 1.0);
    let dot_mask = 1.0 - smoothstep(0.055, 0.085, length(d_tip));

    let alpha = clamp(max(max(stroke * 0.92, area), dot_mask), 0.0, 1.0);
    return vec4f(accent, alpha);
}
"#;

/// Single-pass anti-aliased GPU area sparkline for `:::view` Generative UI charts.
pub fn sparkline_area_program() -> PaintProgram {
    static PROGRAM: OnceLock<PaintProgram> = OnceLock::new();
    PROGRAM
        .get_or_init(|| {
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            let artifact = ShaderArtifact::Metal(SPARKLINE_AREA_METAL);
            #[cfg(not(any(target_os = "macos", target_os = "ios")))]
            let artifact = ShaderArtifact::Wgsl(SPARKLINE_AREA_WGSL);
            PaintProgram::from(ShaderMaterial::new(artifact))
        })
        .clone()
}

/// GPU area sparkline surface (`0` offscreen passes, Apple Stocks-style smooth curve + fade).
#[ui]
pub fn sparkline_area_chart(accent: Color, fill_strength: f32) -> El {
    let [r, g, b, _] = accent.to_rgba8().to_u8_array();
    el().w(rel(1.0)).h(64.0).rounded_md().paint(
        sparkline_area_program(),
        PaintInput::from([
            f32::from(r) / 255.0,
            f32::from(g) / 255.0,
            f32::from(b) / 255.0,
            fill_strength.clamp(0.0, 0.5),
        ]),
    )
}
