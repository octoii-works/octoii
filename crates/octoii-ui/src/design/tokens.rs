//! Shared geometry, depth and pointer grammar.

use octara::prelude::{
    CursorStyle, Elevation, OverscrollBehavior, ScrollAnchorPolicy, ScrollAxes, ScrollChaining,
    ScrollPolicy,
};

pub const CLAMPED_SCROLL_Y: ScrollPolicy = ScrollPolicy {
    axes: ScrollAxes::Y,
    overscroll: OverscrollBehavior::Clamp,
    chaining: ScrollChaining::Parent,
    anchor: ScrollAnchorPolicy::None,
    snap: None,
    smooth_wheel: true,
};

pub const CLAMPED_SCROLL_X: ScrollPolicy = ScrollPolicy {
    axes: ScrollAxes::X,
    overscroll: OverscrollBehavior::Clamp,
    chaining: ScrollChaining::Parent,
    anchor: ScrollAnchorPolicy::None,
    snap: None,
    smooth_wheel: true,
};

pub const SPACE_2: i32 = 2;
pub const SPACE_4: i32 = 4;
pub const SPACE_6: i32 = 6;
pub const SPACE_8: i32 = 8;
pub const SPACE_12: i32 = 12;
pub const SPACE_16: i32 = 16;
pub const SPACE_20: i32 = 20;
pub const SPACE_24: i32 = 24;
pub const PANE_GAP: i32 = SPACE_8;
pub const COMPACT_PANE_GAP: i32 = SPACE_6;
pub const PANE_RADIUS: i32 = SPACE_16;
pub const CARD_RADIUS: i32 = PANE_RADIUS;
pub const COMPOSER_RADIUS: i32 = PANE_RADIUS;
pub const BADGE_RADIUS: i32 = SPACE_6;
pub const ICON_GLYPH: i32 = 14;
pub const ICON_SLOT: i32 = SPACE_20;
pub const ICON_CONTROL: i32 = SPACE_24;
pub const STATUS_DOT: i32 = SPACE_6;
pub const PANE_HEADER: i32 = 32;
pub const COMPACT_PANE_HEADER: i32 = 28;
pub const TOOLBAR_HEIGHT: i32 = 42;
pub const UTILITY_HEIGHT: i32 = 36;
pub const GROUPED_ROW_HEIGHT: i32 = 48;
pub const MOBILE_CONTROL_HEIGHT: i32 = 44;
pub const SIDEBAR_WIDTH: i32 = 228;
pub const SIDEBAR_MIN_WIDTH: u16 = 160;
pub const SIDEBAR_MAX_WIDTH: u16 = 280;
pub const SETTINGS_SIDEBAR_WIDTH: i32 = SIDEBAR_WIDTH;
pub const PEEK_WIDTH: i32 = 640;
pub const PEEK_INSET: i32 = SPACE_8;
pub const READING_WIDTH: i32 = 720;

pub const Z0: Elevation = Elevation::Subtle;
pub const Z1: Elevation = Elevation::Flat;
pub const Z2: Elevation = Elevation::Floating;

pub const CHROME_CURSOR: CursorStyle = CursorStyle::Arrow;
pub const TEXT_CURSOR: CursorStyle = CursorStyle::IBeam;
pub const LINK_CURSOR: CursorStyle = CursorStyle::PointingHand;
pub const COLUMN_RESIZE_CURSOR: CursorStyle = CursorStyle::ResizeColumn;
pub const ROW_RESIZE_CURSOR: CursorStyle = CursorStyle::ResizeRow;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn design_geometry_uses_the_even_grid() {
        let geometry = [
            SPACE_2,
            SPACE_4,
            SPACE_6,
            SPACE_8,
            SPACE_12,
            SPACE_16,
            SPACE_20,
            SPACE_24,
            PANE_GAP,
            COMPACT_PANE_GAP,
            PANE_RADIUS,
            CARD_RADIUS,
            COMPOSER_RADIUS,
            BADGE_RADIUS,
            ICON_GLYPH,
            ICON_SLOT,
            ICON_CONTROL,
            STATUS_DOT,
            PANE_HEADER,
            COMPACT_PANE_HEADER,
            TOOLBAR_HEIGHT,
            UTILITY_HEIGHT,
            GROUPED_ROW_HEIGHT,
            MOBILE_CONTROL_HEIGHT,
            SIDEBAR_WIDTH,
            SETTINGS_SIDEBAR_WIDTH,
            PEEK_WIDTH,
            PEEK_INSET,
            READING_WIDTH,
        ];
        assert!(geometry.iter().all(|size| *size > 0 && size % 2 == 0));
    }
}
