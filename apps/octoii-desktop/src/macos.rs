use std::{
    env, fs, io,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

use clap::Parser;
use objc2::MainThreadMarker;
use objc2_app_kit::NSApplication;
use octara::{
    App, AppDefinition, HostReply, WindowGeometry,
    model::input::InteractionEvent,
    module::OctaraModule,
    runtime::{Input, RestartState, WindowId},
};
use octara_host_native::{ShellError, ShellFrames, ShellHook};
use octara_modules::secure_store::{MacOsKeychain, module_with_macos_keychain};

mod appearance;
mod browser;
mod init_config;
mod live_entries;
mod settings;
mod settings_backend;
mod terminal;
mod window;

#[derive(Default, Parser)]
#[command(version, about = "Octoii desktop")]
struct Options {
    /// Profile directory (defaults to OCTOII_DATA_DIR, OCTOII_HOME or ~/.octoii).
    #[arg(long, value_name = "PATH")]
    data_dir: Option<PathBuf>,
    /// Path to the octoii CLI (defaults to OCTOII_DAEMON, the bundled or sibling binary, or PATH).
    #[arg(long, value_name = "PATH")]
    daemon: Option<PathBuf>,
    /// Verify with Touch ID after an explicit Full Run Mode confirmation.
    #[arg(long)]
    require_biometrics: bool,
}

struct ConnectedDesktop {
    application: AppDefinition,
    directory: PathBuf,
    daemon: PathBuf,
    display: octoii_ui::chrome::WindowMount,
    terminal: terminal::TerminalMount,
    browser: browser::BrowserMount,
    require_biometrics: bool,
    settings: settings::SettingsHost,
}

pub fn run() -> Result<(), Box<dyn std::error::Error>> {
    let options = Options::parse();
    let ConnectedDesktop {
        application,
        directory,
        daemon,
        display,
        terminal,
        browser,
        require_biometrics,
        settings,
    } = connect(options, true)?;
    let desktop = window::DesktopHost::new(
        directory.clone(),
        daemon,
        display,
        terminal,
        browser,
        require_biometrics,
    )
    .with_settings(settings);
    let memory = WindowMemory::for_launch(directory);
    let application = restore_window_state(application, memory.as_ref());
    let result = octara_host_native::run_app_with_hook(
        application,
        WindowHooks {
            memory,
            selection: None,
            key_window: None,
            save_after_input: false,
            inspect_actions: false,
            desktop,
        },
    );
    result.map_err(Into::into)
}

/// Start the desktop from the environment of an Octara runner.
pub fn startup() -> AppDefinition {
    match connect(Options::default(), false) {
        Ok(ConnectedDesktop {
            application,
            directory,
            ..
        }) => {
            let memory = WindowMemory::for_launch(directory);
            restore_window_state(application, memory.as_ref())
        }
        Err(error) => {
            eprintln!("octoii-desktop: {error}");
            std::process::exit(1);
        }
    }
}

fn restore_window_state(
    application: AppDefinition,
    memory: Option<&WindowMemory>,
) -> AppDefinition {
    let Some(state) = memory.and_then(|memory| memory.last_state.clone()) else {
        return application;
    };
    application.startup(move |app| {
        app.import_persisted(state);
        Ok(())
    })
}

fn connect(
    options: Options,
    interactive: bool,
) -> Result<ConnectedDesktop, Box<dyn std::error::Error>> {
    let data_dir = options
        .data_dir
        .or_else(|| env::var_os("OCTOII_DATA_DIR").map(PathBuf::from))
        .or_else(|| env::var_os("OCTOII_HOME").map(PathBuf::from))
        .or_else(|| env::home_dir().map(|home| home.join(".octoii")))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "specify --data-dir or set OCTOII_DATA_DIR",
            )
        })?;
    let data_dir = std::path::absolute(data_dir)?;
    let daemon = daemon_executable(options.daemon)?;
    if interactive {
        open_profile(&data_dir, &daemon)
            .map_err(|error| format!("cannot open profile {}: {error}", data_dir.display()))?;
    }
    let directory = data_dir.canonicalize()?;
    let host = local_host(&directory)?;
    let require_biometrics = options.require_biometrics
        || (interactive
            && profile_preferences(&directory, &daemon)?
                .security
                .require_biometrics);
    let settings = settings::SettingsHost::new(
        directory.clone(),
        daemon.clone(),
        options.require_biometrics,
    )?;
    let appearance = settings.appearance();

    let terminal = terminal::TerminalMount::default();
    let browser = browser::BrowserMount::for_host(host);
    let display = octoii_ui::chrome::WindowMount::default()
        .with_host(host)
        .with_appearance(appearance.clone())
        .with_terminal({
            let terminal = terminal.clone();
            move |b, pane| terminal.mount(b, pane)
        })
        .with_browser({
            let browser = browser.clone();
            move |b, pane, configuration| browser.view(b, pane, configuration)
        });
    let application = init_config::add_menu(
        octoii_ui::desktop_app(display.clone(), &appearance, settings.scheme()),
        &display,
        &directory,
        &daemon,
    )
    .map_windows({
        let display = display.clone();
        move |window| {
            let display = display.clone();
            window.with_layer(move |b| settings_menu(b, display))
        }
    })
    .with_module(octara_modules::picker::module())
    .with_module(octara_modules::biometrics::module())
    .with_module(octara_modules::haptics::module())
    .with_module(octara_modules::desktop_shell::module())
    .with_module(octara_modules::webview::module())
    .with_module(octara_modules::notifications::module())
    .with_module(desktop_secure_store());
    Ok(ConnectedDesktop {
        application,
        directory,
        daemon,
        display,
        terminal,
        browser,
        require_biometrics,
        settings,
    })
}

