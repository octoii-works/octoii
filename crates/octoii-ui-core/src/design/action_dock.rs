//! Unified bottom Action Dock & Host Security surfaces for Octoii's Thread stream.
//!
//! Both the current Thread and any active Subagent route pending decisions into a single
//! bottom **Action Dock** aligned to the reading column (`min(720 px, pane_w - 32 px)`):
//! - [`CommandApprovalDock`] & [`BatchApprovalDock`]: dock `8 px` above the single-row
//!   Composer so the user can review commands, scroll transcript context freely, or type
//!   steering instructions directly below.
//! - [`AskQuestionDock`]: replaces the Composer slot directly during `thread.ask` prompts
//!   (integrating keyboard-numbered choices + inline `Other…` answer input) so there is
//!   never a confusing duplicate empty input box underneath.
//! - [`SecuritySurfaceCard`]: independent host-owned Z2 Metal Liquid Glass sheet
//!   (`Octoii Security`) for `HighSensitivity` biometric approvals and `request_secret`
//!   masked input, physically separated from routine dialogue.

use octara::prelude::*;
use octara_icons as icons;

use crate::design::{
    gpu::apply_liquid_glass_overlay, motion::interactive_hand, primitives::ActionButton,
    stream::mono_meta,
};

/// Queue position badge shown in the Action Dock header when `2+` requests are pending
/// across the current Thread and concurrent Subagents.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ActionQueueState {
    pub index: usize,
    pub total: usize,
}

#[ui]
fn queue_pager(queue: ActionQueueState) -> El {
    row()
        .h(22.0)
        .px(6.0)
        .gap(4.0)
        .align(AlignItems::Center)
        .rounded(Radius::Full)
        .bg(ColorToken::SurfaceHover.alpha(0.75))
        .select_none()
        .child(
            icon(icons::CARET_LEFT.into())
                .size(11.0)
                .text_color(if queue.index > 1 {
                    ColorToken::TextMuted
                } else {
                    ColorToken::TextSubtle
                })
                .a11y_hidden(),
        )
        .child(
            mono_meta(format!("{} / {}", queue.index, queue.total))
                .text_color(ColorToken::TextMuted),
        )
        .child(
            icon(icons::CARET_RIGHT.into())
                .size(11.0)
                .text_color(if queue.index < queue.total {
                    ColorToken::TextMuted
                } else {
                    ColorToken::TextSubtle
                })
                .a11y_hidden(),
        )
}

#[ui]
fn ghost_text_action(label: &'static str) -> El {
    interactive_hand(
        row()
            .h(26.0)
            .px(10.0)
            .align(AlignItems::Center)
            .rounded(Radius::Full)
            .text_color(ColorToken::TextMuted)
            .motion_color()
            .when(State::HOVER, |s| {
                s.bg(ColorToken::SurfaceHover).text_color(ColorToken::Text)
            })
            .child(text(label).text_xs().text_weight(500)),
    )
}

#[ui]
fn esc_fold_hint() -> El {
    interactive_hand(
        row()
            .h(22.0)
            .px(6.0)
            .align(AlignItems::Center)
            .rounded_sm()
            .when(State::HOVER, |s| s.bg(ColorToken::SurfaceHover))
            .child(mono_meta("Esc").text_color(ColorToken::TextSubtle)),
    )
}

#[ui]
fn subagent_origin_row(origin: String) -> El {
    row()
        .w(rel(1.0))
        .gap(6.0)
        .align(AlignItems::Center)
        .select_none()
        .child(
            icon(icons::ARROW_BEND_DOWN_RIGHT.into())
                .size(12.0)
                .text_color(ColorToken::TextSubtle)
                .a11y_hidden(),
        )
        .child(
            text(origin)
                .text_xs()
                .text_weight(500)
                .text_color(ColorToken::TextMuted)
                .max_lines(1)
                .text_overflow(TextOverflow::Ellipsis),
        )
}

/// Routine tool / command approval card docked `8 px` above the Composer.
pub struct CommandApprovalDock {
    title: String,
    command: String,
    reason: Option<String>,
    subagent_origin: Option<String>,
    queue: Option<ActionQueueState>,
    allow_session: bool,
}

