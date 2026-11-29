//! Window layout and application shell.

mod actions;

use std::sync::Arc;

use octara::prelude::*;
use octara_kit::{ButtonVariant, Size as ControlSize, button, headless::DialogState, splitter};
use octoii_client::RuntimeHandle;

use crate::design::tokens::SIDEBAR_WIDTH;
use crate::selection::Selection;
use crate::{PlatformBridge, bridge::thread_title_text, panel, theme::ThemeSettings};

use octoii_ui_core::live::ThreadLiveHub;
use octoii_ui_views::panel::PanelState;

use crate::{App, Section};

const FILL: Length = rel(1.0);
const PANEL_MIN_WIDTH: f32 = 300.0;
const NON_PANEL_WIDTH: f32 = 540.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum PanelPlacement {
    Closed,
    Split,
    Full,
}

fn max_panel_width(viewport: f32) -> f32 {
    (viewport - NON_PANEL_WIDTH).max(PANEL_MIN_WIDTH)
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
    b.bind_window_material(move |r| r.get(app.appearance.material));
    b.bind_window_title(move |r| {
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
    actions::register_commands(b, app, panel, root.child(selection.toolbar(app)))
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
                        button("Dismiss", ControlSize::Sm, ButtonVariant::Ghost)
                            .on_press(move |w| w.set(app.status.error, None)),
                    )
            },
        ))
        .child(compact_sidebar(b, app))
        .child(show(
            move |r| {
                r.get(app.layout.compact)
                    && !r.get(app.layout.sidebar_open)
                    && !r.get(app.layout.panel_open)
            },
            move |_| {
                el().test_id("sidebar-edge")
                    .position(Position::Absolute)
                    .left(0.0)
                    .top(64.0)
                    .bottom(104.0)
                    .w(12.0)
                    .a11y_hidden()
                    .on_drag(move |w, event| {
                        if event.displacement.x > 42.0 {
                            w.set_if_changed(app.layout.sidebar_open, true);
                        }
                    })
            },
        ))
        .child(crate::settings::settings_modal(b, app))
        .child(crate::palette::palette(b, app))
        .into()
}

fn workspace(b: &mut BuildCx<'_>, app: App, selection: Selection, splitter_width: f32) -> El {
    let saved_panel_width = b.persisted("octoii.panel-width", || 520.0_f32);
    let viewport = b.viewport();
    let viewport_width = b.memo(move |r| r.get(viewport).size.width);
    let split_width = b.memo(move |r| {
        r.get(saved_panel_width)
            .clamp(PANEL_MIN_WIDTH, max_panel_width(r.get(viewport_width)))
    });
    let splitter_value = b.binding(
        move |r| -r.get(split_width),
        move |w, value: f32| {
            let max = max_panel_width(w.get(viewport_width));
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
    let inline_sidebar =
        b.memo(move |r| r.get(app.layout.sidebar_open) && !r.get(app.layout.compact));
    // Resolve responsiveness in the same transaction that assigns the pane widths.
    let center_width = b.memo(move |r| {
        let sidebar = if r.get(inline_sidebar) {
            SIDEBAR_WIDTH
        } else {
            0.0
        };
        let right = if r.get(placement) == PanelPlacement::Split {
            splitter_width + r.get(split_width)
        } else {
            0.0
        };
        (r.get(viewport_width) - sidebar - right).max(0.0)
    });
    row()
        .grow(1.0)
        .basis(0.0)
        .min_h(0.0)
        .child(show(
            move |r| r.get(inline_sidebar),
            move |b| {
                crate::sidebar::sidebar(b, app)
                    .w(SIDEBAR_WIDTH)
                    .shrink(0.0)
                    .h(FILL)
            },
        ))
        .child(
            col()
                .shrink(0.0)
                .min_w(0.0)
                .min_h(0.0)
                .contain_strict()
                .bg(ColorToken::Surface)
                // A full panel covers the workspace without resetting its conversation state.
                .style_with(move |r, style| {
                    if r.get(placement) == PanelPlacement::Full {
                        style.display(Display::None)
                    } else {
                        style.w(r.get(center_width))
                    }
                })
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
                splitter(b, "panel-splitter", splitter_value)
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
