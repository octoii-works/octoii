//! Redesigned multi-host Sidebar primitives for Octoii v4:
//! - Calm 3-zone structure (`SidebarHeader`, `SidebarNavRow`, `SidebarWorkspaceHeader`,
//!   `SidebarThreadRow`, `SidebarFooterBar`).
//! - Local-silent, remote-explicit host presentation (`@vps-sg-01` only for remote threads;
//!   `HostsPopoverCard` Z2 Metal Liquid Glass popover anchored to the bottom host pill).
//! - Clean 14px mutually-exclusive leading status slot (zero idle chat-bubble clutter),
//!   giving titles full breathing room; on-demand 2nd line only when diff / subagents /
//!   remote host / external harness signals exist.

use octara::{
    model::theme::{linear_color_stop, linear_gradient},
    prelude::*,
};
use octara_icons as icons;

use crate::design::{
    PressHandler,
    gpu::{
        TactileSheen, apply_liquid_glass_sidebar, breathing_pulse_dot, tactile_sheen_overlay,
        text_shimmer_overlay,
    },
    motion::interactive_hand,
    primitives::IconAction,
    stream::{DiffStat, mono_meta},
};

#[ui]
fn feathered_divider() -> El {
    row()
        .w(rel(1.0))
        .h(1.0)
        .align(AlignItems::Center)
        .a11y_hidden()
        .child(el().grow(1.0).h(1.0).bg(linear_gradient(
            90.0,
            linear_color_stop(ColorToken::Text.alpha(0.0), 0.0),
            linear_color_stop(ColorToken::Text.alpha(0.10), 1.0),
        )))
        .child(el().grow(1.0).h(1.0).bg(linear_gradient(
            90.0,
            linear_color_stop(ColorToken::Text.alpha(0.10), 0.0),
            linear_color_stop(ColorToken::Text.alpha(0.0), 1.0),
        )))
}

/// Mutually exclusive leading state in the fixed `14 px` thread-row gutter.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SidebarThreadState {
    /// Quiet idle thread — empty slot, zero visual noise.
    Idle,
    /// Actively streaming / executing.
    Running,
    /// Waiting on a user approval or `thread.ask`.
    NeedsYou,
    /// Unread completed turn.
    Unread,
    /// First-class forked exploration thread.
    Fork,
}

/// Connection health of an execution host in the multi-environment runtime.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HostHealth {
    Online,
    Syncing,
    Offline,
}

/// Top bar of the Sidebar: macOS traffic-light clearance + Collapse, Search, and New Thread.
pub struct SidebarHeader {
    title_clearance: f32,
    search_open: bool,
    search_query: Option<String>,
}

impl SidebarHeader {
    pub fn new() -> Self {
        Self {
            title_clearance: 72.0,
            search_open: false,
            search_query: None,
        }
    }

    pub fn title_clearance(mut self, px: f32) -> Self {
        self.title_clearance = px;
        self
    }

    pub fn search_open(mut self, query: impl Into<String>) -> Self {
        self.search_open = true;
        self.search_query = Some(query.into());
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let top_row = row()
            .w(rel(1.0))
            .h(36.0)
            .pl(self.title_clearance)
            .pr(8.0)
            .align(AlignItems::Center)
            .justify(JustifyContent::End)
            .gap(2.0)
            .child(IconAction::ghost(icons::SIDEBAR_SIMPLE, "Hide sidebar").size(26.0))
            .child(IconAction::ghost(icons::MAGNIFYING_GLASS, "Search threads").size(26.0))
            .child(IconAction::ghost(icons::PLUS, "New thread").size(26.0));

        if !self.search_open {
            return top_row;
        }
        let query = self.search_query.unwrap_or_default();
        col().w(rel(1.0)).gap(4.0).child(top_row).child(
            row().w(rel(1.0)).px(8.0).pb(4.0).child(
                row()
                    .w(rel(1.0))
                    .h(28.0)
                    .px(8.0)
                    .gap(6.0)
                    .align(AlignItems::Center)
                    .rounded(8.0)
                    .bg(ColorToken::SurfaceElevated)
                    .child(
                        icon(icons::MAGNIFYING_GLASS.into())
                            .size(12.0)
                            .text_color(ColorToken::TextSubtle)
                            .a11y_hidden(),
                    )
                    .child(
                        text(if query.is_empty() {
                            "Filter threads or @host…".into()
                        } else {
                            query
                        })
                        .text_xs()
                        .text_color(ColorToken::TextMuted)
                        .grow(1.0),
                    )
                    .child(mono_meta("⌘K").text_color(ColorToken::TextSubtle)),
            ),
        )
    }
}

