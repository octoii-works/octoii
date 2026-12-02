//! Window layout and application shell (Zero-Line Rex Glass Desktop & Compact Mobile Router).

mod actions;

use std::sync::Arc;

use octara::prelude::*;
use octara_icons as icons;
use octara_kit::headless::{Resizable, SwipeDirection, Swipeable};
use octoii_client::RuntimeHandle;

use crate::design::{
    feedback::{FeedbackTone, InlineBanner},
    primitives::{ActionButton, IconAction},
    scaffolds::{DetailScaffold, MobileRouterShell, RootScaffold},
    surfaces::HoverGapHandle,
    tokens::{PANE_GAP, PANE_GAP_COMPACT, SIDEBAR_WIDTH},
};
use crate::selection::Selection;
use crate::{PlatformBridge, bridge::thread_title_text, panel, theme::ThemeSettings};

use octoii_ui_core::{live::ThreadLiveHub, state::WorkbenchPaneWidth, theme::TranscriptDensity};
use octoii_ui_views::panel::{PanelState, TabKey, open_tab};

use crate::{App, WorkspaceRoute};

const FILL: Length = rel(1.0);
const PANEL_MIN_WIDTH: f32 = 300.0;
const CONVERSATION_MIN_WIDTH: f32 = 420.0;
const PANEL_DEFAULT_WIDTH: f32 = 520.0;
const SIDEBAR_MIN_WIDTH: f32 = 220.0;
const SIDEBAR_MAX_WIDTH: f32 = 460.0;
const SIDEBAR_HANDLE_WIDTH: f32 = PANE_GAP;
const PANEL_HANDLE_WIDTH: f32 = PANE_GAP;

#[derive(Clone, Copy, PartialEq, Eq)]
enum PanelPlacement {
    Closed,
    Split,
    Full,
}

pub(crate) fn root(
    b: &mut BuildCx<'_>,
    runtime: RuntimeHandle,
    platform: Arc<dyn PlatformBridge>,
    theme: ThemeSettings,
) -> View {
    // Keep parsed Markdown ASTs and syntax-highlighted fence caches strictly bounded
    // across long 1,000–10,000-message sessions (LRU).
    let (documents, highlights) = if cfg!(target_os = "ios") {
        (128, 256)
    } else {
        (256, 768)
    };
    b.provide(octara_markdown::DocumentCache::new(documents, highlights));
    let app = App::new(b, runtime.clone(), platform, theme);
    let transcripts = crate::thread::ViewportMemory::new(b);
    b.provide(transcripts);
    b.provide(app);
    let selection = Selection::bind(b);
    let panel = PanelState::bind(b);
    let hub = ThreadLiveHub::bind(b, app, runtime);
    b.provide(hub);
    b.bind_window_theme(move |r| r.get(app.appearance.active_theme));
    b.bind_window_material(move |r| {
        r.get(app.appearance.theme.interface_style())
            .window_material()
    });
    b.bind_window_title(move |r| {
        if r.with(app.security, Option::is_some) {
            return "Octoii Security".to_owned();
        }
        if r.get(app.layout.section).has_thread()
            && let Some(id) = r.get(app.layout.current)
        {
            r.with_row(app.data.summaries, &id, |thread| {
                format!("{} — Octoii", thread_title_text(thread))
            })
        } else {
            "Octoii".to_owned()
        }
    });
    let root = col()
        .test_id("octoii")
        .size(FILL)
        .bg(move |r: &mut ReadCx<'_>| -> ColorValue {
            match r.get(app.appearance.theme.interface_style()) {
                crate::theme::InterfaceStyle::Glass => Color::TRANSPARENT.into(),
                crate::theme::InterfaceStyle::Classic => ColorToken::Background.into(),
            }
        });
    let ordinary = actions::register_commands(b, app, panel, root.child(selection.toolbar(app)))
        .child(workspace(b, app, selection, panel))
        .child(show(
            move |r| r.get(app.status.error).is_some(),
            move |_| {
                col().px_2().pb(8.0).child(
                    InlineBanner::new(
                        FeedbackTone::Danger,
                        bind(move |r| r.get(app.status.error).unwrap_or_default()),
                    )
                    .test_id("runtime-error")
                    .actions(
                        ActionButton::subtle("Dismiss")
                            .on_press(move |w| w.set(app.status.error, None)),
                    ),
                )
            },
        ))
        .child(sidebar_edge(b, app))
        .child(crate::settings::settings_modal(b, app))
        .child(crate::palette::palette(b, app));
    crate::approval::mount_security_surface(b, app, ordinary)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SidebarPlacement {
    Hidden,
    Docked,
    Drawer,
}

