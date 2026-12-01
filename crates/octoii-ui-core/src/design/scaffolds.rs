//! Five default-layout scaffolds + `MobileRouterShell` (`SidebarShell`, `PaneScaffold`,
//! `ToolPaneScaffold`, `ReadingColumn`, `SettingsScaffold`, `MobileRouterShell`).

use octara::{model::input::ScrollDismissesKeyboard, prelude::*};

use crate::design::{
    surfaces::{PaneFocus, PaneFrame, ScrollFadeHeader},
    tokens::{
        SETTINGS_NAV_WIDTH, SIDEBAR_BOTTOM_HEIGHT, SIDEBAR_TOP_HEIGHT, SIDEBAR_WIDTH,
        TOOL_HEADER_HEIGHT,
    },
};

/// Responsive width classification broadcast by `ReadingColumn` via Octara context
/// so `UserBubble` (`72%` vs `85%`) and `MonoStatusline` (full vs 2-item) adapt
/// automatically with zero prop drilling.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PaneWidthClass {
    /// `pane_width >= 480 px`: standard desktop reading column (`UserBubble` max 72%).
    #[default]
    Wide,
    /// `420 px <= pane_width < 480 px`: docked split pane (`UserBubble` max 85%).
    Narrow,
    /// `pane_width < 420 px`: tight split or compact phone (`MonoStatusline` clamps to 2 items).
    Compact,
}

impl PaneWidthClass {
    pub fn from_width(width: f32) -> Self {
        if width < 420.0 {
            Self::Compact
        } else if width < 480.0 {
            Self::Narrow
        } else {
            Self::Wide
        }
    }

    pub const fn user_bubble_max_ratio(self) -> f32 {
        match self {
            Self::Wide => 0.72,
            Self::Narrow | Self::Compact => 0.85,
        }
    }

    pub const fn compact_statusline(self) -> bool {
        matches!(self, Self::Compact)
    }
}

/// Reactive context handle provided by `ReadingColumn`.
#[derive(Clone, Copy)]
pub struct ReadingWidthContext(pub ReadSignal<PaneWidthClass>);

/// Scaffold 1: Left sidebar (`top` | `filter` | `list` | `bottom`) directly on frosted
/// L0 `Background` (`244 px`, zero right border, `38 px` top row, `40 px` bottom strip).
pub struct SidebarShell {
    top: Option<View>,
    filter: Option<View>,
    list: View,
    bottom: Option<View>,
    width: f32,
    test_id: Option<String>,
}

impl SidebarShell {
    pub fn new(list: impl IntoView) -> Self {
        Self {
            top: None,
            filter: None,
            list: list.into_view(),
            bottom: None,
            width: SIDEBAR_WIDTH,
            test_id: None,
        }
    }

    pub fn top(mut self, view: impl IntoView) -> Self {
        self.top = Some(view.into_view());
        self
    }

    pub fn filter(mut self, view: impl IntoView) -> Self {
        self.filter = Some(view.into_view());
        self
    }

    pub fn bottom(mut self, view: impl IntoView) -> Self {
        self.bottom = Some(view.into_view());
        self
    }

    pub fn width(mut self, width: f32) -> Self {
        self.width = width;
        self
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let mut shell = col()
            .w(self.width)
            .h(rel(1.0))
            .shrink(0.0)
            .min_h(0.0)
            .bg(ColorToken::Background)
            .border(0.0)
            .contain_content();

        if let Some(top) = self.top {
            shell = shell.child(
                row()
                    .w(rel(1.0))
                    .h(SIDEBAR_TOP_HEIGHT)
                    .shrink(0.0)
                    .px_3()
                    .align(AlignItems::Center)
                    .window_drag_region(true)
                    .child(top),
            );
        }
        if let Some(filter) = self.filter {
            shell = shell.child(col().w(rel(1.0)).shrink(0.0).px_2().pb(4.0).child(filter));
        }
        shell = shell.child(
            col()
                .grow(1.0)
                .min_h(0.0)
                .min_w(0.0)
                .scroll_y()
                .child(self.list),
        );
        if let Some(bottom) = self.bottom {
            shell = shell.child(
                row()
                    .w(rel(1.0))
                    .h(SIDEBAR_BOTTOM_HEIGHT)
                    .shrink(0.0)
                    .px_3()
                    .align(AlignItems::Center)
                    .child(bottom),
            );
        }
        if let Some(id) = self.test_id {
            shell = shell.test_id(id);
        }
        shell
    }
}

