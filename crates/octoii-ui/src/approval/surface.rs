//! Owns the only workbench entry points for protected UI.

use octara::{Redacted, SensitiveCx, model::overlay::LayerPolicy, module::ModuleError, prelude::*};
use octara_kit::icons;
use octara_kit::{button, icon_button, text_field};
use octara_modules::biometrics::{
    Authenticate, Authentication, BiometricCapability, GetBiometricCapability,
};
use octoii_core::agent::{ApprovalKind, ApprovalRequest};
use octoii_ui_core::security::SecurityRequest;

use super::{ApprovalPresentation, RequestKey, dock::ask_dock};
use crate::{
    App,
    design::{
        keyed_by,
        workbench::{ActionGlyph, StatusGlyph},
    },
    theme::native_theme,
};

const FOCUS_SUMMARY: &str = "octoii.approval.focus-summary";
const FOCUS_QUESTION: &str = "octoii.approval.focus-question";
const FOCUS_COMMAND: &str = "octoii.approval.focus-command";

#[derive(Clone, Copy)]
pub(super) struct ApprovalFold(Signal<Option<RequestKey>>);

impl ApprovalFold {
    pub(super) fn is_open(self, r: &mut ReadCx<'_>, key: &RequestKey) -> bool {
        r.with(self.0, |folded| folded.as_ref() != Some(key))
    }

    pub(super) fn fold(self, w: &mut WriteCx<'_>, key: &RequestKey) {
        w.set(self.0, Some(key.clone()));
        w.request_command_after_commit(FOCUS_SUMMARY);
    }
}

pub(crate) fn provide_fold(b: &mut BuildCx<'_>) {
    let fold = ApprovalFold(b.signal(None));
    b.provide(fold);
}

