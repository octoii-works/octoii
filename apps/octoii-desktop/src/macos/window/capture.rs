//! Recompose authorized Block draws from one sampled frame.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use octara::{
    App,
    model::{geometry::Rect, identity::FrameStamp},
    runtime::WindowId,
    tree::NodeId,
};
use octara_inspect::driver::PaintedCapture;
use octara_pipeline::{DrawRole, NativeEngine, ObservedFrame, SampleError, SampledFrame};
use octara_render::frame::{
    CLIP_ROOT, ClipNode, CurveDraw, DrawItem, DrawPayload, FrameView, FrameWriter, NO_PARAM,
    PassOp, RamFrame, RamFrameWriter,
    assets::{
        AssetError, AssetResolver, CpuAssetResolver, CurveBinding, CurveChunk, FontInstanceKey,
        FrameAssets, GlyphBinding, GlyphRequest, ImageBindingSource,
    },
};
use octara_render_metal::{GpuContext, MetalFrameSession};
use octoii_client::rpc::{PaneRef, WindowError, WindowReply};

const MAX_SIDE: f32 = 4096.0;
const MAX_PIXELS: f32 = 8_000_000.0;
const MAX_PNG_BYTES: usize = 8 * 1024 * 1024;

pub(super) struct Frame {
    panes: Vec<PaneRef>,
    frame: RamFrame,
    assets: FrameAssets,
}

impl Frame {
    pub(super) fn render(self) -> Result<WindowReply, WindowError> {
        let context = GpuContext::system_default_frame()
            .map_err(|_| capture_unavailable("Metal context is unavailable"))?;
        let mut renderer = MetalFrameSession::new(context)
            .map_err(|_| capture_unavailable("Metal offscreen session is unavailable"))?;
        let mut capture = PaintedCapture::new(move |frame, assets| {
            renderer
                .capture(frame, assets)
                .map_err(|error| error.to_string())
        });
        let picture = capture
            .render(self.frame.view(), &self.assets)
            .map_err(|_| capture_unavailable("Metal readback did not complete"))?;
        let (width, height) = (picture.width(), picture.height());
        let mut png = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png, width, height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_source_srgb(png::SrgbRenderingIntent::Perceptual);
            let mut writer = encoder.write_header().map_err(unavailable)?;
            writer
                .write_image_data(picture.rgba())
                .map_err(unavailable)?;
            writer.finish().map_err(unavailable)?;
        }
        if png.len() > MAX_PNG_BYTES {
            return Err(capture_unavailable(
                "PNG exceeds the capture response bound",
            ));
        }
        Ok(WindowReply::Capture {
            panes: self.panes,
            width,
            height,
            png,
        })
    }
}