fn desktop_secure_store() -> impl OctaraModule {
    // The ad-hoc bundle has no Data Protection access group. Use the same Keychain
    // for reads and writes, governed by its own ACL and unlock policy.
    module_with_macos_keychain(MacOsKeychain::Login)
}

const WINDOW_SAVE_DEBOUNCE: Duration = Duration::from_millis(350);

struct WindowMemory {
    directory: PathBuf,
    last_state: Option<RestartState>,
    geometry: Option<WindowGeometry>,
    sampled_frame: Option<u64>,
    sample_after: Duration,
    pending: Option<(RestartState, Duration)>,
    wake_at: Option<Duration>,
}

impl WindowMemory {
    fn for_launch(directory: PathBuf) -> Option<Self> {
        env::var_os("OCTARA_RESTART_STATE")
            .is_none()
            .then(|| Self::open(directory))
    }

    fn open(directory: PathBuf) -> Self {
        let mut memory = Self {
            directory,
            last_state: None,
            geometry: None,
            sampled_frame: None,
            sample_after: Duration::ZERO,
            pending: None,
            wake_at: None,
        };
        let path = memory.path();
        match fs::read(&path).and_then(|bytes| {
            serde_json::from_slice::<RestartState>(&bytes).map_err(io::Error::from)
        }) {
            Ok(state) => memory.last_state = Some(state),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => eprintln!("octoii-desktop: cannot load {}: {error}", path.display()),
        }
        memory
    }

    fn path(&self) -> PathBuf {
        self.directory.join("agent-os-window.v1.json")
    }

    fn write(&self, state: &RestartState) -> io::Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(&self.directory)?;
        serde_json::to_writer(&mut file, state)?;
        file.persist(self.path()).map_err(|error| error.error)?;
        Ok(())
    }

    fn flush_pending(&mut self) {
        let Some((state, _)) = self.pending.take() else {
            return;
        };
        if self.last_state.as_ref() == Some(&state) {
            return;
        }
        if let Err(error) = self.write(&state) {
            eprintln!(
                "octoii-desktop: cannot save {}: {error}",
                self.path().display()
            );
        }
        self.last_state = Some(state);
    }

    fn observe(
        &mut self,
        app: &mut App,
        input_committed: bool,
        frame: Option<u64>,
    ) -> Result<(), ShellError> {
        let now = app.runtime().now();
        let geometry = app
            .runtime()
            .windows()
            .next()
            .map(|(_, window)| window.window_geometry())
            .filter(|geometry| geometry.position.is_some());
        let geometry_changed = geometry.is_some() && self.geometry != geometry;
        let mut frame_changed = frame.is_some() && self.sampled_frame != frame;
        if geometry.is_some()
            && (geometry_changed || input_committed || (frame_changed && now >= self.sample_after))
        {
            // Commit capture is eager for input and geometry. Asynchronous frames
            // share a sample so scrolling never serializes all persisted bindings per tick.
            self.geometry = geometry;
            self.sampled_frame = frame;
            self.sample_after = now + WINDOW_SAVE_DEBOUNCE;
            frame_changed = false;
            let state = app.export_persisted();
            let current = self
                .pending
                .as_ref()
                .map(|(state, _)| state)
                .or(self.last_state.as_ref());
            if !state.window_geometry.is_empty() && current != Some(&state) {
                self.pending = Some((state, now + WINDOW_SAVE_DEBOUNCE));
            }
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|(_, deadline)| *deadline <= now)
        {
            self.flush_pending();
        }
        let deadline = self
            .pending
            .as_ref()
            .map(|(_, deadline)| *deadline)
            .into_iter()
            .chain((geometry.is_some() && frame_changed).then_some(self.sample_after))
            .min();
        if let Some(deadline) = deadline
            && self
                .wake_at
                .is_none_or(|wake| wake <= now || deadline < wake)
        {
            // Use the Octara clock so geometry writes can wait while input hooks stay responsive.
            app.runtime_mut()
                .build(|build| {
                    build.spawn("Save window state", move |task| async move {
                        task.sleep_until(deadline).await;
                    });
                })
                .map_err(|error| ShellError(error.to_string()))?;
            self.wake_at = Some(deadline);
        }
        Ok(())
    }
}