impl IntoView for SidebarShell {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Scaffold 2: Floating L1 pane (`header` | `body` | `footer`) wrapped in `PaneFrame`
/// with a scroll-linked `ScrollFadeHeader`.
pub struct PaneScaffold {
    scroll_y: ReadSignal<f32>,
    header_leading: Option<View>,
    header_trailing: Option<View>,
    body: View,
    footer: Option<View>,
    focus: PaneFocus,
    test_id: Option<String>,
}

impl PaneScaffold {
    pub fn new(scroll_y: ReadSignal<f32>, body: impl IntoView) -> Self {
        Self {
            scroll_y,
            header_leading: None,
            header_trailing: None,
            body: body.into_view(),
            footer: None,
            focus: PaneFocus::Normal,
            test_id: None,
        }
    }

    pub fn header_leading(mut self, view: impl IntoView) -> Self {
        self.header_leading = Some(view.into_view());
        self
    }

    pub fn header_trailing(mut self, view: impl IntoView) -> Self {
        self.header_trailing = Some(view.into_view());
        self
    }

    pub fn footer(mut self, view: impl IntoView) -> Self {
        self.footer = Some(view.into_view());
        self
    }

    pub fn focus(mut self, focus: PaneFocus) -> Self {
        self.focus = focus;
        self
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let mut header = ScrollFadeHeader::new(self.scroll_y);
        if let Some(leading) = self.header_leading {
            header = header.leading(leading);
        }
        if let Some(trailing) = self.header_trailing {
            header = header.trailing(trailing);
        }

        let mut inner = col()
            .grow(1.0)
            .min_w(0.0)
            .min_h(0.0)
            .child(header)
            .child(col().grow(1.0).min_w(0.0).min_h(0.0).child(self.body));

        if let Some(footer) = self.footer {
            inner = inner.child(col().w(rel(1.0)).shrink(0.0).child(footer));
        }

        let mut frame = PaneFrame::new().focus(self.focus).child(inner);
        if let Some(id) = self.test_id {
            frame = frame.test_id(id);
        }
        frame.build()
    }
}

impl IntoView for PaneScaffold {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Scaffold 3: Pure single-view tool pane (`kind` | `actions` | `body`) with hover-reveal
/// `36 px` header (`Show on hover` by default, or pinned via `always_show_header`).
pub struct ToolPaneScaffold {
    kind: View,
    actions: Option<View>,
    body: View,
    always_show_header: bool,
    focus: PaneFocus,
    test_id: Option<String>,
}

impl ToolPaneScaffold {
    pub fn new(kind: impl IntoView, body: impl IntoView) -> Self {
        Self {
            kind: kind.into_view(),
            actions: None,
            body: body.into_view(),
            always_show_header: false,
            focus: PaneFocus::Normal,
            test_id: None,
        }
    }

    pub fn actions(mut self, view: impl IntoView) -> Self {
        self.actions = Some(view.into_view());
        self
    }

    pub fn always_show_header(mut self, enabled: bool) -> Self {
        self.always_show_header = enabled;
        self
    }

