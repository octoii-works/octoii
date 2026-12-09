//! Platform-calibrated spatial metrics and 4-tier concentric geometry constants.

use octara::{model::surface::host::capabilities::HostSurfaceKind, prelude::*};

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

/// Spatial & touch-target metrics for the active host surface (`macOS`, `iOS`, `Headless`, etc.).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct SurfaceMetrics {
    pub surface: HostSurfaceKind,
    pub sidebar_width: f32,
    pub sidebar_top_height: f32,
    pub sidebar_top_inset: f32,
    pub sidebar_bottom_height: f32,
    pub sidebar_bottom_inset: f32,
    pub sidebar_horizontal_pad: f32,
    pub stage_edge_inset: f32,
    pub pane_radius: f32,
    pub pane_header_height: f32,
    pub pane_title_size: f32,
    pub pane_icon_size: f32,
    pub pane_micro_box: f32,
    pub pane_micro_icon: f32,
    pub pane_micro_radius: f32,
    pub pane_micro_gap: f32,
}

impl SurfaceMetrics {
    pub fn for_surface(surface: HostSurfaceKind) -> Self {
        if surface == HostSurfaceKind::Ios {
            Self {
                surface,
                sidebar_width: 256.0,
                sidebar_top_height: 48.0,
                sidebar_top_inset: 10.0,
                sidebar_bottom_height: 42.0,
                sidebar_bottom_inset: 10.0,
                sidebar_horizontal_pad: 12.0,
                stage_edge_inset: 10.0,
                pane_radius: 14.0,
                pane_header_height: 38.0,
                pane_title_size: 13.5,
                pane_icon_size: 15.0,
                pane_micro_box: 26.0,
                pane_micro_icon: 13.0,
                pane_micro_radius: 8.0,
                pane_micro_gap: 4.0,
            }
        } else {
            Self {
                surface,
                sidebar_width: 252.0,
                sidebar_top_height: 40.0,
                sidebar_top_inset: 0.0,
                sidebar_bottom_height: 38.0,
                sidebar_bottom_inset: 6.0,
                sidebar_horizontal_pad: 10.0,
                stage_edge_inset: 8.0,
                pane_radius: Radius::PANE,
                pane_header_height: 34.0,
                pane_title_size: 12.5,
                pane_icon_size: 13.0,
                pane_micro_box: 22.0,
                pane_micro_icon: 12.0,
                pane_micro_radius: 5.0,
                pane_micro_gap: 2.0,
            }
        }
    }

    pub fn from_build(build: &mut BuildCx<'_>) -> Self {
        let caps = build.env().host_capabilities;
        let surface = build.read(|read| read.get(caps).surface);
        Self::for_surface(surface)
    }

    pub fn is_ios(self) -> bool {
        self.surface == HostSurfaceKind::Ios
    }
}