impl Default for SidebarHeader {
    fn default() -> Self {
        Self::new()
    }
}

impl IntoView for SidebarHeader {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Smart top-level navigation row (e.g. `Needs You`, `Automations`).
pub struct SidebarNavRow {
    glyph: icons::PhosphorIcon,
    label: String,
    badge: Option<String>,
    badge_accent: bool,
    selected: bool,
    on_press: Option<PressHandler>,
}

impl SidebarNavRow {
    pub fn new(glyph: icons::PhosphorIcon, label: impl Into<String>) -> Self {
        Self {
            glyph,
            label: label.into(),
            badge: None,
            badge_accent: false,
            selected: false,
            on_press: None,
        }
    }

    pub fn needs_you(count: impl Into<String>) -> Self {
        Self::new(icons::BELL_RINGING, "Needs You").badge(count, true)
    }

    pub fn automations(count: impl Into<String>) -> Self {
        Self::new(icons::CLOCK_CLOCKWISE, "Automations").badge(count, false)
    }

    pub fn badge(mut self, count: impl Into<String>, accent: bool) -> Self {
        self.badge = Some(count.into());
        self.badge_accent = accent;
        self
    }

    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    pub fn on_press(mut self, handler: impl Fn(&mut WriteCx<'_>) + 'static) -> Self {
        self.on_press = Some(Box::new(handler));
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let mut r = interactive_hand(
            row()
                .w(rel(1.0))
                .min_w(0.0)
                .h(28.0)
                .px(8.0)
                .gap(8.0)
                .align(AlignItems::Center)
                .rounded(7.0)
                .select_none()
                .when(State::HOVER, |s| s.bg(ColorToken::SurfaceHover.alpha(0.42)))
                .child(
                    icon(self.glyph.into())
                        .size(13.5)
                        .shrink(0.0)
                        .text_color(if self.badge_accent {
                            ColorToken::Warning
                        } else {
                            ColorToken::TextMuted
                        })
                        .a11y_hidden(),
                )
                .child(
                    text(self.label)
                        .text_size(12.5)
                        .text_weight(if self.selected { 500 } else { 400 })
                        .text_color(if self.selected {
                            ColorToken::Text
                        } else {
                            ColorToken::TextMuted
                        })
                        .grow(1.0)
                        .min_w(0.0)
                        .max_lines(1)
                        .text_overflow(TextOverflow::Ellipsis),
                ),
        );
        if self.selected {
            r = r.bg(ColorToken::SurfaceHover);
        }
        if let Some(badge) = self.badge {
            let pill = if self.badge_accent {
                row()
                    .h(17.0)
                    .px(6.0)
                    .align(AlignItems::Center)
                    .rounded(Radius::Full)
                    .light(|s| s.bg(ColorToken::Warning.alpha(0.14)))
                    .dark(|s| s.bg(ColorToken::Warning.alpha(0.05)))
                    .child(mono_meta(badge).text_color(ColorToken::Warning))
            } else {
                row()
                    .h(17.0)
                    .px(5.0)
                    .align(AlignItems::Center)
                    .child(mono_meta(badge).text_color(ColorToken::TextSubtle))
            };
            r = r.child(pill);
        }
        if let Some(on_press) = self.on_press {
            r = r
                .role(Role::Button)
                .focusable()
                .on_press(move |w| on_press(w));
        }
        r
    }
}

impl IntoView for SidebarNavRow {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Icon style for a Workspace group header in the Sidebar.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WorkspaceIcon {
    /// Default crisp colored folder glyph.
    Folder(ColorToken),
    /// User-customized emoji marker (e.g. `🐙`, `🚀`, `⚡`).
    Emoji(String),
    /// Quiet personal (non-workspace) section glyph.
    Personal,
}

/// Quiet Workspace group header (folder or custom emoji + name + optional remote host tag + hover-only `+`).
pub struct SidebarWorkspaceHeader {
    name: String,
    icon: WorkspaceIcon,
    host_tag: Option<String>,
    preview_hovered: bool,
    on_new: Option<PressHandler>,
}

impl SidebarWorkspaceHeader {
    pub fn new(name: impl Into<String>, dot_color: ColorToken) -> Self {
        Self {
            name: name.into(),
            icon: WorkspaceIcon::Folder(dot_color),
            host_tag: None,
            preview_hovered: false,
            on_new: None,
        }
    }