    pub fn focus(mut self, focus: PaneFocus) -> Self {
        self.focus = focus;
        self
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    #[ui]
    pub fn build(self, b: &mut BuildCx<'_>) -> El {
        let hovered = b.signal(false);
        let always_show = self.always_show_header;

        let mut bar = row()
            .w(rel(1.0))
            .h(TOOL_HEADER_HEIGHT)
            .shrink(0.0)
            .px_3()
            .gap_2()
            .align(AlignItems::Center)
            .bg(ColorToken::Surface)
            .border(0.0)
            .select_none()
            .motion_color()
            .on_hover_change(move |w, inside| {
                w.set_if_changed(hovered, inside);
            })
            .style_with(move |r, s| {
                if always_show || r.get(hovered) {
                    s.opacity(1.0)
                } else {
                    s.opacity(0.0)
                }
            })
            .child(
                row()
                    .grow(1.0)
                    .min_w(0.0)
                    .align(AlignItems::Center)
                    .child(self.kind),
            );

        if let Some(actions) = self.actions {
            bar = bar.child(
                row()
                    .shrink(0.0)
                    .align(AlignItems::Center)
                    .gap_1()
                    .child(actions),
            );
        }

        let inner = col()
            .grow(1.0)
            .min_w(0.0)
            .min_h(0.0)
            .child(bar)
            .child(col().grow(1.0).min_w(0.0).min_h(0.0).child(self.body));

        let mut frame = PaneFrame::new().focus(self.focus).child(inner);
        if let Some(id) = self.test_id {
            frame = frame.test_id(id);
        }
        frame.build()
    }
}

/// Scaffold 4: Centers `min(720 px, pane_width - 32 px)` and broadcasts reactive
/// `PaneWidthClass` (`Wide` / `Narrow` / `Compact`) via `ReadingWidthContext`.
pub struct ReadingColumn {
    content: Box<dyn FnOnce(&mut BuildCx<'_>) -> View>,
    full_bleed: bool,
    test_id: Option<String>,
}

impl ReadingColumn {
    pub fn new<V: IntoView + 'static>(
        render: impl FnOnce(&mut BuildCx<'_>) -> V + 'static,
    ) -> Self {
        Self {
            content: Box::new(move |b| render(b).into_view()),
            full_bleed: false,
            test_id: None,
        }
    }

    /// Keep full pane width for virtualized scrollports whose rows center themselves
    /// while keeping the scrollbar flush with the pane edge.
    pub fn full_bleed(mut self, enabled: bool) -> Self {
        self.full_bleed = enabled;
        self
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    #[ui]
    pub fn build(self, b: &mut BuildCx<'_>) -> El {
        let geometry = b.signal(None::<LayoutBox>);
        let width_class = b.memo(move |r| {
            r.get(geometry).map_or(PaneWidthClass::Wide, |bounds| {
                PaneWidthClass::from_width(bounds.rect.w)
            })
        });
        let render = self.content;
        let full_bleed = self.full_bleed;
        let inner = scoped(move |b| {
            b.provide(ReadingWidthContext(width_class));
            let mut column = col().grow(1.0).basis(0.0).w(rel(1.0)).min_w(0.0).min_h(0.0);
            if !full_bleed {
                column = column.max_w(720.0);
            }
            column.child(render(b))
        });

        let mut outer = col()
            .grow(1.0)
            .basis(0.0)
            .w(rel(1.0))
            .min_w(0.0)
            .min_h(0.0)
            .observe_geometry(geometry)
            .child(inner);
        if !full_bleed {
            outer = outer.px_4().align(AlignItems::Center);
        }
        if let Some(id) = self.test_id {
            outer = outer.test_id(id);
        }
        outer
    }
}

/// Scaffold 5: Zero-line Settings sheet (`L0 208 px nav` + `L1 ScrollFadeHeader` + `sections`,
/// zero vertical divider).
pub struct SettingsScaffold {
    scroll_y: ReadSignal<f32>,
    compact: Option<ReadSignal<bool>>,
    nav: View,
    header_leading: Option<View>,
    header_trailing: Option<View>,
    sections: Vec<View>,
    test_id: Option<String>,
}

impl SettingsScaffold {
    pub fn new(scroll_y: ReadSignal<f32>, nav: impl IntoView) -> Self {
        Self {
            scroll_y,
            compact: None,
            nav: nav.into_view(),
            header_leading: None,
            header_trailing: None,
            sections: Vec::new(),
            test_id: None,
        }
    }

    pub fn compact(mut self, compact: ReadSignal<bool>) -> Self {
        self.compact = Some(compact);
        self
    }

    pub fn header_leading(mut self, view: impl IntoView) -> Self {
        self.header_leading = Some(view.into_view());
        self
    }

    pub fn header_trailing(mut self, view: impl IntoView) -> Self {
        self.header_trailing = Some(view.into_view());
        self
    }

    pub fn section(mut self, section: impl IntoView) -> Self {
        self.sections.push(section.into_view());
        self
    }

