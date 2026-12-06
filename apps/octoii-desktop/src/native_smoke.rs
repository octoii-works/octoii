#![cfg(target_os = "macos")]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use objc2_app_kit::NSWorkspace;
use serde_json::Value;
use tempfile::TempDir;

const WAIT: Duration = Duration::from_secs(20);
const DESKTOP: &str = env!("CARGO_BIN_EXE_octoii-desktop");

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

struct ProbeTerminal<'a>(&'a Fixture);

impl Drop for ProbeTerminal<'_> {
    fn drop(&mut self) {
        let _ = self.0.output(&["proc", "stop", "native-stage"]);
    }
}

struct Fixture {
    scratch: TempDir,
    cli: PathBuf,
    profile: PathBuf,
    workspace: PathBuf,
    keychain: PathBuf,
}

impl Fixture {
    fn initialize() -> Self {
        let cli = PathBuf::from(
            std::env::var_os("OCTOII_NATIVE_SMOKE_CLI")
                .expect("set OCTOII_NATIVE_SMOKE_CLI to the built Octoii CLI"),
        );
        let cli = cli.canonicalize().unwrap();
        let scratch = tempfile::Builder::new()
            .prefix("ost-")
            .tempdir_in("/tmp")
            .unwrap();
        let profile = scratch.path().join("profile");
        let workspace = scratch.path().join("work with spaces");
        let keychain = scratch.path().join("Library/Keychains/fixture.keychain");
        let fixture = Self {
            scratch,
            cli,
            profile,
            workspace,
            keychain,
        };
        fs::create_dir(&fixture.workspace).unwrap();
        fs::create_dir_all(fixture.scratch.path().join("Library/Preferences")).unwrap();
        fs::create_dir_all(fixture.keychain.parent().unwrap()).unwrap();
        let password = fixture.process("/usr/bin/uuidgen").output().unwrap();
        assert!(password.status.success());
        let password = std::str::from_utf8(&password.stdout).unwrap().trim();
        for verb in ["create-keychain", "unlock-keychain"] {
            let status = fixture
                .process("/usr/bin/security")
                .args([verb, "-p", password])
                .arg(&fixture.keychain)
                .status()
                .unwrap();
            assert!(status.success(), "scratch Keychain operation failed");
        }
        fixture.run(&["init"]);
        fixture
    }

    fn process(&self, executable: impl AsRef<Path>) -> Command {
        let mut command = Command::new(executable.as_ref());
        command
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", self.scratch.path())
            .env("CFFIXED_USER_HOME", self.scratch.path())
            .env("OCTOII_PROFILE_KEYCHAIN", &self.keychain)
            .stdin(Stdio::null());
        if let Some(lock) = std::env::var_os("OCTOII_SIPHON_LOCK") {
            command.env("OCTOII_SIPHON_LOCK", lock);
        }
        command
    }

    fn cli(&self) -> Command {
        let mut command = self.process(&self.cli);
        command.arg("--data-dir").arg(&self.profile);
        command
    }

    fn output(&self, args: &[&str]) -> Output {
        self.cli().args(args).output().unwrap()
    }

    fn run(&self, args: &[&str]) -> String {
        let output = self.output(args);
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn wait_success(&self, args: &[&str]) -> String {
        let deadline = Instant::now() + WAIT;
        loop {
            let output = self.output(args);
            if output.status.success() {
                return String::from_utf8(output.stdout).unwrap();
            }
            assert!(
                Instant::now() < deadline,
                "{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            thread::sleep(Duration::from_millis(30));
        }
    }
}

#[test]
#[ignore = "launches a native Octara window and requires a GUI session"]
fn window_exports_a_real_native_artifact_and_closing_display_keeps_the_pty() {
    let fixture = Fixture::initialize();
    let _daemon = Process(
        fixture
            .cli()
            .arg("daemon")
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    fixture.wait_success(&["proc", "list"]);
    let session = fixture.run(&[
        "session",
        "create",
        "--workspace",
        fixture.workspace.to_str().unwrap(),
        "--title",
        "Native Stage fixture",
    ]);
    let session = session.trim();
    let proc = fixture.run(&[
        "proc",
        "spawn",
        "--session",
        session,
        "--name",
        "native-stage",
        "--",
        "/bin/sh",
        "-c",
        "printf 'live Stage fixture\\n'; IFS= read -r line",
    ]);
    let proc = proc.trim();
    let _terminal = ProbeTerminal(&fixture);
    let mut desktop = Process(
        fixture
            .process(DESKTOP)
            .arg("--data-dir")
            .arg(&fixture.profile)
            .arg("--daemon")
            .arg(&fixture.cli)
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    fixture.wait_success(&["ui", "status"]);
    fixture.run(&[
        "ui",
        "open",
        "artifact",
        "--session",
        session,
        "--target",
        proc,
        "--focus",
        "false",
    ]);
    let foreground = frontmost_pid();
    fixture.run(&[
        "proc",
        "spawn",
        "--session",
        session,
        "--kind",
        "agent",
        "--name",
        "focus-probe",
        "--",
        "/bin/sh",
        "-c",
        r#""$1" --data-dir "$2" ui open artifact --session "$3" --target "$4" --focus true"#,
        "focus-probe",
        fixture.cli.to_str().unwrap(),
        fixture.profile.to_str().unwrap(),
        session,
        proc,
    ]);
    let focus_probe = fixture.run(&["proc", "wait", "focus-probe"]);
    assert!(focus_probe.contains("\"code\":0"));
    assert_eq!(
        frontmost_pid(),
        foreground,
        "an Agent open changed the foreground application"
    );
    let status = fixture.run(&["ui", "status"]);
    assert!(status.contains("\"mode\":\"standard\"") && status.contains(proc));
    let result = fixture.wait_success(&["ui", "shot", "artifact.png"]);
    let result: Value = serde_json::from_str(&result).unwrap();
    let shot = &result["Shot"];
    let image_path = PathBuf::from(shot["path"].as_str().unwrap());
    let image = image::open(image_path).unwrap().to_rgba8();
    assert_eq!(image.width(), shot["width"].as_u64().unwrap() as u32);
    assert_eq!(image.height(), shot["height"].as_u64().unwrap() as u32);
    assert!(
        image.pixels().any(|pixel| pixel != image.get_pixel(0, 0)),
        "the Artifact export must contain its rendered report"
    );
    let denied = fixture.output(&["ui", "shot", "../escape.png"]);
    assert!(!denied.status.success());
    assert!(!fixture.profile.join("escape.png").exists());
    desktop.0.kill().unwrap();
    desktop.0.wait().unwrap();
    let rows: Vec<octoii_core::ProcRecord> =
        serde_json::from_str(&fixture.run(&["proc", "list", "--session", session, "--json"]))
            .unwrap();
    assert!(
        rows.iter()
            .any(|row| row.id.to_string() == proc && row.state == octoii_core::ProcState::Running)
    );
}

fn frontmost_pid() -> i32 {
    NSWorkspace::sharedWorkspace()
        .frontmostApplication()
        .expect("a native smoke test requires a foreground application")
        .processIdentifier()
}
