use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use base64::{Engine, engine::general_purpose::STANDARD};
use nix::{
    errno::Errno,
    fcntl::{self, OFlag},
    sys::stat::Mode,
    unistd,
};
use serde_json::{Value, json};
use siphon_sandbox::CommandSpec;
use tempfile::TempDir;
use tokio::io::AsyncReadExt;
use tokio::net::unix::pipe::Receiver;
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use tokio::task::JoinHandle;

use crate::{Error, Result};

const CAPACITY: usize = 128 * 1024;
const READ_CHUNK: usize = 8 * 1024;
const DRAIN_READS: usize = 32;

/// Private OS paths for shell output rendezvous. Only the subprocess policy
/// needs access to this root. Keep it outside the workspace PathPolicy.
pub struct ShellCapture {
    _directory: TempDir,
    canonical_root: PathBuf,
}

impl ShellCapture {
    pub fn new() -> Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix("octoii-shell-")
            .tempdir()
            .map_err(Error::external)?;
        let canonical_root = directory.path().canonicalize().map_err(Error::external)?;
        if canonical_root.to_str().is_none() {
            return Err(Error::invalid("shell output directory must be UTF-8"));
        }
        Ok(Self {
            _directory: directory,
            canonical_root,
        })
    }

    pub fn root(&self) -> &Path {
        &self.canonical_root
    }

    /// Attach both FIFO writers in a fixed wrapper before exec'ing the user's
    /// command. The command and paths are separate argv fields throughout.
    pub(crate) fn prepare(&self, spec: &mut CommandSpec, command: String) -> Result<Capture> {
        let directory = tempfile::tempdir_in(self.root()).map_err(Error::external)?;
        let stdout = directory.path().join("stdout");
        let stderr = directory.path().join("stderr");
        let stdout_source = Source::open(&stdout)?;
        let stderr_source = Source::open(&stderr)?;
        let args = [
            "-c",
            r#"exec /bin/sh -c "$1" > "$2" 2> "$3""#,
            "octoii-shell",
            &command,
            stdout.to_str().expect("private shell path is UTF-8"),
            stderr.to_str().expect("private shell path is UTF-8"),
        ];
        spec.args = args.into_iter().map(str::to_owned).collect();
        Ok(Capture::start(directory, stdout_source, stderr_source))
    }
}

struct Source {
    reader: Receiver,
    // Keeping this writer open prevents premature EOF while the child opens
    // stdout and stderr, without sharing it with the child.
    _writer: File,
}

impl Source {
    fn open(path: &Path) -> Result<Self> {
        unistd::mkfifo(path, Mode::S_IRUSR | Mode::S_IWUSR).map_err(Error::external)?;
        let flags = OFlag::O_CLOEXEC | OFlag::O_NONBLOCK | OFlag::O_NOFOLLOW;
        let reader =
            fcntl::open(path, flags | OFlag::O_RDONLY, Mode::empty()).map_err(Error::external)?;
        let writer =
            fcntl::open(path, flags | OFlag::O_WRONLY, Mode::empty()).map_err(Error::external)?;
        let reader = Receiver::from_owned_fd(reader).map_err(Error::external)?;
        Ok(Self {
            reader,
            _writer: File::from(writer),
        })
    }

