//! Subagent workers vs. first-class Peer Threads in the Octoii Thread stream.
//!
//! Both primitives are **transparent at rest** on L1 `Surface` (zero heavy card stack)
//! and reveal a soft, borderless ghost-card surface strictly on hover:
//! - **Subagents** (`SubagentWorker`, `SubagentGroupTray`): subordinate helpers owned by
//!   the active turn. Live steps use zero-halo Metal shimmer; `NeedsYou` stays calm and
//!   routes decisions to the unified bottom Action Dock; `2+` concurrent workers group under
//!   a compact timeline header with a whisper-thin vertical guide rail.
//! - **Peer Threads** (`PeerThreadCard`, `thread_migration_notice`, `thread_hover_peek`):
//!   independent durable conversation scopes (`thread.send`, reply, `thread.spawn` fork,
//!   `thread.send(include_output_from)`, `thread.rebind`) styled as editorial dispatches with a `2 px`
//!   leading semantic rule, hover ghost-card reveal, hover-only `Split` pill, and Z2 Metal
//!   Liquid Glass hover preview for inline `thread://` pills.

use octara::prelude::*;
use octara_icons as icons;

use crate::design::{
    PressHandler,
    gpu::{apply_liquid_glass_overlay, text_shimmer_overlay},
    motion::interactive_hand,
    stream::{DiffStat, mono_meta},
};

/// Lifecycle state of a subordinate [`SubagentWorker`].
pub enum SubagentWorkerState {
    /// Actively executing a step (rendered with zero-halo Metal text shimmer).
    Running {
        step: String,
        surface_color: Color,
        static_phase: Option<f32>,
    },
    /// Suspended on an approval or `thread.ask` — decisions surface in the unified Action Dock.
    NeedsYou { note: String },
    /// Completed with a crisp 1-line takeaway.
    Settled { summary: String },
}

/// Subordinate subagent ghost-card: transparent at rest on L1 `Surface`, softly reveals
/// a borderless rounded card plate and secondary `Trace` affordance on hover.
pub struct SubagentWorker {
    title: String,
    meta: String,
    diff_stat: Option<(u64, u64)>,
    state: SubagentWorkerState,
    preview_hovered: bool,
    on_press: Option<PressHandler>,
}

impl SubagentWorker {
    pub fn running(
        title: impl Into<String>,
        meta: impl Into<String>,
        step: impl Into<String>,
        surface_color: Color,
    ) -> Self {
        Self {
            title: title.into(),
            meta: meta.into(),
            diff_stat: None,
            state: SubagentWorkerState::Running {
                step: step.into(),
                surface_color,
                static_phase: None,
            },
            preview_hovered: false,
            on_press: None,
        }
    }

    pub fn needs_you(
        title: impl Into<String>,
        meta: impl Into<String>,
        note: impl Into<String>,
    ) -> Self {
        Self {
            title: title.into(),
            meta: meta.into(),
            diff_stat: None,
            state: SubagentWorkerState::NeedsYou { note: note.into() },
            preview_hovered: false,
            on_press: None,
        }
    }

    pub fn settled(
        title: impl Into<String>,
        meta: impl Into<String>,
        summary: impl Into<String>,
    ) -> Self {
        Self {
            title: title.into(),
            meta: meta.into(),
            diff_stat: None,
            state: SubagentWorkerState::Settled {
                summary: summary.into(),
            },
            preview_hovered: false,
            on_press: None,
        }
    }

    pub fn static_shimmer_phase(mut self, phase: f32) -> Self {
        if let SubagentWorkerState::Running { static_phase, .. } = &mut self.state {
            *static_phase = Some(phase);
        }
        self
    }

    pub fn diff_stat(mut self, added: u64, removed: u64) -> Self {
        self.diff_stat = Some((added, removed));
        self
    }

    /// Forces the hover ghost-card surface visible for static storybook inspection.
    pub fn preview_hovered(mut self, hovered: bool) -> Self {
        self.preview_hovered = hovered;
        self
    }

