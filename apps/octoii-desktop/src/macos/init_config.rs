//! Desktop shortcuts from an explicitly reviewed, window-local init.ts.

use std::{
    fmt,
    fs::OpenOptions,
    io::{self, Read},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

use octara::{AppDefinition, prelude::*};
use octara_modules::notifications::RequestNotificationPermission;
use octoii_script::{EntryPoint, Host, Limits, Progress, RunOptions, Script, SourceFormat};
use octoii_ui::{WindowMount, chrome::dispatch_action, model::Action};
use serde::Deserialize;

const REVIEW_COMMAND: &str = "octoii.desktop.review-init";
const NOTIFICATIONS_COMMAND: &str = "octoii.desktop.enable-notifications";
const MAX_SOURCE: usize = 64 * 1024;
const MAX_SHORTCUTS: usize = 16;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    chord: String,
    action: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    shortcuts: Vec<Binding>,
}

struct Reviewed {
    bindings: Vec<(Chord, Action)>,
    summary: String,
}

/// An installation is created only in the native approval callback for these exact bindings.
/// The configuration VM has no host functions, modules, search, or persisted state.
#[derive(Clone, Default)]
struct Installed {
    review: u64,
    bindings: Vec<(Chord, Action)>,
}

impl PartialEq for Installed {
    fn eq(&self, other: &Self) -> bool {
        self.review == other.review
    }
}

impl fmt::Display for Installed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.review.fmt(f)
    }
}

pub(super) fn add_menu(app: AppDefinition, display: &WindowMount) -> AppDefinition {
    let path = std::env::home_dir().map(|home| home.join(".config/octoii/init.ts"));
    with_menu(app, display, path)
}

fn with_menu(app: AppDefinition, display: &WindowMount, path: Option<PathBuf>) -> AppDefinition {
    app.map_windows({
        let display = display.clone();
        move |window| {
            let display = display.clone();
            let path = path.clone();
            window.with_layer(move |b| mount(b, display, path))
        }
    })
}

fn mount(b: &mut BuildCx<'_>, display: WindowMount, path: Option<PathBuf>) -> El {
    let window = b.window();
    let installed = b.signal(Installed::default());
    let revision = b.signal(0_u64);
    b.menus(|_| {
        vec![
            Menu {
                name: "Shortcuts".into(),
                items: vec![MenuItem::Action {
                    id: REVIEW_COMMAND.into(),
                    label: "Review init.ts…".into(),
                    enabled: true,
                    checked: None,
                    shortcut: None,
                }],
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
        .on_command(REVIEW_COMMAND, move |w| {
            review(w, revision, installed, path.as_deref())
        })
        .on_command(NOTIFICATIONS_COMMAND, |w| {
            w.call_module(RequestNotificationPermission, |_, _| {});
        })
        .child(keyed(
            move |r| r.get(installed),
            move |b, current| {
                for (chord, action) in current.bindings.iter().cloned() {
                    let display = display.clone();
                    b.on_chord(chord, move |w| {
                        dispatch_action(&display, w, window, action.clone());
                    });
                }
                View::empty()
            },
        ))
}

fn review(
    w: &mut WriteCx<'_>,
    revision: Signal<u64>,
    installed: Signal<Installed>,
    path: Option<&Path>,
) {
    let Some(next) = w.get(revision).checked_add(1) else {
        return;
    };
    w.set(revision, next);
    let result = path
        .ok_or("Home directory is unavailable".into())
        .and_then(|path| read_source(path).map_err(|error| error.to_string()))
        .and_then(|source| evaluate(&source));
    match result {
        Ok(reviewed) => w.ask(
            Ask::Prompt {
                level: PromptLevel::Info,
                message: "Install these desktop shortcuts?".into(),
                detail: Some(reviewed.summary),
                answers: vec!["Cancel".into(), "Install".into()],
            },
            move |w, answer| {
                if w.get(revision) == next && answer == Answer::Prompt(Some(1)) {
                    w.set(
                        installed,
                        Installed {
                            review: next,
                            bindings: reviewed.bindings,
                        },
                    );
                }
            },
        ),
        Err(detail) => w.ask(
            Ask::Prompt {
                level: PromptLevel::Warning,
                message: "Unable to load init.ts".into(),
                detail: Some(detail),
                answers: vec!["OK".into()],
            },
            |_, _| {},
        ),
    }
}

fn read_source(path: &Path) -> io::Result<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "init.ts must be a regular file",
        ));
    }
    let mut source = String::new();
    file.take((MAX_SOURCE + 1) as u64)
        .read_to_string(&mut source)?;
    if source.len() > MAX_SOURCE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "init.ts exceeds 64 KiB",
        ));
    }
    Ok(source)
}