    pub fn emoji(name: impl Into<String>, emoji: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            icon: WorkspaceIcon::Emoji(emoji.into()),
            host_tag: None,
            preview_hovered: false,
            on_new: None,
        }
    }

    pub fn personal() -> Self {
        Self {
            name: "Personal".into(),
            icon: WorkspaceIcon::Personal,
            host_tag: None,
            preview_hovered: false,
            on_new: None,
        }
    }

    /// Shown only when this workspace is bound to a remote host or multiple hosts.
    pub fn host_tag(mut self, tag: impl Into<String>) -> Self {
        self.host_tag = Some(tag.into());
        self
    }

    pub fn preview_hovered(mut self, hovered: bool) -> Self {
        self.preview_hovered = hovered;
        self
    }

    pub fn on_new(mut self, handler: impl Fn(&mut WriteCx<'_>) + 'static) -> Self {
        self.on_new = Some(Box::new(handler));
        self
    }

    #[ui]
    pub fn build(self) -> El {
        const GROUP: &str = "sidebar-ws-header";
        let mut plus = IconAction::ghost(icons::PLUS, "New thread in workspace")
            .size(20.0)
            .icon_size(11.5)
            .build();
        if !self.preview_hovered {
            plus = plus
                .opacity(0.0)
                .group_hover(GROUP, |s| s.opacity(1.0))
                .focus_within(|s| s.opacity(1.0));
        }
        let marker = row()
            .size(15.0)
            .shrink(0.0)
            .align(AlignItems::Center)
            .justify(JustifyContent::Center)
            .a11y_hidden()
            .child(match self.icon {
                WorkspaceIcon::Folder(color) => {
                    icon(icons::FOLDER.into()).size(13.0).text_color(color)
                }
                WorkspaceIcon::Emoji(emoji) => text(emoji).text_size(12.0),
                WorkspaceIcon::Personal => icon(icons::USER_CIRCLE.into())
                    .size(13.0)
                    .text_color(ColorToken::TextSubtle),
            });
        let mut header = row()
            .group(GROUP)
            .w(rel(1.0))
            .min_w(0.0)
            .h(26.0)
            .pl(7.0)
            .pr(4.0)
            .pt(4.0)
            .gap(6.0)
            .align(AlignItems::Center)
            .select_none()
            .child(marker)
            .child(
                text(self.name)
                    .text_size(11.5)
                    .text_weight(600)
                    .text_color(ColorToken::TextMuted)
                    .grow(1.0)
                    .min_w(0.0)
                    .max_lines(1)
                    .text_overflow(TextOverflow::Ellipsis),
            );
        if let Some(tag) = self.host_tag {
            header = header.child(
                row()
                    .h(16.0)
                    .px(5.0)
                    .align(AlignItems::Center)
                    .rounded(4.0)
                    .bg(ColorToken::SurfaceHover.alpha(0.6))
                    .child(mono_meta(tag).text_color(ColorToken::TextSubtle)),
            );
        }
        if let Some(on_new) = self.on_new {
            plus = plus.on_press(move |w| on_new(w));
        }
        header.child(plus)
    }
}

impl IntoView for SidebarWorkspaceHeader {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Single Thread Row in the redesigned Sidebar:
/// - Fixed `14 px` mutually-exclusive leading state slot (zero bubble icon when idle)
/// - Full-width single-line title + quiet right timestamp (swaps to Pin/Archive on hover)
/// - On-demand `11 px` mono 2nd line ONLY when diff / subagents / remote host / external harness exist.
pub struct SidebarThreadRow {
    title: String,
    time_ago: String,
    state: SidebarThreadState,
    selected: bool,
    pinned: bool,
    workspace: Option<(WorkspaceIcon, String)>,
    diff_stat: Option<(u64, u64)>,
    subagents: Option<(usize, bool)>,
    remote_host: Option<(String, HostHealth)>,
    external_harness: Option<String>,
    shimmer_surface: Option<Color>,
    pulse_color: Option<Color>,
    static_shimmer_phase: Option<f32>,
    preview_hovered: bool,
    on_press: Option<PressHandler>,
}

impl SidebarThreadRow {
    pub fn new(title: impl Into<String>, time_ago: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            time_ago: time_ago.into(),
            state: SidebarThreadState::Idle,
            selected: false,
            pinned: false,
            workspace: None,
            diff_stat: None,
            subagents: None,
            remote_host: None,
            external_harness: None,
            shimmer_surface: None,
            pulse_color: None,
            static_shimmer_phase: None,
            preview_hovered: false,
            on_press: None,
        }
    }

