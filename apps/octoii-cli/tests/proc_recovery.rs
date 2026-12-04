#![cfg(any(target_os = "linux", target_os = "macos"))]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use octoii_client::{
    ipc::{read_frame, write_frame},
    proc_os::{
        Frame, PROTOCOL_VERSION, ProcClient, ProcClientError, ProcCredential, ProcRpcError,
        Request, SOCKET_NAME,
    },
};
use octoii_core::proc_kernel::{
    GateError, ProcRef, ProcToken, ScheduleRequest, SessionId, SpawnRequest, Syscall, SyscallReply,
};
use tempfile::TempDir;
use tokio::io::AsyncReadExt;
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout};

const CLI: &str = env!("CARGO_BIN_EXE_octoii");
const WAIT: Duration = Duration::from_secs(20);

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
        profile.create_test_keychain().await;
        profile.run(&["init"]).await;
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

    async fn daemon(&self) -> Child {
        let mut child = self
            .cli()
            .arg("daemon")
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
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
async fn proc_cli_and_real_daemon_reclaim_live_holder_after_sigkill() {
    let profile = Profile::initialize().await;
    let mut first = profile.daemon().await;
    let socket = profile.directory.join(SOCKET_NAME);
    let mut same_uid = UnixStream::connect(&socket).await.unwrap();
    write_frame(
        &mut same_uid,
        &Request {
            protocol_version: PROTOCOL_VERSION,
            credential: ProcCredential::Host([0; 32]),
            syscall: Syscall::SessionList,
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        timeout(WAIT, read_frame(&mut same_uid))
            .await
            .unwrap()
            .unwrap(),
        Frame::Reply(reply) if matches!(*reply, Err(ProcRpcError::Unauthorized))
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
            "--alias",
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
    assert!(profile.run(&["proc", "ls"]).await.contains("survivor"));
    assert_derived_process_cannot_create_executors(&profile, session).await;
    fs::write(profile.workspace.join("finish"), []).unwrap();
    profile.run(&["proc", "wait", "survivor"]).await;
    second.kill().await.unwrap();
}

async fn assert_derived_process_cannot_create_executors(profile: &Profile, session: &str) {
    let parent_script = r#"
        "$1" --data-dir "$3" proc spawn --session "$2" --kind agent --alias depth-one -- /bin/sh -c '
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
            "--alias",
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
    let client = ProcClient::new(
        profile.directory.join(SOCKET_NAME),
        ProcCredential::Proc(token),
    );
    let target = ProcRef::local("depth-one");
    let SyscallReply::Process(record) = client
        .call(Syscall::Get {
            target: target.clone(),
        })
        .await
        .unwrap()
    else {
        panic!("missing derived process record")
    };
    assert_eq!(record.depth(), 1);
    let session = session.parse::<SessionId>().unwrap();
    let SyscallReply::Session(record) =
        client.call(Syscall::SessionRead { session }).await.unwrap()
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
        Syscall::ScheduleCreate {
            schedule: ScheduleRequest::Independent {
                session: cross,
                spec: Box::new(spec),
                at_ms: u64::MAX - 1,
            },
        },
    ] {
        let Err(ProcClientError::Remote(error)) = client.call(request).await else {
            panic!("derived process reached an executor creation path")
        };
        assert!(
            matches!(*error, ProcRpcError::Gate(GateError::DelegationDepth)),
            "unexpected rejection: {error}"
        );
    }
}
