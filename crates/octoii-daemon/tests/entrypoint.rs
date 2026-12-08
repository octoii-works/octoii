#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::process::Command;

use octoii_protocol::release::BUILD_VERSION;

const DAEMON: &str = env!("CARGO_BIN_EXE_octoii-daemon");

#[test]
fn daemon_accepts_the_independent_serve_entrypoint() {
    let version = Command::new(DAEMON).arg("--version").output().unwrap();
    assert!(version.status.success());
    assert_eq!(
        String::from_utf8(version.stdout).unwrap().trim(),
        format!("octoii-daemon {BUILD_VERSION}")
    );
    let help = Command::new(DAEMON)
        .args(["serve", "--help"])
        .output()
        .unwrap();
    assert!(help.status.success());
    let help = String::from_utf8(help.stdout).unwrap();
    for flag in ["--data-dir", "--no-relay", "--exec-relay", "--pin-endpoint"] {
        assert!(help.contains(flag));
    }
    let conflicting = Command::new(DAEMON)
        .args([
            "serve",
            "--no-relay",
            "--exec-relay",
            "https://relay.invalid",
        ])
        .output()
        .unwrap();
    assert!(!conflicting.status.success());
    let legacy = Command::new(DAEMON)
        .args(["--data-dir", "/unused", "daemon"])
        .output()
        .unwrap();
    assert!(!legacy.status.success());
}
