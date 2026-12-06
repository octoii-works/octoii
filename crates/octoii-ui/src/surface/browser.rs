//! Window-local browser controls and the trusted native surface.

use std::rc::Rc;

use octara::{Redacted, SensitiveCx, prelude::*};
use octara_kit::{ControlSize, button, text_field};
use octoii_client::{
    browser::BrowserPane,
    rpc::{MountedBlock, PaneRef},
};
use octoii_core::browser::{
    BrowserHandle, BrowserLocation, BrowserOwner, BrowserProfile, BrowserTarget,
};

use crate::chrome::{BrowserAction, BrowserRenderer, Shell, may_release, pane_test_id};

pub(super) fn view(
    b: &mut BuildCx<'_>,
    shell: Shell,
    mounted: Option<&MountedBlock>,
    browser: Option<&BrowserRenderer>,
) -> El {
    let Some((block, initial, renderer)) =
        mounted.and_then(|block| Some((block, block.browser.as_deref()?, browser?)))
    else {
        return text("Browser unavailable");
    };
    let latest = b.read(|r| {
        r.with(shell.browser_ui, |state| {
            state.configuration(&block.pane, &initial.handle).cloned()
        })
    });
    let initial = latest.as_ref().unwrap_or(initial);
    let view = BrowserView {
        shell,
        pane: Rc::new(block.pane.clone()),
        handle: initial.handle,
    };
    vstack()
        .test_id(pane_test_id("browser-pane", &block.pane))
        .grow(1.)
        .min_height(0.)
        .min_width(0.)
        .child(view.toolbar(b, initial))
        .child(divider())
        .child(
            renderer(b, &block.pane, initial)
                .sensitive()
                .grow(1.)
                .min_height(0.)
                .min_width(0.),
        )
}

#[derive(Clone)]
struct BrowserView {
    shell: Shell,
    pane: Rc<PaneRef>,
    handle: BrowserHandle,
}

#[derive(Clone, PartialEq)]
struct AddressEdit {
    revision: u64,
    address: Redacted<String>,
}