    pub fn on_press(mut self, handler: impl Fn(&mut WriteCx<'_>) + 'static) -> Self {
        self.on_press = Some(Box::new(handler));
        self
    }

    #[ui]
    pub fn build(self) -> El {
        const GROUP: &str = "subagent-ghost-card";
        let dot_color = match &self.state {
            SubagentWorkerState::Running { .. } => ColorToken::Accent,
            SubagentWorkerState::NeedsYou { .. } => ColorToken::Warning,
            SubagentWorkerState::Settled { .. } => ColorToken::TextSubtle,
        };

        let mut trace_pill = row()
            .h(20.0)
            .px(7.0)
            .align(AlignItems::Center)
            .rounded(Radius::Full)
            .bg(ColorToken::SurfaceHover)
            .child(
                text("Trace")
                    .text_xs()
                    .text_weight(500)
                    .text_color(ColorToken::TextMuted),
            );
        if !self.preview_hovered {
            trace_pill = trace_pill
                .opacity(0.0)
                .group_hover(GROUP, |s| s.opacity(1.0))
                .focus_within(|s| s.opacity(1.0));
        }

        let mut top = row()
            .w(rel(1.0))
            .min_w(0.0)
            .gap(8.0)
            .align(AlignItems::Center)
            .child(
                el().size(6.0)
                    .shrink(0.0)
                    .rounded(Radius::Full)
                    .bg(dot_color)
                    .a11y_hidden(),
            )
            .child(
                text(self.title)
                    .text_size(12.5)
                    .text_weight(500)
                    .text_color(ColorToken::Text)
                    .shrink(1.0)
                    .min_w(0.0)
                    .max_lines(1)
                    .text_overflow(TextOverflow::Ellipsis),
            );

        if let Some((added, removed)) = self.diff_stat {
            top = top.child(DiffStat::new(added, removed).build().opacity(0.72));
        }

        let meta_color = if matches!(self.state, SubagentWorkerState::NeedsYou { .. }) {
            ColorToken::Warning
        } else {
            ColorToken::TextSubtle
        };
        top = top
            .child(el().grow(1.0))
            .child(trace_pill)
            .child(mono_meta(self.meta).text_color(meta_color));

        let detail = match self.state {
            SubagentWorkerState::Running {
                step,
                surface_color,
                static_phase,
            } => row().w(rel(1.0)).pl(14.0).child(
                row()
                    .position(Position::Relative)
                    .align(AlignItems::Center)
                    .child(
                        text(step)
                            .text_size(12.0)
                            .text_color(ColorToken::Text)
                            .max_lines(1)
                            .text_overflow(TextOverflow::Ellipsis),
                    )
                    .child(text_shimmer_overlay(surface_color, static_phase)),
            ),
            SubagentWorkerState::NeedsYou { note } => row().w(rel(1.0)).pl(14.0).child(
                text(note)
                    .grow(1.0)
                    .min_w(0.0)
                    .text_size(12.0)
                    .line_height(LineHeight::Relative(1.45))
                    .text_color(ColorToken::TextMuted)
                    .max_lines(1)
                    .text_overflow(TextOverflow::Ellipsis),
            ),
            SubagentWorkerState::Settled { summary } => row().w(rel(1.0)).pl(14.0).child(
                text(summary)
                    .grow(1.0)
                    .min_w(0.0)
                    .text_size(12.0)
                    .line_height(LineHeight::Relative(1.45))
                    .text_color(ColorToken::TextMuted)
                    .max_lines(1)
                    .text_overflow(TextOverflow::Ellipsis),
            ),
        };

        let mut card = col()
            .group(GROUP)
            .w(rel(1.0))
            .min_w(0.0)
            .px(10.0)
            .py(7.0)
            .gap(3.0)
            .rounded_lg()
            .border(0.0)
            .select_none()
            .motion_color()
            .child(top)
            .child(detail);

        if self.preview_hovered {
            card = card.bg(ColorToken::SurfaceElevated);
        } else {
            card = card.when(State::HOVER, |s| s.bg(ColorToken::SurfaceElevated));
        }

        let mut card = interactive_hand(card);
        if let Some(handler) = self.on_press {
            card = card
                .role(Role::Button)
                .focusable()
                .on_press(move |w| handler(w));
        }
        card
    }
}

impl IntoView for SubagentWorker {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// De-boxed timeline grouping for `2+` concurrent subagents: compact collapsible header +
/// whisper-thin vertical guide rail framing ghost-card workers (zero heavy outer box).
pub struct SubagentGroupTray {
    headline: String,
    summary: String,
    expanded: bool,
    workers: Vec<SubagentWorker>,
}

impl SubagentGroupTray {
    pub fn new(headline: impl Into<String>, summary: impl Into<String>) -> Self {
        Self {
            headline: headline.into(),
            summary: summary.into(),
            expanded: true,
            workers: Vec::new(),
        }
    }