impl CommandApprovalDock {
    pub fn new(title: impl Into<String>, command: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            command: command.into(),
            reason: None,
            subagent_origin: None,
            queue: None,
            allow_session: true,
        }
    }

    pub fn reason(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(reason.into());
        self
    }

    pub fn subagent_origin(mut self, origin: impl Into<String>) -> Self {
        self.subagent_origin = Some(origin.into());
        self
    }

    pub fn queue(mut self, index: usize, total: usize) -> Self {
        if total > 1 {
            self.queue = Some(ActionQueueState { index, total });
        }
        self
    }

    pub fn allow_session(mut self, allow: bool) -> Self {
        self.allow_session = allow;
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let mut header = row()
            .w(rel(1.0))
            .min_w(0.0)
            .gap(8.0)
            .align(AlignItems::Center)
            .child(
                el().size(6.0)
                    .shrink(0.0)
                    .rounded(Radius::Full)
                    .bg(ColorToken::Warning)
                    .a11y_hidden(),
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
            .child(el().grow(1.0));

        if let Some(queue) = self.queue {
            header = header.child(queue_pager(queue));
        }
        header = header.child(esc_fold_hint());

        let cmd_block = row()
            .w(rel(1.0))
            .min_w(0.0)
            .px(10.0)
            .py(8.0)
            .gap(8.0)
            .align(AlignItems::Center)
            .rounded_lg()
            .bg(ColorToken::Surface)
            .child(
                icon(icons::TERMINAL.into())
                    .size(13.0)
                    .text_color(ColorToken::TextSubtle)
                    .a11y_hidden(),
            )
            .child(
                text(self.command)
                    .grow(1.0)
                    .min_w(0.0)
                    .text_family(FontFamilyToken::Mono)
                    .text_size(12.0)
                    .line_height(LineHeight::Relative(1.45))
                    .text_color(ColorToken::Text),
            );

        let mut left_actions = row()
            .gap(6.0)
            .align(AlignItems::Center)
            .child(ActionButton::subtle("Deny").build().h(26.0).px(10.0));
        if self.allow_session {
            left_actions = left_actions.child(ghost_text_action("Allow for session"));
        }

        let footer = row()
            .w(rel(1.0))
            .pt(2.0)
            .align(AlignItems::Center)
            .justify(JustifyContent::SpaceBetween)
            .child(left_actions)
            .child(ActionButton::primary("Allow").build().h(26.0).px(12.0));

        let mut card = col()
            .w(rel(1.0))
            .min_w(0.0)
            .p(14.0)
            .gap(8.0)
            .rounded_xl()
            .border(0.0)
            .bg(ColorToken::SurfaceElevated)
            .shadow_md()
            .select_none()
            .child(header);

        if let Some(origin) = self.subagent_origin {
            card = card.child(subagent_origin_row(origin));
        }
        card = card.child(cmd_block);
        if let Some(reason) = self.reason {
            card = card.child(
                text(reason)
                    .w(rel(1.0))
                    .text_xs()
                    .line_height(LineHeight::Relative(1.45))
                    .text_color(ColorToken::TextMuted),
            );
        }
        card.child(footer)
    }
}

impl IntoView for CommandApprovalDock {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Single option inside [`AskQuestionDock`].
pub struct AskOption {
    pub title: String,
    pub description: Option<String>,
    pub selected: bool,
}

impl AskOption {
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            description: None,
            selected: false,
        }
    }

    pub fn description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(desc.into());
        self
    }

    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }
}

/// Interactive `thread.ask` / `ApprovalKind::Question` card that cleanly replaces the
/// bottom Composer slot until answered or dismissed with `Esc`.
pub struct AskQuestionDock {
    question: String,
    subagent_origin: Option<String>,
    queue: Option<ActionQueueState>,
    options: Vec<AskOption>,
    custom_placeholder: String,
}

impl AskQuestionDock {
    pub fn new(question: impl Into<String>) -> Self {
        Self {
            question: question.into(),
            subagent_origin: None,
            queue: None,
            options: Vec::new(),
            custom_placeholder: "Other — type a custom answer…".into(),
        }
    }

    pub fn subagent_origin(mut self, origin: impl Into<String>) -> Self {
        self.subagent_origin = Some(origin.into());
        self
    }

