#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};
use {
    octoii_client::client::{OctoiiClient, RpcClientError},
    octoii_client::scoped_reader::ScopedReader,
    octoii_client::transport::{read_frame, write_frame},
    octoii_protocol::release::DAEMON_EXECUTABLE,
    octoii_protocol::rpc::{RpcCall, RpcCredential, RpcError, RpcFrame, RpcRequest, SOCKET_NAME},
};
use {
    octoii_core::schedule::{
        ScheduleReply, ScheduleRequest, ScheduleRun, ScheduleRunStatus, ScheduleSpec,
        ScheduleTarget, Trigger,
    },
    octoii_core::{
        GateError, ProcRecord, ProcRef, ProcToken, PtySnapshotPage, PtySnapshotTrigger, SessionId,
        SpawnRequest,
    },
    octoii_protocol::syscall::{Syscall, SyscallReply},
};

const CLI: &str = env!("CARGO_BIN_EXE_octoii");
const WAIT: Duration = Duration::from_secs(20);
#[cfg(target_os = "linux")]
const FIXTURE_KEY: &[u8] = b"c361c361c361c361c361c361c361c361c361c361c361c361c361c361c361c361\n";

#[cfg(target_os = "macos")]
#[tokio::test]
async fn initialized_profile_keeps_its_identity_and_refuses_a_different_bearer() {
    let profile = Profile::initialize().await;
    let files = [
        "identity",
        "authority",
        "proc-client.v1",
        "proc-host.v1",
        "host-identity.v1",
    ];
    let before = files.map(|name| fs::read(profile.directory.join(name)).unwrap());
    for length in [31, 32, 33] {
        let mut child = profile
            .command(Path::new(CLI).with_file_name(DAEMON_EXECUTABLE))
            .arg(octoii_protocol::release::INIT_PROFILE_ENTRY)
            .arg("--data-dir")
            .arg(&profile.directory)
            .stdin(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&[0xe4; 33][..length])
            .await
            .unwrap();
        assert!(
            !timeout(WAIT, child.wait())
                .await
                .unwrap()
                .unwrap()
                .success()
        );
    }
    profile.run(&["init"]).await;
    assert_eq!(
        before,
        files.map(|name| fs::read(profile.directory.join(name)).unwrap())
    );
}