    pub fn expanded(mut self, expanded: bool) -> Self {
        self.expanded = expanded;
        self
    }

    pub fn worker(mut self, worker: SubagentWorker) -> Self {
        self.workers.push(worker);
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let caret = if self.expanded {
            icons::CARET_DOWN
        } else {
            icons::CARET_RIGHT
        };
        let header = interactive_hand(
            row()
                .w(rel(1.0))
                .h(26.0)
                .px(6.0)
                .gap(6.0)
                .align(AlignItems::Center)
                .rounded_md()
                .select_none()
                .motion_color()
                .when(State::HOVER, |s| s.bg(ColorToken::SurfaceHover.alpha(0.50)))
                .child(
                    icon(caret.into())
                        .size(12.0)
                        .text_color(ColorToken::TextSubtle)
                        .a11y_hidden(),
                )
                .child(
                    text(self.headline)
                        .text_size(12.0)
                        .text_weight(600)
                        .text_color(ColorToken::Text),
                )
                .child(mono_meta("·").text_color(ColorToken::TextSubtle))
                .child(mono_meta(self.summary).text_color(ColorToken::TextSubtle)),
        );

        let mut group = col().w(rel(1.0)).min_w(0.0).gap(2.0).child(header);
        if self.expanded {
            let mut list = col().grow(1.0).min_w(0.0).gap(2.0);
            for worker in self.workers {
                list = list.child(worker.build());
            }
            group = group.child(
                row()
                    .w(rel(1.0))
                    .min_w(0.0)
                    .pl(11.0)
                    .gap(8.0)
                    .child(
                        el().w(1.5)
                            .my(6.0)
                            .rounded(Radius::Full)
                            .light(|s| s.bg(ColorToken::TextSubtle.alpha(0.18)))
                            .dark(|s| s.bg(ColorToken::TextSubtle.alpha(0.16)))
                            .a11y_hidden(),
                    )
                    .child(list),
            );
        }
        group
    }
}

impl IntoView for SubagentGroupTray {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Directional relationship for a first-class [`PeerThreadCard`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PeerThreadRelation {
    /// Outbound cross-thread message (`thread.send`).
    SentTo,
    /// Inbound reply / durable wake-up from a peer thread.
    ReplyFrom,
    /// Branched parallel exploration (`thread.spawn({ kind: "fork" })`).
    Forked,
    /// Merged structured result & audit back into this thread (`thread.send({ include_output_from })`).
    MergedBack,
}

impl PeerThreadRelation {
    const fn label(self) -> &'static str {
        match self {
            Self::SentTo => "Sent to",
            Self::ReplyFrom => "Reply from",
            Self::Forked => "Forked",
            Self::MergedBack => "Merged back",
        }
    }

    const fn glyph(self) -> icons::PhosphorIcon {
        match self {
            Self::SentTo => icons::PAPER_PLANE_RIGHT,
            Self::ReplyFrom => icons::ARROW_BEND_DOWN_RIGHT,
            Self::Forked => icons::GIT_FORK,
            Self::MergedBack => icons::GIT_MERGE,
        }
    }
}

/// First-class Peer Thread editorial dispatch (`thread.send`, reply, `thread.spawn` fork,
/// merge-back): zero heavy card box at rest — uses a crisp `2 px` semantic leading
/// rule directly on L1 `Surface`, revealing a whisper-soft ghost-card plate and `Split` pill
/// strictly on hover.
pub struct PeerThreadCard {
    relation: PeerThreadRelation,
    title: String,
    context: String,
    excerpt: String,
    timestamp: Option<String>,
    attachment: Option<String>,
    diff_stat: Option<(u64, u64)>,
    preview_hovered: bool,
    on_open: Option<PressHandler>,
    on_split: Option<PressHandler>,
}

impl PeerThreadCard {
    pub fn new(
        relation: PeerThreadRelation,
        title: impl Into<String>,
        context: impl Into<String>,
        excerpt: impl Into<String>,
    ) -> Self {
        Self {
            relation,
            title: title.into(),
            context: context.into(),
            excerpt: excerpt.into(),
            timestamp: None,
            attachment: None,
            diff_stat: None,
            preview_hovered: false,
            on_open: None,
            on_split: None,
        }
    }

