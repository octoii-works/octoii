//! Platform-calibrated spatial metrics and 4-tier concentric geometry constants.

use octara::model::scene::geometry::SurfaceViewport;

/// Concentric 4-tier corner radius scale enforced across Paper & Instrument surfaces.
pub(crate) struct Radius;

impl Radius {
    /// Floating bottom islands, modals, and sheets.
    pub const STAGE: f32 = 16.0;
    /// Split workspace panes.
    pub const PANE: f32 = 12.0;
    /// Embedded paper surfaces (user bubbles, code/diff blocks, nested detail drawers).
    pub const SURFACE: f32 = 12.0;
    /// Buttons, whisper hover targets, and selected pills.
    pub const CONTROL: f32 = 8.0;
}

/// Insets derived from the real surface. The keyboard and bottom safe area overlap.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct SafeInsets {
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
    pub left: f32,
    pub keyboard: f32,
}

impl SafeInsets {
    pub fn from_viewport(vp: &SurfaceViewport) -> Self {
        let safe = vp.safe_bounds();
        Self {
            top: safe.y.max(0.0),
            right: (vp.size.width - safe.right()).max(0.0),
            bottom: (vp.size.height - safe.bottom()).max(0.0),
            left: safe.x.max(0.0),
            keyboard: vp.keyboard_inset.max(0.0),
        }
    }

    pub fn bottom_clearance(self) -> f32 {
        self.bottom.max(self.keyboard)
    }
}

pub(crate) struct MobileMetrics;

impl MobileMetrics {
    pub const HEADER_HEIGHT: f32 = 42.0;

    pub fn stage_vertical(insets: SafeInsets) -> f32 {
        insets.top.max(14.0)
    }

    pub fn island_bottom(insets: SafeInsets) -> f32 {
        (insets.bottom_clearance() - Self::stage_vertical(insets)).max(14.0)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct DesktopMetrics {
    pub sidebar_width: f32,
    pub sidebar_top_height: f32,
    pub sidebar_bottom_height: f32,
    pub sidebar_bottom_inset: f32,
    pub sidebar_horizontal_pad: f32,
    pub stage_edge_inset: f32,
    pub pane_radius: f32,
    pub pane_header_height: f32,
    pub pane_title_size: f32,
    pub pane_micro_box: f32,
    pub pane_micro_icon: f32,
    pub pane_micro_radius: f32,
    pub pane_micro_gap: f32,
}

impl DesktopMetrics {
    pub const DEFAULT: Self = Self {
        sidebar_width: 252.0,
        sidebar_top_height: 42.0,
        sidebar_bottom_height: 38.0,
        sidebar_bottom_inset: 6.0,
        sidebar_horizontal_pad: 10.0,
        stage_edge_inset: 8.0,
        pane_radius: Radius::PANE,
        pane_header_height: 34.0,
        pane_title_size: 12.5,
        pane_micro_box: 22.0,
        pane_micro_icon: 12.0,
        pane_micro_radius: 5.0,
        pane_micro_gap: 2.0,
    };
}

#[cfg(test)]
mod tests {
    use super::*;
    use octara::prelude::*;

    #[test]
    fn safe_area_and_keyboard_use_one_bottom_clearance() {
        let mut phone = SurfaceViewport::new(Size::new(440.0, 956.0), 3.0);
        phone.safe_area = Some(Rect::new(0.0, 62.0, 440.0, 860.0));
        let safe = SafeInsets::from_viewport(&phone);
        assert_eq!(safe.top, 62.0);
        assert_eq!(safe.bottom_clearance(), 34.0);
        phone.keyboard_inset = 310.0;
        assert_eq!(SafeInsets::from_viewport(&phone).bottom_clearance(), 310.0);
    }

    #[test]
    fn wide_stage_uses_equal_outer_margins_and_keeps_clearance_inside() {
        let mut duo = SurfaceViewport::new(Size::new(951.0, 669.0), 3.0);
        duo.safe_area = Some(Rect::new(0.0, 0.0, 899.0, 635.0));
        let safe = SafeInsets::from_viewport(&duo);
        let edge = MobileMetrics::stage_vertical(safe);
        assert_eq!(edge, 14.0);
        assert_eq!(safe.right.max(edge), 52.0);
        assert_eq!(edge + MobileMetrics::island_bottom(safe), 34.0);
        let desktop = DesktopMetrics::DEFAULT;
        assert_eq!(
            desktop.stage_edge_inset + desktop.pane_header_height,
            desktop.sidebar_top_height
        );
    }
}