fn sidebar_placement(
    open: bool,
    breakpoint: Breakpoint,
    width: f32,
    sidebar: f32,
    panel: f32,
) -> SidebarPlacement {
    if !open {
        SidebarPlacement::Hidden
    } else if breakpoint == Breakpoint::Compact
        || width - sidebar - SIDEBAR_HANDLE_WIDTH - panel < CONVERSATION_MIN_WIDTH
    {
        SidebarPlacement::Drawer
    } else {
        SidebarPlacement::Docked
    }
}

#[derive(Clone, Copy, PartialEq)]
struct WorkspaceGeometry {
    sidebar: SidebarPlacement,
    panel_width: f32,
    panel_limit: f32,
    center_width: f32,
}

impl WorkspaceGeometry {
    fn resolve(
        panel: PanelPlacement,
        sidebar_open: bool,
        breakpoint: Breakpoint,
        width: f32,
        sidebar_width: f32,
        saved_panel_width: f32,
        gap: f32,
    ) -> Self {
        let outer_x = if breakpoint == Breakpoint::Compact {
            0.0
        } else {
            gap * 2.0
        };
        let usable = (width - outer_x).max(0.0);
        let available = (usable - CONVERSATION_MIN_WIDTH - gap).max(PANEL_MIN_WIDTH);
        let desired = match panel {
            PanelPlacement::Split => saved_panel_width.clamp(PANEL_MIN_WIDTH, available) + gap,
            PanelPlacement::Closed | PanelPlacement::Full => 0.0,
        };
        let sidebar = sidebar_placement(sidebar_open, breakpoint, usable, sidebar_width, desired);
        let docked = if sidebar == SidebarPlacement::Docked {
            sidebar_width + gap
        } else {
            0.0
        };
        let panel_limit = (usable - docked - CONVERSATION_MIN_WIDTH - gap).max(PANEL_MIN_WIDTH);
        let panel_width = match panel {
            PanelPlacement::Closed => 0.0,
            PanelPlacement::Split => saved_panel_width.clamp(PANEL_MIN_WIDTH, panel_limit),
            PanelPlacement::Full => (usable - docked).max(0.0),
        };
        let split_panel = if panel == PanelPlacement::Split {
            panel_width + gap
        } else {
            0.0
        };
        Self {
            sidebar,
            panel_width,
            panel_limit,
            center_width: (usable - docked - split_panel).max(0.0),
        }
    }
}

#[ui]
fn workspace(b: &mut BuildCx<'_>, app: App, selection: Selection, panel_state: PanelState) -> El {
    let side_state = crate::sidebar::SidebarState::new(b, app);
    b.provide(side_state);

    let compact = app.layout.compact;
    col()
        .grow(1.0)
        .basis(0.0)
        .min_h(0.0)
        .min_w(0.0)
        .child(keyed(
            move |r| r.get(compact),
            move |b, &is_compact| {
                if is_compact {
                    compact_workspace(b, app, panel_state)
                } else {
                    desktop_workspace(b, app, selection)
                }
            },
        ))
}

#[ui]
fn compact_workspace(b: &mut BuildCx<'_>, app: App, panel_state: PanelState) -> El {
    let viewport = b.viewport();
    let viewport_width = b.memo(move |r| r.get(viewport).size.width);
    b.provide(WorkbenchPaneWidth(viewport_width));

    let in_detail = b.memo(move |r| {
        !r.get(app.layout.sidebar_open)
            && (r.get(app.layout.current).is_some() || r.get(app.layout.panel_open))
    });

    MobileRouterShell::new(
        in_detail,
        move |b| compact_root(b, app),
        move |b| compact_detail(b, app, panel_state, viewport_width),
    )
    .test_id("mobile-router-shell")
    .build()
}