pub(super) fn freeze(
    display: &octoii_ui::chrome::WindowMount,
    app: &mut App,
    window: WindowId,
    stamp: Option<FrameStamp>,
    panes: &[PaneRef],
) -> Result<Option<Frame>, WindowError> {
    let roots = panes
        .iter()
        .map(|pane| {
            octoii_ui::chrome::capture_pane(display, app, window, pane).map(|node| (pane, node))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let now = app.runtime().now();
    app.runtime_mut()
        .with_host_engine_mut::<NativeEngine, _>(window, |tree, engine| {
            let Some(latest) = engine.latest() else {
                return Ok(None);
            };
            // A passive command can commit a new window revision before it is presented. Capture
            // the committed scene in that case, without an AppKit activation or a display grab.
            let sampled_at = stamp
                .filter(|stamp| {
                    latest.tree == stamp.tree
                        && latest.number == stamp.native_rev
                        && latest.epoch == stamp.epoch
                })
                .map_or(now, |stamp| stamp.sample.sampled_at);
            let sample = match engine.sample_capture(tree, latest.viewport.clone(), sampled_at) {
                Ok(sample) => sample,
                Err(
                    SampleError::Uncommitted
                    | SampleError::StaleProjection
                    | SampleError::StaleViewport,
                ) => return Ok(None),
                Err(SampleError::InvalidViewport) => {
                    return Err(capture_unavailable("invalid sampled viewport"));
                }
            };
            let viewport = Rect::new(
                0.,
                0.,
                sample.viewport.size.width,
                sample.viewport.size.height,
            );
            let observed = observe_outlines(&sample)?;
            let mut accepted = Vec::new();
            let mut approved = HashSet::new();
            for (pane, root) in &roots {
                let nodes: HashSet<_> = tree.subtree(*root).collect();
                if sample.visual_bounds(*root).is_none()
                    || nodes.is_empty()
                    || nodes.iter().any(|&node| {
                        tree.native(node).is_some() || tree.is_semantically_sensitive(node)
                    })
                    || !can_recompose(&observed, &nodes)?
                {
                    continue;
                }
                if !approved.is_disjoint(&nodes) {
                    return Err(capture_unavailable("capture roots overlap"));
                }
                accepted.push((*pane).clone());
                approved.extend(nodes);
            }
            let crop = Crop::new(viewport, sample.viewport.scale)?;
            let (frame, assets) = compose(&observed, &approved, crop)?;
            Ok(Some(Frame {
                panes: accepted,
                frame,
                assets,
            }))
        })
        .ok_or_else(|| capture_unavailable("native render engine is unavailable"))?
}

fn observe_outlines(sample: &SampledFrame<'_>) -> Result<ObservedFrame, WindowError> {
    let mut writer = RamFrameWriter::new(sample.viewport_px(), sample.viewport.scale);
    let mut assets = OutlineAssets::default();
    let mut draws = Vec::new();
    sample
        .emit_observed(&mut writer, &mut assets, &mut |draw| draws.push(draw))
        .map_err(|_| capture_unavailable("could not observe the sampled frame"))?;
    Ok(ObservedFrame {
        frame: writer.finish().map_err(unavailable)?,
        assets: assets.0.finish(),
        draws,
    })
}

// Ask Octara to use independent outlines instead of a window-wide hinted glyph atlas.
#[derive(Default)]
struct OutlineAssets(CpuAssetResolver);

impl AssetResolver for OutlineAssets {
    fn resolve_glyph(
        &mut self,
        font: &FontInstanceKey,
        request: GlyphRequest,
    ) -> Result<GlyphBinding, AssetError> {
        self.0.resolve_glyph(
            font,
            GlyphRequest {
                pixel: None,
                resident_phase_position: None,
                ..request
            },
        )
    }

    fn resolve_image(&mut self, image: &ImageBindingSource) -> Result<Option<u32>, AssetError> {
        match image {
            ImageBindingSource::Pixels(_) => self.0.resolve_image(image),
            ImageBindingSource::External(_) => Ok(None),
        }
    }

    fn resolve_curve(&mut self, chunk: Arc<CurveChunk>) -> Result<CurveBinding, AssetError> {
        self.0.resolve_curve(chunk)
    }
}

struct Crop {
    origin: [f32; 2],
    pixels: [f32; 2],
    scale: f32,
}

impl Crop {
    fn new(bounds: Rect, scale: f32) -> Result<Self, WindowError> {
        let start = [(bounds.x * scale).floor(), (bounds.y * scale).floor()];
        let end = [
            (bounds.right() * scale).ceil(),
            (bounds.bottom() * scale).ceil(),
        ];
        let pixels = [end[0] - start[0], end[1] - start[1]];
        if !scale.is_finite()
            || scale <= 0.
            || bounds.is_empty()
            || pixels
                .into_iter()
                .any(|extent| !extent.is_finite() || extent < 1. || extent > MAX_SIDE)
            || pixels[0] * pixels[1] > MAX_PIXELS
        {
            return Err(capture_unavailable(
                "pane extent is empty or exceeds the capture bound",
            ));
        }
        Ok(Self {
            origin: [start[0] / scale, start[1] / scale],
            pixels,
            scale,
        })
    }
}

fn can_recompose(observed: &ObservedFrame, nodes: &HashSet<NodeId>) -> Result<bool, WindowError> {
    let mut group_depth = 0usize;
    let mut found = false;
    for pass in observed.view().streams.pass_ops {
        match pass {
            PassOp::BeginGroup { .. } => group_depth += 1,
            PassOp::EndGroup => {
                group_depth = group_depth
                    .checked_sub(1)
                    .ok_or(WindowError::CaptureUnavailable)?;
            }
            PassOp::DrawSpan(span) => {
                for index in span.clone() {
                    let draw = observed
                        .draws
                        .get(index as usize)
                        .ok_or(WindowError::CaptureUnavailable)?;
                    if draw.node.is_some_and(|node| nodes.contains(&node)) {
                        if group_depth != 0 || !is_independent(draw.item, draw.role) {
                            return Ok(false);
                        }
                        found = true;
                    }
                }
            }
            PassOp::BackdropBlur { .. } | PassOp::CustomPass { .. } => {}
        }
    }
    Ok(found && group_depth == 0)
}

fn is_independent(item: DrawItem, role: DrawRole) -> bool {
    match (item.decoded_payload(), role) {
        (
            Some(DrawPayload::Quad(quad)),
            DrawRole::Background | DrawRole::Quad | DrawRole::Outline | DrawRole::Scrollbar(_),
        ) => quad.param_offset == NO_PARAM && quad.flags == 0 && quad.blur_sigma == 0.,
        (Some(DrawPayload::Curve(_)), DrawRole::Glyph { .. }) => true,
        (Some(DrawPayload::Image(image)), DrawRole::Glyph { .. }) => image.param_offset == NO_PARAM,
        _ => false,
    }
}

fn compose(
    observed: &ObservedFrame,
    nodes: &HashSet<NodeId>,
    crop: Crop,
) -> Result<(RamFrame, FrameAssets), WindowError> {
    let source = observed.view();
    if observed.draws.len() != source.streams.draws.len() {
        return Err(capture_unavailable(
            "draw provenance does not cover the sampled frame",
        ));
    }
    let mut painter = Painter {
        source,
        source_assets: &observed.assets,
        target: RamFrameWriter::new(crop.pixels, crop.scale),
        target_assets: CpuAssetResolver::default(),
        transforms: HashMap::new(),
        clips: HashMap::new(),
        crop,
    };
    let mut group_depth = 0usize;
    let mut drawn = 0;
    for pass in source.streams.pass_ops {
        match pass {
            PassOp::BeginGroup { .. } => group_depth += 1,
            PassOp::EndGroup => {
                group_depth = group_depth
                    .checked_sub(1)
                    .ok_or(WindowError::CaptureUnavailable)?
            }
            PassOp::DrawSpan(span) => {
                for index in span.clone() {
                    let draw = observed
                        .draws
                        .get(index as usize)
                        .ok_or(WindowError::CaptureUnavailable)?;
                    if draw.index != index
                        || source.streams.draws.get(index as usize) != Some(&draw.item)
                    {
                        return Err(WindowError::CaptureUnavailable);
                    }
                    if draw.node.is_some_and(|node| nodes.contains(&node)) {
                        if group_depth != 0 {
                            return Err(capture_unavailable(
                                "pane draw depends on group compositing",
                            ));
                        }
                        painter.draw(draw.item, draw.role)?;
                        drawn += 1;
                    }
                }
            }
            // Stage admits only plain authored draws. No backdrop or custom passes enter the export.
            PassOp::BackdropBlur { .. } | PassOp::CustomPass { .. } => {}
        }
    }
    if group_depth != 0 || drawn == 0 {
        return Err(capture_unavailable("no complete pane draw span was found"));
    }
    painter
        .target
        .push_pass_op(PassOp::DrawSpan(0..drawn))
        .map_err(unavailable)?;
    let frame = painter.target.finish().map_err(unavailable)?;
    frame.view().validate().map_err(unavailable)?;
    Ok((frame, painter.target_assets.finish()))
}

struct Painter<'a> {
    source: FrameView<'a>,
    source_assets: &'a FrameAssets,
    target: RamFrameWriter,
    target_assets: CpuAssetResolver,
    transforms: HashMap<u32, u32>,
    clips: HashMap<u32, u32>,
    crop: Crop,
}

impl Painter<'_> {
    fn draw(&mut self, item: DrawItem, role: DrawRole) -> Result<(), WindowError> {
        let payload = match (item.decoded_payload(), role) {
            (
                Some(DrawPayload::Quad(quad)),
                DrawRole::Background | DrawRole::Quad | DrawRole::Outline | DrawRole::Scrollbar(_),
            ) if quad.param_offset == NO_PARAM && quad.flags == 0 && quad.blur_sigma == 0. => {
                DrawPayload::Quad(quad)
            }
            (Some(DrawPayload::Curve(curve)), DrawRole::Glyph { .. }) => {
                let chunk = self
                    .source_assets
                    .curve(curve.curve_space_id)
                    .cloned()
                    .ok_or(WindowError::CaptureUnavailable)?;
                let remapped = self
                    .target_assets
                    .resolve_curve(chunk)
                    .map_err(unavailable)?;
                DrawPayload::Curve(CurveDraw {
                    curve_space_id: remapped.space_id,
                    ..curve
                })
            }
            (Some(DrawPayload::Image(image)), DrawRole::Glyph { .. })
                if image.param_offset == NO_PARAM =>
            {
                let binding = self
                    .source_assets
                    .image(image.texture_slot)
                    .filter(|image| matches!(image, ImageBindingSource::Pixels(_)))
                    .ok_or(WindowError::CaptureUnavailable)?;
                let slot = self
                    .target_assets
                    .resolve_image(binding)
                    .map_err(unavailable)?
                    .ok_or(WindowError::CaptureUnavailable)?;
                DrawPayload::Image(octara_render::frame::ImageDraw {
                    texture_slot: slot,
                    ..image
                })
            }
            _ => {
                let reason = match role {
                    DrawRole::Background | DrawRole::Quad => {
                        "pane shape uses an unsupported paint operation"
                    }
                    DrawRole::Glyph { .. } => "pane glyph uses an unsupported binding",
                    DrawRole::Outline | DrawRole::Scrollbar(_) => {
                        "pane outline uses an unsupported effect"
                    }
                    DrawRole::Gradient | DrawRole::Shadow => {
                        "pane draw depends on a paint parameter table"
                    }
                    DrawRole::Image | DrawRole::Cutout => {
                        "pane draw references a native or unrelated texture"
                    }
                };
                return Err(capture_unavailable(reason));
            }
        };
        let transform = self.transform(item.transform_id)?;
        let clip = self.clip(item.clip_chain_id)?;
        self.target
            .push_draw(DrawItem::new(
                item.bounds,
                clip,
                transform,
                item.color,
                payload,
            ))
            .map_err(unavailable)?;
        Ok(())
    }

    fn transform(&mut self, index: u32) -> Result<u32, WindowError> {
        if let Some(&id) = self.transforms.get(&index) {
            return Ok(id);
        }
        let mut value = *self
            .source
            .streams
            .transforms
            .get(index as usize)
            .ok_or(WindowError::CaptureUnavailable)?;
        value.m[4] -= self.crop.origin[0];
        value.m[5] -= self.crop.origin[1];
        let id = self.target.push_transform(value).map_err(unavailable)?;
        self.transforms.insert(index, id);
        Ok(id)
    }

    fn clip(&mut self, index: u32) -> Result<u32, WindowError> {
        let mut current = index;
        let mut ancestry = Vec::new();
        while current != CLIP_ROOT && !self.clips.contains_key(&current) {
            let value = *self
                .source
                .streams
                .clip_nodes
                .get(current as usize)
                .ok_or(WindowError::CaptureUnavailable)?;
            if value.parent_id != CLIP_ROOT && value.parent_id >= current {
                return Err(WindowError::CaptureUnavailable);
            }
            ancestry.push((current, value));
            current = value.parent_id;
        }
        let mut parent = self.clips.get(&current).copied().unwrap_or(CLIP_ROOT);
        for (index, value) in ancestry.into_iter().rev() {
            let shape = *self
                .source
                .streams
                .clip_shapes
                .get(value.shape_id as usize)
                .ok_or(WindowError::CaptureUnavailable)?;
            let shape = self.target.push_clip_shape(shape).map_err(unavailable)?;
            let transform = self.transform(value.transform_id)?;
            parent = self
                .target
                .push_clip_node(ClipNode {
                    parent_id: parent,
                    shape_id: shape,
                    transform_id: transform,
                    flags: value.flags,
                })
                .map_err(unavailable)?;
            self.clips.insert(index, parent);
        }
        Ok(parent)
    }
}

