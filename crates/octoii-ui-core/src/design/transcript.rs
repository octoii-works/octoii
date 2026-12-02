//! Thread Stream visual primitives (CommonMark + Directives + Generative UI + Plan B Timeline):
//! - [`CollapsibleUserBubble`] (right-aligned soft rounded bubble with auto-collapse fade gradient)
//! - [`TimelineMilestone`] & [`StepInlineDiff`] (Plan B calm chronological timeline + perceptually balanced word-level step diff)
//! - [`WorkingShimmerLine`] (live working tail with zero-halo Metal text shimmer)
//! - [`CodeBlockSurface`] (seamless syntax-highlighted code block with subtle top-rim sheen, hover Copy & long-block collapse)
//! - CommonMark & Directives: [`EditorialTable`] (open typographic), [`InlineCallout`] (de-boxed airy tint),
//!   [`InlineDetails`], [`GenerativeViewCard`], [`artifact_document_chip`] (compact shrink-fit + live shimmer),
//!   [`inline_link_pill`], [`external_link`], [`footnote_pill`], [`thematic_break`],
//!   [`math_block`], [`liquid_glass_selection_bar`], [`jump_to_latest_pill`], [`assistant_turn_footer`].

use octara::{
    model::theme::{linear_color_stop, linear_gradient},
    prelude::*,
    view::Rich,
};
use octara_icons as icons;

use crate::design::{
    PressHandler,
    code::source_lines,
    gpu::{apply_liquid_glass_pill, text_shimmer_overlay},
    motion::{interactive_chrome, interactive_hand},
    primitives::IconAction,
    stream::{DiffStat, mono_meta},
};

/// Right-aligned soft rounded user bubble (`16 px` radius, zero border, `SurfaceElevated`),
/// supporting automatic collapse with a smooth bottom fade gradient for long prompts.
pub struct CollapsibleUserBubble {
    content: View,
    max_width_ratio: f32,
    collapsed: bool,
    collapsed_max_height: f32,
    hidden_lines_hint: Option<String>,
    on_toggle: Option<PressHandler>,
    test_id: Option<String>,
}

impl CollapsibleUserBubble {
    pub fn new(content: impl IntoView) -> Self {
        Self {
            content: content.into_view(),
            max_width_ratio: 0.72,
            collapsed: false,
            collapsed_max_height: 124.0,
            hidden_lines_hint: None,
            on_toggle: None,
            test_id: None,
        }
    }

    pub fn max_width_ratio(mut self, ratio: f32) -> Self {
        self.max_width_ratio = ratio;
        self
    }

    pub fn collapsed(mut self, collapsed: bool) -> Self {
        self.collapsed = collapsed;
        self
    }

    pub fn collapsed_max_height(mut self, px: f32) -> Self {
        self.collapsed_max_height = px;
        self
    }

    pub fn hidden_lines_hint(mut self, hint: impl Into<String>) -> Self {
        self.hidden_lines_hint = Some(hint.into());
        self
    }

