//! Shared Liquid Glass styling and quiet chrome button primitives.

use octara::prelude::*;
use octara_ui::icon_button;

use super::{metrics::SurfaceMetrics, theme::tokens};

/// Shared Liquid Glass surface context passed to floating glass controls.
#[derive(Clone, Copy)]
pub(crate) struct GlassSurface {
    pub vibrant: ReadSignal<bool>,
    pub group: GlassEffectContainer,
}

impl GlassSurface {
    pub fn new(vibrant: ReadSignal<bool>, group_id: u64) -> Self {
        Self {
            vibrant,
            group: GlassEffectContainer::new(group_id),
        }
    }

    pub fn apply(self, read: &mut ReadCx<'_>, style: StylePatch) -> StylePatch {
        apply_glass(style, read.get(self.vibrant), self.group)
    }
}

/// Applies native Apple Liquid Glass (`SurfaceMaterial::Glass`) when vibrant materials are
/// supported, falling back cleanly to GPU `Material::GlassRegular` + floating elevation shadow.
pub(crate) fn apply_glass(
    style: StylePatch,
    vibrant: bool,
    group: GlassEffectContainer,
) -> StylePatch {
    if vibrant {
        style
            .background(tokens::GLASS)
            .border(0.5)
            .border_color(tokens::GLASS_RIM)
            .surface_material(group.material(GlassStyle::Regular, None, true))
    } else {
        style
            .material(Material::GlassRegular)
            .shadow(Elevation::Floating)
    }
}

/// Circular Liquid Glass icon button used in Compact headers and bottom docks.
pub(crate) fn glass_circle_button(
    glyph: Icon,
    label: &'static str,
    test_id: &'static str,
    diameter: f32,
    icon_size: f32,
    glass: GlassSurface,
    on_tap: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    hstack()
        .test_id(test_id)
        .semantic_role(SemanticRole::Button)
        .label(label)
        .width(diameter)
        .height(diameter)
        .corner_radius(diameter * 0.5)
        .style_with(move |read, style| glass.apply(read, style))
        .align(Align::Center)
        .distribute(Distribute::Center)
        .cursor(CursorStyle::PointingHand)
        .on_tap(on_tap)
        .child(
            icon(glyph)
                .size(icon_size)
                .foreground(ColorToken::Label)
                .decorative(),
        )
}

/// Quiet toolbar icon button using `octara_ui::icon_button` with Focus Blue selected state.
pub(crate) fn chrome_icon_button(
    glyph: Icon,
    label: &'static str,
    test_id: &'static str,
    selected: impl Fn(&mut ReadCx<'_>) -> bool + Copy + 'static,
    on_tap: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    icon_button(glyph)
        .tooltip(label)
        .label(label)
        .test_id(test_id)
        .on_tap(on_tap)
        .build()
        .selected(selected)
        .for_state(octara::State::SELECTED, |p| {
            p.background(ColorToken::AccentSubtle)
                .foreground(ColorToken::Accent)
        })
}

/// Subtle monochrome micro-action button inside pane headers (sized from `SurfaceMetrics`).
pub(crate) fn pane_micro_button(
    glyph: Icon,
    label: &'static str,
    test_id: String,
    metrics: SurfaceMetrics,
    on_tap: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    hstack()
        .test_id(test_id)
        .semantic_role(SemanticRole::Button)
        .label(label)
        .width(metrics.pane_micro_box)
        .height(metrics.pane_micro_box)
        .corner_radius(metrics.pane_micro_radius)
        .align(Align::Center)
        .distribute(Distribute::Center)
        .cursor(CursorStyle::PointingHand)
        .for_state(octara::State::HOVER, |p| {
            p.background(ColorToken::FillHover)
        })
        .on_tap(on_tap)
        .child(
            icon(glyph)
                .size(metrics.pane_micro_icon)
                .foreground(ColorToken::LabelTertiary)
                .decorative(),
        )
}
