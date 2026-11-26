//! File-backed capture for embedders without Unix pipes. Open handles keep
//! reports bound to the original files even if a child replaces their paths.
use crate::{Error, Result};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use siphon_sandbox::CommandSpec;
use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::Mutex,
};
use tempfile::TempDir;
const CAPACITY: u64 = 128 * 1024;
pub struct ShellCapture {
    _directory: TempDir,
    root: PathBuf,
}
impl ShellCapture {
    pub fn new() -> Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix("octoii-shell-")
            .tempdir()
            .map_err(Error::external)?;
        let root = directory.path().canonicalize().map_err(Error::external)?;
        Ok(Self {
            _directory: directory,
            root,
        })
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    pub(crate) fn prepare(&self, spec: &mut CommandSpec, command: String) -> Result<Capture> {
        let directory = tempfile::tempdir_in(&self.root).map_err(Error::external)?;
        let stdout = directory.path().join("stdout");
        let stderr = directory.path().join("stderr");
        let open = |path: &Path| {
            OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(path)
                .map_err(Error::external)
        };
        let captured = Capture {
            stdout: Mutex::new(open(&stdout)?),
            stderr: Mutex::new(open(&stderr)?),
            _directory: directory,
        };
        spec.args = [
            "-c",
            r#"exec /bin/sh -c "$1" > "$2" 2> "$3""#,
            "octoii-shell",
            &command,
            stdout
                .to_str()
                .ok_or_else(|| Error::invalid("capture path is not UTF-8"))?,
            stderr
                .to_str()
                .ok_or_else(|| Error::invalid("capture path is not UTF-8"))?,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        Ok(captured)
    }
}
pub(crate) struct Capture {
    stdout: Mutex<File>,
    stderr: Mutex<File>,
    _directory: TempDir,
}
impl Capture {
    pub(crate) async fn finish(&self) -> Result<()> {
        Ok(())
    }
    pub(crate) fn report(&self, result: &mut Value, stdout: u64, stderr: u64) -> Result<()> {
        result["stdout"] = read(&self.stdout, stdout)?;
        result["stderr"] = read(&self.stderr, stderr)?;
        Ok(())
    }
}
fn read(file: &Mutex<File>, requested: u64) -> Result<Value> {
    let mut file = file.lock().map_err(Error::external)?;
    let len = file.metadata().map_err(Error::external)?.len();
    let start = len.saturating_sub(CAPACITY);
    let offset = requested.clamp(start, len);
    file.seek(SeekFrom::Start(offset))
        .map_err(Error::external)?;
    let mut bytes = Vec::new();
    Read::by_ref(&mut *file)
        .take(len - offset)
        .read_to_end(&mut bytes)
        .map_err(Error::external)?;
    let text = String::from_utf8_lossy(&bytes);
    let mut result = json!({"text":text,"offset":offset,"next_offset":offset+bytes.len() as u64,"dropped_bytes":start.saturating_sub(requested)});
    if matches!(text, std::borrow::Cow::Owned(_)) {
        result["base64"] = json!(STANDARD.encode(&bytes));
    }
    Ok(result)
}