fn trace(reason: &str) {
    if cfg!(debug_assertions) {
        eprintln!("octoii-desktop: Stage capture: {reason}");
    }
}

fn capture_unavailable(reason: &str) -> WindowError {
    trace(reason);
    WindowError::CaptureUnavailable
}

fn unavailable(_: impl std::fmt::Display) -> WindowError {
    WindowError::CaptureUnavailable
}

#[cfg(test)]
mod tests {
    use super::*;
    use octara::Styled;
    use octara_pipeline::DrawObservation;
    use octara_render::frame::{QuadDraw, Transform2D, pack_half4};

    fn observed(group: bool) -> (ObservedFrame, NodeId, Crop) {
        let selected = NodeId::new(1, 1).unwrap();
        let unrelated = NodeId::new(2, 1).unwrap();
        let mut writer = RamFrameWriter::new([50., 50.], 1.);
        let transform = writer.push_transform(Transform2D::IDENTITY).unwrap();
        let bounds = [10., 10., 30., 25.];
        let mut draws = Vec::new();
        for (node, color) in [
            (selected, pack_half4([0., 1., 0., 1.])),
            (unrelated, pack_half4([1., 0., 0., 1.])),
        ] {
            let item = DrawItem::new(
                bounds,
                CLIP_ROOT,
                transform,
                color,
                DrawPayload::Quad(QuadDraw::default()),
            );
            draws.push(DrawObservation {
                index: writer.push_draw(item).unwrap(),
                node: Some(node),
                role: DrawRole::Quad,
                item,
                transform: Transform2D::IDENTITY.m,
                clip_bounds: Rect::new(0., 0., 50., 50.),
                node_opacity: 1.,
            });
        }
        if group {
            writer
                .push_pass_op(PassOp::BeginGroup {
                    rect: bounds,
                    opacity: 0.5,
                    clip_chain_id: CLIP_ROOT,
                    target_format: 0,
                    flags: 0,
                })
                .unwrap();
        }
        writer.push_pass_op(PassOp::DrawSpan(0..2)).unwrap();
        if group {
            writer.push_pass_op(PassOp::EndGroup).unwrap();
        }
        let source = ObservedFrame {
            frame: writer.finish().unwrap(),
            assets: FrameAssets::default(),
            draws,
        };
        (
            source,
            selected,
            Crop::new(Rect::new(10., 10., 20., 15.), 1.).unwrap(),
        )
    }