    pub fn queue(mut self, index: usize, total: usize) -> Self {
        if total > 1 {
            self.queue = Some(ActionQueueState { index, total });
        }
        self
    }

    pub fn option(mut self, option: AskOption) -> Self {
        self.options.push(option);
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let mut header = row()
            .w(rel(1.0))
            .min_w(0.0)
            .gap(8.0)
            .align(AlignItems::Center)
            .child(
                icon(icons::CHAT_CIRCLE.into())
                    .size(14.0)
                    .text_color(ColorToken::Accent)
                    .a11y_hidden(),
            )
            .child(
                text(self.question)
                    .text_size(13.0)
                    .text_weight(600)
                    .text_color(ColorToken::Text)
                    .shrink(1.0)
                    .min_w(0.0)
                    .max_lines(2),
            )
            .child(el().grow(1.0));

        if let Some(queue) = self.queue {
            header = header.child(queue_pager(queue));
        }
        header = header.child(esc_fold_hint());

        let mut options_col = col().w(rel(1.0)).min_w(0.0).gap(4.0);
        for (idx, opt) in self.options.into_iter().enumerate() {
            let num = idx + 1;
            let key_badge = row()
                .size(18.0)
                .shrink(0.0)
                .rounded_sm()
                .align(AlignItems::Center)
                .justify(JustifyContent::Center)
                .bg(if opt.selected {
                    ColorToken::Accent
                } else {
                    ColorToken::Surface
                })
                .child(
                    text(format!("{num}"))
                        .text_family(FontFamilyToken::Mono)
                        .tabular_nums(true)
                        .text_size(10.5)
                        .text_weight(600)
                        .text_color(if opt.selected {
                            ColorToken::AccentText
                        } else {
                            ColorToken::TextSubtle
                        }),
                );

            let mut label_col = col().grow(1.0).min_w(0.0).gap(1.0).child(
                text(opt.title)
                    .text_size(12.5)
                    .text_weight(if opt.selected { 600 } else { 500 })
                    .text_color(ColorToken::Text),
            );
            if let Some(desc) = opt.description {
                label_col = label_col.child(
                    text(desc)
                        .text_xs()
                        .line_height(LineHeight::Relative(1.40))
                        .text_color(ColorToken::TextMuted),
                );
            }

            let mut opt_row = interactive_hand(
                row()
                    .w(rel(1.0))
                    .min_w(0.0)
                    .px(10.0)
                    .py(7.0)
                    .gap(10.0)
                    .align(AlignItems::Center)
                    .rounded_lg()
                    .motion_color()
                    .child(key_badge)
                    .child(label_col),
            );
            if opt.selected {
                opt_row = opt_row.bg(ColorToken::SurfaceHover).child(
                    icon(icons::CHECK.into())
                        .size(13.0)
                        .text_color(ColorToken::Accent)
                        .a11y_hidden(),
                );
            } else {
                opt_row =
                    opt_row.when(State::HOVER, |s| s.bg(ColorToken::SurfaceHover.alpha(0.55)));
            }
            options_col = options_col.child(opt_row);
        }

        let custom_input = row()
            .w(rel(1.0))
            .h(34.0)
            .px(10.0)
            .gap(8.0)
            .align(AlignItems::Center)
            .rounded_lg()
            .bg(ColorToken::Surface)
            .child(
                text(self.custom_placeholder)
                    .grow(1.0)
                    .text_size(12.5)
                    .text_color(ColorToken::TextSubtle),
            );

        let footer = row()
            .w(rel(1.0))
            .pt(2.0)
            .align(AlignItems::Center)
            .justify(JustifyContent::SpaceBetween)
            .child(ghost_text_action("Skip"))
            .child(ActionButton::primary("Submit").build().h(26.0).px(12.0));

        let mut card = col()
            .w(rel(1.0))
            .min_w(0.0)
            .p(14.0)
            .gap(8.0)
            .rounded_xl()
            .border(0.0)
            .bg(ColorToken::SurfaceElevated)
            .shadow_md()
            .select_none()
            .child(header);

        if let Some(origin) = self.subagent_origin {
            card = card.child(subagent_origin_row(origin));
        }

        card.child(options_col).child(custom_input).child(footer)
    }
}

