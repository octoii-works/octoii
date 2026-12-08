//! Local OS process adapter for the managed protocol.

use std::{fs::File, io, path::PathBuf};

use octoii_sandbox::{
    LocalProcess, OutputChannel, OutputSink, PathPolicy, PlatformSandbox, PtySize, Result,
    SandboxError,
};

use crate::{
    frame::{LaunchMode, ManagedLaunch, OutputStream, stdin_write_limit, validate_pty_size},
    managed::{ManagedProcess, ManagedProcessExecutor},
    output::ProcessOutput,
};

/// Runs protocol-authorized launches through the local sandbox.
pub struct LocalManagedExecutor {
    paths: PathPolicy,
    sandbox: PlatformSandbox,
    managed_directory: Option<([u8; 32], PathBuf, File)>,
}

impl LocalManagedExecutor {
    pub fn new(paths: PathPolicy, sandbox: PlatformSandbox) -> Self {
        Self {
            paths,
            sandbox,
            managed_directory: None,
        }
    }

    /// Pin the host-prepared cwd to the exact signed launch context.
    pub fn set_managed_directory(&mut self, directory: Option<([u8; 32], PathBuf, File)>) {
        self.managed_directory = directory;
    }
}

impl ManagedProcessExecutor for LocalManagedExecutor {
    type Process = LocalProcess;

    async fn spawn_managed(
        &self,
        launch: ManagedLaunch,
        output: ProcessOutput,
    ) -> Result<Self::Process> {
        let workspace_policy;
        let (cwd, sandbox) = if launch.context.is_empty() {
            let cwd = launch
                .command
                .cwd
                .as_deref()
                .map(|dir| self.paths.open_dir_anchored(dir))
                .transpose()?;
            (cwd, &self.sandbox)
        } else {
            let (_, root, directory) = self
                .managed_directory
                .as_ref()
                .filter(|(digest, _, _)| *digest == *blake3::hash(&launch.context).as_bytes())
                .ok_or(SandboxError::Invalid(
                    "managed checkout is not authorized for this launch",
                ))?;
            let sandbox = if matches!(self.sandbox, PlatformSandbox::Workspace { .. }) {
                workspace_policy = PlatformSandbox::Workspace { root: root.clone() };
                &workspace_policy
            } else {
                &self.sandbox
            };
            (Some(directory.try_clone()?), sandbox)
        };
        match launch.mode {
            LaunchMode::Pipes => {
                LocalProcess::spawn_captured_pipes(launch.command, cwd, sandbox, output)
            }
            LaunchMode::Pty(size) => {
                validate_pty_size(size)?;
                LocalProcess::spawn_captured_pty(launch.command, cwd, size, sandbox, output)
            }
        }
    }
}

impl ManagedProcess for LocalProcess {
    fn write_stdin(&mut self, data: &[u8]) -> Result<usize> {
        stdin_write_limit(data.len())?;
        self.write_terminal(data)
    }

    fn inject_terminal_line(&mut self, line: &[u8]) -> Result<()> {
        self.submit_terminal_line(line)
    }

    fn resize_pty(&mut self, size: PtySize) -> Result<()> {
        validate_pty_size(size)?;
        self.resize_terminal(size)
    }
}

impl OutputSink for ProcessOutput {
    fn append(&mut self, channel: OutputChannel, bytes: &[u8]) -> io::Result<()> {
        ProcessOutput::append(self, output_stream(channel), bytes).map_err(io::Error::other)
    }

    fn finish(&mut self, channel: OutputChannel) {
        ProcessOutput::finish(self, output_stream(channel));
    }
}