    pub fn sections(mut self, sections: impl IntoIterator<Item = impl IntoView>) -> Self {
        self.sections
            .extend(sections.into_iter().map(IntoView::into_view));
        self
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let mut header = ScrollFadeHeader::new(self.scroll_y).drag_region(false);
        if let Some(leading) = self.header_leading {
            header = header.leading(leading);
        }
        if let Some(trailing) = self.header_trailing {
            header = header.trailing(trailing);
        }

        let compact = self.compact;
        let mut nav_col = col()
            .role(Role::Navigation)
            .w(SETTINGS_NAV_WIDTH)
            .h(rel(1.0))
            .shrink(0.0)
            .min_h(0.0)
            .p_3()
            .gap_2()
            .bg(ColorToken::Background)
            .border(0.0)
            .child(self.nav);
        if let Some(compact) = compact {
            nav_col = nav_col.style_with(move |r, style| {
                if r.get(compact) {
                    style.w(rel(1.0)).h(Length::Auto)
                } else {
                    style.w(SETTINGS_NAV_WIDTH).h(rel(1.0))
                }
            });
        }

        let content_col = col()
            .grow(1.0)
            .basis(0.0)
            .min_w(0.0)
            .min_h(0.0)
            .bg(ColorToken::Surface)
            .border(0.0)
            .child(header)
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .min_h(0.0)
                    .px_6()
                    .pt(16.0)
                    .pb(24.0)
                    .scroll_y()
                    .children(self.sections),
            );

        let mut sheet = row()
            .size(rel(1.0))
            .min_w(0.0)
            .min_h(0.0)
            .bg(ColorToken::Background)
            .rounded_xl()
            .border(0.0)
            .shadow_lg()
            .overflow_x(Overflow::Hidden)
            .overflow_y(Overflow::Hidden)
            .contain_content()
            .child((nav_col, content_col));
        if let Some(compact) = compact {
            sheet = sheet.style_with(move |r, style| {
                if r.get(compact) {
                    style.direction(FlexDirection::Column)
                } else {
                    style.direction(FlexDirection::Row)
                }
            });
        }
        if let Some(id) = self.test_id {
            sheet = sheet.test_id(id);
        }
        sheet
    }
}

impl IntoView for SettingsScaffold {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Mobile / Compact (`Breakpoint::Compact`) Root screen scaffold:
/// L0 `Background`, top header bar, scrollable content, floating `rounded_full` quick-ask slot,
/// and Codex-style `44 pt` zero-top-line icon-only bottom navigation bar.
pub struct RootScaffold {
    top_bar: Option<View>,
    body: View,
    quick_ask: Option<View>,
    bottom_nav: View,
    test_id: Option<String>,
}

impl RootScaffold {
    pub fn new(body: impl IntoView, bottom_nav: impl IntoView) -> Self {
        Self {
            top_bar: None,
            body: body.into_view(),
            quick_ask: None,
            bottom_nav: bottom_nav.into_view(),
            test_id: None,
        }
    }

    pub fn top_bar(mut self, view: impl IntoView) -> Self {
        self.top_bar = Some(view.into_view());
        self
    }

    pub fn quick_ask(mut self, view: impl IntoView) -> Self {
        self.quick_ask = Some(view.into_view());
        self
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let mut root = col()
            .size(rel(1.0))
            .min_w(0.0)
            .min_h(0.0)
            .bg(ColorToken::Background)
            .border(0.0);

        if let Some(top_bar) = self.top_bar {
            root = root.child(
                row()
                    .w(rel(1.0))
                    .h(44.0)
                    .shrink(0.0)
                    .px_3()
                    .align(AlignItems::Center)
                    .child(top_bar),
            );
        }

        root = root.child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .min_h(0.0)
                .scroll_y()
                .scroll_dismisses_keyboard(ScrollDismissesKeyboard::Interactively)
                .child(self.body),
        );

        if let Some(quick_ask) = self.quick_ask {
            root = root.child(
                row()
                    .w(rel(1.0))
                    .shrink(0.0)
                    .px_3()
                    .pb(8.0)
                    .justify(JustifyContent::Center)
                    .child(
                        row()
                            .w(rel(1.0))
                            .rounded(Radius::Full)
                            .bg(ColorToken::SurfaceElevated)
                            .border(0.0)
                            .px_3()
                            .py(6.0)
                            .child(quick_ask),
                    ),
            );
        }

