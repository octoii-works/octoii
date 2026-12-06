use std::fs::File;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::process::{Child, ExitStatus, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::{
    ChildProcess, CommandSpec, ProcessExit, ProcessIdentity, PtyControl, PtyProcess, PtyReader,
    PtySize, Result,
};

use super::{
    LocalProcess, PlatformSandbox, Terminal, above_stdio, check, owned_file, platform,
    prepare_command,
};

/// Local output half of a controlling terminal on Linux and macOS.
#[derive(Debug)]
pub struct LocalPtyReader {
    master: Arc<File>,
    wake: UnixStream,
    eof: bool,
}

impl Read for LocalPtyReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read_timeout(buf, Duration::ZERO).map_err(|error| {
            if error.kind() == io::ErrorKind::TimedOut {
                return io::ErrorKind::WouldBlock.into();
            }
            error
        })
    }
}

impl PtyReader for LocalPtyReader {
    fn read_timeout(&mut self, buf: &mut [u8], timeout: Duration) -> io::Result<usize> {
        if buf.is_empty() || self.eof {
            return Ok(0);
        }
        let start = Instant::now();
        let mut remaining = timeout;
        let mut events = [
            libc::pollfd {
                fd: self.master.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: self.wake.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        loop {
            // Round up to poll's resolution. Long waits may need multiple polls.
            let millis = remaining.as_nanos().div_ceil(1_000_000);
            let millis = millis.min(libc::c_int::MAX as u128) as libc::c_int;
            // SAFETY: both descriptors stay open and events is a writable array.
            let ready = unsafe { libc::poll(events.as_mut_ptr(), events.len() as _, millis) };
            match ready {
                -1 => {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
                0 => {}
                _ => {
                    if events
                        .iter()
                        .any(|event| event.revents & libc::POLLNVAL != 0)
                    {
                        return Err(io::Error::from_raw_os_error(libc::EBADF));
                    }
                    if events[1].revents != 0 {
                        self.eof = true;
                        return Ok(0);
                    }
                    match (&*self.master).read(buf) {
                        // A disconnected Linux PTY reports EIO after buffered output.
                        #[cfg(target_os = "linux")]
                        Err(error) if error.raw_os_error() == Some(libc::EIO) => {
                            self.eof = true;
                            return Ok(0);
                        }
                        Ok(count) => {
                            self.eof = count == 0;
                            return Ok(count);
                        }
                        Err(error)
                            if matches!(
                                error.kind(),
                                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                            ) => {}
                        Err(error) => return Err(error),
                    }
                }
            }
            remaining = timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
        }
    }
}

/// Local input and control half. Forced termination and drop signal the original
/// process group and reap its leader. Keep SIGCHLD waitable and let this handle
/// own the leader's wait status.
#[derive(Debug)]
pub struct LocalPtyControl(LocalProcess);

impl LocalPtyControl {
    fn master(&self) -> &File {
        &self
            .0
            .terminal
            .as_ref()
            .expect("a PTY controller owns a terminal")
            .master
    }
}

impl ChildProcess for LocalPtyControl {
    fn identity(&self) -> ProcessIdentity {
        self.0.identity()
    }

    fn try_wait(&mut self) -> Result<Option<ProcessExit>> {
        self.0.try_wait()
    }

    fn wait(&mut self) -> Result<ProcessExit> {
        self.0.wait()
    }

    fn terminate(&mut self) -> Result<()> {
        self.0.terminate()
    }
}

impl Write for LocalPtyControl {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.master().write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.master().flush()
    }
}

impl PtyControl for LocalPtyControl {
    fn resize(&mut self, size: PtySize) -> Result<()> {
        resize_pty(self.master(), size)?;
        Ok(())
    }
}

#[derive(Debug)]
pub(super) struct PtyTerminal {
    pub(super) master: Arc<File>,
    wake: Option<UnixStream>,
}

impl PtyTerminal {
    pub(super) fn cancel_reader(&self) -> io::Result<()> {
        // Shutdown wakes poll even if a fork inherited a copy of this endpoint.
        let Some(wake) = &self.wake else {
            return Ok(());
        };
        match wake.shutdown(Shutdown::Write) {
            Err(error) if error.kind() == io::ErrorKind::NotConnected => Ok(()),
            result => result,
        }
    }

    pub(super) fn reap_terminated(&self, child: &mut Child) -> Result<ExitStatus> {
        #[cfg(target_os = "macos")]
        platform::release_pty_exit(&self.master, child.id() as libc::pid_t)?;
        Ok(child.wait()?)
    }
}

#[cfg(feature = "remote")]
pub(super) fn inject_line(master: &File, line: &[u8]) -> Result<()> {
    use crate::SandboxError;

    crate::remote::validate_terminal_line(line)?;
    let mut data = [0; crate::remote::MAX_TERMINAL_LINE_BYTES + 1];
    data[..line.len()].copy_from_slice(line);
    data[line.len()] = b'\n';
    let data = &data[..=line.len()];
    let fd = master.as_raw_fd();
    let mut settings = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: the owned PTY descriptor is live, and a successful query initializes settings.
    if unsafe { libc::tcgetattr(fd, settings.as_mut_ptr()) } == -1 {
        return Err(io::Error::last_os_error().into());
    }
    // SAFETY: tcgetattr succeeded.
    let settings = unsafe { settings.assume_init() };
    let visible = libc::ECHO | libc::ICANON;
    if settings.c_lflag & visible != visible || settings.c_iflag & (libc::ISTRIP | libc::INLCR) != 0
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "terminal is not in visible canonical input mode",
        )
        .into());
    }
    if settings
        .c_cc
        .iter()
        .any(|key| data.iter().any(|byte| byte.eq_ignore_ascii_case(key)))
    {
        return Err(SandboxError::Invalid(
            "terminal line contains a configured control byte",
        ));
    }
    // SAFETY: the master remains open and data is valid for the requested length.
    // POSIX exposes separate mode-query and write operations. Use one
    // nonblocking write at this sampled boundary and never retry a partial write.
    let written = unsafe { libc::write(fd, data.as_ptr().cast(), data.len()) };
    if written == -1 {
        return Err(io::Error::last_os_error().into());
    }
    if written as usize != data.len() {
        return Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "terminal accepted an incomplete line",
        )
        .into());
    }
    Ok(())
}