    pub fn timestamp(mut self, ts: impl Into<String>) -> Self {
        self.timestamp = Some(ts.into());
        self
    }

    pub fn attachment(mut self, name: impl Into<String>) -> Self {
        self.attachment = Some(name.into());
        self
    }

    pub fn diff_stat(mut self, added: u64, removed: u64) -> Self {
        self.diff_stat = Some((added, removed));
        self
    }

    /// Forces the hover ghost-card backdrop & `Split` pill visible for storybook inspection.
    pub fn preview_hovered(mut self, hovered: bool) -> Self {
        self.preview_hovered = hovered;
        self
    }

    pub fn on_open(mut self, handler: impl Fn(&mut WriteCx<'_>) + 'static) -> Self {
        self.on_open = Some(Box::new(handler));
        self
    }

    pub fn on_split(mut self, handler: impl Fn(&mut WriteCx<'_>) + 'static) -> Self {
        self.on_split = Some(Box::new(handler));
        self
    }

    #[ui]
    pub fn build(self) -> El {
        const GROUP: &str = "peer-thread-dispatch";
        let is_inbound = matches!(
            self.relation,
            PeerThreadRelation::ReplyFrom | PeerThreadRelation::MergedBack
        );
        let icon_color = if is_inbound {
            ColorToken::Accent
        } else {
            ColorToken::TextMuted
        };

        let mut split_btn = interactive_hand(
            row()
                .h(22.0)
                .px(8.0)
                .gap(4.0)
                .align(AlignItems::Center)
                .rounded(Radius::Full)
                .bg(ColorToken::SurfaceHover)
                .text_color(ColorToken::TextMuted)
                .when(State::HOVER, |s| {
                    s.bg(ColorToken::SurfaceSelected)
                        .text_color(ColorToken::Text)
                })
                .child(icon(icons::COLUMNS.into()).size(12.0).a11y_hidden())
                .child(text("Split").text_xs().text_weight(500)),
        );
        if let Some(handler) = self.on_split {
            split_btn = split_btn
                .role(Role::Button)
                .focusable()
                .on_press(move |w| handler(w));
        }
        if !self.preview_hovered {
            split_btn = split_btn
                .opacity(0.0)
                .group_hover(GROUP, |s| s.opacity(1.0))
                .focus_within(|s| s.opacity(1.0));
        }

        let mut header = row()
            .w(rel(1.0))
            .min_w(0.0)
            .gap(6.0)
            .align(AlignItems::Center)
            .child(
                icon(self.relation.glyph().into())
                    .size(13.0)
                    .text_color(icon_color)
                    .a11y_hidden(),
            )
            .child(
                text(self.relation.label())
                    .text_xs()
                    .text_weight(500)
                    .text_color(ColorToken::TextSubtle)
                    .shrink(0.0),
            )
            .child(
                text(self.title)
                    .text_size(13.0)
                    .text_weight(600)
                    .text_color(ColorToken::Text)
                    .shrink(1.0)
                    .min_w(0.0)
                    .max_lines(1)
                    .text_overflow(TextOverflow::Ellipsis),
            )
            .child(mono_meta("·").text_color(ColorToken::TextSubtle))
            .child(mono_meta(self.context).text_color(ColorToken::TextSubtle));

        if let Some((added, removed)) = self.diff_stat {
            header = header.child(DiffStat::new(added, removed).build().opacity(0.72));
        }

        header = header.child(el().grow(1.0)).child(split_btn);
        if let Some(ts) = self.timestamp {
            header = header.child(mono_meta(ts).text_color(ColorToken::TextSubtle));
        }

        let mut body = col().grow(1.0).min_w(0.0).gap(4.0).child(header).child(
            text(self.excerpt)
                .w(rel(1.0))
                .text_size(12.5)
                .line_height(LineHeight::Relative(1.50))
                .text_color(ColorToken::TextMuted)
                .max_lines(2),
        );

        if let Some(name) = self.attachment {
            body = body.child(
                row().w(rel(1.0)).pt(2.0).align(AlignItems::Center).child(
                    row()
                        .h(20.0)
                        .px(6.0)
                        .gap(4.0)
                        .align(AlignItems::Center)
                        .rounded_sm()
                        .light(|s| s.bg(ColorToken::SurfaceElevated))
                        .dark(|s| s.bg(ColorToken::SurfaceHover.alpha(0.65)))
                        .child(
                            icon(icons::PAPERCLIP.into())
                                .size(11.0)
                                .text_color(ColorToken::TextSubtle)
                                .a11y_hidden(),
                        )
                        .child(mono_meta(name).text_color(ColorToken::TextMuted)),
                ),
            );
        }

        let rail = el()
            .w(2.0)
            .my(2.0)
            .shrink(0.0)
            .rounded(Radius::Full)
            .a11y_hidden();
        let rail = if is_inbound {
            rail.light(|s| s.bg(ColorToken::Accent.alpha(0.55)))
                .dark(|s| s.bg(ColorToken::Accent.alpha(0.50)))
        } else {
            rail.light(|s| s.bg(ColorToken::TextSubtle.alpha(0.28)))
                .dark(|s| s.bg(ColorToken::TextSubtle.alpha(0.24)))
        };

        let mut card = row()
            .group(GROUP)
            .w(rel(1.0))
            .min_w(0.0)
            .px(10.0)
            .py(8.0)
            .gap(10.0)
            .rounded_lg()
            .border(0.0)
            .select_none()
            .motion_color()
            .child(rail)
            .child(body);

        if self.preview_hovered {
            card = card.bg(ColorToken::SurfaceElevated);
        } else {
            card = card.when(State::HOVER, |s| s.bg(ColorToken::SurfaceElevated));
        }

        let mut card = interactive_hand(card);
        if let Some(handler) = self.on_open {
            card = card
                .role(Role::Button)
                .focusable()
                .on_press(move |w| handler(w));
        }
        card
    }
}

impl IntoView for PeerThreadCard {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Ultra-quiet lineage transition row (`thread.rebind`).
#[ui]
pub fn thread_migration_notice(headline: impl Into<String>, detail: impl Into<String>) -> El {
    row()
        .w(rel(1.0))
        .py(4.0)
        .px(10.0)
        .gap(8.0)
        .align(AlignItems::Center)
        .select_none()
        .child(
            icon(icons::MONITOR.into())
                .size(12.0)
                .text_color(ColorToken::TextSubtle)
                .a11y_hidden(),
        )
        .child(
            text(headline.into())
                .text_xs()
                .text_weight(500)
                .text_color(ColorToken::TextMuted),
        )
        .child(mono_meta("·").text_color(ColorToken::TextSubtle))
        .child(mono_meta(detail.into()).text_color(ColorToken::TextSubtle))
}

/// Z2 Floating Metal Liquid Glass hover peek card for inline `thread://` prose pills.
#[ui]
pub fn thread_hover_peek(
    title: impl Into<String>,
    context: impl Into<String>,
    status: impl Into<String>,
    excerpt: impl Into<String>,
) -> El {
    apply_liquid_glass_overlay(
        col()
            .w(296.0)
            .p(12.0)
            .gap(6.0)
            .rounded_xl()
            .border(0.0)
            .shadow_lg()
            .select_none(),
    )
    .child(
        row()
            .w(rel(1.0))
            .gap(6.0)
            .align(AlignItems::Center)
            .child(
                icon(icons::CHAT_CIRCLE_TEXT.into())
                    .size(13.0)
                    .text_color(ColorToken::Accent)
                    .a11y_hidden(),
            )
            .child(
                text(title.into())
                    .text_size(12.5)
                    .text_weight(600)
                    .text_color(ColorToken::Text)
                    .shrink(1.0)
                    .min_w(0.0)
                    .max_lines(1)
                    .text_overflow(TextOverflow::Ellipsis),
            ),
    )
    .child(
        row()
            .gap(6.0)
            .align(AlignItems::Center)
            .child(mono_meta(context.into()).text_color(ColorToken::TextSubtle))
            .child(mono_meta("·").text_color(ColorToken::TextSubtle))
            .child(mono_meta(status.into()).text_color(ColorToken::TextMuted)),
    )
    .child(
        text(excerpt.into())
            .w(rel(1.0))
            .text_size(12.0)
            .line_height(LineHeight::Relative(1.45))
            .text_color(ColorToken::TextMuted)
            .max_lines(2),
    )
}