        root = root.child(
            row()
                .role(Role::Navigation)
                .w(rel(1.0))
                .h(44.0)
                .shrink(0.0)
                .px_4()
                .align(AlignItems::Center)
                .justify(JustifyContent::SpaceAround)
                .bg(ColorToken::Background)
                .border(0.0)
                .child(self.bottom_nav),
        );

        if let Some(id) = self.test_id {
            root = root.test_id(id);
        }
        root
    }
}

impl IntoView for RootScaffold {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Mobile / Compact Detail screen scaffold:
/// `44 pt` header (`<` back, centered title/lineage pill, `···`), scrollable body,
/// and bottom thumb-zone mini Pane switcher slot.
pub struct DetailScaffold {
    header: View,
    body: View,
    pane_switcher: Option<View>,
    test_id: Option<String>,
}

impl DetailScaffold {
    pub fn new(header: impl IntoView, body: impl IntoView) -> Self {
        Self {
            header: header.into_view(),
            body: body.into_view(),
            pane_switcher: None,
            test_id: None,
        }
    }

    pub fn pane_switcher(mut self, view: impl IntoView) -> Self {
        self.pane_switcher = Some(view.into_view());
        self
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let mut detail = col()
            .size(rel(1.0))
            .min_w(0.0)
            .min_h(0.0)
            .bg(ColorToken::Surface)
            .border(0.0)
            .child(
                row()
                    .w(rel(1.0))
                    .h(44.0)
                    .shrink(0.0)
                    .px_3()
                    .align(AlignItems::Center)
                    .child(self.header),
            )
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .min_h(0.0)
                    .scroll_y()
                    .scroll_dismisses_keyboard(ScrollDismissesKeyboard::Interactively)
                    .child(self.body),
            );

        if let Some(switcher) = self.pane_switcher {
            detail = detail.child(
                row()
                    .w(rel(1.0))
                    .shrink(0.0)
                    .py_2()
                    .justify(JustifyContent::Center)
                    .child(
                        row()
                            .rounded(Radius::Full)
                            .bg(ColorToken::SurfaceElevated)
                            .shadow_md()
                            .border(0.0)
                            .px_2()
                            .py_1()
                            .child(switcher),
                    ),
            );
        }

        if let Some(id) = self.test_id {
            detail = detail.test_id(id);
        }
        detail
    }
}

impl IntoView for DetailScaffold {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Reactive shell switching between `RootScaffold` and `DetailScaffold` on compact mobile viewports.
pub struct MobileRouterShell {
    in_detail: ReadSignal<bool>,
    root: Box<dyn FnMut(&mut BuildCx<'_>) -> View>,
    detail: Box<dyn FnMut(&mut BuildCx<'_>) -> View>,
    test_id: Option<String>,
}

impl MobileRouterShell {
    pub fn new<R: IntoView + 'static, D: IntoView + 'static>(
        in_detail: ReadSignal<bool>,
        mut root: impl FnMut(&mut BuildCx<'_>) -> R + 'static,
        mut detail: impl FnMut(&mut BuildCx<'_>) -> D + 'static,
    ) -> Self {
        Self {
            in_detail,
            root: Box::new(move |b| root(b).into_view()),
            detail: Box::new(move |b| detail(b).into_view()),
            test_id: None,
        }
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    #[ui]
    pub fn build(mut self) -> El {
        let in_detail = self.in_detail;
        let mut container = col()
            .size(rel(1.0))
            .min_w(0.0)
            .min_h(0.0)
            .motion_smooth()
            .child(keyed(
                move |r| r.get(in_detail),
                move |b, &showing_detail| {
                    if showing_detail {
                        col().size(rel(1.0)).child((self.detail)(b))
                    } else {
                        col().size(rel(1.0)).child((self.root)(b))
                    }
                },
            ));
        if let Some(id) = self.test_id {
            container = container.test_id(id);
        }
        container
    }
}

impl IntoView for MobileRouterShell {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}