impl Drop for WindowMemory {
    fn drop(&mut self) {
        self.flush_pending();
    }
}

struct WindowHooks {
    memory: Option<WindowMemory>,
    selection: Option<WindowId>,
    key_window: Option<WindowId>,
    save_after_input: bool,
    inspect_actions: bool,
    desktop: window::DesktopHost,
}

impl ShellHook for WindowHooks {
    fn before_input(&mut self, app: &App, window: WindowId, input: &Input) {
        self.inspect_actions = true;
        match input {
            Input::Interaction(InteractionEvent::WindowActive(true)) => {
                self.key_window = Some(window);
            }
            Input::Interaction(InteractionEvent::WindowActive(false))
                if self.key_window == Some(window) =>
            {
                self.key_window = None;
            }
            _ => {}
        }
        if matches!(
            input,
            Input::Interaction(InteractionEvent::PointerUp { .. } | InteractionEvent::Key(_))
                | Input::Host(HostReply::DocumentSelection { .. })
        ) {
            self.selection = Some(window);
            self.save_after_input = true;
        }
        if matches!(input, Input::Host(HostReply::CloseRequested))
            && let Some(memory) = &mut self.memory
        {
            memory.pending = Some((app.export_persisted(), app.runtime().now()));
        }
    }

    fn tick(
        &mut self,
        app: &mut App,
        frames: &ShellFrames<'_>,
    ) -> Result<Option<Duration>, ShellError> {
        if let Some(window) = self.selection.take() {
            self.desktop
                .sync_selection(app, window)
                .map_err(|error| ShellError(error.to_string()))?;
        }
        let window = app.runtime().windows().find_map(|(&id, w)| {
            (w.options().persistence_key.as_deref() == Some("octoii.main")).then_some(id)
        });
        if let Some(memory) = &mut self.memory {
            let frame = window
                .and_then(|id| frames.presented(id))
                .map(|frame| frame.stamp.frame);
            memory.observe(app, self.save_after_input, frame)?;
        }
        self.save_after_input = false;
        let inspect_actions = std::mem::take(&mut self.inspect_actions);
        let foreground = window.is_some()
            && self.key_window == window
            && MainThreadMarker::new()
                .is_some_and(|main| NSApplication::sharedApplication(main).isActive());
        self.desktop
            .tick(app, window, frames, inspect_actions, foreground)
            .map_err(|error| ShellError(error.to_string()))
    }
}

fn open_profile(directory: &Path, daemon: &Path) -> Result<(), Box<dyn std::error::Error>> {
    if directory
        .join(octoii_runtime::profile::IDENTITY_FILE)
        .is_file()
    {
        return Ok(());
    }
    if !empty_or_missing(directory)? {
        return Err(octoii_runtime::profile::UninitializedProfile.into());
    }
    let output = Command::new(daemon)
        .arg("--data-dir")
        .arg(directory)
        .arg("init")
        .output()?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        return Err(format!("octoii init failed ({}): {}", output.status, detail.trim()).into());
    }
    Ok(())
}