fn output_stream(channel: OutputChannel) -> OutputStream {
    match channel {
        OutputChannel::Stdout => OutputStream::Stdout,
        OutputChannel::Stderr => OutputStream::Stderr,
        OutputChannel::Terminal => OutputStream::Terminal,
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use futures_executor::block_on;
    use octoii_sandbox::{ChildProcess, CommandSpec};
    use std::{
        collections::BTreeMap,
        path::Path,
        process::Command,
        thread,
        time::{Duration, Instant},
    };

    use super::*;

    const SIZE: PtySize = PtySize { rows: 24, cols: 80 };
    const STEP: Duration = Duration::from_secs(3);
    const WATCHDOG_ENV: &str = "OCTOII_MANAGED_PTY_TEST_WATCHDOG";

    fn exact_args(name: &str) -> [String; 3] {
        let (_, module) = module_path!().split_once("::").unwrap();
        [
            "--exact".into(),
            format!("{module}::{name}"),
            "--nocapture".into(),
        ]
    }

    // A separate test process gives even a stalled kernel wait a deadline.
    // Killing it releases the master and wake sockets held by all its threads.
    fn bounded(name: &str, test: impl FnOnce() -> Result<()>) -> Result<()> {
        if std::env::var(WATCHDOG_ENV).as_deref() == Ok(name) {
            return test();
        }
        let mut worker = Command::new(std::env::current_exe()?)
            .args(exact_args(name))
            .env(WATCHDOG_ENV, name)
            .spawn()?;
        let start = Instant::now();
        loop {
            if let Some(status) = worker.try_wait()? {
                assert!(status.success(), "{name} failed with {status}");
                return Ok(());
            }
            if start.elapsed() >= Duration::from_secs(12) {
                let _ = worker.kill();
                // Keep the timeout bounded even if the worker cannot exit.
                for _ in 0..100 {
                    if worker.try_wait()?.is_some() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(1));
                }
                panic!("{name} exceeded the PTY test deadline");
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn shell(script: &str) -> CommandSpec {
        CommandSpec {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            env: Default::default(),
            cwd: None,
        }
    }

    #[test]
    fn workspace_sandbox_allows_configuration_of_the_managed_pty() {
        use crate::frame::OutputStream;
        use std::num::NonZeroUsize;

        block_on(async {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let executor = LocalManagedExecutor::new(
                PathPolicy::new([root.clone()]).unwrap(),
                PlatformSandbox::Workspace { root: root.clone() },
            );
            let stty = ["/bin/stty", "/usr/bin/stty"]
                .into_iter()
                .find(|path| Path::new(path).is_file())
                .unwrap();
            let launch = ManagedLaunch::pty(
                CommandSpec {
                    program: "/bin/sh".into(),
                    args: vec![
                        "-c".into(),
                        "\"$1\" -echo && \"$1\" echo && printf configured > marker".into(),
                        "pty-test".into(),
                        stty.into(),
                    ],
                    env: BTreeMap::new(),
                    cwd: Some(root.clone()),
                },
                PtySize { rows: 24, cols: 80 },
            );
            let output = ProcessOutput::open(NonZeroUsize::new(1024).unwrap(), launch.mode);
            let mut child = executor
                .spawn_managed(launch, output.clone())
                .await
                .unwrap();
            assert_eq!(
                child.wait().unwrap().code,
                Some(0),
                "{}",
                String::from_utf8_lossy(
                    &output.read(OutputStream::Terminal, 0, 1024).unwrap().data
                )
            );
            assert_eq!(std::fs::read(root.join("marker")).unwrap(), b"configured");
        });
    }

    #[test]
    fn managed_context_binds_the_host_pinned_working_directory() {
        use crate::frame::{RemoteEffectKey, managed_action_digest};
        use std::num::NonZeroUsize;

        block_on(async {
            let root = tempfile::tempdir().unwrap();
            let parent = root.path().canonicalize().unwrap();
            let root = parent.join("shared");
            let checkout = parent.join("checkout");
            std::fs::create_dir(&root).unwrap();
            std::fs::create_dir(&checkout).unwrap();
            let shared_file = root.join("shared-file");
            std::fs::write(&shared_file, b"shared").unwrap();
            let mut executor = LocalManagedExecutor::new(
                PathPolicy::new([root.clone()]).unwrap(),
                PlatformSandbox::Workspace { root: root.clone() },
            );
            let mut launch = ManagedLaunch::pipes(CommandSpec {
                program: "/bin/sh".into(),
                args: vec![
                    "-c".into(),
                    "if /bin/cat \"$1\"; then exit 21; fi; printf ready > marker".into(),
                    "workspace-test".into(),
                    shared_file.to_string_lossy().into_owned(),
                ],
                env: BTreeMap::new(),
                cwd: Some(root.clone()),
            });
            let key = RemoteEffectKey {
                scope_id: [1; 16],
                effect_id: [2; 16],
                idempotency_key: [3; 16],
                fencing_epoch: 1,
            };
            let plain = managed_action_digest(&key, &launch).unwrap();
            launch.context = Bytes::from_static(b"expected worktree");
            assert_ne!(managed_action_digest(&key, &launch).unwrap(), plain);
            let output = || ProcessOutput::open(NonZeroUsize::new(512).unwrap(), LaunchMode::Pipes);
            assert!(
                executor
                    .spawn_managed(launch.clone(), output())
                    .await
                    .is_err()
            );
            executor.set_managed_directory(Some((
                *blake3::hash(b"different worktree").as_bytes(),
                checkout.clone(),
                std::fs::File::open(&checkout).unwrap(),
            )));
            assert!(
                executor
                    .spawn_managed(launch.clone(), output())
                    .await
                    .is_err()
            );
            executor.set_managed_directory(Some((
                *blake3::hash(&launch.context).as_bytes(),
                checkout.clone(),
                std::fs::File::open(&checkout).unwrap(),
            )));
            let mut child = executor.spawn_managed(launch, output()).await.unwrap();
            assert_eq!(child.wait().unwrap().code, Some(0));
            assert_eq!(std::fs::read(checkout.join("marker")).unwrap(), b"ready");
            assert!(!root.join("marker").exists());
        });
    }

    fn wait_for_terminal_output(output: &ProcessOutput, bytes: u64) {
        let start = Instant::now();
        while output.watermarks().terminal_bytes < bytes {
            assert!(
                start.elapsed() < STEP,
                "managed terminal output did not arrive"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn managed_pty_exchanges_input_and_drains_merged_tail() -> Result<()> {
        use crate::frame::OutputStream;
        use std::num::NonZeroUsize;

        bounded("managed_pty_exchanges_input_and_drains_merged_tail", || {
            let root = tempfile::tempdir()?;
            let paths = PathPolicy::new([root.path().canonicalize()?])?;
            let executor = LocalManagedExecutor::new(paths, PlatformSandbox::None);
            let output =
                ProcessOutput::open(NonZeroUsize::new(512).unwrap(), LaunchMode::Pty(SIZE));
            let mut process = block_on(executor.spawn_managed(
                ManagedLaunch::pty(shell(
                    "set -e; /bin/stty -echo; printf 'ready\n'; IFS= read -r input; /bin/stty size; printf '%s\n' \"$input\" >&2; exit 7",
                ), SIZE),
                output.clone(),
            ))?;

            wait_for_terminal_output(&output, b"ready\r\n".len() as u64);
            process.resize_pty(PtySize { rows: 31, cols: 97 })?;
            assert_eq!(process.write_stdin(b"terminal input\n")?, 15);
            assert_eq!(process.wait()?.code, Some(7));
            assert!(matches!(
                process.write_stdin(b"late"),
                Err(SandboxError::ProcessChanged)
            ));
            assert!(matches!(
                process.resize_pty(SIZE),
                Err(SandboxError::ProcessChanged)
            ));

            let chunk = output.read(OutputStream::Terminal, 0, 512).unwrap();
            assert_eq!(chunk.data.as_ref(), b"ready\r\n31 97\r\nterminal input\r\n");
            assert!(chunk.eof);
            for stream in [OutputStream::Stdout, OutputStream::Stderr] {
                let inactive = output.read(stream, 0, 64).unwrap();
                assert!(inactive.eof && inactive.data.is_empty());
            }
            Ok(())
        })
    }

    #[test]
    fn managed_pty_termination_preserves_bounded_captured_tail() -> Result<()> {
        use crate::frame::OutputStream;
        use std::num::NonZeroUsize;

        bounded(
            "managed_pty_termination_preserves_bounded_captured_tail",
            || {
                const CAPACITY: NonZeroUsize = NonZeroUsize::new(64).unwrap();
                let output = ProcessOutput::open(CAPACITY, LaunchMode::Pty(SIZE));
                let root = tempfile::tempdir()?;
                let paths = PathPolicy::new([root.path().canonicalize()?])?;
                let executor = LocalManagedExecutor::new(paths, PlatformSandbox::None);
                let mut process = block_on(executor.spawn_managed(
                    ManagedLaunch::pty(shell("exec /usr/bin/yes captured"), SIZE),
                    output.clone(),
                ))?;

                wait_for_terminal_output(&output, 2048);
                process.terminate()?;
                const SIGKILL: i32 = 9;
                assert_eq!(process.wait()?.signal, Some(SIGKILL));
                let chunk = output.read(OutputStream::Terminal, 0, 128).unwrap();
                assert_eq!(chunk.data.len(), CAPACITY.get());
                assert!(chunk.base_offset > 0 && chunk.eof);
                assert_eq!(chunk.next_offset, output.watermarks().terminal_bytes);
                Ok(())
            },
        )
    }
}
