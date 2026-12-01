//! Built-in Octara motion, haptic, and native macOS cursor grammar helpers.

use octara::prelude::*;
use octara_kit::theme::feedback::emit_haptic;

/// Applies an Octara `MotionToken` preset to any styled element.
pub fn with_motion<S: Styled>(element: S, token: MotionToken) -> S {
    match token {
        MotionToken::Instant => element,
        MotionToken::Color => element.motion_color(),
        MotionToken::Tactile => element.motion_tactile(),
        MotionToken::Snappy => element.motion_snappy(),
        MotionToken::Smooth => element.motion_smooth(),
    }
}

/// Applies non-prose UI chrome defaults: `.select_none()` + explicit `CursorStyle`.
pub fn chrome_cursor<C>(element: El<C>, cursor: CursorStyle) -> El<C> {
    element.select_none().cursor(cursor)
}

/// Applies `CursorStyle::PointingHand` + `.select_none()` + `MotionToken::Color`
/// for borderless ghost triggers, inline links, and clickable stream entries.
pub fn interactive_hand<C>(element: El<C>) -> El<C> {
    element
        .select_none()
        .cursor(CursorStyle::PointingHand)
        .motion_color()
}

/// Applies `CursorStyle::Arrow` + `.select_none()` + `MotionToken::Color`
/// for standard macOS chrome controls (icon buttons, sidebar rows, popover items, segments).
pub fn interactive_chrome<C>(element: El<C>) -> El<C> {
    element
        .select_none()
        .cursor(CursorStyle::Arrow)
        .motion_color()
}

/// Applies `CursorStyle::IBeam` for selectable prose, code, and text inputs.
pub fn text_cursor<C>(element: El<C>) -> El<C> {
    element.cursor(CursorStyle::IBeam)
}

/// Emits an Octara `HapticToken` on hosts that support tactile feedback.
pub fn haptic(w: &mut WriteCx<'_>, token: HapticToken) {
    emit_haptic(w, token);
}
