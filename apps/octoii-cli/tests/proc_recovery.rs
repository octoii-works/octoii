#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::fs;
use std::os::unix::fs::DirBuilderExt;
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
    octoii_protocol::rpc::{
        RpcCall, RpcCredential, RpcError, RpcFrame, RpcReply, RpcRequest, SOCKET_NAME,
    },
    octoii_protocol::{release::DAEMON_EXECUTABLE, window::TerminalTarget},
    octoii_wire::framing::{read_frame, write_frame},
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
async fn memory_and_schedule_commands_use_the_resident_store() {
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
    profile
        .run(&[
            "memory",
            "set",
            "build",
            "--scope",
            "global",
            "--title",
            "Build tips",
            "--body",
            "Use the locked build.",
        ])
        .await;
    let body = profile.run(&["memory", "get", "build"]).await;
    assert_eq!(body.trim(), "Use the locked build.");

    let spec = ScheduleSpec {
        session,
        title: "Review next build".into(),
        host: None,
        trigger: Trigger::Interval { every_ms: 60_000 },
        target: ScheduleTarget::Notify {
            title: "Build".into(),
            body: body.trim().into(),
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
    daemon.kill().await.unwrap();
}

#[tokio::test]
async fn config_check_requires_the_resident_operator() {
    let profile = Profile::initialize().await;
    let scripts = profile.directory.join("scripts");
    fs::DirBuilder::new().mode(0o700).create(&scripts).unwrap();
    fs::write(
        scripts.join("init.ts"),
        "await octoii.config.shortcut({chord: 'mod+alt+n', action: 'chrome.show_navigation'});",
    )
    .unwrap();
    let _daemon = profile.daemon().await;

    let result = profile.run(&["config", "check", "--json"]).await;
    let checked: serde_json::Value = serde_json::from_str(&result).unwrap();
    assert_eq!(checked["shortcuts"], 1);
    assert_eq!(checked["pickers"], 0);
    assert_eq!(checked["schedules"], 0);
    let mut digest = [0; 32];
    hex::decode_to_slice(checked["digest"].as_str().unwrap(), &mut digest).unwrap();
    let declarations = scripts.join("octoii.d.ts");
    assert_eq!(
        fs::read_to_string(&declarations).unwrap(),
        octoii_protocol::config::declarations(),
    );
    let retired = profile
        .cli()
        .args(["config", "approved"])
        .output()
        .await
        .unwrap();
    assert!(!retired.status.success());

    fs::remove_file(&declarations).unwrap();
    let unauthenticated = profile
        .cli()
        .args(["config", "check", "--json"])
        .env("OCTOII_SOCK", profile.directory.join(SOCKET_NAME))
        .env("OCTOII_TOKEN", "31".repeat(32))
        .output()
        .await
        .unwrap();
    assert!(!unauthenticated.status.success());
    assert!(String::from_utf8_lossy(&unauthenticated.stderr).contains("authentication failed"));
    assert!(!declarations.exists());
}

struct Profile {
    home: TempDir,
    directory: PathBuf,
    workspace: PathBuf,
}

impl Profile {
    async fn initialize() -> Self {
        let home = tempfile::Builder::new()
            .prefix("octp-")
            .tempdir_in("/tmp")
            .unwrap();
        let directory = home.path().join("profile");
        let workspace = home.path().join("workspace with spaces");
        fs::create_dir(&workspace).unwrap();
        let profile = Self {
            home,
            directory,
            workspace,
        };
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

    async fn spawn_echo(&self, session: SessionId, alias: &str) -> String {
        let session = session.to_string();
        self.run(&[
            "proc",
            "spawn",
            "--session",
            &session,
            "--name",
            alias,
            "--",
            "/bin/sh",
            "-c",
            "printf 'ready\n'; IFS= read -r line; printf 'received %s\n' \"$line\"",
        ])
        .await
        .trim()
        .to_owned()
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
            RpcCall::Syscall(Syscall::SessionList),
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
    let snapshot = reader.window_overview(0).await.unwrap();
    let session_id = session.parse::<SessionId>().unwrap();
    assert!(
        snapshot
            .sessions
            .iter()
            .any(|record| record.id == session_id)
    );
    assert!(snapshot.processes.iter().any(|record| {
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
async fn ui_ticket_requires_a_running_daemon() {
    let profile = Profile::initialize().await;
    let output = profile.cli().args(["ui", "ticket"]).output().await.unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(!profile.directory.join(SOCKET_NAME).exists());
}

#[tokio::test]
async fn display_follow_preserves_draft_target_and_enforces_capture_scope() {
    use octoii_core::BlockKind;
    use octoii_protocol::window::{
        AnchoredDraft, BlockPlacement, BlockTarget, CiteRange, WindowAction, WindowCommand,
        WindowCredential, WindowError, WindowMode, WindowReply, WindowResponse, WindowResult,
        WindowStatus,
    };
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    let profile = Profile::initialize().await;
    let _daemon = profile.daemon().await;
    let a = profile.create_session("First Session").await;
    let b = profile.create_session("Second Session").await;
    let first = profile.spawn_echo(a, "first-pane").await;
    let second = profile.spawn_echo(b, "second-pane").await;
    profile.screen_containing("first-pane", "ready").await;
    profile.screen_containing("second-pane", "ready").await;
    let ticket = profile.cli().args(["ui", "ticket"]).output().await.unwrap();
    assert!(ticket.status.success());
    let ticket = WindowCredential::new(
        ticket
            .stdout
            .try_into()
            .expect("private display bootstrap length"),
    );
    let (mut display, draft_credential) = OctoiiClient::window(&profile.directory, &ticket)
        .attach_window()
        .await
        .unwrap();
    let visible = Arc::new(Mutex::new(None));
    let focus = Arc::new(Mutex::new(None));
    let status_requests = Arc::new(AtomicUsize::new(0));
    let native = tokio::spawn({
        let visible = Arc::clone(&visible);
        let focus = Arc::clone(&focus);
        let status_requests = Arc::clone(&status_requests);
        async move {
            let mut status = WindowStatus {
                mode: WindowMode::Standard,
                follow: false,
                pane: None,
                panes: Vec::new(),
            };
            while let Ok(request) = display.next_request().await {
                let reply = match request.command {
                    WindowCommand::Status => {
                        status_requests.fetch_add(1, Ordering::Relaxed);
                        WindowReply::Status(Box::new(status.clone()))
                    }
                    WindowCommand::Open {
                        block,
                        focus: activate,
                        ..
                    } => {
                        *focus.lock().unwrap() = Some(activate);
                        status.mode = WindowMode::Focus;
                        status.panes = vec![block.pane.clone()];
                        status.pane = Some(block.pane.clone());
                        *visible.lock().unwrap() = Some(block);
                        WindowReply::Ack
                    }
                    WindowCommand::FocusFollow { enabled, .. } => {
                        status.follow = enabled;
                        WindowReply::Ack
                    }
                    WindowCommand::FollowBlock(artifact) => {
                        status.panes = vec![artifact.pane.clone()];
                        status.pane = Some(artifact.pane.clone());
                        *visible.lock().unwrap() = Some(artifact);
                        WindowReply::Ack
                    }
                    WindowCommand::Capture { panes } => WindowReply::Capture {
                        panes,
                        width: 1,
                        height: 1,
                        png: fixture_png(),
                    },
                    other => panic!("unexpected display command {other:?}"),
                };
                display
                    .respond(WindowResponse {
                        id: request.id,
                        result: Ok(reply),
                    })
                    .await
                    .unwrap();
            }
        }
    });

    let a_arg = a.to_string();
    let agent_script = r#"
        umask 077
        printf %s "$OCTOII_TOKEN" > stage.credential.tmp
        /bin/mv stage.credential.tmp stage.credential
        i=0
        while [ ! -f finish ] && [ "$i" -lt 750 ]; do /bin/sleep 0.03; i=$((i+1)); done
    "#;
    profile
        .run(&[
            "proc",
            "spawn",
            "--session",
            &a_arg,
            "--kind",
            "agent",
            "--name",
            "display-agent",
            "--",
            "/bin/sh",
            "-c",
            agent_script,
        ])
        .await;
    let agent_key = profile.workspace.join("stage.credential");
    wait_file(&agent_key).await;
    let credential = RpcCredential::Proc(
        ProcToken::parse_env(&fs::read_to_string(&agent_key).unwrap()).unwrap(),
    );
    fs::remove_file(agent_key).unwrap();
    OctoiiClient::new(profile.directory.join(SOCKET_NAME), credential.clone())
        .window_action(WindowAction::Open {
            session: a,
            target: BlockTarget::Artifact(first),
            focus: Some(true),
            place: BlockPlacement::Replace,
        })
        .await
        .unwrap();
    assert_eq!(*focus.lock().unwrap(), Some(false));
    let artifact = visible.lock().unwrap().clone().unwrap();
    let range = CiteRange {
        start: 0,
        end: artifact.text.as_deref().unwrap().find('\n').unwrap() as u32,
    };
    let draft = AnchoredDraft::cite(&artifact, range).unwrap();

    profile
        .run(&["ui", "action", "chrome.follow", "true"])
        .await;
    let requests_before_attach = status_requests.load(Ordering::Relaxed);
    let controller = profile
        .cli()
        .args(["proc", "attach", "second-pane", "--json"])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    timeout(WAIT, async {
        while !visible
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|block| block.pane.kind == BlockKind::Terminal(second.parse().unwrap()))
        {
            sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        status_requests.load(Ordering::Relaxed),
        requests_before_attach
    );
    let pane = visible.lock().unwrap().as_ref().unwrap().pane.clone();
    let observer = OctoiiClient::window(&profile.directory, &draft_credential)
        .observe_terminal(TerminalTarget::Pane(pane.clone()))
        .await
        .unwrap();
    assert_eq!(observer.attachment.target, pane.owner);
    assert!(observer.attachment.owner_epoch.is_none());
    drop(observer);
    assert!(
        profile
            .run(&["proc", "read", "second-pane"])
            .await
            .contains("ready")
    );
    let WindowResult::Panes(panes) =
        OctoiiClient::new(profile.directory.join(SOCKET_NAME), credential.clone())
            .window_action(WindowAction::List)
            .await
            .unwrap()
    else {
        panic!("expected scoped pane list")
    };
    assert!(panes.is_empty());
    assert!(
        OctoiiClient::new(profile.directory.join(SOCKET_NAME), credential)
            .window_action(WindowAction::Shot {
                path: None,
                include_terminal: false
            })
            .await
            .is_err()
    );
    let mut forged = serde_json::to_value(&draft).unwrap();
    let byte = forged["pane"]["source_cursor"]["head_hash"][0]
        .as_u64()
        .unwrap();
    forged["pane"]["source_cursor"]["head_hash"][0] = serde_json::json!(byte ^ 1);
    let forged = serde_json::from_value(forged).unwrap();
    assert!(
        OctoiiClient::window(&profile.directory, &draft_credential)
            .send_draft(forged)
            .await
            .is_err()
    );
    OctoiiClient::window(&profile.directory, &draft_credential)
        .send_draft(draft.clone())
        .await
        .unwrap();
    profile
        .screen_containing("first-pane", &format!("received {}", draft.excerpt))
        .await;
    assert!(
        !profile
            .run(&["proc", "read", "second-pane"])
            .await
            .contains("received")
    );
    profile.run(&["proc", "wait", "first-pane"]).await;
    assert!(
        matches!(OctoiiClient::window(&profile.directory, &draft_credential).send_draft( draft).await,
        Err(octoii_client::client::RpcClientError::Remote(error)) if matches!(*error, RpcError::Window(WindowError::DraftTargetUnavailable)))
    );

    let denied = profile
        .cli()
        .args(["ui", "shot", "terminal.png"])
        .output()
        .await
        .unwrap();
    assert!(!denied.status.success());
    profile
        .run(&[
            "ui",
            "open",
            "artifact",
            "--session",
            &b.to_string(),
            "--target",
            &second,
        ])
        .await;
    let shot = profile.run(&["ui", "shot", "stage.png"]).await;
    let WindowResult::Shot(shot) = serde_json::from_str::<WindowResult>(&shot).unwrap() else {
        panic!("expected PNG receipt")
    };
    assert_eq!(fs::read(shot.path).unwrap(), fixture_png());
    let escaping = profile
        .cli()
        .args(["ui", "shot", "../escaped.png"])
        .output()
        .await
        .unwrap();
    assert!(!escaping.status.success());
    let err: serde_json::Value = serde_json::from_slice(&escaping.stderr).unwrap();
    assert_eq!(err["detail"], "UnauthorizedPath");
    assert!(!profile.directory.join("escaped.png").exists());
    native.abort();
    drop(controller);
    fs::write(profile.workspace.join("finish"), []).unwrap();
    profile.run(&["proc", "stop", "second-pane"]).await;
}

async fn wait_file(path: &Path) {
    timeout(WAIT, async {
        while !path.is_file() {
            sleep(Duration::from_millis(15)).await;
        }
    })
    .await
    .unwrap();
}

fn fixture_png() -> Vec<u8> {
    hex::decode("89504e470d0a1a0a0000000d4948445200000001000000010802000000907753de0000000c49444154789c63506870000001a400e1add3a7810000000049454e44ae426082").unwrap()
}

#[tokio::test]
async fn display_terminal_control_binds_input_and_detaches_without_stopping_proc() {
    use octoii_core::{BlockKind, BlockRef, TerminalKey};
    use {
        octoii_client::client::{RpcClientError, WindowChannel},
        octoii_protocol::window::{
            BlockPlacement, BlockTarget, PaneRef, TerminalInput, WindowCommand, WindowCredential,
            WindowError, WindowReply, WindowResponse, WindowResult,
        },
    };

    async fn display(profile: &Profile) -> (WindowChannel, WindowCredential) {
        let ticket = profile.cli().args(["ui", "ticket"]).output().await.unwrap();
        assert!(ticket.status.success());
        OctoiiClient::window(
            &profile.directory,
            &WindowCredential::new(ticket.stdout.try_into().unwrap()),
        )
        .attach_window()
        .await
        .unwrap()
    }

    async fn connect(
        profile: &Profile,
        token: &WindowCredential,
        pane: &PaneRef,
    ) -> (UnixStream, RpcFrame) {
        let mut socket =
            UnixStream::connect(profile.directory.join(octoii_protocol::rpc::SOCKET_NAME))
                .await
                .unwrap();
        write_frame(
            &mut socket,
            &RpcRequest::new(
                RpcCredential::Window(*token.bytes()),
                RpcCall::WindowControlTerminal { pane: pane.clone() },
            ),
        )
        .await
        .unwrap();
        let reply = timeout(WAIT, read_frame(&mut socket))
            .await
            .unwrap()
            .unwrap();
        (socket, reply)
    }

    async fn send(
        socket: &mut UnixStream,
        token: &WindowCredential,
        input: TerminalInput,
    ) -> Result<WindowResult, WindowError> {
        write_frame(
            socket,
            &RpcRequest::new(
                RpcCredential::Window(*token.bytes()),
                RpcCall::WindowTerminalInput(input),
            ),
        )
        .await
        .unwrap();
        let RpcFrame::Reply(reply) = timeout(WAIT, read_frame(socket)).await.unwrap().unwrap()
        else {
            panic!("expected terminal input reply");
        };
        match *reply {
            Ok(RpcReply::Window(reply)) => Ok(reply),
            Err(RpcError::Window(error)) => Err(error),
            _ => panic!("unexpected input response"),
        }
    }

    let profile = Profile::initialize().await;
    let _daemon = profile.daemon().await;
    let session = profile.create_session("Terminal controls").await;
    let proc = profile.run(&[
        "proc", "spawn", "--session", &session.to_string(), "--name", "control-pane",
        "--", "/bin/sh", "-c",
        r#"printf 'ready\n\033]7501;blocked;Needs review\007\033]7;file:///tmp/workspace\007'; IFS= read -r line; printf 'received %s\n' "$line""#,
    ]).await.trim().to_owned();
    profile.screen_containing("control-pane", "ready").await;
    let (mut native, token) = display(&profile).await;
    let window = OctoiiClient::window(&profile.directory, &token);
    assert!(matches!(window.call_syscall(Syscall::SessionList).await,
        Err(RpcClientError::Remote(error)) if matches!(*error, RpcError::Unauthorized)));
    let (opened, pane) = tokio::join!(
        window.open_block(
            session,
            BlockTarget::Terminal(ProcRef::local(proc.clone())),
            BlockPlacement::Replace
        ),
        async {
            let request = native.next_request().await.unwrap();
            let WindowCommand::Open { block, .. } = request.command else {
                panic!("expected terminal open");
            };
            native
                .respond(WindowResponse {
                    id: request.id,
                    result: Ok(WindowReply::Ack),
                })
                .await
                .unwrap();
            block.pane
        },
    );
    assert_eq!(opened.unwrap(), pane.block);
    let unauthorized = WindowCredential::new([0; 32]);
    assert!(matches!(
        OctoiiClient::window(&profile.directory, &unauthorized).control_terminal( pane.clone()).await,
        Err(RpcClientError::Remote(error)) if matches!(*error, RpcError::Window(WindowError::Unauthorized))
    ));
    let mut forged_pane = pane.clone();
    forged_pane.block = BlockRef::for_kind(session, &BlockKind::Artifact("forged".into()));
    assert!(matches!(
        OctoiiClient::window(&profile.directory, &token).control_terminal( forged_pane).await,
        Err(RpcClientError::Remote(error)) if matches!(*error, RpcError::Window(WindowError::PaneChanged))
    ));
    let mut stale_pane = pane.clone();
    stale_pane.owner.instance_gen += 1;
    assert!(matches!(
        OctoiiClient::window(&profile.directory, &token).control_terminal( stale_pane).await,
        Err(RpcClientError::Remote(error)) if matches!(*error, RpcError::Window(WindowError::Gate(GateError::StaleInstance)))
    ));

    let mut observer = OctoiiClient::window(&profile.directory, &token)
        .observe_terminal(TerminalTarget::Pane(pane.clone()))
        .await
        .unwrap();
    assert!(observer.attachment.owner_epoch.is_none());
    let metadata = timeout(WAIT, async {
        loop {
            match observer.next_frame().await.unwrap() {
                Some(octoii_core::TerminalFrame::Metadata(metadata)) => break metadata,
                Some(octoii_core::TerminalFrame::Data { .. }) => {}
                _ => panic!("terminal closed before its metadata was published"),
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(metadata.cwd.as_deref(), Some("file:///tmp/workspace"));
    let status = metadata.status.unwrap();
    assert_eq!(status.state, octoii_core::TerminalProgramState::Blocked);
    assert_eq!(status.summary, "Needs review");

    let (mut first, RpcFrame::Reply(reply)) = connect(&profile, &token, &pane).await else {
        panic!("expected a controller grant");
    };
    let RpcReply::Window(WindowResult::TerminalControl(old)) = reply.unwrap() else {
        panic!("expected a terminal controller");
    };
    assert_ne!(old.viewer, observer.attachment.viewer);
    assert!(matches!(
        OctoiiClient::window(&profile.directory, &token).control_terminal( pane.clone()).await,
        Err(RpcClientError::Remote(error)) if matches!(*error, RpcError::Window(WindowError::TerminalOccupied))
    ));
    assert_eq!(
        send(
            &mut first,
            &token,
            TerminalInput {
                control: old,
                keys: vec![TerminalKey::Bytes(b"hello".to_vec())],
            }
        )
        .await,
        Ok(WindowResult::Ack)
    );
    let frame = timeout(WAIT, observer.next_frame()).await.unwrap().unwrap();
    assert!(matches!(
        frame,
        Some(octoii_core::TerminalFrame::Data { .. })
    ));
    drop(first);

    // Opening a second controller can race with cleanup of the old socket.
    let (mut second, current) = timeout(WAIT, async {
        loop {
            let (socket, RpcFrame::Reply(reply)) = connect(&profile, &token, &pane).await else {
                panic!("expected a controller grant");
            };
            match *reply {
                Ok(RpcReply::Window(WindowResult::TerminalControl(current))) => {
                    break (socket, current);
                }
                Err(RpcError::Window(WindowError::TerminalOccupied)) => {
                    sleep(Duration::from_millis(15)).await
                }
                _ => panic!("unexpected controller result"),
            }
        }
    })
    .await
    .unwrap();
    assert_ne!(current.owner_epoch, old.owner_epoch);
    assert_eq!(
        send(
            &mut second,
            &token,
            TerminalInput {
                control: old,
                keys: vec![TerminalKey::Bytes(b"forged".to_vec()), TerminalKey::Enter],
            }
        )
        .await,
        Err(WindowError::Unauthorized)
    );

    let mut controlled = timeout(WAIT, async {
        loop {
            match OctoiiClient::window(&profile.directory, &token)
                .control_terminal(pane.clone())
                .await
            {
                Ok(controlled) => break controlled,
                Err(RpcClientError::Remote(error))
                    if matches!(*error, RpcError::Window(WindowError::TerminalOccupied)) =>
                {
                    sleep(Duration::from_millis(15)).await;
                }
                Err(error) => panic!("unexpected controller result: {error}"),
            }
        }
    })
    .await
    .unwrap();
    drop(native);
    timeout(WAIT, controlled.closed()).await.unwrap().unwrap();
    assert!(matches!(
        OctoiiClient::window(&profile.directory, &token).control_terminal( pane.clone()).await,
        Err(RpcClientError::Remote(error)) if matches!(*error, RpcError::Window(WindowError::Unauthorized))
    ));
    assert!(
        profile
            .run(&["proc", "read", "control-pane"])
            .await
            .contains("hello")
    );

    let (_native, token) = display(&profile).await;
    let mut controlled = OctoiiClient::window(&profile.directory, &token)
        .control_terminal(pane)
        .await
        .unwrap();
    controlled
        .send_keys(vec![TerminalKey::Enter])
        .await
        .unwrap();
    profile
        .screen_containing("control-pane", "received hello")
        .await;
}

#[tokio::test]
async fn terminal_activity_is_metadata_only_and_recovers_standard_osc_without_replaying_notices() {
    use octoii_core::{
        ProcId, TerminalActivity, TerminalActivityFrame, TerminalNotice, TerminalProgramState,
        TerminalProgress, TerminalProgressState, TerminalShellBoundary,
    };
    use {octoii_client::client::TerminalActivityFeed, octoii_protocol::window::WindowCredential};

    async fn connect_window(
        profile: &Profile,
    ) -> (octoii_client::client::WindowChannel, OctoiiClient) {
        let ticket = profile.cli().args(["ui", "ticket"]).output().await.unwrap();
        assert!(ticket.status.success());
        let ticket = WindowCredential::new(ticket.stdout.try_into().unwrap());
        assert!(matches!(
            OctoiiClient::window(&profile.directory, &ticket).observe_terminal_activity().await,
            Err(RpcClientError::Remote(error))
                if matches!(*error, RpcError::Unauthorized)
        ));
        let (display, credential) = OctoiiClient::window(&profile.directory, &ticket)
            .attach_window()
            .await
            .unwrap();
        (
            display,
            OctoiiClient::window(&profile.directory, &credential),
        )
    }

    async fn next(feed: &mut TerminalActivityFeed) -> TerminalActivityFrame {
        feed.next_frame()
            .await
            .unwrap()
            .expect("active window activity feed")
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

    let profile = Profile::initialize().await;
    let mut daemon = profile.daemon().await;
    let session = profile.create_session("Standard terminal activity").await;
    let proc: ProcId = profile
        .run(&[
            "proc", "spawn", "--session", &session.to_string(), "--name", "activity-probe",
            "--", "/bin/sh", "-c", r#"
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
            "#,
        ])
        .await
        .trim()
        .parse()
        .unwrap();
    profile.screen_containing("activity-probe", "ready").await;

    let (display, client) = connect_window(&profile).await;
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
        |_| panic!("replayed notice on window reconnect"),
    )
    .await;

    // The holder and application are still live after a daemon reclaim.
    drop((feed, display));
    daemon.kill().await.unwrap();
    let _replacement = profile.daemon().await;
    assert!(matches!(
        client.observe_terminal_activity().await,
        Err(RpcClientError::Remote(error))
            if matches!(*error, RpcError::Unauthorized)
    ));
    let (_display, client) = connect_window(&profile).await;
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
async fn codemode_uses_the_same_scoped_proc_verbs() {
    let profile = Profile::initialize().await;
    let mut daemon = profile.daemon().await;
    let session = profile.create_session("codemode").await.to_string();
    profile.run(&[
        "proc", "spawn", "--session", &session, "--kind", "agent", "--name", "orchestrator",
        "--grant-spawn", "--grant-send", "--grant-stop",
        "--", "/bin/sh", "-c",
        "umask 077; printf %s \"$OCTOII_TOKEN\" > gateway.tmp; /bin/mv gateway.tmp gateway; while :; do /bin/sleep 1; done",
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

    let script = r#"
        await tools.proc.spawn({spec: {
            name: "worker", program: "/bin/sh",
            args: ["-c", "IFS= read -r line; printf 'worker=%s\n' \"$line\""]
        }});
        const [outcome] = await Promise.all([
            tools.proc.wait({targets: ["worker"], timeout_ms: 5000}),
            tools.proc.send({target: "worker", text: "exact script input"})
        ]);
        const output = await tools.proc.read({target: "worker", since: 0});
        await tools.proc.spawn({spec: {
            name: "idle-worker", program: "/bin/sleep", args: ["30"]
        }});
        const stopped = await tools.proc.stop({target: "idle-worker"});
        return {outcome, output, stopped};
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
    assert!(
        packet["value"]["outcome"]["Waited"]["processes"].is_array(),
        "{packet}"
    );
    assert!(
        packet["value"]["output"]["Terminal"]["screen"]["visible_text"]
            .as_str()
            .unwrap()
            .contains("worker=exact script input")
    );
    assert_eq!(
        packet["value"]["stopped"]["Stopped"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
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
