//! Shared Liquid Glass styling and quiet chrome button primitives.

use octara::prelude::*;
use octara_ui::icon_button;

use super::{
    metrics::{DesktopMetrics, Radius},
    theme::tokens,
};

/// Floating Instrument container: zero hard borders, concentric `STAGE` radius,
/// elevated surface tone, and silky multi-layer ambient shadow.
pub(crate) fn island() -> El {
    vstack()
        .fill_width()
        .corner_radius(Radius::STAGE)
        .background(tokens::CARD)
        .border(0.5)
        .border_color(tokens::PANE_BORDER)
        .shadow(Elevation::Floating)
}

/// Hairline horizontal divider separating integrated sections inside a single `island()`.
pub(crate) fn island_divider() -> El {
    hstack()
        .fill_width()
        .height(0.5)
        .background(ColorToken::Separator)
        .decorative()
}

/// Pure-paper borderless disclosure / navigation row (`RunFold`, `Plan`, `Subagent` rows).
/// Completely transparent at rest; reveals a gentle hover wash with zero box clutter.
pub(crate) fn whisper_row(test_id: impl Into<String>, label: impl Into<String>) -> El {
    hstack()
        .test_id(test_id.into())
        .semantic_role(SemanticRole::Button)
        .label(label.into())
        .fill_width()
        .min_height(32.0)
        .padding(Edges::from([
            Some(Length::Px(5.0)),
            Some(Length::Px(8.0)),
            Some(Length::Px(5.0)),
            Some(Length::Px(0.0)),
        ]))
        .spacing(8.0)
        .align(Align::Center)
        .corner_radius(Radius::CONTROL)
        .cursor(CursorStyle::PointingHand)
        .for_state(octara::State::HOVER, |p| {
            p.background(ColorToken::FillHover)
        })
}

/// Sole restrained status indicator dot (`6pt` circle) replacing noisy colored borders.
pub(crate) fn signal_dot(color: ColorToken) -> El {
    hstack()
        .width(6.0)
        .height(6.0)
        .corner_radius(3.0)
        .shrink(0.0)
        .background(color)
        .decorative()
}

/// Quiet high-contrast monochrome Instrument button for primary / secondary actions
/// (e.g. Approve / Deny / Reply / Submit) with zero garish blue block fills.
pub(crate) enum ActionTone {
    Primary,
    Secondary,
    Ghost,
}

pub(crate) fn instrument_button(
    title: impl Into<String>,
    test_id: &'static str,
    tone: ActionTone,
    disabled: ReadSignal<bool>,
    on_tap: impl Fn(&mut WriteCx<'_>) + 'static,
) -> El {
    let title_str = title.into();
    let (bg, hover_bg, fg): (ColorValue, _, _) = match tone {
        ActionTone::Ghost => (
            Color::TRANSPARENT.into(),
            ColorToken::FillHover,
            ColorToken::LabelSecondary,
        ),
        ActionTone::Primary => (tokens::CTA_BG.into(), tokens::CTA_BG, tokens::CTA_FG),
        ActionTone::Secondary => (
            ColorToken::Fill.into(),
            ColorToken::FillHover,
            ColorToken::Label,
        ),
    };
    hstack()
        .test_id(test_id)
        .semantic_role(SemanticRole::Button)
        .label(title_str.clone())
        .disabled(disabled)
        .height(30.0)
        .padding(Edges::horizontal(14.0))
        .corner_radius(Radius::CONTROL)
        .align(Align::Center)
        .distribute(Distribute::Center)
        .background(bg)
        .cursor(CursorStyle::PointingHand)
        .for_state(octara::State::HOVER, move |p| p.background(hover_bg))
        .on_tap(on_tap)
        .child(
            text(title_str)
                .font(Font::Caption)
                .font_size(12.5)
                .font_weight(600)
                .foreground(fg),
        )
}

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

/// Subtle monochrome micro-action button inside pane headers (sized from `DesktopMetrics`).
pub(crate) fn pane_micro_button(
    glyph: Icon,
    label: &'static str,
    test_id: String,
    metrics: DesktopMetrics,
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