#[ui]
fn compact_root(b: &mut BuildCx<'_>, app: App) -> El {
    let top_bar = row()
        .w(rel(1.0))
        .align(AlignItems::Center)
        .justify(JustifyContent::SpaceBetween)
        .child(
            IconAction::circle(icons::MAGNIFYING_GLASS, "Filter sessions")
                .size(32.0)
                .test_id("show-sidebar")
                .on_press(move |w| {
                    w.set(app.layout.sidebar_open, true);
                }),
        )
        .child(text("Octoii").text_sm().text_weight(600).select_none())
        .child(
            IconAction::circle(icons::PLUS, "New thread")
                .size(32.0)
                .test_id("mobile-new-thread")
                .on_press(|w| w.request_command("octoii.new")),
        );

    let quick_ask = row()
        .w(rel(1.0))
        .align(AlignItems::Center)
        .gap_2()
        .child(
            IconAction::ghost(icons::PLUS, "New thread")
                .size(24.0)
                .on_press(|w| w.request_command("octoii.new")),
        )
        .child(
            text("Ask anything...")
                .grow(1.0)
                .text_sm()
                .text_color(ColorToken::TextMuted)
                .select_none()
                .role(Role::Button)
                .focusable()
                .test_id("mobile-quick-ask")
                .on_press(move |w| {
                    w.set(app.layout.sidebar_open, false);
                    w.request_command("octoii.new");
                }),
        )
        .child(
            IconAction::circle(icons::ARROW_UP, "Start")
                .size(26.0)
                .on_press(|w| w.request_command("octoii.new")),
        );

    let active_mode = app.layout.sidebar_active;
    let bottom_nav = row()
        .w(rel(1.0))
        .align(AlignItems::Center)
        .justify(JustifyContent::SpaceAround)
        .child(
            IconAction::ghost(icons::CHAT_CIRCLE, "Sessions")
                .size(36.0)
                .test_id("mobile-nav-sessions")
                .on_press(move |w| w.set(active_mode, false))
                .build()
                .style_with(move |r, s| {
                    if !r.get(active_mode) {
                        s.bg(ColorToken::SurfaceSelected)
                            .text_color(ColorToken::Text)
                    } else {
                        s
                    }
                }),
        )
        .child(
            IconAction::ghost(icons::FUNNEL_SIMPLE, "Activity")
                .size(36.0)
                .test_id("mobile-nav-activity")
                .on_press(move |w| w.set(active_mode, true))
                .build()
                .style_with(move |r, s| {
                    if r.get(active_mode) {
                        s.bg(ColorToken::SurfaceSelected)
                            .text_color(ColorToken::Text)
                    } else {
                        s
                    }
                }),
        )
        .child(
            IconAction::ghost(icons::MAGNIFYING_GLASS, "Go to Anything")
                .size(36.0)
                .test_id("mobile-nav-commands")
                .on_press(|w| w.request_command("octoii.commands")),
        )
        .child(
            IconAction::ghost(icons::GEAR_SIX, "Settings")
                .size(36.0)
                .test_id("sidebar-settings")
                .on_press(|w| w.request_command("octoii.settings")),
        );

    RootScaffold::new(crate::sidebar::sidebar(b, app), bottom_nav)
        .top_bar(top_bar)
        .quick_ask(quick_ask)
        .test_id("mobile-root-scaffold")
        .build()
}

