#[cfg(all(test, target_os = "macos"))]
mod tests {
    use std::{
        env, fs,
        path::{Path, PathBuf},
        process::{Child, Command, ExitStatus},
        thread,
        time::{Duration, Instant},
    };

    use objc2::rc::autoreleasepool;
    use objc2_app_kit::NSRunningApplication;
    use octara::{
        model::geometry::{Point, Size},
        runtime::RestartState,
    };
    use octoii_client::{RuntimeHandle, profile::AUTHORITY_FILE};
    use octoii_ui::theme::ThemeSettings;

    const MAIN: &str = "octoii.main";

    // Run in an Aqua session with OCTOII_DESKTOP_TEST_BUNDLE or OCTOII_DESKTOP_TEST_CLI.
    #[test]
    fn native_chrome_and_restart_keep_the_daemon_available() {
        let Some(launch) = Launch::from_env() else {
            return;
        };
        let fixture = Fixture {
            directory: tempfile::Builder::new()
                .prefix("octoii-ui-")
                .tempdir_in("/tmp")
                .unwrap(),
            launch,
        };
        fixture.create_keychain();
        let capture = fixture.directory.path().join("first-frame.png");
        let mut desktop = fixture.launch(&capture);
        let vibrant = desktop.frame(&capture);
        let daemon = fixture.daemon_pid();
        fixture.assert_keychain_authority();
        desktop.quit();
        let mut state = fixture.window_state();
        let first = state.window_geometry[MAIN];
        assert!(first.position.is_some());
        assert_eq!(state.normal_window_geometry[MAIN], first);
        assert_sidebar_chrome(&vibrant, first.scale);
        assert_eq!(vibrant.get_pixel(vibrant.width() - 4, 40)[3], 255);
        let mut appearance = serde_json::to_value(ThemeSettings::default()).unwrap();
        appearance["light"]["opaqueWindows"] = true.into();
        appearance["dark"]["opaqueWindows"] = true.into();
        fs::write(
            fixture.profile().join("appearance.json"),
            serde_json::to_vec(&appearance).unwrap(),
        )
        .unwrap();
        let position = Point::new(112.0, 96.0);
        let size = Size::new(936.0, 648.0);
        let requested = octara::WindowGeometry {
            position: Some(position),
            size,
            scale: 0.5,
            ..first
        };
        state.window_geometry.insert(MAIN.into(), requested);
        state.normal_window_geometry.insert(MAIN.into(), requested);
        state
            .values
            .insert("octoii.sidebar-open".into(), serde_json::json!(false));
        fs::write(
            fixture.window_state_path(),
            serde_json::to_vec(&state).unwrap(),
        )
        .unwrap();

        let capture = fixture.directory.path().join("restored-frame.png");
        let mut desktop = fixture.launch(&capture);
        let opaque = desktop.frame(&capture);
        // The first frame can arrive before the window-state debounce fires.
        desktop.quit();
        let state = fixture.window_state();
        let restored = state.window_geometry[MAIN];
        assert_eq!(restored.position, Some(position));
        assert_eq!(restored.size, size);
        // A restored position can land on another display with a different backing scale.
        assert_ne!(restored.scale, requested.scale);
        assert_eq!(state.normal_window_geometry[MAIN], restored);
        assert_eq!(
            state.values.get("octoii.sidebar-open"),
            Some(&serde_json::json!(false))
        );
        assert_eq!(
            opaque.dimensions(),
            (
                (size.width * restored.scale).round() as u32,
                (size.height * restored.scale).round() as u32
            )
        );
        assert_sidebar_chrome(&opaque, restored.scale);
        assert_eq!(opaque.get_pixel(4, 40)[3], 255);
        // Native composition follows the offscreen scene capture. Compare rendered sidebar colors.
        assert_ne!(
            vibrant.get_pixel(4, 40),
            opaque.get_pixel(4, 40),
            "glass and opaque sidebar colors should differ"
        );
        assert_eq!(fixture.daemon_pid(), daemon);
    }

    fn assert_sidebar_chrome(frame: &image::RgbaImage, scale: f32) {
        let pixel = |point: u32| (point as f32 * scale).round() as u32;
        let background = frame.get_pixel(pixel(4), pixel(20));
        let differs = |left, right| {
            (pixel(left)..pixel(right)).any(|x| {
                (pixel(14)..pixel(32)).any(|y| {
                    let color = frame.get_pixel(x, y);
                    color
                        .0
                        .iter()
                        .zip(background.0)
                        .any(|(a, b)| a.abs_diff(b) > 20)
                })
            })
        };
        assert!(
            !differs(16, 70),
            "sidebar content overlaps the traffic lights"
        );
        assert!(
            differs(80, 200),
            "sidebar branding did not render alongside the native chrome"
        );
    }

    struct WindowProcess(Child);

    impl WindowProcess {
        fn frame(&mut self, path: &Path) -> image::RgbaImage {
            let deadline = Instant::now() + Duration::from_secs(30);
            while !path.is_file() {
                assert!(
                    Instant::now() < deadline,
                    "the window never presented a frame"
                );
                assert!(
                    self.0.try_wait().unwrap().is_none(),
                    "the desktop exited before its first frame"
                );
                thread::sleep(Duration::from_millis(20));
            }
            image::open(path).unwrap().into_rgba8()
        }

        fn quit(&mut self) {
            autoreleasepool(|_| {
                let pid = i32::try_from(self.0.id()).unwrap();
                let application =
                    NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
                        .expect("the captured native window belongs to a running AppKit app");
                assert!(application.terminate(), "AppKit rejected the quit request");
            });
            assert!(self.wait_for_exit().success());
        }