fn profile_preferences(
    directory: &Path,
    daemon: &Path,
) -> Result<octoii_core::Preferences, Box<dyn std::error::Error>> {
    let output = Command::new(daemon)
        .arg("--data-dir")
        .arg(directory)
        .args(["preferences", "get"])
        .output()?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        return Err(format!("cannot read profile preferences: {}", detail.trim()).into());
    }
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn local_host(directory: &Path) -> io::Result<octoii_core::HostId> {
    octoii_runtime::profile::LocalProfile::local_host_id(directory)
}

fn settings_menu(
    b: &mut octara::prelude::BuildCx<'_>,
    display: octoii_ui::WindowMount,
) -> octara::El {
    use octara::prelude::*;
    let window = b.window();
    b.menus(|_| {
        vec![Menu {
            name: "Octoii".into(),
            items: vec![MenuItem::Action {
                id: "octoii.desktop.settings".into(),
                label: "Settings…".into(),
                enabled: true,
                checked: None,
                shortcut: None,
            }],
        }]
    });
    vstack()
        .absolute()
        .size(0)
        .on_command("octoii.desktop.settings", move |w| {
            octoii_ui::chrome::dispatch_action(
                &display,
                w,
                window,
                octoii_ui::model::Action::OpenSettings,
            );
        })
}

fn empty_or_missing(directory: &Path) -> io::Result<bool> {
    match directory.symlink_metadata() {
        Ok(_) => Ok(fs::read_dir(directory)?.next().transpose()?.is_none()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

fn daemon_executable(explicit: Option<PathBuf>) -> io::Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;

    let check = |path: &Path| -> io::Result<PathBuf> {
        let canonical = path.canonicalize()?;
        let metadata = fs::metadata(&canonical)?;
        if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "expected an executable file",
            ));
        }
        Ok(canonical)
    };
    let configured = explicit.map(|path| ("--daemon", path)).or_else(|| {
        env::var_os("OCTOII_DAEMON").map(|value| ("OCTOII_DAEMON", PathBuf::from(value)))
    });
    if let Some((setting, path)) = configured {
        return check(&path).map_err(|error| {
            io::Error::new(
                error.kind(),
                format!("{setting} {}: {error}", path.display()),
            )
        });
    }

    let sibling = env::current_exe()
        .ok()
        .map(|exe| exe.with_file_name("octoii"));
    let bundled = sibling.as_deref().and_then(bundled_daemon);
    let path = env::var_os("PATH");
    bundled
        .into_iter()
        .chain(sibling)
        .chain(path.iter().flat_map(env::split_paths).map(|dir| dir.join("octoii")))
        .find_map(|candidate| check(&candidate).ok())
        .ok_or_else(|| io::Error::new(
            io::ErrorKind::NotFound,
            "could not find the octoii CLI in the app bundle, beside the desktop executable or on PATH. Supply --daemon PATH or set OCTOII_DAEMON",
        ))
}