    /// Project/workspace attribution shown on the 2nd line in Flat list mode.
    /// Omit in Grouped mode where `SidebarWorkspaceHeader` already carries it.
    pub fn workspace_badge(mut self, icon: WorkspaceIcon, name: impl Into<String>) -> Self {
        self.workspace = Some((icon, name.into()));
        self
    }

    pub fn pulse_color(mut self, color: Color) -> Self {
        self.pulse_color = Some(color);
        self
    }

    pub fn state(mut self, state: SidebarThreadState) -> Self {
        self.state = state;
        self
    }

    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = selected;
        self
    }

    pub fn pinned(mut self, pinned: bool) -> Self {
        self.pinned = pinned;
        self
    }

    pub fn diff_stat(mut self, added: u64, removed: u64) -> Self {
        self.diff_stat = Some((added, removed));
        self
    }

    pub fn subagents(mut self, count: usize, running: bool, surface_color: Color) -> Self {
        self.subagents = Some((count, running));
        self.shimmer_surface = Some(surface_color);
        self
    }

    pub fn static_shimmer_phase(mut self, phase: f32) -> Self {
        self.static_shimmer_phase = Some(phase);
        self
    }

    /// Only pass for non-local hosts; local threads stay silent.
    pub fn remote_host(mut self, host: impl Into<String>, health: HostHealth) -> Self {
        self.remote_host = Some((host.into(), health));
        self
    }

    /// Only pass for external harnesses (`Claude`, `Codex`, etc.); `OctoiiNative` stays silent.
    pub fn external_harness(mut self, name: impl Into<String>) -> Self {
        self.external_harness = Some(name.into());
        self
    }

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
        const GROUP: &str = "sidebar-thread-row";
        let leading = row()
            .w(14.0)
            .h(14.0)
            .shrink(0.0)
            .align(AlignItems::Center)
            .justify(JustifyContent::Center)
            .a11y_hidden()
            .child(match self.state {
                SidebarThreadState::Idle => el().size(0.0),
                SidebarThreadState::Running => match self.pulse_color {
                    Some(color) => breathing_pulse_dot(color, 13.0, self.static_shimmer_phase),
                    None => el().size(6.0).rounded(Radius::Full).bg(ColorToken::Accent),
                },
                SidebarThreadState::NeedsYou => {
                    el().size(6.5).rounded(Radius::Full).bg(ColorToken::Warning)
                }
                SidebarThreadState::Unread => el()
                    .size(5.5)
                    .rounded(Radius::Full)
                    .bg(ColorToken::Accent.alpha(0.72)),
                SidebarThreadState::Fork => icon(icons::GIT_FORK.into())
                    .size(11.5)
                    .text_color(ColorToken::TextSubtle),
            });