    #[test]
    fn metal_recomposes_only_authorized_pane_draws() {
        let (source, selected, crop) = observed(false);
        let (result, assets) = compose(&source, &HashSet::from([selected]), crop).unwrap();
        let view = result.view();
        assert_eq!(view.header.viewport_px, [20., 15.]);
        assert_eq!(view.streams.draws.len(), 1);
        let mut renderer =
            MetalFrameSession::new(GpuContext::system_default_frame().unwrap()).unwrap();
        let picture = renderer.capture(view, &assets).unwrap();
        assert_eq!((picture.width(), picture.height()), (20, 15));
        let center = (7 * 20 + 10) * 4;
        assert_eq!(&picture.rgba()[center..center + 4], &[0, 255, 0, 255]);
    }

    #[test]
    fn capture_rejects_selected_draws_depended_on_group_compositing() {
        let (source, selected, crop) = observed(true);
        assert!(matches!(
            compose(&source, &HashSet::from([selected]), crop),
            Err(WindowError::CaptureUnavailable)
        ));
    }

    #[test]
    fn cached_texture_disqualifies_its_block_without_sampled_pixels() {
        let (mut source, selected, crop) = observed(false);
        let texture_node = source.draws[1].node.unwrap();
        let mut cached = source.draws[1];
        cached.role = DrawRole::Image;
        cached.item = DrawItem::new(
            cached.item.bounds,
            CLIP_ROOT,
            0,
            cached.item.color,
            DrawPayload::Image(octara_render::frame::ImageDraw::default()),
        );
        let mut writer = RamFrameWriter::new([50., 50.], 1.);
        writer.push_transform(Transform2D::IDENTITY).unwrap();
        writer.push_draw(source.draws[0].item).unwrap();
        writer.push_draw(cached.item).unwrap();
        writer.push_pass_op(PassOp::DrawSpan(0..2)).unwrap();
        source.frame = writer.finish().unwrap();
        source.draws[1] = cached;
        assert!(!can_recompose(&source, &HashSet::from([texture_node])).unwrap());
        let allowed = HashSet::from([selected]);
        assert!(can_recompose(&source, &allowed).unwrap());
        let (composed, _) = compose(&source, &allowed, crop).unwrap();
        assert_eq!(composed.view().streams.draws.len(), 1);
    }

