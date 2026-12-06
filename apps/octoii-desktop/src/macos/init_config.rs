//! Native review and installation of daemon-approved script configuration.

mod ticket;

use std::{
    fmt,
    path::{Path, PathBuf},
    time::Duration,
};

use octara::{
    AppDefinition,
    prelude::*,
    runtime::{
        TaskCx,
        task::{Sender, bounded_channel},
    },
};
use octara_modules::notifications::RequestNotificationPermission;
use octoii_script::config::{CheckedConfig, check_graph};
use octoii_ui::{
    WindowMount,
    approval::{HostSecuritySurface, begin_security_surface, dismiss_security_surface},
    chrome::{
        ConfiguredPicker, ConfiguredPickerItem, ConfiguredShortcut, dispatch_action,
        set_script_diagnostic, set_script_pickers, set_script_shortcuts,
    },
    model::Action,
};

const REVIEW_COMMAND: &str = "octoii.desktop.review-scripts";
const REVIEW_TICKET_COMMAND: &str = "octoii.desktop.review-script-ticket";
const NOTIFICATIONS_COMMAND: &str = "octoii.desktop.enable-notifications";
const REFRESH_INTERVAL: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(6);

#[derive(Clone)]
struct Origin {
    directory: PathBuf,
    daemon: PathBuf,
}

impl Origin {
    fn approved(&self) -> Result<Option<CheckedConfig>, String> {
        let data = self.config_call(&["approved"])?;
        serde_json::from_slice(&data).map_err(|_| "Invalid approved script configuration".into())
    }

    fn approve(&self, approval: Approval) -> Result<Option<CheckedConfig>, String> {
        match approval {
            Approval::Graph(digest) => self.config_call(&["approve", &hex(&digest)])?,
            Approval::Ticket { locator, digest } => {
                self.config_call(&["approve-ticket", &locator, &hex(&digest)])?
            }
        };
        self.approved()
    }

    fn config_call(&self, arguments: &[&str]) -> Result<Vec<u8>, String> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        let mut command = tokio::process::Command::new(&self.daemon);
        command
            .arg("--data-dir")
            .arg(&self.directory)
            .arg("config")
            .args(arguments)
            .kill_on_drop(true);
        let output = runtime
            .block_on(async { tokio::time::timeout(REQUEST_TIMEOUT, command.output()).await })
            .map_err(|_| "Script configuration request timed out".to_string())?
            .map_err(|error| error.to_string())?;
        if output.status.success() {
            Ok(output.stdout)
        } else {
            let detail = String::from_utf8_lossy(&output.stderr);
            let detail = detail
                .lines()
                .last()
                .unwrap_or("Script configuration is unavailable");
            Err(detail
                .chars()
                .filter(|ch| !ch.is_control())
                .take(240)
                .collect())
        }
    }
}

enum Approval {
    Graph([u8; 32]),
    Ticket { locator: String, digest: [u8; 32] },
}

enum Request {
    ReviewTicket { locator: String, revision: u64 },
    Approve { approval: Approval, revision: u64 },
}

#[derive(Clone, Default)]
struct Installed {
    digest: Option<[u8; 32]>,
    bindings: Vec<(Chord, Action)>,
}

impl PartialEq for Installed {
    fn eq(&self, other: &Self) -> bool {
        self.digest == other.digest
    }
}

impl fmt::Display for Installed {
    fn fmt(&self, format: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.digest {
            Some(digest) => format.write_str(&hex(&digest)),
            None => format.write_str("default"),
        }
    }
}

pub(super) fn add_menu(
    app: AppDefinition,
    display: &WindowMount,
    directory: &Path,
    daemon: &Path,
) -> AppDefinition {
    let display = display.clone();
    let origin = Origin {
        directory: directory.into(),
        daemon: daemon.into(),
    };
    app.map_windows(move |window| {
        let display = display.clone();
        let origin = origin.clone();
        window.with_layer(move |b| mount(b, display, origin))
    })
}

#[derive(Clone, Copy)]
struct Mounted {
    window: WindowId,
    installed: Signal<Installed>,
    revision: Signal<u64>,
}