impl IntoView for AskQuestionDock {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// One action item inside [`BatchApprovalDock`].
pub struct BatchActionItem {
    pub command: String,
    pub scope: String,
    pub selected: bool,
}

impl BatchActionItem {
    pub fn new(command: impl Into<String>, scope: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            scope: scope.into(),
            selected: true,
        }
    }
}

/// Compact multi-action batch approval sheet docked above the Composer.
pub struct BatchApprovalDock {
    title: String,
    subagent_origin: Option<String>,
    items: Vec<BatchActionItem>,
}

impl BatchApprovalDock {
    pub fn new(title: impl Into<String>, items: Vec<BatchActionItem>) -> Self {
        Self {
            title: title.into(),
            subagent_origin: None,
            items,
        }
    }

    pub fn subagent_origin(mut self, origin: impl Into<String>) -> Self {
        self.subagent_origin = Some(origin.into());
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let count = self.items.len();
        let header = row()
            .w(rel(1.0))
            .min_w(0.0)
            .gap(8.0)
            .align(AlignItems::Center)
            .child(
                el().size(6.0)
                    .shrink(0.0)
                    .rounded(Radius::Full)
                    .bg(ColorToken::Warning)
                    .a11y_hidden(),
            )
            .child(
                text(self.title)
                    .text_size(13.0)
                    .text_weight(600)
                    .text_color(ColorToken::Text),
            )
            .child(el().grow(1.0))
            .child(esc_fold_hint());

        let mut list = col()
            .w(rel(1.0))
            .min_w(0.0)
            .px(10.0)
            .py(6.0)
            .gap(6.0)
            .rounded_lg()
            .bg(ColorToken::Surface);

        for item in self.items {
            let check_box = row()
                .size(14.0)
                .shrink(0.0)
                .rounded_sm()
                .align(AlignItems::Center)
                .justify(JustifyContent::Center)
                .bg(if item.selected {
                    ColorToken::Accent
                } else {
                    ColorToken::SurfacePressed
                })
                .child(
                    icon(icons::CHECK.into())
                        .size(10.0)
                        .text_color(ColorToken::AccentText)
                        .a11y_hidden(),
                );

            list = list.child(
                row()
                    .w(rel(1.0))
                    .min_w(0.0)
                    .gap(8.0)
                    .align(AlignItems::Center)
                    .child(check_box)
                    .child(
                        text(item.command)
                            .grow(1.0)
                            .min_w(0.0)
                            .text_family(FontFamilyToken::Mono)
                            .text_size(11.5)
                            .text_color(ColorToken::Text)
                            .max_lines(1)
                            .text_overflow(TextOverflow::Ellipsis),
                    )
                    .child(mono_meta(item.scope).text_color(ColorToken::TextSubtle)),
            );
        }

        let footer = row()
            .w(rel(1.0))
            .pt(2.0)
            .align(AlignItems::Center)
            .justify(JustifyContent::SpaceBetween)
            .child(ActionButton::subtle("Deny all").build().h(26.0).px(10.0))
            .child(
                ActionButton::primary(format!("Allow {count}"))
                    .build()
                    .h(26.0)
                    .px(12.0),
            );

        let mut card = col()
            .w(rel(1.0))
            .min_w(0.0)
            .p(14.0)
            .gap(8.0)
            .rounded_xl()
            .border(0.0)
            .bg(ColorToken::SurfaceElevated)
            .shadow_md()
            .select_none()
            .child(header);

        if let Some(origin) = self.subagent_origin {
            card = card.child(subagent_origin_row(origin));
        }

        card.child(list).child(footer)
    }
}

impl IntoView for BatchApprovalDock {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Host-owned `Octoii Security` Z2 Metal Liquid Glass sheet for protected biometric
/// approvals and `HighSensitivity` `request_secret` masked inputs.
pub struct SecuritySurfaceCard {
    title: String,
    scope_badge: String,
    rows: Vec<(String, String)>,
    secret_field_label: Option<String>,
    primary_cta: String,
}

impl SecuritySurfaceCard {
    pub fn biometric(
        title: impl Into<String>,
        scope_badge: impl Into<String>,
        rows: Vec<(impl Into<String>, impl Into<String>)>,
        primary_cta: impl Into<String>,
    ) -> Self {
        Self {
            title: title.into(),
            scope_badge: scope_badge.into(),
            rows: rows
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
            secret_field_label: None,
            primary_cta: primary_cta.into(),
        }
    }

