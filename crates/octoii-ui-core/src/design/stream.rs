//! Domain 6 (Content & Stream): `CardDeckIcon`, `LinearEntry`, `HoverActionSlot`, `DiffStat`, `MonoMeta`.

use octara::prelude::*;
use octara_kit::icons::{self as icons, IconWeight, PhosphorIcon};

use crate::design::{
    PressHandler, ViewBuilder,
    gpu::{TactileSheen, tactile_sheen_overlay},
    motion::interactive_hand,
    tokens::HOVER_ACTION_HEIGHT,
};

static MONO_TABULAR: CompiledStyle = CompiledStyle::new(
    [0, 0, CompiledStyle::fingerprint("design mono tabular")],
    &[],
    &[],
    &[StyleProp::FontMono, StyleProp::TabularNums(true)],
    &[],
);

/// Single tabular-nums monospace metadata owner (`11.5 px` muted by default).
#[ui]
pub fn mono_meta(value: impl IntoText) -> El {
    text(value)
        .compiled_style(&MONO_TABULAR)
        .text_xs()
        .text_color(ColorToken::TextMuted)
        .select_none()
}

/// Canonical `+added −removed` tabular monospace diff stat.
pub struct DiffStat {
    added: u64,
    removed: u64,
    test_id: Option<String>,
}

impl DiffStat {
    pub fn new(added: u64, removed: u64) -> Self {
        Self {
            added,
            removed,
            test_id: None,
        }
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let mut stat = row()
            .shrink(0.0)
            .align(AlignItems::Center)
            .gap_1()
            .select_none()
            .children((self.added > 0 || self.removed == 0).then(|| {
                text(format!("+{}", self.added))
                    .compiled_style(&MONO_TABULAR)
                    .text_xs()
                    .text_color(ColorToken::Success)
            }))
            .children((self.removed > 0).then(|| {
                text(format!("−{}", self.removed))
                    .compiled_style(&MONO_TABULAR)
                    .text_xs()
                    .text_color(ColorToken::Danger)
            }));
        if let Some(id) = self.test_id {
            stat = stat.test_id(id);
        }
        stat
    }
}

impl IntoView for DiffStat {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Fixed-width `20 × 20` vertical card-deck icon stack with an optional `6 × 6` top-right
/// status corner badge.
/// When `pane_count > 1`, renders 1–2 subtle `2–3 px` peeking rounded rims vertically
/// above the front icon so single-pane and multi-pane titles share the exact same plumb line.
pub struct CardDeckIcon {
    front: PhosphorIcon,
    weight: IconWeight,
    pane_count: usize,
    tint: ColorToken,
    squircle: Option<ColorToken>,
    badge: Option<ColorToken>,
    test_id: Option<String>,
}

impl CardDeckIcon {
    pub fn new(front: PhosphorIcon, pane_count: usize) -> Self {
        Self {
            front,
            weight: IconWeight::Regular,
            pane_count: pane_count.max(1),
            tint: ColorToken::TextMuted,
            squircle: None,
            badge: None,
            test_id: None,
        }
    }

    pub fn weight(mut self, weight: IconWeight) -> Self {
        self.weight = weight;
        self
    }

    pub fn filled(mut self, filled: bool) -> Self {
        self.weight = if filled {
            IconWeight::Fill
        } else {
            IconWeight::Regular
        };
        self
    }

    pub fn tint(mut self, tint: ColorToken) -> Self {
        self.tint = tint;
        self
    }

    /// Renders the front glyph inside a Rex-style `20 × 20` rounded squircle badge
    /// filled with the given semantic token (`Accent`, `Success`, `Warning`, `Danger`,
    /// or `SurfaceSelected`) and high-contrast glyph ink.
    pub fn squircle(mut self, tone: ColorToken) -> Self {
        self.squircle = Some(tone);
        self
    }