        let trailing = if self.preview_hovered {
            row()
                .shrink(0.0)
                .gap(2.0)
                .align(AlignItems::Center)
                .child(
                    IconAction::ghost(icons::PUSH_PIN, "Pin")
                        .size(18.0)
                        .icon_size(11.0),
                )
                .child(
                    IconAction::ghost(icons::ARCHIVE, "Archive")
                        .size(18.0)
                        .icon_size(11.0),
                )
        } else {
            row()
                .shrink(0.0)
                .align(AlignItems::Center)
                .gap(4.0)
                .children(self.pinned.then(|| {
                    icon(icons::PUSH_PIN.into())
                        .size(10.0)
                        .text_color(ColorToken::TextSubtle)
                        .a11y_hidden()
                }))
                .child(mono_meta(self.time_ago).text_color(ColorToken::TextSubtle))
        };

        let top_line = row()
            .w(rel(1.0))
            .min_w(0.0)
            .gap(6.0)
            .align(AlignItems::Center)
            .child(leading)
            .child(
                text(self.title)
                    .text_size(12.5)
                    .text_weight(
                        if self.selected || self.state == SidebarThreadState::Unread {
                            500
                        } else {
                            400
                        },
                    )
                    .text_color(if self.selected {
                        ColorToken::Text.alpha(1.0)
                    } else {
                        ColorToken::Text.alpha(0.88)
                    })
                    .grow(1.0)
                    .min_w(0.0)
                    .max_lines(1)
                    .text_overflow(TextOverflow::Ellipsis),
            )
            .child(trailing);

        let has_meta = self.workspace.is_some()
            || self.diff_stat.is_some()
            || self.subagents.is_some()
            || self.remote_host.is_some()
            || self.external_harness.is_some();

        let mut container = col()
            .position(Position::Relative)
            .group(GROUP)
            .w(rel(1.0))
            .min_w(0.0)
            .px(8.0)
            .py(if has_meta { 5.5 } else { 6.0 })
            .gap(2.5)
            .rounded(8.0)
            .select_none()
            .when(State::HOVER, |s| s.bg(ColorToken::SurfaceHover.alpha(0.42)))
            .child(top_line);

        if self.selected {
            container = container.bg(ColorToken::SurfaceSelected.alpha(0.82));
        } else if self.preview_hovered {
            container = container.bg(ColorToken::SurfaceHover.alpha(0.38));
        }

        if has_meta {
            let mut meta = row()
                .w(rel(1.0))
                .min_w(0.0)
                .pl(20.0)
                .gap(7.0)
                .align(AlignItems::Center)
                .overflow_x(Overflow::Hidden);
            if let Some((ws_icon, ws_name)) = self.workspace {
                let badge = match ws_icon {
                    WorkspaceIcon::Folder(color) => row()
                        .shrink(0.0)
                        .gap(4.0)
                        .align(AlignItems::Center)
                        .child(
                            icon(icons::FOLDER.into())
                                .size(10.5)
                                .text_color(color.alpha(0.85))
                                .a11y_hidden(),
                        )
                        .child(mono_meta(ws_name).text_color(ColorToken::TextMuted)),
                    WorkspaceIcon::Emoji(emoji) => row()
                        .shrink(0.0)
                        .gap(3.5)
                        .align(AlignItems::Center)
                        .child(text(emoji).text_size(10.5).a11y_hidden())
                        .child(mono_meta(ws_name).text_color(ColorToken::TextMuted)),
                    WorkspaceIcon::Personal => row()
                        .shrink(0.0)
                        .gap(4.0)
                        .align(AlignItems::Center)
                        .child(
                            icon(icons::USER_CIRCLE.into())
                                .size(10.5)
                                .text_color(ColorToken::TextSubtle)
                                .a11y_hidden(),
                        )
                        .child(mono_meta(ws_name).text_color(ColorToken::TextSubtle)),
                };
                meta = meta.child(badge);
            }
            if let Some((added, removed)) = self.diff_stat {
                meta = meta.child(DiffStat::new(added, removed).build().opacity(0.76));
            }
            if let Some((count, running)) = self.subagents {
                let label = if count == 1 {
                    "1 subagent".to_owned()
                } else {
                    format!("{count} subagents")
                };
                if running && let Some(surface) = self.shimmer_surface {
                    meta = meta.child(
                        row()
                            .position(Position::Relative)
                            .align(AlignItems::Center)
                            .child(mono_meta(label).text_color(ColorToken::TextMuted))
                            .child(text_shimmer_overlay(surface, self.static_shimmer_phase)),
                    );
                } else {
                    meta = meta.child(mono_meta(label).text_color(ColorToken::TextSubtle));
                }
            }
            if let Some((host, health)) = self.remote_host {
                let color = match health {
                    HostHealth::Online => ColorToken::TextSubtle,
                    HostHealth::Syncing => ColorToken::Accent,
                    HostHealth::Offline => ColorToken::Warning,
                };
                let suffix = if health == HostHealth::Offline {
                    format!("@{host} · off")
                } else {
                    format!("@{host}")
                };
                meta = meta.child(mono_meta(suffix).text_color(color));
            }
            if let Some(harness) = self.external_harness {
                meta = meta.child(mono_meta(harness).text_color(ColorToken::TextSubtle));
            }
            container = container.child(meta);
        }

