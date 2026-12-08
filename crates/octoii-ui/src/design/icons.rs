//! Minimal thin-stroke geometric glyphs, gradient Settings badges, and crisp layout icons.

use octara::{model::paint::IconShape, prelude::*};
pub use octara_kit::icons::PhosphorIcon;
use octara_kit::icons::{self, IconWeight};

use super::{
    appearance::ToolbarLayout,
    theme::{BADGE_COLORS, BADGE_FOREGROUND},
    tokens::{BADGE_RADIUS, CHROME_CURSOR, SPACE_2, SPACE_12},
};

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum IconState {
    #[default]
    Idle,
    Active,
}

impl IconState {
    pub const fn weight(self) -> IconWeight {
        let _ = self;
        IconWeight::Regular
    }

    const fn stroke_width(self) -> f32 {
        match self {
            Self::Idle => 1.35,
            Self::Active => 1.65,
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

fn stroke_style(width: f32) -> PathStyle {
    PathStyle::Stroke(Stroke::new(width).cap(LineCap::Round).join(LineJoin::Round))
}

fn stroke_icon<const N: usize>(name: &'static str, width: f32, paths: [Path; N]) -> Icon {
    let style = stroke_style(width);
    Icon::new(
        name,
        Rect::new(0., 0., 18., 18.),
        paths.map(|path| IconShape {
            path,
            style: style.clone(),
        }),
    )
}

/// Crisp Apple-proportioned `PathStyle::Stroke` overrides for core chrome,
/// toolbar, sidebar, and pane actions (replacing pre-baked chunky fill paths).
pub(crate) fn resolve_icon(glyph: PhosphorIcon, state: IconState) -> Icon {
    let w = state.stroke_width();
    if glyph == icons::SIDEBAR_SIMPLE {
        return stroke_icon(
            "octoii-sidebar-left",
            w,
            [
                Path::rounded_rect(Rect::new(2.0, 3.25, 14.0, 11.5), 2.4),
                Path::new()
                    .move_to(Point::new(6.6, 3.25))
                    .line_to(Point::new(6.6, 14.75)),
            ],
        );
    }
    if glyph == icons::PLUS {
        return stroke_icon(
            "octoii-plus",
            w,
            [
                Path::new()
                    .move_to(Point::new(9.0, 3.75))
                    .line_to(Point::new(9.0, 14.25)),
                Path::new()
                    .move_to(Point::new(3.75, 9.0))
                    .line_to(Point::new(14.25, 9.0)),
            ],
        );
    }
    if glyph == icons::X {
        return stroke_icon(
            "octoii-close",
            w,
            [
                Path::new()
                    .move_to(Point::new(4.75, 4.75))
                    .line_to(Point::new(13.25, 13.25)),
                Path::new()
                    .move_to(Point::new(13.25, 4.75))
                    .line_to(Point::new(4.75, 13.25)),
            ],
        );
    }
    if glyph == icons::COLUMNS_PLUS_RIGHT {
        return stroke_icon(
            "octoii-split-right",
            w,
            [
                Path::rounded_rect(Rect::new(2.25, 3.5, 13.5, 11.0), 2.2),
                Path::new()
                    .move_to(Point::new(9.0, 3.5))
                    .line_to(Point::new(9.0, 14.5)),
            ],
        );
    }
    if glyph == icons::ROWS_PLUS_BOTTOM {
        return stroke_icon(
            "octoii-split-down",
            w,
            [
                Path::rounded_rect(Rect::new(2.25, 3.5, 13.5, 11.0), 2.2),
                Path::new()
                    .move_to(Point::new(2.25, 9.0))
                    .line_to(Point::new(15.75, 9.0)),
            ],
        );
    }
    if glyph == icons::ARROW_SQUARE_OUT {
        return stroke_icon(
            "octoii-pop-out",
            w,
            [
                Path::rounded_rect(Rect::new(2.75, 5.25, 9.5, 9.5), 2.0),
                Path::new()
                    .move_to(Point::new(6.25, 5.25))
                    .line_to(Point::new(6.25, 4.75))
                    .cubic_bezier_to(
                        Point::new(8.25, 2.75),
                        Point::new(6.25, 3.65),
                        Point::new(7.15, 2.75),
                    )
                    .line_to(Point::new(13.25, 2.75))
                    .cubic_bezier_to(
                        Point::new(15.25, 4.75),
                        Point::new(14.35, 2.75),
                        Point::new(15.25, 3.65),
                    )
                    .line_to(Point::new(15.25, 9.75))
                    .cubic_bezier_to(
                        Point::new(13.25, 11.75),
                        Point::new(15.25, 10.85),
                        Point::new(14.35, 11.75),
                    )
                    .line_to(Point::new(12.25, 11.75)),
            ],
        );
    }
    if glyph == icons::ARROWS_OUT_SIMPLE || glyph == icons::CORNERS_OUT {
        return stroke_icon(
            "octoii-expand",
            w,
            [
                Path::new()
                    .move_to(Point::new(10.5, 3.5))
                    .line_to(Point::new(14.5, 3.5))
                    .line_to(Point::new(14.5, 7.5)),
                Path::new()
                    .move_to(Point::new(14.5, 3.5))
                    .line_to(Point::new(10.0, 8.0)),
                Path::new()
                    .move_to(Point::new(7.5, 14.5))
                    .line_to(Point::new(3.5, 14.5))
                    .line_to(Point::new(3.5, 10.5)),
                Path::new()
                    .move_to(Point::new(3.5, 14.5))
                    .line_to(Point::new(8.0, 10.0)),
            ],
        );
    }
    if glyph == icons::CORNERS_IN {
        return stroke_icon(
            "octoii-collapse",
            w,
            [
                Path::new()
                    .move_to(Point::new(14.0, 8.0))
                    .line_to(Point::new(10.0, 8.0))
                    .line_to(Point::new(10.0, 4.0)),
                Path::new()
                    .move_to(Point::new(10.0, 8.0))
                    .line_to(Point::new(14.5, 3.5)),
                Path::new()
                    .move_to(Point::new(4.0, 10.0))
                    .line_to(Point::new(8.0, 10.0))
                    .line_to(Point::new(8.0, 14.0)),
                Path::new()
                    .move_to(Point::new(8.0, 10.0))
                    .line_to(Point::new(3.5, 14.5)),
            ],
        );
    }
    if glyph == icons::TERMINAL {
        return stroke_icon(
            "octoii-terminal",
            w,
            [
                Path::new()
                    .move_to(Point::new(3.5, 5.25))
                    .line_to(Point::new(7.5, 9.0))
                    .line_to(Point::new(3.5, 12.75)),
                Path::new()
                    .move_to(Point::new(9.25, 12.75))
                    .line_to(Point::new(14.75, 12.75)),
            ],
        );
    }
    if glyph == icons::CHAT_DOTS {
        return stroke_icon(
            "octoii-agent",
            w,
            [Path::new()
                .move_to(Point::new(5.0, 3.25))
                .line_to(Point::new(13.0, 3.25))
                .cubic_bezier_to(
                    Point::new(15.5, 5.75),
                    Point::new(14.5, 3.25),
                    Point::new(15.5, 4.25),
                )
                .line_to(Point::new(15.5, 10.75))
                .cubic_bezier_to(
                    Point::new(13.0, 13.25),
                    Point::new(15.5, 12.25),
                    Point::new(14.5, 13.25),
                )
                .line_to(Point::new(7.4, 13.25))
                .line_to(Point::new(4.0, 15.25))
                .line_to(Point::new(4.0, 13.25))
                .cubic_bezier_to(
                    Point::new(2.5, 10.75),
                    Point::new(3.0, 13.0),
                    Point::new(2.5, 12.0),
                )
                .line_to(Point::new(2.5, 5.75))
                .cubic_bezier_to(
                    Point::new(5.0, 3.25),
                    Point::new(2.5, 4.25),
                    Point::new(3.5, 3.25),
                )
                .close()],
        );
    }
    if glyph == icons::FILE_TEXT || glyph == icons::FILE_CODE {
        return stroke_icon(
            "octoii-document",
            w,
            [
                Path::rounded_rect(Rect::new(3.75, 2.25, 10.5, 13.5), 2.0),
                Path::new()
                    .move_to(Point::new(6.5, 6.75))
                    .line_to(Point::new(11.5, 6.75)),
                Path::new()
                    .move_to(Point::new(6.5, 9.75))
                    .line_to(Point::new(11.5, 9.75)),
                Path::new()
                    .move_to(Point::new(6.5, 12.5))
                    .line_to(Point::new(9.5, 12.5)),
            ],
        );
    }
    if glyph == icons::BROWSER {
        return stroke_icon(
            "octoii-browser",
            w,
            [
                Path::rounded_rect(Rect::new(2.25, 3.25, 13.5, 11.5), 2.2),
                Path::new()
                    .move_to(Point::new(2.25, 6.75))
                    .line_to(Point::new(15.75, 6.75)),
            ],
        );
    }
    if glyph == icons::FUNNEL_SIMPLE {
        return stroke_icon(
            "octoii-filter",
            w,
            [
                Path::new()
                    .move_to(Point::new(3.25, 5.5))
                    .line_to(Point::new(14.75, 5.5)),
                Path::new()
                    .move_to(Point::new(5.25, 9.0))
                    .line_to(Point::new(12.75, 9.0)),
                Path::new()
                    .move_to(Point::new(7.5, 12.5))
                    .line_to(Point::new(10.5, 12.5)),
            ],
        );
    }
    if glyph == icons::CARET_LEFT {
        return stroke_icon(
            "octoii-caret-left",
            w,
            [Path::new()
                .move_to(Point::new(11.25, 4.25))
                .line_to(Point::new(6.5, 9.0))
                .line_to(Point::new(11.25, 13.75))],
        );
    }
    if glyph == icons::CARET_RIGHT {
        return stroke_icon(
            "octoii-caret-right",
            w,
            [Path::new()
                .move_to(Point::new(6.75, 4.25))
                .line_to(Point::new(11.5, 9.0))
                .line_to(Point::new(6.75, 13.75))],
        );
    }
    if glyph == icons::CARET_DOWN {
        return stroke_icon(
            "octoii-caret-down",
            w,
            [Path::new()
                .move_to(Point::new(4.5, 6.75))
                .line_to(Point::new(9.0, 11.25))
                .line_to(Point::new(13.5, 6.75))],
        );
    }
    if glyph == icons::CARET_UP {
        return stroke_icon(
            "octoii-caret-up",
            w,
            [Path::new()
                .move_to(Point::new(4.5, 11.25))
                .line_to(Point::new(9.0, 6.75))
                .line_to(Point::new(13.5, 11.25))],
        );
    }
    if glyph == icons::EYE {
        return stroke_icon(
            "octoii-eye",
            w,
            [
                Path::new()
                    .move_to(Point::new(2.0, 9.0))
                    .cubic_bezier_to(
                        Point::new(16.0, 9.0),
                        Point::new(4.6, 4.4),
                        Point::new(13.4, 4.4),
                    )
                    .cubic_bezier_to(
                        Point::new(2.0, 9.0),
                        Point::new(13.4, 13.6),
                        Point::new(4.6, 13.6),
                    )
                    .close(),
                Path::circle(Point::new(9.0, 9.0), 2.15),
            ],
        );
    }
    glyph.weight(state.weight())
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
    octara::icon(resolve_icon(glyph, state))
        .test_id(id.to_owned())
        .size(size - size % 2)
        .fixed()
        .decorative()
        .select_none()
}

#[ui]
pub fn badge(id: &str, glyph: PhosphorIcon, tone: BadgeTone) -> El {
    badge_with_color(id, glyph, tone.color())
}

#[ui]
pub(crate) fn badge_with_color(id: &str, glyph: PhosphorIcon, color: Color) -> El {
    hstack()
        .test_id(id.to_owned())
        .size(22)
        .fixed()
        .align(Align::Center)
        .distribute(Distribute::Center)
        .shape(Shape::Rounded(BADGE_RADIUS.into()))
        .background(badge_gradient(color))
        .border(hairline())
        .border_color(Color::WHITE.with_alpha(0.22))
        .foreground(BADGE_FOREGROUND)
        .cursor(CHROME_CURSOR)
        .decorative()
        .select_none()
        .child(icon(
            &format!("{id}-glyph"),
            glyph,
            IconState::Idle,
            SPACE_12,
        ))
}