    async fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.reader.read(buffer).await
    }

    fn drain(&self, output: &Mutex<Output>) -> io::Result<()> {
        let mut buffer = [0; READ_CHUNK];
        for _ in 0..DRAIN_READS {
            match unistd::read(&self.reader, &mut buffer) {
                Ok(0) => break,
                Ok(count) => append(output, &buffer[..count]),
                Err(Errno::EAGAIN) => break,
                Err(Errno::EINTR) => {}
                Err(error) => return Err(error.into()),
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct Output {
    bytes: VecDeque<u8>,
    total: u64,
}

impl Output {
    fn append(&mut self, bytes: &[u8]) {
        let discard = (self.bytes.len() + bytes.len()).saturating_sub(CAPACITY);
        self.bytes.drain(..discard);
        self.bytes.extend(bytes);
        self.total += bytes.len() as u64;
    }

    fn at(&self, requested: u64) -> Value {
        let start = self.total - self.bytes.len() as u64;
        let offset = requested.clamp(start, self.total);
        let bytes: Vec<_> = self
            .bytes
            .iter()
            .skip((offset - start) as usize)
            .copied()
            .collect();
        let text = String::from_utf8_lossy(&bytes);
        let mut result = json!({
            "text": text,
            "offset": offset,
            "next_offset": self.total,
            "dropped_bytes": start.saturating_sub(requested),
        });
        if matches!(text, std::borrow::Cow::Owned(_)) {
            result["base64"] = json!(STANDARD.encode(bytes));
        }
        result
    }
}

fn append(output: &Mutex<Output>, bytes: &[u8]) {
    output.lock().expect("shell output mutex").append(bytes);
}

type OutputTask = JoinHandle<io::Result<()>>;

struct Pump {
    stop: Option<oneshot::Sender<()>>,
    task: Option<OutputTask>,
}

impl Pump {
    async fn finish(&mut self) -> Result<()> {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = &mut self.task {
            let result = task.await;
            self.task = None;
            result.map_err(Error::external)?.map_err(Error::external)?;
        }
        Ok(())
    }
}

pub(crate) struct Capture {
    stdout: Arc<Mutex<Output>>,
    stderr: Arc<Mutex<Output>>,
    pump: AsyncMutex<Pump>,
}

impl Capture {
    fn start(directory: TempDir, stdout: Source, stderr: Source) -> Self {
        let stdout_buffer = Arc::default();
        let stderr_buffer = Arc::default();
        let (stop, stopping) = oneshot::channel();
        let task = tokio::spawn(pump_output(
            directory,
            (stdout, Arc::clone(&stdout_buffer)),
            (stderr, Arc::clone(&stderr_buffer)),
            stopping,
        ));
        Self {
            stdout: stdout_buffer,
            stderr: stderr_buffer,
            pump: AsyncMutex::new(Pump {
                stop: Some(stop),
                task: Some(task),
            }),
        }
    }

    pub(crate) async fn finish(&self) -> Result<()> {
        self.pump.lock().await.finish().await
    }

    pub(crate) fn report(
        &self,
        result: &mut Value,
        stdout_offset: u64,
        stderr_offset: u64,
    ) -> Result<()> {
        result["stdout"] = self
            .stdout
            .lock()
            .map_err(Error::external)?
            .at(stdout_offset);
        result["stderr"] = self
            .stderr
            .lock()
            .map_err(Error::external)?
            .at(stderr_offset);
        Ok(())
    }
}

async fn pump_output(
    _directory: TempDir,
    (mut stdout, stdout_buffer): (Source, Arc<Mutex<Output>>),
    (mut stderr, stderr_buffer): (Source, Arc<Mutex<Output>>),
    mut stopping: oneshot::Receiver<()>,
) -> io::Result<()> {
    let mut stdout_bytes = [0; READ_CHUNK];
    let mut stderr_bytes = [0; READ_CHUNK];
    loop {
        tokio::select! {
            _ = &mut stopping => {
                stdout.drain(&stdout_buffer)?;
                stderr.drain(&stderr_buffer)?;
                return Ok(());
            }
            result = stdout.read(&mut stdout_bytes) => match result {
                Ok(count) => append(&stdout_buffer, &stdout_bytes[..count]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            },
            result = stderr.read(&mut stderr_bytes) => match result {
                Ok(count) => append(&stderr_buffer, &stderr_bytes[..count]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_track_lost_bytes_and_retained_binary_output() {
        let mut output = Output::default();
        for _ in 0..=CAPACITY / READ_CHUNK {
            output.append(&[0xff; READ_CHUNK]);
        }
        let report = output.at(0);
        assert_eq!(report["offset"], READ_CHUNK);
        assert_eq!(report["dropped_bytes"], READ_CHUNK);
        let end = output.total;
        let next = output.at(end - 1);
        assert_eq!(next["next_offset"], end);
        assert_eq!(next["base64"], "/w==");
    }
}