        fn wait_for_exit(&mut self) -> ExitStatus {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if let Some(status) = self.0.try_wait().unwrap() {
                    return status;
                }
                assert!(Instant::now() < deadline, "the native window did not quit");
                thread::sleep(Duration::from_millis(20));
            }
        }
    }

    impl Drop for WindowProcess {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    enum Launch {
        Bundle(PathBuf),
        Direct(PathBuf),
    }

    impl Launch {
        fn from_env() -> Option<Self> {
            if let Some(bundle) = env::var_os("OCTOII_DESKTOP_TEST_BUNDLE") {
                return Some(Self::Bundle(PathBuf::from(bundle).canonicalize().unwrap()));
            }
            env::var_os("OCTOII_DESKTOP_TEST_CLI")
                .map(|cli| Self::Direct(PathBuf::from(cli).canonicalize().unwrap()))
        }

        fn cli(&self) -> PathBuf {
            match self {
                Self::Bundle(bundle) => bundle.join("Contents/Resources/assets/octoii"),
                Self::Direct(cli) => cli.clone(),
            }
        }
    }

    struct Fixture {
        directory: tempfile::TempDir,
        launch: Launch,
    }

    impl Fixture {
        fn create_keychain(&self) {
            let home = self.directory.path();
            fs::create_dir_all(home.join("Library/Keychains")).unwrap();
            fs::create_dir_all(home.join("Library/Preferences")).unwrap();
            let random = Command::new("/usr/bin/uuidgen").output().unwrap();
            assert!(random.status.success());
            let password = std::str::from_utf8(&random.stdout).unwrap().trim();
            for operation in ["create-keychain", "unlock-keychain"] {
                assert!(
                    self.security()
                        .args([operation, "-p", password])
                        .arg(self.keychain())
                        .status()
                        .unwrap()
                        .success(),
                    "unable to {operation} for the test profile"
                );
            }
        }

        fn security(&self) -> Command {
            let mut command = Command::new("/usr/bin/security");
            // Keychain creation registers the new file in the caller's preferences.
            command
                .env("HOME", self.directory.path())
                .env("CFFIXED_USER_HOME", self.directory.path());
            command
        }

        fn keychain(&self) -> PathBuf {
            self.directory
                .path()
                .join("Library/Keychains/authority.keychain")
        }

        fn assert_keychain_authority(&self) {
            let authority = fs::read_to_string(self.profile().join(AUTHORITY_FILE)).unwrap();
            let account = authority
                .strip_prefix("octoii-login-keychain-v1:")
                .expect("the profile authority should be stored in the scratch Keychain");
            let item = self
                .security()
                .args([
                    "find-generic-password",
                    "-s",
                    "com.octoii.profile-authority",
                    "-a",
                    account,
                ])
                .arg(self.keychain())
                .output()
                .unwrap();
            assert!(
                item.status.success(),
                "the scratch Keychain has no authority entry"
            );
        }

        fn launch(&self, capture: &Path) -> WindowProcess {
            let mut command = match &self.launch {
                Launch::Bundle(bundle) => {
                    Command::new(bundle.join("Contents/MacOS/octoii-desktop"))
                }
                Launch::Direct(cli) => {
                    let mut direct = Command::new(env!("CARGO_BIN_EXE_octoii-desktop"));
                    direct.arg("--daemon").arg(cli);
                    direct
                }
            };
            WindowProcess(
                command
                    .env_clear()
                    .env("HOME", self.directory.path())
                    .env("CFFIXED_USER_HOME", self.directory.path())
                    .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                    .env("OCTOII_PROFILE_KEYCHAIN", self.keychain())
                    .env("OCTARA_CAPTURE", capture)
                    .env("OCTARA_CAPTURE_AFTER_MS", "0")
                    .arg("--data-dir")
                    .arg(self.profile())
                    .spawn()
                    .unwrap(),
            )
        }

        fn window_state_path(&self) -> PathBuf {
            self.profile().join("window-state.json")
        }

        fn window_state(&self) -> RestartState {
            serde_json::from_slice(&fs::read(self.window_state_path()).unwrap()).unwrap()
        }

        fn profile(&self) -> PathBuf {
            self.directory
                .path()
                .canonicalize()
                .unwrap()
                .join("profile with spaces")
        }

        fn daemon_pid(&self) -> u32 {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let client = RuntimeHandle::connect_daemon(self.profile()).await.unwrap();
                let pid = client.daemon_status().await.unwrap().pid;
                client.shutdown().await.unwrap();
                assert_eq!(self.daemon_processes(), [pid]);
                pid
            })
        }

        fn daemon_processes(&self) -> Vec<u32> {
            let expected = format!(
                "{} --data-dir {} daemon",
                self.launch.cli().display(),
                self.profile().display(),
            );
            let Ok(processes) = Command::new("/bin/ps")
                .args(["-axww", "-o", "pid=,command="])
                .output()
            else {
                return Vec::new();
            };
            String::from_utf8_lossy(&processes.stdout)
                .lines()
                .filter_map(|line| {
                    let (pid, command) = line.trim_start().split_once(' ')?;
                    if command.trim_start() != expected {
                        return None;
                    }
                    pid.parse().ok()
                })
                .collect()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            for pid in self.daemon_processes() {
                let _ = Command::new("/bin/kill")
                    .args(["-TERM", &pid.to_string()])
                    .status();
            }
            let socket = self.profile().join(octoii_client::ipc::SOCKET_NAME);
            let deadline = Instant::now() + Duration::from_secs(3);
            while socket.exists() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            let _ = self
                .security()
                .arg("delete-keychain")
                .arg(self.keychain())
                .output();
        }
    }
}
