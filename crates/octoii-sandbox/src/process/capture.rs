//! A poll-driven Unix output drainer. The host owns the worker until reaping.

use std::fs::File;
use std::io::{self, Read};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::thread::{self, JoinHandle};

use super::check;

const READ_BYTES: usize = 8 * 1024;

/// Identifies the descriptor that supplied an output block.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OutputChannel {
    Stdout,
    Stderr,
    Terminal,
}

/// Receives blocks from one child on its output-draining thread.
/// The receiver controls retention and must return promptly.
pub trait OutputSink: Send + 'static {
    fn append(&mut self, channel: OutputChannel, bytes: &[u8]) -> io::Result<()>;
    fn finish(&mut self, channel: OutputChannel);
}

#[derive(Debug)]
pub(super) struct Drain {
    cancel: UnixStream,
    worker: Option<JoinHandle<io::Result<()>>>,
}

impl Drain {
    pub(super) fn spawn_pipes(
        stdout: OwnedFd,
        stderr: OwnedFd,
        output: impl OutputSink,
    ) -> io::Result<Self> {
        let pipes = [File::from(stdout), File::from(stderr)];
        for pipe in &pipes {
            let fd = pipe.as_raw_fd();
            // SAFETY: the pipe is open. Changing the reader's OFD leaves the
            // child's separate write end blocking.
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFL);
                check(flags)?;
                check(libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK))?;
            }
        }
        let [stdout, stderr] = pipes;
        Self::spawn(
            [
                Some(Input::new(OutputChannel::Stdout, Source::Pipe(stdout))),
                Some(Input::new(OutputChannel::Stderr, Source::Pipe(stderr))),
            ],
            output,
        )
    }

    pub(super) fn spawn_terminal(master: Arc<File>, output: impl OutputSink) -> io::Result<Self> {
        Self::spawn(
            [
                Some(Input::new(
                    OutputChannel::Terminal,
                    Source::Terminal(master),
                )),
                None,
            ],
            output,
        )
    }

    fn spawn(mut inputs: [Option<Input>; 2], mut output: impl OutputSink) -> io::Result<Self> {
        let (cancel, wake) = UnixStream::pair()?;
        let worker = thread::Builder::new()
            .name("siphon-exec-output".into())
            .spawn(move || {
                let result = pump(&mut inputs, &wake, &mut output);
                for input in inputs.into_iter().flatten() {
                    output.finish(input.channel);
                }
                result
            })?;
        Ok(Self {
            cancel,
            worker: Some(worker),
        })
    }

    #[cfg(target_os = "macos")]
    pub(super) fn is_finished(&self) -> bool {
        self.worker.as_ref().is_none_or(JoinHandle::is_finished)
    }

    pub(super) fn finish(mut self) -> io::Result<()> {
        self.stop()
    }

    fn stop(&mut self) -> io::Result<()> {
        let Some(worker) = self.worker.take() else {
            return Ok(());
        };
        // A dropped endpoint wakes poll even if a fork briefly inherited a copy.
        let cancel = match self.cancel.shutdown(Shutdown::Write) {
            Err(error) if error.kind() == io::ErrorKind::NotConnected => Ok(()),
            result => result,
        };
        if worker.thread().id() == thread::current().id() {
            return cancel;
        }
        let joined = worker
            .join()
            .map_err(|_| io::Error::other("output drainer panicked"))?;
        cancel.and(joined)
    }
}

impl Drop for Drain {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

enum Source {
    Pipe(File),
    Terminal(Arc<File>),
}

struct Input {
    channel: OutputChannel,
    source: Source,
}

impl Input {
    fn new(channel: OutputChannel, source: Source) -> Self {
        Self { channel, source }
    }

    fn file(&self) -> &File {
        match &self.source {
            Source::Pipe(file) => file,
            Source::Terminal(file) => file,
        }
    }

    fn fd(&self) -> RawFd {
        self.file().as_raw_fd()
    }

    fn disconnected_terminal(&self, error: &io::Error) -> bool {
        matches!(self.source, Source::Terminal(_))
            && matches!(error.raw_os_error(), Some(libc::EIO | libc::ENXIO))
    }
}

fn pump(
    inputs: &mut [Option<Input>; 2],
    wake: &UnixStream,
    output: &mut impl OutputSink,
) -> io::Result<()> {
    let mut buffer = [0; READ_BYTES];
    while inputs.iter().any(Option::is_some) {
        let mut events = [
            event(inputs[0].as_ref().map_or(-1, Input::fd)),
            event(inputs[1].as_ref().map_or(-1, Input::fd)),
            event(wake.as_raw_fd()),
        ];
        // SAFETY: the poll array is valid and the owning handles are open.
        if unsafe { libc::poll(events.as_mut_ptr(), events.len() as _, -1) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if events
            .iter()
            .any(|event| event.revents & libc::POLLNVAL != 0)
        {
            return Err(io::Error::from_raw_os_error(libc::EBADF));
        }
        if events[2].revents != 0 {
            // The leader has exited or has been terminated. Consume the bytes
            // already buffered without waiting for an escaped descendant to
            // close its inherited descriptor.
            for input in inputs.iter().flatten() {
                flush_buffered(input, output, &mut buffer)?;
            }
            return Ok(());
        }
        for (slot, event) in inputs.iter_mut().zip(events) {
            if event.revents != 0
                && let Some(input) = slot
                && matches!(read(input, output, &mut buffer)?, Some(0))
            {
                output.finish(input.channel);
                *slot = None;
            }
        }
    }
    Ok(())
}

fn event(fd: libc::c_int) -> libc::pollfd {
    libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }
}

fn flush_buffered(
    input: &Input,
    output: &mut impl OutputSink,
    buffer: &mut [u8],
) -> io::Result<()> {
    let mut pending: libc::c_int = 0;
    // SAFETY: FIONREAD writes a c_int and file remains open.
    if let Err(error) = check(unsafe { libc::ioctl(input.fd(), libc::FIONREAD as _, &mut pending) })
    {
        return if input.disconnected_terminal(&error) {
            Ok(())
        } else {
            Err(error)
        };
    }
    let mut pending = pending.max(0) as usize;
    while pending != 0 {
        let limit = pending.min(buffer.len());
        match read(input, output, &mut buffer[..limit])? {
            Some(0) | None => break,
            Some(read) => pending -= read,
        }
    }
    Ok(())
}

/// None means a nonblocking read found no bytes ready.
fn read(
    input: &Input,
    output: &mut impl OutputSink,
    buffer: &mut [u8],
) -> io::Result<Option<usize>> {
    loop {
        match input.file().read(buffer) {
            Ok(read) => {
                if read != 0 {
                    output.append(input.channel, &buffer[..read])?;
                }
                return Ok(Some(read));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(None),
            Err(error) if input.disconnected_terminal(&error) => return Ok(Some(0)),
            Err(error) => return Err(error),
        }
    }
}
