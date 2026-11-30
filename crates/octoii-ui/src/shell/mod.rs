//! Window layout and application shell.

mod actions;
mod advisories;

use std::sync::Arc;

use octara::prelude::*;
use octara_kit::{
    button,
    headless::{DialogState, SwipeDirection, Swipeable},
    splitter,
};
use octoii_client::RuntimeHandle;

use crate::design::tokens::SIDEBAR_WIDTH;
use crate::selection::Selection;
use crate::{PlatformBridge, bridge::thread_title_text, panel, theme::ThemeSettings};

use octoii_ui_core::live::ThreadLiveHub;
use octoii_ui_views::panel::PanelState;

use crate::{App, Section};

const FILL: Length = rel(1.0);
const PANEL_MIN_WIDTH: f32 = 300.0;
const CONVERSATION_MIN_WIDTH: f32 = 284.0;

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
    splitter_width: f32,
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
        if r.with(app.security, Option::is_some) {
            WindowMaterial::Opaque
        } else {
            r.get(app.appearance.material)
        }
    });
    b.bind_window_title(move |r| {
        if r.with(app.security, Option::is_some) {
            return "Octoii Security".to_owned();
        }
        if r.get(app.layout.section) == Section::Thread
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
            match r.get(app.appearance.material) {
                WindowMaterial::Opaque => ColorToken::Background.into(),
                WindowMaterial::Vibrancy(_) => Color::TRANSPARENT.into(),
            }
        });
    let ordinary = actions::register_commands(b, app, panel, root.child(selection.toolbar(app)))
        .child(workspace(b, app, selection, splitter_width))
        .child(show(
            move |r| r.get(app.status.error).is_some(),
            move |_| {
                row()
                    .test_id("runtime-error")
                    .align(AlignItems::Center)
                    .gap(8.0)
                    .p(8.0)
                    .bg(ColorToken::Surface)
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
        .child(compact_sidebar(b, app))
        .child(sidebar_edge(b, app))
        .child(crate::settings::settings_modal(b, app))
        .child(crate::palette::palette(b, app));
    crate::approval::mount_security_surface(b, app, ordinary)
}

#[ui]
fn workspace(b: &mut BuildCx<'_>, app: App, selection: Selection, splitter_width: f32) -> El {
    let saved_panel_width = b.persisted("octoii.panel-width", || 520.0_f32);
    let sidebar_width = b.persisted("octoii.sidebar-width", || SIDEBAR_WIDTH);
    let sidebar_size = b.binding(
        move |r| r.get(sidebar_width),
        move |w, width: f32| {
            w.set_if_changed(sidebar_width, width.clamp(228.0, 380.0));
        },
    );
    let viewport = b.viewport();
    let viewport_width = b.memo(move |r| r.get(viewport).size.width);
    let inline_sidebar =
        b.memo(move |r| r.get(app.layout.sidebar_open) && !r.get(app.layout.compact));
    let resize_sidebar = b.memo(move |r| r.get(inline_sidebar) && app.has_workbench(r));
    let sidebar_extent = b.memo(move |r| {
        if !r.get(inline_sidebar) {
            0.0
        } else if r.get(resize_sidebar) {
            r.get(sidebar_size) + splitter_width
        } else {
            r.get(sidebar_size)
        }
    });
    let panel_limit = b.memo(move |r| {
        (r.get(viewport_width) - r.get(sidebar_extent) - CONVERSATION_MIN_WIDTH - splitter_width)
            .max(PANEL_MIN_WIDTH)
    });
    let split_width = b.memo(move |r| {
        r.get(saved_panel_width)
            .clamp(PANEL_MIN_WIDTH, r.get(panel_limit))
    });
    let splitter_value = b.binding(
        move |r| -r.get(split_width),
        move |w, value: f32| {
            let max = w.get(panel_limit);
            w.set_if_changed(saved_panel_width, (-value).clamp(PANEL_MIN_WIDTH, max));
        },
    );
    let placement = b.memo(move |r| {
        if !r.get(app.layout.panel_open) {
            PanelPlacement::Closed
        } else if r.get(app.layout.compact) || r.get(app.layout.panel_filled) {
            PanelPlacement::Full
        } else {
            PanelPlacement::Split
        }
    });
    b.watch(
        move |r| r.get(placement) == PanelPlacement::Full,
        move |w, full, _| {
            if *full {
                selection.clear(w);
            }
        },
    );
    // Resolve responsiveness in the same transaction that assigns the pane widths.
    let center_width = b.memo(move |r| {
        let right = if r.get(placement) == PanelPlacement::Split {
            splitter_width + r.get(split_width)
        } else {
            0.0
        };
        (r.get(viewport_width) - r.get(sidebar_extent) - right).max(0.0)
    });
    row()
        .grow(1.0)
        .basis(0.0)
        .min_h(0.0)
        .child(show(
            move |r| r.get(inline_sidebar),
            move |b| {
                crate::sidebar::sidebar(b, app)
                    .style_with(move |r, style| style.w(r.get(sidebar_size)))
                    .shrink(0.0)
                    .h(FILL)
            },
        ))
        .child(show(
            move |r| r.get(resize_sidebar),
            move |b| {
                splitter(sidebar_size)
                    .test_id("sidebar-splitter")
                    .build(b)
                    .w(splitter_width)
            },
        ))
        .child(
            col()
                .shrink(0.0)
                .min_w(0.0)
                .min_h(0.0)
                .contain_strict()
                .material(MaterialToken::Surface)
                // A full panel covers the workspace without resetting its conversation state.
                .style_with(move |r, style| {
                    if r.get(placement) == PanelPlacement::Full {
                        style.display(Display::None)
                    } else {
                        style.w(r.get(center_width))
                    }
                })
                .child(advisories::notices(b, app))
                .child(keyed(
                    move |r| format!("{:?}", r.get(app.layout.section)),
                    move |b, section| match section.as_str() {
                        "Automations" => crate::automations::automations(b, app),
                        _ => crate::thread::conversation(b, app, center_width),
                    },
                )),
        )
        .child(show(
            move |r| r.get(placement) == PanelPlacement::Split,
            move |b| {
                splitter(splitter_value)
                    .test_id("panel-splitter")
                    .build(b)
                    .w(splitter_width)
                    .bg(ColorToken::Surface)
            },
        ))
        .child(show(
            move |r| r.get(placement) != PanelPlacement::Closed,
            move |b| {
                panel::panel(b, app)
                    .contain_strict()
                    .style_with(move |r, style| match r.get(placement) {
                        PanelPlacement::Split => style.w(r.get(split_width)).shrink(0.0),
                        _ => style.grow(1.0).basis(0.0),
                    })
            },
        ))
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

fn compact_sidebar(b: &mut BuildCx<'_>, app: App) -> View {
    let open = b.binding(
        move |r| r.get(app.layout.compact) && r.get(app.layout.sidebar_open),
        move |w, open| w.set(app.layout.sidebar_open, open),
    );
    let drawer = DialogState::controlled(open);
    drawer
        .root(el().position(Position::Absolute).size(0.0), move |b| {
            let viewport = b.viewport();
            let sidebar = crate::sidebar::sidebar(b, app);
            row()
                .position(Position::Absolute)
                .inset(0.0)
                .size(FILL)
                .child(
                    drawer.backdrop(
                        el().position(Position::Absolute)
                            .inset(0.0)
                            .size(FILL)
                            .bg(Color::BLACK.multiply_alpha(0.24)),
                    ),
                )
                .child(
                    drawer.panel(
                        col()
                            .test_id("sidebar-drawer")
                            .label("Threads")
                            .h(FILL)
                            .shrink(0.0)
                            .style_with(move |r, style| {
                                style.w((r.get(viewport).size.width - 40.0).clamp(200.0, 310.0))
                            })
                            .child(sidebar),
                    ),
                )
        })
        .into()
}