fn evaluate(source: &str) -> Result<Reviewed, String> {
    let host = Host {
        namespace: "octoii",
        functions: &[],
        limits: Limits {
            memory_max: 4 << 20,
            steps_max: 20_000,
        },
        seed: 0,
        search: None,
    };
    let (_, result) = Script::start_configured(
        source,
        &host,
        RunOptions {
            format: SourceFormat::TypeScript,
            entry: EntryPoint::Module,
            ..RunOptions::default()
        },
        0,
    );
    let Progress::Returned(Some(result)) = result else {
        return Err("Export a default object with a shortcuts array".into());
    };
    let config: Config =
        serde_json::from_str(&result).map_err(|_| "Invalid shortcuts configuration")?;
    if config.shortcuts.len() > MAX_SHORTCUTS {
        return Err("Too many shortcuts".into());
    }
    let mut bindings = Vec::new();
    let mut summary = String::new();
    for binding in config.shortcuts {
        let chord: Chord = binding.chord.parse().map_err(|_| "Invalid shortcut key")?;
        if !chord.platform_mod
            || chord.modifiers != Modifiers::ALT
            || !matches!(chord.key, Key::Char(key) if key.is_ascii_lowercase())
        {
            return Err("Use mod+alt+ followed by a letter".into());
        }
        if bindings.iter().any(|(existing, _)| *existing == chord) {
            return Err("A shortcut key was assigned twice".into());
        }
        let Key::Char(key) = chord.key else {
            unreachable!("validated shortcut key")
        };
        let action: Action = binding
            .action
            .parse()
            .map_err(|_| "Unknown shortcut action")?;
        if !matches!(action, Action::ClosePeek | Action::ShowNavigation) {
            return Err("This action is unavailable to shortcuts in init.ts".into());
        }
        use std::fmt::Write;
        writeln!(
            summary,
            "Command+Option+{}  {}",
            key.to_ascii_uppercase(),
            action.meta().title
        )
        .expect("writing to a String succeeds");
        bindings.push((chord, action));
    }
    if bindings.is_empty() {
        summary = "Remove custom shortcuts for this window.".into();
    }
    Ok(Reviewed { bindings, summary })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_native_approval_installs_the_reviewed_bindings() {
        use octara::{
            HostReply,
            model::input::InteractionEvent,
            runtime::{HostCommand, Input},
        };
        use octara_inspect::HeadlessDriver;
        use octoii_client::rpc::{WindowCommand, WindowMode, WindowReply};
        use octoii_ui::chrome::display_command;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("init.ts");
        std::fs::write(
            &path,
            r#"export default { shortcuts: [
            { chord: "mod+alt+w", action: "chrome.show_navigation" },
        ] }"#,
        )
        .unwrap();
        let display = WindowMount::default();
        let mut driver = HeadlessDriver::default();
        let window = driver
            .launch(with_menu(
                octoii_ui::app(display.clone()),
                &display,
                Some(path.clone()),
            ))
            .unwrap()[0];
        display_command(
            &display,
            driver.app_mut(),
            window,
            WindowCommand::ToggleFocus {
                scope: None,
                focus: false,
            },
        )
        .unwrap();
        let mode = |driver: &mut HeadlessDriver| {
            let (WindowReply::Status(status), _) =
                display_command(&display, driver.app_mut(), window, WindowCommand::Status).unwrap()
            else {
                panic!("missing status");
            };
            status.mode
        };
        let key = |driver: &mut HeadlessDriver| {
            driver
                .dispatch(
                    window,
                    Input::Interaction(InteractionEvent::Key(KeyEvent::new(
                        Key::Char('w'),
                        Modifiers::META | Modifiers::ALT,
                    ))),
                )
                .unwrap()
        };

        key(&mut driver);
        assert_eq!(mode(&mut driver), WindowMode::Focus);
        driver
            .dispatch(
                window,
                Input::Host(HostReply::MenuCommand {
                    name: REVIEW_COMMAND.into(),
                    chord: None,
                }),
            )
            .unwrap();
        let ask = driver
            .take_host_commands()
            .into_iter()
            .find_map(|command| match command {
                HostCommand::Ask {
                    id,
                    ask: Ask::Prompt { answers, .. },
                    ..
                } if answers.len() == 2 => Some(id),
                _ => None,
            })
            .expect("native confirmation was requested");
        std::fs::write(path, r#"export default { shortcuts: [] }"#).unwrap();
        key(&mut driver);
        assert_eq!(mode(&mut driver), WindowMode::Focus);

        driver
            .dispatch(
                window,
                Input::Host(HostReply::AskAnswer {
                    id: ask,
                    answer: Answer::Prompt(Some(1)),
                }),
            )
            .unwrap();
        key(&mut driver);
        assert_eq!(mode(&mut driver), WindowMode::Standard);
    }

    #[test]
    fn init_vm_accepts_only_reviewable_layout_shortcuts() {
        let config = evaluate(
            r#"export default { shortcuts: [
            { chord: "mod+alt+w", action: "chrome.show_navigation" },
            { chord: "mod+alt+p", action: "peek.close" },
        ] }"#,
        )
        .unwrap();
        assert_eq!(config.bindings.len(), 2);
        for source in [
            r#"export default { shortcuts: [{ chord: "mod+alt+a", action: "approve" }] }"#,
            r#"export default { shortcuts: [{ chord: "enter", action: "chrome.show_navigation" }] }"#,
            r#"import "stdio"; export default { shortcuts: [] }"#,
            r#"await octoii.approval.accept(); export default { shortcuts: [] }"#,
            r#"while (true) {}"#,
        ] {
            assert!(evaluate(source).is_err());
        }
    }
}