    pub fn badge(mut self, tone: Option<ColorToken>) -> Self {
        self.badge = tone;
        self
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    /// Number of subtle peeking card rims rendered above the front icon (`0..=2`).
    pub const fn peek_count(&self) -> usize {
        if self.pane_count <= 1 {
            0
        } else if self.pane_count == 2 {
            1
        } else {
            2
        }
    }

    #[ui]
    pub fn build(self) -> El {
        let peeks = self.peek_count();
        let mut stack = col()
            .position(Position::Relative)
            .w(20.0)
            .h(20.0)
            .shrink(0.0)
            .align(AlignItems::Center)
            .justify(JustifyContent::Center)
            .select_none()
            .a11y_hidden();

        if peeks >= 2 {
            stack = stack.child(
                el().w(10.0)
                    .h(2.0)
                    .mb(2.0)
                    .rounded(Radius::Full)
                    .bg(ColorToken::TextSubtle.alpha(0.45)),
            );
        }
        if peeks >= 1 {
            stack = stack.child(
                el().w(14.0)
                    .h(2.0)
                    .mb(2.0)
                    .rounded(Radius::Full)
                    .bg(ColorToken::TextSubtle.alpha(0.7)),
            );
        }

        if let Some(bg_tone) = self.squircle {
            let fg_tone = match bg_tone {
                ColorToken::Accent
                | ColorToken::Success
                | ColorToken::Warning
                | ColorToken::Danger
                | ColorToken::Info => ColorToken::AccentText,
                _ => self.tint,
            };
            let box_size = if peeks > 0 { 16.0 } else { 20.0 };
            let glyph_size = if peeks > 0 { 10.0 } else { 12.0 };
            stack = stack.child(
                row()
                    .position(Position::Relative)
                    .size(box_size)
                    .rounded_md()
                    .align(AlignItems::Center)
                    .justify(JustifyContent::Center)
                    .bg(bg_tone)
                    .shadow_sm()
                    .child(tactile_sheen_overlay(
                        Radius::Token(RadiusToken::Md),
                        TactileSheen::Squircle,
                    ))
                    .child(
                        icon(self.front.weight(self.weight))
                            .size(glyph_size)
                            .text_color(fg_tone),
                    ),
            );
        } else {
            let icon_size = if peeks > 0 { 12.0 } else { 16.0 };
            stack = stack.child(
                icon(self.front.weight(self.weight))
                    .size(icon_size)
                    .text_color(self.tint),
            );
        }

        if let Some(tone) = self.badge {
            stack = stack.child(
                el().position(Position::Absolute)
                    .top(0.0)
                    .right(0.0)
                    .size(6.0)
                    .rounded(Radius::Full)
                    .bg(tone),
            );
        }

        if let Some(id) = self.test_id {
            stack = stack.test_id(id);
        }
        stack
    }
}

impl IntoView for CardDeckIcon {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Visual kind for a Claude Code-style `LinearEntry` in the transcript stream.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinearEntryKind {
    /// Standard tool call or burst summary (`●`).
    Tool,
    /// Failed tool call (`×`, `Danger`).
    Error,
    /// Active working tail (`✳`).
    Working,
    /// Delegated subagent row (`●` + trailing `↗`).
    Subagent,
    /// Collapsible details or thinking summary (`▸` / `▾`).
    Details,
}

/// Claude Code TUI linear stream entry (`● Tool(arg)` / `└ summary`, `×` error,
/// `✳` live working tail, `● subagent ↗`, `▸` details expanding with pure `16 px`
/// indentation via `MotionToken::Smooth`, zero vertical rails).
pub struct LinearEntry {
    kind: LinearEntryKind,
    headline: String,
    summary: Option<String>,
    trailing: Option<View>,
    expanded: Option<Binding<bool>>,
    details: Option<ViewBuilder>,
    on_press: Option<PressHandler>,
    test_id: Option<String>,
}

impl LinearEntry {
    pub fn tool(headline: impl Into<String>) -> Self {
        Self::new(LinearEntryKind::Tool, headline)
    }

    pub fn error(headline: impl Into<String>) -> Self {
        Self::new(LinearEntryKind::Error, headline)
    }

    pub fn working(headline: impl Into<String>) -> Self {
        Self::new(LinearEntryKind::Working, headline)
    }

    pub fn subagent(headline: impl Into<String>) -> Self {
        Self::new(LinearEntryKind::Subagent, headline)
    }

