#[cfg(all(test, target_os = "macos"))]
mod tests {
    use std::{
        env, fs,
        os::unix::fs::PermissionsExt,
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
    use octoii_client::RuntimeHandle;
    use octoii_ui::theme::ThemeSettings;

    const MAIN: &str = "octoii.main";

    // Build the octoii CLI first, then set OCTOII_DESKTOP_TEST_CLI to that binary.
    // The test needs an Aqua login session for the native window and its first frame.
    #[test]
    fn native_chrome_and_restart_keep_the_daemon_available() {
        let Some(cli) = env::var_os("OCTOII_DESKTOP_TEST_CLI") else {
            return;
        };
        let cli = PathBuf::from(cli).canonicalize().unwrap();
        let fixture = Fixture(
            tempfile::Builder::new()
                .prefix("octoii-ui-")
                .tempdir_in("/tmp")
                .unwrap(),
        );
        let profile = fixture.profile();
        let capture = fixture.0.path().join("first-frame.png");
        let mut desktop = fixture.launch(&cli, &capture);
        let vibrant = desktop.frame(&capture);
        desktop.quit();
        let mut state = fixture.window_state();
        let first = state.window_geometry[MAIN];
        assert!(first.position.is_some());
        assert_eq!(state.normal_window_geometry[MAIN], first);
        assert_sidebar_chrome(&vibrant, first.scale);
        let sidebar_alpha = vibrant.get_pixel(4, 40)[3];
        assert!(
            (200..240).contains(&sidebar_alpha),
            "sidebar alpha was {sidebar_alpha}"
        );
        assert_eq!(vibrant.get_pixel(vibrant.width() - 4, 40)[3], 255);
        let mut appearance = serde_json::to_value(ThemeSettings::default()).unwrap();
        appearance["light"]["opaqueWindows"] = true.into();
        appearance["dark"]["opaqueWindows"] = true.into();
        fs::write(
            profile.join("appearance.json"),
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

        let capture = fixture.0.path().join("restored-frame.png");
        let mut desktop = fixture.launch(&cli, &capture);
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
        let tokio = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tokio.block_on(async {
            let runtime = RuntimeHandle::connect_daemon(&profile).await.unwrap();
            let status = runtime.daemon_status().await.unwrap();
            assert_eq!(status.pid, read_pid(&fixture.pid_file()).unwrap());
            runtime.shutdown().await.unwrap();
        });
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

    struct Fixture(tempfile::TempDir);

    impl Fixture {
        fn launch(&self, cli: &Path, capture: &Path) -> WindowProcess {
            WindowProcess(
                Command::new(env!("CARGO_BIN_EXE_octoii-desktop"))
                    .env_clear()
                    .env("HOME", self.0.path())
                    .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                    .env("OCTOII_TEST_CLI", cli)
                    .env("OCTOII_TEST_PID", self.pid_file())
                    .env("OCTARA_CAPTURE", capture)
                    .env("OCTARA_CAPTURE_AFTER_MS", "0")
                    .arg("--data-dir")
                    .arg(self.profile())
                    .arg("--daemon")
                    .arg(self.wrapper())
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
            self.0
                .path()
                .canonicalize()
                .unwrap()
                .join("profile with spaces")
        }

        fn pid_file(&self) -> PathBuf {
            self.0.path().join("daemon.pid")
        }

        fn wrapper(&self) -> PathBuf {
            let path = self.0.path().join("octoii CLI");
            fs::write(
                &path,
                "#!/bin/sh\nif [ \"$3\" = daemon ]; then\n    printf '%s\\n' \"$$\" > \"$OCTOII_TEST_PID\"\nfi\nexec \"$OCTOII_TEST_CLI\" \"$@\"\n",
            )
            .unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            path
        }
    }

    fn read_pid(file: &Path) -> Option<u32> {
        fs::read_to_string(file)
            .ok()?
            .trim()
            .parse()
            .ok()
            .filter(|&pid| pid > 1)
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let Some(pid) = read_pid(&self.pid_file()) else {
                return;
            };
            let pid = pid.to_string();
            let Ok(process) = Command::new("/bin/ps")
                .args(["-ww", "-p", &pid, "-o", "command="])
                .output()
            else {
                return;
            };
            let command = String::from_utf8_lossy(&process.stdout);
            let profile = self.profile();
            if command.contains(profile.to_str().unwrap()) {
                let _ = Command::new("/bin/kill").args(["-TERM", &pid]).status();
                let socket = profile.join(octoii_client::ipc::SOCKET_NAME);
                let deadline = Instant::now() + Duration::from_secs(3);
                while socket.exists() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }
}
