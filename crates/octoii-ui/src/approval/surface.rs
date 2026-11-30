//! Owns the only workbench entry points for protected UI.

use octara::{Redacted, SensitiveCx, model::overlay::LayerPolicy, prelude::*};
use octara_icons as icons;
use octara_kit::{button, text_field};
use octoii_ui_core::security::SecurityRequest;

use super::{RequestKey, dock::ask_dock};
use crate::{
    App,
    design::{keyed_by, tokens::SPACE_4},
    theme::{ThemePreset, ThemeVariant},
};

pub(crate) fn review_request(app: App, thread: &str, request: &str) -> El {
    let key = RequestKey {
        thread: thread.to_owned(),
        request: request.to_owned(),
    };
    row()
        .test_id("approval-awaiting-review")
        .align(AlignItems::Center)
        .justify(JustifyContent::SpaceBetween)
        .p(SPACE_4)
        .child(text("Waiting for your response").role(Role::Status))
        .child(
            button("Review request")
                .primary()
                .test_id("approval-open-security")
                .on_press(move |w| {
                    if w.read(|r| key.is_current(r, app) && r.with(app.security, Option::is_none)) {
                        w.set(
                            app.security,
                            Some(SecurityRequest::Approval {
                                thread: key.thread.clone(),
                                request: key.request.clone(),
                            }),
                        );
                    }
                }),
        )
}

pub(crate) fn mount_security_surface(b: &mut BuildCx<'_>, app: App, ordinary: El) -> View {
    b.watch(
        move |r| match r.get(app.security) {
            Some(SecurityRequest::Approval { thread, request }) => {
                let key = RequestKey { thread, request };
                (!key.is_current(r, app)).then_some(key)
            }
            _ => None,
        },
        move |w, resolved, _| {
            if resolved
                .as_ref()
                .is_some_and(|key| w.read(|r| key.is_presented(r, app)))
            {
                w.set(app.security, None);
            }
        },
    );
    col()
        .size(rel(1.0))
        .on_command("octoii.close", |w| {
            if let Some(window) = w.window_id() {
                w.close_window(window);
            }
        })
        // Hiding the authored root also hides its detached portals and native views.
        .child(ordinary.style_with(move |r, style| {
            if r.with(app.security, Option::is_some) {
                style.display(Display::None)
            } else {
                style
            }
        }))
        .child(keyed_by(
            "security-request",
            move |r| r.get(app.security),
            move |b, request| match request {
                None => el().display(Display::None),
                Some(request) => security_surface(b, app, request),
            },
        ))
        .into()
}

fn security_surface(b: &mut BuildCx<'_>, app: App, request: &SecurityRequest) -> El {
    let preferences = b.system_preferences();
    let variant = if b.sample(preferences).color_scheme == ColorScheme::Dark {
        ThemeVariant::Dark
    } else {
        ThemeVariant::Light
    };
    let content = match request {
        SecurityRequest::Approval { thread, request } => {
            let key = RequestKey {
                thread: thread.clone(),
                request: request.clone(),
            };
            let active = b.memo(move |r| key.is_current(r, app));
            let key = RequestKey {
                thread: thread.clone(),
                request: request.clone(),
            };
            col().child(keyed(
                move |r| r.get(active),
                move |b, _| match b.read(|r| key.with_current(r, app, Clone::clone)) {
                    Some(request) => ask_dock(b, app, &key.thread, request),
                    None => text("This request is no longer pending.").role(Role::Status),
                },
            ))
        }
        SecurityRequest::SaveCredential => credential(b, app),
    };
    col()
        .test_id("security-surface")
        .role(Role::Dialog)
        .label("Octoii Security")
        .layer(
            LayerPolicy {
                dismiss_on_outside_press: false,
                ..LayerPolicy::modal()
            },
            move |w| w.set(app.security, None),
        )
        .on_command("navigation.back", move |w| w.set(app.security, None))
        .theme_scope(ThemePreset::Default.spec(variant).theme())
        .size(rel(1.0))
        .bg(ColorToken::Background)
        .align(AlignItems::Center)
        .pt(64.0)
        .px(SPACE_4)
        .pb(SPACE_4)
        .overflow_y(Overflow::Scroll)
        .child(
            col()
                .w(rel(1.0))
                .max_w(640.0)
                .gap(SPACE_4)
                .child(
                    row()
                        .align(AlignItems::Center)
                        .gap(8.0)
                        .child(icon(icons::SHIELD_LOCK.into()).size(20.0).a11y_hidden())
                        .child(
                            text("Octoii Security")
                                .role(Role::Heading)
                                .text_size(19.0)
                                .text_weight(600)
                                .grow(1.0),
                        )
                        .child(
                            button("Close")
                                .ghost()
                                .test_id("security-close")
                                .autofocus()
                                .on_press(move |w| {
                                    w.set(app.security, None);
                                }),
                        ),
                )
                .child(content),
        )
}

fn credential(b: &mut BuildCx<'_>, app: App) -> El {
    let name = b.signal(String::new());
    let secret = b.signal(Redacted::<String>::default());
    let submitting = b.signal(false);
    let failed = b.signal(false);
    let value = b.binding(
        move |r| {
            r.with(secret, |value| {
                SensitiveCx::with("populate Octara's secure editor", |cx| {
                    cx.expose(value).clone()
                })
            })
        },
        move |w, value| w.set(secret, Redacted::new(value)),
    );
    col()
        .gap(SPACE_4)
        .child(text("Save credential").text_size(15.0).text_weight(600))
        .child(
            text_field(name.into())
                .test_id("credential-name")
                .label("Vault key"),
        )
        .child(
            text_field(value)
                .test_id("credential-value")
                .label("Secret value")
                .secure(true)
                .disabled(move |r: &mut ReadCx<'_>| r.get(submitting)),
        )
        .child(show(
            move |r| r.get(failed),
            |_| {
                text("Could not save the credential. Enter it again to retry.")
                    .role(Role::Status)
                    .live(Live::Polite)
                    .text_color(ColorToken::Danger)
            },
        ))
        .child(
            button("Save credential")
                .primary()
                .test_id("credential-save")
                .align_self(AlignItems::Start)
                .disabled(move |r: &mut ReadCx<'_>| {
                    r.get(submitting)
                        || r.with(name, |name| name.trim().is_empty())
                        || r.with(secret, |secret| {
                            SensitiveCx::with("validate the credential input", |cx| {
                                cx.expose(secret).is_empty()
                            })
                        })
                })
                .on_press(move |w| {
                    if w.get(submitting)
                        || w.get(app.security) != Some(SecurityRequest::SaveCredential)
                    {
                        return;
                    }
                    let name = w.with(name, |name| name.trim().to_owned());
                    if name.is_empty() {
                        return;
                    }
                    let secret_value = w.update(secret, std::mem::take);
                    if SensitiveCx::with("validate the credential input", |cx| {
                        cx.expose(&secret_value).is_empty()
                    }) {
                        return;
                    }
                    w.set(submitting, true);
                    w.set(failed, false);
                    let runtime = app.runtime(w);
                    w.spawn_in(app.scope, "Save credential", move |task| async move {
                        let save = SensitiveCx::with(
                            "send the credential to the authorized runtime vault",
                            |cx| runtime.set_secret(&name, cx.into_inner(secret_value)),
                        );
                        let saved = save.await.is_ok();
                        task.write(move |w| {
                            if w.try_get(submitting).is_none() {
                                return;
                            }
                            if saved {
                                w.set(app.security, None);
                            } else {
                                w.set(submitting, false);
                                w.set(failed, true);
                            }
                        });
                    });
                }),
        )
}
