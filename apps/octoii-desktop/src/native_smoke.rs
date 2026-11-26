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
    use octoii_runtime::RuntimeHandle;

    // Build the octoii CLI first, then set OCTOII_DESKTOP_TEST_CLI to that binary.
    // The test needs an Aqua login session for the native window and its first frame.
    #[test]
    fn native_window_exit_keeps_spawned_daemon_available() {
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
        let daemon = fixture.wrapper();
        let capture = fixture.0.path().join("first-frame.png");
        let desktop = Command::new(env!("CARGO_BIN_EXE_octoii-desktop"))
            .env_clear()
            .env("HOME", fixture.0.path())
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("OCTOII_TEST_CLI", &cli)
            .env("OCTOII_TEST_PID", fixture.pid_file())
            .env("OCTARA_CAPTURE", &capture)
            .env("OCTARA_CAPTURE_AFTER_MS", "0")
            .arg("--data-dir")
            .arg(&profile)
            .arg("--daemon")
            .arg(daemon)
            .spawn()
            .unwrap();
        let mut desktop = WindowProcess(desktop);
        let deadline = Instant::now() + Duration::from_secs(30);
        while !capture.is_file() {
            assert!(
                Instant::now() < deadline,
                "the window never presented a frame"
            );
            assert!(
                desktop.0.try_wait().unwrap().is_none(),
                "the desktop exited before its first frame"
            );
            thread::sleep(Duration::from_millis(20));
        }
        assert!(fs::read(capture).unwrap().starts_with(b"\x89PNG\r\n\x1a\n"));
        autoreleasepool(|_| {
            let pid = i32::try_from(desktop.0.id()).unwrap();
            let application = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
                .expect("the captured native window belongs to a running AppKit app");
            assert!(application.terminate(), "AppKit rejected the quit request");
        });
        assert!(desktop.wait_for_exit().success());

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

    struct WindowProcess(Child);

    impl WindowProcess {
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
                let socket = profile.join(octoii_runtime::ipc::SOCKET_NAME);
                let deadline = Instant::now() + Duration::from_secs(3);
                while socket.exists() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(20));
                }
            }
        }
    }
}