        let mut interactive = interactive_hand(container);
        if let Some(on_press) = self.on_press {
            interactive = interactive
                .role(Role::Button)
                .focusable()
                .on_press(move |w| on_press(w));
        }
        interactive
    }
}

impl IntoView for SidebarThreadRow {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Compact 34 px Sidebar footer bar:
/// - Left: unified Settings gear + Host Environment Pill (`● This Mac` / `● 3 hosts` / `● 1 offline`)
/// - Right: Grouped/Flat view toggle + Filter button.
pub struct SidebarFooterBar {
    host_label: String,
    health: HostHealth,
    grouped: bool,
    filter_active: bool,
}

impl SidebarFooterBar {
    pub fn new(host_label: impl Into<String>, health: HostHealth) -> Self {
        Self {
            host_label: host_label.into(),
            health,
            grouped: true,
            filter_active: false,
        }
    }

    pub fn grouped(mut self, grouped: bool) -> Self {
        self.grouped = grouped;
        self
    }

    pub fn filter_active(mut self, active: bool) -> Self {
        self.filter_active = active;
        self
    }

    #[ui]
    pub fn build(self) -> El {
        let dot_color = match self.health {
            HostHealth::Online => ColorToken::Success,
            HostHealth::Syncing => ColorToken::Accent,
            HostHealth::Offline => ColorToken::Warning,
        };
        let host_pill = interactive_hand(
            row()
                .h(24.0)
                .px(7.0)
                .gap(6.0)
                .align(AlignItems::Center)
                .rounded(Radius::Full)
                .select_none()
                .motion_color()
                .when(State::HOVER, |s| s.bg(ColorToken::SurfaceHover))
                .child(
                    el().size(6.0)
                        .shrink(0.0)
                        .rounded(Radius::Full)
                        .bg(dot_color)
                        .a11y_hidden(),
                )
                .child(
                    text(self.host_label)
                        .text_size(11.5)
                        .text_weight(500)
                        .text_color(if self.health == HostHealth::Offline {
                            ColorToken::Warning
                        } else {
                            ColorToken::TextMuted
                        }),
                ),
        );

        let view_glyph = if self.grouped {
            icons::FOLDERS
        } else {
            icons::LIST_BULLETS
        };

        row()
            .w(rel(1.0))
            .h(36.0)
            .px(8.0)
            .align(AlignItems::Center)
            .justify(JustifyContent::SpaceBetween)
            .child(
                row()
                    .align(AlignItems::Center)
                    .gap(2.0)
                    .child(
                        IconAction::ghost(icons::GEAR, "Settings")
                            .size(24.0)
                            .icon_size(13.5),
                    )
                    .child(host_pill),
            )
            .child(
                row()
                    .align(AlignItems::Center)
                    .gap(2.0)
                    .child(
                        IconAction::ghost(view_glyph, "Switch sidebar layout")
                            .size(24.0)
                            .icon_size(13.0),
                    )
                    .child(
                        IconAction::ghost(icons::FUNNEL, "Filter threads")
                            .size(24.0)
                            .icon_size(13.0)
                            .build()
                            .text_color(if self.filter_active {
                                ColorToken::Accent
                            } else {
                                ColorToken::TextMuted
                            }),
                    ),
            )
    }
}

impl IntoView for SidebarFooterBar {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}

/// Hardware / runtime class for an environment or paired mobile device.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeviceKind {
    Desktop,
    Server,
    Phone,
    Tablet,
}

impl DeviceKind {
    const fn glyph(self) -> icons::PhosphorIcon {
        match self {
            Self::Desktop => icons::LAPTOP,
            Self::Server => icons::HARD_DRIVES,
            Self::Phone => icons::DEVICE_MOBILE,
            Self::Tablet => icons::DEVICE_TABLET,
        }
    }
}

/// Single paired host or mobile device entry inside [`HostsPopoverCard`].
pub struct HostEntry {
    pub name: String,
    pub kind: DeviceKind,
    pub transport: String,
    pub detail: String,
    pub health: HostHealth,
    pub active_threads: usize,
    pub filtered: bool,
}

impl HostEntry {
    pub fn new(
        name: impl Into<String>,
        transport: impl Into<String>,
        detail: impl Into<String>,
        health: HostHealth,
        active_threads: usize,
    ) -> Self {
        Self {
            name: name.into(),
            kind: DeviceKind::Desktop,
            transport: transport.into(),
            detail: detail.into(),
            health,
            active_threads,
            filtered: false,
        }
    }

