//! Direct Metal `CustomPass` encoders for Octoii's restrained GPU materials.

use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
    time::Instant,
};

use objc2::{rc::Retained, runtime::ProtocolObject};
use objc2_foundation::NSString;
use objc2_metal::{
    MTLDevice, MTLLibrary, MTLPixelFormat, MTLRenderPipelineDescriptor, MTLRenderPipelineState,
};
use octara::{CustomPass, CustomPassMode, PaintProgram};
use octara_render_metal::{MetalCustomPass, MetalCustomPassContext, MetalError};
use octoii_ui_core::design::gpu::{GpuPasses, register_gpu_passes};

const MATERIAL_MSL: &str = r#"
#include <metal_stdlib>
using namespace metal;

struct QuadOut {
    float4 position [[position]];
    float2 uv;
};

struct MaterialUniforms {
    float4 params;
    float4 meta; // x = time_s
};

vertex QuadOut octoii_quad_vs(uint vid [[vertex_id]]) {
    float2 positions[3] = {
        float2(-1.0f, -1.0f),
        float2( 3.0f, -1.0f),
        float2(-1.0f,  3.0f),
    };
    float2 pos = positions[vid];
    QuadOut out;
    out.position = float4(pos, 0.0f, 1.0f);
    out.uv = float2(pos.x * 0.5f + 0.5f, 0.5f - pos.y * 0.5f);
    return out;
}

static float octoii_sheen_grain(float2 uv) {
    float2 p = floor(uv * 256.0f);
    return fract(sin(dot(p, float2(12.9898f, 78.233f))) * 43758.5453f) - 0.5f;
}

static float4 premultiply(float4 rgba) {
    float a = clamp(rgba.a, 0.0f, 1.0f);
    return float4(rgba.rgb * a, a);
}

fragment float4 octoii_tactile_sheen_fs(
    QuadOut in [[stage_in]],
    constant MaterialUniforms& u [[buffer(0)]]
) {
    float2 uv = in.uv;
    float top_lift = u.params.x;
    float top_rim = u.params.y;
    float bottom_shade = u.params.z;
    float grain_amt = u.params.w;

    float side_arc = smoothstep(0.0f, 0.22f, uv.x) * smoothstep(0.0f, 0.22f, 1.0f - uv.x);
    float rim = exp(-uv.y * 16.0f) * (0.45f + 0.55f * side_arc) * top_rim;
    float lift = pow(max(1.0f - smoothstep(0.0f, 0.44f, uv.y), 0.0f), 1.5f) * top_lift;
    float white_a = clamp(rim + lift, 0.0f, 0.45f);
    float black_a = smoothstep(0.58f, 1.0f, uv.y) * bottom_shade;
    float grain = octoii_sheen_grain(uv) * grain_amt;

    if (white_a >= black_a) {
        return premultiply(float4(1.0f, 1.0f, 1.0f, clamp(white_a - black_a + max(grain, 0.0f), 0.0f, 1.0f)));
    }
    return premultiply(float4(0.0f, 0.0f, 0.0f, clamp(black_a - white_a + max(-grain, 0.0f), 0.0f, 1.0f)));
}

fragment float4 octoii_breathing_pulse_fs(
    QuadOut in [[stage_in]],
    constant MaterialUniforms& u [[buffer(0)]]
) {
    float2 centered = in.uv - float2(0.5f, 0.5f);
    float dist = length(centered) * 2.0f;
    float phase = u.params.w >= 0.0f ? u.params.w : fract(u.meta.x * 0.55f);
    float core = 1.0f - smoothstep(0.32f, 0.44f, dist);
    float ring_radius = 0.36f + phase * 0.58f;
    float ring = exp(-pow((dist - ring_radius) * 6.5f, 2.0f)) * (1.0f - phase) * 0.55f;
    float glow = exp(-dist * dist * 4.2f) * (0.24f + 0.12f * sin(phase * 6.28318f));
    float alpha = clamp(core + ring + glow, 0.0f, 1.0f);
    return premultiply(float4(u.params.xyz, alpha));
}