fn mount(b: &mut BuildCx<'_>, display: WindowMount, origin: Origin) -> El {
    let mounted = Mounted {
        window: b.window(),
        installed: b.signal(Installed::default()),
        revision: b.signal(0),
    };
    let (requests, mut pending) = bounded_channel(4);
    b.spawn("Script reviews and approvals", {
        let requests = requests.clone();
        let display = display.clone();
        let origin = origin.clone();
        move |task| async move {
            while let Some(request) = pending.recv().await {
                match request {
                    Request::ReviewTicket { locator, revision } => {
                        ticket::review(
                            &task,
                            mounted,
                            &display,
                            origin.clone(),
                            requests.clone(),
                            locator,
                            revision,
                        )
                        .await;
                    }
                    Request::Approve { approval, revision } => {
                        approve(&task, mounted, &display, origin.clone(), revision, approval).await;
                    }
                }
            }
        }
    });
    b.spawn("Approved script configuration", {
        let display = display.clone();
        let origin = origin.clone();
        move |task| async move {
            loop {
                let Some(revision) = task.write(|w| w.get(mounted.revision)) else {
                    return;
                };
                let origin = origin.clone();
                let result = task.background(move || origin.approved()).await;
                let _ = task.write(|w| {
                    if let Ok(config) = result
                        && w.get(mounted.revision) == revision
                    {
                        install(&display, w, mounted, config);
                    }
                });
                task.sleep(REFRESH_INTERVAL).await;
            }
        }
    });
    b.menus(|_| {
        vec![
            Menu {
                name: "Scripts".into(),
                items: vec![
                    MenuItem::Action {
                        id: REVIEW_COMMAND.into(),
                        label: "Review Script Changes…".into(),
                        enabled: true,
                        checked: None,
                        shortcut: None,
                    },
                    MenuItem::Action {
                        id: REVIEW_TICKET_COMMAND.into(),
                        label: "Review Agent Script Ticket…".into(),
                        enabled: true,
                        checked: None,
                        shortcut: None,
                    },
                ],
            },
            Menu {
                name: "Notifications".into(),
                items: vec![MenuItem::Action {
                    id: NOTIFICATIONS_COMMAND.into(),
                    label: "Enable Notifications…".into(),
                    enabled: true,
                    checked: None,
                    shortcut: None,
                }],
            },
        ]
    });
    vstack()
        .absolute()
        .width(0.)
        .height(0.)
        .on_command(REVIEW_COMMAND, {
            let display = display.clone();
            let origin = origin.clone();
            let requests = requests.clone();
            move |w| review(w, mounted, display.clone(), &origin, requests.clone())
        })
        .on_command(REVIEW_TICKET_COMMAND, {
            let display = display.clone();
            move |w| ticket::select(&display, w, mounted, requests.clone())
        })
        .on_command(NOTIFICATIONS_COMMAND, |w| {
            w.call_module(RequestNotificationPermission, |_, _| {});
        })
        .child(keyed(
            move |r| r.get(mounted.installed),
            move |b, current| {
                for (chord, action) in current.bindings.iter().cloned() {
                    let display = display.clone();
                    b.on_chord(chord, move |w| {
                        dispatch_action(&display, w, mounted.window, action.clone());
                    });
                }
                View::empty()
            },
        ))
}

fn review(
    w: &mut WriteCx<'_>,
    mounted: Mounted,
    display: WindowMount,
    origin: &Origin,
    requests: Sender<Request>,
) {
    let Some(revision) = w.get(mounted.revision).checked_add(1) else {
        return;
    };
    w.set(mounted.revision, revision);
    let root = origin.directory.join("scripts");
    w.spawn("Check scripts", move |task| async move {
        let candidate = task.background(move || check_graph(&root)).await;
        let _ = task.write(|w| {
            if w.get(mounted.revision) != revision {
                return;
            }
            let checked = match candidate {
                Ok(checked) => checked,
                Err(error) => {
                    set_script_diagnostic(&display, w, mounted.window, Some(error.diagnostic()));
                    return;
                }
            };
            set_script_diagnostic(&display, w, mounted.window, None);
            if w.get(mounted.installed).digest == Some(checked.digest) {
                return;
            }
            let callback_display = display.clone();
            let surface = HostSecuritySurface::confirmation(summary(&checked), move |w| {
                confirm(
                    w,
                    mounted,
                    &callback_display,
                    &requests,
                    revision,
                    Approval::Graph(checked.digest),
                );
            });
            if !begin_security_surface(&display, w, mounted.window, surface) {
                set_script_diagnostic(
                    &display,
                    w,
                    mounted.window,
                    Some("Finish the open confirmation before reviewing scripts".into()),
                );
            }
        });
    });
}