#[ui]
fn compact_detail(
    _b: &mut BuildCx<'_>,
    app: App,
    panel_state: PanelState,
    viewport_width: Memo<f32>,
) -> El {
    let header = row()
        .w(rel(1.0))
        .align(AlignItems::Center)
        .justify(JustifyContent::SpaceBetween)
        .gap_2()
        .child(
            IconAction::circle(icons::CARET_LEFT, "Back to sessions")
                .size(32.0)
                .test_id("show-sidebar")
                .on_press(move |w| {
                    if w.get(app.layout.panel_open) {
                        w.set(app.layout.panel_open, false);
                    } else {
                        w.set(app.layout.sidebar_open, true);
                    }
                }),
        )
        .child(
            row()
                .test_id("mobile-detail-title")
                .h(26.0)
                .px_3()
                .rounded(Radius::Full)
                .bg(ColorToken::SurfaceElevated)
                .align(AlignItems::Center)
                .min_w(0.0)
                .child(
                    text(bind(move |r| {
                        r.get(app.layout.current)
                            .and_then(|id| {
                                r.with_row(app.data.summaries, &id, |s| {
                                    s.map(|t| thread_title_text(Some(t)).to_owned())
                                })
                            })
                            .unwrap_or_else(|| "Thread".to_owned())
                    }))
                    .test_id("thread-title")
                    .role(Role::Heading)
                    .level(1)
                    .text_xs()
                    .text_weight(500)
                    .max_lines(1)
                    .text_overflow(TextOverflow::Ellipsis)
                    .select_none(),
                ),
        )
        .child(
            IconAction::circle(icons::DOTS_THREE, "Commands")
                .size(32.0)
                .test_id("mobile-detail-more")
                .on_press(|w| w.request_command("octoii.commands")),
        );

    let body = col().size(FILL).min_w(0.0).min_h(0.0).child(keyed(
        move |r| r.get(app.layout.panel_open),
        move |b, &showing_panel| {
            if showing_panel {
                panel::panel(b, app)
            } else {
                crate::thread::conversation(b, app, viewport_width)
            }
        },
    ));

    let switcher = row()
        .align(AlignItems::Center)
        .gap_1()
        .child(
            IconAction::ghost(icons::CHAT_CIRCLE, "Thread")
                .size(30.0)
                .test_id("mobile-pane-thread")
                .on_press(move |w| w.set(app.layout.panel_open, false)),
        )
        .child(
            IconAction::ghost(icons::GIT_DIFF, "Changes")
                .size(30.0)
                .test_id("mobile-pane-changes")
                .on_press(move |w| {
                    if let Some(thread) = w.get(app.layout.current) {
                        open_tab(w, app, panel_state, &thread, TabKey::Changes);
                    }
                }),
        )
        .child(
            IconAction::ghost(icons::FILES, "Files")
                .size(30.0)
                .test_id("mobile-pane-files")
                .on_press(move |w| {
                    if let Some(thread) = w.get(app.layout.current) {
                        open_tab(w, app, panel_state, &thread, TabKey::Files);
                    }
                }),
        )
        .child(
            IconAction::ghost(icons::TERMINAL, "Terminal")
                .size(30.0)
                .test_id("mobile-pane-terminal")
                .on_press(move |w| {
                    if let Some(thread) = w.get(app.layout.current) {
                        open_tab(w, app, panel_state, &thread, TabKey::Terminals);
                    }
                }),
        );

    DetailScaffold::new(header, body)
        .pane_switcher(switcher)
        .test_id("mobile-detail-scaffold")
        .build()
}