    pub fn details(headline: impl Into<String>, expanded: Binding<bool>) -> Self {
        Self {
            expanded: Some(expanded),
            ..Self::new(LinearEntryKind::Details, headline)
        }
    }

    pub fn new(kind: LinearEntryKind, headline: impl Into<String>) -> Self {
        Self {
            kind,
            headline: headline.into(),
            summary: None,
            trailing: None,
            expanded: None,
            details: None,
            on_press: None,
            test_id: None,
        }
    }

    pub fn summary(mut self, summary: impl Into<String>) -> Self {
        self.summary = Some(summary.into());
        self
    }

    pub fn trailing(mut self, trailing: impl IntoView) -> Self {
        self.trailing = Some(trailing.into_view());
        self
    }

    pub fn expandable<V: IntoView + 'static>(
        mut self,
        expanded: Binding<bool>,
        mut render: impl FnMut(&mut BuildCx<'_>) -> V + 'static,
    ) -> Self {
        self.expanded = Some(expanded);
        self.details = Some(Box::new(move |b| render(b).into_view()));
        self
    }

    pub fn on_press(mut self, handler: impl Fn(&mut WriteCx<'_>) + 'static) -> Self {
        self.on_press = Some(Box::new(handler));
        self
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let expanded = self.expanded;
        let kind = self.kind;

        let glyph_color = match kind {
            LinearEntryKind::Error => ColorToken::Danger,
            LinearEntryKind::Working => ColorToken::Accent,
            LinearEntryKind::Tool | LinearEntryKind::Subagent | LinearEntryKind::Details => {
                ColorToken::TextMuted
            }
        };

        let glyph_el = row()
            .w(12.0)
            .h(12.0)
            .shrink(0.0)
            .align(AlignItems::Center)
            .justify(JustifyContent::Center)
            .select_none()
            .a11y_hidden()
            .child(match (kind, expanded) {
                (LinearEntryKind::Details, Some(open)) => keyed(
                    move |r| r.get(open),
                    move |_, &is_open| {
                        let glyph = if is_open {
                            icons::CARET_DOWN
                        } else {
                            icons::CARET_RIGHT
                        };
                        icon(glyph.into()).size(12.0).text_color(glyph_color)
                    },
                )
                .into_view(),
                (LinearEntryKind::Details, None) => icon(icons::CARET_RIGHT.into())
                    .size(12.0)
                    .text_color(glyph_color)
                    .into_view(),
                (LinearEntryKind::Error, _) => icon(icons::X.into())
                    .size(12.0)
                    .text_color(glyph_color)
                    .into_view(),
                (LinearEntryKind::Working, _) => icon(icons::SPARKLE.into())
                    .size(12.0)
                    .text_color(glyph_color)
                    .into_view(),
                (LinearEntryKind::Tool | LinearEntryKind::Subagent, _) => el()
                    .size(6.0)
                    .rounded(Radius::Full)
                    .bg(glyph_color)
                    .into_view(),
            });

        let headline_color = match kind {
            LinearEntryKind::Error => ColorToken::Danger,
            LinearEntryKind::Working | LinearEntryKind::Details => ColorToken::TextMuted,
            LinearEntryKind::Tool | LinearEntryKind::Subagent => ColorToken::Text,
        };

        let mut title_cluster = row()
            .grow(1.0)
            .min_w(0.0)
            .align(AlignItems::Center)
            .gap(4.0)
            .child(
                text(self.headline)
                    .compiled_style(&MONO_TABULAR)
                    .text_xs()
                    .text_color(headline_color)
                    .shrink(1.0)
                    .min_w(0.0)
                    .max_lines(1)
                    .text_overflow(TextOverflow::Ellipsis),
            );
        if kind == LinearEntryKind::Subagent {
            title_cluster = title_cluster.child(
                icon(icons::ARROW_UP_RIGHT.into())
                    .size(12.0)
                    .shrink(0.0)
                    .text_color(ColorToken::TextMuted)
                    .a11y_hidden(),
            );
        }

        let mut header_row = row()
            .w(rel(1.0))
            .min_w(0.0)
            .align(AlignItems::Center)
            .gap(4.0)
            .child(glyph_el)
            .child(title_cluster);
        if let Some(trailing) = self.trailing {
            header_row = header_row.child(trailing);
        }

        let mut id = self.test_id;
        if let Some(on_press) = self.on_press {
            header_row = interactive_hand(header_row)
                .role(Role::Button)
                .focusable()
                .on_press(move |w| on_press(w));
            if let Some(test_id) = id.take() {
                header_row = header_row.test_id(test_id);
            }
        } else if let Some(open) = expanded {
            header_row = interactive_hand(header_row)
                .role(Role::Button)
                .focusable()
                .on_press(move |w| {
                    let next = !w.get(open);
                    w.set_if_changed(open, next);
                });
            if let Some(test_id) = id.take() {
                header_row = header_row.test_id(test_id);
            }
        }

        let mut container = col()
            .w(rel(1.0))
            .min_w(0.0)
            .gap(2.0)
            .contain_content()
            .child(header_row);

        if let Some(summary) = self.summary {
            container = container.child(
                row()
                    .w(rel(1.0))
                    .min_w(0.0)
                    .pl(12.0)
                    .gap(4.0)
                    .child(
                        text("└")
                            .compiled_style(&MONO_TABULAR)
                            .text_xs()
                            .text_color(ColorToken::TextSubtle)
                            .select_none(),
                    )
                    .child(
                        text(summary)
                            .compiled_style(&MONO_TABULAR)
                            .text_xs()
                            .text_color(if kind == LinearEntryKind::Error {
                                ColorToken::Danger
                            } else {
                                ColorToken::TextMuted
                            })
                            .grow(1.0)
                            .min_w(0.0)
                            .max_lines(1)
                            .text_overflow(TextOverflow::Ellipsis),
                    ),
            );
        }

        if let (Some(open), Some(mut render_details)) = (expanded, self.details) {
            container = container.child(show(
                move |r| r.get(open),
                move |b| {
                    // Pure 16 px indentation — zero vertical rail.
                    col()
                        .w(rel(1.0))
                        .min_w(0.0)
                        .pl(16.0)
                        .pt(2.0)
                        .motion_smooth()
                        .child(render_details(b))
                },
            ));
        }

        if let Some(id) = id {
            container = container.test_id(id);
        }
        container
    }
}

impl IntoView for LinearEntry {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Alignment for `HoverActionSlot` inside a message turn.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum HoverSlotAlign {
    /// Flush to the reading left plumb line (assistant turns).
    #[default]
    Start,
    /// Flush to the bubble's right edge (user turns).
    End,
}

/// Reserved `22 px` hover-only message action slot (zero layout shift).
/// Stays `opacity: 0` + `pointer_events(false)` at rest, fades in via `MotionToken::Color`
/// on `group_hover` or `focus_within`, and is omitted on touch hosts.
pub struct HoverActionSlot {
    group: &'static str,
    align: HoverSlotAlign,
    actions: View,
    test_id: Option<String>,
}

impl HoverActionSlot {
    pub fn new(group: &'static str, actions: impl IntoView) -> Self {
        Self {
            group,
            align: HoverSlotAlign::Start,
            actions: actions.into_view(),
            test_id: None,
        }
    }

    pub fn align(mut self, align: HoverSlotAlign) -> Self {
        self.align = align;
        self
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let justify = match self.align {
            HoverSlotAlign::Start => JustifyContent::Start,
            HoverSlotAlign::End => JustifyContent::End,
        };
        let mut slot = row()
            .w(rel(1.0))
            .h(HOVER_ACTION_HEIGHT)
            .shrink(0.0)
            .align(AlignItems::Center)
            .justify(justify)
            .gap_1()
            .select_none()
            .motion_color()
            .opacity(0.0)
            .pointer_events_none()
            .group_hover(self.group, |s| {
                s.opacity(1.0).style(StyleProp::PointerEvents(true))
            })
            .focus_within(|s| s.opacity(1.0).style(StyleProp::PointerEvents(true)))
            .when(When::Touch, |s| s.display(Display::None))
            .child(self.actions);
        if let Some(id) = self.test_id {
            slot = slot.test_id(id);
        }
        slot
    }
}

impl IntoView for HoverActionSlot {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}