    pub fn kind(mut self, kind: DeviceKind) -> Self {
        self.kind = kind;
        self
    }

    pub fn filtered(mut self, filtered: bool) -> Self {
        self.filtered = filtered;
        self
    }
}

/// Z2 Metal Liquid Glass popover anchored to the bottom Host Environment Pill.
pub struct HostsPopoverCard {
    hosts: Vec<HostEntry>,
    devices: Vec<HostEntry>,
}

impl HostsPopoverCard {
    pub fn new(hosts: Vec<HostEntry>) -> Self {
        Self {
            hosts,
            devices: Vec::new(),
        }
    }

    pub fn paired_devices(mut self, devices: Vec<HostEntry>) -> Self {
        self.devices = devices;
        self
    }

    #[ui]
    fn render_entry(host: HostEntry, is_device: bool) -> El {
        let dot = match host.health {
            HostHealth::Online => ColorToken::Success,
            HostHealth::Syncing => ColorToken::Accent,
            HostHealth::Offline => ColorToken::Warning,
        };
        let count_label = if is_device {
            match host.health {
                HostHealth::Online => "synced".to_owned(),
                HostHealth::Syncing => "syncing".to_owned(),
                HostHealth::Offline => "offline".to_owned(),
            }
        } else if host.active_threads == 0 {
            "idle".to_owned()
        } else {
            format!("{} active", host.active_threads)
        };
        let mut item = interactive_hand(
            row()
                .w(rel(1.0))
                .min_w(0.0)
                .px(8.0)
                .py(6.0)
                .gap(8.0)
                .align(AlignItems::Center)
                .rounded(8.0)
                .select_none()
                .when(State::HOVER, |s| s.bg(ColorToken::SurfaceHover.alpha(0.75)))
                .child(
                    row()
                        .position(Position::Relative)
                        .size(16.0)
                        .shrink(0.0)
                        .align(AlignItems::Center)
                        .justify(JustifyContent::Center)
                        .a11y_hidden()
                        .child(
                            icon(host.kind.glyph().into())
                                .size(13.5)
                                .text_color(ColorToken::TextMuted),
                        )
                        .child(
                            el().position(Position::Absolute)
                                .right(0.0)
                                .bottom(0.0)
                                .size(5.5)
                                .rounded(Radius::Full)
                                .bg(dot),
                        ),
                )
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .gap(1.0)
                        .child(
                            row()
                                .align(AlignItems::Center)
                                .gap(6.0)
                                .child(
                                    text(host.name)
                                        .text_size(12.5)
                                        .text_weight(500)
                                        .text_color(ColorToken::Text),
                                )
                                .child(
                                    mono_meta(host.transport).text_color(ColorToken::TextSubtle),
                                ),
                        )
                        .child(
                            mono_meta(host.detail)
                                .text_color(ColorToken::TextSubtle)
                                .max_lines(1)
                                .text_overflow(TextOverflow::Ellipsis),
                        ),
                )
                .child(
                    mono_meta(count_label)
                        .text_color(if host.health == HostHealth::Offline {
                            ColorToken::Warning
                        } else {
                            ColorToken::TextMuted
                        })
                        .shrink(0.0),
                ),
        );
        if host.filtered {
            item = item
                .position(Position::Relative)
                .light(|s| s.bg(ColorToken::SurfaceHover.alpha(0.82)))
                .dark(|s| s.bg(ColorToken::SurfaceHover.alpha(0.72)))
                .child(
                    icon(icons::CHECK.into())
                        .size(12.0)
                        .text_color(ColorToken::Accent)
                        .a11y_hidden(),
                )
                .child(tactile_sheen_overlay(
                    Radius::from(8.0),
                    TactileSheen::SelectedPill,
                ));
        }
        item
    }