#[ui]
fn desktop_workspace(b: &mut BuildCx<'_>, app: App, selection: Selection) -> El {
    let saved_panel_width = b.persisted("octoii.panel-width", || PANEL_DEFAULT_WIDTH);
    let sidebar_width = b.persisted("octoii.sidebar-width", || SIDEBAR_WIDTH);
    let viewport = b.viewport();
    let viewport_width = b.memo(move |r| r.get(viewport).size.width);
    let breakpoint = b.breakpoint();
    let gap = b.memo(move |r| match r.get(app.appearance.theme.density()) {
        TranscriptDensity::Comfortable => PANE_GAP,
        TranscriptDensity::Compact => PANE_GAP_COMPACT,
    });
    let placement = b.memo(move |r| {
        if !r.get(app.layout.panel_open) {
            PanelPlacement::Closed
        } else if r.get(app.layout.compact) || r.get(app.layout.panel_filled) {
            PanelPlacement::Full
        } else {
            PanelPlacement::Split
        }
    });
    let geometry = b.memo(move |r| {
        WorkspaceGeometry::resolve(
            r.get(placement),
            r.get(app.layout.sidebar_open) && !r.get(app.layout.main_zoomed),
            r.get(breakpoint),
            r.get(viewport_width),
            r.get(sidebar_width),
            r.get(saved_panel_width),
            r.get(gap),
        )
    });
    let sidebar_placement = b.memo(move |r| r.get(geometry).sidebar);
    let panel_width = b.memo(move |r| r.get(geometry).panel_width);
    b.provide(WorkbenchPaneWidth(panel_width));
    let right_resize = b.binding(
        move |r| -r.get(geometry).panel_width,
        move |w, extent| {
            let max = w.get(geometry).panel_limit;
            w.set_if_changed(saved_panel_width, (-extent).clamp(PANEL_MIN_WIDTH, max));
        },
    );
    b.watch(
        move |r| r.get(placement) == PanelPlacement::Full,
        move |w, full, _| {
            if *full {
                selection.clear(w);
                if w.get(app.layout.section) == WorkspaceRoute::Workbench {
                    w.request_command_after_commit("workbench.focus-route");
                }
            }
        },
    );
    let center_width = b.memo(move |r| r.get(geometry).center_width);
    let side_group = LayerGroupId::new();
    let sidebar = crate::sidebar::sidebar(b, app)
        .min_w(0.0)
        .grow(1.0)
        .basis(0.0);
    row()
        .grow(1.0)
        .basis(0.0)
        .min_h(0.0)
        .min_w(0.0)
        .style_with(move |r, style| {
            let inset = r.get(gap);
            let docked = r.get(sidebar_placement) == SidebarPlacement::Docked;
            style
                .pr(inset)
                .pl(if docked { 0.0 } else { inset })
                .py(inset)
        })
        .child((
            show(
                move |r| r.get(sidebar_placement) == SidebarPlacement::Drawer,
                move |_| {
                    el().test_id("sidebar-drawer")
                        .role(Role::Dialog)
                        .label("Threads")
                        .absolute()
                        .inset(0.0)
                        .z(1)
                        .bg(ColorToken::Text.alpha(0.16))
                        .layer_group(side_group)
                        .layer(LayerPolicy::modal(), move |w| {
                            w.set(app.layout.sidebar_open, false)
                        })
                        .on_press(move |w| w.set(app.layout.sidebar_open, false))
                },
            ),
            row()
                .test_id("sidebar-shell")
                .contain_strict()
                .layer_group(side_group)
                .min_h(0.0)
                .h(FILL)
                .shrink(0.0)
                .style_with(move |r, style| {
                    let width = r.get(sidebar_width);
                    match r.get(sidebar_placement) {
                        SidebarPlacement::Hidden => style.display(Display::None),
                        SidebarPlacement::Docked => style.bg(Color::TRANSPARENT).w(width),
                        SidebarPlacement::Drawer => style
                            .bg(Color::TRANSPARENT)
                            .position(Position::Absolute)
                            .left(0.0)
                            .top(0.0)
                            .bottom(0.0)
                            .z(2)
                            .w(width.min(r.get(viewport_width)).max(0.0)),
                    }
                })
                .child(show(
                    move |r| r.get(sidebar_placement) == SidebarPlacement::Drawer,
                    |_| {
                        crate::design::gpu::apply_liquid_glass_sidebar(
                            el().absolute().inset(0.0).a11y_hidden(),
                        )
                    },
                ))
                .child(sidebar),
            show(
                move |r| {
                    !r.get(app.layout.compact)
                        && r.get(sidebar_placement) != SidebarPlacement::Hidden
                },
                move |b| {
                    let resizable = Resizable::new(b, sidebar_width)
                        .bounds(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH)
                        .reset_on_double_press(SIDEBAR_WIDTH);
                    resize_handle(
                        b,
                        resizable,
                        "sidebar-splitter",
                        "Resize sidebar",
                        SIDEBAR_HANDLE_WIDTH,
                    )
                    .layer_group(side_group)
                    .style_with(move |r, style| {
                        if r.get(sidebar_placement) == SidebarPlacement::Drawer {
                            style
                                .position(Position::Absolute)
                                .top(0.0)
                                .bottom(0.0)
                                .left(r.get(sidebar_width))
                                .z(3)
                        } else {
                            style
                        }
                    })
                },
            ),
            col()
                .shrink(0.0)
                .min_w(0.0)
                .min_h(0.0)
                .h(FILL)
                .contain_strict()
                .style_with(move |r, style| {
                    if r.get(placement) == PanelPlacement::Full {
                        style.display(Display::None)
                    } else {
                        style.w(r.get(center_width))
                    }
                })
                .child(keyed(
                    move |r| match r.get(app.layout.section) {
                        WorkspaceRoute::Workbench => WorkspaceRoute::Thread,
                        route => route,
                    },
                    move |b, route| match route {
                        WorkspaceRoute::Automations => crate::automations::automations(b, app),
                        WorkspaceRoute::Thread | WorkspaceRoute::Workbench => {
                            crate::thread::conversation(b, app, center_width)
                        }
                    },
                )),
            show(
                move |r| r.get(placement) == PanelPlacement::Split,
                move |b| {
                    let resizable =
                        Resizable::new(b, right_resize).reset_on_double_press(-PANEL_DEFAULT_WIDTH);
                    resize_handle(
                        b,
                        resizable,
                        "panel-splitter",
                        "Resize right pane",
                        PANEL_HANDLE_WIDTH,
                    )
                },
            ),
            panel::panel(b, app)
                .contain_strict()
                .shrink(0.0)
                .h(FILL)
                .style_with(move |r, style| {
                    if r.get(placement) == PanelPlacement::Closed {
                        style.display(Display::None)
                    } else {
                        style.w(r.get(panel_width))
                    }
                }),
        ))
}

