//! Domain 1: Spatial & Shell surfaces (`PaneFrame`, `FloatingSurface`, `HoverGapHandle`, `ScrollFadeHeader`).

use octara::{model::style::Shadows, prelude::*};
use octara_kit::theme::parts::concentric;

use crate::design::{
    PressHandler,
    motion::chrome_cursor,
    tokens::{HEADER_HEIGHT, PANE_GAP},
};

/// Visual elevation tier for floating/inline zero-border surfaces.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SurfaceRole {
    /// Inline elevated block (`SurfaceElevated`, `rounded_lg`, zero border, zero shadow).
    Block,
    /// Floating popover / tooltip / selection pill (`SurfaceElevated`, `rounded_lg`, `ShadowToken::Md`).
    Overlay,
    /// Modal sheet / Settings sheet / Bottom Sheet (`Surface`, `rounded_xl`, `ShadowToken::Lg`).
    Sheet,
}

/// Active focus treatment for tiled L1 panes when multiple panes are visible.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PaneFocus {
    #[default]
    Normal,
    Active,
    Inactive,
}

/// L1 floating pane container (`Surface`, `rounded_xl`, concentric inner radius scope,
/// zero border, `.contain_content()`, optional active-pane focus cue).
pub struct PaneFrame {
    focus: PaneFocus,
    padding_steps: f32,
    test_id: Option<String>,
    content: Option<View>,
}

impl PaneFrame {
    pub fn new() -> Self {
        Self {
            focus: PaneFocus::Normal,
            padding_steps: 0.0,
            test_id: None,
            content: None,
        }
    }

    pub fn focus(mut self, focus: PaneFocus) -> Self {
        self.focus = focus;
        self
    }

    pub fn padding_steps(mut self, steps: f32) -> Self {
        self.padding_steps = steps;
        self
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    pub fn child(mut self, content: impl IntoView) -> Self {
        self.content = Some(content.into_view());
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let mut frame = concentric(col(), RadiusToken::Xl, self.padding_steps)
            .grow(1.0)
            .min_w(0.0)
            .min_h(0.0)
            .bg(ColorToken::Surface)
            .border(0.0)
            .overflow_x(Overflow::Hidden)
            .overflow_y(Overflow::Hidden)
            .contain_content()
            .motion_smooth();
        if let Some(id) = self.test_id {
            frame = frame.test_id(id);
        }
        frame = match self.focus {
            PaneFocus::Normal => frame,
            PaneFocus::Active => frame.ring(1.0).ring_color(ColorToken::Accent.alpha(0.28)),
            PaneFocus::Inactive => frame.opacity(0.92),
        };
        if let Some(content) = self.content {
            frame = frame.child(content);
        }
        frame
    }
}

impl Default for PaneFrame {
    fn default() -> Self {
        Self::new()
    }
}

impl IntoView for PaneFrame {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Zero-border floating or inline elevated surface (`Block` / `Overlay` / `Sheet`).
pub struct FloatingSurface {
    role: SurfaceRole,
    padding_steps: f32,
    test_id: Option<String>,
    content: Option<View>,
}

impl FloatingSurface {
    pub fn block() -> Self {
        Self::with_role(SurfaceRole::Block)
    }

    pub fn overlay() -> Self {
        Self::with_role(SurfaceRole::Overlay)
    }

    pub fn sheet() -> Self {
        Self::with_role(SurfaceRole::Sheet)
    }

    pub fn with_role(role: SurfaceRole) -> Self {
        Self {
            role,
            padding_steps: match role {
                SurfaceRole::Block => 2.0,
                SurfaceRole::Overlay => 1.0,
                SurfaceRole::Sheet => 4.0,
            },
            test_id: None,
            content: None,
        }
    }

    pub fn padding_steps(mut self, steps: f32) -> Self {
        self.padding_steps = steps;
        self
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    pub fn child(mut self, content: impl IntoView) -> Self {
        self.content = Some(content.into_view());
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let mut surface = match self.role {
            SurfaceRole::Block => concentric(col(), RadiusToken::Lg, self.padding_steps)
                .bg(ColorToken::SurfaceElevated)
                .border(0.0)
                .shadow(Shadows::None),
            SurfaceRole::Overlay => concentric(col(), RadiusToken::Lg, self.padding_steps)
                .bg(ColorToken::SurfaceElevated)
                .border(0.0)
                .shadow_md()
                .motion_snappy(),
            SurfaceRole::Sheet => concentric(col(), RadiusToken::Xl, self.padding_steps)
                .bg(ColorToken::Surface)
                .border(0.0)
                .shadow_lg()
                .motion_smooth(),
        }
        .min_w(0.0)
        .contain_content();

        if let Some(id) = self.test_id {
            surface = surface.test_id(id);
        }
        if let Some(content) = self.content {
            surface = surface.child(content);
        }
        surface
    }
}

impl IntoView for FloatingSurface {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Orientation for `HoverGapHandle` between tiled panes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SplitAxis {
    /// Vertical gap between left/right panes (`CursorStyle::ResizeColumn`).
    Vertical,
    /// Horizontal gap between top/bottom panes (`CursorStyle::ResizeRow`).
    Horizontal,
}

/// Invisible `6 px` L0 inter-pane gap that reveals a centered `32 × 3 px` `TextSubtle`
/// rounded pill on hover (`MotionToken::Color`) and supports double-click reset.
pub struct HoverGapHandle {
    axis: SplitAxis,
    gap: f32,
    test_id: Option<String>,
    on_reset: Option<PressHandler>,
}

impl HoverGapHandle {
    pub fn vertical() -> Self {
        Self::new(SplitAxis::Vertical)
    }