impl BrowserView {
    fn history_button(&self, title: &'static str, test_id: &'static str, back: bool) -> El {
        let read = self.clone();
        let event = self.clone();
        button(title)
            .ghost()
            .control_size(ControlSize::Small)
            .test_id(self.id(test_id))
            .disabled(move |r: &mut ReadCx<'_>| {
                r.with(read.shell.browser_ui, |state| {
                    state
                        .presentation(&read.pane, &read.handle)
                        .is_none_or(|current| {
                            if back {
                                !current.can_go_back
                            } else {
                                !current.can_go_forward
                            }
                        })
                })
            })
            .on_tap(move |w| {
                event.send(
                    w,
                    if back {
                        BrowserAction::Back
                    } else {
                        BrowserAction::Forward
                    },
                );
            })
            .build()
    }

    fn toolbar(&self, b: &mut BuildCx<'_>, initial: &BrowserPane) -> El {
        let edit = b.signal(None::<AddressEdit>);
        let profile_open = b.signal(false);
        let profile_name = b.signal(String::new());
        let address = b.binding(
            {
                let view = self.clone();
                let fallback = initial.target.clone();
                let revision = initial.revision;
                move |r| {
                    let staged = r.get(edit);
                    r.with(view.shell.browser_ui, |state| {
                        let configuration = state.configuration(&view.pane, &view.handle);
                        let revision =
                            configuration.map_or(revision, |configuration| configuration.revision);
                        if let Some(staged) = staged.filter(|edit| edit.revision == revision) {
                            return SensitiveCx::with(
                                "display pending local browser address",
                                |cx| cx.into_inner(staged.address),
                            );
                        }
                        let target =
                            configuration.map_or(&fallback, |configuration| &configuration.target);
                        if matches!(target, BrowserTarget::Url(_))
                            && let Some(current) = state.presentation(&view.pane, &view.handle)
                        {
                            return SensitiveCx::with("display local browser address", |cx| {
                                cx.expose(&current.address).clone()
                            });
                        }
                        match target {
                            BrowserTarget::Url(url) => url.clone(),
                            BrowserTarget::HostPort { host, port, path } => {
                                format!("{host}:{port}{path}")
                            }
                        }
                    })
                }
            },
            {
                let view = self.clone();
                move |w, address: String| {
                    let revision = w.with(view.shell.browser_ui, |state| {
                        state
                            .configuration(&view.pane, &view.handle)
                            .map(|configuration| configuration.revision)
                    });
                    if let Some(revision) = revision {
                        w.set_if_changed(
                            edit,
                            Some(AddressEdit {
                                revision,
                                address: Redacted::new(address),
                            }),
                        );
                    }
                }
            },
        );
        let location = text_field(address)
            .label("Browser address")
            .placeholder("Enter an address")
            .test_id(self.id("browser-address"))
            .on_submit({
                let view = self.clone();
                move |w| {
                    let Some(staged) = w.get(edit) else {
                        return;
                    };
                    let current = w.with(view.shell.browser_ui, |state| {
                        state
                            .configuration(&view.pane, &view.handle)
                            .is_some_and(|configuration| configuration.revision == staged.revision)
                    });
                    if !current {
                        return;
                    }
                    let address =
                        SensitiveCx::with("validate a user-entered browser address", |cx| {
                            cx.expose(&staged.address).trim().to_owned()
                        });
                    if BrowserTarget::Url(address.clone()).validate().is_err() {
                        view.shell
                            .browser_notice(w, "Enter a valid HTTP or HTTPS address");
                        return;
                    }
                    if view.send(w, BrowserAction::Navigate(Redacted::new(address))) {
                        w.set(edit, None);
                    }
                }
            })
            .build()
            .sensitive()
            .grow(1.)
            .min_width(0.);
        let reload_title = {
            let view = self.clone();
            move |r: &mut ReadCx<'_>| {
                if r.with(view.shell.browser_ui, |state| {
                    state
                        .presentation(&view.pane, &view.handle)
                        .is_some_and(|current| current.loading)
                }) {
                    "Loading…"
                } else {
                    "Reload"
                }
            }
        };
        let reload = button(reload_title)
            .ghost()
            .control_size(ControlSize::Small)
            .test_id(self.id("browser-reload"))
            .on_tap({
                let view = self.clone();
                move |w| {
                    view.send(w, BrowserAction::Reload);
                }
            });
        let profile_label = {
            let view = self.clone();
            let initial = initial.profile.clone();
            move |r: &mut ReadCx<'_>| {
                r.with(view.shell.browser_ui, |state| {
                    match state
                        .configuration(&view.pane, &view.handle)
                        .map_or(&initial, |configuration| &configuration.profile)
                    {
                        BrowserProfile::Ephemeral => "Profile · Temporary".into(),
                        BrowserProfile::Persistent(name) => format!("Profile · {name}"),
                    }
                })
            }
        };
        let chooser = show(move |r| r.get(profile_open), {
            let view = self.clone();
            move |_| view.profile_controls(profile_open, profile_name)
        });
        vstack()
            .test_id(self.id("browser-toolbar"))
            .child(
                hstack()
                    .align(Align::Center)
                    .child(self.history_button("Back", "browser-back", true))
                    .child(self.history_button("Forward", "browser-forward", false))
                    .child(reload)
                    .child(location),
            )
            .child(
                hstack()
                    .align(Align::Center)
                    .child(
                        button(profile_label)
                            .ghost()
                            .control_size(ControlSize::Small)
                            .test_id(self.id("browser-profile"))
                            .on_tap(move |w| {
                                let open = w.get(profile_open);
                                w.set(profile_open, !open);
                            })
                            .build()
                            .sensitive(),
                    )
                    .child(self.ownership())
                    .child(spacer())
                    .child(
                        button("Cite")
                            .ghost()
                            .control_size(ControlSize::Small)
                            .test_id(self.id("browser-cite"))
                            .disabled({
                                let view = self.clone();
                                move |r: &mut ReadCx<'_>| {
                                    r.with(view.shell.browser_ui, |state| {
                                        state.citing(&view.pane, &view.handle)
                                    })
                                }
                            })
                            .on_tap({
                                let view = self.clone();
                                move |w| view.shell.begin_browser_cite(w, &view.pane, &view.handle)
                            }),
                    ),
            )
            .child(chooser)
    }

    fn ownership(&self) -> El {
        let label = self.clone();
        let event = self.clone();
        button(move |r: &mut ReadCx<'_>| {
            r.with(label.shell.browser_ui, |state| {
                match state.configuration(&label.pane, &label.handle) {
                    Some(configuration) if configuration.controller != BrowserOwner::Human => {
                        "Take control"
                    }
                    Some(configuration) if may_release(configuration) => "Return control",
                    _ => "Human controlled",
                }
            })
        })
        .ghost()
        .control_size(ControlSize::Small)
        .test_id(self.id("browser-ownership"))
        .disabled({
            let view = self.clone();
            move |r: &mut ReadCx<'_>| {
                r.with(view.shell.browser_ui, |state| {
                    state
                        .configuration(&view.pane, &view.handle)
                        .is_none_or(|configuration| {
                            configuration.controller == BrowserOwner::Human
                                && !may_release(configuration)
                        })
                })
            }
        })
        .on_tap(move |w| {
            let action = w.with(event.shell.browser_ui, |state| {
                let configuration = state.configuration(&event.pane, &event.handle)?;
                if configuration.controller != BrowserOwner::Human {
                    Some(BrowserAction::TakeControl)
                } else if may_release(configuration) {
                    Some(BrowserAction::Release)
                } else {
                    None
                }
            });
            if let Some(action) = action {
                event.send(w, action);
            }
        })
        .build()
    }

    fn profile_controls(&self, open: Signal<bool>, name: Signal<String>) -> El {
        let temporary = self.clone();
        let named = self.clone();
        hstack()
            .align(Align::Center)
            .child(
                button("Use temporary")
                    .ghost()
                    .control_size(ControlSize::Small)
                    .test_id(self.id("browser-ephemeral"))
                    .on_tap(move |w| {
                        if temporary.send(w, BrowserAction::SetProfile(BrowserProfile::Ephemeral)) {
                            w.set(open, false);
                        }
                    }),
            )
            .child(
                text_field(name.into())
                    .label("Named browser profile")
                    .placeholder("Profile name")
                    .test_id(self.id("browser-profile-name"))
                    .build()
                    .sensitive()
                    .grow(1.)
                    .min_width(0.),
            )
            .child(
                button("Use named profile")
                    .ghost()
                    .control_size(ControlSize::Small)
                    .test_id(self.id("browser-persistent"))
                    .on_tap(move |w| {
                        let profile = BrowserProfile::Persistent(w.get(name).trim().to_owned());
                        if profile.validate(BrowserLocation::Client).is_err() {
                            named.shell.browser_notice(w, "Enter a valid profile name");
                        } else if named.send(w, BrowserAction::SetProfile(profile)) {
                            w.set(name, String::new());
                            w.set(open, false);
                        }
                    }),
            )
    }

    fn send(&self, w: &mut WriteCx<'_>, action: BrowserAction) -> bool {
        self.shell
            .browser_action(w, &self.pane, &self.handle, action)
    }

    fn id(&self, prefix: &str) -> String {
        pane_test_id(prefix, &self.pane)
    }
}
