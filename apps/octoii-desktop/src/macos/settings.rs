//! Native Settings lifecycle, local appearance and protected operator requests.

use std::{
    cell::{Cell, RefCell},
    io,
    path::PathBuf,
    rc::Rc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use octara::{
    App,
    model::ask::{ClipboardItem, ServiceOutcome, ServiceRequest},
    prelude::*,
    runtime::{
        TaskCx,
        task::{Sender, bounded_channel},
    },
};
use octara_modules::{
    biometrics::{Authenticate, Authentication},
    desktop_shell::{GetDesktopShellCapabilities, GetLaunchAtLogin, SetLaunchAtLogin},
    picker::{PickFiles, PickFolder, PickedFolder},
};
use octoii_client::rpc::{OctoiiClient, WindowCredential};
use octoii_core::{
    AccessMode,
    peer::{PeerChange, PeerScope, PeerStep},
    secrets::Redacted,
};
use octoii_ui::{
    approval::{HostSecuritySurface, security_sheet},
    design::{
        appearance::{ClientAppearancePrefs, ImportedTheme},
        controls::{ActionTone, action_button},
    },
    settings::{
        PairingCard, SettingsAction, SettingsPage, SettingsSnapshot, SettingsState, mount_settings,
    },
};

use super::{
    appearance::{Appearance, MAX_THEME_BYTES, import_theme, system_scheme},
    settings_backend::{PairingExchange, SettingsBackend, SettingsOutcome, SettingsReview},
};

const PREF_REFRESH: Duration = Duration::from_secs(4);
const REFRESH_SYSTEM: Duration = Duration::from_secs(1);
const APPLICATION_TITLE: &str = "Octoii";
const SETTINGS_TITLE: &str = "Octoii Settings";

#[derive(Clone)]
pub(super) struct SettingsHost {
    shared: Rc<Shared>,
    directory: PathBuf,
    daemon: PathBuf,
    force_biometrics: bool,
}

struct Shared {
    appearance: RefCell<Appearance>,
    mounted: Cell<Option<Mounted>>,
    system: Cell<ColorScheme>,
    appearance_revision: Cell<u64>,
    credential: RefCell<Option<WindowCredential>>,
    biometrics: Cell<Option<bool>>,
    launch_at_login: Cell<Option<bool>>,
    launch_at_login_supported: Cell<bool>,
}

#[derive(Clone, Copy)]
struct Mounted {
    window: WindowId,
    state: SettingsState,
    protected: Signal<Option<HostSecuritySurface>>,
    pairing_expires: Signal<Option<u64>>,
}

#[derive(Default)]
pub(super) struct Applied {
    window: Option<WindowId>,
    revision: Option<u64>,
    checked_system_at: Duration,
}

impl SettingsHost {
    pub(super) fn new(
        directory: PathBuf,
        daemon: PathBuf,
        force_biometrics: bool,
    ) -> io::Result<Self> {
        Ok(Self {
            shared: Rc::new(Shared {
                appearance: RefCell::new(Appearance::load(&directory)?),
                mounted: Cell::new(None),
                system: Cell::new(system_scheme()),
                appearance_revision: Cell::new(0),
                credential: RefCell::new(None),
                biometrics: Cell::new(None),
                launch_at_login: Cell::new(None),
                launch_at_login_supported: Cell::new(false),
            }),
            directory,
            daemon,
            force_biometrics,
        })
    }

    pub(super) fn appearance(&self) -> ClientAppearancePrefs {
        self.shared.appearance.borrow().prefs().clone()
    }

    pub(super) fn scheme(&self) -> ColorScheme {
        self.shared.system.get()
    }

    pub(super) fn terminal_activity_enabled(&self) -> bool {
        self.shared.appearance.borrow().prefs().terminal_activity
    }

    pub(super) fn require_biometrics(&self, fallback: bool) -> bool {
        self.force_biometrics || self.shared.biometrics.get().unwrap_or(fallback)
    }

    pub(super) fn set_credential(&self, credential: Option<WindowCredential>) {
        self.shared.credential.replace(credential);
    }

    pub(super) fn set_sidebar_width(&self, width: u16) -> io::Result<()> {
        let mut prefs = self.appearance();
        prefs.sidebar_width = width;
        self.save_appearance(prefs)?;
        Ok(())
    }

    pub(super) fn set_toolbar_layout(
        &self,
        layout: octoii_ui::design::appearance::ToolbarLayout,
    ) -> io::Result<()> {
        let mut prefs = self.appearance();
        prefs.toolbar_layout = layout;
        self.save_appearance(prefs)?;
        Ok(())
    }

    fn save_appearance(&self, prefs: ClientAppearancePrefs) -> io::Result<bool> {
        if self.shared.appearance.borrow_mut().save(prefs)? {
            let revision = &self.shared.appearance_revision;
            revision.set(revision.get().wrapping_add(1));
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) fn add_workspace(
        &self,
        app: &mut App,
        window: WindowId,
        display: octoii_ui::WindowMount,
    ) -> Result<(), AppError> {
        let backend = SettingsBackend::new(self.directory.clone(), self.daemon.clone());
        app.update_window(window, |w| {
            w.call_module(
                PickFolder {
                    title: Some("Add a local workspace".into()),
                    ..PickFolder::default()
                },
                move |w, result| {
                    let Ok(PickedFolder::Path(folder)) = result else {
                        return;
                    };
                    let path = folder.path().to_owned();
                    w.spawn("Register selected workspace", move |task| async move {
                        let result = task
                            .background(move || run_service(backend.register_workspace(path)))
                            .await;
                        let _ = task.write(|w| {
                            let notice = result.err().unwrap_or_else(|| "Workspace added".into());
                            octoii_ui::chrome::write_notice(&display, w, window, notice);
                        });
                    });
                },
            );
        })
    }

    pub(super) fn open(
        &self,
        app: &mut App,
        main: WindowId,
        page: SettingsPage,
    ) -> Result<(), AppError> {
        if let Some(mounted) = self.shared.mounted.get()
            && app.runtime().window(mounted.window).is_some()
        {
            return app.update_window(mounted.window, |w| {
                if w.with(mounted.protected, Option::is_none) {
                    w.set_if_changed(mounted.state.route, page);
                }
                w.focus_window(mounted.window);
            });
        }
        let host = self.clone();
        let options = WindowOptions {
            titlebar: TitlebarStyle::HiddenInset {
                traffic_light_offset: Some(Point::new(16., 14.)),
            },
            persistence_key: Some("octoii.settings".into()),
            min_size: Some(Size::new(680., 500.)),
            viewport: WindowViewport::new(Size::new(760., 580.), 1.),
            presentation: self
                .appearance()
                .presentation(self.scheme(), SETTINGS_TITLE),
            ..WindowOptions::default()
        };
        app.update_window(main, |w| {
            w.open_window(options, move |b| host.mount(b, page));
        })
    }

    pub(super) fn update_appearance(
        &self,
        app: &mut App,
        main: WindowId,
        mount: &octoii_ui::WindowMount,
        applied: &mut Applied,
    ) -> Result<(), AppError> {
        let now = app.runtime().now();
        let mut scheme_changed = false;
        if now >= applied.checked_system_at {
            applied.checked_system_at = now + REFRESH_SYSTEM;
            let scheme = system_scheme();
            scheme_changed = self.shared.system.replace(scheme) != scheme;
        }
        let revision = self.shared.appearance_revision.get();
        if applied.window == Some(main) && applied.revision == Some(revision) && !scheme_changed {
            return Ok(());
        }
        let prefs = self.appearance();
        octoii_ui::chrome::update_appearance(mount, app, main, prefs.clone())?;
        app.update_window(main, |w| {
            w.set_window_presentation(prefs.presentation(self.scheme(), APPLICATION_TITLE));
        })?;
        if let Some(mounted) = self
            .shared
            .mounted
            .get()
            .filter(|m| app.runtime().window(m.window).is_some())
        {
            app.update_window(mounted.window, |w| {
                w.set_window_presentation(prefs.presentation(self.scheme(), SETTINGS_TITLE));
                w.update(mounted.state.snapshot, |snapshot| {
                    self.merge_local(snapshot)
                });
            })?;
        }
        applied.revision = Some(revision);
        applied.window = Some(main);
        Ok(())
    }

    fn mount(&self, b: &mut BuildCx<'_>, page: SettingsPage) -> El {
        let mut snapshot = SettingsSnapshot::default();
        self.merge_local(&mut snapshot);
        let mounted = Mounted {
            window: b.window(),
            state: SettingsState::new(b, page, snapshot),
            protected: b.signal(None),
            pairing_expires: b.signal(None),
        };
        self.shared.mounted.set(Some(mounted));
        let shared = self.shared.clone();
        b.on_cleanup(move |_| {
            if shared
                .mounted
                .get()
                .is_some_and(|other| other.window == mounted.window)
            {
                shared.mounted.set(None);
            }
        });

        let (requests, mut incoming) = bounded_channel(8);
        let ui = SettingsUi {
            host: self.clone(),
            mounted,
            requests,
        };
        let ticker = ui.clone();
        b.spawn("Refresh native Settings", move |task| async move {
            let _ = task.write(|w| {
                let host = ticker.host.clone();
                let snapshot = mounted.state.snapshot;
                w.call_module(GetDesktopShellCapabilities, move |w, result| {
                    let supported = result.is_ok_and(|caps| caps.launch_at_login);
                    host.shared.launch_at_login_supported.set(supported);
                    if supported {
                        let host = host.clone();
                        w.call_module(GetLaunchAtLogin, move |w, status| {
                            if let Ok(enabled) = status {
                                host.shared.launch_at_login.set(Some(enabled));
                                w.update(snapshot, |state| host.merge_local(state));
                            }
                        });
                    }
                    w.update(snapshot, |state| host.merge_local(state));
                });
            });
            loop {
                let _ = task.write(|w| {
                    if w.get(mounted.pairing_expires)
                        .is_some_and(|expires| wall_ms() >= expires)
                    {
                        w.set(mounted.pairing_expires, None);
                        w.set(mounted.protected, None);
                    }
                    if w.with(mounted.protected, Option::is_none) {
                        let _ = ticker.requests.send(Request::Refresh);
                    }
                });
                task.sleep(PREF_REFRESH).await;
            }
        });
        let worker_ui = ui.clone();
        b.spawn("Apply Settings on the host", move |task| async move {
            let backend = SettingsBackend::new(
                worker_ui.host.directory.clone(),
                worker_ui.host.daemon.clone(),
            );
            while let Some(request) = incoming.recv().await {
                worker_ui.perform(&task, &backend, request).await;
            }
        });

        let view = mount_settings(
            b,
            mounted.state.route,
            mounted.state.snapshot,
            move |w, action| {
                if w.with(mounted.protected, Option::is_none) {
                    ui.dispatch(w, action);
                }
            },
        );
        security_sheet(view, b, mounted.protected)
    }

    fn merge_local(&self, state: &mut SettingsSnapshot) {
        let prefs = self.appearance();
        state.appearance = prefs.clone();
        state.system_scheme = Some(self.scheme());
        state.capabilities.import_theme = true;
        state.capabilities.edit_launch_at_login = self.shared.launch_at_login_supported.get();
        state.general.launch_at_login = self.shared.launch_at_login.get();
    }
}

enum Request {
    Refresh,
    Perform(SettingsAction),
    Peer(PeerChange),
    Confirm(SettingsReview),
    WriteKey {
        provider: String,
        secret: Redacted<String>,
    },
    Import {
        name: String,
        bytes: Vec<u8>,
    },
}

#[derive(Clone)]
struct SettingsUi {
    host: SettingsHost,
    mounted: Mounted,
    requests: Sender<Request>,
}

impl SettingsUi {
    fn notice(&self, w: &mut WriteCx<'_>, notice: impl Into<String>) {
        let notice = notice.into();
        w.update(self.mounted.state.snapshot, |state| {
            state.notice = Some(notice)
        });
    }

    fn enqueue(&self, w: &mut WriteCx<'_>, request: Request) {
        if self.requests.send(request).is_err() {
            self.notice(
                w,
                "Settings is busy. Try again after the current request completes.",
            );
        }
    }

    fn dispatch(&self, w: &mut WriteCx<'_>, action: SettingsAction) {
        match action {
            SettingsAction::Refresh => self.enqueue(w, Request::Refresh),
            SettingsAction::Appearance(prefs) => self.apply_local(w, *prefs),
            SettingsAction::SetLaunchAtLogin(enabled) => {
                let host = self.host.clone();
                let snapshot = self.mounted.state.snapshot;
                w.call_module(
                    SetLaunchAtLogin { enabled },
                    move |w, result| match result {
                        Ok(()) => {
                            host.shared.launch_at_login.set(Some(enabled));
                            w.update(snapshot, |state| {
                                host.merge_local(state);
                                state.notice = None;
                            });
                        }
                        Err(error) => {
                            w.update(snapshot, |state| {
                                state.notice =
                                    Some(format!("Could not update Launch at login: {error:?}"));
                            });
                        }
                    },
                );
            }
            SettingsAction::ImportTheme => {
                let ui = self.clone();
                w.call_module(
                    PickFiles {
                        title: Some("Import a terminal color palette".into()),
                        max_bytes: Some(MAX_THEME_BYTES),
                        ..PickFiles::default()
                    },
                    move |w, result| {
                        if let Ok(mut files) = result
                            && let Some(file) = files.pop()
                            && let Some(bytes) = file.bytes
                        {
                            ui.enqueue(
                                w,
                                Request::Import {
                                    name: file.name,
                                    bytes,
                                },
                            );
                        }
                    },
                );
            }
            SettingsAction::WriteProviderKey(provider) => {
                let ui = self.clone();
                self.prompt(
                    w,
                    "Enter the provider key",
                    "API key",
                    true,
                    move |w, value| {
                        ui.enqueue(
                            w,
                            Request::WriteKey {
                                provider: provider.clone(),
                                secret: value,
                            },
                        );
                    },
                );
            }
            SettingsAction::AddRemoteHost => self.add_host(w),
            action => self.enqueue(w, Request::Perform(action)),
        }
    }

    fn add_host(&self, w: &mut WriteCx<'_>) {
        let ui = self.clone();
        self.prompt(
            w,
            "Connect a host",
            "SSH address or pairing code",
            true,
            move |w, value| {
                let addressed = value.with(|value| value.trim().to_owned());
                let change = if addressed.starts_with("ssh://") {
                    PeerChange::Bootstrap {
                        target: addressed,
                        manual_unlock: false,
                        name: None,
                        ceiling: None,
                    }
                } else {
                    PeerChange::Join {
                        token: addressed,
                        sas: None,
                        scope: pairing_scope(),
                    }
                };
                ui.enqueue(w, Request::Peer(change));
            },
        );
    }

    fn prompt(
        &self,
        w: &mut WriteCx<'_>,
        title: &'static str,
        label: &'static str,
        required: bool,
        submit: impl Fn(&mut WriteCx<'_>, Redacted<String>) + 'static,
    ) {
        let ui = self.clone();
        let submit = Rc::new(submit);
        let sheet = HostSecuritySurface::new(move |b| {
            let value = b.signal(String::new());
            let submit = submit.clone();
            let ui = ui.clone();
            vstack()
                .spacing(12)
                .child(
                    text(title)
                        .semantic_role(SemanticRole::Heading)
                        .font(Font::Headline),
                )
                .child(
                    octara_kit::text_field(value.into())
                        .label(label)
                        .placeholder(label)
                        .secure(true)
                        .build(),
                )
                .child(action_button(
                    "settings-prompt-next",
                    "Continue",
                    ActionTone::Primary,
                    move |w| {
                        let value = w.get(value);
                        if !required || !value.trim().is_empty() {
                            w.set(ui.mounted.protected, None);
                            w.set(ui.mounted.pairing_expires, None);
                            submit(w, Redacted::new(value));
                        }
                    },
                ))
        });
        w.set(self.mounted.protected, Some(sheet));
    }

    fn protect(&self, w: &mut WriteCx<'_>, reason: String, request: Request) {
        let ui = self.clone();
        let request = Rc::new(RefCell::new(Some(request)));
        let require_biometrics = ui.host.force_biometrics
            || w.with(ui.mounted.state.snapshot, |state| {
                state
                    .preferences
                    .as_ref()
                    .is_none_or(|prefs| prefs.security.require_biometrics)
            });
        let biometric_reason = reason.clone();
        let sheet = HostSecuritySurface::confirmation(reason, move |w| {
            let Some(request) = request.borrow_mut().take() else {
                return;
            };
            if !require_biometrics {
                w.set(ui.mounted.protected, None);
                ui.enqueue(w, request);
                return;
            }
            let current = w.get(ui.mounted.protected);
            let ui = ui.clone();
            w.call_module(
                Authenticate::Native {
                    reason: octara::Redacted::new(biometric_reason.clone()),
                },
                move |w, result| {
                    if w.get(ui.mounted.protected) != current {
                        return;
                    }
                    w.set(ui.mounted.protected, None);
                    if matches!(result, Ok(Authentication::NativeVerified)) {
                        ui.enqueue(w, request);
                    } else {
                        ui.notice(w, "Touch ID confirmation was canceled or unavailable.");
                    }
                },
            );
        });
        w.set(self.mounted.protected, Some(sheet));
    }

    fn apply_local(&self, w: &mut WriteCx<'_>, prefs: ClientAppearancePrefs) {
        match self.host.save_appearance(prefs) {
            Ok(true) => {
                let prefs = self.host.appearance();
                w.set_window_presentation(prefs.presentation(self.host.scheme(), SETTINGS_TITLE));
                w.update(self.mounted.state.snapshot, |state| {
                    self.host.merge_local(state)
                });
            }
            Ok(false) => {}
            Err(error) => self.notice(w, format!("Client appearance could not be saved. {error}")),
        }
    }

    async fn perform(&self, task: &TaskCx, backend: &SettingsBackend, request: Request) {
        let backend = backend.clone();
        if let Request::Refresh = request {
            let client = self
                .host
                .shared
                .credential
                .borrow()
                .as_ref()
                .map(|credential| OctoiiClient::window(&self.host.directory, credential));
            let result = task
                .background(move || run_service(async { Ok(backend.read(client.as_ref()).await) }))
                .await;
            let _ = task.write(|w| match result {
                Ok(mut snapshot) => {
                    if let Some(preferences) = &snapshot.preferences {
                        self.host
                            .shared
                            .biometrics
                            .set(Some(preferences.security.require_biometrics));
                    }
                    snapshot.memory_note = w.with(self.mounted.state.snapshot, |previous| {
                        previous
                            .memory_note
                            .as_ref()
                            .filter(|note| {
                                snapshot.memory.as_ref().is_some_and(|rows| {
                                    rows.iter().any(|row| {
                                        row.scope == note.scope
                                            && row.id == note.id
                                            && row.updated_at_ms == note.updated_at_ms
                                    })
                                })
                            })
                            .cloned()
                    });
                    snapshot.notice = w.with(self.mounted.state.snapshot, |current| {
                        current.notice.clone()
                    });
                    self.host.merge_local(&mut snapshot);
                    w.set_if_changed(self.mounted.state.snapshot, snapshot);
                }
                Err(error) => self.notice(w, error),
            });
            return;
        }
        if let Request::Import { name, bytes } = request {
            let result = task.background(move || import_theme(name, bytes)).await;
            let _ = task.write(|w| match result {
                Ok(theme) => self.install_theme(w, theme),
                Err(error) => self.notice(w, error),
            });
            return;
        }
        let result = task
            .background(move || {
                run_service(async move {
                    match request {
                        Request::Perform(action) => backend.perform(action).await,
                        Request::Peer(change) => backend.request_peer(change).await,
                        Request::Confirm(review) => backend.confirm(review, true).await,
                        Request::WriteKey { provider, secret } => {
                            backend
                                .write_provider_key(provider, secret.with(Clone::clone))
                                .await
                        }
                        _ => unreachable!("local operations are handled before the service"),
                    }
                })
            })
            .await;
        let _ = task.write(|w| match result {
            Ok(SettingsOutcome::Done(message)) => {
                self.notice(w, message);
                self.enqueue(w, Request::Refresh);
            }
            Ok(SettingsOutcome::Review(review)) => {
                if w.with(self.mounted.protected, Option::is_none) {
                    let fingerprint = review.digest()[..4]
                        .iter()
                        .map(|byte| format!("{byte:02x}"))
                        .collect::<String>();
                    let Some(detail) = protect_review_text(review.text()) else {
                        self.notice(
                            w,
                            "The operation review exceeds the supported display size.",
                        );
                        return;
                    };
                    self.protect(
                        w,
                        format!("{detail}\n\nReview fingerprint {fingerprint}"),
                        Request::Confirm(review),
                    );
                }
            }
            Ok(SettingsOutcome::Pairing(exchange)) => self.pairing(w, exchange),
            Ok(SettingsOutcome::Copy(text)) => {
                let ui = self.clone();
                w.request_service(
                    ServiceRequest::WriteClipboard {
                        items: vec![ClipboardItem::Text(text)],
                    },
                    move |w, result| {
                        ui.notice(
                            w,
                            if result == ServiceOutcome::ClipboardWritten {
                                "Installation command copied."
                            } else {
                                "Clipboard access is unavailable."
                            },
                        )
                    },
                );
            }
            Ok(SettingsOutcome::Memory(note)) => {
                w.update(self.mounted.state.snapshot, |state| {
                    state.memory_note = Some(note)
                });
            }
            Err(error) => self.notice(w, error),
        });
    }

    fn install_theme(&self, w: &mut WriteCx<'_>, theme: ImportedTheme) {
        let mut prefs = self.host.appearance();
        match prefs.design_theme(self.host.scheme()).scheme {
            ColorScheme::Dark => {
                prefs.imported_dark = Some(theme);
                prefs.dark_theme_id = "imported-dark".into();
            }
            ColorScheme::Light => {
                prefs.imported_light = Some(theme);
                prefs.light_theme_id = "imported-light".into();
            }
        }
        self.apply_local(w, prefs);
    }

    fn pairing(&self, w: &mut WriteCx<'_>, exchange: PairingExchange) {
        if exchange.step == PeerStep::Enrolled {
            self.notice(w, "Peer connected.");
            self.enqueue(w, Request::Refresh);
            return;
        }
        let Some(expires) = exchange.expires_at_ms else {
            self.notice(w, "This pairing exchange has no verified expiration.");
            return;
        };
        if expires <= wall_ms() {
            self.notice(w, "This pairing exchange expired.");
            return;
        }
        let sas = exchange.sas.as_ref().map(|code| code.with(Clone::clone));
        let card = exchange.token.as_ref().and_then(|token| {
            token.with(|value| PairingCard::from_payload(value, sas.as_deref(), expires).ok())
        });
        let ui = self.clone();
        let sheet = HostSecuritySurface::new(move |_| {
            let mut view = vstack().spacing(12).child(
                text("Device pairing")
                    .font(Font::Headline)
                    .semantic_role(SemanticRole::Heading),
            );
            if let Some(peer) = exchange.peer {
                view = view.child(
                    text(format!("Verified peer {peer}"))
                        .font(Font::Caption)
                        .text_wrap(TextWrap::Words),
                );
            }
            if let Some(card) = &card {
                view = view.child(card.view());
            } else if let Some(token) = &exchange.token {
                let token = token.clone();
                view = view
                    .child(text(
                        "This pairing payload is too large for a single QR code.",
                    ))
                    .child(action_button(
                        "copy-pairing-payload",
                        "Copy pairing payload",
                        ActionTone::Subtle,
                        move |w| {
                            if wall_ms() < expires {
                                w.request_service(
                                    ServiceRequest::WriteClipboard {
                                        items: vec![ClipboardItem::Text(token.with(Clone::clone))],
                                    },
                                    |_, _| {},
                                );
                            }
                        },
                    ));
            } else if let Some(sas) = &sas {
                view = view
                    .child(text("Compare the verification code on both devices."))
                    .child(text(sas.clone()).monospaced_digits(true));
            }
            let ui = ui.clone();
            view.child(action_button(
                "settings-pairing-next",
                "Enter the other device’s code",
                ActionTone::Subtle,
                move |w| {
                    let ui_for_code = ui.clone();
                    ui.prompt(
                        w,
                        "Continue device pairing",
                        "Pairing response",
                        true,
                        move |w, token| {
                            if wall_ms() >= expires {
                                ui_for_code.notice(w, "This pairing exchange expired.");
                                return;
                            }
                            let ui_to_submit = ui_for_code.clone();
                            ui_for_code.prompt(
                                w,
                                "Verify device pairing",
                                "Six-digit code, if shown",
                                false,
                                move |w, sas| {
                                    if wall_ms() < expires {
                                        ui_to_submit.enqueue(
                                            w,
                                            Request::Peer(PeerChange::Join {
                                                token: token.with(Clone::clone),
                                                sas: sas.with(|value| {
                                                    (!value.trim().is_empty())
                                                        .then(|| value.trim().to_owned())
                                                }),
                                                scope: pairing_scope(),
                                            }),
                                        );
                                    } else {
                                        ui_to_submit.notice(w, "This pairing exchange expired.");
                                    }
                                },
                            );
                        },
                    );
                },
            ))
        });
        w.set(self.mounted.pairing_expires, Some(expires));
        w.set(self.mounted.protected, Some(sheet));
    }
}

fn protect_review_text(text: &str) -> Option<String> {
    if text.len() > 8192 {
        return None;
    }
    let mut display = String::new();
    for ch in text.chars() {
        if ch != '\n'
            && (ch.is_control()
                || matches!(ch, '\u{061c}' | '\u{200e}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        {
            display.extend(ch.escape_default());
        } else {
            display.push(ch);
        }
    }
    Some(display)
}

fn pairing_scope() -> PeerScope {
    PeerScope {
        workspaces: Vec::new(),
        ceiling: AccessMode::ReadOnly,
    }
}

fn run_service<T>(
    future: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?
        .block_on(future)
}

fn wall_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