    pub fn secret_request(
        title: impl Into<String>,
        scope_badge: impl Into<String>,
        rows: Vec<(impl Into<String>, impl Into<String>)>,
        field_label: impl Into<String>,
        primary_cta: impl Into<String>,
    ) -> Self {
        Self {
            title: title.into(),
            scope_badge: scope_badge.into(),
            rows: rows
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
            secret_field_label: Some(field_label.into()),
            primary_cta: primary_cta.into(),
        }
    }

    #[ui]
    pub fn build(self) -> El {
        let is_secret = self.secret_field_label.is_some();
        let glyph = if is_secret {
            icons::KEY
        } else {
            icons::SHIELD_CHECK
        };

        let header = row()
            .w(rel(1.0))
            .gap(8.0)
            .align(AlignItems::Center)
            .child(
                icon(glyph.into())
                    .size(15.0)
                    .text_color(ColorToken::Accent)
                    .a11y_hidden(),
            )
            .child(
                text("Octoii Security")
                    .text_xs()
                    .text_weight(600)
                    .text_color(ColorToken::Text),
            )
            .child(mono_meta("·").text_color(ColorToken::TextSubtle))
            .child(mono_meta(self.scope_badge).text_color(ColorToken::TextSubtle));

        let mut kv_grid = col().w(rel(1.0)).min_w(0.0).gap(5.0);
        for (label, value) in self.rows {
            kv_grid = kv_grid.child(
                row()
                    .w(rel(1.0))
                    .min_w(0.0)
                    .gap(12.0)
                    .align(AlignItems::Baseline)
                    .child(
                        text(label)
                            .w(88.0)
                            .shrink(0.0)
                            .text_xs()
                            .text_color(ColorToken::TextSubtle),
                    )
                    .child(
                        text(value)
                            .grow(1.0)
                            .min_w(0.0)
                            .text_family(FontFamilyToken::Mono)
                            .text_size(11.5)
                            .text_color(ColorToken::Text),
                    ),
            );
        }

        let mut card = apply_liquid_glass_overlay(
            col()
                .w(rel(1.0))
                .min_w(0.0)
                .p(16.0)
                .gap(10.0)
                .rounded_xl()
                .border(0.0)
                .shadow_lg()
                .select_none(),
        )
        .child(header)
        .child(
            text(self.title)
                .text_size(13.5)
                .text_weight(600)
                .text_color(ColorToken::Text),
        )
        .child(kv_grid);

        if let Some(field_label) = self.secret_field_label {
            card = card.child(
                col()
                    .w(rel(1.0))
                    .gap(4.0)
                    .child(
                        text(field_label)
                            .text_xs()
                            .text_weight(500)
                            .text_color(ColorToken::TextMuted),
                    )
                    .child(
                        row()
                            .w(rel(1.0))
                            .h(34.0)
                            .px(10.0)
                            .align(AlignItems::Center)
                            .justify(JustifyContent::SpaceBetween)
                            .rounded_lg()
                            .bg(ColorToken::Surface.alpha(0.85))
                            .child(
                                text("••••••••••••••••••••")
                                    .text_family(FontFamilyToken::Mono)
                                    .text_size(12.5)
                                    .text_color(ColorToken::Text),
                            )
                            .child(mono_meta("Redacted<T>").text_color(ColorToken::TextSubtle)),
                    ),
            );
        }

        card.child(
            row()
                .w(rel(1.0))
                .pt(2.0)
                .align(AlignItems::Center)
                .justify(JustifyContent::SpaceBetween)
                .child(ActionButton::subtle("Cancel").build().h(26.0).px(10.0))
                .child(
                    ActionButton::primary(self.primary_cta)
                        .build()
                        .h(26.0)
                        .px(12.0),
                ),
        )
    }
}

impl IntoView for SecuritySurfaceCard {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}