    #[test]
    fn mixed_window_png_contains_only_granted_independent_layers() {
        use octara::prelude::{Color, text, vstack};
        use octara_inspect::HeadlessDriver;
        use octoii_client::rpc::{BlockPlacement, MountedBlock, WindowCommand};
        use octoii_core::secrets::Redacted;
        use octoii_ui::{
            approval::{HostSecuritySurface, mount_security_surface},
            chrome::{WindowMount, display_command},
        };
        use serde_json::json;

        let display = WindowMount::default()
            .with_terminal(|_, _| {
                vstack()
                    .width(80.)
                    .height(80.)
                    .background(Color::from_rgb8(255, 0, 0))
                    .child(
                        vstack()
                            .sensitive()
                            .size(30.)
                            .background(Color::from_rgb8(255, 128, 0)),
                    )
            })
            .with_browser(crate::macos::browser::view);
        let app = octoii_ui::app(display.clone())
            .with_module(octara_modules::webview::mock())
            .map_windows(|window| {
                window.with_layer(|_| {
                    vstack()
                        .absolute()
                        .width(80.)
                        .height(80.)
                        .background(Color::from_rgb8(0, 255, 255))
                })
            });
        let mut driver = HeadlessDriver::default();
        let window = driver.launch(app).unwrap()[0];
        let mut grants = Vec::new();
        let mut sensitive_terminal = None;
        for (id, place, color, allowed) in [
            (1, BlockPlacement::Replace, [0, 255, 0, 255], true),
            (2, BlockPlacement::Right, [255, 0, 0, 255], false),
            (3, BlockPlacement::Down, [0, 0, 255, 255], true),
            (4, BlockPlacement::Peek, [255, 0, 255, 255], false),
        ] {
            let kind = match id {
                2 => json!({"terminal": vec![id;16]}),
                3 => json!({"browser": format!("{id:064x}")}),
                _ => json!({"scene": format!("scene-{id}")}),
            };
            let body = if id == 3 {
                "The approved Browser provider published this document.".to_owned()
            } else {
                json!({
                    "format": "octara.scene/1",
                    "nodes": [{"content": {"kind": "box"}, "style": {"width": 80, "height": 80, "background": color}}]
                }).to_string()
            };
            let block: MountedBlock = serde_json::from_value(json!({
                "pane": {
                    "block": {"session_id": vec![id;16], "id": vec![id;16]},
                    "kind": kind,
                    "owner": {"proc_id": vec![id;16], "instance_gen": 1},
                    "source_cursor": {"volume": vec![id;16], "epoch": 1, "seq": 1, "key_epoch": 0, "head_hash": vec![id;32]},
                },
                "title": format!("Layer {id}"),
                "text": body,
            })).unwrap();
            if allowed {
                grants.push(block.pane.clone());
            }
            if id == 2 {
                sensitive_terminal = Some(block.pane.clone());
            }
            display_command(
                &display,
                driver.app_mut(),
                window,
                WindowCommand::Open {
                    block,
                    place,
                    focus: false,
                    scope: None,
                },
            )
            .unwrap();
        }
        let capture = |driver: &mut HeadlessDriver, panes: &[PaneRef]| {
            let frame = freeze(&display, driver.app_mut(), window, None, panes)
                .unwrap()
                .unwrap();
            let WindowReply::Capture {
                panes: captured,
                png,
                ..
            } = frame.render().unwrap()
            else {
                panic!("missing mixed capture");
            };
            assert_eq!(captured, panes);
            let mut decoder = png::Decoder::new(std::io::Cursor::new(png))
                .read_info()
                .unwrap();
            let mut pixels = vec![0; decoder.output_buffer_size().unwrap()];
            let info = decoder.next_frame(&mut pixels).unwrap();
            pixels.truncate(info.buffer_size());
            pixels
        };
        let authorized = capture(&mut driver, &grants);
        assert_ne!(authorized, capture(&mut driver, &grants[..1]));
        let terminal = sensitive_terminal.unwrap();
        assert!(
            matches!(
                freeze(&display, driver.app_mut(), window, None, &[terminal]),
                Err(WindowError::CaptureUnavailable)
            ),
            "sensitive subtree was granted capture"
        );
        let secret = Redacted::new("sentinel for host-only security");
        mount_security_surface(
            &display,
            driver.app_mut(),
            window,
            Some(HostSecuritySurface::new(move |_| {
                let label = secret.with(|value| (*value).to_owned());
                text(label).background(Color::from_rgb8(255, 255, 0))
            })),
        )
        .unwrap();

        let pixels = capture(&mut driver, &grants);
        assert_eq!(pixels, authorized);
        let (pixels, remainder) = pixels.as_chunks::<4>();
        assert!(remainder.is_empty());
        assert!(pixels.contains(&[0, 255, 0, 255]));
        for color in [
            [255, 0, 0, 255],
            [255, 0, 255, 255],
            [0, 255, 255, 255],
            [255, 255, 0, 255],
            [255, 128, 0, 255],
        ] {
            assert!(!pixels.contains(&color), "leaked {color:?}");
        }
    }

