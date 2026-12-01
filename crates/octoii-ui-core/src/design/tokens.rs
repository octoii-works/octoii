//! Structural layout constants and re-exported theme tokens.

pub use crate::theme::READING_WIDTH;

/// Inter-pane and outer shell breathing gap in Comfortable density.
pub const PANE_GAP: f32 = 6.0;
/// Inter-pane and outer shell breathing gap in Compact density.
pub const PANE_GAP_COMPACT: f32 = 4.0;

/// Docked left sidebar width on frosted L0 `Background`.
pub const SIDEBAR_WIDTH: f32 = 244.0;
/// Shared vertical plumb line for sidebar headers and pill rows (`mx: 8 + px: 8`).
pub const SIDEBAR_INSET: f32 = 16.0;
/// Left/right outer margin on `PillRow` so selection expands outward without shifting text.
pub const PILL_ROW_MARGIN_X: f32 = 8.0;
/// Inner horizontal padding on `PillRow` (`PILL_ROW_MARGIN_X + PILL_ROW_PADDING_X == SIDEBAR_INSET`).
pub const PILL_ROW_PADDING_X: f32 = 8.0;
/// Top row height in the left sidebar aligned with macOS traffic lights.
pub const SIDEBAR_TOP_HEIGHT: f32 = 38.0;
/// Bottom floating strip height in the left sidebar.
pub const SIDEBAR_BOTTOM_HEIGHT: f32 = 40.0;

/// Frameless top header height inside `Thread` and standard panes.
pub const HEADER_HEIGHT: f32 = 40.0;
/// Hover-reveal header height inside tool panes (`Changes`, `Files`, `Terminal`, `Browser`, `Artifact`).
pub const TOOL_HEADER_HEIGHT: f32 = 36.0;
/// Minimum height for the pure single-row composer.
pub const COMPOSER_MIN_HEIGHT: f32 = 38.0;
/// Pure-text mono statusline height below the composer.
pub const STATUSLINE_HEIGHT: f32 = 22.0;
/// Fixed reserved height for hover-only message actions (zero layout shift).
pub const HOVER_ACTION_HEIGHT: f32 = 22.0;

/// Left navigation column width in Settings.
pub const SETTINGS_NAV_WIDTH: f32 = 208.0;

// Legacy dimension constants retained temporarily until Step 2 migrates remaining callers.
pub const SUB_TOOLBAR_HEIGHT: f32 = 28.0;
pub const CONTROL_SM: f32 = 28.0;
pub const NAV_ROW_HEIGHT: f32 = 32.0;
pub const THREAD_ROW_HEIGHT: f32 = 32.0;