pub(crate) fn open_pty(
    spec: CommandSpec,
    cwd: Option<File>,
    size: PtySize,
    sandbox: &PlatformSandbox,
) -> Result<PtyProcess<LocalPtyReader, LocalPtyControl>> {
    let (reader_wake, control_wake) = UnixStream::pair()?;
    let reader_wake = above_stdio(reader_wake)?;
    let process = launch_terminal(spec, cwd, size, sandbox, Some(above_stdio(control_wake)?))?;
    let reader = LocalPtyReader {
        master: Arc::clone(&process.terminal.as_ref().expect("PTY launch").master),
        wake: reader_wake,
        eof: false,
    };
    Ok(PtyProcess::new(reader, LocalPtyControl(process)))
}

pub(super) fn launch_terminal(
    spec: CommandSpec,
    cwd: Option<File>,
    size: PtySize,
    sandbox: &PlatformSandbox,
    wake: Option<UnixStream>,
) -> Result<LocalProcess> {
    // Open the master with close-on-exec and nonblocking I/O from the outset.
    // SAFETY: posix_openpt opens a new master descriptor.
    let master = above_stdio(owned_file(unsafe {
        libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC | libc::O_NONBLOCK)
    })?)?;
    // SAFETY: master is a live grantable PTY descriptor.
    check(unsafe { libc::grantpt(master.as_raw_fd()) })?;
    // SAFETY: grantpt succeeded and the descriptor remains open.
    check(unsafe { libc::unlockpt(master.as_raw_fd()) })?;
    let slave = above_stdio(platform::open_pty_slave(master.as_raw_fd())?)?;
    resize_pty(&slave, size)?;
    let terminal = PtyTerminal {
        master: Arc::new(master),
        wake,
    };

    let mut command = prepare_command(spec, cwd, sandbox, Terminal::Controlling)?;
    command
        .stdin(Stdio::from(slave.try_clone()?))
        .stdout(Stdio::from(slave.try_clone()?))
        .stderr(Stdio::from(slave));
    LocalProcess::spawn(command, Some(terminal))
}

