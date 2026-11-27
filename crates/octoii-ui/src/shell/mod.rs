//! Window layout and application shell.

mod actions;
mod state;

use std::sync::Arc;

use octara::prelude::*;
use octara_kit::{ButtonVariant, Size as ControlSize, button, headless::DialogState, splitter};
use octoii_runtime::RuntimeHandle;

use crate::{
    PlatformBridge, bridge::thread_title_text, panel, theme::ThemeSettings,
    thread::live::ThreadLiveHub,
};

pub(crate) use state::{App, ChromePadding, DraftFile, LaunchAgentAction, Section};
use state::{Attachment, QueuedMessage};

const FILL: Length = rel(1.0);

pub(crate) fn root(
    b: &mut BuildCx<'_>,
    runtime: RuntimeHandle,
    platform: Arc<dyn PlatformBridge>,
    theme: ThemeSettings,
) -> View {
    let app = App::new(b, runtime.clone(), platform, theme);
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
    let panel_width = b.persisted("octoii.panel-width", || 520.0_f32);
    let viewport = b.viewport();
    let width = b.binding(
        move |r| -r.get(panel_width),
        move |w, value: f32| {
            let size = w.get(viewport);
            w.set(
                panel_width,
                (-value).clamp(300.0, (size.size.width - 540.0).max(300.0)),
            );
        },
    );
    let root = col()
        .test_id("octoii")
        .size(FILL)
        .bg(move |r: &mut ReadCx<'_>| -> ColorValue {
            match r.get(app.appearance.material) {
                WindowMaterial::Opaque => ColorToken::Background.into(),
                WindowMaterial::Vibrancy(_) => Color::TRANSPARENT.into(),
            }
        });
    actions::register_commands(b, app, root)
        .child(
            row()
                .grow(1.0)
                .min_h(0.0)
                .child(show(
                    move |r| r.get(app.layout.sidebar_open) && !r.get(app.layout.compact),
                    move |b| {
                        crate::sidebar::sidebar(b, app)
                            .w(crate::design::tokens::SIDEBAR_WIDTH)
                            .shrink(0.0)
                            .h(FILL)
                    },
                ))
                .child(keyed(
                    move |r| r.get(app.layout.current).unwrap_or_default(),
                    move |b, thread| {
                        if !thread.is_empty() {
                            let hub = ThreadLiveHub::bind(b, app, runtime.clone(), thread.clone());
                            b.provide(hub);
                            let peek = b.signal(None::<crate::thread::cards::PeekTarget>);
                            b.provide(peek);
                            crate::prose::provide(b, app, thread, peek);
                        }
                        View::fragment([
                            show(
                                move |r| {
                                    !(r.get(app.layout.panel_open)
                                        && (r.get(app.layout.compact)
                                            || r.get(app.layout.panel_filled)))
                                },
                                move |_| {
                                    col()
                                        .grow(1.0)
                                        .basis(0.0)
                                        .min_w(0.0)
                                        .min_h(0.0)
                                        .bg(ColorToken::Surface)
                                        .child(keyed(
                                            move |r| format!("{:?}", r.get(app.layout.section)),
                                            move |b, section| match section.as_str() {
                                                "Triage" => crate::approval::triage(b, app),
                                                "Automations" => {
                                                    crate::automations::automations(b, app)
                                                }
                                                "Integrations" => {
                                                    crate::integrations::integrations(b, app)
                                                }
                                                _ => crate::thread::conversation(b, app),
                                            },
                                        ))
                                },
                            ),
                            show(
                                move |r| {
                                    r.get(app.layout.panel_open)
                                        && !r.get(app.layout.compact)
                                        && !r.get(app.layout.panel_filled)
                                },
                                move |b| {
                                    splitter(b, "panel-splitter", width).bg(ColorToken::Surface)
                                },
                            ),
                            show(
                                move |r| r.get(app.layout.panel_open),
                                move |b| {
                                    panel::panel(b, app)
                                        .h(FILL)
                                        .min_w(0.0)
                                        .bg(ColorToken::Surface)
                                        .style_with(move |r, style| {
                                            if r.get(app.layout.compact)
                                                || r.get(app.layout.panel_filled)
                                            {
                                                style.grow(1.0).basis(0.0)
                                            } else {
                                                style
                                                    .w(r.get(panel_width).min(
                                                        (r.get(viewport).size.width - 540.0)
                                                            .max(300.0),
                                                    ))
                                                    .shrink(0.0)
                                            }
                                        })
                                },
                            ),
                        ])
                    },
                )),
        )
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

fn compact_sidebar(b: &mut BuildCx<'_>, app: App) -> View {
    let open = b.binding(
        move |r| r.get(app.layout.compact) && r.get(app.layout.sidebar_open),
        move |w, open| w.set(app.layout.sidebar_open, open),
    );
    let drawer = DialogState::controlled(open);
    drawer
        .root(
            el().position(Position::Absolute).size(0.0).a11y_hidden(),
            move |b| {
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
            },
        )
        .into()
}