fn confirm(
    w: &mut WriteCx<'_>,
    mounted: Mounted,
    display: &WindowMount,
    requests: &Sender<Request>,
    revision: u64,
    approval: Approval,
) {
    dismiss_security_surface(display, w, mounted.window);
    if w.get(mounted.revision) != revision {
        return;
    }
    let Some(revision) = revision.checked_add(1) else {
        return;
    };
    w.set(mounted.revision, revision);
    if requests
        .send(Request::Approve { approval, revision })
        .is_err()
    {
        set_script_diagnostic(
            display,
            w,
            mounted.window,
            Some("Script approval is unavailable".into()),
        );
    }
}

async fn approve(
    task: &TaskCx,
    mounted: Mounted,
    display: &WindowMount,
    origin: Origin,
    revision: u64,
    approval: Approval,
) {
    let expected = match &approval {
        Approval::Graph(digest) => Some(*digest),
        Approval::Ticket { .. } => None,
    };
    let result = task.background(move || origin.approve(approval)).await;
    let _ = task.write(|w| {
        if w.get(mounted.revision) != revision {
            return;
        }
        match result {
            Ok(Some(config)) if expected.is_none_or(|digest| config.digest == digest) => {
                install(display, w, mounted, Some(config))
            }
            Ok(_) => set_script_diagnostic(
                display,
                w,
                mounted.window,
                Some("The approved script configuration changed".into()),
            ),
            Err(error) => set_script_diagnostic(display, w, mounted.window, Some(error)),
        }
    });
}

fn install(
    display: &WindowMount,
    w: &mut WriteCx<'_>,
    mounted: Mounted,
    config: Option<CheckedConfig>,
) {
    let digest = config.as_ref().map(|config| config.digest);
    if w.get(mounted.installed).digest == digest {
        return;
    }
    match project(config) {
        Ok(projected) => {
            w.set(mounted.installed, projected.installed);
            set_script_shortcuts(display, w, mounted.window, projected.shortcuts);
            set_script_pickers(display, w, mounted.window, projected.pickers);
            set_script_diagnostic(display, w, mounted.window, None);
        }
        Err(error) => set_script_diagnostic(display, w, mounted.window, Some(error.into())),
    }
}

#[derive(Default)]
struct Projection {
    installed: Installed,
    shortcuts: Vec<ConfiguredShortcut>,
    pickers: Vec<ConfiguredPicker>,
}

fn project(config: Option<CheckedConfig>) -> Result<Projection, &'static str> {
    let Some(config) = config else {
        return Ok(Projection::default());
    };
    let mut bindings = Vec::new();
    let mut shortcuts = Vec::new();
    for binding in config.shortcuts {
        let chord = binding
            .chord
            .parse()
            .map_err(|_| "Invalid approved shortcut")?;
        let action: Action = binding
            .action
            .parse()
            .map_err(|_| "Unavailable approved shortcut action")?;
        bindings.push((chord, action.clone()));
        shortcuts.push(ConfiguredShortcut {
            action,
            chord: binding.chord,
            line: binding.source.line,
        });
    }
    let pickers = config
        .pickers
        .into_iter()
        .map(|picker| {
            let items = picker
                .items
                .into_iter()
                .map(|item| {
                    let action = item
                        .action
                        .parse()
                        .map_err(|_| "Unavailable approved picker action")?;
                    Ok(ConfiguredPickerItem {
                        label: item.label,
                        action,
                    })
                })
                .collect::<Result<Vec<_>, &str>>()?;
            Ok(ConfiguredPicker {
                id: picker.id,
                title: picker.title,
                items,
                line: picker.source.line,
            })
        })
        .collect::<Result<Vec<_>, &str>>()?;
    Ok(Projection {
        installed: Installed {
            digest: Some(config.digest),
            bindings,
        },
        shortcuts,
        pickers,
    })
}