    pub fn horizontal() -> Self {
        Self::new(SplitAxis::Horizontal)
    }

    pub fn new(axis: SplitAxis) -> Self {
        Self {
            axis,
            gap: PANE_GAP,
            test_id: None,
            on_reset: None,
        }
    }

    pub fn gap(mut self, gap: f32) -> Self {
        self.gap = gap;
        self
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    pub fn on_reset(mut self, handler: impl Fn(&mut WriteCx<'_>) + 'static) -> Self {
        self.on_reset = Some(Box::new(handler));
        self
    }

    #[ui]
    pub fn build(self, b: &mut BuildCx<'_>) -> El {
        let hovered = b.signal(false);
        let (cursor, pill_w, pill_h) = match self.axis {
            SplitAxis::Vertical => (CursorStyle::ResizeColumn, 3.0, 32.0),
            SplitAxis::Horizontal => (CursorStyle::ResizeRow, 32.0, 3.0),
        };
        let pill = el()
            .w(pill_w)
            .h(pill_h)
            .rounded(Radius::Full)
            .bg(ColorToken::TextSubtle)
            .motion_color()
            .style_with(move |r, s| s.opacity(if r.get(hovered) { 0.85 } else { 0.0 }))
            .a11y_hidden();

        let mut handle = chrome_cursor(
            row()
                .shrink(0.0)
                .align(AlignItems::Center)
                .justify(JustifyContent::Center)
                .bg(Color::TRANSPARENT)
                .on_hover_change(move |w, inside| {
                    w.set_if_changed(hovered, inside);
                }),
            cursor,
        );

        handle = match self.axis {
            SplitAxis::Vertical => handle.w(self.gap).h(rel(1.0)),
            SplitAxis::Horizontal => handle.h(self.gap).w(rel(1.0)),
        };

        if let Some(id) = self.test_id {
            handle = handle.test_id(id);
        }
        if let Some(on_reset) = self.on_reset {
            handle = handle.on_double_press(move |w| on_reset(w));
        }
        handle.child(pill)
    }
}

/// Zero-line `40 px` header bound to a scroll offset signal. Blends into L1 `Surface`
/// at `scroll_y <= 0.5` and reveals a soft top fade veil via `MotionToken::Color` when scrolled.
pub struct ScrollFadeHeader {
    scroll_y: ReadSignal<f32>,
    height: f32,
    leading: Option<View>,
    trailing: Option<View>,
    test_id: Option<String>,
    drag_region: bool,
}

impl ScrollFadeHeader {
    pub fn new(scroll_y: ReadSignal<f32>) -> Self {
        Self {
            scroll_y,
            height: HEADER_HEIGHT,
            leading: None,
            trailing: None,
            test_id: None,
            drag_region: true,
        }
    }

    pub fn height(mut self, height: f32) -> Self {
        self.height = height;
        self
    }

    pub fn leading(mut self, view: impl IntoView) -> Self {
        self.leading = Some(view.into_view());
        self
    }

    pub fn trailing(mut self, view: impl IntoView) -> Self {
        self.trailing = Some(view.into_view());
        self
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    pub fn drag_region(mut self, enabled: bool) -> Self {
        self.drag_region = enabled;
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let scroll_y = self.scroll_y;
        let mut bar = row()
            .shrink(0.0)
            .w(rel(1.0))
            .min_w(0.0)
            .h(self.height)
            .px_4()
            .gap_2()
            .align(AlignItems::Center)
            .bg(ColorToken::Surface)
            .border(0.0)
            .select_none()
            .motion_color()
            .style_with(move |r, style| {
                if r.get(scroll_y) > 0.5 {
                    style.shadow_sm()
                } else {
                    style.shadow(Shadows::None)
                }
            });

        if self.drag_region {
            bar = bar.window_drag_region(true);
        }
        if let Some(id) = self.test_id {
            bar = bar.test_id(id);
        }
        if let Some(leading) = self.leading {
            bar = bar.child(
                row()
                    .grow(1.0)
                    .min_w(0.0)
                    .align(AlignItems::Center)
                    .gap_2()
                    .child(leading),
            );
        } else {
            bar = bar.child(el().grow(1.0));
        }
        if let Some(trailing) = self.trailing {
            bar = bar.child(
                row()
                    .shrink(0.0)
                    .align(AlignItems::Center)
                    .gap_1()
                    .child(trailing),
            );
        }
        bar
    }
}

impl IntoView for ScrollFadeHeader {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}