#[tokio::test]
async fn config_cli_reads_schema_reloads_and_keeps_the_last_good_snapshot() {
    let profile = Profile::initialize().await;
    let schema: serde_json::Value =
        serde_json::from_str(&profile.run(&["config", "schema"]).await).unwrap();
    assert!(schema["properties"]["policy"].is_object());
    assert!(!profile.directory.join(SOCKET_NAME).exists());
    let mut daemon = profile.daemon().await;
    let file = profile.directory.join("octoii.jsonc");
    fs::write(
        &file,
        "{\n  \"version\": 1,\n  // Bound child execution.\n  \"policy\": { \"max_concurrent_children\": 2, },\n}\n",
    )
    .unwrap();
    let checked: serde_json::Value =
        serde_json::from_str(&profile.run(&["config", "check", "--json"]).await).unwrap();
    assert_eq!(checked["effective"]["policy"]["max_concurrent_children"], 2);
    let reloaded: serde_json::Value =
        serde_json::from_str(&profile.run(&["config", "reload", "--json"]).await).unwrap();
    assert_eq!(reloaded, checked);
    let listed: serde_json::Value =
        serde_json::from_str(&profile.run(&["do", "session.list", "--json"]).await).unwrap();
    assert!(listed.is_object());

    fs::write(&file, r#"{"version":2}"#).unwrap();
    let rejected = timeout(WAIT, profile.cli().args(["config", "reload"]).output())
        .await
        .unwrap()
        .unwrap();
    assert!(!rejected.status.success());
    let active: serde_json::Value =
        serde_json::from_str(&profile.run(&["config", "show", "--json"]).await).unwrap();
    assert_eq!(active, reloaded);
    daemon.kill().await.unwrap();
}

#[tokio::test]
async fn config_feed_publishes_checked_reload_over_the_resident_socket() {
    use octoii_protocol::config_rpc::{ConfigEvent, ConfigRequest};

    let (profile, client) = Profile::initialize_host().await;
    let file = profile.directory.join("octoii.jsonc");
    let candidate = profile.directory.join("config-candidate.jsonc");
    let replace_config = |content: &str| {
        fs::write(&candidate, content).unwrap();
        fs::rename(&candidate, &file).unwrap();
    };
    replace_config(r#"{"version":1}"#);
    let mut daemon = profile.daemon().await;
    let mut feed = client.observe_config_events(None).await.unwrap();
    let Some(ConfigEvent::Snapshot(initial)) =
        timeout(WAIT, feed.next_frame()).await.unwrap().unwrap()
    else {
        panic!("expected initial checked configuration");
    };
    replace_config("{\n  broken");
    let Some(ConfigEvent::Diagnostic {
        workspace: None,
        diagnostic,
    }) = timeout(WAIT, feed.next_frame()).await.unwrap().unwrap()
    else {
        panic!("expected reload diagnostic");
    };
    assert_eq!(diagnostic.line, Some(2));
    assert_eq!(
        client
            .config(ConfigRequest::Get { workspace: None })
            .await
            .unwrap(),
        initial
    );

    replace_config(r#"{"version":1,"policy":{"max_concurrent_children":2}}"#);
    let Some(ConfigEvent::Snapshot(published)) =
        timeout(WAIT, feed.next_frame()).await.unwrap().unwrap()
    else {
        panic!("expected new checked configuration");
    };
    assert_ne!(published.digest, initial.digest);
    assert_eq!(
        client
            .config(ConfigRequest::Get { workspace: None })
            .await
            .unwrap(),
        published
    );
    daemon.kill().await.unwrap();
}

#[tokio::test]
async fn preferences_and_schedules_use_the_resident_store() {
    let profile = Profile::initialize().await;
    let mut daemon = profile.daemon().await;
    let session = profile.create_session("Reminder source").await;
    let preferences = octoii_core::Preferences {
        default_proc_budget: octoii_core::ProcBudget {
            max_depth: 0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut set = profile
        .cli()
        .args(["preferences", "set", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    set.stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&preferences).unwrap())
        .await
        .unwrap();
    assert!(timeout(WAIT, set.wait()).await.unwrap().unwrap().success());
    let reloaded: octoii_core::Preferences =
        serde_json::from_str(&profile.run(&["preferences", "get"]).await).unwrap();
    assert_eq!(reloaded, preferences);
    let spec = ScheduleSpec {
        session,
        title: "Review next build".into(),
        host: None,
        trigger: Trigger::Interval { every_ms: 60_000 },
        target: ScheduleTarget::Notify {
            title: "Build".into(),
            body: "Use the locked build.".into(),
        },
        policy: Default::default(),
    };
    let path = profile.home.path().join("schedule.json");
    fs::write(&path, serde_json::to_vec(&spec).unwrap()).unwrap();
    let reply = profile
        .run(&["schedule", "create", path.to_str().unwrap(), "--json"])
        .await;
    let ScheduleReply::Item(item) = serde_json::from_str(&reply).unwrap() else {
        panic!("expected created Schedule")
    };
    let id = item.schedule.id.to_string();
    let session = session.to_string();
    profile
        .run(&["schedule", "run", &id, "--session", &session])
        .await;
    let history = profile
        .run(&["schedule", "history", &id, "--session", &session, "--json"])
        .await;
    let runs: Vec<ScheduleRun> = serde_json::from_str(&history).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, ScheduleRunStatus::Done);
    let sessions: Vec<octoii_core::SessionRecord> =
        serde_json::from_str(&profile.run(&["session", "list"]).await).unwrap();
    assert_eq!(
        sessions.len(),
        1,
        "a reminder must use its existing Session"
    );

    let command = ScheduleSpec {
        title: "Scheduled command".into(),
        trigger: Trigger::Once {
            at_ms: octoii_runtime::HostClock::new().now_ms() + 60_000,
        },
        target: ScheduleTarget::Spawn {
            spec: Box::new(SpawnRequest {
                program: "/usr/bin/touch".into(),
                args: vec!["scheduled-command-finished".into()],
                kind: octoii_core::ProcKind::Command,
                ..Default::default()
            }),
        },
        ..spec
    };
    fs::write(&path, serde_json::to_vec(&command).unwrap()).unwrap();
    let reply = profile
        .run(&["schedule", "create", path.to_str().unwrap(), "--json"])
        .await;
    let ScheduleReply::Item(item) = serde_json::from_str(&reply).unwrap() else {
        panic!("expected created Command schedule")
    };
    let id = item.schedule.id.to_string();
    profile
        .run(&["schedule", "run", &id, "--session", &session])
        .await;
    timeout(WAIT, async {
        loop {
            let history = profile
                .run(&["schedule", "history", &id, "--session", &session, "--json"])
                .await;
            let runs: Vec<ScheduleRun> = serde_json::from_str(&history).unwrap();
            if runs
                .first()
                .is_some_and(|run| run.status == ScheduleRunStatus::Done)
            {
                break;
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("scheduled Command did not settle");
    assert!(
        profile
            .workspace
            .join("scheduled-command-finished")
            .is_file()
    );
    daemon.kill().await.unwrap();
}

struct Profile {
    home: TempDir,
    directory: PathBuf,
    workspace: PathBuf,
}

impl Profile {
    fn fresh() -> Self {
        let home = tempfile::Builder::new()
            .prefix("octp-")
            .tempdir_in("/tmp")
            .unwrap();
        let directory = home.path().join("profile");
        let workspace = home.path().join("workspace with spaces");
        fs::create_dir(&workspace).unwrap();
        Self {
            home,
            directory,
            workspace,
        }
    }

    async fn initialize() -> Self {
        let profile = Self::fresh();
        #[cfg(target_os = "macos")]
        {
            profile.create_test_keychain().await;
            profile.run(&["init"]).await;
        }
        #[cfg(target_os = "linux")]
        profile
            .run_with_fixture_key(&["init", "--unlock-key-stdin"])
            .await;
        profile
    }

    async fn initialize_host() -> (Self, OctoiiClient) {
        #[cfg(target_os = "macos")]
        let (profile, token) = {
            // Provision the isolated fixture through the daemon's normal one-time pipe.
            // The test supplies this bearer and never reads another executable's slot.
            let profile = Self::fresh();
            profile.create_test_keychain().await;
            let token = [83_u8; 32];
            let executable = Path::new(CLI).with_file_name(DAEMON_EXECUTABLE);
            let mut command = profile.command(executable);
            if let Some(lock) = std::env::var_os("OCTOII_SIPHON_LOCK") {
                command.env("OCTOII_SIPHON_LOCK", lock);
            }
            let mut child = command
                .arg(octoii_protocol::release::INIT_PROFILE_ENTRY)
                .arg("--data-dir")
                .arg(&profile.directory)
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(&token).await.unwrap();
            let result = timeout(WAIT, child.wait_with_output())
                .await
                .unwrap()
                .unwrap();
            assert!(
                result.status.success(),
                "profile provisioning failed: {}",
                String::from_utf8_lossy(&result.stderr)
            );
            (profile, token)
        };
        #[cfg(target_os = "linux")]
        let (profile, token) = {
            use octoii_runtime::profile::{CredentialKey, linux::OsCredentialStore};

            let profile = Self::initialize().await;
            let token = CredentialKey::host(&profile.directory)
                .load_32(&OsCredentialStore::rpc_only())
                .unwrap();
            (profile, token)
        };
        let client = OctoiiClient::new(
            profile.directory.join(SOCKET_NAME),
            RpcCredential::Host(token),
        );
        (profile, client)
    }

    async fn host_session(&self, client: &OctoiiClient, title: &str) -> SessionId {
        let SyscallReply::Workspace(workspace) = client
            .call_syscall(Syscall::WorkspaceRegister {
                path: self.workspace.clone(),
                id: None,
            })
            .await
            .unwrap()
        else {
            panic!("expected a Workspace");
        };
        let SyscallReply::Session(session) = client
            .call_syscall(Syscall::SessionCreate {
                workspace: workspace.id,
                title: title.into(),
            })
            .await
            .unwrap()
        else {
            panic!("expected a Session");
        };
        session.id
    }

    fn command(&self, program: impl AsRef<Path>) -> Command {
        let mut command = Command::new(program.as_ref());
        command
            .env_clear()
            .env("HOME", self.home.path())
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .stdin(Stdio::null())
            .kill_on_drop(true);
        #[cfg(target_os = "macos")]
        command
            .env("CFFIXED_USER_HOME", self.home.path())
            .env("OCTOII_PROFILE_KEYCHAIN", self.keychain());
        command
    }

    #[cfg(target_os = "macos")]
    fn keychain(&self) -> PathBuf {
        self.home.path().join("Library/Keychains/fixture.keychain")
    }

    #[cfg(target_os = "macos")]
    async fn create_test_keychain(&self) {
        fs::create_dir_all(self.home.path().join("Library/Preferences")).unwrap();
        fs::create_dir_all(self.keychain().parent().unwrap()).unwrap();
        let password = self.command("/usr/bin/uuidgen").output().await.unwrap();
        assert!(password.status.success());
        let password = std::str::from_utf8(&password.stdout).unwrap().trim();
        for operation in ["create-keychain", "unlock-keychain"] {
            let status = self
                .command("/usr/bin/security")
                .args([operation, "-p", password])
                .arg(self.keychain())
                .status()
                .await
                .unwrap();
            assert!(status.success(), "fixture keychain {operation} failed");
        }
    }

    fn cli(&self) -> Command {
        let mut command = self.command(CLI);
        if let Some(lock) = std::env::var_os("OCTOII_SIPHON_LOCK") {
            command.env("OCTOII_SIPHON_LOCK", lock);
        }
        command.arg("--data-dir").arg(&self.directory);
        command
    }

    async fn run(&self, args: &[&str]) -> String {
        let output = timeout(WAIT, self.cli().args(args).output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            output.status.success(),
            "CLI request failed for {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    #[cfg(target_os = "linux")]
    async fn run_with_fixture_key(&self, args: &[&str]) {
        let mut child = self
            .cli()
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(FIXTURE_KEY)
            .await
            .unwrap();
        let output = timeout(WAIT, child.wait_with_output())
            .await
            .unwrap()
            .unwrap();
        assert!(
            output.status.success(),
            "fixture command {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    async fn daemon(&self) -> Child {
        let executable = Path::new(CLI).with_file_name(DAEMON_EXECUTABLE);
        assert!(
            executable.is_file(),
            "missing sibling daemon {}; build with cargo build -p octoii-daemon --bin octoii-daemon before package-only tests",
            executable.display()
        );
        let mut launcher = self.command(executable);
        if let Some(lock) = std::env::var_os("OCTOII_SIPHON_LOCK") {
            launcher.env("OCTOII_SIPHON_LOCK", lock);
        }
        let mut child = launcher
            .arg("serve")
            .arg("--data-dir")
            .arg(&self.directory)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        #[cfg(target_os = "linux")]
        {
            let unlock = self
                .directory
                .join(octoii_protocol::release::LINUX_UNLOCK_SOCKET);
            timeout(WAIT, async {
                while UnixStream::connect(&unlock).await.is_err() {
                    assert!(
                        child.try_wait().unwrap().is_none(),
                        "daemon exited before unlock"
                    );
                    sleep(Duration::from_millis(15)).await;
                }
            })
            .await
            .unwrap();
            self.run_with_fixture_key(&["daemon", "unlock", "--unlock-key-stdin"])
                .await;
        }
        timeout(WAIT, async {
            loop {
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "daemon exited during startup"
                );
                if UnixStream::connect(self.directory.join(SOCKET_NAME))
                    .await
                    .is_ok()
                {
                    break;
                }
                sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .unwrap();
        child
    }

    async fn create_session(&self, title: &str) -> SessionId {
        self.run(&[
            "session",
            "create",
            "--workspace",
            self.workspace.to_str().unwrap(),
            "--title",
            title,
        ])
        .await
        .trim()
        .parse()
        .unwrap()
    }

    async fn observe_screen(&self, target: &str, marker: &[u8]) {
        let mut attach = self
            .cli()
            .args(["proc", "attach", target, "--observe"])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut output = attach.stdout.take().unwrap();
        timeout(WAIT, async {
            let mut bytes = Vec::new();
            let mut chunk = [0; 4096];
            loop {
                let len = output.read(&mut chunk).await.unwrap();
                assert_ne!(
                    len, 0,
                    "observer detached before receiving the initial screen"
                );
                bytes.extend_from_slice(&chunk[..len]);
                if bytes.windows(marker.len()).any(|sample| sample == marker) {
                    break;
                }
                assert!(bytes.len() < 128 * 1024);
            }
        })
        .await
        .unwrap();
        attach.kill().await.unwrap();
    }

    async fn screen_containing(&self, target: &str, text: &str) -> String {
        timeout(WAIT, async {
            loop {
                let screen = self.run(&["proc", "read", target]).await;
                if screen.contains(text) {
                    return screen;
                }
                sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .unwrap()
    }
}

#[tokio::test]
async fn settled_pty_snapshots_publish_the_original_visible_boundaries_and_reopen() {
    use PtySnapshotTrigger::{Blocked, Done, Error, Exit, Manual};

    let profile = Profile::initialize().await;
    let mut daemon = profile.daemon().await;
    let session = profile
        .create_session("Settled PTY snapshots")
        .await
        .to_string();
    let script = r#"
        test -z "${OCTOII_TOKEN:-}${OCTOII_SOCK:-}" || exit 19
        printf 'scrollback-only\n'
        i=0
        while [ "$i" -lt 32 ]; do printf 'history padding\n'; i=$((i+1)); done
        printf '\033[2J\033[Hidle\033]7501;working;private status\007\033]7501;idle\007'
        while [ ! -f publish ] && [ -d "$PWD" ]; do sleep 0.03; done
        printf '\033[2J\033[Hblocked-screen\033]7501;blocked;private status\007late'
        while [ ! -f finish ] && [ -d "$PWD" ]; do sleep 0.03; done
        printf '\033[2J\033[Hdone-screen\033]7501;done\007\033[2J\033[Herror-screen\033]7501;error\007\033[2J\033[Hdone-screen\033]7501;done\007\033[2J\033[Hexit-screen'
    "#;
    profile
        .run(&[
            "proc",
            "spawn",
            "--session",
            &session,
            "--kind",
            "agent",
            "--sync-snapshot",
            "--name",
            "settled",
            "--",
            "/bin/sh",
            "-c",
            script,
        ])
        .await;
    let target = "settled";
    profile.screen_containing(target, "idle").await;
    let record: ProcRecord =
        serde_json::from_str::<Vec<ProcRecord>>(&profile.run(&["proc", "list", "--json"]).await)
            .unwrap()
            .into_iter()
            .find(|record| record.name.as_deref() == Some(target))
            .unwrap();
    assert!(
        settled_snapshots(&profile, target)
            .await
            .snapshots
            .is_empty()
    );

    assert_eq!(
        profile
            .run(&["proc", "read", target, "--capture"])
            .await
            .trim(),
        "\"Published\""
    );
    assert_eq!(
        profile
            .run(&["proc", "read", target, "--capture"])
            .await
            .trim(),
        "\"Duplicate\""
    );
    let page = settled_snapshots(&profile, target).await;
    let (_, row) = &page.snapshots[0];
    assert_eq!(row.trigger, Manual);
    assert_eq!(row.target, record.instance());
    assert_eq!(row.visible_text, "idle");

    fs::write(profile.workspace.join("publish"), []).unwrap();
    profile
        .screen_containing(target, "blocked-screenlate")
        .await;
    let page = settled_snapshots(&profile, target).await;
    assert_eq!(page.snapshots[1].1.trigger, Blocked);
    assert_eq!(page.snapshots[1].1.visible_text, "blocked-screen");
    assert_eq!(
        profile
            .run(&["proc", "read", target, "--capture"])
            .await
            .trim(),
        "\"Published\""
    );

    fs::write(profile.workspace.join("finish"), []).unwrap();
    profile.run(&["proc", "wait", target]).await;
    let page = settled_snapshots(&profile, target).await;
    assert_eq!(
        page.snapshots
            .iter()
            .map(|(seq, row)| (*seq, row.trigger, row.visible_text.as_str()))
            .collect::<Vec<_>>(),
        [
            (1, Manual, "idle"),
            (2, Blocked, "blocked-screen"),
            (3, Manual, "blocked-screenlate"),
            (4, Done, "done-screen"),
            (5, Error, "error-screen"),
            (6, Exit, "exit-screen"),
        ],
    );
    assert!(
        page.snapshots
            .iter()
            .all(|(_, row)| row.target == record.instance())
    );
    assert!(!page.cold_gap);
    let tail: PtySnapshotPage = serde_json::from_str(
        &profile
            .run(&["proc", "read", target, "--snapshots", "--since", "5"])
            .await,
    )
    .unwrap();
    assert_eq!(tail.snapshots, page.snapshots[5..]);

    daemon.kill().await.unwrap();
    let mut daemon = profile.daemon().await;
    assert_eq!(settled_snapshots(&profile, target).await, page);
    assert_eq!(
        profile
            .run(&["proc", "read", target, "--capture"])
            .await
            .trim(),
        "\"Unavailable\""
    );
    daemon.kill().await.unwrap();
}

#[tokio::test]
async fn settled_pty_snapshots_fail_closed_without_opt_in_or_after_input() {
    let profile = Profile::initialize().await;
    let mut daemon = profile.daemon().await;
    let session = profile
        .create_session("Private PTY screens")
        .await
        .to_string();
    let dir = profile.directory.join("agents");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("asks-for-sync.md"),
        "---\ncommand: printf 'profile-only\\033]7501;done\\007'\nsync_snapshot: true\n---\n",
    )
    .unwrap();
    profile
        .run(&[
            "proc",
            "spawn",
            "--session",
            &session,
            "--kind",
            "agent",
            "--profile",
            "asks-for-sync",
            "--name",
            "profile-only",
        ])
        .await;
    profile.run(&["proc", "wait", "profile-only"]).await;
    assert!(
        settled_snapshots(&profile, "profile-only")
            .await
            .snapshots
            .is_empty()
    );

    profile
        .run(&[
            "proc",
            "spawn",
            "--session",
            &session,
            "--name",
            "plain-command",
            "--",
            "/bin/sh",
            "-c",
            "printf 'command-only\\033]7501;done\\007'",
        ])
        .await;
    profile.run(&["proc", "wait", "plain-command"]).await;
    assert!(
        settled_snapshots(&profile, "plain-command")
            .await
            .snapshots
            .is_empty()
    );

    profile.run(&[
        "proc", "spawn", "--session", &session, "--kind", "agent", "--sync-snapshot",
        "--name", "input-echo", "--", "/bin/sh", "-c",
        "printf 'ready\\n'; IFS= read -r secret; printf 'echo:%s\\033]7501;error\\007' \"$secret\"",
    ]).await;
    profile.screen_containing("input-echo", "ready").await;
    profile
        .run(&["proc", "send", "input-echo", "private-input"])
        .await;
    profile.run(&["proc", "wait", "input-echo"]).await;
    assert!(
        settled_snapshots(&profile, "input-echo")
            .await
            .snapshots
            .is_empty()
    );
    assert_eq!(
        profile
            .run(&["proc", "read", "input-echo", "--capture"])
            .await
            .trim(),
        "\"Unavailable\""
    );

    profile
        .run(&[
            "proc",
            "spawn",
            "--session",
            &session,
            "--kind",
            "agent",
            "--sync-snapshot",
            "--name",
            "hidden",
            "--",
            "/bin/sh",
            "-c",
            "printf '\\033[8mconcealed\\033[0m\\033]7501;error\\007'",
        ])
        .await;
    profile.run(&["proc", "wait", "hidden"]).await;
    assert!(
        settled_snapshots(&profile, "hidden")
            .await
            .snapshots
            .is_empty()
    );
    profile
        .run(&[
            "proc",
            "spawn",
            "--session",
            &session,
            "--kind",
            "agent",
            "--sync-snapshot",
            "--name",
            "echo-off",
            "--",
            "/bin/sh",
            "-c",
            "stty -echo; sleep 0.3; printf 'secret-mode\\033]7501;blocked\\007'; stty echo",
        ])
        .await;
    profile.run(&["proc", "wait", "echo-off"]).await;
    assert!(
        settled_snapshots(&profile, "echo-off")
            .await
            .snapshots
            .is_empty()
    );
    daemon.kill().await.unwrap();
}

async fn settled_snapshots(profile: &Profile, target: &str) -> PtySnapshotPage {
    serde_json::from_str(&profile.run(&["proc", "read", target, "--snapshots"]).await).unwrap()
}

#[tokio::test]
async fn proc_cli_and_real_daemon_reclaim_live_holder_after_sigkill() {
    let profile = Profile::initialize().await;
    let mut first = profile.daemon().await;
    let socket = profile.directory.join(SOCKET_NAME);
    let mut same_uid = UnixStream::connect(&socket).await.unwrap();
    write_frame(
        &mut same_uid,
        &RpcRequest::new(
            RpcCredential::Host([0; 32]),
            RpcCall::Syscall(Box::new(Syscall::SessionList)),
        ),
    )
    .await
    .unwrap();
    assert!(matches!(
        timeout(WAIT, read_frame(&mut same_uid))
            .await
            .unwrap()
            .unwrap(),
        RpcFrame::Reply(reply) if matches!(*reply, Err(RpcError::Unauthorized))
    ));

    let session = profile
        .run(&[
            "session",
            "create",
            "--workspace",
            profile.workspace.to_str().unwrap(),
            "--title",
            "Reclaim fixture",
        ])
        .await;
    let session = session.trim();
    let command = r#"
        test -z "${OCTOII_TOKEN:-}" || exit 14
        printf 'before PID=%s\n' "$$"
        i=0
        while [ ! -f resume ] && [ "$i" -lt 500 ]; do /bin/sleep 0.03; i=$((i+1)); done
        printf 'after PID=%s\n' "$$"
        touch emitted
        while [ ! -f finish ] && [ "$i" -lt 800 ]; do /bin/sleep 0.03; i=$((i+1)); done
    "#;
    profile
        .run(&[
            "proc",
            "spawn",
            "--session",
            session,
            "--kind",
            "command",
            "--name",
            "survivor",
            "--",
            "/bin/sh",
            "-c",
            command,
        ])
        .await;
    let original = profile.screen_containing("survivor", "before PID=").await;
    let pid = original
        .lines()
        .find_map(|line| line.strip_prefix("before PID="))
        .unwrap()
        .trim();
    assert!(!pid.is_empty() && pid.bytes().all(|byte| byte.is_ascii_digit()));
    first.kill().await.unwrap();
    let reader = ScopedReader::open_locked(&profile.directory, Path::new(CLI)).unwrap();
    let projections = reader.read_sessions(0, 0).await.unwrap();
    let session_id = session.parse::<SessionId>().unwrap();
    let snapshot = projections
        .iter()
        .find(|item| item.session.id == session_id)
        .unwrap();
    assert!(snapshot.procs.iter().any(|record| {
        record.session_id == session_id && record.name.as_deref() == Some("survivor")
    }));
    fs::write(profile.workspace.join("resume"), []).unwrap();
    timeout(WAIT, async {
        while !profile.workspace.join("emitted").exists() {
            sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();

    let mut second = profile.daemon().await;
    let restored = profile.screen_containing("survivor", "after PID=").await;
    assert!(restored.contains(&format!("before PID={pid}")));
    assert!(restored.contains(&format!("after PID={pid}")));
    profile
        .observe_screen("survivor", format!("after PID={pid}").as_bytes())
        .await;
    assert!(profile.run(&["proc", "list"]).await.contains("survivor"));
    assert_derived_process_cannot_create_executors(&profile, session).await;
    fs::write(profile.workspace.join("finish"), []).unwrap();
    profile.run(&["proc", "wait", "survivor"]).await;
    second.kill().await.unwrap();
}

async fn assert_derived_process_cannot_create_executors(profile: &Profile, session: &str) {
    let parent_script = r#"
        "$1" --data-dir "$3" proc spawn --session "$2" --kind agent --name depth-one -- /bin/sh -c '
            umask 077
            test -n "${OCTOII_TOKEN:-}" && test -n "${OCTOII_SOCK:-}" || exit 15
            printf %s "$OCTOII_TOKEN" > depth-one.credential.tmp
            /bin/mv depth-one.credential.tmp depth-one.credential
            i=0
            while [ ! -f finish ] && [ "$i" -lt 600 ]; do /bin/sleep 0.03; i=$((i+1)); done
        '
    "#;
    profile
        .run(&[
            "proc",
            "spawn",
            "--session",
            session,
            "--kind",
            "agent",
            "--grant-spawn",
            "--name",
            "root-agent",
            "--",
            "/bin/sh",
            "-c",
            parent_script,
            "fixture",
            CLI,
            session,
            profile.directory.to_str().unwrap(),
        ])
        .await;
    let credential = profile.workspace.join("depth-one.credential");
    timeout(WAIT, async {
        while !credential.is_file() {
            sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .expect("derived process did not start with its scoped credential");
    let token = ProcToken::parse_env(&fs::read_to_string(&credential).unwrap()).unwrap();
    fs::remove_file(credential).unwrap();
    let client = OctoiiClient::new(
        profile.directory.join(SOCKET_NAME),
        RpcCredential::Proc(token),
    );
    let target = ProcRef::local("depth-one");
    let SyscallReply::Process(record) = client
        .call_syscall(Syscall::Get {
            target: target.clone(),
        })
        .await
        .unwrap()
    else {
        panic!("missing derived process record")
    };
    assert_eq!(record.depth(), 1);
    let mut stale = record.instance();
    stale.instance_gen += 1;
    for request in [
        Syscall::PublishPtySnapshot {
            target: record.instance(),
        },
        Syscall::PtySnapshots {
            target: stale,
            after: None,
        },
    ] {
        assert!(matches!(
            client.call_syscall(request).await,
            Err(RpcClientError::Remote(error))
                if matches!(*error, RpcError::Gate(GateError::Unauthorized))
        ));
    }
    let session = session.parse::<SessionId>().unwrap();
    let SyscallReply::Session(record) = client
        .call_syscall(Syscall::SessionRead { session })
        .await
        .unwrap()
    else {
        panic!("missing scoped session record")
    };
    let workspace = record.workspace;
    let workspace_arg = workspace.to_string();
    let cross = profile
        .run(&[
            "session",
            "create",
            "--workspace",
            &workspace_arg,
            "--title",
            "Separate session",
        ])
        .await;
    let cross = cross.trim().parse::<SessionId>().unwrap();
    let spec = SpawnRequest {
        program: "/usr/bin/true".into(),
        ..SpawnRequest::default()
    };
    for request in [
        Syscall::Spawn {
            session,
            spec: spec.clone(),
        },
        Syscall::Spawn {
            session: cross,
            spec: spec.clone(),
        },
        Syscall::SessionCreate {
            workspace,
            title: "forbidden".into(),
        },
        Syscall::SessionFork {
            session,
            title: "forbidden".into(),
            spec: spec.clone(),
        },
        Syscall::SessionHandoff {
            target,
            spec: spec.clone(),
        },
        Syscall::Schedule {
            request: ScheduleRequest::Create {
                schedule: ScheduleSpec {
                    session: cross,
                    host: None,
                    title: "Forbidden".into(),
                    trigger: Trigger::Once {
                        at_ms: u64::MAX - 1,
                    },
                    target: ScheduleTarget::Spawn {
                        spec: Box::new(spec),
                    },
                    policy: Default::default(),
                },
            },
        },
    ] {
        let Err(RpcClientError::Remote(error)) = client.call_syscall(request).await else {
            panic!("derived process reached an executor creation path")
        };
        assert!(
            matches!(*error, RpcError::Gate(GateError::DelegationDepth)),
            "unexpected rejection: {error}"
        );
    }
}

#[tokio::test]
async fn direct_terminal_control_binds_session_proc_generation_and_attachment() {
    use octoii_core::{ProcTarget, SendReceipt, TerminalFrame, TerminalKey, TerminalRole};

    let (profile, client) = Profile::initialize_host().await;
    let mut daemon = profile.daemon().await;
    let session = profile
        .host_session(&client, "Direct terminal control")
        .await;
    let SyscallReply::Spawned(proc) = client
        .call_syscall(Syscall::Spawn {
            session,
            spec: SpawnRequest {
                program: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    r#"printf 'ready\n'; IFS= read -r line; printf 'received %s\n' "$line"; IFS= read -r _"#.into(),
                ],
                ..SpawnRequest::default()
            },
        })
        .await
        .unwrap() else { panic!("expected a live Proc"); };
    let target = proc.instance();
    let exact = ProcTarget::Exact(target);
    let stale = ProcTarget::Exact(octoii_core::ProcInstance {
        instance_gen: target.instance_gen + 1,
        ..target
    });
    assert!(matches!(
        client.observe_terminal(stale, TerminalRole::Observer).await,
        Err(RpcClientError::Remote(error)) if matches!(*error, RpcError::Gate(GateError::StaleInstance))
    ));
    let anonymous = OctoiiClient::new(
        profile.directory.join(SOCKET_NAME),
        RpcCredential::Host([0; 32]),
    );
    assert!(matches!(
        anonymous.observe_terminal(exact.clone(), TerminalRole::Controller).await,
        Err(RpcClientError::Remote(error)) if matches!(*error, RpcError::Unauthorized)
    ));

    let mut observer = client
        .observe_terminal(exact.clone(), TerminalRole::Observer)
        .await
        .unwrap();
    assert_eq!(observer.attachment.target, target);
    assert_eq!(observer.attachment.session, session);
    assert!(observer.attachment.owner_epoch.is_none());
    assert!(observer.set_owner().await.is_err());

    let controller = client
        .observe_terminal(
            ProcTarget::Ref(ProcRef::local(proc.id.to_string())),
            TerminalRole::Controller,
        )
        .await
        .unwrap();
    let old = controller.attachment.clone();
    assert_eq!((old.target, old.session), (target, session));
    let old_epoch = old.owner_epoch.expect("first controller owns input");
    let concurrent = client
        .observe_terminal(exact.clone(), TerminalRole::Controller)
        .await
        .unwrap();
    assert!(concurrent.attachment.owner_epoch.is_none());
    drop(concurrent);
    let bytes = || vec![TerminalKey::Bytes(b"forged".to_vec())];
    for forged in [
        octoii_core::TerminalAttachment {
            session: SessionId([77; 16]),
            ..old.clone()
        },
        octoii_core::TerminalAttachment {
            attachment_gen: old.attachment_gen + 1,
            ..old.clone()
        },
        octoii_core::TerminalAttachment {
            owner_epoch: Some(old_epoch + 1),
            ..old.clone()
        },
    ] {
        assert!(client.terminal_keys(&forged, bytes()).await.is_err());
    }
    assert_eq!(
        controller
            .send_keys(vec![TerminalKey::Bytes(b"hello".to_vec())])
            .await
            .unwrap(),
        SendReceipt::Written
    );
    timeout(WAIT, async {
        let mut output = Vec::new();
        while !output.windows(5).any(|part| part == b"hello") {
            if let TerminalFrame::Data { bytes, .. } = observer
                .next_frame()
                .await
                .unwrap()
                .expect("observer remains connected")
            {
                output.extend_from_slice(&bytes);
            }
        }
    })
    .await
    .unwrap();
    drop(controller);

    let controller = timeout(WAIT, async {
        loop {
            let candidate = client
                .observe_terminal(exact.clone(), TerminalRole::Controller)
                .await
                .unwrap();
            if candidate.attachment.owner_epoch.is_some() {
                break candidate;
            }
            drop(candidate);
            sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    assert_ne!(controller.attachment.owner_epoch, old.owner_epoch);
    assert!(client.terminal_keys(&old, bytes()).await.is_err());
    assert_eq!(
        controller
            .send_keys(vec![TerminalKey::Enter])
            .await
            .unwrap(),
        SendReceipt::Written
    );
    timeout(WAIT, async {
        loop {
            let SyscallReply::Terminal(read) = client
                .call_syscall(Syscall::Read {
                    target: ProcRef::local(proc.id.to_string()),
                    since: None,
                    history_lines: 32,
                })
                .await
                .unwrap()
            else {
                panic!("expected Terminal read")
            };
            if read.screen.visible_text.contains("received hello") {
                assert!(!read.screen.visible_text.contains("forged"));
                break;
            }
            sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        client
            .terminal_history(SessionId([77; 16]), target, u64::MAX, 8)
            .await
            .is_err()
    );
    assert!(
        client
            .terminal_history(session, target, u64::MAX, 8)
            .await
            .is_ok()
    );
    let before_restart = controller.attachment.clone();
    daemon.kill().await.unwrap();
    drop((observer, controller));
    let _replacement = profile.daemon().await;
    let recovered = client
        .observe_terminal(exact, TerminalRole::Controller)
        .await
        .unwrap();
    assert_eq!(
        (recovered.attachment.target, recovered.attachment.session),
        (target, session)
    );
    assert_ne!(
        recovered.attachment.attachment_id,
        before_restart.attachment_id
    );
    assert!(
        client
            .call_syscall(Syscall::Detach {
                target,
                session,
                attachment_id: before_restart.attachment_id,
                attachment_gen: before_restart.attachment_gen,
            })
            .await
            .is_err()
    );
    assert_eq!(
        recovered.send_keys(vec![TerminalKey::Enter]).await.unwrap(),
        SendReceipt::Written
    );
}

#[tokio::test]
async fn terminal_activity_is_metadata_only_and_recovers_standard_osc_without_replaying_notices() {
    use octoii_client::client::TerminalActivityFeed;
    use octoii_core::{
        ProcId, TerminalActivity, TerminalActivityFrame, TerminalNotice, TerminalProgramState,
        TerminalProgress, TerminalProgressState, TerminalShellBoundary,
    };

    async fn next(feed: &mut TerminalActivityFeed) -> TerminalActivityFrame {
        feed.next_frame()
            .await
            .unwrap()
            .expect("active terminal activity feed")
    }

    async fn until(
        feed: &mut TerminalActivityFeed,
        proc: ProcId,
        mut condition: impl FnMut(&TerminalActivity) -> bool,
        mut notice: impl FnMut(TerminalNotice),
    ) -> TerminalActivity {
        timeout(WAIT, async {
            loop {
                match next(feed).await {
                    TerminalActivityFrame::Snapshot(items) => {
                        if let Some(item) = items
                            .into_iter()
                            .find(|item| item.target.proc_id == proc && condition(item))
                        {
                            return item;
                        }
                    }
                    TerminalActivityFrame::Updated(item)
                        if item.target.proc_id == proc && condition(&item) =>
                    {
                        return item;
                    }
                    TerminalActivityFrame::Notification(item) if item.target.proc_id == proc => {
                        notice(item)
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("terminal activity condition")
    }

    let (profile, client) = Profile::initialize_host().await;
    let mut daemon = profile.daemon().await;
    let session = profile
        .host_session(&client, "Standard terminal activity")
        .await;
    let SyscallReply::Spawned(record) = client
        .call_syscall(Syscall::Spawn {
            session,
            spec: SpawnRequest {
                name: Some("activity-probe".into()),
                program: "/bin/sh".into(),
                args: vec!["-c".into(), r#"
                wait_for() { while [ ! -f "$1" ]; do sleep 0.02; done; }
                printf '\033]9;4;1;42\007ready\n'
                wait_for .activity-busy
                printf '\033]133;A\007\033]133;B\007\033]133;C\007'
                printf '\033]7501;blocked;Explicit program state\007\033]9;4;4;61\007'
                printf '\033]9;First notification\007\033]777;notify;Build;Job \342\200\256finished\007'
                wait_for .activity-progress-error
                printf '\033]9;4;2;99\007'
                wait_for .activity-indeterminate
                printf '\033]9;4;3\007'
                wait_for .activity-done
                printf '\033]7501;clear\007\033]9;4;0\007\033]133;D;0\007'
                wait_for .activity-error
                printf '\033]133;C\007\033]133;D;7\007'
                wait_for .activity-stop
            "#.into()],
                ..SpawnRequest::default()
            },
        })
        .await
        .unwrap() else { panic!("expected a live Proc"); };
    let proc = record.id;
    let invalid = OctoiiClient::new(
        profile.directory.join(SOCKET_NAME),
        RpcCredential::Host([0; 32]),
    );
    assert!(matches!(
        invalid.observe_terminal_activity().await,
        Err(RpcClientError::Remote(error)) if matches!(*error, RpcError::Unauthorized)
    ));
    let mut feed = client.observe_terminal_activity().await.unwrap();
    let normal = Some(TerminalProgress {
        state: TerminalProgressState::Normal,
        percent: Some(42),
    });
    let first = until(
        &mut feed,
        proc,
        |activity| activity.metadata.progress == normal,
        |_| panic!("unexpected notice"),
    )
    .await;
    assert_eq!(first.session, session);
    assert!(first.metadata.status.is_none());

    fs::write(profile.workspace.join(".activity-busy"), []).unwrap();
    let paused = Some(TerminalProgress {
        state: TerminalProgressState::Paused,
        percent: Some(61),
    });
    let mut notices = Vec::new();
    let active = until(
        &mut feed,
        proc,
        |activity| {
            activity.metadata.progress == paused
                && activity.boundary == Some(TerminalShellBoundary::CommandExecuted)
                && activity
                    .metadata
                    .status
                    .as_ref()
                    .is_some_and(|status| status.state == TerminalProgramState::Blocked)
        },
        |notice| notices.push(notice),
    )
    .await;
    assert_eq!(active.target, first.target);
    assert_eq!(
        active.metadata.status.unwrap().summary,
        "Explicit program state"
    );
    timeout(WAIT, async {
        while notices.len() < 2 {
            if let TerminalActivityFrame::Notification(notice) = next(&mut feed).await {
                notices.push(notice);
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(
        notices
            .iter()
            .map(|notice| (notice.title.as_deref(), notice.body.as_str()))
            .collect::<Vec<_>>(),
        [
            (None, "First notification"),
            (Some("Build"), "Job finished")
        ]
    );
    assert!(
        notices
            .iter()
            .all(|notice| notice.target == first.target && notice.session == session)
    );

    // A new feed restores the level without replaying notifications.
    drop(feed);
    let mut feed = client.observe_terminal_activity().await.unwrap();
    until(
        &mut feed,
        proc,
        |activity| {
            activity.metadata.progress == paused
                && activity.boundary == Some(TerminalShellBoundary::CommandExecuted)
        },
        |_| panic!("replayed notice on reconnect"),
    )
    .await;

    // The holder and application are still live after a daemon reclaim.
    drop(feed);
    daemon.kill().await.unwrap();
    let _replacement = profile.daemon().await;
    let mut feed = client.observe_terminal_activity().await.unwrap();
    let restored = until(
        &mut feed,
        proc,
        |activity| activity.metadata.progress == paused,
        |_| panic!("replayed notice on daemon reclaim"),
    )
    .await;
    assert_eq!(restored.target, first.target);
    assert!(restored.boundary.is_none(), "reclaim replayed a shell edge");

    for (marker, state, percent) in [
        (
            ".activity-progress-error",
            TerminalProgressState::Error,
            Some(99),
        ),
        (
            ".activity-indeterminate",
            TerminalProgressState::Indeterminate,
            None,
        ),
    ] {
        fs::write(profile.workspace.join(marker), []).unwrap();
        let update = until(
            &mut feed,
            proc,
            |activity| activity.metadata.progress == Some(TerminalProgress { state, percent }),
            |_| panic!("replayed notice after reclaim"),
        )
        .await;
        assert_eq!(update.target, first.target);
    }
    fs::write(profile.workspace.join(".activity-done"), []).unwrap();
    until(
        &mut feed,
        proc,
        |activity| {
            activity.metadata.progress.is_none()
                && activity.metadata.status.is_none()
                && activity.boundary
                    == Some(TerminalShellBoundary::CommandFinished { exit_code: Some(0) })
        },
        |_| panic!("replayed notice after reclaim"),
    )
    .await;
    fs::write(profile.workspace.join(".activity-error"), []).unwrap();
    until(
        &mut feed,
        proc,
        |activity| {
            activity.boundary == Some(TerminalShellBoundary::CommandFinished { exit_code: Some(7) })
        },
        |_| panic!("unexpected notice"),
    )
    .await;
    fs::write(profile.workspace.join(".activity-stop"), []).unwrap();
    timeout(WAIT, async {
        loop {
            if next(&mut feed).await == TerminalActivityFrame::Removed(first.target) {
                break;
            }
        }
    })
    .await
    .expect("exited terminal activity removed");
}

#[tokio::test]
async fn proc_pipeline_waits_for_any_and_all_and_reads_terminal_metadata() {
    use octoii_core::{ProcState, ProcWait, PtyRead};
    use tokio::io::AsyncWriteExt;

    let profile = Profile::initialize().await;
    let mut daemon = profile.daemon().await;
    let session = profile.create_session("pipeline").await.to_string();
    for (name, command) in [
        (
            "first",
            "printf 'ready\n'; IFS= read -r line; printf 'received=%s\n' \"$line\"",
        ),
        (
            "second",
            "while [ ! -f finish ]; do /bin/sleep 0.05; done; exit 7",
        ),
    ] {
        profile
            .run(&[
                "proc",
                "spawn",
                "--session",
                &session,
                "--name",
                name,
                "--",
                "/bin/sh",
                "-c",
                command,
            ])
            .await;
    }
    profile.screen_containing("first", "ready").await;

    let mut sender = profile
        .cli()
        .args(["proc", "send", "first", "--stdin", "--wait", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    sender
        .stdin
        .take()
        .unwrap()
        .write_all(b"exact pipeline input")
        .await
        .unwrap();
    let output = timeout(WAIT, sender.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!output.stdout.contains(&27));
    let settled: ProcWait = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        settled.processes[0].state,
        ProcState::Exited { code: Some(0) }
    );
    let output = profile
        .run(&["proc", "read", "first", "--since", "0", "--json"])
        .await;
    let read: PtyRead = serde_json::from_str(&output).unwrap();
    assert!(
        read.screen
            .visible_text
            .contains("received=exact pipeline input")
    );

    let output = profile
        .run(&[
            "proc",
            "wait",
            "second",
            "first",
            "--any",
            "--timeout",
            "500",
            "--json",
        ])
        .await;
    let any: ProcWait = serde_json::from_str(&output).unwrap();
    assert_eq!(any.processes.len(), 1);
    assert_eq!(any.processes[0].name.as_deref(), Some("first"));

    let mut all = profile
        .cli()
        .args([
            "proc",
            "wait",
            "first",
            "second",
            "--all",
            "--timeout",
            "5000",
            "--json",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    assert!(all.try_wait().unwrap().is_none());
    fs::write(profile.workspace.join("finish"), []).unwrap();
    let output = timeout(WAIT, all.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let all: ProcWait = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(all.processes[1].state, ProcState::Exited { code: Some(7) });
    daemon.kill().await.unwrap();
}

#[tokio::test]
async fn codemode_uses_typed_proc_tools_without_native_input_authority() {
    let profile = Profile::initialize().await;
    let mut daemon = profile.daemon().await;
    let session = profile.create_session("codemode").await.to_string();
    profile.run(&[
        "proc", "spawn", "--session", &session, "--kind", "agent", "--name", "orchestrator",
        "--grant-spawn", "--grant-send", "--grant-stop",
        "--", "/bin/sh", "-c",
        "echo native-orchestrator; umask 077; printf %s \"$OCTOII_TOKEN\" > gateway.tmp; /bin/mv gateway.tmp gateway; while :; do /bin/sleep 1; done",
    ]).await;
    let token_file = profile.workspace.join("gateway");
    let token = timeout(WAIT, async {
        loop {
            if let Ok(token) = fs::read_to_string(&token_file) {
                break token;
            }
            sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    fs::remove_file(token_file).unwrap();

    profile
        .run(&[
            "proc",
            "spawn",
            "--session",
            &session,
            "--name",
            "worker",
            "--",
            "/bin/sh",
            "-c",
            "echo native-terminal; /bin/sleep 30",
        ])
        .await;
    let script = r#"
        const target = {Ref:{handle:"worker"}};
        const result = await tools.proc.read({target:{Ref:{handle:"orchestrator"}}, tail_lines: 10});
        const rejected = [];
        const attempts = [
            () => tools.proc.send({target, body:"must not reach the PTY"}),
            () => tools.proc.send({target:"worker", text:"must not reach the PTY"}),
            () => tools.proc.spawn({spec:{program:"/bin/sh"}}),
            () => tools.proc.stop({target}),
        ];
        for (const attempt of attempts) {
            try { await attempt(); rejected.push(false); }
            catch (error) { rejected.push(error.message); }
        }
        return {result, rejected};
    "#;
    let output = timeout(
        WAIT,
        profile
            .cli()
            .env("OCTOII_SOCK", profile.directory.join(SOCKET_NAME))
            .env("OCTOII_TOKEN", &token)
            .args(["exec", script])
            .output(),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let packet: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(packet["value"]["result"]["process"]["name"], "orchestrator");
    let errors = packet["value"]["rejected"].as_array().unwrap();
    assert!(
        errors[0]
            .as_str()
            .unwrap()
            .contains("durable input requires a local structured Proc"),
        "{packet}"
    );
    assert_eq!(
        errors[1],
        octoii_core::GateError::InvalidRequest("invalid tool arguments".into()).to_string()
    );
    assert_eq!(errors[2], errors[1]);
    assert_eq!(errors[3], octoii_core::GateError::Unauthorized.to_string());
    let native = profile.run(&["proc", "read", "worker"]).await;
    assert!(native.contains("native-terminal"));
    profile.run(&["proc", "stop", "worker"]).await;
    let oversized = profile
        .cli()
        .env("OCTOII_SOCK", profile.directory.join(SOCKET_NAME))
        .env("OCTOII_TOKEN", &token)
        .args(["exec", "return 'spill'.repeat(12000)"])
        .output()
        .await
        .unwrap();
    assert!(
        oversized.status.success(),
        "{}",
        String::from_utf8_lossy(&oversized.stderr)
    );
    assert!(oversized.stdout.len() < 4096);
    let reply: serde_json::Value = serde_json::from_slice(&oversized.stdout).unwrap();
    let pointer: octoii_core::ArtifactPointer =
        serde_json::from_value(reply["value"]["artifact"]["content"].clone()).unwrap();
    let address = format!("artifact:{}", hex::encode(pointer.digest));
    let fetched = profile.run(&["proc", "read", &address]).await;
    assert_eq!(fetched.len(), pointer.size as usize);
    let output: serde_json::Value = serde_json::from_str(&fetched).unwrap();
    assert_eq!(output["value"], "spill".repeat(12000));
    profile
        .run(&["proc", "stop", "orchestrator", "--cascade"])
        .await;
    daemon.kill().await.unwrap();
}

#[tokio::test]
async fn proc_worktree_uses_a_detached_checkout_and_reclaims_it_after_exit() {
    let profile = Profile::initialize().await;
    fs::write(
        profile.workspace.join("tracked.txt"),
        "owned checkout fixture\n",
    )
    .unwrap();
    for args in [
        vec!["init", "--quiet"],
        vec!["add", "--", "tracked.txt"],
        vec![
            "-c",
            "user.name=Octoii Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--quiet",
            "-m",
            "fixture",
        ],
    ] {
        let output = profile
            .command("/usr/bin/git")
            .current_dir(&profile.workspace)
            .args(args)
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let mut daemon = profile.daemon().await;
    let session = profile.create_session("worktree").await.to_string();
    let release = profile.workspace.join("release-checkout");
    let output = profile
        .run(&[
            "proc",
            "spawn",
            "--session",
            &session,
            "--name",
            "isolated",
            "--isolation",
            "worktree",
            "--base-ref",
            "HEAD",
            "--json",
            "--",
            "/bin/sh",
            "-c",
            "cat tracked.txt; while [ ! -f \"$1\" ]; do /bin/sleep 0.05; done",
            "fixture",
            release.to_str().unwrap(),
        ])
        .await;
    let record: ProcRecord = serde_json::from_str(&output).unwrap();
    let checkout = Path::new(&record.cwd_hint);
    assert!(
        checkout.starts_with(
            profile
                .directory
                .canonicalize()
                .unwrap()
                .join("proc.v1/worktrees")
        )
    );
    assert_ne!(checkout, profile.workspace.canonicalize().unwrap());
    profile
        .screen_containing("isolated", "owned checkout fixture")
        .await;
    assert_eq!(
        fs::read_to_string(checkout.join("tracked.txt")).unwrap(),
        "owned checkout fixture\n"
    );
    fs::write(release, []).unwrap();
    profile
        .run(&["proc", "wait", "isolated", "--timeout", "5000"])
        .await;
    timeout(WAIT, async {
        while checkout.exists() {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("the daemon did not reap the stopped worktree");
    assert!(profile.workspace.join("tracked.txt").is_file());
    daemon.kill().await.unwrap();
}