fragment float4 octoii_text_shimmer_fs(
    QuadOut in [[stage_in]],
    constant MaterialUniforms& u [[buffer(0)]]
) {
    float3 srgb = u.params.rgb;
    float3 lo = srgb / 12.92f;
    float3 hi = pow(max((srgb + 0.055f) / 1.055f, float3(0.0f)), float3(2.4f));
    float3 surface = select(hi, lo, srgb <= 0.04045f);

    float phase = u.params.a < 0.0f ? fract(u.meta.x * 0.42f) : u.params.a;
    float dim = u.params.a < 0.0f ? clamp(-u.params.a, 0.15f, 0.72f) : 0.58f;

    float sweep_pos = mix(-0.22f, 1.22f, phase);
    float diagonal_x = in.uv.x - (in.uv.y - 0.5f) * 0.06f;
    float dist = (diagonal_x - sweep_pos) / 0.16f;
    float beam = exp(-dist * dist);
    float alpha = dim * (1.0f - beam);
    return premultiply(float4(surface, clamp(alpha, 0.0f, 0.65f)));
}

static float octoii_spark_curve(float x) {
    float trend = 0.56f - 0.26f * x;
    float wave = 0.11f * sin(x * 11.5f + 0.4f) + 0.065f * cos(x * 23.0f - 0.8f);
    return clamp(trend + wave, 0.14f, 0.86f);
}

fragment float4 octoii_sparkline_area_fs(
    QuadOut in [[stage_in]],
    constant MaterialUniforms& u [[buffer(0)]]
) {
    float2 uv = in.uv;
    float3 srgb = u.params.rgb;
    float3 lo = srgb / 12.92f;
    float3 hi = pow(max((srgb + 0.055f) / 1.055f, float3(0.0f)), float3(2.4f));
    float3 accent = select(hi, lo, srgb <= 0.04045f);
    float fill_strength = u.params.a;

    float y_curve = octoii_spark_curve(uv.x);
    float dy = (octoii_spark_curve(uv.x + 0.004f) - octoii_spark_curve(uv.x - 0.004f)) / 0.008f;
    float perp_dist = abs(uv.y - y_curve) / sqrt(1.0f + dy * dy * 0.16f);

    float stroke = 1.0f - smoothstep(0.016f, 0.038f, perp_dist);
    float under = smoothstep(y_curve - 0.01f, y_curve + 0.015f, uv.y);
    float depth = clamp(1.0f - (uv.y - y_curve) / max(1.0f - y_curve, 0.08f), 0.0f, 1.0f);
    float area = under * pow(depth, 1.8f) * fill_strength;

    float2 tip = float2(0.96f, octoii_spark_curve(0.96f));
    float2 d_tip = (uv - tip) * float2(10.5f, 1.0f);
    float dot_mask = 1.0f - smoothstep(0.055f, 0.085f, length(d_tip));

    float alpha = clamp(max(max(stroke * 0.92f, area), dot_mask), 0.0f, 1.0f);
    return premultiply(float4(accent, alpha));
}
"#;

type Pipeline = Retained<ProtocolObject<dyn MTLRenderPipelineState>>;

struct CachedPipelines {
    libraries: HashMap<usize, Retained<ProtocolObject<dyn MTLLibrary>>>,
    pipelines: HashMap<(usize, &'static str), Pipeline>,
}

fn cache() -> &'static Mutex<CachedPipelines> {
    static CACHE: OnceLock<Mutex<CachedPipelines>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(CachedPipelines {
            libraries: HashMap::new(),
            pipelines: HashMap::new(),
        })
    })
}

fn clock_epoch() -> Instant {
    static START: OnceLock<Instant> = OnceLock::new();
    *START.get_or_init(Instant::now)
}