fn summary(checked: &CheckedConfig) -> String {
    use fmt::Write;
    let mut message = format!(
        "Apply reviewed scripts on this Host?\n{} shortcuts, {} pickers, {} schedules\n",
        checked.shortcuts.len(),
        checked.pickers.len(),
        checked.schedules.len()
    );
    for binding in &checked.shortcuts {
        let _ = writeln!(message, "{}  {}", binding.chord, binding.action);
    }
    for picker in &checked.pickers {
        let _ = writeln!(message, "Picker · {}", picker.title);
    }
    for schedule in &checked.schedules {
        let _ = writeln!(message, "Schedule · {}", schedule.spec.title);
    }
    message
}

fn hex(bytes: &[u8]) -> String {
    use fmt::Write;
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, rc::Rc};

    use octoii_script::config::{
        PickerItem, PickerRegistration, ShortcutRegistration, SourceLocation,
    };

    use super::*;

    #[test]
    fn confirmed_script_ticket_reaches_the_window_worker_after_the_sheet_closes() {
        use octara::{
            model::input::{InteractionEvent, Key, KeyEvent, Modifiers},
            runtime::Input,
        };
        let display = WindowMount::default();
        let received = Rc::new(Cell::new(0));
        let app = octoii_ui::app(display.clone()).map_windows({
            let received = received.clone();
            move |window| {
                let received = received.clone();
                let display = display.clone();
                window.with_layer(move |b| {
                    let mounted = Mounted {
                        window: b.window(),
                        installed: b.signal(Installed::default()),
                        revision: b.signal(1),
                    };
                    let (requests, mut pending) = bounded_channel(1);
                    b.spawn("Record script confirmation", move |_| async move {
                        if matches!(
                            pending.recv().await,
                            Some(Request::Approve {
                                approval: Approval::Ticket { .. },
                                revision: 2
                            })
                        ) {
                            received.set(received.get() + 1);
                        }
                    });
                    b.spawn("Show script confirmation", move |task| async move {
                        let callback_display = display.clone();
                        let surface = HostSecuritySurface::confirmation(
                            "Review Agent script edit".into(),
                            move |w| {
                                confirm(
                                    w,
                                    mounted,
                                    &callback_display,
                                    &requests,
                                    1,
                                    Approval::Ticket {
                                        locator: "script-approval".into(),
                                        digest: [7; 32],
                                    },
                                );
                            },
                        );
                        let _ = task.write(|w| {
                            begin_security_surface(&display, w, mounted.window, surface)
                        });
                    });
                    vstack()
                })
            }
        });
        let mut driver = octara_inspect::HeadlessDriver::default();
        let window = driver.launch(app).unwrap()[0];
        driver
            .dispatch(
                window,
                Input::Interaction(InteractionEvent::Key(KeyEvent::new(
                    Key::Enter,
                    Modifiers::META,
                ))),
            )
            .unwrap();
        assert_eq!(received.get(), 1);
    }

    #[test]
    fn approved_script_projection_preserves_user_action_and_picker_location() {
        let source = SourceLocation {
            path: "scripts/layout.ts".into(),
            line: 14,
        };
        let checked = CheckedConfig {
            digest: [7; 32],
            shortcuts: vec![ShortcutRegistration {
                chord: "mod+alt+n".into(),
                action: "chrome.show_navigation".into(),
                source: source.clone(),
            }],
            pickers: vec![PickerRegistration {
                id: "layout".into(),
                title: "Layout".into(),
                items: vec![PickerItem {
                    label: "Show navigation".into(),
                    action: "chrome.show_navigation".into(),
                }],
                source,
            }],
            ..CheckedConfig::default()
        };
        let projected = project(Some(checked)).unwrap();
        assert_eq!(projected.installed.digest, Some([7; 32]));
        assert_eq!(projected.installed.bindings[0].1, Action::ShowNavigation);
        assert_eq!(projected.shortcuts[0].line, 14);
        assert_eq!(projected.pickers[0].line, 14);
        assert_eq!(projected.pickers[0].items[0].action, Action::ShowNavigation);
    }
}
