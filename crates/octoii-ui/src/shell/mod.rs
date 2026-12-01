//! Window layout and application shell.

mod actions;

use std::sync::Arc;

use octara::prelude::*;
use octara_kit::{
    button,
    headless::{Resizable, SwipeDirection, Swipeable},
};
use octoii_client::RuntimeHandle;

use crate::design::{tokens::SIDEBAR_WIDTH, workbench::HAIRLINE};
use crate::selection::Selection;
use crate::{PlatformBridge, bridge::thread_title_text, panel, theme::ThemeSettings};

use octoii_ui_core::{live::ThreadLiveHub, state::WorkbenchPaneWidth};
use octoii_ui_views::panel::PanelState;

use crate::{App, WorkspaceRoute};

const FILL: Length = rel(1.0);
const PANEL_MIN_WIDTH: f32 = 300.0;
const CONVERSATION_MIN_WIDTH: f32 = 420.0;
const PANEL_DEFAULT_WIDTH: f32 = 520.0;
const SIDEBAR_MIN_WIDTH: f32 = 220.0;
const SIDEBAR_MAX_WIDTH: f32 = 460.0;
const SIDEBAR_HANDLE_WIDTH: f32 = 9.0;
const PANEL_HANDLE_WIDTH: f32 = 8.0;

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
    let (documents, highlights) = if cfg!(target_os = "ios") {
        (144, 384)
    } else {
        (512, 1536)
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
        if r.get(app.appearance.theme.window_transparency()) {
            WindowMaterial::Vibrancy(VibrancyMaterial::UnderWindowBackground)
        } else {
            WindowMaterial::Opaque
        }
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
        .bg(ColorToken::Background);
    let ordinary = actions::register_commands(b, app, panel, root.child(selection.toolbar(app)))
        .child(workspace(b, app, selection))
        .child(show(
            move |r| r.get(app.status.error).is_some(),
            move |_| {
                row()
                    .test_id("runtime-error")
                    .align(AlignItems::Center)
                    .gap(8.0)
                    .p(8.0)
                    .border_t(1.0)
                    .border_color(HAIRLINE)
                    .child(
                        text(bind(move |r| r.get(app.status.error).unwrap_or_default())).grow(1.0),
                    )
                    .child(
                        button("Dismiss")
                            .sm()
                            .ghost()
                            .build()
                            .on_press(move |w| w.set(app.status.error, None)),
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
    ) -> Self {
        let available = (width - CONVERSATION_MIN_WIDTH - PANEL_HANDLE_WIDTH).max(PANEL_MIN_WIDTH);
        let desired = match panel {
            PanelPlacement::Split => {
                saved_panel_width.clamp(PANEL_MIN_WIDTH, available) + PANEL_HANDLE_WIDTH
            }
            PanelPlacement::Closed | PanelPlacement::Full => 0.0,
        };
        let sidebar = sidebar_placement(sidebar_open, breakpoint, width, sidebar_width, desired);
        let docked = if sidebar == SidebarPlacement::Docked {
            sidebar_width + SIDEBAR_HANDLE_WIDTH
        } else {
            0.0
        };
        let panel_limit =
            (width - docked - CONVERSATION_MIN_WIDTH - PANEL_HANDLE_WIDTH).max(PANEL_MIN_WIDTH);
        let panel_width = match panel {
            PanelPlacement::Closed => 0.0,
            PanelPlacement::Split => saved_panel_width.clamp(PANEL_MIN_WIDTH, panel_limit),
            PanelPlacement::Full => (width - docked).max(0.0),
        };
        let split_panel = if panel == PanelPlacement::Split {
            panel_width + PANEL_HANDLE_WIDTH
        } else {
            0.0
        };
        Self {
            sidebar,
            panel_width,
            panel_limit,
            center_width: (width - docked - split_panel).max(0.0),
        }
    }
}

#[ui]
fn workspace(b: &mut BuildCx<'_>, app: App, selection: Selection) -> El {
    let saved_panel_width = b.persisted("octoii.panel-width", || PANEL_DEFAULT_WIDTH);
    let sidebar_width = b.persisted("octoii.sidebar-width", || SIDEBAR_WIDTH);
    let viewport = b.viewport();
    let viewport_width = b.memo(move |r| r.get(viewport).size.width);
    let breakpoint = b.breakpoint();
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
    let side_state = crate::sidebar::SidebarState::new(b, app);
    b.provide(side_state);
    let sidebar = crate::sidebar::sidebar(b, app)
        .min_w(0.0)
        .grow(1.0)
        .basis(0.0);
    row().grow(1.0).basis(0.0).min_h(0.0).min_w(0.0).child((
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
                        .bg(ColorToken::Background)
                        .position(Position::Absolute)
                        .left(0.0)
                        .top(0.0)
                        .bottom(0.0)
                        .z(2)
                        .w(width.min(r.get(viewport_width)).max(0.0)),
                }
            })
            .child(sidebar),
        show(
            move |r| {
                !r.get(app.layout.compact) && r.get(sidebar_placement) != SidebarPlacement::Hidden
            },
            move |b| {
                resize_handle(
                    Resizable::new(b, sidebar_width)
                        .bounds(SIDEBAR_MIN_WIDTH, SIDEBAR_MAX_WIDTH)
                        .reset_on_double_press(SIDEBAR_WIDTH),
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
                resize_handle(
                    Resizable::new(b, right_resize).reset_on_double_press(-PANEL_DEFAULT_WIDTH),
                    "panel-splitter",
                    "Resize right panel",
                    PANEL_HANDLE_WIDTH,
                )
            },
        ),
        panel::panel(b, app)
            .contain_strict()
            .shrink(0.0)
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
fn resize_handle(resize: Resizable, id: &'static str, label: &'static str, width: f32) -> El {
    resize
        .handle(
            row()
                .test_id(id)
                .label(label)
                .group("pane-resizer")
                .w(width)
                .h(FILL)
                .shrink(0.0)
                .justify(JustifyContent::Center)
                .cursor(CursorStyle::ResizeLeftRight)
                .focus_visible(|style| style.bg(ColorToken::Focus.alpha(0.12)))
                .child(
                    el().w(1.0)
                        .h(FILL)
                        .a11y_hidden()
                        .bg(HAIRLINE)
                        .when(When::GroupHover("pane-resizer"), |style| {
                            style.bg(ColorToken::Focus)
                        }),
                ),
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