    #[test]
    fn captures_a_committed_window_before_any_presentation() {
        use octara_inspect::HeadlessDriver;
        use octoii_client::rpc::{MountedBlock, WindowCommand};
        use octoii_ui::chrome::{WindowMount, display_command};

        let display = WindowMount::default();
        let mut driver = HeadlessDriver::default();
        let window = driver.launch(octoii_ui::app(display.clone())).unwrap()[0];
        let artifact: MountedBlock = serde_json::from_value(serde_json::json!({
            "pane": {
                "block": {"session_id": vec![1;16], "id": vec![2;16]},
                "kind": {"artifact": "report"},
                "recorded": null,
                "owner": {"proc_id": vec![2;16], "instance_gen": 8},
                "source_cursor": {"volume": vec![1;16], "epoch": 1, "seq": 1, "key_epoch": 0, "head_hash": vec![1;32]},
            },
            "title": "Process report",
            "text": "Report from the committed Stage",
        })).unwrap();
        let pane = artifact.pane.clone();
        let (_, focus) = display_command(
            &display,
            driver.app_mut(),
            window,
            WindowCommand::Open {
                block: artifact,
                place: octoii_client::rpc::BlockPlacement::Replace,
                focus: false,
                scope: None,
            },
        )
        .unwrap();
        assert!(!focus);
        let frame = freeze(&display, driver.app_mut(), window, None, &[pane])
            .unwrap()
            .unwrap();
        let WindowReply::Capture {
            width, height, png, ..
        } = frame.render().unwrap()
        else {
            panic!("missing PNG capture")
        };
        assert!(width > 0 && height > 0);
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    }
}
