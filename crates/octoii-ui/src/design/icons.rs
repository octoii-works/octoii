//! Phosphor glyphs, gradient Settings badges, and crisp custom layout glyphs.

use octara::{model::paint::IconShape, prelude::*};
use octara_kit::icons::IconWeight;
pub use octara_kit::icons::PhosphorIcon;

use super::{
    appearance::ToolbarLayout,
    theme::{BADGE_COLORS, BADGE_FOREGROUND},
    tokens::{BADGE_RADIUS, CHROME_CURSOR, ICON_SLOT, SPACE_2, SPACE_12},
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum IconState {
    #[default]
    Idle,
    Active,
}

impl IconState {
    pub const fn weight(self) -> IconWeight {
        match self {
            Self::Idle => IconWeight::Regular,
            Self::Active => IconWeight::Fill,
        }
    }
}

#[repr(usize)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BadgeTone {
    Neutral,
    Violet,
    Indigo,
    Graphite,
    Blue,
    Green,
    Orange,
    Red,
}

impl BadgeTone {
    pub const fn token(self) -> ColorToken {
        BADGE_COLORS[self as usize].0
    }

    pub const fn color(self) -> Color {
        BADGE_COLORS[self as usize].1
    }
}

/// Subtle Apple HIG vertical sheen gradient for colored Settings badge tiles.
pub(crate) fn badge_gradient(color: Color) -> Fill {
    linear_gradient(
        180.0,
        linear_color_stop(color.lerp_rect(Color::WHITE, 0.16), 0.0),
        linear_color_stop(color.lerp_rect(Color::BLACK, 0.12), 1.0),
    )
    .in_space(GradientSpace::Oklch)
}

/// Miniature macOS window-edge vector glyph for the four toolbar layouts.
pub(crate) fn toolbar_layout_icon(layout: ToolbarLayout) -> Icon {
    let frame = Path::rounded_rect(Rect::new(1.5, 3.0, 15.0, 12.0), 2.4);
    let bar = match layout {
        ToolbarLayout::Above => Path::rounded_rect(Rect::new(3.2, 4.7, 11.6, 2.8), 1.0),
        ToolbarLayout::Below => Path::rounded_rect(Rect::new(3.2, 10.5, 11.6, 2.8), 1.0),
        ToolbarLayout::Left => Path::rounded_rect(Rect::new(3.2, 4.7, 3.6, 8.6), 1.0),
        ToolbarLayout::Right => Path::rounded_rect(Rect::new(11.2, 4.7, 3.6, 8.6), 1.0),
    };
    let name = match layout {
        ToolbarLayout::Above => "toolbar-edge-above",
        ToolbarLayout::Left => "toolbar-edge-left",
        ToolbarLayout::Right => "toolbar-edge-right",
        ToolbarLayout::Below => "toolbar-edge-below",
    };
    Icon::new(
        name,
        Rect::new(0., 0., 18., 18.),
        [
            IconShape {
                path: frame,
                style: PathStyle::Stroke(Stroke::new(1.15)),
            },
            IconShape {
                path: bar,
                style: PathStyle::Fill(FillRule::NonZero),
            },
        ],
    )
}

#[ui]
pub fn icon(id: &str, glyph: PhosphorIcon, state: IconState, size: i32) -> El {
    let size = size.max(SPACE_2);
    octara::icon(glyph.weight(state.weight()))
        .test_id(id.to_owned())
        .size(size - size % 2)
        .fixed()
        .decorative()
        .select_none()
}

#[ui]
pub fn badge(id: &str, glyph: PhosphorIcon, tone: BadgeTone) -> El {
    hstack()
        .test_id(id.to_owned())
        .size(ICON_SLOT)
        .fixed()
        .align(Align::Center)
        .distribute(Distribute::Center)
        .shape(Shape::Rounded(BADGE_RADIUS.into()))
        .background(badge_gradient(tone.color()))
        .foreground(BADGE_FOREGROUND)
        .cursor(CHROME_CURSOR)
        .decorative()
        .select_none()
        .child(icon(
            &format!("{id}-glyph"),
            glyph,
            IconState::Active,
            SPACE_12,
        ))
}