fn pipeline_for(
    device: &ProtocolObject<dyn MTLDevice>,
    fragment_name: &'static str,
) -> Result<Pipeline, MetalError> {
    let device_key = std::ptr::from_ref(device) as *const () as usize;
    let mut guard = cache()
        .lock()
        .map_err(|_| MetalError::from("Metal custom pass cache poisoned"))?;
    if let Some(existing) = guard.pipelines.get(&(device_key, fragment_name)) {
        return Ok(existing.clone());
    }
    let library = if let Some(existing) = guard.libraries.get(&device_key) {
        existing.clone()
    } else {
        let source = NSString::from_str(MATERIAL_MSL);
        let compiled = device
            .newLibraryWithSource_options_error(&source, None)
            .map_err(|error| MetalError::from(error.to_string()))?;
        guard.libraries.insert(device_key, compiled.clone());
        compiled
    };

    let vertex = library
        .newFunctionWithName(&NSString::from_str("octoii_quad_vs"))
        .ok_or_else(|| MetalError::from("missing octoii_quad_vs shader"))?;
    let fragment = library
        .newFunctionWithName(&NSString::from_str(fragment_name))
        .ok_or_else(|| MetalError::from(format!("missing {fragment_name} shader")))?;

    let descriptor = MTLRenderPipelineDescriptor::new();
    descriptor.setVertexFunction(Some(&vertex));
    descriptor.setFragmentFunction(Some(&fragment));
    let color = unsafe { descriptor.colorAttachments().objectAtIndexedSubscript(0) };
    color.setPixelFormat(MTLPixelFormat::RGBA16Float);
    let pipeline = device
        .newRenderPipelineStateWithDescriptor_error(&descriptor)
        .map_err(|error| MetalError::from(error.to_string()))?;
    guard
        .pipelines
        .insert((device_key, fragment_name), pipeline.clone());
    Ok(pipeline)
}

fn encode_material(
    ctx: &mut MetalCustomPassContext<'_>,
    fragment_name: &'static str,
    animated: bool,
) -> Result<(), MetalError> {
    let params = ctx.binding.input.params;
    let time_s = if animated {
        clock_epoch().elapsed().as_secs_f32()
    } else {
        0.0
    };
    let words: [f32; 8] = [
        params[0], params[1], params[2], params[3], time_s, 0.0, 0.0, 0.0,
    ];
    let mut bytes = [0u8; 32];
    for (index, word) in words.iter().enumerate() {
        bytes[index * 4..(index + 1) * 4].copy_from_slice(&word.to_le_bytes());
    }
    let pipeline = pipeline_for(ctx.device, fragment_name)?;
    ctx.graphics(|graphics| {
        graphics.set_pipeline(&pipeline);
        graphics.set_fragment_bytes(0, &bytes);
        graphics.draw(3, 1);
        Ok(())
    })
}

fn custom_program(
    fragment_name: &'static str,
    mode: CustomPassMode,
    animated: bool,
) -> PaintProgram {
    PaintProgram::from(
        CustomPass::new(mode).with_backend(MetalCustomPass::new(move |ctx| {
            encode_material(ctx, fragment_name, animated)
        })),
    )
}

/// Registers Octoii's direct Metal `CustomPass` material encoders with `octoii-ui-core`.
pub fn register() {
    register_gpu_passes(GpuPasses {
        tactile_sheen: custom_program("octoii_tactile_sheen_fs", CustomPassMode::Retained, false),
        breathing_pulse_animated: custom_program(
            "octoii_breathing_pulse_fs",
            CustomPassMode::Volatile,
            true,
        ),
        breathing_pulse_static: custom_program(
            "octoii_breathing_pulse_fs",
            CustomPassMode::Retained,
            false,
        ),
        text_shimmer_animated: custom_program(
            "octoii_text_shimmer_fs",
            CustomPassMode::Volatile,
            true,
        ),
        text_shimmer_static: custom_program(
            "octoii_text_shimmer_fs",
            CustomPassMode::Retained,
            false,
        ),
        sparkline_area: custom_program("octoii_sparkline_area_fs", CustomPassMode::Retained, false),
    });
}