fn bundled_daemon(executable: &Path) -> Option<PathBuf> {
    let macos = executable.parent()?;
    let contents = macos.parent()?;
    let bundle = contents.parent()?;
    (macos.ends_with("MacOS") && contents.ends_with("Contents") && bundle.extension()? == "app")
        .then(|| contents.join("Resources/assets/octoii"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    use octara::{
        WindowDefinition,
        module::{HostSurfaceKind, ModuleCall, ModuleError},
        prelude::{WindowOptions, hstack, point},
    };
    use octara_inspect::driver::HeadlessDriver;
    use octara_modules::secure_store::{AccessPolicy, SecureDelete, SecureGet, SecureSet};

    #[test]
    #[ignore = "requires an unlocked macOS login keychain"]
    fn native_keychain_round_trip() {
        const SERVICE: &str = "com.octoii.desktop.secure-store-smoke";
        let mut driver = HeadlessDriver::default();
        driver
            .app_mut()
            .runtime_mut()
            .set_module_host_kind(HostSurfaceKind::MacOs);
        driver
            .launch(AppDefinition::new().with_module(desktop_secure_store()))
            .unwrap();

        let fixture = tempfile::tempdir().unwrap();
        let account = format!(
            "{}-{}",
            std::process::id(),
            fixture.path().file_name().unwrap().to_str().unwrap()
        );
        let secret = b"synthetic Octoii Keychain smoke value".to_vec();
        let get = || SecureGet {
            service: SERVICE.into(),
            account: account.as_str().into(),
        };
        assert_eq!(keychain_call(&mut driver, get()).unwrap(), None);
        let store = keychain_call(
            &mut driver,
            SecureSet {
                service: SERVICE.into(),
                account: account.as_str().into(),
                secret: secret.clone().into(),
                access: AccessPolicy::WhenUnlocked,
            },
        );
        let load = keychain_call(&mut driver, get());
        let system_item = Command::new("/usr/bin/security")
            .args(["find-generic-password", "-s", SERVICE, "-a", &account])
            .output();
        let remove = keychain_call(
            &mut driver,
            SecureDelete {
                service: SERVICE.into(),
                account: account.as_str().into(),
            },
        );
        let absent = keychain_call(&mut driver, get());

        store.unwrap();
        assert_eq!(load.unwrap(), Some(secret.into()));
        assert!(system_item.unwrap().status.success());
        assert!(remove.unwrap());
        assert_eq!(absent.unwrap(), None);
    }

    fn keychain_call<C: ModuleCall>(
        driver: &mut HeadlessDriver,
        request: C,
    ) -> Result<C::Output, ModuleError> {
        let (sender, receiver) = std::sync::mpsc::channel();
        driver
            .app_mut()
            .update(|write| {
                write.call_module(request, move |_, result| sender.send(result).unwrap());
            })
            .unwrap();
        receiver
            .try_recv()
            .expect("the inline module worker completed its Keychain operation")
    }

    #[test]
    fn window_memory_saves_the_latest_geometry_after_the_debounce() {
        const KEY: &str = "window-memory";
        let directory = tempfile::tempdir().unwrap();
        let mut memory = WindowMemory::open(directory.path().to_owned());
        let mut driver = HeadlessDriver::default();
        let window = driver
            .launch(AppDefinition::new().window(WindowDefinition::new(
                WindowOptions {
                    persistence_key: Some(KEY.into()),
                    ..WindowOptions::default()
                },
                |_| hstack(),
            )))
            .unwrap()[0];
        let initial = driver
            .app()
            .runtime()
            .window(window)
            .unwrap()
            .window_geometry();
        let start = driver.app().runtime().now();
        driver
            .dispatch(
                window,
                Input::Host(HostReply::GeometryChanged(octara::WindowGeometry {
                    position: Some(point(16.0, 32.0)),
                    ..initial
                })),
            )
            .unwrap();
        memory.observe(driver.app_mut(), false, None).unwrap();
        assert_eq!(
            driver.app().runtime().next_deadline(),
            Some(start + WINDOW_SAVE_DEBOUNCE)
        );

        let second = start + Duration::from_millis(100);
        driver.advance_to(second).unwrap();
        let position = point(48.0, 64.0);
        driver
            .dispatch(
                window,
                Input::Host(HostReply::GeometryChanged(octara::WindowGeometry {
                    position: Some(position),
                    ..initial
                })),
            )
            .unwrap();
        memory.observe(driver.app_mut(), false, None).unwrap();
        driver.advance_to(start + WINDOW_SAVE_DEBOUNCE).unwrap();
        memory.observe(driver.app_mut(), false, None).unwrap();
        assert!(!memory.path().exists());
        assert_eq!(
            driver.app().runtime().next_deadline(),
            Some(second + WINDOW_SAVE_DEBOUNCE)
        );

        driver.advance_to(second + WINDOW_SAVE_DEBOUNCE).unwrap();
        memory.observe(driver.app_mut(), false, None).unwrap();
        let state: RestartState =
            serde_json::from_slice(&fs::read(memory.path()).unwrap()).unwrap();
        assert_eq!(state.window_geometry[KEY].position, Some(position));
    }

    #[test]
    fn explicit_daemon_accepts_executables_with_spaces() {
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("octoii executable");
        fs::write(&binary, "").unwrap();
        fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            daemon_executable(Some(binary.clone())).unwrap(),
            binary.canonicalize().unwrap()
        );
    }

    #[test]
    fn explicit_daemon_rejects_a_directory_or_nonexecutable_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("octoii");
        fs::write(&file, "").unwrap();
        for path in [file, dir.path().to_owned()] {
            let error = daemon_executable(Some(path)).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            assert!(error.to_string().starts_with("--daemon"));
        }
    }

    #[test]
    fn startup_does_not_initialize_a_nonempty_unrecognized_directory() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(directory.path().join("existing-data"), "keep").unwrap();
        let error = open_profile(directory.path(), Path::new("unused")).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<octoii_runtime::profile::UninitializedProfile>(),
            Some(octoii_runtime::profile::UninitializedProfile)
        ));
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }
}