pub(super) fn resize_pty(terminal: &File, size: PtySize) -> io::Result<()> {
    let winsize = libc::winsize {
        ws_row: size.rows,
        ws_col: size.cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: terminal is open and winsize lives across the ioctl.
    check(unsafe { libc::ioctl(terminal.as_raw_fd(), libc::TIOCSWINSZ, &winsize) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DynExecutor, Executor, LocalExecutor, PathPolicy, SandboxError};
    use futures_executor::block_on;
    use std::os::unix::net::UnixListener;
    use std::path::Path;
    use std::process::Command;
    use std::sync::mpsc;
    use std::thread;

    const SIZE: PtySize = PtySize { rows: 24, cols: 80 };
    const STEP: Duration = Duration::from_secs(3);
    const LONG_READ: Duration = Duration::from_secs(60);
    const WATCHDOG_ENV: &str = "SIPHON_PTY_TEST_WATCHDOG";
    const FLOOD_TEST: &str = "pty_terminates_without_draining_stdout_and_stderr";
    const FLOOD_DIR: &str = "SIPHON_PTY_TEST_FLOOD_DIR";
    const FLOOD_PEER: &str = "SIPHON_PTY_TEST_FLOOD_PEER";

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

    fn expect_bytes(reader: &mut impl PtyReader, expected: &[u8]) -> io::Result<()> {
        let mut output = vec![0; expected.len()];
        let mut rest = output.as_mut_slice();
        let start = Instant::now();
        while !rest.is_empty() {
            let count = reader.read_timeout(rest, STEP.saturating_sub(start.elapsed()))?;
            assert!(count > 0, "EOF before expected PTY output");
            rest = &mut rest[count..];
        }
        assert_eq!(output, expected);
        Ok(())
    }

    fn reaped_exit(control: &mut impl PtyControl) -> Result<ProcessExit> {
        let identity = control.identity();
        let exit = control.try_wait()?.expect("terminate must reap the leader");
        assert_eq!(control.wait()?, exit);
        assert!(matches!(
            super::super::observe_exit(identity.pid as libc::pid_t, libc::WNOHANG),
            Err(SandboxError::ProcessChanged)
        ));
        Ok(exit)
    }

    #[test]
    fn pty_exchanges_input_and_resizes_during_a_read() -> Result<()> {
        bounded("pty_exchanges_input_and_resizes_during_a_read", || {
            let root = tempfile::tempdir()?;
            let paths = PathPolicy::new([root.path().canonicalize()?])?;
            let executor = DynExecutor::new(LocalExecutor::new(paths, PlatformSandbox::None));
            let pty = block_on(executor.open_pty(
                shell(
                    r#"set -e
                    test -t 0; test -t 1; test -t 2
                    /bin/stty -echo
                    printf 'ready\n'
                    IFS= read -r value
                    /bin/stty size
                    printf '%s\n' "$value"
                    /usr/bin/yes flood >&2 &
                    while IFS= read -r value; do :; done"#,
                ),
                SIZE,
            ))?;
            let (mut reader, mut control) = pty.into_parts();
            expect_bytes(&mut reader, b"ready\r\n")?;
            assert_eq!(
                reader.read(&mut [0]).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            assert_eq!(
                reader
                    .read_timeout(&mut [0], Duration::from_millis(20))
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::TimedOut
            );
            assert_eq!(reader.read_timeout(&mut [], LONG_READ)?, 0);

            let (stage_tx, stage_rx) = mpsc::channel();
            let output = thread::spawn(move || -> io::Result<()> {
                stage_tx.send(()).unwrap();
                expect_bytes(&mut reader, b"31 97\r\nfrom master\r\nflood\r\n")?;
                stage_tx.send(()).unwrap();
                while reader.read_timeout(&mut [0; 1024], LONG_READ)? != 0 {}
                assert_eq!(reader.read(&mut [0])?, 0);
                Ok(())
            });
            stage_rx.recv_timeout(STEP).unwrap();
            assert!(matches!(
                stage_rx.recv_timeout(Duration::from_millis(20)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
            assert_eq!(control.try_wait()?, None);
            control.resize(PtySize { rows: 31, cols: 97 })?;
            control.write_all(b"from master\n")?;
            stage_rx.recv_timeout(STEP).unwrap();
            control.resize(SIZE)?;
            control.write_all(b"while flooding\n")?;
            assert_eq!(control.try_wait()?, None);
            control.terminate()?;
            output.join().unwrap()?;
            assert_eq!(reaped_exit(&mut control)?.signal, Some(libc::SIGKILL));
            Ok(())
        })
    }

    #[test]
    fn pty_reads_tail_and_reports_natural_eof() -> Result<()> {
        bounded("pty_reads_tail_and_reports_natural_eof", || {
            let (mut reader, mut control) = open_pty(
                shell("printf 'tail\n'; exit 7"),
                None,
                SIZE,
                &PlatformSandbox::None,
            )?
            .into_parts();
            expect_bytes(&mut reader, b"tail\r\n")?;
            assert_eq!(reader.read_timeout(&mut [0], STEP)?, 0);
            assert_eq!(reader.read(&mut [0])?, 0);
            assert_eq!(control.wait()?.code, Some(7));
            Ok(())
        })
    }

    #[cfg(feature = "remote")]
    fn wait_for_terminal_output(output: &crate::remote::ProcessOutput, bytes: u64) {
        let start = Instant::now();
        while output.watermarks().terminal_bytes < bytes {
            assert!(
                start.elapsed() < STEP,
                "managed terminal output did not arrive"
            );
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[cfg(feature = "remote")]
    #[test]
    fn managed_pty_exchanges_input_and_drains_merged_tail() -> Result<()> {
        use crate::remote::{LaunchMode, ManagedLaunch, OutputStream, ProcessOutput};
        use std::num::NonZeroUsize;

        bounded("managed_pty_exchanges_input_and_drains_merged_tail", || {
            let root = tempfile::tempdir()?;
            let paths = PathPolicy::new([root.path().canonicalize()?])?;
            let executor = DynExecutor::new(LocalExecutor::new(paths, PlatformSandbox::None));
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

    #[cfg(feature = "remote")]
    #[test]
    fn managed_pty_termination_preserves_bounded_captured_tail() -> Result<()> {
        use crate::remote::{LaunchMode, ManagedLaunch, OutputStream, ProcessOutput};
        use std::num::NonZeroUsize;

        bounded(
            "managed_pty_termination_preserves_bounded_captured_tail",
            || {
                const CAPACITY: NonZeroUsize = NonZeroUsize::new(64).unwrap();
                let output = ProcessOutput::open(CAPACITY, LaunchMode::Pty(SIZE));
                let mut process = super::super::spawn_managed(
                    ManagedLaunch::pty(shell("exec /usr/bin/yes captured"), SIZE),
                    None,
                    &PlatformSandbox::None,
                    output.clone(),
                )?;

                wait_for_terminal_output(&output, 2048);
                process.terminate()?;
                assert_eq!(process.wait()?.signal, Some(libc::SIGKILL));
                let chunk = output.read(OutputStream::Terminal, 0, 128).unwrap();
                assert_eq!(chunk.data.len(), CAPACITY.get());
                assert!(chunk.base_offset > 0 && chunk.eof);
                assert_eq!(chunk.next_offset, output.watermarks().terminal_bytes);
                Ok(())
            },
        )
    }

    #[test]
    fn pty_drop_wakes_idle_reader_even_under_input_backpressure() -> Result<()> {
        bounded(
            "pty_drop_wakes_idle_reader_even_under_input_backpressure",
            || {
                let (mut reader, mut control) = open_pty(
                    shell("/bin/stty -icanon -echo; printf 'ready\n'; exec /bin/sleep 60"),
                    None,
                    SIZE,
                    &PlatformSandbox::None,
                )?
                .into_parts();
                expect_bytes(&mut reader, b"ready\r\n")?;
                loop {
                    match control.write(&[b'x'; 4096]) {
                        Ok(count) => assert!(count > 0),
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                        Err(error) => return Err(error.into()),
                    }
                }
                let (started_tx, started_rx) = mpsc::channel();
                let output = thread::spawn(move || {
                    started_tx.send(()).unwrap();
                    reader.read_timeout(&mut [0], LONG_READ)
                });
                started_rx.recv_timeout(STEP).unwrap();
                assert_eq!(control.try_wait()?, None);
                control.resize(SIZE)?;
                drop(control);
                assert_eq!(output.join().unwrap()?, 0);
                Ok(())
            },
        )
    }

    #[test]
    fn pty_terminates_without_draining_stdout_and_stderr() -> Result<()> {
        if let Some(path) = std::env::var_os(FLOOD_PEER) {
            return flood_peer(Path::new(&path));
        }
        if let Some(root) = std::env::var_os(FLOOD_DIR) {
            return flood_terminal(Path::new(&root));
        }
        bounded(FLOOD_TEST, || {
            let root = tempfile::tempdir_in("/tmp")?;
            let listener = UnixListener::bind(root.path().join("peer"))?;
            let spec = CommandSpec {
                program: std::env::current_exe()?,
                args: exact_args(FLOOD_TEST).to_vec(),
                env: [(FLOOD_DIR.into(), root.path().to_str().unwrap().into())].into(),
                cwd: None,
            };
            let (reader, mut control) =
                open_pty(spec, None, SIZE, &PlatformSandbox::None)?.into_parts();
            // Keep another slave fd open across group kill so slave close alone
            // cannot discard the queue and hide a missing macOS drain release.
            #[cfg(target_os = "macos")]
            let _slave = platform::open_pty_slave(control.master().as_raw_fd())?;
            let (mut peer, _) = listener.accept()?;
            let start = Instant::now();
            while !root.path().join("full").try_exists()? {
                assert!(
                    start.elapsed() < STEP,
                    "child did not fill its output queue"
                );
                thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(control.try_wait()?, None);
            // Intentionally keep the master open with zero reads.
            control.terminate()?;
            assert_eq!(reaped_exit(&mut control)?.signal, Some(libc::SIGKILL));
            assert_eq!(peer.read(&mut [0])?, 0, "descendant survived group kill");
            drop(reader);
            Ok(())
        })
    }

    fn flood_peer(path: &Path) -> Result<()> {
        // Keep the lifetime proof open across the session leader's SIGHUP.
        // SAFETY: this is the dedicated test peer process.
        assert_ne!(
            unsafe { libc::signal(libc::SIGHUP, libc::SIG_IGN) },
            libc::SIG_ERR
        );
        let _socket = UnixStream::connect(path)?;
        thread::sleep(LONG_READ);
        panic!("flood peer survived termination");
    }

    fn flood_terminal(root: &Path) -> Result<()> {
        let mut peer = Command::new(std::env::current_exe()?)
            .args(exact_args(FLOOD_TEST))
            .env_remove(FLOOD_DIR)
            .env(FLOOD_PEER, root.join("peer"))
            .stdin(Stdio::inherit())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        // SAFETY: these are the helper process's own inherited slave fds.
        unsafe {
            for fd in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
                let flags = libc::fcntl(fd, libc::F_GETFL);
                check(flags)?;
                check(libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK))?;
            }
        }
        while flood_output()? {}
        File::create(root.join("full"))?;
        let start = Instant::now();
        while start.elapsed() < LONG_READ {
            assert_eq!(peer.try_wait()?, None);
            if !flood_output()? {
                thread::sleep(Duration::from_millis(1));
            }
        }
        panic!("flood leader survived termination");
    }

    fn flood_output() -> io::Result<bool> {
        let bytes = [b'x'; 256];
        for fd in [libc::STDOUT_FILENO, libc::STDERR_FILENO] {
            // SAFETY: bytes is initialized and remains live through write.
            let written = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
            if written == -1 {
                let error = io::Error::last_os_error();
                return match error.kind() {
                    io::ErrorKind::WouldBlock => Ok(false),
                    io::ErrorKind::Interrupted => Ok(true),
                    _ => Err(error),
                };
            }
        }
        Ok(true)
    }
}