pub(crate) fn question_open(
    b: &mut BuildCx<'_>,
    app: App,
    selected: impl Fn(&mut ReadCx<'_>) -> Option<(String, String)> + 'static,
) -> ReadSignal<bool> {
    let fold = b.context::<ApprovalFold>().expect("approval fold");
    b.memo(move |r| {
        let Some((thread, request)) = selected(r) else {
            return false;
        };
        let key = RequestKey { thread, request };
        key.with_current(r, app, |request| {
            matches!(request.kind, ApprovalKind::Question { .. })
        }) == Some(true)
            && fold.is_open(r, &key)
    })
}

pub(crate) fn review_request(b: &mut BuildCx<'_>, app: App, thread: &str, request: &str) -> El {
    let key = RequestKey {
        thread: thread.to_owned(),
        request: request.to_owned(),
    };
    let Some(request) = b.read(|r| key.with_current(r, app, Clone::clone)) else {
        return el();
    };
    let presentation = ApprovalPresentation::for_request(&request);
    let fold = b.context::<ApprovalFold>().expect("approval fold");
    let open_key = key.clone();
    col().min_w(0.0).child(keyed(
        move |r| presentation != ApprovalPresentation::Card && fold.is_open(r, &open_key),
        move |b, open| {
            if *open {
                inline_surface(b, app, &key, request.clone(), presentation, fold)
            } else {
                summary(app, key.clone(), presentation, fold)
            }
        },
    ))
}

#[ui]
fn summary(
    app: App,
    key: RequestKey,
    presentation: ApprovalPresentation,
    fold: ApprovalFold,
) -> El {
    let label = if presentation == ApprovalPresentation::Question {
        "Question waiting for your response"
    } else {
        "Approval waiting for your response"
    };
    row()
        .test_id("approval-awaiting-review")
        .align(AlignItems::Center)
        .gap(8.0)
        .min_h(28.0)
        .child((
            icon(StatusGlyph::NeedsYou.icon().into())
                .size(14.0)
                .text_color(ColorToken::Warning)
                .a11y_hidden(),
            text(label)
                .grow(1.0)
                .min_w(0.0)
                .max_lines(1)
                .text_overflow(TextOverflow::Ellipsis)
                .text_size(12.0)
                .role(Role::Status),
            button("Review request")
                .sm()
                .ghost()
                .shrink(0.0)
                .test_id("approval-open-security")
                .on_press(move |w| {
                    if !w.read(|r| key.is_current(r, app) && r.with(app.security, Option::is_none))
                    {
                        return;
                    }
                    if presentation == ApprovalPresentation::Card {
                        open_card(w, app, &key);
                    } else {
                        w.set(fold.0, None);
                        w.request_command_after_commit(match presentation {
                            ApprovalPresentation::Question => FOCUS_QUESTION,
                            _ => FOCUS_COMMAND,
                        });
                    }
                }),
        ))
}

fn open_card(w: &mut WriteCx<'_>, app: App, key: &RequestKey) {
    let Some(digest) = w.read(|r| {
        key.with_current(r, app, |request| request.digest().ok())
            .flatten()
    }) else {
        return;
    };
    w.set(
        app.security,
        Some(SecurityRequest::Approval {
            thread: key.thread.clone(),
            request: key.request.clone(),
            digest,
        }),
    );
}

fn inline_surface(
    b: &mut BuildCx<'_>,
    app: App,
    key: &RequestKey,
    request: ApprovalRequest,
    presentation: ApprovalPresentation,
    fold: ApprovalFold,
) -> El {
    let theme = secure_theme(b);
    let fold_key = key.clone();
    let keyboard_fold_key = key.clone();
    let details_key = key.clone();
    let keyboard_details_key = key.clone();
    col()
        .test_id("security-inline-surface")
        .theme_scope(theme)
        .child(
            row()
                .min_w(0.0)
                .align(AlignItems::Start)
                .child(ask_dock(b, app, &key.thread, request, Some((fold, presentation))).grow(1.0))
                .children((presentation == ApprovalPresentation::Command).then(|| {
                    icon_button(ActionGlyph::More.icon())
                        .label("Review approval details")
                        .build()
                        .test_id("approval-inline-details")
                        .on_key(move |w, key| escape_fold(w, key, fold, &keyboard_details_key))
                        .on_press(move |w| {
                            w.set(fold.0, Some(details_key.clone()));
                            open_card(w, app, &details_key);
                        })
                }))
                .child(
                    icon_button(ActionGlyph::Collapse.icon())
                        .label("Fold approval")
                        .build()
                        .test_id("approval-fold")
                        .on_key(move |w, key| escape_fold(w, key, fold, &keyboard_fold_key))
                        .on_press(move |w| fold.fold(w, &fold_key)),
                ),
        )
}

pub(super) fn escape_fold(
    w: &mut WriteCx<'_>,
    event: &KeyEvent,
    fold: ApprovalFold,
    key: &RequestKey,
) -> bool {
    if event.key != Key::Escape {
        return false;
    }
    fold.fold(w, key);
    true
}

fn secure_theme(b: &mut BuildCx<'_>) -> Theme {
    let preferences = b.system_preferences();
    native_theme(b.sample(preferences).color_scheme)
}

pub(crate) fn mount_security_surface(b: &mut BuildCx<'_>, app: App, ordinary: El) -> View {
    b.watch(
        move |r| {
            let surface = r.get(app.security);
            let Some(SecurityRequest::Approval {
                thread,
                request,
                digest,
            }) = &surface
            else {
                return None;
            };
            let key = RequestKey {
                thread: thread.clone(),
                request: request.clone(),
            };
            if key
                .with_current(r, app, |request| request.digest().ok())
                .flatten()
                == Some(*digest)
            {
                None
            } else {
                surface
            }
        },
        move |w, resolved, _| {
            if resolved.is_some() && w.with(app.security, |current| current == resolved) {
                w.set(app.security, None);
                w.request_command_after_commit("octoii.focus");
            }
        },
    );
    col()
        .size(rel(1.0))
        .on_command(FOCUS_SUMMARY, |w| w.focus("approval-open-security"))
        .on_command(FOCUS_QUESTION, |w| w.focus("ask-answer"))
        .on_command(FOCUS_COMMAND, |w| w.focus("ask-deny"))
        .on_command("octoii.close", |w| {
            if let Some(window) = w.window_id() {
                w.close_window(window);
            }
        })
        // Hiding the authored root also hides its detached portals and native views.
        .child(
            ordinary.visible_when(move |r: &mut ReadCx<'_>| r.with(app.security, Option::is_none)),
        )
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
    let theme = secure_theme(b);
    let return_to = match request {
        SecurityRequest::Approval { .. } => Some(FOCUS_SUMMARY),
        SecurityRequest::SaveCredential => None,
    };
    let content = match request {
        SecurityRequest::Approval {
            thread,
            request,
            digest,
        } => {
            let digest = *digest;
            let key = RequestKey {
                thread: thread.clone(),
                request: request.clone(),
            };
            let active = b.memo(move |r| {
                key.with_current(r, app, |request| request.digest().ok())
                    .flatten()
                    == Some(digest)
            });
            let key = RequestKey {
                thread: thread.clone(),
                request: request.clone(),
            };
            col().child(keyed(
                move |r| r.get(active),
                move |b, active| match b.read(|r| key.with_current(r, app, Clone::clone)) {
                    Some(request) if *active => ask_dock(b, app, &key.thread, request, None),
                    _ => text("This request is no longer pending.").role(Role::Status),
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
            move |w| close_surface(w, app, return_to),
        )
        .on_command("navigation.back", move |w| close_surface(w, app, return_to))
        .theme_scope(theme)
        .size(rel(1.0))
        .bg(ColorToken::Background)
        .align(AlignItems::Center)
        .pt(64.0)
        .px_4()
        .pb(sp(4.0))
        .overflow_y(Overflow::Scroll)
        .child(crate::design::gpu::apply_liquid_glass_overlay(
            col()
                .w(rel(1.0))
                .max_w(560.0)
                .rounded(16.0)
                .p(20.0)
                .border(0.0)
                .gap_4()
                .child(
                    row()
                        .align(AlignItems::Center)
                        .gap_2()
                        .child(
                            icon(icons::SHIELD_CHECK.into())
                                .size(18.0)
                                .text_color(ColorToken::Accent)
                                .a11y_hidden(),
                        )
                        .child(
                            text("Octoii Security")
                                .role(Role::Heading)
                                .text_base()
                                .text_weight(600),
                        )
                        .child(
                            row()
                                .h(20.0)
                                .px(7.0)
                                .align(AlignItems::Center)
                                .rounded(Radius::Full)
                                .bg(ColorToken::SurfaceHover.alpha(0.7))
                                .child(
                                    text("Host Verified")
                                        .text_xs()
                                        .text_weight(500)
                                        .text_color(ColorToken::TextMuted),
                                ),
                        )
                        .child(el().grow(1.0))
                        .child(
                            button(if return_to.is_some() { "Fold" } else { "Close" })
                                .sm()
                                .ghost()
                                .test_id("security-close")
                                .autofocus()
                                .on_press(move |w| {
                                    close_surface(w, app, return_to);
                                }),
                        ),
                )
                .child(content),
        ))
}

fn close_surface(w: &mut WriteCx<'_>, app: App, return_to: Option<&'static str>) {
    if let Some(SecurityRequest::Approval { thread, .. }) = w.get(app.security)
        && w.with(app.activity.resolved_approval, |pending| {
            pending.as_ref() == Some(&thread)
        })
    {
        w.set(app.activity.resolved_approval, None);
    }
    w.set(app.security, None);
    if let Some(command) = return_to {
        w.request_command_after_commit(command);
    }
}

pub(super) fn secure_binding(
    b: &mut BuildCx<'_>,
    secret: Signal<Redacted<String>>,
) -> Binding<String> {
    b.binding(
        move |r| {
            r.with(secret, |value| {
                SensitiveCx::with("populate Octara's secure editor", |cx| {
                    cx.expose(value).clone()
                })
            })
        },
        move |w, value| w.set(secret, Redacted::new(value)),
    )
}

pub(super) fn empty_secret(value: &Redacted<String>) -> bool {
    SensitiveCx::with("validate the credential input", |cx| {
        cx.expose(value).is_empty()
    })
}

pub(super) fn vault_input(value: Redacted<String>) -> octoii_core::secrets::Redacted<String> {
    SensitiveCx::with(
        "transfer secure editor input into the authorized vault command",
        |cx| cx.into_inner(value).into(),
    )
}

fn credential(b: &mut BuildCx<'_>, app: App) -> El {
    let form = CredentialForm {
        name: b.signal(String::new()),
        secret: b.signal(Redacted::default()),
        status: b.signal(CredentialStatus::Ready),
    };
    let CredentialForm {
        name,
        secret,
        status,
    } = form;
    let value = secure_binding(b, secret);
    col()
        .bg(ColorToken::Surface)
        .gap_4()
        .rounded_lg()
        .p_4()
        .child(text("Save credential").text_base().text_weight(600))
        .child(
            text_field(name.into())
                .test_id("credential-name")
                .label("Vault key")
                .disabled(move |r: &mut ReadCx<'_>| r.get(status).submitting()),
        )
        .child(
            text_field(value)
                .test_id("credential-value")
                .label("Secret value")
                .secure(true)
                .disabled(move |r: &mut ReadCx<'_>| r.get(status).submitting()),
        )
        .child(show(
            move |r| matches!(r.get(status), CredentialStatus::Failed(_)),
            move |_| {
                text(move |r: &mut ReadCx<'_>| match r.get(status) {
                    CredentialStatus::Failed(message) => message,
                    _ => "",
                })
                .test_id("credential-feedback")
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
                    r.get(status).submitting()
                        || r.with(name, |name| name.trim().is_empty())
                        || r.with(secret, |secret| {
                            SensitiveCx::with("validate the credential input", |cx| {
                                cx.expose(secret).is_empty()
                            })
                        })
                })
                .on_press(move |w| form.authenticate(w, app)),
        )
}

#[derive(Clone, Copy)]
struct CredentialForm {
    name: Signal<String>,
    secret: Signal<Redacted<String>>,
    status: Signal<CredentialStatus>,
}

#[derive(Clone, Copy)]
enum CredentialStatus {
    Ready,
    Authenticating,
    Saving,
    Failed(&'static str),
}

impl CredentialStatus {
    fn submitting(self) -> bool {
        matches!(self, Self::Authenticating | Self::Saving)
    }
}

impl CredentialForm {
    fn active(self, w: &mut WriteCx<'_>, app: App) -> bool {
        w.try_get(self.status).is_some()
            && w.get(app.security) == Some(SecurityRequest::SaveCredential)
    }

    fn authenticate(self, w: &mut WriteCx<'_>, app: App) {
        if !self.active(w, app)
            || w.get(self.status).submitting()
            || w.with(self.name, |name| name.trim().is_empty())
            || w.with(self.secret, |secret| {
                SensitiveCx::with("validate the credential input", |cx| {
                    cx.expose(secret).is_empty()
                })
            })
        {
            return;
        }
        w.set(self.status, CredentialStatus::Authenticating);
        w.call_module(GetBiometricCapability, move |w, result| {
            if !self.active(w, app) {
                return;
            }
            let message = match result {
                Ok(BiometricCapability::Available(_)) => {
                    w.call_module(
                        Authenticate::Native {
                            reason: "Save this Octoii credential".into(),
                        },
                        move |w, result| {
                            if !self.active(w, app) {
                                return;
                            }
                            match result {
                                Ok(Authentication::NativeVerified) => self.save(w, app),
                                Err(ModuleError::Cancelled) => {
                                    w.set(self.status, CredentialStatus::Ready)
                                }
                                _ => w.set(
                                    self.status,
                                    CredentialStatus::Failed("Device authentication failed."),
                                ),
                            }
                        },
                    );
                    return;
                }
                Ok(BiometricCapability::NotEnrolled(_)) => {
                    "Enroll in device biometrics to save a credential."
                }
                Ok(BiometricCapability::LockedOut(_)) => "Device biometrics are locked.",
                _ => "Device biometrics are unavailable on this host.",
            };
            w.set(self.status, CredentialStatus::Failed(message));
        });
    }

    fn save(self, w: &mut WriteCx<'_>, app: App) {
        let name = w.with(self.name, |name| name.trim().to_owned());
        let secret = w.update(self.secret, std::mem::take);
        let runtime = app.runtime(w);
        w.set(self.status, CredentialStatus::Saving);
        w.spawn_in(app.scope, "Save credential", move |task| async move {
            let saved = runtime.set_secret(&name, vault_input(secret)).await.is_ok();
            task.write(move |w| {
                if !self.active(w, app) {
                    return;
                }
                if saved {
                    w.set(app.security, None);
                } else {
                    w.set(
                        self.status,
                        CredentialStatus::Failed(
                            "Could not save the credential. Enter it again to retry.",
                        ),
                    );
                }
            });
        });
    }
}