#[ui]
fn resize_handle(
    b: &mut BuildCx<'_>,
    resize: Resizable,
    id: &'static str,
    label: &'static str,
    width: f32,
) -> El {
    resize
        .handle(
            HoverGapHandle::vertical()
                .gap(width)
                .test_id(id)
                .build(b)
                .label(label),
        )
        .on_double_press(|w| w.notify_module(HapticToken::Selection))
}

fn sidebar_edge(b: &mut BuildCx<'_>, app: App) -> View {
    let swipe = Swipeable::new(b, SwipeDirection::Right, [0.0, 84.0], 0);
    b.watch(
        move |r| swipe.detent(r),
        move |w, detent, _| {
            if *detent == 1 {
                w.set(app.layout.sidebar_open, true);
                swipe.snap_to(w, 0);
            }
        },
    );
    show(
        move |r| {
            r.get(app.layout.compact)
                && !r.get(app.layout.sidebar_open)
                && !r.get(app.layout.panel_open)
        },
        move |_| {
            swipe.handle(
                el().test_id("sidebar-edge")
                    .absolute()
                    .left(0.0)
                    .top(64.0)
                    .bottom(104.0)
                    .w(12.0)
                    .a11y_hidden(),
            )
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidebar_docks_only_if_the_conversation_keeps_its_reading_width() {
        let fits = SIDEBAR_WIDTH + SIDEBAR_HANDLE_WIDTH + 520.0 + CONVERSATION_MIN_WIDTH;
        assert!(matches!(
            sidebar_placement(true, Breakpoint::Medium, fits, SIDEBAR_WIDTH, 520.0),
            SidebarPlacement::Docked
        ));
        assert!(matches!(
            sidebar_placement(true, Breakpoint::Medium, fits - 1.0, SIDEBAR_WIDTH, 520.0),
            SidebarPlacement::Drawer
        ));
        assert!(matches!(
            sidebar_placement(true, Breakpoint::Compact, fits, SIDEBAR_WIDTH, 0.0),
            SidebarPlacement::Drawer
        ));
        assert!(matches!(
            sidebar_placement(false, Breakpoint::Medium, fits, SIDEBAR_WIDTH, 0.0),
            SidebarPlacement::Hidden
        ));
    }
}