    pub fn on_toggle(mut self, handler: impl Fn(&mut WriteCx<'_>) + 'static) -> Self {
        self.on_toggle = Some(Box::new(handler));
        self
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let mut body = col().w(rel(1.0)).min_w(0.0).gap(6.0).child(self.content);

        if self.collapsed {
            body = body
                .max_h(self.collapsed_max_height)
                .overflow_y(Overflow::Hidden);
        }

        let mut bubble = col()
            .position(Position::Relative)
            .min_w(0.0)
            .max_w(rel(self.max_width_ratio))
            .rounded(16.0)
            .px(14.0)
            .py(10.0)
            .border(0.0)
            .bg(ColorToken::SurfaceElevated)
            .overflow_x(Overflow::Hidden)
            .overflow_y(Overflow::Hidden)
            .child(body);

        if self.collapsed {
            let label = self.hidden_lines_hint.unwrap_or_else(|| "Show more".into());
            let mut trigger = interactive_hand(
                row()
                    .px(6.0)
                    .h(22.0)
                    .gap(4.0)
                    .align(AlignItems::Center)
                    .rounded(Radius::Full)
                    .text_color(ColorToken::TextMuted)
                    .when(State::HOVER, |s| {
                        s.bg(ColorToken::SurfaceHover).text_color(ColorToken::Text)
                    })
                    .child(text(label).text_xs().text_weight(500))
                    .child(icon(icons::CARET_DOWN.into()).size(12.0).a11y_hidden()),
            );
            if let Some(on_toggle) = self.on_toggle {
                trigger = trigger
                    .role(Role::Button)
                    .focusable()
                    .on_press(move |w| on_toggle(w));
            }
            let fade_veil = row()
                .position(Position::Absolute)
                .left(0.0)
                .right(0.0)
                .bottom(0.0)
                .h(62.0)
                .pb(6.0)
                .px(12.0)
                .align(AlignItems::End)
                .justify(JustifyContent::End)
                .bg(linear_gradient(
                    180.0,
                    linear_color_stop(ColorToken::SurfaceElevated.alpha(0.0), 0.0),
                    linear_color_stop(ColorToken::SurfaceElevated, 0.56),
                ))
                .child(trigger);
            bubble = bubble.child(fade_veil);
        }

        if let Some(id) = self.test_id {
            bubble = bubble.test_id(id);
        }
        bubble
    }
}

impl IntoView for CollapsibleUserBubble {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Line classification for [`StepInlineDiff`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StepDiffKind {
    Context,
    Added,
    Removed,
}

/// Single line inside a step-level chronological [`StepInlineDiff`].
#[derive(Clone, Debug)]
pub struct StepDiffLine {
    pub line_no: Option<u32>,
    pub kind: StepDiffKind,
    pub text: String,
    /// Optional intra-line changed token emphasized inside the row.
    pub highlight: Option<String>,
}

impl StepDiffLine {
    pub fn context(line_no: u32, text: impl Into<String>) -> Self {
        Self {
            line_no: Some(line_no),
            kind: StepDiffKind::Context,
            text: text.into(),
            highlight: None,
        }
    }

    pub fn added(line_no: u32, text: impl Into<String>) -> Self {
        Self {
            line_no: Some(line_no),
            kind: StepDiffKind::Added,
            text: text.into(),
            highlight: None,
        }
    }

    pub fn removed(line_no: u32, text: impl Into<String>) -> Self {
        Self {
            line_no: Some(line_no),
            kind: StepDiffKind::Removed,
            text: text.into(),
            highlight: None,
        }
    }

    /// Marks the exact changed substring for subtle word-level emphasis.
    pub fn with_highlight(mut self, token: impl Into<String>) -> Self {
        self.highlight = Some(token.into());
        self
    }
}

/// Perceptually balanced borderless step-level inline diff:
/// - Calibrated linear-light fills (`1.4%` Dark / `8.5%` Light) for Light/Dark visual parity
/// - Subtle intra-line token highlight so changed characters stand out without heavy stripes
/// - Real syntax highlighting via `source_lines` + whisper Metal top-rim slab sheen.
pub struct StepInlineDiff {
    language: String,
    lines: Vec<StepDiffLine>,
    truncated_more: Option<usize>,
    on_show_more: Option<PressHandler>,
    on_open_changes: Option<PressHandler>,
}

impl StepInlineDiff {
    pub fn new(language: impl Into<String>, lines: Vec<StepDiffLine>) -> Self {
        Self {
            language: language.into(),
            lines,
            truncated_more: None,
            on_show_more: None,
            on_open_changes: None,
        }
    }

    pub fn truncated_more(mut self, remaining: usize) -> Self {
        self.truncated_more = (remaining > 0).then_some(remaining);
        self
    }

    pub fn on_show_more(mut self, handler: impl Fn(&mut WriteCx<'_>) + 'static) -> Self {
        self.on_show_more = Some(Box::new(handler));
        self
    }

    pub fn on_open_changes(mut self, handler: impl Fn(&mut WriteCx<'_>) + 'static) -> Self {
        self.on_open_changes = Some(Box::new(handler));
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let joined = self
            .lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let highlighted = source_lines(&joined, &self.language);

        let mut list = col().w(rel(1.0)).min_w(0.0).py(6.0);
        for (idx, line) in self.lines.into_iter().enumerate() {
            let (marker, marker_color) = match line.kind {
                StepDiffKind::Context => (" ", ColorToken::TextSubtle),
                StepDiffKind::Added => ("+", ColorToken::Success),
                StepDiffKind::Removed => ("−", ColorToken::Danger),
            };
            let mut r = row()
                .w(rel(1.0))
                .min_w(0.0)
                .h(20.0)
                .pr(10.0)
                .gap(6.0)
                .align(AlignItems::Center);
            r = match line.kind {
                StepDiffKind::Context => r,
                StepDiffKind::Added => r
                    .light(|s| s.bg(ColorToken::Success.alpha(0.145)))
                    .dark(|s| s.bg(ColorToken::Success.alpha(0.015))),
                StepDiffKind::Removed => r
                    .light(|s| s.bg(ColorToken::Danger.alpha(0.125)))
                    .dark(|s| s.bg(ColorToken::Danger.alpha(0.015))),
            };

            let leading_bar = match line.kind {
                StepDiffKind::Context => el().w(2.0).h(rel(1.0)).shrink(0.0).a11y_hidden(),
                StepDiffKind::Added => el()
                    .w(2.0)
                    .h(rel(1.0))
                    .shrink(0.0)
                    .light(|s| s.bg(ColorToken::Success.alpha(0.65)))
                    .dark(|s| s.bg(ColorToken::Success.alpha(0.32)))
                    .a11y_hidden(),
                StepDiffKind::Removed => el()
                    .w(2.0)
                    .h(rel(1.0))
                    .shrink(0.0)
                    .light(|s| s.bg(ColorToken::Danger.alpha(0.60)))
                    .dark(|s| s.bg(ColorToken::Danger.alpha(0.32)))
                    .a11y_hidden(),
            };

            let num = line.line_no.map_or_else(String::new, |n| n.to_string());
            let code_el = if let Some(token) = line.highlight.as_deref()
                && let Some(pos) = line.text.find(token)
            {
                let before = line.text[..pos].to_owned();
                let mid = token.to_owned();
                let after = line.text[pos + token.len()..].to_owned();
                let mut mid_el = text(mid)
                    .px(2.0)
                    .rounded(2.0)
                    .text_family(FontFamilyToken::Mono)
                    .text_size(11.5)
                    .line_height(LineHeight::Relative(1.45))
                    .text_color(ColorToken::Text);
                mid_el = match line.kind {
                    StepDiffKind::Added => mid_el
                        .light(|s| s.bg(ColorToken::Success.alpha(0.28)))
                        .dark(|s| s.bg(ColorToken::Success.alpha(0.065))),
                    StepDiffKind::Removed => mid_el
                        .light(|s| s.bg(ColorToken::Danger.alpha(0.24)))
                        .dark(|s| s.bg(ColorToken::Danger.alpha(0.065))),
                    StepDiffKind::Context => mid_el,
                };
                row()
                    .grow(1.0)
                    .min_w(0.0)
                    .align(AlignItems::Center)
                    .overflow_x(Overflow::Hidden)
                    .child(
                        text(before)
                            .text_family(FontFamilyToken::Mono)
                            .text_size(11.5)
                            .line_height(LineHeight::Relative(1.45))
                            .text_color(ColorToken::Text.alpha(0.84)),
                    )
                    .child(mid_el)
                    .child(
                        text(after)
                            .text_family(FontFamilyToken::Mono)
                            .text_size(11.5)
                            .line_height(LineHeight::Relative(1.45))
                            .text_color(ColorToken::Text.alpha(0.84)),
                    )
            } else {
                let code_rich = highlighted
                    .get(idx)
                    .cloned()
                    .unwrap_or_else(|| Rich::from(line.text));
                let mut t = text(code_rich)
                    .grow(1.0)
                    .min_w(0.0)
                    .text_family(FontFamilyToken::Mono)
                    .text_size(11.5)
                    .line_height(LineHeight::Relative(1.45))
                    .max_lines(1)
                    .text_overflow(TextOverflow::Ellipsis);
                if line.kind == StepDiffKind::Context {
                    t = t.opacity(0.62);
                } else if line.kind == StepDiffKind::Removed {
                    t = t.opacity(0.82);
                }
                t
            };

            list = list.child(
                r.child(leading_bar)
                    .child(
                        text(num)
                            .w(28.0)
                            .shrink(0.0)
                            .text_align(TextAlign::Right)
                            .text_family(FontFamilyToken::Mono)
                            .tabular_nums(true)
                            .text_size(11.0)
                            .text_color(ColorToken::TextSubtle.alpha(0.72))
                            .select_none(),
                    )
                    .child(
                        text(marker)
                            .w(10.0)
                            .shrink(0.0)
                            .text_family(FontFamilyToken::Mono)
                            .text_size(11.5)
                            .text_color(marker_color.alpha(0.75))
                            .select_none(),
                    )
                    .child(code_el),
            );
        }

        let mut card = col()
            .w(rel(1.0))
            .min_w(0.0)
            .rounded_lg()
            .border(0.0)
            .bg(ColorToken::SurfaceElevated)
            .overflow_x(Overflow::Hidden)
            .overflow_y(Overflow::Hidden)
            .child(list);

        if let Some(remaining) = self.truncated_more {
            let mut more_btn = interactive_hand(
                text(format!("Show {remaining} more lines"))
                    .text_xs()
                    .text_color(ColorToken::TextMuted)
                    .when(State::HOVER, |s| s.text_color(ColorToken::Text)),
            );
            if let Some(handler) = self.on_show_more {
                more_btn = more_btn
                    .role(Role::Button)
                    .focusable()
                    .on_press(move |w| handler(w));
            }
            let mut open_btn = interactive_hand(
                text("Open in Changes")
                    .text_xs()
                    .text_weight(500)
                    .text_color(ColorToken::TextMuted)
                    .when(State::HOVER, |s| s.text_color(ColorToken::Accent)),
            );
            if let Some(handler) = self.on_open_changes {
                open_btn = open_btn
                    .role(Role::Button)
                    .focusable()
                    .on_press(move |w| handler(w));
            }
            card = card.child(
                row()
                    .w(rel(1.0))
                    .h(26.0)
                    .px(12.0)
                    .align(AlignItems::Center)
                    .justify(JustifyContent::SpaceBetween)
                    .bg(ColorToken::SurfaceHover.alpha(0.26))
                    .child(more_btn)
                    .child(open_btn),
            );
        }

        col()
            .w(rel(1.0))
            .min_w(0.0)
            .pl(16.0)
            .pt(4.0)
            .pb(4.0)
            .child(card)
    }
}

impl IntoView for StepInlineDiff {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Visual role of a Plan B chronological timeline milestone row.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TimelineMilestoneKind {
    Explored,
    Edited,
    Command,
    CommandRetried,
}

/// Plan B ultra-light single-line chronological timeline milestone (`24 px` height,
/// zero border, zero static `↗` clutter — `Changes` action reveals only on hover).
pub struct TimelineMilestone {
    kind: TimelineMilestoneKind,
    verb: String,
    target: Option<String>,
    detail: Option<String>,
    diff_stat: Option<(u64, u64)>,
    expanded: bool,
    expanded_body: Option<View>,
    show_open_changes: bool,
    on_press: Option<PressHandler>,
    on_open_changes: Option<PressHandler>,
    test_id: Option<String>,
}

impl TimelineMilestone {
    pub fn explored(summary: impl Into<String>) -> Self {
        Self::new(TimelineMilestoneKind::Explored, summary)
    }

    pub fn edited(path: impl Into<String>, added: u64, removed: u64) -> Self {
        Self {
            verb: "Edited".into(),
            target: Some(path.into()),
            diff_stat: Some((added, removed)),
            show_open_changes: true,
            ..Self::new(TimelineMilestoneKind::Edited, "Edited")
        }
    }

    pub fn command(command: impl Into<String>, summary: impl Into<String>) -> Self {
        Self {
            verb: "Ran".into(),
            target: Some(command.into()),
            detail: Some(summary.into()),
            ..Self::new(TimelineMilestoneKind::Command, "Ran")
        }
    }

    pub fn command_retried(command: impl Into<String>, summary: impl Into<String>) -> Self {
        Self {
            verb: "Ran".into(),
            target: Some(command.into()),
            detail: Some(summary.into()),
            ..Self::new(TimelineMilestoneKind::CommandRetried, "Ran")
        }
    }

    fn new(kind: TimelineMilestoneKind, verb: impl Into<String>) -> Self {
        Self {
            kind,
            verb: verb.into(),
            target: None,
            detail: None,
            diff_stat: None,
            expanded: false,
            expanded_body: None,
            show_open_changes: false,
            on_press: None,
            on_open_changes: None,
            test_id: None,
        }
    }

    pub fn test_id(mut self, id: impl Into<String>) -> Self {
        self.test_id = Some(id.into());
        self
    }

    pub fn expanded(mut self, expanded: bool) -> Self {
        self.expanded = expanded;
        self
    }

    pub fn body(mut self, body: impl IntoView) -> Self {
        self.expanded_body = Some(body.into_view());
        self
    }

    pub fn on_press(mut self, handler: impl Fn(&mut WriteCx<'_>) + 'static) -> Self {
        self.on_press = Some(Box::new(handler));
        self
    }

    pub fn on_open_changes(mut self, handler: impl Fn(&mut WriteCx<'_>) + 'static) -> Self {
        self.on_open_changes = Some(Box::new(handler));
        self
    }

    #[ui]
    pub fn build(self) -> El {
        const ROW_GROUP: &str = "timeline-milestone-row";
        let icon_id = if self.expanded {
            icons::CARET_DOWN
        } else {
            icons::CARET_RIGHT
        };
        let glyph = icon(icon_id.into())
            .size(12.0)
            .text_color(ColorToken::TextSubtle)
            .into_view();

        let mut header = row()
            .group(ROW_GROUP)
            .w(rel(1.0))
            .min_w(0.0)
            .h(24.0)
            .gap(6.0)
            .align(AlignItems::Center)
            .select_none()
            .text_color(ColorToken::TextMuted)
            .when(State::HOVER, |s| s.text_color(ColorToken::Text))
            .child(
                row()
                    .w(12.0)
                    .h(12.0)
                    .shrink(0.0)
                    .align(AlignItems::Center)
                    .justify(JustifyContent::Center)
                    .a11y_hidden()
                    .child(glyph),
            );

        header = header.child(
            text(self.verb)
                .text_xs()
                .text_weight(500)
                .text_color(ColorToken::TextMuted)
                .shrink(0.0),
        );

        if let Some(target) = self.target {
            header = header.child(
                text(target)
                    .text_family(FontFamilyToken::Mono)
                    .text_xs()
                    .text_color(if self.kind == TimelineMilestoneKind::Edited {
                        ColorToken::Text
                    } else {
                        ColorToken::TextMuted
                    })
                    .shrink(1.0)
                    .min_w(0.0)
                    .max_lines(1)
                    .text_overflow(TextOverflow::Ellipsis),
            );
        }

        if let Some((added, removed)) = self.diff_stat {
            header = header.child(DiffStat::new(added, removed).build());
        }

        if let Some(detail) = self.detail {
            let detail_el = text(detail)
                .text_xs()
                .text_color(if self.kind == TimelineMilestoneKind::CommandRetried {
                    ColorToken::TextMuted
                } else {
                    ColorToken::TextSubtle
                })
                .shrink(0.0);
            header = header
                .child(mono_meta("·").text_color(ColorToken::TextSubtle))
                .child(detail_el);
        }

        header = header.child(el().grow(1.0));

        // Clean right edge at rest — "Changes" opens on hover only (zero static ↗ clutter).
        if self.show_open_changes {
            let mut open = interactive_hand(
                text("Changes")
                    .text_xs()
                    .text_color(ColorToken::TextSubtle)
                    .px(6.0)
                    .py(2.0)
                    .rounded_sm()
                    .opacity(0.0)
                    .group_hover(ROW_GROUP, |s| s.opacity(1.0))
                    .when(State::HOVER, |s| {
                        s.bg(ColorToken::SurfaceHover).text_color(ColorToken::Text)
                    }),
            );
            if let Some(handler) = self.on_open_changes {
                open = open
                    .role(Role::Button)
                    .focusable()
                    .on_press(move |w| handler(w));
            }
            header = header.child(open);
        }

        if let Some(on_press) = self.on_press {
            header = interactive_hand(header)
                .role(Role::Button)
                .focusable()
                .on_press(move |w| on_press(w));
        } else {
            header = interactive_chrome(header);
        }

        if let Some(id) = self.test_id {
            header = header.test_id(id);
        }

        let mut container = col().w(rel(1.0)).min_w(0.0).child(header);
        if self.expanded
            && let Some(body) = self.expanded_body
        {
            container = container.child(body);
        }
        container
    }
}

impl IntoView for TimelineMilestone {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Live active working tail with zero-halo Metal text shimmer (`✦ Verifying... · 8s · esc to interrupt`).
pub struct WorkingShimmerLine {
    status: String,
    elapsed: Option<String>,
    surface_color: Color,
    static_phase: Option<f32>,
}

impl WorkingShimmerLine {
    pub fn new(status: impl Into<String>, surface_color: Color) -> Self {
        Self {
            status: status.into(),
            elapsed: None,
            surface_color,
            static_phase: None,
        }
    }

    pub fn elapsed(mut self, elapsed: impl Into<String>) -> Self {
        self.elapsed = Some(elapsed.into());
        self
    }

    pub fn static_phase(mut self, phase: f32) -> Self {
        self.static_phase = Some(phase);
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let mut line = row()
            .position(Position::Relative)
            .align(AlignItems::Center)
            .gap(6.0)
            .py(2.0)
            .select_none()
            .child(
                icon(icons::SPARKLE.filled())
                    .size(12.0)
                    .text_color(ColorToken::TextMuted)
                    .a11y_hidden(),
            )
            .child(
                text(self.status)
                    .text_xs()
                    .text_weight(500)
                    .text_color(ColorToken::Text),
            );
        if let Some(elapsed) = self.elapsed {
            line = line.child(mono_meta(elapsed));
        }
        line.child(text_shimmer_overlay(self.surface_color, self.static_phase))
    }
}

impl IntoView for WorkingShimmerLine {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Seamless borderless single-tone code block (`SurfaceElevated`) with whisper Metal top-rim
/// slab sheen, real syntax highlighting, subtle top-left language label, hover-revealed Copy,
/// and optional bottom fade truncation for long blocks.
pub struct CodeBlockSurface {
    language: String,
    code: String,
    show_copy_visible: bool,
    copied: bool,
    truncated_more: Option<usize>,
    on_copy: Option<PressHandler>,
}

impl CodeBlockSurface {
    pub fn new(language: impl Into<String>, code: impl Into<String>) -> Self {
        Self {
            language: language.into(),
            code: code.into(),
            show_copy_visible: false,
            copied: false,
            truncated_more: None,
            on_copy: None,
        }
    }

    pub fn preview_hovered(mut self, hovered: bool) -> Self {
        self.show_copy_visible = hovered;
        self
    }

    pub fn copied(mut self, copied: bool) -> Self {
        self.copied = copied;
        self
    }

    pub fn truncated_more(mut self, remaining: usize) -> Self {
        self.truncated_more = (remaining > 0).then_some(remaining);
        self
    }

    pub fn on_copy(mut self, handler: impl Fn(&mut WriteCx<'_>) + 'static) -> Self {
        self.on_copy = Some(Box::new(handler));
        self
    }

    #[ui]
    pub fn build(self) -> El {
        const GROUP: &str = "code-block-surface";
        let copy_glyph = if self.copied {
            icons::CHECK
        } else {
            icons::COPY
        };
        let mut copy_btn = IconAction::ghost(copy_glyph, "Copy code")
            .size(24.0)
            .icon_size(14.0)
            .cursor(CursorStyle::PointingHand);
        if let Some(on_copy) = self.on_copy {
            copy_btn = copy_btn.on_press(move |w| on_copy(w));
        }
        let mut copy_wrap = copy_btn.build();
        if self.copied {
            copy_wrap = copy_wrap.text_color(ColorToken::Text);
        }
        if !self.show_copy_visible {
            copy_wrap = copy_wrap
                .opacity(0.0)
                .group_hover(GROUP, |s| s.opacity(1.0))
                .focus_within(|s| s.opacity(1.0));
        }

        let lines = source_lines(&self.code, &self.language);
        let mut code_col = col().w(rel(1.0)).min_w(0.0);
        for line in lines {
            code_col = code_col.child(
                text(line)
                    .text_family(FontFamilyToken::Mono)
                    .text_size(12.0)
                    .line_height(LineHeight::Relative(1.50)),
            );
        }

        let mut card = col()
            .group(GROUP)
            .position(Position::Relative)
            .w(rel(1.0))
            .min_w(0.0)
            .rounded_lg()
            .border(0.0)
            .bg(ColorToken::SurfaceElevated)
            .overflow_x(Overflow::Hidden)
            .overflow_y(Overflow::Hidden)
            .px(14.0)
            .py(10.0)
            .gap(6.0)
            .child(
                row()
                    .w(rel(1.0))
                    .h(20.0)
                    .align(AlignItems::Center)
                    .justify(JustifyContent::SpaceBetween)
                    .child(mono_meta(self.language).text_color(ColorToken::TextSubtle))
                    .child(copy_wrap),
            )
            .child(code_col);

        if let Some(remaining) = self.truncated_more {
            card = card.child(
                row()
                    .w(rel(1.0))
                    .pt(4.0)
                    .align(AlignItems::Center)
                    .justify(JustifyContent::SpaceBetween)
                    .child(interactive_hand(
                        text(format!("Show {remaining} more lines"))
                            .text_xs()
                            .text_color(ColorToken::TextMuted)
                            .when(State::HOVER, |s| s.text_color(ColorToken::Text)),
                    )),
            );
        }
        card
    }
}

impl IntoView for CodeBlockSurface {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Floating Liquid Glass `[ Cite  Copy ]` selection bar.
#[ui]
pub fn liquid_glass_selection_bar(
    on_cite: Option<PressHandler>,
    on_copy: Option<PressHandler>,
) -> El {
    let mut cite = interactive_hand(
        row()
            .h(24.0)
            .px(8.0)
            .gap(4.0)
            .align(AlignItems::Center)
            .rounded(Radius::Full)
            .text_color(ColorToken::Text)
            .when(State::HOVER, |s| s.bg(ColorToken::SurfaceHover.alpha(0.65)))
            .child(icon(icons::QUOTES.into()).size(12.0).a11y_hidden())
            .child(text("Cite").text_xs().text_weight(500)),
    );
    if let Some(handler) = on_cite {
        cite = cite
            .role(Role::Button)
            .focusable()
            .on_press(move |w| handler(w));
    }

    let mut copy = interactive_hand(
        row()
            .h(24.0)
            .px(8.0)
            .gap(4.0)
            .align(AlignItems::Center)
            .rounded(Radius::Full)
            .text_color(ColorToken::Text)
            .when(State::HOVER, |s| s.bg(ColorToken::SurfaceHover.alpha(0.65)))
            .child(icon(icons::COPY.into()).size(12.0).a11y_hidden())
            .child(text("Copy").text_xs().text_weight(500)),
    );
    if let Some(handler) = on_copy {
        copy = copy
            .role(Role::Button)
            .focusable()
            .on_press(move |w| handler(w));
    }

    apply_liquid_glass_pill(
        row()
            .h(30.0)
            .px(4.0)
            .gap(2.0)
            .align(AlignItems::Center)
            .rounded(Radius::Full)
            .border(0.0)
            .shadow_md()
            .select_none()
            .motion_snappy(),
    )
    .child(cite)
    .child(copy)
}

/// Floating `↓ Jump to latest` pill anchored above the composer when scrolled up.
/// Uses a lightweight elevated surface (no `BackdropFilter`) so scrolling underneath stays 60 Hz.
#[ui]
pub fn jump_to_latest_pill(on_press: Option<PressHandler>) -> El {
    let mut pill = row()
        .h(30.0)
        .px(12.0)
        .gap(6.0)
        .align(AlignItems::Center)
        .rounded(Radius::Full)
        .bg(ColorToken::SurfaceElevated)
        .border(1.0)
        .border_color(ColorToken::BorderSubtle)
        .shadow_md()
        .select_none()
        .cursor(CursorStyle::PointingHand)
        .motion_snappy()
        .child(
            icon(icons::ARROW_DOWN.into())
                .size(12.0)
                .text_color(ColorToken::TextMuted)
                .a11y_hidden(),
        )
        .child(
            text("Jump to latest")
                .text_xs()
                .text_weight(500)
                .text_color(ColorToken::Text),
        );
    if let Some(handler) = on_press {
        pill = pill
            .role(Role::Button)
            .focusable()
            .on_press(move |w| handler(w));
    }
    pill
}

/// Reserved `22 px` assistant turn hover action row (`Copy`, `Fork`, optional `Retry`
/// on the left; whisper-quiet model & elapsed mono metadata on the right).
#[ui]
pub fn assistant_turn_footer(copied: bool, show_retry: bool, meta: Option<&str>) -> El {
    let copy_glyph = if copied { icons::CHECK } else { icons::COPY };
    let mut copy_btn = IconAction::ghost(copy_glyph, "Copy reply")
        .size(22.0)
        .icon_size(14.0)
        .cursor(CursorStyle::PointingHand)
        .build();
    if copied {
        copy_btn = copy_btn.text_color(ColorToken::Text);
    }

    let mut left = row()
        .align(AlignItems::Center)
        .gap(2.0)
        .child(copy_btn)
        .child(
            IconAction::ghost(icons::GIT_BRANCH, "Fork thread")
                .size(22.0)
                .icon_size(14.0)
                .cursor(CursorStyle::PointingHand),
        );
    if show_retry {
        left = left.child(
            IconAction::ghost(icons::ARROW_CLOCKWISE, "Retry turn")
                .size(22.0)
                .icon_size(14.0)
                .cursor(CursorStyle::PointingHand),
        );
    }

    let mut bar = row()
        .w(rel(1.0))
        .h(22.0)
        .align(AlignItems::Center)
        .justify(JustifyContent::SpaceBetween)
        .select_none()
        .child(left);
    if let Some(meta) = meta {
        bar = bar.child(mono_meta(meta).text_color(ColorToken::TextSubtle));
    }
    bar
}

/// Tone for a de-boxed `:::callout{tone="note|tip|warning"}` directive block.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CalloutTone {
    Note,
    Tip,
    Warning,
}

/// Airy, de-boxed `:::callout` directive (`SurfaceElevated @ 42%` subtle veil + `14 px` leading
/// Phosphor icon — no heavy dark slab and zero thick side bar).
pub struct InlineCallout {
    tone: CalloutTone,
    title: Option<String>,
    body: String,
}

impl InlineCallout {
    pub fn new(tone: CalloutTone, body: impl Into<String>) -> Self {
        Self {
            tone,
            title: None,
            body: body.into(),
        }
    }

    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let (glyph, icon_color) = match self.tone {
            CalloutTone::Note => (icons::INFO, ColorToken::TextMuted),
            CalloutTone::Tip => (icons::LIGHTBULB, ColorToken::Accent),
            CalloutTone::Warning => (icons::WARNING, ColorToken::Warning),
        };
        let mut text_col = col().grow(1.0).min_w(0.0).gap(2.0);
        if let Some(title) = self.title {
            text_col = text_col.child(
                text(title)
                    .text_size(12.5)
                    .text_weight(600)
                    .text_color(ColorToken::Text),
            );
        }
        text_col = text_col.child(
            text(self.body)
                .text_size(12.5)
                .line_height(LineHeight::Relative(1.50))
                .text_color(ColorToken::TextMuted),
        );

        row()
            .w(rel(1.0))
            .min_w(0.0)
            .px(12.0)
            .py(10.0)
            .gap(10.0)
            .align(AlignItems::Start)
            .rounded_lg()
            .border(0.0)
            .light(|s| s.bg(ColorToken::SurfaceElevated.alpha(0.75)))
            .dark(|s| s.bg(ColorToken::SurfaceElevated.alpha(0.45)))
            .child(
                row()
                    .h(18.0)
                    .align(AlignItems::Center)
                    .shrink(0.0)
                    .a11y_hidden()
                    .child(icon(glyph.into()).size(14.0).text_color(icon_color)),
            )
            .child(text_col)
    }
}

impl IntoView for InlineCallout {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Explicit collapsible `:::details{title="..."}` appendix (`▸` / `▾`, expanding via pure
/// `16 px` indentation, zero vertical rail and zero outer box).
pub struct InlineDetails {
    title: String,
    expanded: bool,
    body: Option<View>,
    on_press: Option<PressHandler>,
}

impl InlineDetails {
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            expanded: false,
            body: None,
            on_press: None,
        }
    }

    pub fn expanded(mut self, expanded: bool) -> Self {
        self.expanded = expanded;
        self
    }

    pub fn body(mut self, body: impl IntoView) -> Self {
        self.body = Some(body.into_view());
        self
    }

    pub fn on_press(mut self, handler: impl Fn(&mut WriteCx<'_>) + 'static) -> Self {
        self.on_press = Some(Box::new(handler));
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let caret = if self.expanded {
            icons::CARET_DOWN
        } else {
            icons::CARET_RIGHT
        };
        let mut header = interactive_hand(
            row()
                .w(rel(1.0))
                .h(24.0)
                .gap(6.0)
                .align(AlignItems::Center)
                .select_none()
                .text_color(ColorToken::TextMuted)
                .when(State::HOVER, |s| s.text_color(ColorToken::Text))
                .child(
                    icon(caret.into())
                        .size(12.0)
                        .text_color(ColorToken::TextSubtle)
                        .a11y_hidden(),
                )
                .child(text(self.title).text_size(12.5).text_weight(500)),
        );
        if let Some(on_press) = self.on_press {
            header = header
                .role(Role::Button)
                .focusable()
                .on_press(move |w| on_press(w));
        }
        let mut stack = col().w(rel(1.0)).min_w(0.0).child(header);
        if self.expanded
            && let Some(body) = self.body
        {
            stack = stack.child(col().w(rel(1.0)).min_w(0.0).pl(18.0).pt(4.0).child(body));
        }
        stack
    }
}

impl IntoView for InlineDetails {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Inline Generative UI `:::view{id="..."}` container (`octara.scene/2` `ScenePacket`):
/// borderless `SurfaceElevated` with whisper Metal top-rim sheen and hover-revealed top-right
/// pop-out control (zero static arrow chrome at rest).
pub struct GenerativeViewCard {
    content: View,
    preview_hovered: bool,
    on_pop_out: Option<PressHandler>,
}

impl GenerativeViewCard {
    pub fn new(content: impl IntoView) -> Self {
        Self {
            content: content.into_view(),
            preview_hovered: false,
            on_pop_out: None,
        }
    }

    pub fn preview_hovered(mut self, hovered: bool) -> Self {
        self.preview_hovered = hovered;
        self
    }

    pub fn on_pop_out(mut self, handler: impl Fn(&mut WriteCx<'_>) + 'static) -> Self {
        self.on_pop_out = Some(Box::new(handler));
        self
    }

    #[ui]
    pub fn build(self) -> El {
        const GROUP: &str = "generative-view-card";
        let mut pop_btn = IconAction::ghost(icons::ARROWS_OUT_SIMPLE, "Open in Artifact pane")
            .size(24.0)
            .icon_size(14.0)
            .cursor(CursorStyle::PointingHand);
        if let Some(handler) = self.on_pop_out {
            pop_btn = pop_btn.on_press(move |w| handler(w));
        }
        let mut pop_wrap = pop_btn
            .build()
            .position(Position::Absolute)
            .top(10.0)
            .right(10.0);
        if !self.preview_hovered {
            pop_wrap = pop_wrap
                .opacity(0.0)
                .group_hover(GROUP, |s| s.opacity(1.0))
                .focus_within(|s| s.opacity(1.0));
        }

        col()
            .group(GROUP)
            .position(Position::Relative)
            .w(rel(1.0))
            .min_w(0.0)
            .p(16.0)
            .rounded_xl()
            .border(0.0)
            .bg(ColorToken::SurfaceElevated)
            .overflow_x(Overflow::Hidden)
            .overflow_y(Overflow::Hidden)
            .child(self.content)
            .child(pop_wrap)
    }
}

impl IntoView for GenerativeViewCard {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Compact shrink-fit `:::page` document chip (`📄 Title · 6 sections · v3`) —
/// Compact shrink-fit Artifact Document Chip (e.g. `:::artifact{id="..."}` / `octoii-artifact://`):
/// zero full-width slab box and zero static `↗` clutter; supports zero-halo Metal shimmer
/// on live incremental revisions (`live_surface: Some(surface_color)`).
#[ui]
pub fn artifact_document_chip(
    title: impl Into<String>,
    meta: impl Into<String>,
    live_surface: Option<Color>,
    static_shimmer_phase: Option<f32>,
) -> El {
    let is_live = live_surface.is_some();
    let meta_node = if let Some(surface) = live_surface {
        row()
            .position(Position::Relative)
            .align(AlignItems::Center)
            .child(mono_meta(meta.into()).text_color(ColorToken::Text))
            .child(text_shimmer_overlay(surface, static_shimmer_phase))
    } else {
        row()
            .align(AlignItems::Center)
            .child(mono_meta(meta.into()).text_color(ColorToken::TextSubtle))
    };

    let mut chip_row = row()
        .position(Position::Relative)
        .align_self(AlignItems::Start)
        .h(34.0)
        .px(12.0)
        .gap(8.0)
        .align(AlignItems::Center)
        .rounded_lg()
        .border(0.0)
        .bg(ColorToken::SurfaceElevated)
        .overflow_x(Overflow::Hidden)
        .overflow_y(Overflow::Hidden)
        .when(State::HOVER, |s| s.bg(ColorToken::SurfaceHover))
        .child(
            icon(icons::FILE_TEXT.into())
                .size(14.0)
                .text_color(if is_live {
                    ColorToken::Accent
                } else {
                    ColorToken::TextMuted
                })
                .a11y_hidden(),
        )
        .child(
            text(title.into())
                .text_size(12.5)
                .text_weight(500)
                .text_color(ColorToken::Text)
                .max_lines(1)
                .text_overflow(TextOverflow::Ellipsis),
        );

    if is_live {
        chip_row = chip_row.child(
            el().size(6.0)
                .rounded(Radius::Full)
                .bg(ColorToken::Accent)
                .a11y_hidden(),
        );
    }

    interactive_hand(
        chip_row
            .child(mono_meta("·").text_color(ColorToken::TextSubtle))
            .child(meta_node),
    )
}

/// Link scheme for [`inline_link_pill`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InlineLinkKind {
    File,
    View,
    Thread,
}

/// Airy neutral inline `file://`, `view://`, or `thread://` pill used in prose
/// (light translucent tint so sentences stay fluid, shifting softly to `Accent` on hover).
#[ui]
pub fn inline_link_pill(kind: InlineLinkKind, label: impl Into<String>) -> El {
    let glyph = match kind {
        InlineLinkKind::File => icons::FILE_CODE,
        InlineLinkKind::View => icons::CHART_BAR,
        InlineLinkKind::Thread => icons::CHAT_CIRCLE_TEXT,
    };
    let is_mono = kind == InlineLinkKind::File;
    let mut label_el = text(label.into()).text_size(if is_mono { 11.5 } else { 12.0 });
    if is_mono {
        label_el = label_el.text_family(FontFamilyToken::Mono);
    }
    interactive_hand(
        row()
            .h(20.0)
            .px(6.0)
            .gap(4.0)
            .align(AlignItems::Center)
            .rounded_sm()
            .light(|s| s.bg(ColorToken::SurfaceElevated))
            .dark(|s| s.bg(ColorToken::SurfaceElevated.alpha(0.78)))
            .text_color(ColorToken::Text)
            .when(State::HOVER, |s| {
                s.bg(ColorToken::Accent.alpha(0.12))
                    .text_color(ColorToken::Accent)
            })
            .child(
                icon(glyph.into())
                    .size(12.0)
                    .text_color(ColorToken::TextMuted)
                    .a11y_hidden(),
            )
            .child(label_el),
    )
}

/// Understated external web link (subtle soft underline, zero loud neon blue, zero static `↗`).
#[ui]
pub fn external_link(label: impl Into<String>) -> El {
    interactive_hand(
        col()
            .gap(1.0)
            .text_color(ColorToken::Text)
            .when(State::HOVER, |s| s.text_color(ColorToken::Accent))
            .child(
                text(label.into())
                    .text_size(13.0)
                    .line_height(LineHeight::Relative(1.4)),
            )
            .child(
                el().w(rel(1.0))
                    .h(1.0)
                    .bg(ColorToken::TextSubtle.alpha(0.45))
                    .a11y_hidden(),
            ),
    )
}

/// Inline superscript footnote pill (`[^1]`).
#[ui]
pub fn footnote_pill(index: u32) -> El {
    interactive_hand(
        row()
            .h(16.0)
            .px(4.0)
            .align(AlignItems::Center)
            .justify(JustifyContent::Center)
            .rounded_sm()
            .bg(ColorToken::SurfaceElevated)
            .text_color(ColorToken::TextMuted)
            .when(State::HOVER, |s| {
                s.bg(ColorToken::Accent.alpha(0.14))
                    .text_color(ColorToken::Accent)
            })
            .child(
                text(index.to_string())
                    .text_family(FontFamilyToken::Mono)
                    .tabular_nums(true)
                    .text_size(10.0)
                    .text_weight(600),
            ),
    )
}

/// Feathered horizontal thematic break (`---`) — zero harsh full-width border.
#[ui]
pub fn thematic_break() -> El {
    row()
        .w(rel(1.0))
        .py(8.0)
        .align(AlignItems::Center)
        .justify(JustifyContent::Center)
        .a11y_hidden()
        .child(el().w(rel(0.48)).h(1.0).bg(linear_gradient(
            90.0,
            linear_color_stop(ColorToken::TextSubtle.alpha(0.0), 0.0),
            linear_color_stop(ColorToken::TextSubtle.alpha(0.24), 1.0),
        )))
        .child(el().w(rel(0.48)).h(1.0).bg(linear_gradient(
            90.0,
            linear_color_stop(ColorToken::TextSubtle.alpha(0.24), 0.0),
            linear_color_stop(ColorToken::TextSubtle.alpha(0.0), 1.0),
        )))
}

/// Centered background-free Math / LaTeX display block (`$$...$$`) resting directly on L1 `Surface`.
#[ui]
pub fn math_block(expression: impl Into<String>) -> El {
    row()
        .w(rel(1.0))
        .py(10.0)
        .px(16.0)
        .align(AlignItems::Center)
        .justify(JustifyContent::Center)
        .child(
            text(expression.into())
                .text_family(FontFamilyToken::Mono)
                .text_size(12.5)
                .text_color(ColorToken::Text),
        )
}

/// Column alignment for [`EditorialTable`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TableAlign {
    Left,
    Right,
}

/// Column spec for [`EditorialTable`].
#[derive(Clone, Copy, Debug)]
pub struct TableColumn {
    pub title: &'static str,
    pub width: Option<f32>,
    pub mono: bool,
    pub align: TableAlign,
}

/// Open, de-boxed editorial table rendered directly on L1 `Surface` —
/// zero outer rectangle slab, zero zebra stripes, whisper-quiet hairlines,
/// and right-aligned tabular numerals.
pub struct EditorialTable {
    columns: Vec<TableColumn>,
    rows: Vec<Vec<String>>,
}

impl EditorialTable {
    pub fn new(columns: Vec<TableColumn>, rows: Vec<Vec<String>>) -> Self {
        Self { columns, rows }
    }

    #[ui]
    pub fn build(self) -> El {
        let mut header = row()
            .w(rel(1.0))
            .px(4.0)
            .py(6.0)
            .gap(12.0)
            .align(AlignItems::Center)
            .select_none();

        for col_spec in &self.columns {
            let mut cell = text(col_spec.title)
                .text_size(11.0)
                .text_weight(600)
                .text_color(ColorToken::TextSubtle);
            if col_spec.align == TableAlign::Right {
                cell = cell.text_align(TextAlign::Right);
            }
            cell = match col_spec.width {
                Some(w) => cell.w(w).shrink(0.0),
                None => cell.grow(1.0).min_w(0.0),
            };
            header = header.child(cell);
        }

        let mut stack = col().w(rel(1.0)).min_w(0.0).child(header).child(
            el().w(rel(1.0))
                .h(1.0)
                .light(|s| s.bg(ColorToken::TextSubtle.alpha(0.22)))
                .dark(|s| s.bg(ColorToken::TextSubtle.alpha(0.18)))
                .a11y_hidden(),
        );

        for (row_idx, cells) in self.rows.into_iter().enumerate() {
            if row_idx > 0 {
                stack = stack.child(
                    el().w(rel(1.0))
                        .h(1.0)
                        .light(|s| s.bg(ColorToken::TextSubtle.alpha(0.12)))
                        .dark(|s| s.bg(ColorToken::TextSubtle.alpha(0.09)))
                        .a11y_hidden(),
                );
            }
            let mut r = row()
                .w(rel(1.0))
                .px(4.0)
                .py(8.0)
                .gap(12.0)
                .align(AlignItems::Center);
            for (idx, value) in cells.into_iter().enumerate() {
                let spec = self.columns.get(idx).copied().unwrap_or(TableColumn {
                    title: "",
                    width: None,
                    mono: false,
                    align: TableAlign::Left,
                });
                let mut cell = text(value)
                    .text_size(if spec.mono { 12.0 } else { 12.5 })
                    .text_color(if idx == 0 {
                        ColorToken::Text
                    } else {
                        ColorToken::TextMuted
                    });
                if spec.mono {
                    cell = cell.text_family(FontFamilyToken::Mono).tabular_nums(true);
                }
                if spec.align == TableAlign::Right {
                    cell = cell.text_align(TextAlign::Right);
                }
                cell = match spec.width {
                    Some(w) => cell.w(w).shrink(0.0),
                    None => cell.grow(1.0).min_w(0.0),
                };
                r = r.child(cell);
            }
            stack = stack.child(r);
        }

        stack
    }
}

impl IntoView for EditorialTable {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}