    #[ui]
    pub fn build(self) -> El {
        let mut rows = col().w(rel(1.0)).min_w(0.0).gap(2.0);
        for host in self.hosts {
            rows = rows.child(Self::render_entry(host, false));
        }

        let devices_section = (!self.devices.is_empty()).then(|| {
            let mut list = col().w(rel(1.0)).min_w(0.0).gap(2.0);
            for dev in self.devices {
                list = list.child(Self::render_entry(dev, true));
            }
            col()
                .w(rel(1.0))
                .gap(4.0)
                .child(feathered_divider())
                .child(
                    row()
                        .w(rel(1.0))
                        .px(8.0)
                        .pt(2.0)
                        .align(AlignItems::Center)
                        .justify(JustifyContent::SpaceBetween)
                        .child(
                            text("Paired Devices")
                                .text_xs()
                                .text_weight(600)
                                .text_color(ColorToken::TextMuted),
                        )
                        .child(mono_meta("E2EE roster").text_color(ColorToken::TextSubtle)),
                )
                .child(list)
        });

        let footer = interactive_hand(
            row()
                .w(rel(1.0))
                .h(28.0)
                .px(8.0)
                .gap(6.0)
                .align(AlignItems::Center)
                .rounded(7.0)
                .select_none()
                .when(State::HOVER, |s| s.bg(ColorToken::SurfaceHover.alpha(0.75)))
                .child(
                    icon(icons::PLUS.into())
                        .size(12.0)
                        .text_color(ColorToken::TextMuted)
                        .a11y_hidden(),
                )
                .child(
                    text("Pair host, SSH, or mobile device…")
                        .text_xs()
                        .text_weight(500)
                        .text_color(ColorToken::TextMuted),
                ),
        );

        apply_liquid_glass_sidebar(
            col()
                .w(292.0)
                .p(8.0)
                .gap(6.0)
                .rounded(14.0)
                .border(0.0)
                .child(
                    row()
                        .w(rel(1.0))
                        .px(8.0)
                        .pt(2.0)
                        .align(AlignItems::Center)
                        .justify(JustifyContent::SpaceBetween)
                        .child(
                            text("Execution Hosts")
                                .text_xs()
                                .text_weight(600)
                                .text_color(ColorToken::TextMuted),
                        )
                        .child(mono_meta("octoii-tunnel").text_color(ColorToken::TextSubtle)),
                )
                .child(rows)
                .children(devices_section)
                .child(feathered_divider())
                .child(footer),
        )
    }
}

impl IntoView for HostsPopoverCard {
    fn into_view(self) -> View {
        self.build().into_view()
    }
}
